//! Edge Cookie (EC) identity subsystem.
//!
//! This module owns the EC lifecycle:
//!
//! 1. **Read** — [`EcContext::read_from_request`] extracts any existing EC ID
//!    from cookies, captures the client IP, and builds the consent
//!    context. This is called pre-routing on every request.
//!
//! 2. **Generate** — [`EcContext::generate_if_needed`] creates a new EC ID
//!    when none exists and consent allows it. This is called only for
//!    publisher navigations or admitted EC POSTs — never in integration
//!    proxies or read-only
//!    endpoints like `/_ts/api/v1/identify`. The new row is written by the
//!    navigation's single page-load write in finalize ([`page_load`]).
//!
//! # Module structure
//!
//! - [`app`] — Identity app built once and shared by every adapter
//! - auth (private) — shared Bearer-token authentication helpers
//! - [`generation`] — HMAC-based ID generation, IP normalization, format helpers
//! - [`consent`] — EC-specific consent gating wrapper
//! - [`cookies`] — `Set-Cookie` header creation and expiration helpers
//! - [`kv`] — KV Store identity graph operations (CAS, tombstones, debounce)
//! - [`kv_backend`] — Platform-neutral KV primitives implemented by adapters
//! - [`kv_types`] — Schema types for KV identity graph entries
//! - [`device`]: Device signal derivation (UA, JA4, H2 SETTINGS)
//! - [`partner`] — Partner validation helpers (ID format, pull sync config)
//! - [`registry`] — In-memory partner registry built from config
//! - [`rate_limiter`] — Rate limiting abstraction (implemented by adapters)
//! - [`identify`] — Identity read endpoint (`GET /_ts/api/v1/identify`)
//! - [`eids`] — Shared EID resolution and formatting helpers
//! - [`eid_types`] — Value types for full-fidelity provider EIDs
//! - [`batch_sync`] — S2S batch sync endpoint (`POST /_ts/api/v1/batch-sync`)
//! - [`page_load`] — Single-use page-load write permit and row changes
//! - [`write_plan`] — Plans a navigation's single row change
//! - [`provider`] — Identity provider interface and configuration
//! - [`coordinator`] — Server-side identity lookup coordination
//! - [`mirror`] — JS-readable mirror of provider-owned bidstream UIDs

mod auth;

pub mod admin;
pub mod after_response;
pub mod app;
pub mod batch_sync;
pub mod consent;
pub mod consent_update;
pub mod cookies;
pub mod coordinator;
pub mod device;
pub mod eid_types;
pub mod eids;
pub mod finalize;
pub mod generation;
pub mod identify;
mod ja4_family;
pub mod kv;
pub mod kv_backend;
pub mod kv_types;
pub mod mirror;
pub mod page_load;
pub mod partner;
pub mod prebid_eids;
pub mod provider;
pub mod provider_defaults;
pub mod rate_limiter;
pub mod record_backend;
pub mod registry;
pub mod sharedid;
pub mod storage;
pub mod write_plan;

/// Characters of an identifier kept when redacting it for a log.
const LOG_ID_PREFIX_CHARS: usize = 8;

/// Truncates an EC ID for safe inclusion in log messages.
///
/// Returns the first [`LOG_ID_PREFIX_CHARS`] characters followed by `…` to aid
/// debugging without writing the full user identifier to logs (satisfies the
/// `CodeQL` "cleartext logging of sensitive information" rule).
#[must_use]
pub fn log_id(ec_id: &str) -> String {
    // Truncated by character, not by byte. A byte index that lands inside a
    // multi-byte character makes `get` return `None`, and falling back to the
    // whole value would print in full the identifier this exists to redact.
    let prefix: String = ec_id.chars().take(LOG_ID_PREFIX_CHARS).collect();
    format!("{prefix}\u{2026}")
}

use cookie::CookieJar;
use edgezero_core::body::Body as EdgeBody;
use error_stack::Report;
use http::Request;

use crate::consent::{self as consent_mod, ConsentContext, ConsentPipelineInput};
use crate::constants::{COOKIE_TS_EC, COOKIE_TS_EC_PULL_COMPLETE, COOKIE_TS_EIDS_MIRROR};
use crate::cookies::{cookie_value_all_fields, handle_request_cookies};
use crate::ec::cookies::ec_id_has_only_allowed_chars;
use crate::error::TrustedServerError;
use crate::geo::GeoInfo;
use crate::openrtb::Eid;
use crate::platform::RuntimeServices;
use crate::settings::Settings;
use device::DeviceSignals;

use self::coordinator::results::LookupResults;
use self::kv::KvIdentityGraph;
use self::kv_types::KvEntry;
use self::page_load::{AfterResponseWrite, NavigationPermit};

/// Bounded request classifications that may read browser EID cookies.
///
/// Adapters classify publisher navigations and `POST /auction` only after
/// pre-route filters allow dispatch. The shared page-bids handler classifies an
/// admitted SPA navigation. Only a publisher navigation holding a
/// [`NavigationPermit`] persists the cookies; `Auction` and `PageBids` read them
/// for bidders only. `Auction` also saves the EIDs its request body carried to
/// a live row, filling missing partner UIDs. Challenged or blocked requests remain unclassified.
#[derive(Debug, Clone, Copy, PartialEq, Eq, derive_more::Display)]
pub enum EidSyncSource {
    /// Publisher top-level document navigation.
    #[display("navigation")]
    Navigation,
    /// `POST /auction` request.
    #[display("auction")]
    Auction,
    /// Admitted `GET /_ts/page-bids` SPA navigation.
    #[display("page_bids")]
    PageBids,
}

/// Request-scoped view of one EC identity-graph lookup.
///
/// The state distinguishes an authoritative miss from a store failure and
/// binds persisted entry data to the EC ID that was actually read or written.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum EcKvSnapshot {
    /// No identity-graph lookup has been attempted for this request.
    #[default]
    NotRead,
    /// The store authoritatively reported that this EC ID does not exist.
    Missing { ec_id: String },
    /// Persisted entry data, optionally with a generation usable for CAS.
    ///
    /// A generation never authorizes a write by itself. Callers must first
    /// enforce entry policy such as rejecting a withdrawal tombstone.
    Present {
        ec_id: String,
        entry: Box<KvEntry>,
        generation: Option<u64>,
    },
    /// The lookup failed, so absence is not authoritative.
    Failed { ec_id: String },
}

