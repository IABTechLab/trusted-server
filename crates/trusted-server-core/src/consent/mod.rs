//! Consent signal extraction, decoding, and normalization.
//!
//! This module implements the consent forwarding pipeline:
//!
//! 1. **Extract** raw consent strings from cookies and HTTP headers.
//! 2. **Decode** each signal into structured data (TCF v2, GPP, US Privacy).
//! 3. **Build** a request-local [`ConsentContext`] that flows through the
//!    auction pipeline and populates `OpenRTB` bid requests.
//!
//! Consent is interpreted from request cookies, headers, geolocation, and
//! publisher policy defaults. EC identity lifecycle and withdrawal state are
//! managed separately by the EC identity graph.
//!
//! # Supported signals
//!
//! - **TCF v2** — `euconsent-v2` cookie, falling back to the Sourcepoint
//!   `__Host-ts-tcf` mirror (IAB Transparency & Consent Framework)
//! - **GPP** — `__gpp` and `__gpp_sid` cookies (IAB Global Privacy Platform)
//! - **US Privacy** — `us_privacy` cookie (IAB US Privacy / CCPA)
//! - **GPC** — `Sec-GPC` header (Global Privacy Control)
//!
//! # Usage
//!
//! ```ignore
//! let consent = consent::build_consent_context(&consent::ConsentPipelineInput {
//!     jar: cookie_jar.as_ref(),
//!     req: &req,
//!     config: &settings.consent,
//!     geo: geo.as_ref(),
//! });
//! ```

mod extraction;
pub mod gpp;
pub mod jurisdiction;
pub mod tcf;
pub mod types;
pub mod us_privacy;

pub use extraction::extract_consent_signals;
pub use types::{
    ConsentContext, ConsentSource, PrivacyFlag, RawConsentSignals, TcfConsent, UsPrivacy,
};

use std::num::NonZeroU16;
use std::sync::atomic::{AtomicBool, Ordering};

use web_time::{SystemTime, UNIX_EPOCH};

use cookie::CookieJar;
use edgezero_core::body::Body as EdgeBody;
use http::Request;

use crate::consent_config::{ConflictMode, ConsentConfig, ConsentMode};
use crate::geo::GeoInfo;

/// Number of deciseconds in one day (86 400 seconds × 10).
const DECISECONDS_PER_DAY: u64 = 86_400 * 10;

static MISSING_GEO_WARNING_LOGGED: AtomicBool = AtomicBool::new(false);

/// Inputs to the consent processing pipeline.
///
/// Bundles all data needed to extract, decode, classify, and validate
/// consent signals from a single request.
pub struct ConsentPipelineInput<'a> {
    /// Parsed cookie jar from the incoming request.
    pub jar: Option<&'a CookieJar>,
    /// The incoming HTTP request (for header access).
    pub req: &'a Request<EdgeBody>,
    /// Publisher consent configuration.
    pub config: &'a ConsentConfig,
    /// Geolocation data from the request (for jurisdiction detection).
    pub geo: Option<&'a GeoInfo>,
}

/// Extracts, decodes, and normalizes consent signals from a request.
///
/// This is the primary entry point for the consent pipeline. It:
///
/// 1. Reads raw consent strings from cookies and headers.
/// 2. Decodes each signal (TCF v2, GPP, US Privacy).
/// 3. Detects the privacy jurisdiction from geolocation.
/// 4. Checks consent expiration (if enabled).
/// 5. Constructs a US Privacy string from GPC when appropriate.
/// 6. Builds a [`ConsentContext`] with both raw and decoded data.
/// 7. Logs a summary for observability.
///
/// The returned context reflects request-local consent signals plus policy
/// defaults only.
///
/// Decoding failures are logged and the corresponding decoded field is set to
/// `None` — the raw string is still preserved for proxy-mode forwarding.
pub fn build_consent_context(input: &ConsentPipelineInput<'_>) -> ConsentContext {
    let signals = extract_consent_signals(input.jar, input.req);
    log_consent_signals(&signals);

    if input.geo.is_none() {
        log_missing_geo_warning_once();
    }

    // In proxy mode, skip decoding entirely.
    if input.config.mode == ConsentMode::Proxy {
        let jur = jurisdiction::detect_jurisdiction(input.geo, input.config);
        let applicable_sections = signals
            .raw_gpp_sid
            .as_deref()
            .and_then(gpp::parse_gpp_sid_cookie);
        // Proxy mode never decodes `__gpp`, but it reads the section IDs in the
        // GPP header, so an absent or `[0]` `__gpp_sid` falls back to them as in
        // decode mode and the SharedID consent hash matches Prebid's. The CMP
        // list is normalized the same way decode mode does.
        let header_section_ids = signals
            .raw_gpp_string
            .as_deref()
            .and_then(gpp::header_section_ids);
        let applicability = gpp::classify_applicable_sections(applicable_sections.as_deref());
        let gpp_section_ids =
            gpp::resolve_gpp_section_ids(&applicability, header_section_ids.as_deref());
        let gdpr_applies =
            has_eu_tcf_signal(signals.raw_tc_string.is_some(), gpp_section_ids.as_deref());
        log::debug!("Consent proxy mode: jurisdiction={jur}, skipping decode");
        return ConsentContext {
            raw_tc_string: signals.raw_tc_string,
            raw_gpp_string: signals.raw_gpp_string,
            applicable_sections,
            gpp_section_ids,
            raw_us_privacy: signals.raw_us_privacy,
            raw_ac_string: None,
            gdpr_applies,
            tcf: None,
            gpp: None,
            us_privacy: None,
            expired: false,
            gpc: signals.gpc,
            jurisdiction: jur,
            source: ConsentSource::Cookie,
        };
    }

    let mut ctx = build_context_from_signals(&signals);
    ctx.jurisdiction = jurisdiction::detect_jurisdiction(input.geo, input.config);
    settle_tcf_sources(&mut ctx, input.config);
    apply_gpc_us_privacy(&mut ctx, input.config);

    log_consent_context(&ctx);
    ctx
}

/// Settles the standalone and GPP-embedded TCF sources into one effective TCF.
///
/// Expired sources are dropped first, so conflict resolution only ever
/// chooses between fresh sources and an expired string can never replace a
/// fresh one.
fn settle_tcf_sources(ctx: &mut ConsentContext, config: &ConsentConfig) {
    apply_expiration_check(ctx, config);
    apply_tcf_conflict_resolution(ctx, config);
}

/// Drops each decoded TCF source older than the configured maximum age.
///
/// The standalone `tcf` and the GPP-embedded `gpp.eu_tcf` expire separately:
/// each expired source is dropped whether or not the other is fresh, so a
/// fresh source still governs when only the other one is too old. The context
/// is marked expired only when a source was dropped and no fresh source
/// remains. Raw strings are preserved for proxy-mode forwarding.
fn apply_expiration_check(ctx: &mut ConsentContext, config: &ConsentConfig) {
    if !config.check_expiration {
        return;
    }
    // One clock read, so both sources are judged against the same moment.
    let now_ds = now_deciseconds();
    let max_age_ds = u64::from(config.max_consent_age_days) * DECISECONDS_PER_DAY;
    let standalone_age_days = take_if_expired(&mut ctx.tcf, now_ds, max_age_ds);
    let gpp_age_days = ctx
        .gpp
        .as_mut()
        .and_then(|gpp| take_if_expired(&mut gpp.eu_tcf, now_ds, max_age_ds));
    if standalone_age_days.is_none() && gpp_age_days.is_none() {
        return;
    }

    if effective_tcf(ctx).is_some() {
        let governing = if ctx.tcf.is_some() {
            "standalone"
        } else {
            "gpp"
        };
        log::info!(
            "Dropping expired TCF consent (standalone_age_days={standalone_age_days:?}, gpp_age_days={gpp_age_days:?}); the fresh {governing} source governs"
        );
        return;
    }
    log::warn!(
        "TCF consent expired (standalone_age_days={standalone_age_days:?}, gpp_age_days={gpp_age_days:?})"
    );
    ctx.expired = true;
    ctx.gdpr_applies =
        has_eu_tcf_signal(ctx.raw_tc_string.is_some(), ctx.gpp_section_ids.as_deref());
}

/// Constructs a US Privacy string from GPC when no explicit cookie exists
/// and the user is in a US state with a privacy law.
fn apply_gpc_us_privacy(ctx: &mut ConsentContext, config: &ConsentConfig) {
    if !ctx.gpc || ctx.us_privacy.is_some() {
        return;
    }
    if !matches!(&ctx.jurisdiction, jurisdiction::Jurisdiction::UsState(_)) {
        return;
    }

    if let Some(usp) = build_us_privacy_from_gpc(config) {
        log::info!("Constructed US Privacy string from GPC: {usp}");
        ctx.raw_us_privacy = Some(usp.to_string());
        ctx.us_privacy = Some(usp);
        ctx.source = ConsentSource::PolicyDefault;
    }
}

/// Decodes a raw consent string, logging a warning on failure.
///
/// Returns [`None`] and logs at `warn` level if decoding fails, preserving
/// the raw string for proxy-mode forwarding.
fn decode_or_warn<T, E: core::fmt::Display>(
    raw: Option<&str>,
    label: &str,
    decode: impl FnOnce(&str) -> Result<T, E>,
) -> Option<T> {
    let s = raw?;
    match decode(s) {
        Ok(value) => Some(value),
        Err(e) => {
            log::warn!("Failed to decode {label}: {e}");
            None
        }
    }
}

/// Builds a [`ConsentContext`] from previously extracted raw signals.
///
/// This is the decode + normalize stage of the pipeline. Each signal is
/// decoded independently; failures are logged at `warn` level and the
/// corresponding decoded field is left as `None`.
#[must_use]
pub fn build_context_from_signals(signals: &RawConsentSignals) -> ConsentContext {
    let decoded_us_privacy = decode_or_warn(
        signals.raw_us_privacy.as_deref(),
        "US Privacy string",
        us_privacy::decode_us_privacy,
    );
    let decoded_tcf = decode_or_warn(
        signals.raw_tc_string.as_deref(),
        "TC String",
        tcf::decode_tc_string,
    );

    // Parse and classify `__gpp_sid` before decoding `__gpp` so GPP TCF and US
    // evaluation only inspect the governing sections declared by the CMP.
    let applicable_sections = signals
        .raw_gpp_sid
        .as_deref()
        .and_then(gpp::parse_gpp_sid_cookie);
    let applicability = gpp::classify_applicable_sections(applicable_sections.as_deref());

    let decoded_gpp = decode_or_warn(signals.raw_gpp_string.as_deref(), "GPP string", |raw| {
        gpp::decode_gpp_string_with_applicability(raw, &applicability)
    });

    // Resolve governing GPP section IDs from `__gpp_sid`, falling back to the
    // decoded GPP header when `__gpp_sid` is absent or `[0]`.
    let gpp_section_ids = gpp::resolve_gpp_section_ids(
        &applicability,
        decoded_gpp.as_ref().map(|g| g.section_ids.as_slice()),
    );

    // GDPR applies when an EU TCF signal is present via standalone TC string
    // or via governing GPP section ID 2.
    let gdpr_applies =
        has_eu_tcf_signal(signals.raw_tc_string.is_some(), gpp_section_ids.as_deref());

    ConsentContext {
        raw_tc_string: signals.raw_tc_string.clone(),
        raw_gpp_string: signals.raw_gpp_string.clone(),
        applicable_sections,
        gpp_section_ids,
        raw_us_privacy: signals.raw_us_privacy.clone(),
        // AC string extraction not yet implemented — will be added when
        // the CMP-specific cookie source is determined (Phase 1a).
        raw_ac_string: None,

        gdpr_applies,
        tcf: decoded_tcf,
        gpp: decoded_gpp,
        us_privacy: decoded_us_privacy,

        expired: false,

        gpc: signals.gpc,
        jurisdiction: jurisdiction::Jurisdiction::default(),
        source: ConsentSource::Cookie,
    }
}

