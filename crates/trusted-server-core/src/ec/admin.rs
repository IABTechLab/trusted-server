//! Admin endpoints for inspecting EC identity state.
//!
//! Serves `GET /_ts/admin/ec` (EC ID taken from the request's `ts-ec`
//! cookie) and `GET /_ts/admin/ec/{id}` (explicit EC ID). Returns the raw
//! stored [`KvEntry`] plus a derived view of the EIDs the auction would
//! attach, so operators can debug KV-to-auction propagation without KV
//! console access.
//!
//! Also serves `GET /_ts/admin/eids`, which echoes the request's `ts-eids`
//! and `sharedId` cookies with an ingestion preview — the client-side half
//! of EID propagation that is never stored server-side.
//!
//! Authentication is enforced by the `^/_ts/admin` basic-auth handler
//! configuration; startup validation rejects configs that leave these paths
//! uncovered (see `Settings::ADMIN_ENDPOINTS`). Because the endpoints are
//! auth-gated and operator-facing, responses intentionally include full
//! internal detail (raw consent strings, partner UIDs, parse errors).

use std::collections::BTreeMap;

use http::{HeaderValue, Method, Request, Response, StatusCode, header};
use serde::Serialize;
use serde_json::Value as JsonValue;

use edgezero_core::body::Body as EdgeBody;
use error_stack::{Report, ResultExt as _};

use crate::consent::ConsentContext;
use crate::constants::COOKIE_TS_EIDS;
use crate::cookies::extract_cookie_value;
use crate::error::TrustedServerError;
use crate::openrtb::Eid;

use super::current_timestamp;
use super::eid_types::UnixSeconds;
use super::eids::{StoredRecordPolicy, stored_record_policy};
use super::generation::is_valid_ec_id;
use super::kv::KvIdentityGraph;
use super::kv_backend::EcKvLookup;
use super::kv_types::{KvEntry, KvMetadata, KvPartnerId};
use super::log_id;
use super::prebid_eids::{
    analyze_prebid_eids_cookie, collect_sharedid_update, dedupe_partner_updates, is_valid_eid_uid,
    partner_for_source,
};
use super::registry::PartnerRegistry;
use super::sharedid::{SharedIdRequest, drop_opted_out_sharedid_updates};
use crate::reserved_path::reaches_reserved_path;

/// Route prefix shared by the cookie-based and explicit-ID lookup routes.
pub(super) const ADMIN_EC_PATH: &str = "/_ts/admin/ec";

/// Route used by the request-only EID cookie diagnostic.
pub(super) const ADMIN_EIDS_PATH: &str = "/_ts/admin/eids";

/// Reserved Trusted Server admin prefix.
///
/// Mirrors the documented `^/_ts/admin` basic-auth handler regex, so every
/// path that handler authenticates is also reserved at the fallback boundary.
/// Matching on the bare prefix — rather than on `/_ts/admin` plus a literal
/// `/` — also covers percent-encoded separators such as `/_ts/admin%2Fec`,
/// which the auth handler matches but a literal-slash check does not.
const ADMIN_NAMESPACE_PREFIX: &str = "/_ts/admin";

/// Retired non-`/_ts` admin key alias prefix.
///
/// The exact `/admin/keys/rotate` and `/admin/keys/deactivate` aliases are
/// routed to a local deny by each adapter; the rest of the retired namespace
/// (trailing, descendant, and encoded-separator forms) is reserved here.
const RETIRED_ADMIN_KEYS_PREFIX: &str = "/admin/keys";

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum AdminDiagnosticShape {
    ValidResource,
    Malformed,
}

fn admin_diagnostic_shape(path: &str) -> Option<AdminDiagnosticShape> {
    if path == ADMIN_EC_PATH || path == ADMIN_EIDS_PATH {
        return Some(AdminDiagnosticShape::ValidResource);
    }

    if let Some(remainder) = path.strip_prefix("/_ts/admin/ec/") {
        return Some(if !remainder.is_empty() && !remainder.contains('/') {
            AdminDiagnosticShape::ValidResource
        } else {
            AdminDiagnosticShape::Malformed
        });
    }

    // Reserve the complete admin namespace at the publisher-fallback boundary.
    // A successfully authenticated malformed or future admin path must never
    // forward its Authorization header or body to the publisher origin.
    reserves_admin_namespace(path).then_some(AdminDiagnosticShape::Malformed)
}

/// Returns whether `path` reaches a reserved admin namespace in any form a
/// later hop may act on.
///
/// Multi-encoded separators such as `/admin%252Fkeys/rotate`, dot segments
/// such as `/x/../_ts/admin/ec`, and repeated slashes such as `//_ts/admin/ec`
/// all count; see [`reaches_reserved_path`].
fn reserves_admin_namespace(path: &str) -> bool {
    reaches_reserved_path(path, is_reserved_admin_path)
}

/// Returns whether `path` sits in a namespace that must never reach publisher
/// fallback, because doing so would forward Trusted Server admin credentials
/// and request bodies to the publisher origin.
fn is_reserved_admin_path(path: &[u8]) -> bool {
    // `/_ts/admin` is matched on the bare prefix because the unanchored
    // `^/_ts/admin` auth regex authenticates those paths too. No auth handler
    // matches the retired `/admin/keys` alias, so only the alias itself and its
    // separator descendants are reserved: a bare prefix there would also deny
    // unrelated publisher paths such as `/admin/keystore`.
    path.starts_with(ADMIN_NAMESPACE_PREFIX.as_bytes())
        || path == RETIRED_ADMIN_KEYS_PREFIX.as_bytes()
        || path
            .strip_prefix(RETIRED_ADMIN_KEYS_PREFIX.as_bytes())
            .is_some_and(|remainder| remainder.starts_with(b"/"))
}

/// Returns a local denial response when an admin diagnostic request reaches
/// an adapter's publisher fallback.
///
/// Valid diagnostic resources reject non-GET methods with `405 Method Not
/// Allowed`. Malformed, trailing, unknown, and any valid GET admin route that
/// unexpectedly reaches fallback return `404 Not Found`. The reservation
/// spans the whole `/_ts/admin` prefix — including percent-encoded separators
/// such as `/_ts/admin%2Fec` — plus the retired `/admin/keys` alias namespace,
/// evaluated on the raw path and on each of its bounded percent-decodings.
/// Paths outside those namespaces return `None`, preserving normal fallback.
#[must_use]
pub fn deny_admin_diagnostic_fallback(req: &Request<EdgeBody>) -> Option<Response<EdgeBody>> {
    let shape = admin_diagnostic_shape(req.uri().path())?;
    let mut response =
        if shape == AdminDiagnosticShape::ValidResource && req.method() != Method::GET {
            json_error(StatusCode::METHOD_NOT_ALLOWED, "method not allowed")
        } else {
            json_error(StatusCode::NOT_FOUND, "admin diagnostic route not found")
        };

    if response.status() == StatusCode::METHOD_NOT_ALLOWED {
        response
            .headers_mut()
            .insert(header::ALLOW, HeaderValue::from_static("GET"));
    }

    Some(response)
}

/// Successful admin EC lookup payload.
#[derive(Debug, Serialize)]
struct AdminEcLookupResponse {
    /// The EC ID that was looked up.
    ec_id: String,
    /// Platform KV store name the entry was read from.
    store: String,
    /// Store generation marker for the entry.
    generation: u64,
    /// `true` when the entry is a consent-withdrawal tombstone
    /// (`consent.ok = false`). Absent when the body does not deserialize as a
    /// [`KvEntry`], whether or not the `entry` display could parse it.
    #[serde(skip_serializing_if = "Option::is_none")]
    tombstone: Option<bool>,
    /// The stored JSON with provider IDs filtered, refresh state redacted,
    /// and `created_iso` / `updated_iso` timestamp companions added for
    /// readability. Absent when the body was not valid JSON (see `entry_error`).
    #[serde(skip_serializing_if = "Option::is_none")]
    entry: Option<JsonValue>,
    /// JSON parsing, schema deserialization, or validation failure detail.
    /// A body that is not valid JSON is not shown, because its provider IDs
    /// cannot be checked.
    #[serde(skip_serializing_if = "Option::is_none")]
    entry_error: Option<String>,
    /// The stored KV metadata JSON, when present and parseable.
    #[serde(skip_serializing_if = "Option::is_none")]
    metadata: Option<JsonValue>,
    /// JSON parsing or schema deserialization failure detail for metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    metadata_error: Option<String>,
    /// Derived auction view. Present only when the entry deserializes and
    /// validates, even if the raw `entry` display could not be parsed. That is
    /// the same precondition the auction read path applies, so its absence
    /// means the auction would attach no KV-derived EIDs.
    /// Live requests additionally gate on per-request consent, which is not
    /// reproducible here.
    #[serde(skip_serializing_if = "Option::is_none")]
    auction: Option<AuctionEidsView>,
}