impl EcKvSnapshot {
    /// Returns whether this state was produced for `ec_id`.
    #[must_use]
    pub fn belongs_to(&self, ec_id: &str) -> bool {
        match self {
            Self::NotRead => false,
            Self::Missing { ec_id: snapshot_id }
            | Self::Present {
                ec_id: snapshot_id, ..
            }
            | Self::Failed { ec_id: snapshot_id } => snapshot_id == ec_id,
        }
    }

    /// Returns the persisted entry only when the snapshot belongs to `ec_id`.
    #[must_use]
    pub fn entry_for(&self, ec_id: &str) -> Option<&KvEntry> {
        match self {
            Self::Present {
                ec_id: snapshot_id,
                entry,
                ..
            } if snapshot_id == ec_id => Some(entry.as_ref()),
            _ => None,
        }
    }

    /// Returns a usable CAS generation only when the snapshot belongs to `ec_id`.
    #[must_use]
    pub fn generation_for(&self, ec_id: &str) -> Option<u64> {
        match self {
            Self::Present {
                ec_id: snapshot_id,
                generation,
                ..
            } if snapshot_id == ec_id => *generation,
            _ => None,
        }
    }
}

pub use generation::{
    ec_hash, generate_ec_id, is_valid_ec_hash, is_valid_ec_id, normalize_ec_id_for_kv,
};

/// Parsed EC identity from an incoming request.
struct RequestEc {
    /// EC ID from the `ts-ec` cookie, if present.
    cookie_ec: Option<String>,
    /// Whether the retired pull-sync completeness marker is present.
    pull_marker_present: bool,
    /// The mirror cookie's value, when present.
    mirror_cookie: Option<String>,
    /// The parsed cookie jar (retained for consent pipeline input).
    jar: Option<CookieJar>,
}

/// Parses EC identity from request cookies.
///
/// # Errors
///
/// - [`TrustedServerError::InvalidHeaderValue`] if cookie parsing fails
fn parse_ec_from_request(req: &Request<EdgeBody>) -> Result<RequestEc, Report<TrustedServerError>> {
    let jar = handle_request_cookies(req)?;
    let cookie_ec = jar
        .as_ref()
        .and_then(|j| j.get(COOKIE_TS_EC))
        .map(cookie::Cookie::value)
        .and_then(|value| request_ec_id_if_allowed(value, "ts-ec cookie"));
    let pull_marker_present = jar
        .as_ref()
        .is_some_and(|jar| jar.get(COOKIE_TS_EC_PULL_COMPLETE).is_some());
    // Preserve the mirror's first-match behavior, unlike the last-wins jar.
    let mirror_cookie = cookie_value_all_fields(req, COOKIE_TS_EIDS_MIRROR).map(str::to_owned);

    Ok(RequestEc {
        cookie_ec,
        pull_marker_present,
        mirror_cookie,
        jar,
    })
}

fn request_ec_id_if_allowed(value: &str, source: &str) -> Option<String> {
    if ec_id_has_only_allowed_chars(value) {
        return Some(value.to_owned());
    }

    log::warn!("Rejected EC ID from {source} with disallowed characters");
    None
}

/// Gets an existing EC ID from the request.
///
/// Attempts to retrieve an existing EC ID from the `ts-ec` cookie.
///
/// Returns `None` if the cookie does not contain a valid EC ID.
///
/// # Errors
///
/// - [`TrustedServerError::InvalidHeaderValue`] if cookie parsing fails
pub fn get_ec_id(req: &Request<EdgeBody>) -> Result<Option<String>, Report<TrustedServerError>> {
    let parsed = parse_ec_from_request(req)?;
    let ec_id = parsed.cookie_ec.filter(|v| is_valid_ec_id(v));
    if let Some(ref id) = ec_id {
        log::trace!("Existing EC ID found: {}", log_id(id));
    }
    Ok(ec_id)
}

/// Holds the request's navigation permit. Cloning an [`EcContext`] never
/// copies the permit, so only the original context can spend it.
#[derive(Debug, Default)]
struct PermitSlot(Option<NavigationPermit>);

impl Clone for PermitSlot {
    fn clone(&self) -> Self {
        Self(None)
    }
}

/// Holds the navigation's after-response permit. Like [`PermitSlot`],
/// cloning an [`EcContext`] never copies it.
#[derive(Debug, Default)]
struct AfterResponsePermitSlot(Option<AfterResponseWrite>);

impl Clone for AfterResponsePermitSlot {
    fn clone(&self) -> Self {
        Self(None)
    }
}

/// Captures the EC state for a single request lifecycle.
///
/// Created via [`read_from_request`](Self::read_from_request) during
/// pre-routing, then optionally mutated by
/// [`generate_if_needed`](Self::generate_if_needed) in organic handlers.
#[derive(Debug, Default, Clone)]
pub struct EcContext {
    /// The EC ID value, if one exists (from request) or was generated.
    ec_value: Option<String>,
    /// The EC ID from the `ts-ec` cookie, if present on the incoming
    /// request. Stored separately from `ec_value` because the header may
    /// take precedence, but revocation still needs the cookie value.
    cookie_ec_value: Option<String>,
    /// Whether an EC ID was found on the incoming request (header or cookie).
    ec_was_present: bool,
    /// Whether a new EC ID was generated during this request.
    ec_generated: bool,
    /// The consent context for this request.
    consent: ConsentContext,
    /// The normalized client IP, captured early before the request body
    /// is consumed. `None` when the platform cannot determine client IP.
    client_ip: Option<String>,
    /// Geo information captured pre-routing for downstream KV writes.
    geo_info: Option<GeoInfo>,
    /// Device signals the shared identity app derives from the User-Agent,
    /// `EdgeZero`'s ingress JA4 and the HTTP/2 fingerprint.
    /// Set via [`EcContext::set_device_signals`] before
    /// [`EcContext::generate_if_needed`] is called.
    device_signals: Option<DeviceSignals>,
    /// Request-scoped persisted identity-graph state for the active EC ID.
    kv_snapshot: EcKvSnapshot,
    /// Whether this request may rotate an orphaned EC identity.
    recovery_eligible: bool,
    /// Request-local EIDs finalization would ingest beside the `ts-eids`
    /// cookie. No production route sets them: `/auction` saves its body EIDs
    /// in the shared endpoint, so only tests supply them.
    client_eids: Option<Vec<Eid>>,
    /// Whether the request carried the retired pull-sync marker cookie.
    pull_marker_present: bool,
    /// The mirror cookie's value, when the request carried it.
    mirror_cookie: Option<String>,
    /// Allowed returning-user EID persistence source, assigned only after request filters pass.
    eid_sync_source: Option<EidSyncSource>,
    /// Navigation permit issued by the router for page-load navigations.
    navigation_permit: PermitSlot,
    /// Permit for the navigation's follow-up write after its response, set
    /// by finalize when it confirms the navigation permit.
    after_response_permit: AfterResponsePermitSlot,
    /// Validated provider lookup results collected for this navigation.
    lookup_results: LookupResults,
    /// New row built by [`Self::generate_if_needed`], written by finalize.
    pending_entry: Option<Box<KvEntry>>,
    /// Sources of identity providers whose first-party cookies on this
    /// request record an opt-out; their IDs never leave the server for it.
    cookie_opted_out_sources: Vec<String>,
    /// The `SharedID` this response leaves the reader with, when SID-2 and
    /// SID-6 allow it, as decided by the `SharedID` write-back.
    kept_sharedid: Option<String>,
    /// Whether Prebid opts this request out of all partner identity delivery.
    partner_ids_opted_out: bool,
}