/// Resolves whether an EU TCF signal is present from standalone or governing
/// GPP section signals.
#[must_use]
fn has_eu_tcf_signal(raw_tc_present: bool, gpp_section_ids: Option<&[i32]>) -> bool {
    raw_tc_present
        || gpp_section_ids
            .is_some_and(|ids| ids.contains(&i32::from(gpp::GPP_SECTION_ID_TCF_EU_V2)))
}

/// Returns the `(regs.gpp, regs.gpp_sid)` values to forward in `OpenRTB` regs.
///
/// When the outgoing `regs.gdpr` signal is `1` outside a US-state jurisdiction
/// but the governing GPP sections exclude EU TCF (for example `[7]` or `[-1]`),
/// both GPP fields are omitted. Prebid Server (PBS-Go `gdpr.GetGDPR`)
/// treats a non-empty `regs.gpp_sid` as authoritative and would otherwise
/// report "GDPR does not apply", skipping per-vendor TCF enforcement. Dropping
/// `regs.gpp` as well prevents PBS from substituting a GPP-embedded TCF section
/// for `user.consent`.
///
/// US-state requests keep their GPP fields: there `regs.gdpr = 1` only reflects
/// a standalone TC cookie from a CMP that uses TCF in the US, and the CMP's
/// declared US section is the governing signal PBS should apply.
#[must_use]
pub(crate) fn regs_gpp_fields(
    ctx: &ConsentContext,
    gdpr: Option<bool>,
) -> (Option<String>, Option<Vec<i32>>) {
    if gpp_fields_conflict_with_gdpr(ctx, gdpr == Some(true)) {
        log::debug!(
            "Omitting regs.gpp and regs.gpp_sid: governing GPP sections {:?} exclude TCF EU while GDPR applies",
            ctx.gpp_section_ids
        );
        return (None, None);
    }
    (ctx.raw_gpp_string.clone(), ctx.gpp_section_ids.clone())
}

/// Returns the `(gpp, gpp_sid)` consent fields an identity provider request
/// may carry next to its GDPR signal.
///
/// Applies the auction's `regs.gpp` rule to the request's own GDPR signal:
/// when GDPR applies outside a US-state jurisdiction and the governing GPP
/// sections exclude EU TCF (for example `[7]` or `[-1]`), both fields are
/// omitted. A provider that reads a non-empty `gpp_sid` as authoritative
/// would otherwise conclude that GDPR does not apply next to `gdpr=1`.
#[must_use]
pub fn forwarded_gpp_fields(ctx: &ConsentContext) -> (Option<&str>, Option<&[i32]>) {
    if gpp_fields_conflict_with_gdpr(ctx, ctx.gdpr_applies) {
        return (None, None);
    }
    (
        ctx.raw_gpp_string.as_deref(),
        ctx.gpp_section_ids.as_deref(),
    )
}

/// Whether GPP fields must be left out next to a GDPR signal of `gdpr`: GDPR
/// applies outside a US-state jurisdiction while the governing GPP sections
/// exclude EU TCF.
fn gpp_fields_conflict_with_gdpr(ctx: &ConsentContext, gdpr: bool) -> bool {
    gdpr && !matches!(ctx.jurisdiction, jurisdiction::Jurisdiction::UsState(_))
        && gpp::gpp_sid_excludes_tcf_eu(ctx.gpp_section_ids.as_deref())
}

/// Returns the effective decoded TCF consent for enforcement decisions.
#[must_use]
fn effective_tcf(ctx: &ConsentContext) -> Option<&types::TcfConsent> {
    ctx.tcf.as_ref().or_else(|| {
        let g = ctx.gpp.as_ref()?;
        g.eu_tcf.as_ref()
    })
}

/// Whether the effective TCF string grants vendor consent to `vendor_id`.
///
/// Returns `false` when no TCF string applies.
#[must_use]
fn has_tcf_vendor_consent(ctx: &ConsentContext, vendor_id: NonZeroU16) -> bool {
    effective_tcf(ctx).is_some_and(|tcf| tcf.has_vendor_consent(vendor_id.get()))
}

/// Whether TCF rules apply and withhold vendor consent from `vendor_id`.
///
/// Returns `false` when no TCF string applies and GDPR does not, so a TCF
/// vendor requirement only gates traffic that TCF governs.
#[must_use]
pub(crate) fn tcf_vendor_consent_denied(ctx: &ConsentContext, vendor_id: NonZeroU16) -> bool {
    (ctx.gdpr_applies || effective_tcf(ctx).is_some()) && !has_tcf_vendor_consent(ctx, vendor_id)
}

/// Returns whether a server-side auction may be dispatched for this request.
///
/// Fails closed for GDPR-relevant traffic: when an EU TCF signal is present
/// (`gdpr_applies`) **or** the request's geo jurisdiction is GDPR or unknown,
/// the effective TCF consent (standalone TC string or GPP EU TCF section)
/// must grant Purpose 1 (storage/access). Only requests from a known
/// non-GDPR jurisdiction with no EU TCF signal are freely allowed.
#[must_use]
pub fn consent_allows_server_side_auction(ctx: &ConsentContext) -> bool {
    let requires_tcf_purpose1 = ctx.gdpr_applies
        || matches!(
            ctx.jurisdiction,
            jurisdiction::Jurisdiction::Gdpr | jurisdiction::Jurisdiction::Unknown
        );
    if !requires_tcf_purpose1 {
        return true;
    }
    effective_tcf(ctx).is_some_and(|tcf| tcf.has_purpose_consent(1))
}

/// Returns whether TCF consent allows EID transmission.
#[must_use]
fn allows_eid_transmission(tcf: &types::TcfConsent) -> bool {
    tcf.has_storage_consent() && tcf.has_personalized_ads_consent()
}

/// What a TCF string permits for the identity purposes Trusted Server enforces,
/// ordered from most to least restrictive.
///
/// EID transmission requires storage (Purposes 1 and 4), so these are the only
/// combinations that matter and they are totally ordered: two strings can
/// never disagree in opposite directions on storage and EIDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum TcfConsentLevel {
    /// Purpose 1 refused: no storage and no EIDs.
    RefusesStorage,
    /// Purpose 1 granted and Purpose 4 refused: storage only.
    StorageOnly,
    /// Purposes 1 and 4 granted: storage and EID transmission.
    StorageAndEids,
}

/// Classifies a TCF string by the storage and EID consent it grants.
#[must_use]
fn tcf_consent_level(tcf: &types::TcfConsent) -> TcfConsentLevel {
    if !tcf.has_storage_consent() {
        TcfConsentLevel::RefusesStorage
    } else if tcf.has_personalized_ads_consent() {
        TcfConsentLevel::StorageAndEids
    } else {
        TcfConsentLevel::StorageOnly
    }
}

/// Resolves conflicts between standalone TC and GPP EU TCF consents.
///
/// The two strings conflict when they disagree on storage (Purpose 1) or on
/// EID transmission (Purposes 1 and 4). Run after [`apply_expiration_check`]
/// so only fresh sources are compared.
fn apply_tcf_conflict_resolution(ctx: &mut ConsentContext, config: &ConsentConfig) {
    let Some(standalone_tcf) = ctx.tcf.as_ref() else {
        return;
    };
    let Some(gpp_tcf) = ctx.gpp.as_ref().and_then(|g| g.eu_tcf.as_ref()) else {
        return;
    };

    let standalone_level = tcf_consent_level(standalone_tcf);
    let gpp_level = tcf_consent_level(gpp_tcf);
    if standalone_level == gpp_level {
        return;
    }
    let gpp_is_stricter = gpp_level < standalone_level;

    let select_gpp = match config.conflict_resolution.mode {
        ConflictMode::Restrictive => gpp_is_stricter,
        ConflictMode::Permissive => !gpp_is_stricter,
        ConflictMode::Newest => select_newest_signal(
            standalone_tcf,
            gpp_tcf,
            config.conflict_resolution.freshness_threshold_days,
        )
        // When both signals are within the freshness threshold, fall back
        // to the restrictive choice (prefer whichever grants less).
        .unwrap_or(gpp_is_stricter),
    };

    let source = if select_gpp { "gpp" } else { "standalone" };
    log::info!(
        "TCF conflict detected; mode={:?}, standalone={standalone_level:?}, gpp={gpp_level:?}, selected={source}",
        config.conflict_resolution.mode
    );

    // Overwrite only when GPP wins; standalone is already in ctx.tcf.
    if select_gpp {
        ctx.tcf = Some(gpp_tcf.clone());
    }
}

/// Returns whether GPP should win under the `newest` strategy.
#[must_use]
fn select_newest_signal(
    standalone_tcf: &types::TcfConsent,
    gpp_tcf: &types::TcfConsent,
    freshness_threshold_days: u32,
) -> Option<bool> {
    let threshold_ds = u64::from(freshness_threshold_days) * DECISECONDS_PER_DAY;

    let standalone_delta = standalone_tcf
        .last_updated_ds
        .saturating_sub(gpp_tcf.last_updated_ds);
    if standalone_delta > threshold_ds {
        return Some(false);
    }

    let gpp_delta = gpp_tcf
        .last_updated_ds
        .saturating_sub(standalone_tcf.last_updated_ds);
    if gpp_delta > threshold_ds {
        return Some(true);
    }

    None
}

/// Returns the current time in deciseconds since the Unix epoch.
pub(crate) fn now_deciseconds() -> u64 {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("should have system time after Unix epoch");
    dur.as_secs() * 10 + u64::from(dur.subsec_millis()) / 100
}

/// Clears `tcf` when, at `now_ds`, it is older than `max_age_ds`, and returns
/// its age in days.
fn take_if_expired(
    tcf: &mut Option<types::TcfConsent>,
    now_ds: u64,
    max_age_ds: u64,
) -> Option<u64> {
    let age_ds = now_ds.saturating_sub(tcf.as_ref()?.last_updated_ds);
    if age_ds <= max_age_ds {
        return None;
    }
    *tcf = None;
    Some(age_ds / DECISECONDS_PER_DAY)
}

/// Checks whether a TCF consent string has expired.
///
/// Compares `last_updated_ds` (deciseconds since epoch) against the current
/// time and the configured maximum age. Returns `true` if the consent is
/// older than `max_age_days`.
#[must_use]
pub fn is_consent_expired(tcf: &types::TcfConsent, max_age_days: u32) -> bool {
    let max_age_ds = u64::from(max_age_days) * DECISECONDS_PER_DAY;
    now_deciseconds().saturating_sub(tcf.last_updated_ds) > max_age_ds
}

/// Constructs a US Privacy string from `Sec-GPC` and publisher config defaults.
///
/// Called when `gpc = true` but no explicit `us_privacy` cookie exists and the
/// user is in a US state with a privacy law. The resulting string reflects the
/// publisher's configured compliance posture, not a protocol assertion.
///
/// Returns [`None`] if the config says GPC should not imply opt-out.
#[must_use]
pub fn build_us_privacy_from_gpc(config: &ConsentConfig) -> Option<types::UsPrivacy> {
    let defaults = &config.us_privacy_defaults;
    if !defaults.gpc_implies_optout {
        return None;
    }

    if defaults.notice_given {
        log::warn!(
            "GPC-constructed US Privacy string asserts notice_given=true; \
             verify that the publisher's privacy notice satisfies this claim"
        );
    }

    Some(types::UsPrivacy {
        version: 1,
        notice_given: PrivacyFlag::from(defaults.notice_given),
        opt_out_sale: PrivacyFlag::Yes,
        lspa_covered: PrivacyFlag::from(defaults.lspa_covered),
    })
}