/// What the auction EID decoration would produce for this entry.
#[derive(Debug, Serialize)]
struct AuctionEidsView {
    /// EIDs the auction would attach to `user.eids`, exactly as produced by
    /// the auction resolution path.
    eids: Vec<Eid>,
    /// Stored partner IDs that the auction resolution filters out, with the
    /// reason each was skipped.
    skipped: Vec<SkippedPartnerId>,
}

/// A stored partner ID excluded from auction EIDs.
#[derive(Debug, Serialize)]
struct SkippedPartnerId {
    /// Partner namespace key in the entry's `ids` map.
    source_domain: String,
    /// Why the auction resolution skips it: `empty_uid`, `expired` (no live
    /// provider UID or a legacy record in an owned source), `provider_opted_out`,
    /// `provider_policy` (the stored owner is no longer configured or withheld
    /// by its own consent policy), `not_in_registry`, `bidstream_disabled`, or
    /// `unreadable` (the stored record could not be read and the read dropped
    /// it).
    reason: &'static str,
}

/// Handles `GET /_ts/admin/ec` and `GET /_ts/admin/ec/{id}`.
///
/// Resolves the EC ID from the path when present, falling back to the
/// request's `ts-ec` cookie for the bare route. Responds:
///
/// - `200 OK` with an [`AdminEcLookupResponse`] JSON body when the key
///   exists (including corrupt entries, which are reported with
///   `entry_error`; opaque row bodies are withheld);
/// - `400 Bad Request` when the resolved ID is not a valid EC ID;
/// - `404 Not Found` when the key does not exist, or the bare route was
///   called without a `ts-ec` cookie;
/// - `501 Not Implemented` when no EC identity graph is configured.
///
/// # Errors
///
/// Returns [`TrustedServerError::KvStore`] when the store open or read
/// fails.
pub(super) async fn handle_admin_ec_lookup(
    kv: Option<&KvIdentityGraph>,
    registry: &PartnerRegistry,
    req: &Request<EdgeBody>,
) -> Result<Response<EdgeBody>, Report<TrustedServerError>> {
    let Some(kv) = kv else {
        return Ok(admin_ec_lookup_not_supported());
    };

    let ec_id = match requested_ec_id(req) {
        Ok(ec_id) => ec_id,
        Err(response) => return Ok(*response),
    };

    let Some(lookup) = kv.lookup_raw(&ec_id).await? else {
        log::info!("Admin EC lookup: no entry for '{}'", log_id(&ec_id));
        return Ok(json_error(
            StatusCode::NOT_FOUND,
            "EC entry not found (KV reads are eventually consistent; a very \
             recent entry may not be visible yet)",
        ));
    };

    log::info!("Admin EC lookup: returning entry for '{}'", log_id(&ec_id));
    let payload = build_lookup_response(registry, kv.store_name(), ec_id, &lookup);
    let body =
        serde_json::to_string(&payload).change_context(TrustedServerError::Configuration {
            message: "failed to serialize admin EC lookup response".to_owned(),
        })?;
    Ok(json_response(StatusCode::OK, body))
}

/// Returns the portable response used when an adapter has no EC KV backend.
#[must_use]
fn admin_ec_lookup_not_supported() -> Response<EdgeBody> {
    json_error(
        StatusCode::NOT_IMPLEMENTED,
        "EC identity graph is not configured on this deployment",
    )
}

/// Reads the request's `ts-ec` cookie through the same [`cookie::CookieJar`]
/// path the live EC lifecycle uses.
///
/// The jar keeps the last of any duplicate `ts-ec` pairs; a first-match header
/// scan would let this diagnostic report a different EC record than the request
/// lifecycle — and the auction — actually read.
///
/// Returns the (boxed) error response to send directly when no usable cookie
/// value is available.
fn cookie_ec_id(req: &Request<EdgeBody>) -> Result<String, Box<Response<EdgeBody>>> {
    let parsed = super::parse_ec_from_request(req).map_err(|_| {
        Box::new(json_error(
            StatusCode::BAD_REQUEST,
            "request Cookie header is not valid UTF-8",
        ))
    })?;

    parsed.cookie_ec.ok_or_else(|| {
        Box::new(json_error(
            StatusCode::NOT_FOUND,
            "no EC ID in path and no ts-ec cookie on the request — pass \
             an explicit id: /_ts/admin/ec/{id}",
        ))
    })
}

/// Resolves the EC ID to look up from the path or the `ts-ec` cookie.
///
/// Returns the (boxed) error response to send directly when no valid ID is
/// available.
fn requested_ec_id(req: &Request<EdgeBody>) -> Result<String, Box<Response<EdgeBody>>> {
    let remainder = req
        .uri()
        .path()
        .strip_prefix(ADMIN_EC_PATH)
        .unwrap_or("")
        .trim_matches('/');

    let ec_id = if remainder.is_empty() {
        cookie_ec_id(req)?
    } else {
        remainder.to_owned()
    };

    if !is_valid_ec_id(&ec_id) {
        return Err(Box::new(json_error(
            StatusCode::BAD_REQUEST,
            "invalid EC ID format (expected {64hex}.{6alnum})",
        )));
    }

    Ok(ec_id)
}

/// Builds the success payload from a raw KV lookup.
///
/// Parse failures are reported in the payload rather than propagated, so
/// corrupt entries remain inspectable.
fn build_lookup_response(
    registry: &PartnerRegistry,
    store_name: &str,
    ec_id: String,
    lookup: &EcKvLookup,
) -> AdminEcLookupResponse {
    let mut payload = AdminEcLookupResponse {
        ec_id,
        store: store_name.to_owned(),
        generation: lookup.generation,
        tombstone: None,
        entry: None,
        entry_error: None,
        metadata: None,
        metadata_error: None,
        auction: None,
    };

    // The display parse and the typed read run independently: a value the
    // display parse rejects (an over-deep `ext`, say) can still be skipped
    // alone by the lenient typed read, which then decides the auction view.
    let mut errors = Vec::new();
    match serde_json::from_slice::<JsonValue>(&lookup.body) {
        Ok(mut entry_json) => {
            // Preserve diagnostic fields, but never export an unchecked UID
            // alias or full-fidelity provider record, including in older schemas.
            sanitize_diagnostic_ids(&mut entry_json, registry);
            add_iso_timestamp_companions(&mut entry_json);
            redact_refresh_state(&mut entry_json);
            payload.entry = Some(entry_json);
        }
        Err(error) => {
            // Opaque bytes cannot be filtered by owner; retain the parse error only.
            errors.push(format!("failed to parse entry JSON: {error}"));
        }
    }

    match serde_json::from_slice::<KvEntry>(&lookup.body) {
        Ok(mut entry) => {
            payload.tombstone = Some(!entry.consent.ok);
            // Matches the auction read, which leaves out what it cannot read.
            let skips = entry.drop_unreadable_ids();
            match entry.validate() {
                Ok(()) => {
                    payload.auction = Some(build_auction_view(registry, &entry, &skips.removed));
                }
                Err(message) => errors.push(format!(
                    "entry failed validation (auction reads fail closed \
                     and attach no EIDs): {message}"
                )),
            }
        }
        Err(error) => errors.push(format!("failed to deserialize entry schema: {error}")),
    }
    if !errors.is_empty() {
        payload.entry_error = Some(errors.join("; "));
    }

    match &lookup.metadata {
        None => {}
        Some(bytes) => match serde_json::from_slice::<JsonValue>(bytes) {
            Ok(metadata_json) => {
                payload.metadata = Some(metadata_json);
                if let Err(error) = serde_json::from_slice::<KvMetadata>(bytes) {
                    payload.metadata_error =
                        Some(format!("failed to deserialize metadata schema: {error}"));
                }
            }
            Err(error) => {
                payload.metadata_error = Some(format!(
                    "failed to parse metadata JSON: {error} (raw: {})",
                    String::from_utf8_lossy(bytes)
                ));
            }
        },
    }

    payload
}

