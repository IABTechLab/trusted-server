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

/// Returns whether this request's `Sec-GPC: 1` was processed as a valid
/// opt-out of sale/sharing.
///
/// True only for a US-state jurisdiction (including an unresolved US state)
/// when the operator treats GPC as a sale opt-out
/// (`us_privacy_defaults.gpc_implies_optout`). Publishers use the exposed
/// result to display that the opt-out preference signal was honored, as
/// required by 11 CCR §7025(c)(6).
#[must_use]
pub fn gpc_honored(ctx: &ConsentContext, config: &ConsentConfig) -> bool {
    ctx.gpc
        && config.us_privacy_defaults.gpc_implies_optout
        && matches!(ctx.jurisdiction, jurisdiction::Jurisdiction::UsState(_))
}

/// Whether the consent strings stored with an EC row withhold vendor consent
/// from any of `vendor_ids`.
///
/// Decodes `tcf` and `gpp` with the request decoder, applies the configured
/// TCF age limit, and applies [`tcf_vendor_consent_denied`] to each vendor.
/// `gpp_sid` is the CMP's applicable section list (`__gpp_sid`) stored with
/// `gpp`; it decides, as on a request, whether the GPP EU TCF section governs.
/// A row stored without it falls back to the GPP string's own sections.
/// A vendor is also denied when either decoded TCF source, the standalone TC
/// string or the GPP EU TCF section, withholds it while it is within the age
/// limit. A request settles a disagreement between the two by Purposes 1
/// and 4 ([`apply_tcf_conflict_resolution`]), which batch sync does not
/// check, so a refusal in either fresh source counts.
/// A row that stored neither string is not governed by TCF and denies no
/// vendor; a stored TC string that no longer decodes, or a row whose every
/// TCF source is older than `max_consent_age_days`, still marks the row as
/// TCF governed, so every vendor is denied.
#[must_use]
pub(crate) fn stored_consent_denies_any_vendor(
    tcf: Option<&str>,
    gpp: Option<&str>,
    gpp_sid: Option<&[i32]>,
    vendor_ids: &[NonZeroU16],
    config: &ConsentConfig,
) -> bool {
    if vendor_ids.is_empty() || (tcf.is_none() && gpp.is_none()) {
        return false;
    }
    let mut context = build_context_from_signals(&RawConsentSignals {
        raw_tc_string: tcf.map(ToOwned::to_owned),
        raw_gpp_string: gpp.map(ToOwned::to_owned),
        raw_gpp_sid: gpp_sid.map(|ids| {
            ids.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(",")
        }),
        ..RawConsentSignals::default()
    });
    apply_expiration_check(&mut context, config);
    // Expiration has removed stale sources. Keep the remaining sources
    // separate: either can veto vendor consent in batch sync.
    let gpp_tcf = context.gpp.as_ref().and_then(|gpp| gpp.eu_tcf.as_ref());
    vendor_ids.iter().any(|vendor| {
        tcf_vendor_consent_denied(&context, *vendor)
            || [context.tcf.as_ref(), gpp_tcf]
                .into_iter()
                .flatten()
                .any(|source| !source.has_vendor_consent(vendor.get()))
    })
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

/// Decide whether current-request consent permits sending audience data, such
/// as Permutive cohorts, to bidders.
///
/// Matches the consent that lets EIDs leave `/auction`: identity consent
/// ([`allows_ec_creation`], which refuses GPC, US opt-outs, unknown geo and
/// regulated traffic without signals) and EID transmission consent
/// ([`allows_eid_persistence`]: TCF Purposes 1 and 4 where TCF applies, and
/// no GDPR without TCF). An expired TC string leaves no effective TCF, so GDPR
/// traffic with only an expired string is refused.
#[must_use]
pub(crate) fn allows_bidder_audience_data(ctx: &ConsentContext) -> bool {
    allows_ec_creation(ctx) && allows_eid_persistence(ctx)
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
        ConsentPipelineInput, TcfConsentLevel, allows_bidder_audience_data, allows_ec_creation,
        allows_eid_persistence, allows_proxy_ec_disclosure, apply_expiration_check,
        apply_tcf_conflict_resolution, build_consent_context, build_context_from_signals,
        consent_allows_server_side_auction, forwarded_gpp_fields, gate_eids_by_consent,
        gpc_honored, has_explicit_ec_withdrawal, has_tcf_vendor_consent, settle_tcf_sources,
        stored_consent_denies_any_vendor,
    };
    use crate::consent::jurisdiction::Jurisdiction;
    use crate::consent::types::{
        ConsentContext, GppConsent, PrivacyFlag, RawConsentSignals, TcfConsent, UsPrivacy,
    };
    use crate::consent_config::{ConflictMode, ConsentConfig, ConsentMode};
    use crate::constants::COOKIE_SOURCEPOINT_TCF;
    use crate::cookies::parse_cookies_to_jar;
    use crate::geo::GeoInfo;
    use crate::test_support::tests::encode_tc_string;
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

    #[test]
    fn bidder_audience_data_follows_eid_and_identity_consent() {
        let tcf = |storage: bool, personalized_ads: bool| {
            Some(
                TcfBuilder::new()
                    .with_storage(storage)
                    .with_personalized_ads(personalized_ads)
                    .build(),
            )
        };
        let gdpr = |tcf: Option<TcfConsent>| ConsentContext {
            jurisdiction: Jurisdiction::Gdpr,
            gdpr_applies: true,
            tcf,
            ..ConsentContext::default()
        };
        let us_state = || ConsentContext {
            jurisdiction: Jurisdiction::UsState("CA".to_owned()),
            ..ConsentContext::default()
        };
        let usp = |opt_out_sale: PrivacyFlag| UsPrivacy {
            version: 1,
            notice_given: PrivacyFlag::Yes,
            opt_out_sale,
            lspa_covered: PrivacyFlag::No,
        };
        let cases = [
            (
                "non-regulated without signals",
                ConsentContext {
                    jurisdiction: Jurisdiction::NonRegulated,
                    ..ConsentContext::default()
                },
                true,
            ),
            ("GDPR with Purposes 1 and 4", gdpr(tcf(true, true)), true),
            ("GDPR with Purpose 1 only", gdpr(tcf(true, false)), false),
            ("GDPR with Purpose 4 only", gdpr(tcf(false, true)), false),
            ("GDPR without TCF", gdpr(None), false),
            (
                "GDPR with only an expired TC string",
                ConsentContext {
                    expired: true,
                    raw_tc_string: Some("expired-tc-string".to_owned()),
                    ..gdpr(None)
                },
                false,
            ),
            (
                "US state without opt-out",
                ConsentContext {
                    us_privacy: Some(usp(PrivacyFlag::No)),
                    ..us_state()
                },
                true,
            ),
            (
                "US state with US Privacy opt-out",
                ConsentContext {
                    us_privacy: Some(usp(PrivacyFlag::Yes)),
                    ..us_state()
                },
                false,
            ),
            (
                "US state with GPP opt-out",
                ConsentContext {
                    gpp: Some(GppConsent {
                        version: 1,
                        section_ids: vec![7],
                        eu_tcf: None,
                        us_opt_out: Some(true),
                    }),
                    ..us_state()
                },
                false,
            ),
            (
                "US state with GPC",
                ConsentContext {
                    gpc: true,
                    us_privacy: Some(usp(PrivacyFlag::No)),
                    ..us_state()
                },
                false,
            ),
            ("US state without signals", us_state(), false),
            (
                "non-regulated with GPC",
                ConsentContext {
                    jurisdiction: Jurisdiction::NonRegulated,
                    gpc: true,
                    ..ConsentContext::default()
                },
                false,
            ),
            ("unknown jurisdiction", ConsentContext::default(), false),
        ];

        for (label, ctx, expected) in cases {
            assert_eq!(
                allows_bidder_audience_data(&ctx),
                expected,
                "should decide bidder audience data for case: {label}"
            );
        }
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
        let cases = [
            (
                "standalone TCF refusal",
                ConsentContext {
                    tcf: Some(TcfBuilder::new().build()),
                    ..ConsentContext::default()
                },
                true,
            ),
            (
                "embedded TCF refusal",
                ConsentContext {
                    gpp: Some(GppConsent {
                        version: 1,
                        section_ids: vec![2],
                        eu_tcf: Some(TcfBuilder::new().build()),
                        us_opt_out: None,
                    }),
                    ..ConsentContext::default()
                },
                true,
            ),
            (
                "GPC refusal",
                ConsentContext {
                    gpc: true,
                    ..ConsentContext::default()
                },
                true,
            ),
            (
                "GPP US refusal",
                ConsentContext {
                    gpp: Some(GppConsent {
                        version: 1,
                        section_ids: vec![7],
                        eu_tcf: None,
                        us_opt_out: Some(true),
                    }),
                    ..ConsentContext::default()
                },
                true,
            ),
            (
                "USP refusal",
                ConsentContext {
                    us_privacy: Some(UsPrivacy {
                        version: 1,
                        notice_given: PrivacyFlag::Yes,
                        opt_out_sale: PrivacyFlag::Yes,
                        lspa_covered: PrivacyFlag::No,
                    }),
                    ..ConsentContext::default()
                },
                true,
            ),
            ("no TCF or refusal", ConsentContext::default(), false),
            (
                "TCF grant without refusal",
                ConsentContext {
                    tcf: Some(TcfBuilder::new().with_storage(true).build()),
                    ..ConsentContext::default()
                },
                false,
            ),
        ];
        for (jurisdiction, mint_without_refusal) in [
            (Jurisdiction::NonRegulated, true),
            (Jurisdiction::Unknown, false),
        ] {
            for (case, signals, withdraw) in &cases {
                let ctx = ConsentContext {
                    jurisdiction: jurisdiction.clone(),
                    ..signals.clone()
                };
                let mint = !withdraw && mint_without_refusal;
                assert_eq!(
                    allows_ec_creation(&ctx),
                    mint,
                    "{jurisdiction}/{case}: should decide EC minting"
                );
                assert_eq!(
                    has_explicit_ec_withdrawal(&ctx),
                    *withdraw,
                    "{jurisdiction}/{case}: should decide explicit withdrawal"
                );
            }
        }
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
                "Purpose 1 granted, Purpose 4 refused",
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
            let eids = vec![
                ("liveramp.com", "opaque-test-envelope"),
                ("sharedid.org", "shared-test-id"),
            ];
            assert_eq!(
                gate_eids_by_consent(Some(eids.clone()), Some(&ctx)),
                expected.then_some(eids),
                "{label}: should keep every EID or return None"
            );
        }
    }

    #[test]
    fn auction_storage_consent_policy() {
        for (case, ctx, allowed) in [
            (
                "US state without TCF",
                ConsentContext {
                    jurisdiction: Jurisdiction::UsState("CA".to_owned()),
                    ..ConsentContext::default()
                },
                true,
            ),
            (
                "GDPR without TCF",
                ConsentContext {
                    jurisdiction: Jurisdiction::Gdpr,
                    ..ConsentContext::default()
                },
                false,
            ),
            (
                "unknown geo without TCF",
                ConsentContext {
                    jurisdiction: Jurisdiction::Unknown,
                    ..ConsentContext::default()
                },
                false,
            ),
            (
                "US state with TCF storage refusal",
                ConsentContext {
                    jurisdiction: Jurisdiction::UsState("CA".to_owned()),
                    gdpr_applies: true,
                    tcf: Some(TcfBuilder::new().with_storage(false).build()),
                    ..ConsentContext::default()
                },
                false,
            ),
            (
                "GDPR with standalone storage grant",
                ConsentContext {
                    jurisdiction: Jurisdiction::Gdpr,
                    gdpr_applies: true,
                    tcf: Some(TcfBuilder::new().with_storage(true).build()),
                    ..ConsentContext::default()
                },
                true,
            ),
            (
                "GDPR with embedded storage grant",
                ConsentContext {
                    jurisdiction: Jurisdiction::Gdpr,
                    gdpr_applies: true,
                    gpp: Some(GppConsent {
                        version: 1,
                        section_ids: vec![2],
                        eu_tcf: Some(TcfBuilder::new().with_storage(true).build()),
                        us_opt_out: None,
                    }),
                    ..ConsentContext::default()
                },
                true,
            ),
        ] {
            assert_eq!(
                consent_allows_server_side_auction(&ctx),
                allowed,
                "{case}: should decide auction eligibility"
            );
        }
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
    fn raw_tcf_and_gpp_sid_can_mark_gdpr() {
        let req = build_request();
        for (case, cookie, mode, raw_tc) in [
            (
                "proxy raw TCF",
                "euconsent-v2=CPXxGfAPXxGfA",
                ConsentMode::Proxy,
                Some("CPXxGfAPXxGfA"),
            ),
            (
                "proxy GPP SID includes TCF",
                "__gpp_sid=2,6",
                ConsentMode::Proxy,
                None,
            ),
            (
                "interpreter GPP SID includes TCF despite a decode error",
                "__gpp=invalid-gpp; __gpp_sid=2,6",
                ConsentMode::Interpreter,
                None,
            ),
        ] {
            let jar = parse_cookies_to_jar(cookie);
            let config = ConsentConfig {
                mode,
                ..ConsentConfig::default()
            };
            let ctx = build_consent_context(&ConsentPipelineInput {
                jar: Some(&jar),
                req: &req,
                config: &config,
                geo: None,
            });

            assert!(ctx.gdpr_applies, "{case}: should mark GDPR applicable");
            assert_eq!(
                ctx.raw_tc_string.as_deref(),
                raw_tc,
                "{case}: should preserve raw TCF"
            );
            assert!(
                ctx.tcf.is_none(),
                "{case}: should have no decoded standalone TCF"
            );
        }
    }

    #[test]
    fn conflict_resolution_selects_the_effective_tcf() {
        for (case, mode, standalone_date, gpp_date, threshold, granted) in [
            (
                "restrictive prefers refusal",
                ConflictMode::Restrictive,
                10,
                20,
                30,
                false,
            ),
            (
                "permissive prefers grant",
                ConflictMode::Permissive,
                10,
                20,
                30,
                true,
            ),
            (
                "newest prefers fresher grant",
                ConflictMode::Newest,
                2 * super::DECISECONDS_PER_DAY,
                0,
                1,
                true,
            ),
        ] {
            let mut ctx = make_conflicting_context(standalone_date, true, gpp_date, false);
            let mut config = ConsentConfig::default();
            config.conflict_resolution.mode = mode;
            config.conflict_resolution.freshness_threshold_days = threshold;

            apply_tcf_conflict_resolution(&mut ctx, &config);

            let tcf = ctx
                .tcf
                .expect("should keep an effective TCF after resolution");
            assert_eq!(
                tcf.has_personalized_ads_consent(),
                granted,
                "{case}: should select effective TCF"
            );
        }
    }

    #[test]
    fn expiration_preserves_only_fresh_tcf_for_ec_policy() {
        let stale_embedded = ConsentContext {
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
        let fresh_embedded = ConsentContext {
            jurisdiction: Jurisdiction::Gdpr,
            ..make_conflicting_context(0, true, super::now_deciseconds(), true)
        };
        for (case, mut ctx, max_age, embedded, mint, withdraw) in [
            (
                "stale embedded TCF",
                stale_embedded,
                Some(0),
                false,
                false,
                false,
            ),
            (
                "stale standalone with agreeing fresh embedded TCF",
                fresh_embedded,
                None,
                true,
                true,
                false,
            ),
        ] {
            let mut config = ConsentConfig::default();
            if let Some(max_age) = max_age {
                config.max_consent_age_days = max_age;
            }
            settle_tcf_sources(&mut ctx, &config);

            let gpp = ctx.gpp.as_ref().expect("should retain decoded GPP");
            assert_eq!(
                gpp.eu_tcf.is_some(),
                embedded,
                "{case}: should keep only fresh embedded TCF"
            );
            assert_eq!(
                ctx.expired, !embedded,
                "{case}: should mark expired only when no TCF remains"
            );
            assert!(ctx.gdpr_applies, "{case}: should retain the GDPR flag");
            assert_eq!(
                allows_ec_creation(&ctx),
                mint,
                "{case}: should decide EC minting"
            );
            assert_eq!(
                has_explicit_ec_withdrawal(&ctx),
                withdraw,
                "{case}: should decide explicit withdrawal"
            );
        }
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
        let cases = [
            (false, false, TcfConsentLevel::RefusesStorage),
            (false, true, TcfConsentLevel::RefusesStorage),
            (true, false, TcfConsentLevel::StorageOnly),
            (true, true, TcfConsentLevel::StorageAndEids),
        ];
        for (storage, personalized_ads, expected) in cases {
            assert_eq!(
                super::tcf_consent_level(&tcf_with(storage, personalized_ads, 0)),
                expected,
                "should classify P1={storage} P4={personalized_ads}"
            );
        }
        assert!(
            TcfConsentLevel::RefusesStorage < TcfConsentLevel::StorageOnly
                && TcfConsentLevel::StorageOnly < TcfConsentLevel::StorageAndEids,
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
    fn ec_policy_for_gdpr_and_unregulated_or_unknown_geo() {
        for (case, ctx, mint, withdraw) in [
            (
                "GDPR with standalone storage grant",
                ConsentContext {
                    jurisdiction: Jurisdiction::Gdpr,
                    tcf: Some(make_tcf_with_storage(true)),
                    gdpr_applies: true,
                    ..ConsentContext::default()
                },
                true,
                false,
            ),
            (
                "GDPR with standalone storage refusal",
                ConsentContext {
                    jurisdiction: Jurisdiction::Gdpr,
                    tcf: Some(make_tcf_with_storage(false)),
                    gdpr_applies: true,
                    ..ConsentContext::default()
                },
                false,
                true,
            ),
            (
                "GDPR with no decoded TCF",
                ConsentContext {
                    jurisdiction: Jurisdiction::Gdpr,
                    tcf: None,
                    gpp: None,
                    gdpr_applies: true,
                    ..ConsentContext::default()
                },
                false,
                false,
            ),
            (
                "GDPR with embedded storage grant",
                ConsentContext {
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
                },
                true,
                false,
            ),
            (
                "non-regulated without signals",
                ConsentContext {
                    jurisdiction: Jurisdiction::NonRegulated,
                    ..ConsentContext::default()
                },
                true,
                false,
            ),
            (
                "unknown geo without signals",
                ConsentContext {
                    jurisdiction: Jurisdiction::Unknown,
                    ..ConsentContext::default()
                },
                false,
                false,
            ),
        ] {
            assert_eq!(
                allows_ec_creation(&ctx),
                mint,
                "{case}: should decide EC minting"
            );
            assert_eq!(
                has_explicit_ec_withdrawal(&ctx),
                withdraw,
                "{case}: should decide explicit withdrawal"
            );
        }
    }

    #[test]
    fn gpc_honored_only_for_us_state_opt_out_requests() {
        let config = ConsentConfig::default();
        let cases = [
            (Jurisdiction::UsState("CA".to_owned()), true, true),
            (Jurisdiction::UsState("US".to_owned()), true, true),
            (Jurisdiction::UsState("CA".to_owned()), false, false),
            (Jurisdiction::NonRegulated, true, false),
            (Jurisdiction::Gdpr, true, false),
            (Jurisdiction::Unknown, true, false),
        ];
        for (jurisdiction, gpc, expected) in cases {
            let ctx = ConsentContext {
                jurisdiction: jurisdiction.clone(),
                gpc,
                ..ConsentContext::default()
            };
            assert_eq!(
                gpc_honored(&ctx, &config),
                expected,
                "should report GPC honored={expected} for {jurisdiction:?} with gpc={gpc}"
            );
        }
    }

    #[test]
    fn gpc_honored_in_proxy_mode_and_with_an_existing_us_privacy_string() {
        let geo = GeoInfo::country_region("US", Some("CA".to_owned()));
        let mut req = build_request();
        req.headers_mut()
            .insert("sec-gpc", "1".parse().expect("should parse GPC header"));
        for (mode, cookie) in [
            (ConsentMode::Proxy, ""),
            (ConsentMode::Interpreter, "us_privacy=1YNN"),
        ] {
            let config = ConsentConfig {
                mode,
                ..ConsentConfig::default()
            };
            let jar = parse_cookies_to_jar(cookie);
            let ctx = build_consent_context(&ConsentPipelineInput {
                jar: Some(&jar),
                req: &req,
                config: &config,
                geo: Some(&geo),
            });
            assert!(
                gpc_honored(&ctx, &config),
                "should report GPC honored for {mode:?} with cookie {cookie:?}"
            );
            assert!(
                !allows_ec_creation(&ctx) && has_explicit_ec_withdrawal(&ctx),
                "should still apply the EC refusals the honored value reports for {mode:?}"
            );
        }
    }

    #[test]
    fn gpc_not_honored_when_operator_disables_gpc_opt_out() {
        let mut config = ConsentConfig::default();
        config.us_privacy_defaults.gpc_implies_optout = false;
        let ctx = ConsentContext {
            jurisdiction: Jurisdiction::UsState("CA".to_owned()),
            gpc: true,
            ..ConsentContext::default()
        };
        assert!(
            !gpc_honored(&ctx, &config),
            "should not claim GPC was honored as a sale opt-out when the operator disables that"
        );
    }

    #[test]
    fn ec_policy_for_us_states() {
        let us_privacy = |notice_given, opt_out_sale| UsPrivacy {
            version: 1,
            notice_given,
            opt_out_sale,
            lspa_covered: PrivacyFlag::NotApplicable,
        };
        let no_opt_out = || Some(us_privacy(PrivacyFlag::Yes, PrivacyFlag::No));
        let opted_out = || Some(us_privacy(PrivacyFlag::Yes, PrivacyFlag::Yes));
        let not_applicable = Some(us_privacy(
            PrivacyFlag::NotApplicable,
            PrivacyFlag::NotApplicable,
        ));
        let gpp = |section, us_opt_out| {
            Some(GppConsent {
                version: 1,
                section_ids: vec![section],
                eu_tcf: None,
                us_opt_out,
            })
        };

        for (case, state, us_privacy, gpc, storage, gpp, (mint, withdraw)) in [
            (
                "USP no opt-out",
                "CA",
                no_opt_out(),
                false,
                None,
                None,
                (true, false),
            ),
            (
                "USP opt-out",
                "CA",
                opted_out(),
                false,
                None,
                None,
                (false, true),
            ),
            ("GPC alone", "CA", None, true, None, None, (false, true)),
            ("no signals", "CA", None, false, None, None, (false, false)),
            (
                "GPC overrides USP grant",
                "CA",
                no_opt_out(),
                true,
                None,
                None,
                (false, true),
            ),
            (
                "USP not applicable",
                "VA",
                not_applicable,
                false,
                None,
                None,
                (true, false),
            ),
            (
                "TCF storage grant",
                "TN",
                None,
                false,
                Some(true),
                None,
                (true, false),
            ),
            (
                "TCF storage refusal",
                "TN",
                None,
                false,
                Some(false),
                None,
                (false, true),
            ),
            (
                "GPC overrides TCF grant",
                "TN",
                None,
                true,
                Some(true),
                None,
                (false, true),
            ),
            (
                "USP opt-out overrides TCF grant",
                "CA",
                opted_out(),
                false,
                Some(true),
                None,
                (false, true),
            ),
            (
                "GPP no US opt-out",
                "TN",
                None,
                false,
                None,
                gpp(7, Some(false)),
                (true, false),
            ),
            (
                "GPP US opt-out",
                "TN",
                None,
                false,
                None,
                gpp(7, Some(true)),
                (false, true),
            ),
            (
                "GPC overrides GPP grant",
                "TN",
                None,
                true,
                None,
                gpp(7, Some(false)),
                (false, true),
            ),
            (
                "GPP opt-out overrides TCF grant",
                "TN",
                None,
                false,
                Some(true),
                gpp(7, Some(true)),
                (false, true),
            ),
            (
                "USP opt-out overrides GPP grant",
                "TN",
                opted_out(),
                false,
                None,
                gpp(7, Some(false)),
                (false, true),
            ),
            (
                "GPP without US section falls through to USP",
                "CA",
                no_opt_out(),
                false,
                None,
                gpp(2, None),
                (true, false),
            ),
        ] {
            let ctx = ConsentContext {
                jurisdiction: Jurisdiction::UsState(state.to_owned()),
                us_privacy,
                gpc,
                tcf: storage.map(make_tcf_with_storage),
                gpp,
                ..ConsentContext::default()
            };

            assert_eq!(
                allows_ec_creation(&ctx),
                mint,
                "{case}: should decide EC minting"
            );
            assert_eq!(
                has_explicit_ec_withdrawal(&ctx),
                withdraw,
                "{case}: should decide explicit withdrawal"
            );
        }
    }

    #[test]
    fn us_requests_use_only_the_applicable_gpp_section() {
        let mixed = super::gpp::tests::gpp_with_sections(&[
            (2, "CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
            (7, "BVQqAAAAAgA.QA"),
        ]);
        let multi_us =
            super::gpp::tests::gpp_with_sections(&[(7, "BVQqAAAAAgA.QA"), (9, "BVVVVVVVVWA.AA")]);

        for (case, payload, sid, state, us_opt_out, mint, withdraw) in [
            (
                "US National ignores inapplicable EU TCF",
                &mixed,
                7,
                "CA",
                false,
                true,
                false,
            ),
            (
                "US National ignores inapplicable state refusal",
                &multi_us,
                7,
                "CA",
                false,
                true,
                false,
            ),
            (
                "applicable state refusal overrides other US section",
                &multi_us,
                9,
                "VA",
                true,
                false,
                true,
            ),
        ] {
            let mut ctx = build_context_from_signals(&RawConsentSignals {
                raw_gpp_string: Some(payload.clone()),
                raw_gpp_sid: Some(sid.to_string()),
                ..RawConsentSignals::default()
            });
            ctx.jurisdiction = Jurisdiction::UsState(state.to_owned());

            assert_eq!(
                ctx.applicable_sections,
                Some(vec![sid]),
                "{case}: should parse applicable sections"
            );
            assert_eq!(
                ctx.gpp_section_ids,
                Some(vec![sid]),
                "{case}: should resolve sections from SID"
            );
            assert!(!ctx.gdpr_applies, "{case}: should not apply GDPR");
            let gpp = ctx.gpp.as_ref().expect("should decode GPP");
            assert!(gpp.eu_tcf.is_none(), "{case}: should skip EU TCF");
            assert_eq!(
                gpp.us_opt_out,
                Some(us_opt_out),
                "{case}: should decode only the applicable section"
            );
            assert!(
                consent_allows_server_side_auction(&ctx),
                "{case}: should not hit the GDPR auction gate"
            );
            assert!(
                allows_eid_persistence(&ctx),
                "{case}: should not hit the GDPR EID gate"
            );
            assert_eq!(
                allows_ec_creation(&ctx),
                mint,
                "{case}: should decide EC minting"
            );
            assert_eq!(
                has_explicit_ec_withdrawal(&ctx),
                withdraw,
                "{case}: should decide explicit withdrawal"
            );
        }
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
    fn authoritative_sid_overrides_a_disjoint_gpp_header() {
        for (case, section, payload, sid, jurisdiction, gdpr) in [
            (
                "US National is advertised but EU TCF is applicable",
                7,
                "BVQqAAAAAgA.QA",
                2,
                Jurisdiction::UsState("CA".to_owned()),
                true,
            ),
            (
                "EU TCF is advertised but US National is applicable under GDPR geo",
                2,
                "CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
                7,
                Jurisdiction::Gdpr,
                false,
            ),
        ] {
            let gpp_string = super::gpp::tests::gpp_with_sections(&[(section, payload)]);
            let mut ctx = build_context_from_signals(&RawConsentSignals {
                raw_gpp_string: Some(gpp_string),
                raw_gpp_sid: Some(sid.to_string()),
                ..RawConsentSignals::default()
            });
            ctx.jurisdiction = jurisdiction;

            assert_eq!(
                ctx.gpp_section_ids,
                Some(vec![sid]),
                "{case}: should honor CMP SID"
            );
            assert_eq!(
                ctx.gdpr_applies, gdpr,
                "{case}: should mark GDPR from applicable signals only"
            );
            assert!(
                ctx.gpp.as_ref().is_some_and(|g| g.eu_tcf.is_none()),
                "{case}: should not decode EU TCF"
            );
            assert!(
                !consent_allows_server_side_auction(&ctx),
                "{case}: should fail closed for auction"
            );
            if gdpr {
                assert!(
                    !allows_eid_persistence(&ctx),
                    "{case}: should fail closed for EIDs"
                );
            }
            assert!(
                !allows_ec_creation(&ctx),
                "{case}: should fail closed for minting"
            );
            assert!(
                !has_explicit_ec_withdrawal(&ctx),
                "{case}: missing consent should not withdraw"
            );
        }
    }

    #[test]
    fn stored_consent_denies_a_vendor_whose_bit_is_zero() {
        let vendor = NonZeroU16::new(7).expect("should be nonzero");
        let refused = encode_tc_string(&[1, 4], &[3]);
        let granted = encode_tc_string(&[1, 4], &[3, 7]);

        assert!(
            stored_consent_denies_any_vendor(
                Some(&refused),
                None,
                None,
                &[vendor],
                &ConsentConfig::default()
            ),
            "should deny the vendor the stored TC string refuses"
        );
        assert!(
            !stored_consent_denies_any_vendor(
                Some(&granted),
                None,
                None,
                &[vendor],
                &ConsentConfig::default()
            ),
            "should allow the vendor the stored TC string grants"
        );
    }

    #[test]
    fn stored_consent_without_strings_or_vendors_denies_nothing() {
        let vendor = NonZeroU16::new(7).expect("should be nonzero");
        let refused = encode_tc_string(&[1, 4], &[3]);

        assert!(
            !stored_consent_denies_any_vendor(
                None,
                None,
                None,
                &[vendor],
                &ConsentConfig::default()
            ),
            "should not gate a row that TCF never governed"
        );
        assert!(
            !stored_consent_denies_any_vendor(
                Some(&refused),
                None,
                None,
                &[],
                &ConsentConfig::default()
            ),
            "should not gate a partner without vendors"
        );
    }

    #[test]
    fn stored_consent_older_than_the_age_limit_denies_a_granted_vendor() {
        // Arrange: the stored string grants vendor 7 but was last updated two
        // years ago, past the default 13-month limit.
        let vendor = NonZeroU16::new(7).expect("should be nonzero");
        let two_years_ds = 2 * 365 * 24 * 60 * 60 * 10;
        let stale = crate::test_support::tests::encode_tc_string_at(
            &[1, 4],
            &[7],
            super::now_deciseconds() - two_years_ds,
        );
        let unchecked = ConsentConfig {
            check_expiration: false,
            ..ConsentConfig::default()
        };

        // Act + Assert
        assert!(
            stored_consent_denies_any_vendor(
                Some(&stale),
                None,
                None,
                &[vendor],
                &ConsentConfig::default()
            ),
            "should deny a vendor whose stored grant has expired"
        );
        assert!(
            !stored_consent_denies_any_vendor(Some(&stale), None, None, &[vendor], &unchecked),
            "should keep the grant when expiration checks are off"
        );
    }

    #[test]
    fn stored_gpp_only_consent_that_does_not_decode_denies_nothing() {
        // A row that stored only a GPP string that no longer decodes has no
        // governing section to read, so nothing marks it as TCF governed.
        // Failing closed here would refuse every vendor for readers whose
        // US GPP string fails to decode.
        let vendor = NonZeroU16::new(7).expect("should be nonzero");

        assert!(
            !stored_consent_denies_any_vendor(
                None,
                Some("not-a-gpp-string"),
                None,
                &[vendor],
                &ConsentConfig::default()
            ),
            "should not gate a GPP-only row whose string does not decode"
        );
    }

    #[test]
    fn stored_consent_that_no_longer_decodes_denies_every_vendor() {
        let vendor = NonZeroU16::new(7).expect("should be nonzero");

        assert!(
            stored_consent_denies_any_vendor(
                Some("!!!not-a-tc-string!!!"),
                None,
                None,
                &[vendor],
                &ConsentConfig::default()
            ),
            "should fail closed on an undecodable stored TC string"
        );
    }

    #[test]
    fn stored_gpp_only_consent_gates_on_its_eu_tcf_section() {
        let vendor = NonZeroU16::new(7).expect("should be nonzero");
        let refused_section = encode_tc_string(&[1, 4], &[3]);
        let granted_section = encode_tc_string(&[1, 4], &[3, 7]);
        let refused = super::gpp::tests::gpp_with_sections(&[(2, refused_section.as_str())]);
        let granted = super::gpp::tests::gpp_with_sections(&[(2, granted_section.as_str())]);

        assert!(
            stored_consent_denies_any_vendor(
                None,
                Some(&refused),
                None,
                &[vendor],
                &ConsentConfig::default()
            ),
            "should deny a vendor the stored GPP EU TCF section refuses"
        );
        assert!(
            !stored_consent_denies_any_vendor(
                None,
                Some(&granted),
                None,
                &[vendor],
                &ConsentConfig::default()
            ),
            "should allow a vendor the stored GPP EU TCF section grants"
        );
    }

    #[test]
    fn stored_consent_denies_a_vendor_either_tcf_source_refuses() {
        // Arrange: a row that stored both a standalone TC string and a GPP
        // string with an EU TCF section. Purposes 1 + 4 decide which source a
        // request selects; batch sync checks no purposes, so either source
        // refusing the vendor must deny it.
        let vendor = NonZeroU16::new(7).expect("should be nonzero");
        let gpp = |purposes: &[usize], vendors: &[u16]| {
            super::gpp::tests::gpp_with_sections(&[(
                2,
                encode_tc_string(purposes, vendors).as_str(),
            )])
        };
        for (case, standalone, stored_gpp, denied) in [
            (
                "GPP section refuses the vendor and Purpose 4",
                encode_tc_string(&[1, 4], &[3, 7]),
                gpp(&[1], &[3]),
                true,
            ),
            (
                "standalone string refuses the vendor",
                encode_tc_string(&[1, 4], &[3]),
                gpp(&[1], &[3, 7]),
                true,
            ),
            (
                "both sources grant the vendor",
                encode_tc_string(&[1, 4], &[3, 7]),
                gpp(&[1, 4], &[3, 7]),
                false,
            ),
            (
                "both sources grant the vendor but disagree on storage",
                encode_tc_string(&[1], &[3, 7]),
                gpp(&[], &[3, 7]),
                false,
            ),
        ] {
            // Act
            let result = stored_consent_denies_any_vendor(
                Some(&standalone),
                Some(&stored_gpp),
                None,
                &[vendor],
                &ConsentConfig::default(),
            );

            // Assert
            assert_eq!(result, denied, "{case}: should match the vendor decision");
        }
    }

    #[test]
    fn stored_consent_ignores_an_expired_source_while_the_other_is_fresh() {
        // Arrange: vendor 7, a fresh source that grants it and a source past
        // the default 13-month limit that refuses it.
        let vendor = NonZeroU16::new(7).expect("should be nonzero");
        let two_years_ds = 2 * 365 * 24 * 60 * 60 * 10;
        let stale = super::now_deciseconds() - two_years_ds;
        let at = |vendors: &[u16], updated: u64| {
            crate::test_support::tests::encode_tc_string_at(&[1, 4], vendors, updated)
        };
        let gpp = |section: &str| super::gpp::tests::gpp_with_sections(&[(2, section)]);
        let now = super::now_deciseconds();
        for (case, standalone, stored_gpp, denied) in [
            (
                "fresh standalone grant, expired GPP refusal",
                at(&[3, 7], now),
                gpp(&at(&[3], stale)),
                false,
            ),
            (
                "expired standalone refusal, fresh GPP grant",
                at(&[3], stale),
                gpp(&at(&[3, 7], now)),
                false,
            ),
            (
                "fresh standalone grant, fresh GPP refusal",
                at(&[3, 7], now),
                gpp(&at(&[3], now)),
                true,
            ),
            (
                "both sources expired grants",
                at(&[3, 7], stale),
                gpp(&at(&[3, 7], stale)),
                true,
            ),
        ] {
            // Act
            let result = stored_consent_denies_any_vendor(
                Some(&standalone),
                Some(&stored_gpp),
                None,
                &[vendor],
                &ConsentConfig::default(),
            );

            // Assert
            assert_eq!(result, denied, "{case}: should match the vendor decision");
        }
    }

    #[test]
    fn stored_gpp_sid_decides_whether_the_gpp_eu_tcf_section_governs() {
        // Arrange: a stored GPP string whose EU TCF section refuses vendor 7,
        // next to a US national section; no standalone TC string.
        let vendor = NonZeroU16::new(7).expect("should be nonzero");
        let refused_section = encode_tc_string(&[1, 4], &[3]);
        let stored_gpp = super::gpp::tests::gpp_with_sections(&[
            (2, refused_section.as_str()),
            (7, "BVQqAAAAAgA.QA"),
        ]);
        for (case, gpp_sid, denied) in [
            ("CMP declares only the US section", Some(&[7][..]), false),
            ("CMP declares no section applies", Some(&[-1][..]), false),
            ("CMP declares the EU TCF section", Some(&[2][..]), true),
            ("CMP declares both sections", Some(&[7, 2][..]), true),
            ("CMP stub value", Some(&[0][..]), true),
            ("row stored no section list", None, true),
        ] {
            // Act
            let result = stored_consent_denies_any_vendor(
                None,
                Some(&stored_gpp),
                gpp_sid,
                &[vendor],
                &ConsentConfig::default(),
            );

            // Assert
            assert_eq!(result, denied, "{case}: should match the vendor decision");
        }
    }
}