/// Filters Extended User IDs based on TCF consent.
///
/// Per Prebid's tcfControl enforcement:
/// - **Purpose 1** (Store/access information on a device) must be consented
///   for any EID to exist (identifiers require cookie/localStorage access).
/// - **Purpose 4** (Personalized ads) must be consented for EIDs to be
///   transmitted in the bid request.
///
/// Returns [`None`] if consent is missing or insufficient, stripping all EIDs
/// from the outgoing bid request.
///
/// Called by `handle_auction` after resolving partner EIDs from the KV
/// identity graph, before attaching them to the outbound `OpenRTB` request.
#[must_use]
pub fn gate_eids_by_consent<T>(
    eids: Option<Vec<T>>,
    consent_ctx: Option<&ConsentContext>,
) -> Option<Vec<T>> {
    let eids = eids?;
    if eids.is_empty() {
        return None;
    }

    let tcf = consent_ctx.and_then(effective_tcf);

    match tcf {
        Some(tcf) if allows_eid_transmission(tcf) => Some(eids),
        Some(_) => {
            log::info!("EIDs stripped: TCF Purpose 1 or 4 consent missing");
            None
        }
        None => {
            // No TCF data — if GDPR applies, block EIDs as a precaution.
            if consent_ctx.is_some_and(|c| c.gdpr_applies) {
                log::info!("EIDs stripped: GDPR applies but no TCF consent available");
                None
            } else {
                Some(eids)
            }
        }
    }
}

/// Returns whether consent allows EIDs to be written to the identity graph.
///
/// Applies the same decision as [`gate_eids_by_consent`] for a present
/// [`ConsentContext`], without logging: the effective TCF consent (standalone
/// TC string or GPP EU TCF section) must grant Purpose 1 (storage/access)
/// **and** Purpose 4 (personalized ads). With no TCF data, EIDs are allowed
/// only when GDPR does not apply.
///
/// A TCF signal means TCF rules apply. In decode mode a TC signal always sets
/// `gdpr_applies`, so checking the decoded TCF first is equivalent to checking
/// `gdpr_applies` first. In [`ConsentMode::Proxy`] the TC string is not
/// decoded, so a request carrying a TC cookie has no effective TCF and GDPR
/// applies: EID writes are withheld even when Purpose 4 is granted. This
/// fails closed, matching how [`gate_eids_by_consent`] strips egress EIDs in
/// proxy mode.
#[must_use]
pub(crate) fn allows_eid_persistence(ctx: &ConsentContext) -> bool {
    match effective_tcf(ctx) {
        Some(tcf) => allows_eid_transmission(tcf),
        None => !ctx.gdpr_applies,
    }
}

/// Decide whether current-request consent permits disclosing the EC ID to a third party.
///
/// Used by creative proxy fetches and first-party click redirects. Requires
/// unexpired consent, no GPC signal in any jurisdiction, EC creation consent
/// and EID persistence consent, including TCF Purposes 1 and 4 where applicable.
#[must_use]
pub(crate) fn allows_proxy_ec_disclosure(ctx: &ConsentContext) -> bool {
    !ctx.expired && !ctx.gpc && allows_ec_creation(ctx) && allows_eid_persistence(ctx)
}

// ---------------------------------------------------------------------------
// EC consent gating
// ---------------------------------------------------------------------------

/// Returns whether a decoded signal explicitly refuses EC storage.
fn explicit_refusal(ctx: &ConsentContext) -> bool {
    effective_tcf(ctx).is_some_and(|tcf| !tcf.has_storage_consent())
        || ctx.gpc
        || ctx.gpp.as_ref().and_then(|gpp| gpp.us_opt_out) == Some(true)
        || ctx
            .us_privacy
            .as_ref()
            .is_some_and(|usp| usp.opt_out_sale == PrivacyFlag::Yes)
}

/// Determines whether Edge Cookie (EC) creation is permitted based on the
/// user's consent and detected jurisdiction.
///
/// The decision follows the jurisdiction's consent model:
///
/// - **GDPR (EU/UK)**: opt-in required — TCF Purpose 1 (store/access
///   information on a device) must be explicitly consented. If no TCF data is
///   available under GDPR, consent is assumed absent and EC is blocked.
/// - **US state privacy**: opt-out model — EC is allowed unless the user has
///   explicitly opted out via Global Privacy Control, GPP US opt-out, or
///   the US Privacy string. Explicit US opt-out signals take precedence over
///   TCF storage consent.
/// - **Non-regulated**: EC is allowed unless a decoded signal explicitly
///   refuses Purpose 1, GPC is asserted, or a US opt-out is present.
/// - **Unknown**: fail-closed — jurisdiction cannot be determined so EC is
///   blocked as a precaution.
#[must_use]
pub fn allows_ec_creation(ctx: &ConsentContext) -> bool {
    match &ctx.jurisdiction {
        jurisdiction::Jurisdiction::Gdpr => {
            // EU/UK: explicit opt-in required (TCF Purpose 1 = store/access device).
            match effective_tcf(ctx) {
                Some(tcf) => tcf.has_storage_consent(),
                None => false,
            }
        }
        jurisdiction::Jurisdiction::UsState(_) => {
            // GPC is an independent opt-out signal — it always blocks EC
            // creation regardless of other consent signals.
            if ctx.gpc {
                return false;
            }
            // Explicit US opt-out signals take precedence over TCF storage
            // consent in US-state jurisdictions.
            if ctx.gpp.as_ref().and_then(|gpp| gpp.us_opt_out) == Some(true) {
                return false;
            }
            if ctx
                .us_privacy
                .as_ref()
                .is_some_and(|usp| usp.opt_out_sale == PrivacyFlag::Yes)
            {
                return false;
            }
            // When a CMP uses TCF in the US (e.g. Didomi), respect the TCF
            // Purpose 1 decision if no explicit US opt-out signal is present.
            if let Some(tcf) = effective_tcf(ctx) {
                return tcf.has_storage_consent();
            }
            // A decoded GPP US section without an explicit refusal permits EC creation.
            if let Some(gpp) = &ctx.gpp
                && let Some(opted_out) = gpp.us_opt_out
            {
                return !opted_out;
            }
            // Check US Privacy string when no TCF decision is present.
            if let Some(usp) = &ctx.us_privacy {
                return usp.opt_out_sale != PrivacyFlag::Yes;
            }
            // Spec §6.1.1: "In regulated jurisdictions (GDPR, US state),
            // consent cookies/headers must be present for
            // allows_ec_creation() to return true." No signals = block.
            false
        }
        jurisdiction::Jurisdiction::NonRegulated => !explicit_refusal(ctx),
        // No geolocation data — cannot determine jurisdiction.
        // Fail-closed: block EC creation as a precaution.
        jurisdiction::Jurisdiction::Unknown => false,
    }
}

/// Returns `true` only when the request contains an explicit EC opt-out signal.
///
/// This is intentionally narrower than [`allows_ec_creation`]. Some requests
/// fail closed because consent cannot be verified yet (for example, missing geo
/// or missing/undecodable consent signals in a regulated jurisdiction). Those
/// cases must block *new* EC creation, but they must not be treated as an
/// authoritative withdrawal of an already-issued EC.
#[must_use]
pub fn has_explicit_ec_withdrawal(ctx: &ConsentContext) -> bool {
    match &ctx.jurisdiction {
        jurisdiction::Jurisdiction::Gdpr => {
            effective_tcf(ctx).is_some_and(|tcf| !tcf.has_storage_consent())
        }
        jurisdiction::Jurisdiction::UsState(_) => {
            if ctx.gpc {
                return true;
            }
            if ctx.gpp.as_ref().and_then(|gpp| gpp.us_opt_out) == Some(true) {
                return true;
            }
            if ctx
                .us_privacy
                .as_ref()
                .is_some_and(|usp| usp.opt_out_sale == PrivacyFlag::Yes)
            {
                return true;
            }
            if let Some(tcf) = effective_tcf(ctx) {
                return !tcf.has_storage_consent();
            }
            false
        }
        jurisdiction::Jurisdiction::NonRegulated | jurisdiction::Jurisdiction::Unknown => {
            explicit_refusal(ctx)
        }
    }
}

// ---------------------------------------------------------------------------
// Logging helpers
// ---------------------------------------------------------------------------

/// Logs a summary of the extracted consent signals.
///
/// Emits an `info`-level log line when at least one consent signal is present,
/// or a `debug`-level line when no signals were found.
fn log_consent_signals(signals: &RawConsentSignals) {
    if signals.is_empty() {
        log::debug!("No consent signals found on request");
    } else {
        log::info!("Consent signals: {signals}");
    }
}

/// Logs a one-time warning when request geolocation is unavailable.
fn log_missing_geo_warning_once() {
    if MISSING_GEO_WARNING_LOGGED.swap(true, Ordering::Relaxed) {
        return;
    }

    log::warn!(
        "Geo lookup returned no data; consent jurisdiction will be unknown and EC creation will fail closed"
    );
}

/// Derives a human-readable status label for a decoded signal.
///
/// Returns `"present"` when decoded data exists, `"decode-failed"` when only
/// the raw string exists, or `"absent"` when neither is available.
fn signal_status(decoded: bool, raw: bool) -> &'static str {
    if decoded {
        "present"
    } else if raw {
        "decode-failed"
    } else {
        "absent"
    }
}

/// Logs a structured summary of the fully-processed consent context.
fn log_consent_context(ctx: &ConsentContext) {
    if ctx.is_empty() {
        return;
    }

    let tcf_status = match (&ctx.tcf, ctx.expired) {
        (Some(_), _) => "present",
        (None, true) => "expired",
        (None, false) if ctx.raw_tc_string.is_some() => "decode-failed",
        _ => "absent",
    };

    let gpp_status = signal_status(ctx.gpp.is_some(), ctx.raw_gpp_string.is_some());
    let usp_status = signal_status(ctx.us_privacy.is_some(), ctx.raw_us_privacy.is_some());

    log::info!(
        "Consent context: jurisdiction={}, tcf={tcf_status}, gpp={gpp_status}, \
         us_privacy={usp_status}, gpc={}, gdpr_applies={}, source={:?}",
        ctx.jurisdiction,
        ctx.gpc,
        ctx.gdpr_applies,
        ctx.source,
    );
}

#[cfg(test)]
mod tests {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use edgezero_core::body::Body as EdgeBody;
    use http::Request;

    use super::{
        ConsentPipelineInput, allows_ec_creation, allows_eid_persistence,
        allows_proxy_ec_disclosure, apply_expiration_check, apply_tcf_conflict_resolution,
        build_consent_context, build_context_from_signals, consent_allows_server_side_auction,
        forwarded_gpp_fields, gate_eids_by_consent, has_explicit_ec_withdrawal,
        has_tcf_vendor_consent, settle_tcf_sources,
    };
    use crate::consent::jurisdiction::Jurisdiction;
    use crate::consent::types::{
        ConsentContext, GppConsent, PrivacyFlag, RawConsentSignals, TcfConsent, UsPrivacy,
    };
    use crate::consent_config::{ConflictMode, ConsentConfig, ConsentMode};
    use crate::constants::COOKIE_SOURCEPOINT_TCF;
    use crate::cookies::parse_cookies_to_jar;
    use crate::geo::GeoInfo;
    use std::num::NonZeroU16;

    #[test]
    fn proxy_disclosure_requires_current_consent_beyond_creation() {
        let allowed = ConsentContext {
            jurisdiction: Jurisdiction::NonRegulated,
            ..ConsentContext::default()
        };
        assert!(
            allows_proxy_ec_disclosure(&allowed),
            "should allow known non-regulated traffic"
        );
        for denied in [
            ConsentContext::default(),
            ConsentContext {
                gpc: true,
                ..allowed.clone()
            },
            ConsentContext {
                expired: true,
                ..allowed.clone()
            },
            ConsentContext {
                jurisdiction: Jurisdiction::Gdpr,
                gdpr_applies: true,
                ..ConsentContext::default()
            },
            ConsentContext {
                jurisdiction: Jurisdiction::Gdpr,
                gdpr_applies: true,
                tcf: Some(
                    TcfBuilder::new()
                        .with_storage(true)
                        .with_personalized_ads(false)
                        .build(),
                ),
                ..ConsentContext::default()
            },
        ] {
            assert!(
                !allows_proxy_ec_disclosure(&denied),
                "should withhold disclosure for denied or insufficient current consent"
            );
        }
        let gdpr_allowed = ConsentContext {
            jurisdiction: Jurisdiction::Gdpr,
            gdpr_applies: true,
            tcf: Some(
                TcfBuilder::new()
                    .with_storage(true)
                    .with_personalized_ads(true)
                    .build(),
            ),
            ..ConsentContext::default()
        };
        assert!(
            allows_proxy_ec_disclosure(&gdpr_allowed),
            "should honor affirmative storage and personalization consent"
        );
    }