/// Adds derived ISO 8601 companions next to the
/// stored unix-seconds timestamps (`created_iso`, `consent.updated_iso`).
///
/// Every stored value, including pre-existing ISO companions, stays untouched.
/// The derived fields exist purely for operator readability when absent.
fn add_iso_timestamp_companions(entry_json: &mut JsonValue) {
    let created = entry_json.get("created").and_then(JsonValue::as_u64);
    let updated = entry_json
        .get("consent")
        .and_then(|consent| consent.get("updated"))
        .and_then(JsonValue::as_u64);
    if let Some(object) = entry_json.as_object_mut() {
        if let Some(iso) = created.and_then(iso_timestamp) {
            object
                .entry("created_iso".to_owned())
                .or_insert(JsonValue::String(iso));
        }
        if let Some(consent) = object.get_mut("consent").and_then(JsonValue::as_object_mut)
            && let Some(iso) = updated.and_then(iso_timestamp)
        {
            consent
                .entry("updated_iso".to_owned())
                .or_insert(JsonValue::String(iso));
        }
    }
}

/// Filters the schema's UID-bearing records as the identity graph does
/// ([`KvPartnerId::apply_provider_policy`]), then drops expired UIDs, while
/// preserving other diagnostics.
fn sanitize_diagnostic_ids(value: &mut JsonValue, registry: &PartnerRegistry) {
    let created = UnixSeconds::new(
        value
            .get("created")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0),
    );
    let now = UnixSeconds::new(current_timestamp());
    let Some(object) = value.as_object_mut() else {
        *value = JsonValue::Null;
        return;
    };
    let Some(ids) = object.get_mut("ids").and_then(JsonValue::as_object_mut) else {
        object.remove("ids");
        return;
    };
    ids.retain(|source, raw| {
        let Ok(mut record) = serde_json::from_value::<KvPartnerId>(raw.clone()) else {
            return false;
        };
        // The lenient read cannot tell who owns the UIDs in an unreadable
        // record, so it is withheld like one that does not decode.
        if record.is_unreadable() {
            return false;
        }
        if !record.is_provider_written() {
            return true;
        }
        record.apply_provider_policy(source, registry, created);
        record.prune_expired(now);
        // Show the lifetime bound the policy derives, as the live read uses
        // it, even where the row has not stored it yet.
        record.store_derived_expiries();
        if record.uid.is_empty() {
            return false;
        }
        let Ok(filtered) = serde_json::to_value(record) else {
            return false;
        };
        let Some(raw) = raw.as_object_mut() else {
            return false;
        };
        raw.insert("uid".to_owned(), filtered["uid"].clone());
        raw.insert("eids".to_owned(), filtered["eids"].clone());
        true
    });
}

/// Placeholder served in place of a provider's private refresh state.
const REDACTED: &str = "[redacted]";

/// Replaces every provider refresh `state` in the entry with [`REDACTED`].
///
/// Refresh state can hold a provider credential (for example a refresh
/// token), so the admin view shows only that it exists and when it is due.
fn redact_refresh_state(value: &mut JsonValue) {
    match value {
        JsonValue::Object(object) => {
            if let Some(state) = object
                .get_mut("refresh")
                .and_then(JsonValue::as_object_mut)
                .and_then(|refresh| refresh.get_mut("state"))
            {
                *state = JsonValue::String(REDACTED.to_owned());
            }
            object.values_mut().for_each(redact_refresh_state);
        }
        JsonValue::Array(items) => items.iter_mut().for_each(redact_refresh_state),
        _ => {}
    }
}