impl EcContext {
    /// Reads EC state from an incoming request without generating a new ID.
    ///
    /// This is the first phase of the EC lifecycle. It:
    /// - Checks the `ts-ec` cookie for an existing EC ID
    /// - Captures the client IP (normalized) for later generation
    /// - Builds the full [`ConsentContext`] from cookies, headers, and geo
    ///
    /// Call this pre-routing on **every** request.
    ///
    /// # Errors
    ///
    /// Returns an error if cookie parsing fails.
    pub fn read_from_request(
        settings: &Settings,
        req: &Request<EdgeBody>,
        services: &RuntimeServices,
    ) -> Result<Self, Report<TrustedServerError>> {
        Self::read_from_request_with_geo(settings, req, services, None)
    }

    /// Reads EC state from an incoming request using pre-extracted geo data.
    ///
    /// Use this when geo has already been resolved in router prelude to avoid
    /// duplicate lookup work.
    ///
    /// # Errors
    ///
    /// Returns an error if cookie parsing fails.
    pub fn read_from_request_with_geo(
        settings: &Settings,
        req: &Request<EdgeBody>,
        services: &RuntimeServices,
        geo_info: Option<&GeoInfo>,
    ) -> Result<Self, Report<TrustedServerError>> {
        let parsed = parse_ec_from_request(req)?;

        let ec_value = parsed.cookie_ec.clone().filter(|v| is_valid_ec_id(v));
        let ec_was_present = ec_value.is_some();

        if let Some(ref id) = ec_value {
            log::trace!("Existing EC ID found: {}", log_id(id));
        }

        // Capture the client IP from platform services (normalized).
        let client_ip = services
            .client_info()
            .client_ip
            .map(generation::normalize_ip);

        // Build consent context from request-local cookies, headers, and geo.
        let consent = consent_mod::build_consent_context(&ConsentPipelineInput {
            jar: parsed.jar.as_ref(),
            req,
            config: &settings.consent,
            geo: geo_info,
        });

        log::info!(
            "EC context: present={}, cookie_present={}, consent_allowed={}, jurisdiction={}",
            ec_was_present,
            parsed.cookie_ec.is_some(),
            consent::ec_consent_granted(&consent),
            consent.jurisdiction,
        );

        Ok(Self {
            ec_value,
            cookie_ec_value: parsed.cookie_ec,
            ec_was_present,
            ec_generated: false,
            consent,
            client_ip,
            geo_info: geo_info.cloned(),
            device_signals: None,
            kv_snapshot: EcKvSnapshot::NotRead,
            recovery_eligible: false,
            client_eids: None,
            pull_marker_present: parsed.pull_marker_present,
            mirror_cookie: parsed.mirror_cookie,
            eid_sync_source: None,
            navigation_permit: PermitSlot::default(),
            after_response_permit: AfterResponsePermitSlot::default(),
            lookup_results: LookupResults::default(),
            pending_entry: None,
            cookie_opted_out_sources: Vec::new(),
            kept_sharedid: None,
            partner_ids_opted_out: sharedid::prebid_user_ids_opted_out(req),
        })
    }

    /// Generates a new EC ID if none exists and consent allows it.
    ///
    /// This is the second phase of the EC lifecycle. Call this only for
    /// publisher navigations — never in read-only endpoints.
    ///
    /// Never writes KV. When `kv` is available, the new row is held as the
    /// pending entry and created by the navigation's single page-load write
    /// in finalize, which retries an ID collision with a fresh ID (see
    /// [`KvIdentityGraph::commit_page_load_create`]); the EC is issued only if
    /// that write succeeds.
    ///
    /// If an EC ID already exists (from the request), this is a no-op.
    /// If consent does not permit EC creation, this is a no-op.
    ///
    /// # Errors
    ///
    /// Returns an error if the client IP is unavailable and generation is
    /// needed, or if HMAC generation fails.
    pub async fn generate_if_needed(
        &mut self,
        settings: &Settings,
        kv: Option<&KvIdentityGraph>,
    ) -> Result<(), Report<TrustedServerError>> {
        if self.ec_value.is_some() {
            return Ok(());
        }

        if !consent::ec_consent_granted(&self.consent) {
            log::info!(
                "EC generation skipped: consent not granted (jurisdiction={})",
                self.consent.jurisdiction,
            );
            return Ok(());
        }

        let client_ip = self.client_ip.as_deref().ok_or_else(|| {
            Report::new(TrustedServerError::EdgeCookie {
                message: "Client IP required for EC generation but unavailable".to_owned(),
            })
        })?;

        let ec_id = generation::generate_ec_id(settings, client_ip)?;
        log::info!("Generated new EC ID: {}", log_id(&ec_id));
        let now = current_timestamp();
        let mut entry = KvEntry::new(
            &self.consent,
            self.geo_info.as_ref(),
            now,
            &settings.publisher.domain,
        );
        entry.device = self
            .device_signals
            .as_ref()
            .map(DeviceSignals::to_kv_device);

        if kv.is_some() {
            // The row is created by the navigation's single page-load write in
            // finalize, which retries an ID collision with a fresh ID.
            self.pending_entry = Some(Box::new(entry));
            self.kv_snapshot = EcKvSnapshot::Missing {
                ec_id: ec_id.clone(),
            };
        }
        self.ec_value = Some(ec_id);
        self.ec_generated = true;
        Ok(())
    }

    /// Returns the EC ID value, if present (either from request or generated).
    #[must_use]
    pub fn ec_value(&self) -> Option<&str> {
        self.ec_value.as_deref()
    }