    fn build_request() -> Request<EdgeBody> {
        Request::builder()
            .method("GET")
            .uri("https://example.com")
            .body(EdgeBody::empty())
            .expect("should build consent test request")
    }

    #[test]
    fn non_regulated_and_unknown_honor_each_explicit_refusal() {
        let refusals = [
            ConsentContext {
                tcf: Some(TcfBuilder::new().build()),
                ..ConsentContext::default()
            },
            ConsentContext {
                gpp: Some(GppConsent {
                    version: 1,
                    section_ids: vec![2],
                    eu_tcf: Some(TcfBuilder::new().build()),
                    us_opt_out: None,
                }),
                ..ConsentContext::default()
            },
            ConsentContext {
                gpc: true,
                ..ConsentContext::default()
            },
            ConsentContext {
                gpp: Some(GppConsent {
                    version: 1,
                    section_ids: vec![7],
                    eu_tcf: None,
                    us_opt_out: Some(true),
                }),
                ..ConsentContext::default()
            },
            ConsentContext {
                us_privacy: Some(UsPrivacy {
                    version: 1,
                    notice_given: PrivacyFlag::Yes,
                    opt_out_sale: PrivacyFlag::Yes,
                    lspa_covered: PrivacyFlag::No,
                }),
                ..ConsentContext::default()
            },
        ];
        let outcomes: Vec<_> = [Jurisdiction::NonRegulated, Jurisdiction::Unknown]
            .into_iter()
            .flat_map(|jurisdiction| {
                refusals.iter().enumerate().map(move |(index, refusal)| {
                    let ctx = ConsentContext {
                        jurisdiction: jurisdiction.clone(),
                        ..refusal.clone()
                    };
                    (
                        jurisdiction.clone(),
                        index,
                        allows_ec_creation(&ctx),
                        has_explicit_ec_withdrawal(&ctx),
                    )
                })
            })
            .collect();
        assert!(
            outcomes
                .iter()
                .all(|(_, _, mint, withdraw)| !mint && *withdraw),
            "should deny minting and withdraw for TC/GPP EU/GPC/GPP US/USP refusals: {outcomes:?}"
        );
    }

    #[test]
    fn unlisted_country_decodes_purpose_one_refusal() {
        // The synthetic TC string has zero timestamps; isolate refusal policy.
        let config = ConsentConfig {
            check_expiration: false,
            ..ConsentConfig::default()
        };
        let geo = crate::geo::GeoInfo::country_region("JP", None);
        let req = build_request();
        let jar = parse_cookies_to_jar("euconsent-v2=CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA");
        let ctx = build_consent_context(&ConsentPipelineInput {
            jar: Some(&jar),
            req: &req,
            config: &config,
            geo: Some(&geo),
        });
        assert_eq!(
            ctx.jurisdiction,
            Jurisdiction::NonRegulated,
            "should use unlisted country rules"
        );
        assert!(
            !ctx.tcf
                .as_ref()
                .expect("should decode TC string")
                .has_storage_consent(),
            "should reach Purpose 1 refusal"
        );
        assert_eq!(
            (allows_ec_creation(&ctx), has_explicit_ec_withdrawal(&ctx)),
            (false, true),
            "should deny new EC and withdraw existing EC"
        );
    }

    #[test]
    fn no_refusal_preserves_non_regulated_minting_and_unknown_cookie() {
        for jurisdiction in [Jurisdiction::NonRegulated, Jurisdiction::Unknown] {
            for tcf in [None, Some(TcfBuilder::new().with_storage(true).build())] {
                let ctx = ConsentContext {
                    jurisdiction: jurisdiction.clone(),
                    tcf,
                    ..ConsentContext::default()
                };
                assert_eq!(
                    allows_ec_creation(&ctx),
                    jurisdiction == Jurisdiction::NonRegulated,
                    "should preserve jurisdiction creation default"
                );
                assert!(
                    !has_explicit_ec_withdrawal(&ctx),
                    "should preserve existing EC without refusal"
                );
            }
        }
    }

    #[test]
    fn country_only_us_consent_requires_a_signal() {
        let config = ConsentConfig::default();
        let geo = GeoInfo::country_region("US", None);
        for (cookie, gpc, allowed, withdrawn, forwarded_usp) in [
            ("", false, false, false, None),
            ("__gpp=DBABLA~BVQqAAAAAgA.QA", false, true, false, None),
            ("__gpp=invalid", false, false, false, None),
            ("us_privacy=1YNN", false, true, false, Some("1YNN")),
            ("us_privacy=1YYN", false, false, true, Some("1YYN")),
            ("", true, false, true, Some("1YYN")),
            (
                "__gpp=DBABLA~BVQqAAAAAgA.QA",
                true,
                false,
                true,
                Some("1YYN"),
            ),
        ] {
            let mut req = build_request();
            if gpc {
                req.headers_mut()
                    .insert("sec-gpc", "1".parse().expect("should parse GPC header"));
            }
            let jar = parse_cookies_to_jar(cookie);
            let ctx = build_consent_context(&ConsentPipelineInput {
                jar: Some(&jar),
                req: &req,
                config: &config,
                geo: Some(&geo),
            });
            assert_eq!(
                ctx.jurisdiction,
                Jurisdiction::UsState("US".to_owned()),
                "should retain country-only US policy"
            );
            assert_eq!(
                allows_ec_creation(&ctx),
                allowed,
                "should gate country-only US EC for cookie {cookie:?} and GPC {gpc}"
            );
            assert_eq!(
                has_explicit_ec_withdrawal(&ctx),
                withdrawn,
                "should distinguish missing consent from withdrawal"
            );
            assert_eq!(
                ctx.raw_us_privacy.as_deref(),
                forwarded_usp,
                "should preserve or synthesize the US Privacy forwarding signal"
            );
            assert!(
                !ctx.gdpr_applies,
                "should not manufacture GDPR applicability from the US pseudo-state"
            );
            assert!(
                consent_allows_server_side_auction(&ctx),
                "should preserve US auction admission independently of EC creation"
            );
        }
    }

    /// Builder for [`TcfConsent`] test fixtures with sensible defaults.
    ///
    /// All purposes default to `false`, timestamps to `0`, and vendor lists
    /// to empty. Callers set only the fields relevant to their test.
    struct TcfBuilder {
        last_updated_ds: u64,
        purpose_consents: [bool; 24],
    }

    impl TcfBuilder {
        fn new() -> Self {
            Self {
                last_updated_ds: 0,
                purpose_consents: [false; 24],
            }
        }

        /// Sets Purpose 1 (store/access information on a device).
        fn with_storage(mut self, consented: bool) -> Self {
            self.purpose_consents[0] = consented;
            self
        }

        /// Sets Purpose 4 (personalized ads / EID transmission).
        fn with_personalized_ads(mut self, consented: bool) -> Self {
            self.purpose_consents[3] = consented;
            self
        }

        fn with_last_updated(mut self, ds: u64) -> Self {
            self.last_updated_ds = ds;
            self
        }

        fn build(self) -> TcfConsent {
            TcfConsent {
                version: 2,
                cmp_id: 1,
                cmp_version: 1,
                consent_screen: 0,
                consent_language: "EN".to_owned(),
                vendor_list_version: 1,
                tcf_policy_version: 4,
                created_ds: self.last_updated_ds,
                last_updated_ds: self.last_updated_ds,
                purpose_consents: self.purpose_consents.to_vec(),
                purpose_legitimate_interests: vec![false; 24],
                vendor_consents: Vec::new(),
                vendor_legitimate_interests: Vec::new(),
                special_feature_opt_ins: vec![false; 12],
            }
        }
    }

    #[test]
    fn tcf_vendor_consent_reads_the_effective_tcf_string() {
        let mut tcf = TcfBuilder::new().with_storage(true).build();
        tcf.vendor_consents = vec![9999];
        let context = ConsentContext {
            gdpr_applies: true,
            tcf: Some(tcf),
            ..ConsentContext::default()
        };
        let granted = NonZeroU16::new(9999).expect("should be non-zero");
        let other = NonZeroU16::new(1234).expect("should be non-zero");

        assert!(
            has_tcf_vendor_consent(&context, granted),
            "should grant consented vendor"
        );
        assert!(
            !has_tcf_vendor_consent(&context, other),
            "should deny other vendor"
        );
        assert!(
            !has_tcf_vendor_consent(&ConsentContext::default(), granted),
            "should deny when no TCF string applies"
        );
    }

    fn make_tcf(last_updated_ds: u64, allows_eids: bool) -> TcfConsent {
        TcfBuilder::new()
            .with_storage(true)
            .with_personalized_ads(allows_eids)
            .with_last_updated(last_updated_ds)
            .build()
    }

    fn make_conflicting_context(
        standalone_last_updated_ds: u64,
        standalone_allows_eids: bool,
        gpp_last_updated_ds: u64,
        gpp_allows_eids: bool,
    ) -> ConsentContext {
        ConsentContext {
            raw_tc_string: Some("standalone".to_owned()),
            raw_gpp_string: Some("gpp".to_owned()),
            gpp_section_ids: Some(vec![2]),
            gdpr_applies: true,
            tcf: Some(make_tcf(standalone_last_updated_ds, standalone_allows_eids)),
            gpp: Some(GppConsent {
                version: 1,
                section_ids: vec![2],
                eu_tcf: Some(make_tcf(gpp_last_updated_ds, gpp_allows_eids)),
                us_opt_out: None,
            }),
            ..ConsentContext::default()
        }
    }

    #[test]
    fn eid_persistence_matches_gate_eids_by_consent() {
        let gpp_only = |allows_eids: bool| GppConsent {
            version: 1,
            section_ids: vec![2],
            eu_tcf: Some(make_tcf(0, allows_eids)),
            us_opt_out: None,
        };
        let cases = [
            (
                "Purpose 1 + 4 granted",
                ConsentContext {
                    gdpr_applies: true,
                    tcf: Some(make_tcf(0, true)),
                    ..ConsentContext::default()
                },
                true,
            ),
            (
                "Purpose 1 only",
                ConsentContext {
                    gdpr_applies: true,
                    tcf: Some(make_tcf(0, false)),
                    ..ConsentContext::default()
                },
                false,
            ),
            (
                "Purpose 4 only",
                ConsentContext {
                    gdpr_applies: true,
                    tcf: Some(
                        TcfBuilder::new()
                            .with_storage(false)
                            .with_personalized_ads(true)
                            .build(),
                    ),
                    ..ConsentContext::default()
                },
                false,
            ),
            (
                "GPP EU TCF section grants Purpose 1 + 4",
                ConsentContext {
                    gdpr_applies: true,
                    gpp: Some(gpp_only(true)),
                    ..ConsentContext::default()
                },
                true,
            ),
            (
                "GPP EU TCF section denies Purpose 4",
                ConsentContext {
                    gdpr_applies: true,
                    gpp: Some(gpp_only(false)),
                    ..ConsentContext::default()
                },
                false,
            ),
            (
                "GDPR applies without TCF",
                ConsentContext {
                    gdpr_applies: true,
                    ..ConsentContext::default()
                },
                false,
            ),
            (
                "GDPR does not apply without TCF",
                ConsentContext::default(),
                true,
            ),
        ];

        for (label, ctx, expected) in cases {
            assert_eq!(
                allows_eid_persistence(&ctx),
                expected,
                "should decide EID persistence for case: {label}"
            );
            assert_eq!(
                gate_eids_by_consent(Some(vec![1_u8]), Some(&ctx)).is_some(),
                expected,
                "should match gate_eids_by_consent for case: {label}"
            );
        }
    }

    #[test]
    fn auction_allowed_for_known_non_gdpr_jurisdiction_without_tcf_signal() {
        let ctx = ConsentContext {
            jurisdiction: Jurisdiction::UsState("CA".to_owned()),
            ..ConsentContext::default()
        };

        assert!(
            consent_allows_server_side_auction(&ctx),
            "known non-GDPR jurisdiction with no EU TCF signal should allow auction"
        );
    }