/// Formats a unix-seconds timestamp as ISO 8601 (`yyyy-MM-ddTHH:mm:ss.SSSZ`).
///
/// Returns `None` for values outside the representable date range.
fn iso_timestamp(unix_seconds: u64) -> Option<String> {
    let unix_seconds = i64::try_from(unix_seconds).ok()?;
    chrono::DateTime::from_timestamp(unix_seconds, 0)
        .map(|datetime| datetime.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
}

/// Derives the auction EID view for a valid entry through the same
/// [`KvEntry::live_eids`] resolution the live auction uses, reporting why each
/// stored ID was skipped.
///
/// Vendor consent belongs to the visitor's request, which this diagnostic
/// does not have, so no source is withheld for it here.
///
/// `removed` lists the source domains the read dropped as unreadable; each is
/// reported as `unreadable`.
fn build_auction_view(
    registry: &PartnerRegistry,
    stored: &KvEntry,
    removed: &[String],
) -> AuctionEidsView {
    let now = UnixSeconds::new(current_timestamp());
    // The live auction reads the row through the identity graph, which
    // applies the provider policy first.
    let mut entry = stored.clone();
    entry.apply_provider_policy(registry);
    let eids: Vec<Eid> = entry
        .live_eids(registry, &ConsentContext::default(), now)
        .map(Eid::from)
        .collect();

    let mut skipped = Vec::new();
    for (source_domain, stored_uid) in &stored.ids {
        let reason = match entry.ids.get(source_domain) {
            None if stored_uid.is_provider_written() => "provider_policy",
            None => "empty_uid",
            Some(partner_uid) if partner_uid.has_live_uid(now) => {
                match registry.get(source_domain) {
                    None => "not_in_registry",
                    Some(partner) if !partner.bidstream_enabled => "bidstream_disabled",
                    Some(_) => {
                        match stored_record_policy(
                            source_domain,
                            partner_uid,
                            &entry,
                            registry,
                            now,
                        ) {
                            StoredRecordPolicy::Eligible => continue,
                            StoredRecordPolicy::ProviderOptedOut => "provider_opted_out",
                            StoredRecordPolicy::ExpiredLegacy => "expired",
                        }
                    }
                }
            }
            Some(partner_uid) if partner_uid.is_provider_written() => "expired",
            Some(_) => "empty_uid",
        };
        skipped.push(SkippedPartnerId {
            source_domain: source_domain.clone(),
            reason,
        });
    }

    skipped.extend(removed.iter().map(|source_domain| SkippedPartnerId {
        source_domain: source_domain.clone(),
        reason: "unreadable",
    }));

    AuctionEidsView { eids, skipped }
}

/// Admin EIDs echo payload.
#[derive(Debug, Serialize)]
struct AdminEidsResponse {
    /// Whether a `ts-eids` cookie was present on the request.
    cookie_present: bool,
    /// EIDs parsed from the `ts-eids` cookie. Absent when the cookie is
    /// missing or failed to parse.
    #[serde(skip_serializing_if = "Option::is_none")]
    eids: Option<Vec<Eid>>,
    /// Parse failure detail when the `ts-eids` cookie could not be decoded.
    #[serde(skip_serializing_if = "Option::is_none")]
    parse_error: Option<String>,
    /// Whether the configured `SharedID` cookie was present on the request.
    sharedid_present: bool,
    /// Whether the request carried either `SharedID` opt-out marker, which keeps the
    /// `SharedID` out of the ingestion preview.
    sharedid_opted_out: bool,
    /// Number of partners configured in the registry.
    partners_configured: usize,
    /// Preview of what cookie ingestion would write into the EC entry's
    /// `ids` map on a navigation carrying these cookies.
    ingest: IngestPreview,
}

/// What cookie ingestion would store, and what it would drop.
#[derive(Debug, Serialize)]
struct IngestPreview {
    /// Cookie sources matched to a configured partner, with the UID that
    /// would be stored (deduplicated exactly like the ingestion path).
    matched: Vec<MatchedPartnerId>,
    /// `ts-eids` sources dropped on ingestion, with the reason.
    unmatched: Vec<DroppedEidSource>,
}

/// A cookie-derived partner UID that ingestion would store.
#[derive(Debug, Serialize)]
struct MatchedPartnerId {
    /// Partner namespace key in the EC entry's `ids` map.
    source_domain: String,
    /// The UID that would be stored.
    uid: String,
}

#[derive(Debug, Serialize)]
struct DroppedEidSource {
    /// EID source from the cookie.
    source: String,
    /// Why ingestion would drop the source.
    reason: DroppedEidReason,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum DroppedEidReason {
    NoPartner,
    NoValidUid,
}

/// Handles `GET /_ts/admin/eids`.
///
/// Echoes the request's `ts-eids` cookie and the `SharedID` cookie named
/// `sharedid_cookie`: the parsed EID list plus a preview of what cookie
/// ingestion would write into the EC entry's `ids` map given the configured
/// partner registry. Either `_pubcid_optout` or `_pbjs_id_optout` keeps the `SharedID` out of
/// the preview. Pure request inspection — no KV access — so it works on
/// every adapter.
///
/// Always responds `200 OK`; missing or malformed cookies are reported in
/// the payload instead of as errors.
///
/// # Errors
///
/// Returns [`TrustedServerError::Configuration`] only when the response
/// payload fails JSON serialization.
pub(super) fn handle_admin_eids_lookup(
    registry: &PartnerRegistry,
    sharedid_cookie: Option<&str>,
    req: &Request<EdgeBody>,
) -> Result<Response<EdgeBody>, Report<TrustedServerError>> {
    let eids_cookie = extract_cookie_value(req, COOKIE_TS_EIDS);
    let sharedid = SharedIdRequest::from_request(sharedid_cookie, req);

    let (eids, parse_error, diagnostic_sources, mut updates) = match &eids_cookie {
        None => (None, None, Vec::new(), Vec::new()),
        Some(value) => match analyze_prebid_eids_cookie(value, registry) {
            Ok(analysis) => (
                Some(analysis.eids),
                None,
                analysis.diagnostic_sources,
                analysis.updates,
            ),
            Err(error) => (
                None,
                Some(format!("failed to parse ts-eids cookie: {error}")),
                Vec::new(),
                Vec::new(),
            ),
        },
    };

    // Collect matches from both cookies, then dedupe the same way as response
    // finalization. The preview is cookie-only and ungated: it ignores the
    // `/auction` request-body EIDs, the consent gate on identity-graph writes,
    // and UIDs already stored in KV, so it lists candidate matches rather than
    // exactly what a request would store.
    if let Some(value) = sharedid.readable_value()
        && let Some(update) = collect_sharedid_update(value, registry)
    {
        updates.push(update);
    }
    let matched = drop_opted_out_sharedid_updates(dedupe_partner_updates(updates), &sharedid)
        .into_iter()
        .map(|update| MatchedPartnerId {
            source_domain: update.partner_id,
            uid: update.uid,
        })
        .collect();

    let mut source_has_valid_uid = BTreeMap::new();
    for diagnostic_source in diagnostic_sources {
        let has_valid_uid = diagnostic_source
            .uids
            .iter()
            .any(|uid| is_valid_eid_uid(uid));
        source_has_valid_uid
            .entry(diagnostic_source.source)
            .and_modify(|source_has_valid_uid| *source_has_valid_uid |= has_valid_uid)
            .or_insert(has_valid_uid);
    }
    let unmatched = source_has_valid_uid
        .into_iter()
        .filter_map(|(source, has_valid_uid)| {
            let reason = if partner_for_source(&source, registry).is_none() {
                DroppedEidReason::NoPartner
            } else if !has_valid_uid {
                DroppedEidReason::NoValidUid
            } else {
                return None;
            };
            Some(DroppedEidSource { source, reason })
        })
        .collect();

    let payload = AdminEidsResponse {
        cookie_present: eids_cookie.is_some(),
        eids,
        parse_error,
        sharedid_present: sharedid.has_value(),
        sharedid_opted_out: sharedid.opted_out(),
        partners_configured: registry.len(),
        ingest: IngestPreview { matched, unmatched },
    };

    let body =
        serde_json::to_string(&payload).change_context(TrustedServerError::Configuration {
            message: "failed to serialize admin EIDs response".to_owned(),
        })?;
    Ok(json_response(StatusCode::OK, body))
}

fn json_error(status: StatusCode, message: &str) -> Response<EdgeBody> {
    let body = serde_json::json!({ "error": message });
    json_response(status, body.to_string())
}

fn json_response(status: StatusCode, body: String) -> Response<EdgeBody> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, mime::APPLICATION_JSON.as_ref())
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(EdgeBody::from(body.into_bytes()))
        .expect("should build admin EC lookup response")
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};

    use crate::ec::kv::TombstoneOutcome;
    use crate::ec::sharedid::LEGACY_SHAREDID_COOKIE;

    use super::*;
    use crate::ec::eid_types::{AgentType, EidFields, Expiry, ProviderId, UidValue};
    use crate::ec::kv_backend::test_support::InMemoryEcKv;
    use crate::ec::kv_backend::{EcKvStore as _, EcKvWrite, EcKvWriteMode};
    use crate::ec::kv_types::{KvEid, KvPartnerId, KvUid};
    use crate::redacted::Redacted;
    use crate::settings::EcPartner;

    fn test_ec_id() -> String {
        format!("{}.abc123", "a".repeat(64))
    }

    fn make_test_partner(source_domain: &str, bidstream_enabled: bool) -> EcPartner {
        EcPartner {
            name: format!("Partner {source_domain}"),
            source_domain: source_domain.to_owned(),
            openrtb_atype: EcPartner::default_openrtb_atype(),
            bidstream_enabled,
            mirror_enabled: false,
            uid_lifetime_days: None,
            api_token: Some(Redacted::new(format!("test-token-{source_domain:-<32}"))),
            batch_rate_limit: EcPartner::default_batch_rate_limit(),
            pull_sync_enabled: false,
            pull_sync_url: None,
            pull_sync_allowed_domains: vec![],
            pull_sync_ttl_sec: EcPartner::default_pull_sync_ttl_sec(),
            pull_sync_rate_limit: EcPartner::default_pull_sync_rate_limit(),
            ts_pull_token: None,
            tcf_vendor_id: None,
        }
    }

    fn test_registry() -> PartnerRegistry {
        PartnerRegistry::from_config(&[
            make_test_partner("bidstream.example", true),
            make_test_partner("disabled.example", false),
        ])
        .expect("should build test partner registry")
    }

    fn get_request(path: &str) -> Request<EdgeBody> {
        Request::builder()
            .method("GET")
            .uri(format!("https://edge.example.com{path}"))
            .body(EdgeBody::empty())
            .expect("should build test request")
    }

    fn get_request_with_cookie(path: &str, cookie: &str) -> Request<EdgeBody> {
        Request::builder()
            .method("GET")
            .uri(format!("https://edge.example.com{path}"))
            .header(header::COOKIE, cookie)
            .body(EdgeBody::empty())
            .expect("should build test request")
    }

    fn request_with_method(method: http::Method, path: &str) -> Request<EdgeBody> {
        Request::builder()
            .method(method)
            .uri(format!("https://edge.example.com{path}"))
            .body(EdgeBody::empty())
            .expect("should build test request")
    }

    async fn kv_with_entry(ec_id: &str, entry: &KvEntry) -> KvIdentityGraph {
        let kv = KvIdentityGraph::in_memory("test-store");
        kv.create(ec_id, entry).await.expect("should seed KV entry");
        kv
    }

    async fn kv_with_raw_body(ec_id: &str, body: &str) -> KvIdentityGraph {
        let metadata = serde_json::json!({ "ok": true, "country": "US", "v": 1 }).to_string();
        kv_with_raw_body_and_metadata(ec_id, body, &metadata).await
    }

    async fn kv_with_raw_body_and_metadata(
        ec_id: &str,
        body: &str,
        metadata: &str,
    ) -> KvIdentityGraph {
        let store = InMemoryEcKv::new("test-store");
        store
            .insert(
                ec_id,
                EcKvWrite {
                    body,
                    metadata,
                    ttl: Duration::from_secs(60),
                    mode: EcKvWriteMode::Add,
                },
            )
            .await
            .expect("should seed raw KV body");
        KvIdentityGraph::new(store)
    }

    fn response_json(response: Response<EdgeBody>) -> JsonValue {
        serde_json::from_slice(&response.into_body().into_bytes().unwrap_or_default())
            .expect("should parse response body as JSON")
    }

    fn sample_entry() -> KvEntry {
        let mut entry = KvEntry::minimal("bidstream.example", "uid-live", 1_741_824_000);
        entry.ids.insert(
            "disabled.example".to_owned(),
            KvPartnerId::single("uid-disabled".to_owned()),
        );
        entry.ids.insert(
            "unknown.example".to_owned(),
            KvPartnerId::single("uid-unknown".to_owned()),
        );
        entry
    }

    #[test]
    fn admin_fallback_reserves_only_admin_diagnostic_paths() {
        let ec_id = test_ec_id();
        let wrong_methods = [
            http::Method::POST,
            http::Method::HEAD,
            http::Method::OPTIONS,
            http::Method::PUT,
            http::Method::PATCH,
            http::Method::DELETE,
        ];
        let any_method = [http::Method::GET, http::Method::POST];
        let post = [http::Method::POST];
        let wrong_method_paths = [
            "/_ts/admin/ec".to_owned(),
            format!("/_ts/admin/ec/{ec_id}"),
            "/_ts/admin/eids".to_owned(),
        ];
        let malformed = [
            "/_ts/admin/ec/".to_owned(),
            format!("/_ts/admin/ec/{ec_id}/extra"),
            "/_ts/admin/eids/".to_owned(),
            "/_ts/admin/eids/extra".to_owned(),
            "/_ts/admin/eids.json".to_owned(),
            "/_ts/admin/ec;foo".to_owned(),
            format!("/_ts/admin/ec%2F{ec_id}"),
            "/_ts/admin/unknown".to_owned(),
        ];
        for (case, paths, methods, expected, headers_checked) in [
            (
                "unsupported method",
                wrong_method_paths
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                wrong_methods.as_slice(),
                Some(StatusCode::METHOD_NOT_ALLOWED),
                true,
            ),
            (
                "malformed admin path",
                malformed.iter().map(String::as_str).collect(),
                any_method.as_slice(),
                Some(StatusCode::NOT_FOUND),
                true,
            ),
            (
                "encoded admin separators",
                [
                    "/_ts/admin%2Fec",
                    "/_ts/admin%2fec",
                    "/_ts/admin%2Fkeys/rotate",
                    "/_ts/admin%252Fec",
                    "/_ts/admin%5Cec",
                    "/_ts/adminec",
                    "/%5Fts/admin/ec",
                ]
                .to_vec(),
                any_method.as_slice(),
                Some(StatusCode::NOT_FOUND),
                false,
            ),
            (
                "retired admin keys namespace",
                [
                    "/admin/keys",
                    "/admin/keys/",
                    "/admin/keys/rotate/",
                    "/admin/keys/rotate/extra",
                    "/admin/keys%2Frotate",
                    "/admin/keys%2frotate",
                    "/admin%2Fkeys/rotate",
                    "/admin%2fkeys%2Frotate",
                    "//admin/keys/rotate",
                    "/x/../admin/keys/rotate",
                ]
                .to_vec(),
                any_method.as_slice(),
                Some(StatusCode::NOT_FOUND),
                false,
            ),
            (
                "multi-encoded and normalized admin paths",
                [
                    "/admin%252Fkeys/rotate",
                    "/admin/keys%252Frotate",
                    "/admin%25252Fkeys/rotate",
                    "/_ts%252Fadmin/ec",
                    "/_ts%2Fadmin/ec%FF",
                    "//_ts/admin/ec",
                    "/x/../_ts/admin/ec",
                    "/x/%2e%2e/_ts/admin/ec",
                ]
                .to_vec(),
                any_method.as_slice(),
                Some(StatusCode::NOT_FOUND),
                false,
            ),
            (
                "unrelated publisher paths",
                [
                    "/articles/example",
                    "/admin",
                    "/admin/login",
                    "/admin/keyboards",
                    "/admin/keystore",
                    "/admin/keys%25store",
                    "/articles/100%25-organic",
                    "//articles/example",
                    "/admin/../articles/keys",
                ]
                .to_vec(),
                post.as_slice(),
                None,
                false,
            ),
        ] {
            for path in paths {
                for method in methods {
                    let request = request_with_method(method.clone(), path);
                    let response = deny_admin_diagnostic_fallback(&request);
                    assert_eq!(
                        response.as_ref().map(http::Response::status),
                        expected,
                        "{case}/{method} {path}: should deny only reserved paths locally"
                    );
                    if headers_checked {
                        let response = response.unwrap_or_else(|| {
                            panic!("{case}/{method} {path}: should deny admin fallback")
                        });
                        assert_eq!(
                            response
                                .headers()
                                .get(header::CACHE_CONTROL)
                                .and_then(|v| v.to_str().ok()),
                            Some("no-store"),
                            "{case}/{method} {path}: should not cache"
                        );
                        if expected == Some(StatusCode::METHOD_NOT_ALLOWED) {
                            assert_eq!(
                                response
                                    .headers()
                                    .get(header::ALLOW)
                                    .and_then(|v| v.to_str().ok()),
                                Some("GET"),
                                "{case}/{method} {path}: should advertise GET"
                            );
                        }
                    }
                }
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn returns_entry_with_auction_view() {
        let ec_id = test_ec_id();
        let kv = kv_with_entry(&ec_id, &sample_entry()).await;
        let req = get_request(&format!("/_ts/admin/ec/{ec_id}"));

        let response = handle_admin_ec_lookup(Some(&kv), &test_registry(), &req)
            .await
            .expect("should handle lookup");

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store"),
            "should send no-store on admin responses"
        );

        let json = response_json(response);
        assert_eq!(json["ec_id"], ec_id.as_str());
        assert_eq!(json["store"], "test-store");
        assert_eq!(json["tombstone"], false);
        assert_eq!(
            json["entry"]["ids"]["bidstream.example"]["uid"], "uid-live",
            "should echo the stored entry verbatim"
        );
        assert_eq!(
            json["entry"]["created"], 1_741_824_000_u64,
            "should keep the stored unix-seconds timestamp"
        );
        assert_eq!(
            json["entry"]["created_iso"], "2025-03-13T00:00:00.000Z",
            "should add an ISO 8601 companion for created"
        );
        assert_eq!(
            json["entry"]["consent"]["updated_iso"], "2025-03-13T00:00:00.000Z",
            "should add an ISO 8601 companion for consent.updated"
        );

        let eids = json["auction"]["eids"]
            .as_array()
            .expect("should have auction eids");
        assert_eq!(eids.len(), 1, "should resolve only the bidstream partner");
        assert_eq!(eids[0]["source"], "bidstream.example");
        assert_eq!(eids[0]["uids"][0]["id"], "uid-live");

        let skipped = json["auction"]["skipped"]
            .as_array()
            .expect("should have skipped list");
        assert_eq!(skipped.len(), 2, "should report both filtered partners");
        assert!(
            skipped
                .iter()
                .any(|s| s["source_domain"] == "disabled.example"
                    && s["reason"] == "bidstream_disabled"),
            "should report the bidstream-disabled partner"
        );
        assert!(
            skipped.iter().any(
                |s| s["source_domain"] == "unknown.example" && s["reason"] == "not_in_registry"
            ),
            "should report the unregistered partner"
        );
        // A legacy row keeps raw fields that the auction projection does not use.
        let body = serde_json::json!({
            "v": 1,
            "created": 1_741_824_000_u64,
            "created_iso": "stored-created-iso",
            "future_top_level": { "enabled": true },
            "consent": {
                "ok": true,
                "updated": 1_741_824_000_u64,
                "updated_iso": "stored-updated-iso",
                "future_consent": "preserve-me"
            },
            "geo": { "country": "US" },
            "pub_properties": {
                "origin_domain": "example.com",
                "seen_domains": {
                    "example.com": { "first": 1000, "last": 1200, "visits": 3 }
                }
            },
            "ids": {
                "bidstream.example": { "uid": "uid-live", "synced": 1100 }
            }
        })
        .to_string();
        let metadata = serde_json::json!({
            "ok": true,
            "country": "US",
            "v": 1,
            "future_metadata": { "source": "edge" }
        })
        .to_string();
        let kv = kv_with_raw_body_and_metadata(&ec_id, &body, &metadata).await;

        let response = handle_admin_ec_lookup(Some(&kv), &test_registry(), &req)
            .await
            .expect("should handle raw lookup");
        let json = response_json(response);
        assert_eq!(json["entry"]["future_top_level"]["enabled"], true);
        assert_eq!(json["entry"]["consent"]["future_consent"], "preserve-me");
        assert_eq!(json["entry"]["ids"]["bidstream.example"]["synced"], 1100);
        assert!(
            json["entry"]["pub_properties"]["seen_domains"].is_object(),
            "legacy map-shaped seen_domains should remain unchanged"
        );
        assert_eq!(json["entry"]["created_iso"], "stored-created-iso");
        assert_eq!(
            json["entry"]["consent"]["updated_iso"],
            "stored-updated-iso"
        );
        assert_eq!(json["metadata"]["future_metadata"]["source"], "edge");
        assert_eq!(json["auction"]["eids"][0]["source"], "bidstream.example");
    }

    /// Serializes [`sample_entry`] with `record` stored under `source`.
    fn sample_body_with(source: &str, record: &JsonValue) -> String {
        let mut body = serde_json::to_value(sample_entry()).expect("should serialize entry");
        body["ids"][source] = record.clone();
        body.to_string()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn auction_view_survives_a_display_parse_failure() {
        let ec_id = test_ec_id();
        // Deeper than the display parse's recursion limit; the typed read
        // skips this `ext` alone and keeps the UID.
        let deep = format!("{}1{}", "[".repeat(200), "]".repeat(200));
        let record = serde_json::json!({
            "uid": "uid-live",
            "eids": [{ "ext": "DEEP", "uids": [{ "id": "uid-live", "atype": 1 }] }]
        });
        let body = sample_body_with("bidstream.example", &record).replace("\"DEEP\"", &deep);
        let kv = kv_with_raw_body(&ec_id, &body).await;
        let req = get_request(&format!("/_ts/admin/ec/{ec_id}"));

        let response = handle_admin_ec_lookup(Some(&kv), &test_registry(), &req)
            .await
            .expect("should handle lookup");
        let json = response_json(response);

        assert!(
            json["entry_error"]
                .as_str()
                .expect("should report the display parse failure")
                .contains("failed to parse entry JSON"),
            "should keep the display error"
        );
        assert!(
            json.get("raw_body").is_none(),
            "should withhold raw bytes whose owners cannot be checked"
        );
        assert_eq!(
            json["tombstone"], false,
            "should report the tombstone state from the typed read"
        );
        assert_eq!(
            json["auction"]["eids"][0]["uids"][0]["id"], "uid-live",
            "should still preview the UID the typed read keeps"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn auction_view_reports_unreadable_partners() {
        let ec_id = test_ec_id();
        let body = sample_body_with(
            "broken.example",
            &serde_json::json!({
                "uid": "orphan-provider-uid",
                "eids": [{ "uids": [{
                    "id": "orphan-provider-uid", "atype": -1, "owner": "removed-provider"
                }] }]
            }),
        );
        let kv = kv_with_raw_body(&ec_id, &body).await;
        let req = get_request(&format!("/_ts/admin/ec/{ec_id}"));

        let response = handle_admin_ec_lookup(Some(&kv), &test_registry(), &req)
            .await
            .expect("should handle lookup");
        let json = response_json(response);

        assert!(
            !json.to_string().contains("orphan-provider-uid"),
            "should withhold a record whose UID owners cannot be checked"
        );
        let skipped = json["auction"]["skipped"]
            .as_array()
            .expect("should have skipped list");
        assert!(
            skipped
                .iter()
                .any(|s| s["source_domain"] == "broken.example" && s["reason"] == "unreadable"),
            "should report the unreadable partner"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn invalid_rows_remain_visible_without_auction_view() {
        let ec_id = test_ec_id();
        let req = get_request(&format!("/_ts/admin/ec/{ec_id}"));
        for (case, body, reason, entry) in [
            (
                "parse error",
                "not json at all".to_owned(),
                "failed to parse entry JSON",
                None,
            ),
            (
                "schema error",
                serde_json::json!({"future": "value"}).to_string(),
                "failed to deserialize entry schema",
                Some(("future", serde_json::json!("value"))),
            ),
            (
                "unsupported version",
                serde_json::json!({"v": 99, "created": 1000,
                "consent": {"ok": true, "updated": 1000}, "geo": {"country": "US"}})
                .to_string(),
                "failed validation",
                Some(("v", serde_json::json!(99))),
            ),
        ] {
            let kv = kv_with_raw_body(&ec_id, &body).await;

            let response = handle_admin_ec_lookup(Some(&kv), &test_registry(), &req)
                .await
                .expect("should handle lookup");

            assert_eq!(
                response.status(),
                StatusCode::OK,
                "{case}: should let operators inspect the row"
            );
            let json = response_json(response);
            assert!(
                json["entry_error"]
                    .as_str()
                    .is_some_and(|error| error.contains(reason)),
                "{case}: should report the specific error"
            );
            assert!(
                json.get("auction").is_none(),
                "{case}: should omit the auction view"
            );
            if let Some((key, value)) = entry {
                assert_eq!(
                    json["entry"][key], value,
                    "{case}: should preserve parsed fields"
                );
                assert!(
                    json.get("raw_body").is_none(),
                    "{case}: should show the entry instead of raw body"
                );
            } else {
                assert!(
                    json.get("raw_body").is_none(),
                    "{case}: should omit unfilterable raw bytes"
                );
                assert!(
                    json.get("entry").is_none(),
                    "{case}: should omit unparsed entry"
                );
                assert_eq!(
                    json["metadata"]["country"], "US",
                    "{case}: should still parse stored metadata"
                );
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reports_tombstone_entries() {
        let ec_id = test_ec_id();
        // Only an identity the store already holds can be tombstoned, so seed
        // the live entry the withdrawal replaces.
        let kv = kv_with_entry(
            &ec_id,
            &KvEntry::minimal("bidstream.example", "uid-live", 1_741_824_000),
        )
        .await;
        assert_eq!(
            kv.write_withdrawal_tombstone(&ec_id, drop)
                .await
                .expect("should write tombstone"),
            TombstoneOutcome::Written,
            "should tombstone the seeded identity"
        );
        let req = get_request(&format!("/_ts/admin/ec/{ec_id}"));

        let response = handle_admin_ec_lookup(Some(&kv), &test_registry(), &req)
            .await
            .expect("should handle lookup");

        assert_eq!(response.status(), StatusCode::OK);
        let json = response_json(response);
        assert_eq!(json["tombstone"], true, "should flag tombstone entries");
        assert!(
            json["auction"]["eids"]
                .as_array()
                .expect("should have auction eids")
                .is_empty(),
            "tombstone should resolve no EIDs"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn missing_entry_returns_404() {
        let kv = KvIdentityGraph::in_memory("test-store");
        let req = get_request(&format!("/_ts/admin/ec/{}", test_ec_id()));

        let response = handle_admin_ec_lookup(Some(&kv), &test_registry(), &req)
            .await
            .expect("should handle lookup");

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn invalid_id_returns_400() {
        let kv = KvIdentityGraph::in_memory("test-store");
        let req = get_request("/_ts/admin/ec/not-a-valid-id");

        let response = handle_admin_ec_lookup(Some(&kv), &test_registry(), &req)
            .await
            .expect("should handle lookup");

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn bare_route_resolves_last_ec_cookie_or_reports_absence() {
        let live = test_ec_id();
        let stale = format!("{}.stale1", "b".repeat(64));
        let kv = kv_with_entry(&live, &sample_entry()).await;
        for (case, cookie, expected) in [
            (
                "single EC",
                Some(format!("other=1; ts-ec={live}; x=2")),
                StatusCode::OK,
            ),
            (
                "duplicate EC",
                Some(format!("ts-ec={stale}; ts-ec={live}")),
                StatusCode::OK,
            ),
            ("no cookie", None, StatusCode::NOT_FOUND),
        ] {
            let request = cookie.as_deref().map_or_else(
                || get_request("/_ts/admin/ec"),
                |cookie| get_request_with_cookie("/_ts/admin/ec", cookie),
            );

            let response = handle_admin_ec_lookup(Some(&kv), &test_registry(), &request)
                .await
                .expect("should handle lookup");

            assert_eq!(
                response.status(),
                expected,
                "{case}: should report lookup status"
            );
            let json = response_json(response);
            if cookie.is_some() {
                assert_eq!(
                    json["ec_id"],
                    live.as_str(),
                    "{case}: should inspect the EC the lifecycle reads"
                );
            } else {
                assert!(
                    json["error"]
                        .as_str()
                        .is_some_and(|message| message.contains("ts-ec cookie")),
                    "{case}: should explain the missing cookie"
                );
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn missing_identity_graph_returns_501() {
        let req = get_request(&format!("/_ts/admin/ec/{}", test_ec_id()));

        let response = handle_admin_ec_lookup(None, &test_registry(), &req)
            .await
            .expect("should handle lookup");

        assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE),
            Some(&HeaderValue::from_static("application/json"))
        );
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL),
            Some(&HeaderValue::from_static("no-store"))
        );
        assert_eq!(
            response.headers().get(header::X_CONTENT_TYPE_OPTIONS),
            Some(&HeaderValue::from_static("nosniff"))
        );
        assert!(
            response_json(response)["error"]
                .as_str()
                .is_some_and(|message| message.contains("not configured"))
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn kv_read_failure_propagates() {
        let kv = KvIdentityGraph::failing("broken-store");
        let req = get_request(&format!("/_ts/admin/ec/{}", test_ec_id()));

        let result = handle_admin_ec_lookup(Some(&kv), &test_registry(), &req).await;

        assert!(result.is_err(), "should propagate KV read failures");
    }

    fn eids_cookie_for(entries: &serde_json::Value) -> String {
        BASE64.encode(entries.to_string())
    }

    #[test]
    fn eids_lookup_classifies_parsed_sources_and_malformed_cookies() {
        let oversized_uid = "x".repeat(crate::ec::kv_types::MAX_STORED_UID_LENGTH + 1);
        let registry = test_registry();
        for (case, cookie, matched, unmatched, malformed) in [
            ("no cookie", None, None, None, false),
            (
                "configured and unknown",
                Some(eids_cookie_for(&serde_json::json!([
                    {
                        "source": "bidstream.example",
                        "uids": [{ "id": "uid-configured", "atype": 1 }]
                    },
                    {
                        "source": "unknown.example",
                        "uids": [{ "id": "uid-unknown", "atype": 1 }]
                    }
                ]))),
                Some(("bidstream.example", "uid-configured")),
                Some(("unknown.example", "no_partner")),
                false,
            ),
            (
                "invalid UIDs",
                Some(eids_cookie_for(&serde_json::json!([{
                    "source": "bidstream.example",
                    "uids": [
                        { "id": "", "atype": 1 },
                        { "id": "   ", "atype": 1 },
                        { "id": oversized_uid, "atype": 1 }
                    ]
                }]))),
                None,
                Some(("bidstream.example", "no_valid_uid")),
                false,
            ),
            (
                "valid duplicate",
                Some(eids_cookie_for(&serde_json::json!([
                    {
                        "source": "bidstream.example",
                        "uids": [{ "id": "   ", "atype": 1 }]
                    },
                    {
                        "source": "bidstream.example",
                        "uids": [{ "id": "uid-valid", "atype": 1 }]
                    }
                ]))),
                Some(("bidstream.example", "uid-valid")),
                None,
                false,
            ),
            (
                "invalid encoding",
                Some("!!!not-base64!!!".to_owned()),
                None,
                None,
                true,
            ),
        ] {
            let req = cookie.as_deref().map_or_else(
                || get_request("/_ts/admin/eids"),
                |cookie| get_request_with_cookie("/_ts/admin/eids", &format!("ts-eids={cookie}")),
            );
            let response = handle_admin_eids_lookup(&registry, Some(LEGACY_SHAREDID_COOKIE), &req)
                .unwrap_or_else(|error| panic!("{case}: should handle EID lookup: {error:?}"));

            assert_eq!(
                response.status(),
                StatusCode::OK,
                "{case}: should return diagnostics"
            );
            assert_eq!(
                response
                    .headers()
                    .get(header::X_CONTENT_TYPE_OPTIONS)
                    .and_then(|v| v.to_str().ok()),
                Some("nosniff"),
                "{case}: should prevent content sniffing"
            );
            let json = response_json(response);
            assert_eq!(
                json["cookie_present"],
                cookie.is_some(),
                "{case}: should detect cookie"
            );
            assert_eq!(
                json["sharedid_present"], false,
                "{case}: should report no SharedID"
            );
            assert_eq!(
                json["partners_configured"], 2,
                "{case}: should count partners"
            );
            let list = json["ingest"]["matched"]
                .as_array()
                .expect("should have matched list");
            assert_eq!(
                list.len(),
                usize::from(matched.is_some()),
                "{case}: should report matched count"
            );
            if let Some((source, uid)) = matched {
                assert_eq!(
                    list[0]["source_domain"], source,
                    "{case}: should report matched source"
                );
                assert_eq!(list[0]["uid"], uid, "{case}: should report usable UID");
            }
            if cookie.is_some() && !malformed {
                let list = json["ingest"]["unmatched"]
                    .as_array()
                    .expect("should have unmatched list");
                assert_eq!(
                    list.len(),
                    usize::from(unmatched.is_some()),
                    "{case}: should report unmatched count"
                );
                if let Some((source, reason)) = unmatched {
                    assert_eq!(
                        list[0]["source"], source,
                        "{case}: should report rejected source"
                    );
                    assert_eq!(
                        list[0]["reason"], reason,
                        "{case}: should report rejection class"
                    );
                }
            }
            if unmatched.is_some_and(|(_, reason)| reason == "no_partner") {
                assert_eq!(
                    json["eids"].as_array().map(Vec::len),
                    Some(2),
                    "{case}: should echo both EID sources"
                );
            }
            if malformed {
                assert!(
                    json.get("eids").is_none(),
                    "{case}: should omit unparsed EIDs"
                );
                assert!(
                    json["parse_error"]
                        .as_str()
                        .is_some_and(|error| error.contains("ts-eids")),
                    "{case}: should describe parse failure"
                );
            }
        }
    }

    #[test]
    fn eids_lookup_previews_only_the_configured_permitted_sharedid() {
        let legacy = PartnerRegistry::from_config(&[
            make_test_partner("bidstream.example", true),
            make_test_partner("sharedid.org", true),
        ])
        .expect("should build legacy registry");
        let pubcid = PartnerRegistry::from_config(&[make_test_partner("pubcid.org", true)])
            .expect("should build pubcid registry");
        for (case, registry, name, header, source_uid) in [
            (
                "legacy cookie",
                &legacy,
                LEGACY_SHAREDID_COOKIE,
                "sharedId=shared-uid-123",
                Some(("sharedid.org", "shared-uid-123")),
            ),
            (
                "configured cookie",
                &pubcid,
                "_pubcid",
                "sharedId=legacy-uid; _pubcid=configured-uid",
                Some(("pubcid.org", "configured-uid")),
            ),
            (
                "opt-out",
                &pubcid,
                "_pubcid",
                "_pubcid=configured-uid; _pubcid_optout=1",
                None,
            ),
        ] {
            let req = get_request_with_cookie("/_ts/admin/eids", header);
            let response = handle_admin_eids_lookup(registry, Some(name), &req)
                .expect("should handle EID lookup");

            assert_eq!(
                response.status(),
                StatusCode::OK,
                "{case}: should return diagnostics"
            );
            let json = response_json(response);
            assert_eq!(
                json["cookie_present"], false,
                "{case}: should report no EID cookie"
            );
            assert_eq!(
                json["sharedid_opted_out"],
                source_uid.is_none(),
                "{case}: should report opt-out"
            );
            let matched = json["ingest"]["matched"]
                .as_array()
                .expect("should have matched list");
            assert_eq!(
                matched.len(),
                usize::from(source_uid.is_some()),
                "{case}: should match only usable SharedID"
            );
            if let Some((source, uid)) = source_uid {
                assert_eq!(
                    json["sharedid_present"], true,
                    "{case}: should see configured cookie"
                );
                assert_eq!(
                    matched[0]["source_domain"], source,
                    "{case}: should match configured source"
                );
                assert_eq!(
                    matched[0]["uid"], uid,
                    "{case}: should preview expected UID"
                );
            }
        }
    }

    #[test]
    fn auction_view_matches_live_auction_for_provider_records() {
        let registry = PartnerRegistry::from_config(&[
            make_test_partner("expired.example", true),
            make_test_partner("live.example", true),
        ])
        .expect("should build registry")
        .with_stored_owner(
            "example-provider",
            &["expired.example", "live.example"],
            None,
        );
        let provider_record = |id: &str, expiry: Expiry| {
            let uid = KvUid::new(
                UidValue::try_from(id).expect("should build uid"),
                AgentType::try_from(1).expect("should build atype"),
                None,
                Some(ProviderId::new("example-provider")),
                expiry,
            );
            KvPartnerId::from_eids(
                vec![KvEid::new(EidFields::default(), vec![uid])],
                UnixSeconds::new(0),
            )
            .expect("should build record")
        };
        let mut entry = KvEntry::tombstone(current_timestamp());
        entry.consent.ok = true;
        entry.ids.insert(
            "expired.example".to_owned(),
            provider_record("old", Expiry::At(UnixSeconds::new(1))),
        );
        entry.ids.insert(
            "live.example".to_owned(),
            provider_record("new", Expiry::Never),
        );

        let view = build_auction_view(&registry, &entry, &[]);

        let view_json = serde_json::to_value(&view.eids).expect("should serialize view eids");
        let live: Vec<Eid> = entry
            .live_eids(
                &registry,
                &ConsentContext::default(),
                UnixSeconds::new(current_timestamp()),
            )
            .map(Eid::from)
            .collect();
        assert_eq!(
            view_json,
            serde_json::to_value(&live).expect("should serialize live eids"),
            "should show exactly what the live auction resolves"
        );
        assert_eq!(view.eids.len(), 1, "should omit the expired provider UID");
        assert_eq!(view.eids[0].uids[0].id, "new", "should keep the live UID");
        assert_eq!(view.skipped.len(), 1, "should report the expired record");
        assert_eq!(view.skipped[0].source_domain, "expired.example");
        assert_eq!(view.skipped[0].reason, "expired", "should report expiry");
    }

    #[test]
    fn auction_view_reports_owned_legacy_and_opted_out_sources() {
        let mut settings = crate::test_support::tests::create_test_settings();
        settings.ec.partners = vec![
            make_test_partner("legacy.example.com", true),
            make_test_partner("opted-out.example.com", true),
        ];
        settings.ec.identity_providers = vec![
            toml::from_str(
                "id = \"legacy-provider\"\nkind = \"example\"\nsources = [\"legacy.example.com\"]",
            )
            .expect("should parse legacy owner"),
            toml::from_str(
                "id = \"example-provider\"\nkind = \"example\"\nsources = [\"opted-out.example.com\"]",
            )
            .expect("should parse opted-out owner"),
        ];
        let registry = PartnerRegistry::from_ec_with_kinds(&settings.ec, |_| true)
            .expect("should build registry");
        let mut entry = KvEntry::minimal("legacy.example.com", "legacy", current_timestamp());
        let uid = KvUid::new(
            UidValue::try_from("live").expect("should build UID"),
            AgentType::try_from(1).expect("should build agent type"),
            None,
            Some(ProviderId::new("example-provider")),
            Expiry::Never,
        );
        entry.ids.insert(
            "opted-out.example.com".to_owned(),
            KvPartnerId::from_eids(
                vec![KvEid::new(EidFields::default(), vec![uid])],
                UnixSeconds::new(0),
            )
            .expect("should build provider record"),
        );
        entry
            .opt_outs
            .insert(ProviderId::new("example-provider"), u64::MAX);

        let view = build_auction_view(&registry, &entry, &[]);

        assert!(view.eids.is_empty(), "should withhold both owned sources");
        let reasons: Vec<_> = view
            .skipped
            .iter()
            .map(|item| (item.source_domain.as_str(), item.reason))
            .collect();
        assert_eq!(
            reasons,
            vec![
                ("legacy.example.com", "expired"),
                ("opted-out.example.com", "provider_opted_out")
            ],
            "should explain each source's exclusion"
        );
    }

    fn provider_auction_view(owner: &str) -> AuctionEidsView {
        let registry = PartnerRegistry::from_config(&[make_test_partner("ids.example.com", true)])
            .expect("should build registry")
            .with_stored_owner("example-provider", &["ids.example.com"], None);
        let uid = KvUid::new(
            UidValue::try_from("example-uid").expect("should build UID"),
            AgentType::try_from(1).expect("should build agent type"),
            None,
            Some(ProviderId::new(owner)),
            Expiry::Never,
        );
        let record = KvPartnerId::from_eids(
            vec![KvEid::new(EidFields::default(), vec![uid])],
            UnixSeconds::new(0),
        )
        .expect("should build provider record");
        let mut entry = KvEntry::tombstone(0);
        entry.consent.ok = true;
        entry.ids.insert("ids.example.com".to_owned(), record);

        build_auction_view(&registry, &entry, &[])
    }

    #[test]
    fn auction_view_reports_removed_provider_owner() {
        // Arrange and act
        let view = provider_auction_view("removed-provider");

        // Assert
        assert!(
            view.eids.is_empty(),
            "should withhold the removed owner's UID"
        );
        assert_eq!(view.skipped.len(), 1, "should explain the excluded source");
        assert_eq!(
            view.skipped[0].source_domain, "ids.example.com",
            "should identify the excluded source"
        );
        assert_eq!(
            view.skipped[0].reason, "provider_policy",
            "should explain the provider policy exclusion"
        );
    }

    #[test]
    fn redacts_provider_refresh_state() {
        let mut entry = serde_json::json!({
            "ids": {"token.example": {"eids": [{"source": "token.example", "uids": [
                {"id": "token", "refresh": {"state": "secret-refresh", "from": 1_000}}
            ]}]}}
        });

        redact_refresh_state(&mut entry);

        let refresh = &entry["ids"]["token.example"]["eids"][0]["uids"][0]["refresh"];
        assert_eq!(refresh["state"], REDACTED, "should hide the refresh state");
        assert_eq!(
            refresh["from"], 1_000,
            "should keep when the refresh is due"
        );
        assert_eq!(
            entry["ids"]["token.example"]["eids"][0]["uids"][0]["id"], "token",
            "should keep the UID"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn admin_raw_export_does_not_serve_an_unconfigured_provider_uid() {
        // Arrange
        let ec_id = test_ec_id();
        let mut body = serde_json::to_value(sample_entry()).expect("should encode row");
        body["ids"]["bidstream.example"]["uid"] = serde_json::json!("orphan-provider-uid");
        body["ids"]["bidstream.example"]["eids"] = serde_json::json!([{"uids":[{
            "id":"orphan-provider-uid", "atype":1, "owner":"removed-provider"
        }]}]);
        let kv = kv_with_raw_body(&ec_id, &body.to_string()).await;

        // Act
        let response = handle_admin_ec_lookup(
            Some(&kv),
            &test_registry(),
            &get_request(&format!("/_ts/admin/ec/{ec_id}")),
        )
        .await
        .expect("should handle diagnostic lookup");

        // Assert
        assert!(
            !response_json(response)
                .to_string()
                .contains("orphan-provider-uid"),
            "should withhold orphan UIDs from diagnostic exports too"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn malformed_raw_export_does_not_repeat_unfilterable_uid_bytes() {
        // Arrange
        let ec_id = test_ec_id();
        let kv = kv_with_raw_body(&ec_id, "orphan-provider-uid").await;

        // Act
        let response = handle_admin_ec_lookup(
            Some(&kv),
            &test_registry(),
            &get_request(&format!("/_ts/admin/ec/{ec_id}")),
        )
        .await
        .expect("should handle corrupt diagnostic lookup");

        // Assert
        let body = response_json(response);
        assert!(
            !body.to_string().contains("orphan-provider-uid"),
            "should omit opaque bytes whose owner cannot be checked"
        );
        assert!(
            body.get("entry_error").is_some(),
            "should preserve the diagnostic error"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn auction_preview_bounds_a_legacy_owned_uid_like_the_live_read() {
        // Arrange: a row from 2025 holds a UID its owner stored with no expiry.
        let ec_id = test_ec_id();
        let mut body = serde_json::to_value(sample_entry()).expect("should encode row");
        body["ids"]["bidstream.example"] = serde_json::json!({
            "uid": "legacy-provider-uid",
            "eids": [{"uids": [
                {"id": "legacy-provider-uid", "atype": 1, "owner": "example-provider"}
            ]}]
        });
        let kv = kv_with_raw_body(&ec_id, &body.to_string()).await;
        let registry =
            test_registry().with_stored_owner("example-provider", &["bidstream.example"], None);

        // Act
        let response = handle_admin_ec_lookup(
            Some(&kv),
            &registry,
            &get_request(&format!("/_ts/admin/ec/{ec_id}")),
        )
        .await
        .expect("should handle diagnostic lookup");

        // Assert
        let json = response_json(response);
        assert!(
            !json["auction"]["eids"]
                .to_string()
                .contains("legacy-provider-uid"),
            "should not preview a UID whose 30-day bound from row creation has passed"
        );
        assert!(
            json["auction"]["skipped"]
                .as_array()
                .expect("should list skipped IDs")
                .contains(&serde_json::json!({
                    "source_domain": "bidstream.example",
                    "reason": "expired"
                })),
            "should explain that the legacy UID expired"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn admin_entry_shows_the_derived_bound_of_a_legacy_owned_uid() {
        const DAY: u64 = 24 * 60 * 60;
        // Arrange: a day-old row holds a UID its owner stored with no expiry.
        let ec_id = test_ec_id();
        let created = crate::ec::current_timestamp() - DAY;
        let mut body = serde_json::to_value(sample_entry()).expect("should encode row");
        body["created"] = serde_json::json!(created);
        body["ids"]["bidstream.example"] = serde_json::json!({
            "uid": "legacy-provider-uid",
            "eids": [{"uids": [
                {"id": "legacy-provider-uid", "atype": 1, "owner": "example-provider"}
            ]}]
        });
        let kv = kv_with_raw_body(&ec_id, &body.to_string()).await;
        let registry =
            test_registry().with_stored_owner("example-provider", &["bidstream.example"], None);

        // Act
        let response = handle_admin_ec_lookup(
            Some(&kv),
            &registry,
            &get_request(&format!("/_ts/admin/ec/{ec_id}")),
        )
        .await
        .expect("should handle diagnostic lookup");

        // Assert
        let json = response_json(response);
        assert_eq!(
            json["entry"]["ids"]["bidstream.example"]["eids"][0]["uids"][0]["exp"],
            serde_json::json!(created + 30 * DAY),
            "should show the lifetime bound the live read derives"
        );
    }
}