    /// Returns whether the `ts-ec` cookie was present on the incoming request.
    #[must_use]
    pub fn cookie_was_present(&self) -> bool {
        self.cookie_ec_value.is_some()
    }

    /// Returns whether an EC ID was found in the `ts-ec` cookie on the
    /// incoming request.
    #[must_use]
    pub fn ec_was_present(&self) -> bool {
        self.ec_was_present
    }

    /// Returns whether a new EC ID was generated during this request.
    #[must_use]
    pub fn ec_generated(&self) -> bool {
        self.ec_generated
    }

    /// Returns a reference to the consent context for this request.
    #[must_use]
    pub fn consent(&self) -> &ConsentContext {
        &self.consent
    }

    /// Returns a mutable reference to the consent context.
    ///
    /// Allows handlers to apply query-param fallback consent for the current
    /// request only when pre-routing consent extraction produced an empty
    /// context.
    pub fn consent_mut(&mut self) -> &mut ConsentContext {
        &mut self.consent
    }

    /// Sets the request's device signals.
    ///
    /// Must be called before [`generate_if_needed`] so that new entries
    /// include the [`KvDevice`] record. [`IdentityApp::read_request`] derives
    /// them from the User-Agent, the JA4 `EdgeZero`'s request ingress
    /// captured (`ctx.ja4()`) and the platform's HTTP/2 fingerprint.
    ///
    /// [`IdentityApp::read_request`]: app::IdentityApp::read_request
    ///
    /// [`KvDevice`]: super::kv_types::KvDevice
    /// [`generate_if_needed`]: Self::generate_if_needed
    pub fn set_device_signals(&mut self, signals: DeviceSignals) {
        self.device_signals = Some(signals);
    }

    /// Returns the device signals, if set.
    #[must_use]
    pub fn device_signals(&self) -> Option<&DeviceSignals> {
        self.device_signals.as_ref()
    }

    /// Returns the normalized client IP, if available.
    #[must_use]
    pub fn client_ip(&self) -> Option<&str> {
        self.client_ip.as_deref()
    }

    /// Returns the pre-routing geo data, if available.
    #[must_use]
    pub fn geo_info(&self) -> Option<&GeoInfo> {
        self.geo_info.as_ref()
    }

    /// Returns the request-scoped identity-graph snapshot.
    #[must_use]
    pub fn kv_snapshot(&self) -> &EcKvSnapshot {
        &self.kv_snapshot
    }

    /// Replaces the request-scoped identity-graph snapshot.
    pub fn set_kv_snapshot(&mut self, snapshot: EcKvSnapshot) {
        self.kv_snapshot = snapshot;
    }

    /// Marks a real-browser document navigation as eligible for orphan recovery.
    pub fn set_recovery_eligible(&mut self, eligible: bool) {
        self.recovery_eligible = eligible;
    }

    /// Allows returning-user EID cookie persistence for this request source.
    pub fn set_eid_sync_source(&mut self, source: EidSyncSource) {
        self.eid_sync_source = Some(source);
    }

    /// Returns the allowed returning-user EID persistence source.
    #[must_use]
    pub fn eid_sync_source(&self) -> Option<EidSyncSource> {
        self.eid_sync_source
    }

    /// Returns whether orphan recovery is allowed for this request.
    #[must_use]
    pub fn recovery_eligible(&self) -> bool {
        self.recovery_eligible
    }

    /// Test helper: records request-local EIDs for finalization to ingest.
    #[cfg(test)]
    pub(crate) fn set_client_eids(&mut self, eids: Vec<Eid>) {
        self.client_eids = Some(eids);
    }

    /// Records the sources of identity providers whose first-party cookies on
    /// this request record an opt-out.
    ///
    /// Every identity egress of the request withholds them: stored UIDs and
    /// EIDs the browser supplies alike.
    pub fn set_cookie_opted_out_sources(&mut self, sources: Vec<String>) {
        self.cookie_opted_out_sources = sources;
    }

    /// Whether request cookies opt out of `source`, including Prebid's global
    /// user-ID marker independently of configured providers.
    #[must_use]
    pub fn source_opted_out_in_cookies(&self, source: &str) -> bool {
        self.partner_ids_opted_out
            || self
                .cookie_opted_out_sources
                .iter()
                .any(|opted_out| opted_out.eq_ignore_ascii_case(source))
    }

    /// Whether Prebid opts this request out of every partner ID.
    #[must_use]
    pub(crate) fn partner_ids_opted_out(&self) -> bool {
        self.partner_ids_opted_out
    }

    /// Returns the current request's own EIDs, if the route captured any.
    #[must_use]
    pub(crate) fn client_eids(&self) -> Option<&[Eid]> {
        self.client_eids.as_deref()
    }

    /// Whether the request carried the retired pull-sync marker cookie.
    #[must_use]
    pub(crate) fn pull_marker_present(&self) -> bool {
        self.pull_marker_present
    }

    /// Whether the request carried the mirror cookie.
    #[must_use]
    pub(crate) fn mirror_cookie_present(&self) -> bool {
        self.mirror_cookie.is_some()
    }

    /// The mirror cookie's value, when the request carried it.
    #[must_use]
    pub(crate) fn mirror_cookie(&self) -> Option<&str> {
        self.mirror_cookie.as_deref()
    }

    /// The `SharedID` this response leaves the reader with, when the
    /// `SharedID` write-back ran and SID-2 and SID-6 allow it.
    #[must_use]
    pub(crate) fn kept_sharedid(&self) -> Option<&str> {
        self.kept_sharedid.as_deref()
    }

    pub(crate) fn set_kept_sharedid(&mut self, sharedid: Option<String>) {
        self.kept_sharedid = sharedid;
    }

    /// Sets the mirror cookie the request carried, for tests.
    #[cfg(test)]
    pub(crate) fn set_mirror_cookie_for_test(&mut self, value: Option<&str>) {
        self.mirror_cookie = value.map(str::to_owned);
    }

    /// Marks the retired pull-sync marker cookie as present, for tests.
    #[cfg(test)]
    pub(crate) fn set_pull_marker_present_for_test(&mut self, present: bool) {
        self.pull_marker_present = present;
    }

    /// Stores the navigation permit issued by the router.
    pub fn set_navigation_permit(&mut self, permit: NavigationPermit) {
        self.navigation_permit = PermitSlot(Some(permit));
    }

    /// Whether this request still holds its page-load write permit.
    ///
    /// Adapters use this shared decision to dispatch page providers and permit
    /// orphan recovery before response finalization consumes the permit.
    #[must_use]
    pub fn has_navigation_permit(&self) -> bool {
        self.navigation_permit.0.is_some()
    }