    #[test]
    fn auction_fails_closed_for_gdpr_jurisdiction_without_consent() {
        let ctx = ConsentContext {
            jurisdiction: Jurisdiction::Gdpr,
            ..ConsentContext::default()
        };

        assert!(
            !consent_allows_server_side_auction(&ctx),
            "GDPR jurisdiction without a TCF signal should fail closed"
        );
    }

    #[test]
    fn auction_fails_closed_for_unknown_jurisdiction_without_consent() {
        let ctx = ConsentContext {
            jurisdiction: Jurisdiction::Unknown,
            ..ConsentContext::default()
        };

        assert!(
            !consent_allows_server_side_auction(&ctx),
            "unknown jurisdiction without a TCF signal should fail closed"
        );
    }

    #[test]
    fn auction_fails_closed_when_tcf_signal_present_without_purpose1() {
        let ctx = ConsentContext {
            jurisdiction: Jurisdiction::UsState("CA".to_owned()),
            gdpr_applies: true,
            tcf: Some(TcfBuilder::new().with_storage(false).build()),
            ..ConsentContext::default()
        };

        assert!(
            !consent_allows_server_side_auction(&ctx),
            "EU TCF signal without Purpose 1 should block auction even outside GDPR geo"
        );
    }

    #[test]
    fn auction_allowed_for_gdpr_jurisdiction_with_purpose1_consent() {
        let ctx = ConsentContext {
            jurisdiction: Jurisdiction::Gdpr,
            gdpr_applies: true,
            tcf: Some(TcfBuilder::new().with_storage(true).build()),
            ..ConsentContext::default()
        };

        assert!(
            consent_allows_server_side_auction(&ctx),
            "GDPR jurisdiction with Purpose 1 consent should allow auction"
        );
    }

    #[test]
    fn auction_allowed_with_purpose1_via_gpp_eu_tcf_section() {
        let ctx = ConsentContext {
            jurisdiction: Jurisdiction::Gdpr,
            gdpr_applies: true,
            gpp: Some(GppConsent {
                version: 1,
                section_ids: vec![2],
                eu_tcf: Some(TcfBuilder::new().with_storage(true).build()),
                us_opt_out: None,
            }),
            ..ConsentContext::default()
        };

        assert!(
            consent_allows_server_side_auction(&ctx),
            "Purpose 1 granted via GPP EU TCF section should allow auction"
        );
    }

    #[test]
    fn missing_geo_keeps_unknown_jurisdiction_and_blocks_ec_creation() {
        let req = build_request();
        let config = ConsentConfig::default();

        let ctx = build_consent_context(&ConsentPipelineInput {
            jar: None,
            req: &req,
            config: &config,
            geo: None,
        });

        assert_eq!(
            ctx.jurisdiction,
            Jurisdiction::Unknown,
            "missing geo should keep jurisdiction unknown"
        );
        assert!(
            !allows_ec_creation(&ctx),
            "missing geo should keep EC creation fail-closed"
        );
    }

    #[test]
    fn sourcepoint_tcf_mirror_uses_existing_gdpr_grant_and_withdrawal_rules() {
        // Minimal synthetic TCF v2 core segments with Purpose 1 toggled.
        let mut core = [0u8; 32];
        core[0] = 2 << 2;
        let denial = URL_SAFE_NO_PAD.encode(core);
        core[19] = 0x80;
        let grant = URL_SAFE_NO_PAD.encode(core);
        let geo = GeoInfo {
            city: None,
            country: "GB".to_owned(),
            continent: Some("EU".to_owned()),
            coordinates: Some(crate::platform::GeoCoordinates {
                latitude: 0.0,
                longitude: 0.0,
            }),
            metro_code: Some(0),
            region: None,
            asn: None,
        };
        let config = ConsentConfig {
            check_expiration: false,
            ..ConsentConfig::default()
        };
        let req = build_request();

        for (cookie, allowed, withdrawn) in [
            (format!("{COOKIE_SOURCEPOINT_TCF}={grant}"), true, false),
            (format!("{COOKIE_SOURCEPOINT_TCF}={denial}"), false, true),
            (
                format!("{COOKIE_SOURCEPOINT_TCF}={grant}; euconsent-v2={denial}"),
                false,
                true,
            ),
            (format!("{COOKIE_SOURCEPOINT_TCF}=invalid"), false, false),
        ] {
            let jar = parse_cookies_to_jar(&cookie);
            let ctx = build_consent_context(&ConsentPipelineInput {
                jar: Some(&jar),
                req: &req,
                config: &config,
                geo: Some(&geo),
            });

            assert_eq!(
                ctx.jurisdiction,
                Jurisdiction::Gdpr,
                "should classify UK geo"
            );
            assert_eq!(allows_ec_creation(&ctx), allowed, "should gate EC issuance");
            assert_eq!(
                consent_allows_server_side_auction(&ctx),
                allowed,
                "should gate auction dispatch"
            );
            assert_eq!(
                has_explicit_ec_withdrawal(&ctx),
                withdrawn,
                "should distinguish withdrawal from unavailable consent"
            );
        }
    }

    #[test]
    fn proxy_mode_marks_gdpr_when_raw_tc_exists() {
        let jar = parse_cookies_to_jar("euconsent-v2=CPXxGfAPXxGfA");
        let req = build_request();
        let config = ConsentConfig {
            mode: ConsentMode::Proxy,
            ..ConsentConfig::default()
        };

        let ctx = build_consent_context(&ConsentPipelineInput {
            jar: Some(&jar),
            req: &req,
            config: &config,
            geo: None,
        });

        assert!(
            ctx.gdpr_applies,
            "should set gdpr_applies when raw TC string is present in proxy mode"
        );
        assert_eq!(
            ctx.raw_tc_string.as_deref(),
            Some("CPXxGfAPXxGfA"),
            "should preserve raw TC string in proxy mode"
        );
        assert!(ctx.tcf.is_none(), "should skip TCF decoding in proxy mode");
    }

    #[test]
    fn proxy_mode_marks_gdpr_when_gpp_sid_contains_tcf_section() {
        let jar = parse_cookies_to_jar("__gpp_sid=2,6");
        let req = build_request();
        let config = ConsentConfig {
            mode: ConsentMode::Proxy,
            ..ConsentConfig::default()
        };

        let ctx = build_consent_context(&ConsentPipelineInput {
            jar: Some(&jar),
            req: &req,
            config: &config,
            geo: None,
        });

        assert!(
            ctx.gdpr_applies,
            "should set gdpr_applies when __gpp_sid includes section 2"
        );
    }

    #[test]
    fn marks_gdpr_when_gpp_sid_contains_tcf_section_even_if_gpp_decode_fails() {
        let signals = RawConsentSignals {
            raw_gpp_string: Some("invalid-gpp".to_owned()),
            raw_gpp_sid: Some("2,6".to_owned()),
            ..RawConsentSignals::default()
        };

        let ctx = build_context_from_signals(&signals);

        assert!(
            ctx.gdpr_applies,
            "should set gdpr_applies when section 2 exists even if __gpp decode fails"
        );
    }

    #[test]
    fn conflict_resolution_restrictive_prefers_denial() {
        let mut ctx = make_conflicting_context(10, true, 20, false);
        let config = ConsentConfig::default();

        apply_tcf_conflict_resolution(&mut ctx, &config);

        let tcf = ctx
            .tcf
            .expect("should keep an effective TCF after resolution");
        assert!(
            !tcf.has_personalized_ads_consent(),
            "restrictive mode should choose the denying signal"
        );
    }

    #[test]
    fn conflict_resolution_permissive_prefers_grant() {
        let mut ctx = make_conflicting_context(10, true, 20, false);
        let mut config = ConsentConfig::default();
        config.conflict_resolution.mode = ConflictMode::Permissive;

        apply_tcf_conflict_resolution(&mut ctx, &config);

        let tcf = ctx
            .tcf
            .expect("should keep an effective TCF after resolution");
        assert!(
            tcf.has_personalized_ads_consent(),
            "permissive mode should choose the granting signal"
        );
    }

    #[test]
    fn conflict_resolution_newest_prefers_fresher_signal() {
        let mut ctx = make_conflicting_context(2 * super::DECISECONDS_PER_DAY, true, 0, false);
        let mut config = ConsentConfig::default();
        config.conflict_resolution.mode = ConflictMode::Newest;
        config.conflict_resolution.freshness_threshold_days = 1;

        apply_tcf_conflict_resolution(&mut ctx, &config);

        let tcf = ctx
            .tcf
            .expect("should keep an effective TCF after resolution");
        assert!(
            tcf.has_personalized_ads_consent(),
            "newest mode should pick the signal that is newer than threshold"
        );
    }

    #[test]
    fn expiration_clears_gpp_embedded_tcf() {
        let mut ctx = ConsentContext {
            raw_gpp_string: Some("DBACNY".to_owned()),
            gpp_section_ids: Some(vec![2]),
            gdpr_applies: true,
            gpp: Some(GppConsent {
                version: 1,
                section_ids: vec![2],
                eu_tcf: Some(make_tcf(0, true)),
                us_opt_out: None,
            }),
            ..ConsentContext::default()
        };
        let config = ConsentConfig {
            max_consent_age_days: 0,
            ..ConsentConfig::default()
        };

        apply_expiration_check(&mut ctx, &config);

        assert!(ctx.expired, "should mark embedded TCF as expired");
        assert!(
            ctx.gpp.as_ref().is_some_and(|g| g.eu_tcf.is_none()),
            "should clear decoded GPP embedded TCF when expired"
        );
        assert!(
            ctx.gdpr_applies,
            "should keep gdpr_applies true when raw EU TCF signal is still present"
        );
    }

    #[test]
    fn expired_standalone_tcf_falls_back_to_fresh_agreeing_gpp_tcf() {
        // Arrange: an EU visitor whose standalone `euconsent-v2` is decades old
        // while the GPP-embedded TCF is fresh; both grant the same purposes, so
        // conflict resolution keeps the standalone string as the effective TCF.
        let mut ctx = make_conflicting_context(0, true, super::now_deciseconds(), true);
        ctx.jurisdiction = Jurisdiction::Gdpr;
        let config = ConsentConfig::default();

        // Act
        settle_tcf_sources(&mut ctx, &config);

        // Assert
        assert!(
            ctx.gpp.as_ref().is_some_and(|gpp| gpp.eu_tcf.is_some()),
            "should keep the fresh GPP-embedded TCF when only the standalone TCF expired"
        );
        assert!(
            allows_ec_creation(&ctx),
            "should allow EC creation from the fresh GPP-embedded TCF storage consent"
        );
    }

    // -----------------------------------------------------------------------
    // #1823: conflicts on storage consent, and per-source expiry
    // -----------------------------------------------------------------------

    const EXPIRED_DS: u64 = 0;

    fn tcf_with(storage: bool, personalized_ads: bool, last_updated_ds: u64) -> TcfConsent {
        TcfBuilder::new()
            .with_storage(storage)
            .with_personalized_ads(personalized_ads)
            .with_last_updated(last_updated_ds)
            .build()
    }

    /// A GDPR-jurisdiction context with both a standalone and a GPP TCF source.
    fn two_source_context(standalone: TcfConsent, gpp: TcfConsent) -> ConsentContext {
        ConsentContext {
            raw_tc_string: Some("standalone".to_owned()),
            raw_gpp_string: Some("gpp".to_owned()),
            gpp_section_ids: Some(vec![2]),
            gdpr_applies: true,
            jurisdiction: Jurisdiction::Gdpr,
            tcf: Some(standalone),
            gpp: Some(GppConsent {
                version: 1,
                section_ids: vec![2],
                eu_tcf: Some(gpp),
                us_opt_out: None,
            }),
            ..ConsentContext::default()
        }
    }

    fn config_with_mode(mode: ConflictMode) -> ConsentConfig {
        let mut config = ConsentConfig::default();
        config.conflict_resolution.mode = mode;
        config
    }

    fn effective_storage(ctx: &ConsentContext) -> Option<bool> {
        super::effective_tcf(ctx).map(TcfConsent::has_storage_consent)
    }

    #[test]
    fn tcf_consent_level_orders_every_purpose_combination() {
        use super::TcfConsentLevel::{RefusesStorage, StorageAndEids, StorageOnly};

        let cases = [
            (false, false, RefusesStorage),
            (false, true, RefusesStorage),
            (true, false, StorageOnly),
            (true, true, StorageAndEids),
        ];
        for (storage, personalized_ads, expected) in cases {
            assert_eq!(
                super::tcf_consent_level(&tcf_with(storage, personalized_ads, 0)),
                expected,
                "should classify P1={storage} P4={personalized_ads}"
            );
        }
        assert!(
            RefusesStorage < StorageOnly && StorageOnly < StorageAndEids,
            "should order levels from most to least restrictive"
        );
    }

    #[test]
    fn restrictive_conflict_picks_gpp_storage_refusal_over_standalone_storage_only() {
        let now = super::now_deciseconds();
        let mut ctx = two_source_context(tcf_with(true, false, now), tcf_with(false, false, now));

        settle_tcf_sources(&mut ctx, &ConsentConfig::default());

        assert_eq!(
            effective_storage(&ctx),
            Some(false),
            "should treat a storage disagreement as a conflict and pick the GPP refusal"
        );
        assert!(
            !allows_ec_creation(&ctx),
            "should refuse EC creation when the GPP string refuses storage"
        );
        assert!(
            has_explicit_ec_withdrawal(&ctx),
            "should withdraw a held EC when the GPP string refuses storage"
        );
        assert!(
            !consent_allows_server_side_auction(&ctx),
            "should block the server-side auction when the GPP string refuses storage"
        );
    }

    #[test]
    fn permissive_conflict_picks_gpp_storage_only_over_standalone_refusal() {
        let now = super::now_deciseconds();
        let mut ctx = two_source_context(tcf_with(false, false, now), tcf_with(true, false, now));

        settle_tcf_sources(&mut ctx, &config_with_mode(ConflictMode::Permissive));

        assert_eq!(
            effective_storage(&ctx),
            Some(true),
            "should treat a storage disagreement as a conflict and pick the GPP grant"
        );
        assert!(
            allows_ec_creation(&ctx),
            "should allow EC creation from the granting GPP string"
        );
    }

    /// Storage-only versus storage-refusing pairs, in both directions. The two
    /// sources differ on Purpose 1, so the effective storage value names the
    /// source that won.
    #[test]
    fn storage_conflict_selects_the_expected_source_in_every_mode() {
        let now = super::now_deciseconds();
        let older = now - 60 * super::DECISECONDS_PER_DAY;
        let cases = [
            // (mode, standalone P1, standalone updated, GPP P1, GPP updated, expected P1, case)
            (
                ConflictMode::Restrictive,
                false,
                now,
                true,
                now,
                false,
                "restrictive keeps the stricter standalone",
            ),
            (
                ConflictMode::Permissive,
                true,
                now,
                false,
                now,
                true,
                "permissive keeps the granting standalone",
            ),
            (
                ConflictMode::Newest,
                true,
                now,
                false,
                now,
                false,
                "newest inside threshold picks the GPP refusal",
            ),
            (
                ConflictMode::Newest,
                false,
                now,
                true,
                now,
                false,
                "newest inside threshold keeps the standalone refusal",
            ),
            (
                ConflictMode::Newest,
                true,
                older,
                false,
                now,
                false,
                "newest picks the newer GPP refusal",
            ),
            (
                ConflictMode::Newest,
                false,
                older,
                true,
                now,
                true,
                "newest picks the newer GPP grant",
            ),
            (
                ConflictMode::Newest,
                true,
                now,
                false,
                older,
                true,
                "newest keeps the newer standalone grant",
            ),
            (
                ConflictMode::Newest,
                false,
                now,
                true,
                older,
                false,
                "newest keeps the newer standalone refusal",
            ),
        ];
        for (mode, standalone_p1, standalone_ds, gpp_p1, gpp_ds, expected, case) in cases {
            let mut ctx = two_source_context(
                tcf_with(standalone_p1, false, standalone_ds),
                tcf_with(gpp_p1, false, gpp_ds),
            );

            settle_tcf_sources(&mut ctx, &config_with_mode(mode));

            assert_eq!(
                effective_storage(&ctx),
                Some(expected),
                "should hold: {case}"
            );
        }
    }

    #[test]
    fn expired_gpp_tcf_never_replaces_fresh_standalone() {
        let now = super::now_deciseconds();
        let mut ctx = two_source_context(
            tcf_with(true, true, now),
            tcf_with(false, false, EXPIRED_DS),
        );

        settle_tcf_sources(&mut ctx, &ConsentConfig::default());

        assert!(
            ctx.tcf
                .as_ref()
                .is_some_and(TcfConsent::has_personalized_ads_consent),
            "should keep the fresh standalone string as the effective TCF"
        );
        assert!(
            ctx.gpp.as_ref().is_some_and(|gpp| gpp.eu_tcf.is_none()),
            "should drop the expired GPP string"
        );
        assert!(!ctx.expired, "should not mark the context expired");
        assert!(
            allows_proxy_ec_disclosure(&ctx),
            "should keep proxy disclosure available from the fresh standalone string"
        );
    }

    #[test]
    fn expired_standalone_tcf_never_replaces_fresh_gpp() {
        let now = super::now_deciseconds();
        let mut ctx = two_source_context(
            tcf_with(false, false, EXPIRED_DS),
            tcf_with(true, true, now),
        );

        settle_tcf_sources(&mut ctx, &ConsentConfig::default());

        assert!(
            super::effective_tcf(&ctx).is_some_and(TcfConsent::has_personalized_ads_consent),
            "should use the fresh GPP string as the effective TCF"
        );
        assert!(!ctx.expired, "should not mark the context expired");
        assert!(
            allows_proxy_ec_disclosure(&ctx),
            "should keep proxy disclosure available from the fresh GPP string"
        );
    }

    #[test]
    fn both_tcf_sources_expired_marks_context_expired() {
        let mut ctx = two_source_context(
            tcf_with(true, true, EXPIRED_DS),
            tcf_with(true, true, EXPIRED_DS),
        );

        settle_tcf_sources(&mut ctx, &ConsentConfig::default());

        assert!(
            super::effective_tcf(&ctx).is_none(),
            "should drop both expired sources"
        );
        assert!(ctx.expired, "should mark the context expired");
        assert!(
            ctx.gdpr_applies,
            "should keep gdpr_applies while the raw EU TCF signals remain"
        );
    }

    #[test]
    fn expiration_check_drops_expired_gpp_beside_fresh_standalone() {
        let now = super::now_deciseconds();
        let mut ctx =
            two_source_context(tcf_with(true, true, now), tcf_with(true, true, EXPIRED_DS));

        apply_expiration_check(&mut ctx, &ConsentConfig::default());

        assert!(
            ctx.gpp.as_ref().is_some_and(|gpp| gpp.eu_tcf.is_none()),
            "should drop the expired GPP string even when the standalone string is fresh"
        );
        assert!(ctx.tcf.is_some(), "should keep the fresh standalone string");
        assert!(!ctx.expired, "should not mark the context expired");
    }

    // -----------------------------------------------------------------------
    // allows_ec_creation tests
    // -----------------------------------------------------------------------

    /// Helper: builds a TCF consent with configurable Purpose 1 (storage).
    fn make_tcf_with_storage(has_storage: bool) -> TcfConsent {
        TcfBuilder::new().with_storage(has_storage).build()
    }

    #[test]
    fn gate_eids_by_consent_strips_every_eid_when_personalization_is_denied() {
        let context = ConsentContext {
            jurisdiction: Jurisdiction::Gdpr,
            gdpr_applies: true,
            tcf: Some(
                TcfBuilder::new()
                    .with_storage(true)
                    .with_personalized_ads(false)
                    .build(),
            ),
            ..ConsentContext::default()
        };

        // Gating is all-or-nothing across sources; LiveRamp is included here as
        // the case that motivated this coverage, not as a special case.
        let gated = gate_eids_by_consent(
            Some(vec![
                ("liveramp.com", "opaque-test-envelope"),
                ("sharedid.org", "shared-test-id"),
            ]),
            Some(&context),
        );

        assert!(
            gated.is_none(),
            "should remove every EID when personalization consent is denied"
        );
    }

    #[test]
    fn ec_allowed_gdpr_with_storage_consent() {
        let ctx = ConsentContext {
            jurisdiction: Jurisdiction::Gdpr,
            tcf: Some(make_tcf_with_storage(true)),
            gdpr_applies: true,
            ..ConsentContext::default()
        };
        assert!(
            allows_ec_creation(&ctx),
            "GDPR + TCF Purpose 1 consented should allow EC"
        );
    }

    #[test]
    fn ec_blocked_gdpr_without_storage_consent() {
        let ctx = ConsentContext {
            jurisdiction: Jurisdiction::Gdpr,
            tcf: Some(make_tcf_with_storage(false)),
            gdpr_applies: true,
            ..ConsentContext::default()
        };
        assert!(
            !allows_ec_creation(&ctx),
            "GDPR + TCF Purpose 1 not consented should block EC"
        );
    }

    #[test]
    fn ec_blocked_gdpr_no_tcf_data() {
        let ctx = ConsentContext {
            jurisdiction: Jurisdiction::Gdpr,
            tcf: None,
            gpp: None,
            gdpr_applies: true,
            ..ConsentContext::default()
        };
        assert!(
            !allows_ec_creation(&ctx),
            "GDPR with no TCF data should block EC"
        );
    }

    #[test]
    fn ec_allowed_gdpr_via_gpp_embedded_tcf() {
        let ctx = ConsentContext {
            jurisdiction: Jurisdiction::Gdpr,
            tcf: None,
            gpp: Some(GppConsent {
                version: 1,
                section_ids: vec![2],
                eu_tcf: Some(make_tcf_with_storage(true)),
                us_opt_out: None,
            }),
            gdpr_applies: true,
            ..ConsentContext::default()
        };
        assert!(
            allows_ec_creation(&ctx),
            "GDPR + GPP embedded TCF with P1 consent should allow EC"
        );
    }

    #[test]
    fn ec_allowed_us_state_no_optout() {
        let ctx = ConsentContext {
            jurisdiction: Jurisdiction::UsState("CA".to_owned()),
            us_privacy: Some(UsPrivacy {
                version: 1,
                notice_given: PrivacyFlag::Yes,
                opt_out_sale: PrivacyFlag::No,
                lspa_covered: PrivacyFlag::NotApplicable,
            }),
            ..ConsentContext::default()
        };
        assert!(
            allows_ec_creation(&ctx),
            "US state + no opt-out should allow EC"
        );
    }

    #[test]
    fn ec_blocked_us_state_opted_out() {
        let ctx = ConsentContext {
            jurisdiction: Jurisdiction::UsState("CA".to_owned()),
            us_privacy: Some(UsPrivacy {
                version: 1,
                notice_given: PrivacyFlag::Yes,
                opt_out_sale: PrivacyFlag::Yes,
                lspa_covered: PrivacyFlag::NotApplicable,
            }),
            ..ConsentContext::default()
        };
        assert!(
            !allows_ec_creation(&ctx),
            "US state + opt-out should block EC"
        );
    }

    #[test]
    fn ec_blocked_us_state_gpc_implies_optout() {
        let ctx = ConsentContext {
            jurisdiction: Jurisdiction::UsState("CA".to_owned()),
            us_privacy: None,
            gpc: true,
            ..ConsentContext::default()
        };
        assert!(
            !allows_ec_creation(&ctx),
            "US state + GPC=true with no US Privacy string should block EC"
        );
    }

    #[test]
    fn ec_blocked_us_state_no_signals() {
        let ctx = ConsentContext {
            jurisdiction: Jurisdiction::UsState("CA".to_owned()),
            us_privacy: None,
            gpc: false,
            ..ConsentContext::default()
        };
        assert!(
            !allows_ec_creation(&ctx),
            "US state + no consent signals should block EC (spec \u{a7}6.1.1: fail-closed)"
        );
    }