    /// Takes the navigation permit; returns `None` after the first call.
    pub(crate) fn take_navigation_permit(&mut self) -> Option<NavigationPermit> {
        self.navigation_permit.0.take()
    }

    /// Stores the after-response permit confirmed with the navigation permit.
    pub(crate) fn set_after_response_permit(&mut self, permit: AfterResponseWrite) {
        self.after_response_permit = AfterResponsePermitSlot(Some(permit));
    }

    /// Whether finalize left a follow-up write permit for after-response work.
    ///
    /// A check only: the permit stays in place for the runner that takes it.
    #[must_use]
    pub fn has_after_response_permit(&self) -> bool {
        self.after_response_permit.0.is_some()
    }

    /// Takes the after-response permit; returns `None` when finalize did not
    /// confirm a navigation, or after the first call.
    pub fn take_after_response_permit(&mut self) -> Option<AfterResponseWrite> {
        self.after_response_permit.0.take()
    }

    /// Takes the navigation permit, for adapter tests.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn take_navigation_permit_for_test(&mut self) -> Option<NavigationPermit> {
        self.take_navigation_permit()
    }

    /// Stores validated provider lookup results for finalize.
    pub fn set_lookup_results(&mut self, results: LookupResults) {
        self.lookup_results = results;
    }

    /// Provider lookup results collected for this navigation.
    pub(crate) fn lookup_results(&self) -> &LookupResults {
        &self.lookup_results
    }

    /// Whether provider lookup results were collected, for adapter tests.
    #[cfg(any(test, feature = "test-utils"))]
    #[must_use]
    pub fn has_lookup_results_for_test(&self) -> bool {
        !self.lookup_results.is_empty()
    }

    /// Takes the row built by [`Self::generate_if_needed`].
    /// The row this navigation creates for the EC it minted, until finalize
    /// takes it.
    #[must_use]
    pub fn pending_entry(&self) -> Option<&KvEntry> {
        self.pending_entry.as_deref()
    }

    pub(crate) fn take_pending_entry(&mut self) -> Option<KvEntry> {
        self.pending_entry.take().map(|entry| *entry)
    }

    /// Replaces an orphaned active ID after its new backing row is persisted.
    pub(crate) fn replace_with_generated(&mut self, ec_id: String, snapshot: EcKvSnapshot) {
        self.ec_value = Some(ec_id);
        self.ec_generated = true;
        self.kv_snapshot = snapshot;
    }

    /// Returns whether EC creation is permitted by consent for this request.
    #[must_use]
    pub fn ec_allowed(&self) -> bool {
        consent::ec_consent_granted(&self.consent)
    }

    /// Returns the existing EC cookie value for revocation handling.
    ///
    /// When consent is withdrawn, this value is needed to identify the
    /// correct KV entry to tombstone. Returns `None` if no cookie was
    /// present on the request. This always returns the cookie value.
    #[must_use]
    pub fn existing_cookie_ec_id(&self) -> Option<&str> {
        self.cookie_ec_value.as_deref()
    }

    /// Returns `true` when the request carried a cookie EC and the selected
    /// active EC differs from that cookie value.
    #[must_use]
    pub fn cookie_differs_from_active_ec(&self) -> bool {
        matches!(
            (self.cookie_ec_value.as_deref(), self.ec_value.as_deref()),
            (Some(cookie), Some(active)) if cookie != active
        )
    }

    /// Returns the stable EC hash prefix from the active EC value.
    #[must_use]
    pub fn ec_hash(&self) -> Option<&str> {
        self.ec_value.as_deref().map(generation::ec_hash)
    }

    /// Creates a test-only `EcContext` with explicit field values.
    #[cfg(test)]
    #[must_use]
    pub fn new_for_test(ec_value: Option<String>, consent: ConsentContext) -> Self {
        Self {
            ec_was_present: ec_value.is_some(),
            cookie_ec_value: ec_value.clone(),
            ec_value,
            ec_generated: false,
            consent,
            client_ip: None,
            geo_info: None,
            device_signals: None,
            kv_snapshot: EcKvSnapshot::NotRead,
            recovery_eligible: false,
            client_eids: None,
            pull_marker_present: false,
            mirror_cookie: None,
            eid_sync_source: None,
            navigation_permit: PermitSlot::default(),
            after_response_permit: AfterResponsePermitSlot::default(),
            lookup_results: LookupResults::default(),
            pending_entry: None,
            cookie_opted_out_sources: Vec::new(),
            kept_sharedid: None,
            partner_ids_opted_out: false,
        }
    }

    /// Creates a test-only [`EcContext`] with explicit client IP.
    #[cfg(test)]
    #[must_use]
    pub fn new_for_test_with_ip(
        ec_value: Option<String>,
        consent: ConsentContext,
        client_ip: Option<String>,
    ) -> Self {
        Self {
            ec_was_present: ec_value.is_some(),
            cookie_ec_value: ec_value.clone(),
            ec_value,
            ec_generated: false,
            consent,
            client_ip,
            geo_info: None,
            device_signals: None,
            kv_snapshot: EcKvSnapshot::NotRead,
            recovery_eligible: false,
            client_eids: None,
            pull_marker_present: false,
            mirror_cookie: None,
            eid_sync_source: None,
            navigation_permit: PermitSlot::default(),
            after_response_permit: AfterResponsePermitSlot::default(),
            lookup_results: LookupResults::default(),
            pending_entry: None,
            cookie_opted_out_sources: Vec::new(),
            kept_sharedid: None,
            partner_ids_opted_out: false,
        }
    }

    /// Creates a test-only [`EcContext`] with independent cookie and active EC
    /// values. Use this to test cookie-mismatch and withdrawal scenarios.
    #[cfg(test)]
    #[must_use]
    pub fn new_for_test_with_cookie(
        ec_value: Option<String>,
        cookie_ec_value: Option<String>,
        ec_was_present: bool,
        ec_generated: bool,
        consent: ConsentContext,
    ) -> Self {
        Self {
            ec_value,
            cookie_ec_value,
            ec_was_present,
            ec_generated,
            consent,
            client_ip: None,
            geo_info: None,
            device_signals: None,
            kv_snapshot: EcKvSnapshot::NotRead,
            recovery_eligible: false,
            client_eids: None,
            pull_marker_present: false,
            mirror_cookie: None,
            eid_sync_source: None,
            navigation_permit: PermitSlot::default(),
            after_response_permit: AfterResponsePermitSlot::default(),
            lookup_results: LookupResults::default(),
            pending_entry: None,
            cookie_opted_out_sources: Vec::new(),
            kept_sharedid: None,
            partner_ids_opted_out: false,
        }
    }
}