    #[test]
    fn ec_allowed_non_regulated() {
        let ctx = ConsentContext {
            jurisdiction: Jurisdiction::NonRegulated,
            ..ConsentContext::default()
        };
        assert!(
            allows_ec_creation(&ctx),
            "non-regulated jurisdiction should always allow EC"
        );
    }

    #[test]
    fn ec_blocked_unknown_jurisdiction() {
        let ctx = ConsentContext {
            jurisdiction: Jurisdiction::Unknown,
            ..ConsentContext::default()
        };
        assert!(
            !allows_ec_creation(&ctx),
            "unknown jurisdiction should block EC (fail-closed when geo unavailable)"
        );
        assert!(
            !has_explicit_ec_withdrawal(&ctx),
            "unknown jurisdiction should not be treated as an explicit withdrawal"
        );
    }

    #[test]
    fn ec_blocked_us_state_gpc_overrides_us_privacy() {
        let ctx = ConsentContext {
            jurisdiction: Jurisdiction::UsState("CA".to_owned()),
            us_privacy: Some(UsPrivacy {
                version: 1,
                notice_given: PrivacyFlag::Yes,
                opt_out_sale: PrivacyFlag::No,
                lspa_covered: PrivacyFlag::NotApplicable,
            }),
            gpc: true,
            ..ConsentContext::default()
        };
        assert!(
            !allows_ec_creation(&ctx),
            "GPC=true should block EC even when US Privacy says no opt-out"
        );
        assert!(
            has_explicit_ec_withdrawal(&ctx),
            "GPC=true should be treated as an explicit withdrawal signal"
        );
    }

    #[test]
    fn ec_us_privacy_not_applicable_allows_ec() {
        let ctx = ConsentContext {
            jurisdiction: Jurisdiction::UsState("VA".to_owned()),
            us_privacy: Some(UsPrivacy {
                version: 1,
                notice_given: PrivacyFlag::NotApplicable,
                opt_out_sale: PrivacyFlag::NotApplicable,
                lspa_covered: PrivacyFlag::NotApplicable,
            }),
            ..ConsentContext::default()
        };
        assert!(
            allows_ec_creation(&ctx),
            "US Privacy with opt_out=N/A should allow EC"
        );
    }

    #[test]
    fn ec_allowed_us_state_tcf_with_storage_consent() {
        let ctx = ConsentContext {
            jurisdiction: Jurisdiction::UsState("TN".to_owned()),
            tcf: Some(make_tcf_with_storage(true)),
            ..ConsentContext::default()
        };
        assert!(
            allows_ec_creation(&ctx),
            "US state + TCF Purpose 1 consented should allow EC (Didomi-style CMP)"
        );
    }

    #[test]
    fn ec_blocked_us_state_tcf_without_storage_consent() {
        let ctx = ConsentContext {
            jurisdiction: Jurisdiction::UsState("TN".to_owned()),
            tcf: Some(make_tcf_with_storage(false)),
            ..ConsentContext::default()
        };
        assert!(
            !allows_ec_creation(&ctx),
            "US state + TCF Purpose 1 denied should block EC"
        );
    }

    #[test]
    fn ec_blocked_us_state_gpc_overrides_tcf() {
        let ctx = ConsentContext {
            jurisdiction: Jurisdiction::UsState("TN".to_owned()),
            tcf: Some(make_tcf_with_storage(true)),
            gpc: true,
            ..ConsentContext::default()
        };
        assert!(
            !allows_ec_creation(&ctx),
            "GPC should block EC even when TCF grants storage consent in US state"
        );
    }

    #[test]
    fn ec_blocked_us_state_us_privacy_opt_out_overrides_tcf() {
        let ctx = ConsentContext {
            jurisdiction: Jurisdiction::UsState("CA".to_owned()),
            tcf: Some(make_tcf_with_storage(true)),
            us_privacy: Some(UsPrivacy {
                version: 1,
                notice_given: PrivacyFlag::Yes,
                opt_out_sale: PrivacyFlag::Yes,
                lspa_covered: PrivacyFlag::NotApplicable,
            }),
            ..ConsentContext::default()
        };
        assert!(
            !allows_ec_creation(&ctx),
            "US Privacy opt-out should take priority over TCF consent"
        );
        assert!(
            has_explicit_ec_withdrawal(&ctx),
            "US Privacy opt-out should be treated as an explicit withdrawal"
        );
    }

    #[test]
    fn ec_allowed_us_state_gpp_no_us_opt_out() {
        let ctx = ConsentContext {
            jurisdiction: Jurisdiction::UsState("TN".to_owned()),
            gpp: Some(GppConsent {
                version: 1,
                section_ids: vec![7],
                eu_tcf: None,
                us_opt_out: Some(false),
            }),
            ..ConsentContext::default()
        };
        assert!(
            allows_ec_creation(&ctx),
            "should allow EC when the GPP US opt-out aggregate is false"
        );
    }

    #[test]
    fn ec_blocked_us_state_gpp_us_opted_out() {
        let ctx = ConsentContext {
            jurisdiction: Jurisdiction::UsState("TN".to_owned()),
            gpp: Some(GppConsent {
                version: 1,
                section_ids: vec![7],
                eu_tcf: None,
                us_opt_out: Some(true),
            }),
            ..ConsentContext::default()
        };
        assert!(
            !allows_ec_creation(&ctx),
            "should block EC when the GPP US opt-out aggregate is true"
        );
        assert!(
            has_explicit_ec_withdrawal(&ctx),
            "GPP US opt-out should be treated as an explicit withdrawal"
        );
    }

    #[test]
    fn ec_blocked_us_state_gpc_overrides_gpp_us() {
        let ctx = ConsentContext {
            jurisdiction: Jurisdiction::UsState("TN".to_owned()),
            gpc: true,
            gpp: Some(GppConsent {
                version: 1,
                section_ids: vec![7],
                eu_tcf: None,
                us_opt_out: Some(false),
            }),
            ..ConsentContext::default()
        };
        assert!(
            !allows_ec_creation(&ctx),
            "GPC should block EC even when GPP US says no opt-out"
        );
    }

    #[test]
    fn ec_us_state_gpp_us_opt_out_overrides_tcf() {
        let ctx = ConsentContext {
            jurisdiction: Jurisdiction::UsState("TN".to_owned()),
            tcf: Some(make_tcf_with_storage(true)),
            gpp: Some(GppConsent {
                version: 1,
                section_ids: vec![7],
                eu_tcf: None,
                us_opt_out: Some(true),
            }),
            ..ConsentContext::default()
        };
        assert!(
            !allows_ec_creation(&ctx),
            "GPP US opt-out should take priority over TCF consent"
        );
        assert!(
            has_explicit_ec_withdrawal(&ctx),
            "GPP US opt-out should be treated as an explicit withdrawal"
        );
    }

    #[test]
    fn ec_us_state_us_privacy_opt_out_overrides_gpp_non_opt_out() {
        let ctx = ConsentContext {
            jurisdiction: Jurisdiction::UsState("TN".to_owned()),
            gpp: Some(GppConsent {
                version: 1,
                section_ids: vec![7],
                eu_tcf: None,
                us_opt_out: Some(false),
            }),
            us_privacy: Some(UsPrivacy {
                version: 1,
                notice_given: PrivacyFlag::Yes,
                opt_out_sale: PrivacyFlag::Yes,
                lspa_covered: PrivacyFlag::NotApplicable,
            }),
            ..ConsentContext::default()
        };
        assert!(
            !allows_ec_creation(&ctx),
            "US Privacy opt-out should block EC even when GPP US has no sale opt-out"
        );
        assert!(
            has_explicit_ec_withdrawal(&ctx),
            "US Privacy opt-out should be treated as an explicit withdrawal"
        );
    }

    #[test]
    fn ec_us_state_gpp_no_us_section_falls_through_to_us_privacy() {
        let ctx = ConsentContext {
            jurisdiction: Jurisdiction::UsState("CA".to_owned()),
            gpp: Some(GppConsent {
                version: 1,
                section_ids: vec![2],
                eu_tcf: None,
                us_opt_out: None,
            }),
            us_privacy: Some(UsPrivacy {
                version: 1,
                notice_given: PrivacyFlag::Yes,
                opt_out_sale: PrivacyFlag::No,
                lspa_covered: PrivacyFlag::NotApplicable,
            }),
            ..ConsentContext::default()
        };
        assert!(
            allows_ec_creation(&ctx),
            "GPP without US section should fall through to us_privacy"
        );
    }