/// Returns the current Unix timestamp in seconds, falling back to zero on clock failure.
///
/// Uses [`web_time::SystemTime`], which maps to `std::time::SystemTime` on
/// native and `wasm32-wasip1` targets and to a JS-backed clock on
/// `wasm32-unknown-unknown` (Cloudflare Workers), where `std::time` is not
/// available.
#[must_use]
pub fn current_timestamp() -> u64 {
    checked_current_timestamp().unwrap_or(0)
}

/// Returns the current Unix timestamp, or `None` when the clock precedes the epoch.
///
/// Use this instead of [`current_timestamp`] when a fallback could authorize
/// a time-bounded correctness decision.
#[must_use]
pub fn checked_current_timestamp() -> Option<u64> {
    web_time::SystemTime::now()
        .duration_since(web_time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|err| {
            log::error!("SystemTime::now() failed: {err}");
        })
        .ok()
}

/// Returns the current time as a [`std::time::SystemTime`] without calling
/// `std::time::SystemTime::now()`, which panics on `wasm32-unknown-unknown`.
///
/// Use this for APIs that only accept the std type, such as `httpdate` or
/// chrono's `DateTime::from`. It reads the wasm-safe [`web_time::SystemTime`]
/// clock and adds the elapsed time to [`std::time::UNIX_EPOCH`], which is pure
/// arithmetic. On native and `wasm32-wasip1`, [`web_time`] delegates to the
/// std clock, so this equals `std::time::SystemTime::now()` there.
pub(crate) fn std_system_time_now() -> std::time::SystemTime {
    std::time::UNIX_EPOCH
        + web_time::SystemTime::now()
            .duration_since(web_time::UNIX_EPOCH)
            .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consent::jurisdiction::Jurisdiction;
    use crate::consent::types::{ConsentContext, ConsentSource};
    use crate::platform::test_support::noop_services;
    use crate::test_support::tests::create_test_settings;

    fn granting_consent() -> ConsentContext {
        ConsentContext {
            jurisdiction: Jurisdiction::NonRegulated,
            source: ConsentSource::Cookie,
            ..Default::default()
        }
    }

    #[test]
    fn generate_if_needed_completes_under_futures_block_on() {
        // Fastly's dispatch runs under `futures::executor::block_on`, which
        // panics if an awaited step nests a second blocking executor. Tokio
        // tests tolerate that nesting.
        futures::executor::block_on(async {
            let settings = create_test_settings();
            let mut ec = EcContext::new_for_test_with_ip(
                None,
                granting_consent(),
                Some("192.0.2.7".to_owned()),
            );
            let graph = KvIdentityGraph::in_memory("gen");

            ec.generate_if_needed(&settings, Some(&graph))
                .await
                .expect("should generate under a blocking executor");

            assert!(
                ec.take_pending_entry().is_some(),
                "should hold the generated EC row for finalize under a blocking executor"
            );
        });
    }

    #[tokio::test(flavor = "current_thread")]
    async fn generate_if_needed_defers_row_creation_to_the_page_load_write() {
        let settings = create_test_settings();
        let mut ec_context = EcContext::new_for_test_with_ip(
            None,
            granting_consent(),
            Some("192.0.2.10".to_owned()),
        );
        let graph = KvIdentityGraph::in_memory("gen");

        ec_context
            .generate_if_needed(&settings, Some(&graph))
            .await
            .expect("should mint EC");

        let ec_id = ec_context.ec_value().expect("should set EC").to_owned();
        assert!(
            graph.get(&ec_id).await.expect("should read").is_none(),
            "should not write during generation"
        );
        assert!(
            ec_context.take_pending_entry().is_some(),
            "should hold the new row for finalize"
        );
        assert!(
            matches!(ec_context.kv_snapshot(), EcKvSnapshot::Missing { .. }),
            "should record missing row"
        );
    }

    #[test]
    fn cloned_context_never_carries_the_navigation_permit() {
        let mut ec_context = EcContext::default();
        ec_context.set_navigation_permit(NavigationPermit::for_test());

        let mut clone = ec_context.clone();

        assert!(
            clone.take_navigation_permit().is_none(),
            "should drop permit on clone"
        );
        assert!(
            ec_context.take_navigation_permit().is_some(),
            "should keep permit on original"
        );
    }

    #[test]
    fn default_ec_context_is_recovery_ineligible_and_unread() {
        let ec = EcContext::default();
        assert!(
            !ec.recovery_eligible(),
            "a default context must not authorize orphan recovery"
        );
        assert!(
            matches!(ec.kv_snapshot(), EcKvSnapshot::NotRead),
            "a default context must carry no identity-graph state"
        );
    }

    #[test]
    fn read_from_request_does_not_authorize_recovery_from_navigation_headers() {
        // Non-Fastly adapters build EC context through the shared read path and
        // never call `set_recovery_eligible`. Navigation headers alone must not
        // authorize orphan recovery or seed KV state.
        let settings = create_test_settings();
        let ec_id = valid_ec_id("b", "CkEc01");
        let cookie = format!("ts-ec={ec_id}");
        let req = create_test_request(&[("cookie", &cookie), ("sec-fetch-dest", "document")]);

        let ec = EcContext::read_from_request(&settings, &req, &noop_services())
            .expect("should read EC context");

        assert!(
            !ec.recovery_eligible(),
            "the shared read path must never authorize recovery from headers"
        );
        assert!(
            matches!(ec.kv_snapshot(), EcKvSnapshot::NotRead),
            "the shared read path must leave the snapshot unread"
        );
    }

    fn create_test_request(headers: &[(&str, &str)]) -> Request<EdgeBody> {
        let mut builder = Request::builder().method("GET").uri("http://example.com");
        for &(key, value) in headers {
            builder = builder.header(key, value);
        }
        builder
            .body(EdgeBody::empty())
            .expect("should build test request")
    }

    /// Creates a valid EC ID for testing: `{64hex}.{6alnum}`.
    fn valid_ec_id(prefix_char: &str, suffix: &str) -> String {
        format!("{}.{suffix}", prefix_char.repeat(64))
    }

    #[test]
    fn kv_snapshot_distinguishes_non_present_states() {
        assert!(EcKvSnapshot::NotRead.entry_for("ec-1").is_none());
        assert!(
            EcKvSnapshot::Missing {
                ec_id: "ec-1".to_owned()
            }
            .entry_for("ec-1")
            .is_none()
        );
        assert!(
            EcKvSnapshot::Failed {
                ec_id: "ec-1".to_owned()
            }
            .entry_for("ec-1")
            .is_none()
        );
    }

    #[test]
    fn kv_snapshot_present_state_is_bound_to_ec_id() {
        let consent = ConsentContext::default();
        let entry = KvEntry::new(&consent, None, 1_000, "example.com");
        let snapshot = EcKvSnapshot::Present {
            ec_id: "ec-1".to_owned(),
            entry: Box::new(entry.clone()),
            generation: Some(7),
        };

        assert_eq!(snapshot.entry_for("ec-1"), Some(&entry));
        assert_eq!(snapshot.generation_for("ec-1"), Some(7));
        assert!(snapshot.entry_for("ec-2").is_none());
        assert_eq!(snapshot.generation_for("ec-2"), None);
    }

    #[test]
    fn kv_snapshot_retains_persisted_entry_without_generation() {
        let consent = ConsentContext::default();
        let entry = KvEntry::new(&consent, None, 1_000, "example.com");
        let snapshot = EcKvSnapshot::Present {
            ec_id: "ec-1".to_owned(),
            entry: Box::new(entry.clone()),
            generation: None,
        };

        assert_eq!(snapshot.entry_for("ec-1"), Some(&entry));
        assert_eq!(snapshot.generation_for("ec-1"), None);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn leftover_pull_marker_is_expired() {
        let settings = create_test_settings();
        let req = create_test_request(&[("cookie", "ts-ec-pull-complete=x")]);
        let mut ec = EcContext::read_from_request(&settings, &req, &noop_services())
            .expect("should read EC context");
        let mut response = http::Response::new(EdgeBody::empty());

        finalize::ec_finalize_response(
            &settings,
            &mut ec,
            None,
            &registry::PartnerRegistry::empty(),
            &crate::ec::finalize::FinalizeRequest {
                eids_cookie: None,
                sharedid: &crate::ec::sharedid::SharedIdRequest::default(),
                now: Some(crate::ec::eid_types::UnixSeconds::new(
                    crate::ec::current_timestamp(),
                )),
            },
            &mut response,
        )
        .await;

        assert!(
            response
                .headers()
                .get_all(http::header::SET_COOKIE)
                .iter()
                .filter_map(|value| value.to_str().ok())
                .any(|cookie| cookie.starts_with("ts-ec-pull-complete=;")
                    && cookie.contains("Max-Age=0")),
            "should expire the leftover marker"
        );
    }

    #[test]
    fn read_from_request_ignores_header_ec() {
        let settings = create_test_settings();
        let ec_id = valid_ec_id("a", "HdrEc1");
        let req = create_test_request(&[("x-ts-ec", &ec_id)]);

        let ec = EcContext::read_from_request(&settings, &req, &noop_services())
            .expect("should read EC context");

        assert!(ec.ec_value().is_none(), "should ignore EC from header");
        assert!(!ec.ec_was_present(), "should not detect EC from header");
        assert!(!ec.cookie_was_present(), "should not detect cookie");
        assert!(!ec.ec_generated(), "should not mark as generated");
    }

    #[test]
    fn read_from_request_finds_the_pull_marker_in_a_later_cookie_field() {
        let settings = create_test_settings();
        let marker = format!("{COOKIE_TS_EC_PULL_COMPLETE}=1");
        let req = create_test_request(&[("cookie", "other=1"), ("cookie", &marker)]);

        let ec = EcContext::read_from_request(&settings, &req, &noop_services())
            .expect("should read EC context");

        assert!(
            ec.pull_marker_present(),
            "should detect the retired pull marker in a later Cookie field"
        );
    }

    #[test]
    fn prebid_user_id_optout_withholds_every_source_without_a_provider() {
        let settings = create_test_settings();
        let mut req = Request::builder()
            .header(http::header::COOKIE, "unrelated=present")
            .body(EdgeBody::empty())
            .expect("should build request");
        req.headers_mut().append(
            http::header::COOKIE,
            "_pbjs_id_optout="
                .parse()
                .expect("should add empty marker in later field"),
        );
        let context = EcContext::read_from_request(&settings, &req, &noop_services())
            .expect("should read request identity");
        for source in ["pubcid.org", "sharedid.org", "other.example.com"] {
            assert!(
                context.source_opted_out_in_cookies(source),
                "should withhold {source} under global opt-out"
            );
        }
    }

    #[test]
    fn read_from_request_finds_the_mirror_in_a_later_cookie_field() {
        let settings = create_test_settings();
        let mirror = format!("{COOKIE_TS_EIDS_MIRROR}=m-1");
        let req = create_test_request(&[("cookie", "other=1"), ("cookie", &mirror)]);

        let ec = EcContext::read_from_request(&settings, &req, &noop_services())
            .expect("should read EC context");

        assert_eq!(
            ec.mirror_cookie(),
            Some("m-1"),
            "should capture the mirror from a later Cookie field"
        );
    }

    #[test]
    fn split_cookie_fields_resolve_the_same_identity_and_consent_as_one_field() {
        let settings = create_test_settings();
        let id = valid_ec_id("b", "CkEc01");
        let stale = valid_ec_id("a", "CkEc02");
        let last = format!("ts-ec={id}; __gpp=DBABLA~BVQqAAAAAgA.QA; __gpp_sid=7");
        for first in [
            "city=Zürich".to_owned(),
            format!("ts-ec={stale}; __gpp_sid=9"),
        ] {
            for req in [
                create_test_request(&[("cookie", &first), ("cookie", &last)]),
                create_test_request(&[("cookie", &format!("{first}; {last}"))]),
            ] {
                let ec = EcContext::read_from_request(&settings, &req, &noop_services())
                    .expect("should read EC context");
                assert_eq!(ec.ec_value(), Some(id.as_str()), "should keep the last EC");
                assert_eq!(
                    ec.consent().raw_gpp_string.as_deref(),
                    Some("DBABLA~BVQqAAAAAgA.QA"),
                    "should read consent from the later field"
                );
                assert_eq!(
                    ec.consent().applicable_sections.as_deref(),
                    Some([7].as_slice()),
                    "should keep the last section list"
                );
            }
        }
    }

    #[test]
    fn read_from_request_with_cookie_ec() {
        let settings = create_test_settings();
        let ec_id = valid_ec_id("b", "CkEc01");
        let cookie = format!("ts-ec={ec_id}");
        let req = create_test_request(&[("cookie", &cookie)]);

        let ec = EcContext::read_from_request(&settings, &req, &noop_services())
            .expect("should read EC context");

        assert_eq!(ec.ec_value(), Some(ec_id.as_str()));
        assert!(ec.ec_was_present(), "should detect EC from cookie");
        assert!(ec.cookie_was_present(), "should detect cookie");
        assert!(!ec.ec_generated(), "should not mark as generated");
    }

    #[test]
    fn read_from_request_cookie_is_authoritative_when_header_present() {
        let settings = create_test_settings();
        let header_id = valid_ec_id("a", "Hdr001");
        let cookie_id = valid_ec_id("b", "Ck0001");
        let cookie = format!("ts-ec={cookie_id}");
        let req = create_test_request(&[("x-ts-ec", &header_id), ("cookie", &cookie)]);

        let ec = EcContext::read_from_request(&settings, &req, &noop_services())
            .expect("should read EC context");

        assert_eq!(
            ec.ec_value(),
            Some(cookie_id.as_str()),
            "should use cookie instead of header"
        );
        assert!(ec.cookie_was_present(), "should still detect cookie");
    }

    #[test]
    fn read_from_request_no_ec() {
        let settings = create_test_settings();
        let req = create_test_request(&[]);

        let ec = EcContext::read_from_request(&settings, &req, &noop_services())
            .expect("should read EC context");

        assert!(ec.ec_value().is_none(), "should have no EC value");
        assert!(!ec.ec_was_present(), "should not detect EC");
        assert!(!ec.cookie_was_present(), "should not detect cookie");
    }

    #[test]
    fn read_from_request_uses_cookie_when_malformed_header_present() {
        let settings = create_test_settings();
        let cookie_id = valid_ec_id("c", "FbCk01");
        let cookie = format!("ts-ec={cookie_id}");
        let req = create_test_request(&[("x-ts-ec", "malformed-header"), ("cookie", &cookie)]);

        let ec = EcContext::read_from_request(&settings, &req, &noop_services())
            .expect("should read EC context");

        assert_eq!(
            ec.ec_value(),
            Some(cookie_id.as_str()),
            "should use cookie when header is malformed"
        );
        assert!(ec.cookie_was_present(), "should detect cookie");
    }

    #[test]
    fn read_from_request_discards_malformed_header_and_cookie() {
        let settings = create_test_settings();
        let req = create_test_request(&[("x-ts-ec", "bad-header"), ("cookie", "ts-ec=bad-cookie")]);

        let ec = EcContext::read_from_request(&settings, &req, &noop_services())
            .expect("should read EC context");

        assert!(
            ec.ec_value().is_none(),
            "should discard both malformed header and cookie"
        );
        assert!(
            !ec.ec_was_present(),
            "ec_was_present should be false when no valid EC found"
        );
        assert!(
            ec.cookie_was_present(),
            "cookie_was_present should still be true for withdrawal path"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn generate_if_needed_skips_when_ec_exists() {
        let settings = create_test_settings();
        let ec_id = valid_ec_id("d", "Exist1");
        let cookie = format!("ts-ec={ec_id}");
        let req = create_test_request(&[("cookie", &cookie)]);

        let mut ec = EcContext::read_from_request(&settings, &req, &noop_services())
            .expect("should read EC context");
        ec.generate_if_needed(&settings, None)
            .await
            .expect("should not error when EC already exists");

        assert_eq!(
            ec.ec_value(),
            Some(ec_id.as_str()),
            "should keep existing EC"
        );
        assert!(!ec.ec_generated(), "should not mark as generated");
    }

    #[test]
    fn log_id_never_emits_more_than_the_redacted_prefix() {
        // A byte index inside a multi-byte character used to make the
        // truncation fall back to the whole value, printing in full the
        // identifier this redacts.
        let boundary_splitting = "abcdefg\u{e9}-tail-that-must-not-be-logged";
        let redacted = log_id(boundary_splitting);

        assert!(
            !redacted.contains("must-not-be-logged"),
            "should not disclose the rest of the identifier: {redacted}"
        );
        assert_eq!(
            redacted.chars().count(),
            9,
            "should be eight characters plus the ellipsis: {redacted}"
        );

        // The ordinary case is unchanged.
        assert_eq!(log_id("0123456789abcdef.ABC123"), "01234567\u{2026}");
        // A value shorter than the prefix is emitted whole, which is all there is.
        assert_eq!(log_id("abc"), "abc\u{2026}");
    }

    #[test]
    fn existing_cookie_ec_id_returns_cookie_value() {
        let settings = create_test_settings();

        // With cookie present (valid format)
        let cookie_ec = valid_ec_id("e", "CkVal1");
        let cookie = format!("ts-ec={cookie_ec}");
        let req = create_test_request(&[("cookie", &cookie)]);
        let ec = EcContext::read_from_request(&settings, &req, &noop_services())
            .expect("should read EC context");
        assert_eq!(
            ec.existing_cookie_ec_id(),
            Some(cookie_ec.as_str()),
            "should return cookie EC ID"
        );

        // With only header (no cookie)
        let header_ec = valid_ec_id("f", "HdrVl1");
        let req = create_test_request(&[("x-ts-ec", &header_ec)]);
        let ec = EcContext::read_from_request(&settings, &req, &noop_services())
            .expect("should read EC context");
        assert!(
            ec.existing_cookie_ec_id().is_none(),
            "should return None when only header is present"
        );

        // With both header and cookie — should return cookie value
        let header_ec2 = valid_ec_id("a", "Hdr002");
        let cookie_ec2 = valid_ec_id("b", "Ck0002");
        let cookie2 = format!("ts-ec={cookie_ec2}");
        let req = create_test_request(&[("x-ts-ec", &header_ec2), ("cookie", &cookie2)]);
        let ec = EcContext::read_from_request(&settings, &req, &noop_services())
            .expect("should read EC context");
        assert_eq!(
            ec.ec_value(),
            Some(cookie_ec2.as_str()),
            "should use cookie as active EC"
        );
        assert_eq!(
            ec.existing_cookie_ec_id(),
            Some(cookie_ec2.as_str()),
            "should return cookie value for revocation even when header is present"
        );
    }

    #[test]
    fn std_system_time_now_tracks_std_clock() {
        let before = std::time::SystemTime::now();

        let now = std_system_time_now();

        let after = std::time::SystemTime::now();
        assert!(
            before <= now && now <= after,
            "should fall between std clock reads taken before and after"
        );
    }
}