    #[test]
    fn us_request_with_tcf_and_usnat_header_uses_only_applicable_usnat() {
        let gpp_string = super::gpp::tests::gpp_with_sections(&[
            (2, "CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
            (7, "BVQqAAAAAgA.QA"),
        ]);
        let signals = RawConsentSignals {
            raw_gpp_string: Some(gpp_string),
            raw_gpp_sid: Some("7".to_owned()),
            ..RawConsentSignals::default()
        };

        let mut ctx = build_context_from_signals(&signals);
        ctx.jurisdiction = Jurisdiction::UsState("CA".to_owned());

        assert_eq!(
            ctx.applicable_sections,
            Some(vec![7]),
            "should preserve parsed applicable_sections"
        );
        assert_eq!(
            ctx.gpp_section_ids,
            Some(vec![7]),
            "should resolve gpp_section_ids from __gpp_sid instead of header"
        );
        assert!(
            !ctx.gdpr_applies,
            "should not set gdpr_applies when section 2 is not applicable"
        );
        assert!(
            ctx.gpp.as_ref().is_some_and(|g| g.eu_tcf.is_none()),
            "should not decode EU TCF when section 2 is not applicable"
        );
        assert_eq!(
            ctx.gpp.as_ref().and_then(|g| g.us_opt_out),
            Some(false),
            "should evaluate only US National section 7"
        );
        assert!(
            consent_allows_server_side_auction(&ctx),
            "US request with __gpp_sid=7 should not hit GDPR auction gate"
        );
        assert!(
            allows_eid_persistence(&ctx),
            "US request with __gpp_sid=7 should not hit GDPR EID gate"
        );
        assert!(
            allows_ec_creation(&ctx),
            "US request with non-opt-out section 7 should allow EC creation"
        );
        assert!(
            !has_explicit_ec_withdrawal(&ctx),
            "US request with non-opt-out section 7 should not withdraw EC"
        );
    }

    #[test]
    fn us_request_with_multi_us_header_uses_only_applicable_us_section() {
        let gpp_string =
            super::gpp::tests::gpp_with_sections(&[(7, "BVQqAAAAAgA.QA"), (9, "BVVVVVVVVWA.AA")]);

        let mut allow_ctx = build_context_from_signals(&RawConsentSignals {
            raw_gpp_string: Some(gpp_string.clone()),
            raw_gpp_sid: Some("7".to_owned()),
            ..RawConsentSignals::default()
        });
        allow_ctx.jurisdiction = Jurisdiction::UsState("CA".to_owned());
        assert_eq!(allow_ctx.gpp_section_ids, Some(vec![7]));
        assert_eq!(
            allow_ctx.gpp.as_ref().and_then(|g| g.us_opt_out),
            Some(false),
            "applicable section 7 should ignore opted-out section 9"
        );
        assert!(
            allows_ec_creation(&allow_ctx),
            "applicable non-opt-out section 7 should allow EC creation"
        );
        assert!(
            !has_explicit_ec_withdrawal(&allow_ctx),
            "applicable non-opt-out section 7 should not withdraw EC"
        );

        let mut block_ctx = build_context_from_signals(&RawConsentSignals {
            raw_gpp_string: Some(gpp_string),
            raw_gpp_sid: Some("9".to_owned()),
            ..RawConsentSignals::default()
        });
        block_ctx.jurisdiction = Jurisdiction::UsState("VA".to_owned());
        assert_eq!(block_ctx.gpp_section_ids, Some(vec![9]));
        assert_eq!(
            block_ctx.gpp.as_ref().and_then(|g| g.us_opt_out),
            Some(true),
            "applicable section 9 should report opt-out"
        );
        assert!(
            !allows_ec_creation(&block_ctx),
            "applicable opted-out section 9 should block EC creation"
        );
        assert!(
            has_explicit_ec_withdrawal(&block_ctx),
            "applicable opted-out section 9 should signal explicit withdrawal"
        );
    }

    #[test]
    fn gpp_sid_minus_one_lets_geolocation_decide_without_gpp_signal() {
        let gpp_string = super::gpp::tests::gpp_with_sections(&[
            (2, "CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
            (9, "BVVVVVVVVWA.AA"),
        ]);
        let signals = RawConsentSignals {
            raw_gpp_string: Some(gpp_string),
            raw_gpp_sid: Some("-1".to_owned()),
            ..RawConsentSignals::default()
        };

        let base_ctx = build_context_from_signals(&signals);
        assert_eq!(base_ctx.applicable_sections, Some(vec![-1]));
        assert_eq!(base_ctx.gpp_section_ids, Some(vec![-1]));
        assert!(
            !base_ctx.gdpr_applies,
            "[-1] should not mark GDPR applicable"
        );
        assert!(
            base_ctx.gpp.as_ref().is_some_and(|g| g.eu_tcf.is_none()),
            "[-1] should omit GPP EU TCF"
        );
        assert_eq!(
            base_ctx.gpp.as_ref().and_then(|g| g.us_opt_out),
            None,
            "[-1] should omit GPP US opt-out"
        );

        let non_regulated = ConsentContext {
            jurisdiction: Jurisdiction::NonRegulated,
            ..base_ctx.clone()
        };
        assert!(
            allows_ec_creation(&non_regulated),
            "NonRegulated geo with [-1] should allow EC creation"
        );
        assert!(
            consent_allows_server_side_auction(&non_regulated),
            "NonRegulated geo with [-1] should allow server-side auction"
        );

        let us_state = ConsentContext {
            jurisdiction: Jurisdiction::UsState("CA".to_owned()),
            ..base_ctx.clone()
        };
        assert!(
            !allows_ec_creation(&us_state),
            "UsState geo with [-1] and no other signal should fail closed"
        );
        assert!(
            !has_explicit_ec_withdrawal(&us_state),
            "UsState geo with [-1] should not treat ignored section 9 as withdrawal"
        );

        let gdpr = ConsentContext {
            jurisdiction: Jurisdiction::Gdpr,
            ..base_ctx
        };
        assert!(
            !allows_ec_creation(&gdpr),
            "Gdpr geo with [-1] and no standalone TCF should fail closed"
        );
        assert!(
            !consent_allows_server_side_auction(&gdpr),
            "Gdpr geo with [-1] and no standalone TCF should block auction"
        );
    }

    #[test]
    fn gpp_sid_zero_and_absent_fall_back_to_header() {
        let gpp_string = super::gpp::tests::gpp_with_sections(&[
            (2, "CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
            (7, "BVQqAAAAAgA.QA"),
        ]);

        for (raw_gpp_sid, expected_applicable) in
            [(Some("0".to_owned()), Some(vec![0])), (None, None)]
        {
            let signals = RawConsentSignals {
                raw_gpp_string: Some(gpp_string.clone()),
                raw_gpp_sid,
                ..RawConsentSignals::default()
            };

            let ctx = build_context_from_signals(&signals);
            assert_eq!(
                ctx.applicable_sections, expected_applicable,
                "should retain raw parsed applicable_sections"
            );
            assert_eq!(
                ctx.gpp_section_ids,
                Some(vec![2, 7]),
                "should fall back to decoded GPP header section IDs"
            );
            assert!(
                ctx.gdpr_applies,
                "header fallback with section 2 should set gdpr_applies"
            );
            assert!(
                ctx.gpp.as_ref().is_some_and(|g| g.eu_tcf.is_some()),
                "header fallback should decode EU TCF"
            );
            assert_eq!(
                ctx.gpp.as_ref().and_then(|g| g.us_opt_out),
                Some(false),
                "header fallback should evaluate US section"
            );
        }
    }

    #[test]
    fn forwarded_gpp_fields_omit_sections_that_contradict_gdpr() {
        let context =
            |jurisdiction: Jurisdiction, gdpr_applies: bool, sections: Vec<i32>| ConsentContext {
                jurisdiction,
                gdpr_applies,
                raw_gpp_string: Some("DBA_example".to_owned()),
                gpp_section_ids: Some(sections),
                ..ConsentContext::default()
            };

        let conflicting = context(Jurisdiction::Gdpr, true, vec![7]);
        let with_tcf = context(Jurisdiction::Gdpr, true, vec![2, 7]);
        let us_state = context(Jurisdiction::UsState("CA".to_owned()), true, vec![7]);
        let no_gdpr = context(Jurisdiction::NonRegulated, false, vec![-1]);

        assert_eq!(
            forwarded_gpp_fields(&conflicting),
            (None, None),
            "should omit GPP fields whose sections exclude TCF EU next to gdpr=1"
        );
        assert_eq!(
            forwarded_gpp_fields(&with_tcf),
            (Some("DBA_example"), Some(&[2, 7][..])),
            "should keep GPP fields that include TCF EU"
        );
        assert_eq!(
            forwarded_gpp_fields(&us_state),
            (Some("DBA_example"), Some(&[7][..])),
            "should keep the US-state GPP signal"
        );
        assert_eq!(
            forwarded_gpp_fields(&no_gdpr),
            (Some("DBA_example"), Some(&[-1][..])),
            "should forward -1 when GDPR does not apply"
        );
    }

    #[test]
    fn undecodable_gpp_handles_zero_and_contradictory_sentinels() {
        let zero_ctx = build_context_from_signals(&RawConsentSignals {
            raw_gpp_string: Some("invalid-gpp".to_owned()),
            raw_gpp_sid: Some("0".to_owned()),
            ..RawConsentSignals::default()
        });
        assert_eq!(zero_ctx.applicable_sections, Some(vec![0]));
        assert_eq!(
            zero_ctx.gpp_section_ids, None,
            "the [0] stub with undecodable __gpp should forward no section list"
        );
        assert!(!zero_ctx.gdpr_applies);

        let mixed_ctx = build_context_from_signals(&RawConsentSignals {
            raw_gpp_string: Some("invalid-gpp".to_owned()),
            raw_gpp_sid: Some("-1,0".to_owned()),
            ..RawConsentSignals::default()
        });
        assert_eq!(mixed_ctx.applicable_sections, Some(vec![-1, 0]));
        assert_eq!(
            mixed_ctx.gpp_section_ids, None,
            "contradictory [-1, 0] with undecodable __gpp should resolve to None"
        );
        assert!(!mixed_ctx.gdpr_applies);
    }

    #[test]
    fn proxy_mode_normalizes_gpp_sid_like_decode_mode() {
        let req = build_request();
        let config = ConsentConfig {
            mode: ConsentMode::Proxy,
            ..ConsentConfig::default()
        };

        for (cookie, expected_applicable, expected_sids, expected_gdpr) in [
            ("__gpp_sid=-1", Some(vec![-1]), Some(vec![-1]), false),
            ("__gpp_sid=0", Some(vec![0]), None, false),
            ("__gpp_sid=7", Some(vec![7]), Some(vec![7]), false),
            ("__gpp_sid=2,6", Some(vec![2, 6]), Some(vec![2, 6]), true),
            ("__gpp_sid=-1,7", Some(vec![-1, 7]), Some(vec![7]), false),
            ("__gpp_sid=-1,2", Some(vec![-1, 2]), Some(vec![2]), true),
            ("__gpp_sid=-1,0", Some(vec![-1, 0]), None, false),
            (
                "euconsent-v2=CPXxGfAPXxGfA; __gpp_sid=7",
                Some(vec![7]),
                Some(vec![7]),
                true,
            ),
        ] {
            let jar = parse_cookies_to_jar(cookie);
            let ctx = build_consent_context(&ConsentPipelineInput {
                jar: Some(&jar),
                req: &req,
                config: &config,
                geo: None,
            });
            assert_eq!(
                ctx.applicable_sections, expected_applicable,
                "proxy mode should store raw applicable_sections for {cookie:?}"
            );
            assert_eq!(
                ctx.gpp_section_ids, expected_sids,
                "proxy mode should normalize gpp_section_ids for {cookie:?}"
            );
            assert_eq!(
                ctx.gdpr_applies, expected_gdpr,
                "proxy mode gdpr_applies mismatch for {cookie:?}"
            );
        }
    }

    #[test]
    fn standalone_tcf_ignores_inapplicable_gpp_tcf_during_conflict_resolution() {
        // Standalone TC string grants Purpose 1 + Purpose 4; GPP header has
        // section 2 denying Purpose 1, but __gpp_sid=7 excludes section 2.
        let gpp_string = super::gpp::tests::gpp_with_sections(&[
            (2, "CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
            (7, "BVQqAAAAAgA.QA"),
        ]);
        let mut ctx = build_context_from_signals(&RawConsentSignals {
            raw_tc_string: Some("CPXxRfAPXxRfAAfKABENB-CgAAAAAAAAAAYgAAAAAAAA".to_owned()),
            raw_gpp_string: Some(gpp_string),
            raw_gpp_sid: Some("7".to_owned()),
            ..RawConsentSignals::default()
        });
        ctx.tcf = Some(make_tcf(0, true));

        let config = ConsentConfig::default();
        apply_tcf_conflict_resolution(&mut ctx, &config);

        assert!(
            ctx.gdpr_applies,
            "standalone euconsent-v2 should still mark gdpr_applies"
        );
        assert!(
            ctx.gpp.as_ref().is_some_and(|g| g.eu_tcf.is_none()),
            "inapplicable GPP section 2 should not be decoded"
        );
        assert!(
            ctx.tcf
                .as_ref()
                .is_some_and(TcfConsent::has_personalized_ads_consent),
            "restrictive conflict resolution should not overwrite standalone TCF with inapplicable GPP section 2"
        );
    }

    #[test]
    fn applicable_tcf_section_missing_from_gpp_header_fails_closed() {
        let gpp_string = super::gpp::tests::gpp_with_sections(&[(7, "BVQqAAAAAgA.QA")]);
        let mut ctx = build_context_from_signals(&RawConsentSignals {
            raw_gpp_string: Some(gpp_string),
            raw_gpp_sid: Some("2".to_owned()),
            ..RawConsentSignals::default()
        });
        ctx.jurisdiction = Jurisdiction::UsState("CA".to_owned());

        assert_eq!(ctx.gpp_section_ids, Some(vec![2]));
        assert!(
            ctx.gdpr_applies,
            "applicable section 2 should set gdpr_applies even when absent from header"
        );
        assert!(
            ctx.gpp.as_ref().is_some_and(|g| g.eu_tcf.is_none()),
            "missing section 2 should leave eu_tcf as None"
        );
        assert!(
            !consent_allows_server_side_auction(&ctx),
            "applicable section 2 with no decoded TCF should fail closed on auction"
        );
        assert!(
            !allows_eid_persistence(&ctx),
            "applicable section 2 with no decoded TCF should fail closed on EIDs"
        );
    }

    #[test]
    fn stale_gpp_sid_disjoint_from_header_governs_and_fails_closed_under_gdpr_geo() {
        // A stale `__gpp_sid=7` left behind after a CMP migration overrides a
        // fresh TCF-only GPP header. The mismatch is logged; EU traffic fails
        // closed rather than silently using the inapplicable header section.
        let gpp_string = super::gpp::tests::gpp_with_sections(&[(
            2,
            "CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        )]);
        let mut ctx = build_context_from_signals(&RawConsentSignals {
            raw_gpp_string: Some(gpp_string),
            raw_gpp_sid: Some("7".to_owned()),
            ..RawConsentSignals::default()
        });
        ctx.jurisdiction = Jurisdiction::Gdpr;

        assert_eq!(ctx.gpp_section_ids, Some(vec![7]));
        assert!(
            ctx.gpp.as_ref().is_some_and(|g| g.eu_tcf.is_none()),
            "disjoint __gpp_sid should skip header TCF section"
        );
        assert!(!ctx.gdpr_applies);
        assert!(
            !consent_allows_server_side_auction(&ctx),
            "Gdpr geo with no applicable TCF should block auction"
        );
    }
}
