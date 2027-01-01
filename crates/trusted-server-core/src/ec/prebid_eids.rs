//! Prebid EID cookie ingestion.
//!
//! Parses the `ts-eids` cookie written by the TSJS Prebid integration and
//! syncs matched partner UIDs to the KV identity graph.
//!
//! The current cookie format stores a base64-encoded JSON array of full
//! OpenRTB-style `Eid` objects (`{source, uids:[...]}`). For rollout
//! compatibility we also accept the earlier flattened payload shape
//! (`{source, id, atype}` per entry).

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde::Deserialize;
use serde_json::Value as JsonValue;

use crate::consent::ConsentContext;
use crate::openrtb::{Eid, Uid};

use super::kv::PartnerIdUpdate;
use super::kv_types::MAX_UID_LENGTH;
use super::registry::{PartnerConfig, PartnerRegistry};
use super::sharedid::{SHAREDID_SOURCE, is_sharedid_source, sharedid_partner_source};

/// Maximum raw `ts-eids` cookie size accepted before base64 decode.
const MAX_EIDS_COOKIE_BYTES: usize = 8 * 1024;

/// Legacy flattened `ts-eids` cookie entry.
#[derive(Debug, Deserialize)]
struct LegacyCookieEid {
    source: String,
    id: String,
    atype: i32,
}

/// OpenRTB-style `ts-eids` cookie entry.
#[derive(Debug, Deserialize)]
struct StructuredCookieEid {
    source: String,
    #[serde(default)]
    uids: Vec<StructuredCookieUid>,
}

#[derive(Debug, Deserialize)]
struct StructuredCookieUid {
    id: String,
    #[serde(default)]
    atype: Option<i32>,
    #[serde(default)]
    ext: Option<JsonValue>,
}

enum DecodedCookieEids {
    Legacy(Vec<LegacyCookieEid>),
    Structured(Vec<StructuredCookieEid>),
}

pub(crate) struct DiagnosticEidSource {
    pub(crate) source: String,
    pub(crate) uids: Vec<String>,
}

pub(crate) struct PrebidEidAnalysis {
    pub(crate) eids: Vec<Eid>,
    pub(crate) diagnostic_sources: Vec<DiagnosticEidSource>,
    pub(crate) updates: Vec<PartnerIdUpdate>,
}

/// Parses a `ts-eids` cookie value into OpenRTB-style `Eid` entries.
///
/// Accepts both the current structured cookie format and the earlier legacy
/// flattened format for backwards compatibility.
///
/// # Errors
///
/// Returns an error when the cookie exceeds the raw size limit, is not valid
/// base64, or does not contain either supported JSON payload shape.
pub fn parse_prebid_eids_cookie(cookie_value: &str) -> Result<Vec<Eid>, String> {
    decode_prebid_eids_cookie(cookie_value).map(DecodedCookieEids::into_openrtb)
}

fn decode_prebid_eids_cookie(cookie_value: &str) -> Result<DecodedCookieEids, String> {
    if eids_cookie_exceeds_size_limit(cookie_value) {
        return Err(format!(
            "ts-eids cookie too large ({} bytes)",
            cookie_value.len()
        ));
    }

    let bytes = BASE64
        .decode(cookie_value)
        .map_err(|e| format!("base64 decode failed: {e}"))?;

    if let Ok(eids) = serde_json::from_slice::<Vec<LegacyCookieEid>>(&bytes) {
        return Ok(DecodedCookieEids::Legacy(eids));
    }

    let structured = serde_json::from_slice::<Vec<StructuredCookieEid>>(&bytes)
        .map_err(|e| format!("JSON parse failed: {e}"))?;
    Ok(DecodedCookieEids::Structured(structured))
}

impl DecodedCookieEids {
    fn diagnostic_sources(&self) -> Vec<DiagnosticEidSource> {
        match self {
            Self::Legacy(entries) => entries
                .iter()
                .filter(|entry| !entry.source.is_empty())
                .map(|entry| DiagnosticEidSource {
                    source: entry.source.clone(),
                    uids: vec![entry.id.clone()],
                })
                .collect(),
            Self::Structured(entries) => entries
                .iter()
                .filter(|entry| !entry.source.is_empty())
                .map(|entry| DiagnosticEidSource {
                    source: entry.source.clone(),
                    uids: entry.uids.iter().map(|uid| uid.id.clone()).collect(),
                })
                .collect(),
        }
    }

    fn into_openrtb(self) -> Vec<Eid> {
        match self {
            Self::Legacy(entries) => legacy_cookie_eids_to_openrtb(entries),
            Self::Structured(entries) => structured_cookie_eids_to_openrtb(entries),
        }
    }
}

/// Browser-supplied partner updates, split by whether consent allows storing
/// them.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct CollectedEidUpdates {
    /// Updates the record may store, at most one per partner.
    pub(crate) storable: Vec<PartnerIdUpdate>,
    /// Updates vendor consent or a GDPR exclusion keeps out of the record.
    pub(crate) withheld: Vec<PartnerIdUpdate>,
}

/// Collects validated request-local partner updates without performing KV I/O.
///
/// Page views and `/auction` bodies both collect here, so the same ID under
/// the same consent is stored, or refused, on either path. An ID is withheld
/// when consent withholds the source it arrived under or the partner it is
/// filed under ([`PartnerRegistry::source_withheld_by_consent`]); the two
/// differ only for a `SharedID`. A withheld ID never displaces a storable one.
///
/// `body_eids` is the current request's own EIDs (e.g. an `/auction` JSON
/// body), when the route captured any. It is applied after the `ts-eids`
/// cookie so it wins on conflicts: the cookie is size-capped by the browser
/// (see `MAX_EID_COOKIE_BYTES` in the TSJS Prebid integration) and may be
/// missing partners the request body still carries in full. The `sharedId`
/// cookie is applied last, unaffected by `body_eids`, preserving its existing
/// override behavior.
pub(crate) fn collect_eid_updates(
    eids_cookie: Option<&str>,
    sharedid_cookie: Option<&str>,
    body_eids: Option<&[Eid]>,
    registry: &PartnerRegistry,
    consent: &ConsentContext,
) -> CollectedEidUpdates {
    let mut collected = CollectedEidUpdates::default();
    if registry.is_empty() {
        return collected;
    }

    let mut collect = |source: &str, update: PartnerIdUpdate| {
        if registry.source_withheld_by_consent(source, consent)
            || registry.source_withheld_by_consent(&update.partner_id, consent)
        {
            log::debug!(
                "EC KV: withholding the browser UID of '{source}' from '{}', vendor consent or GDPR exclusion",
                update.partner_id
            );
            collected.withheld.push(update);
        } else {
            collected.storable.push(update);
        }
    };
    if let Some(cookie) = eids_cookie {
        match parse_prebid_eids_cookie(cookie) {
            Ok(eids) => matched_updates(&eids, registry)
                .for_each(|(source, update)| collect(source, update)),
            Err(_) => log::trace!("Prebid EIDs: failed to decode ts-eids cookie; dropping"),
        }
    }
    if let Some(eids) = body_eids {
        matched_updates(eids, registry).for_each(|(source, update)| collect(source, update));
    }
    if let Some(cookie) = sharedid_cookie
        && let Some(update) = collect_sharedid_update(cookie, registry)
    {
        // Prebid sends the cookie's ID under `pubcid.org`.
        collect(SHAREDID_SOURCE, update);
    }
    // Provider-owned sources stay in the list; the write planner skips them.
    collected.storable = dedupe_partner_updates(collected.storable);
    collected
}

/// Analyzes a `ts-eids` cookie for the admin preview.
///
/// Its `updates` are every match with a configured partner. Unlike
/// [`collect_eid_updates`], it applies no consent.
///
/// # Errors
///
/// Returns the same errors as [`parse_prebid_eids_cookie`].
pub(crate) fn analyze_prebid_eids_cookie(
    cookie_value: &str,
    registry: &PartnerRegistry,
) -> Result<PrebidEidAnalysis, String> {
    let decoded = decode_prebid_eids_cookie(cookie_value)?;
    let diagnostic_sources = decoded.diagnostic_sources();
    let eids = decoded.into_openrtb();
    let updates = matched_updates(&eids, registry)
        .map(|(_, update)| update)
        .collect();

    Ok(PrebidEidAnalysis {
        eids,
        diagnostic_sources,
        updates,
    })
}

/// Matches `eids` with configured partners, each update with the source its
/// EID arrived under.
fn matched_updates<'a>(
    eids: &'a [Eid],
    registry: &'a PartnerRegistry,
) -> impl Iterator<Item = (&'a str, PartnerIdUpdate)> {
    eids.iter().filter_map(|eid| {
        let Some(partner) = partner_for_source(&eid.source, registry) else {
            log::debug!("Prebid EIDs: no partner for source '{}'", eid.source);
            return None;
        };

        // KV stores one UID per partner. Preserve the previous cookie-ingestion
        // behavior by syncing the first valid UID under each source, while
        // skipping malformed candidates instead of dropping the whole source.
        let Some(uid) = first_valid_uid(&eid.uids) else {
            log::debug!(
                "Prebid EIDs: no valid uid for source_domain '{}' from source '{}'",
                partner.source_domain,
                eid.source,
            );
            return None;
        };

        Some((
            eid.source.as_str(),
            PartnerIdUpdate::new(&partner.source_domain, &uid.id),
        ))
    })
}

/// Returns the partner an EID source is filed under. Either `SharedID`
/// source files under the registered `SharedID` partner, preferring
/// `pubcid.org`, so one `SharedID` is stored whichever source carried it.
pub(crate) fn partner_for_source<'registry>(
    source: &str,
    registry: &'registry PartnerRegistry,
) -> Option<&'registry PartnerConfig> {
    if is_sharedid_source(source) {
        return sharedid_partner_source(registry).and_then(|source| registry.get(source));
    }
    registry.find_by_source_domain(source)
}

pub(crate) fn dedupe_partner_updates(updates: Vec<PartnerIdUpdate>) -> Vec<PartnerIdUpdate> {
    let mut latest = std::collections::BTreeMap::new();
    for update in updates {
        latest.insert(update.partner_id, update.uid);
    }

    latest
        .into_iter()
        .map(|(partner_id, uid)| PartnerIdUpdate::new(partner_id, uid))
        .collect()
}

fn first_valid_uid(uids: &[Uid]) -> Option<&Uid> {
    uids.iter().find(|uid| is_valid_eid_uid(&uid.id))
}

pub(crate) fn is_valid_eid_uid(uid: &str) -> bool {
    !uid.trim().is_empty() && !eid_id_exceeds_size_limit(uid)
}

/// Files the `SharedID` cookie value under the registered `SharedID`
/// partner, preferring `pubcid.org` over the legacy `sharedid.org`.
pub(crate) fn collect_sharedid_update(
    cookie_value: &str,
    registry: &PartnerRegistry,
) -> Option<PartnerIdUpdate> {
    let cookie_value = cookie_value.trim();
    if cookie_value.is_empty() {
        return None;
    }

    if sharedid_cookie_exceeds_size_limit(cookie_value) {
        log::debug!(
            "SharedID: cookie exceeds MAX_UID_LENGTH ({} bytes)",
            cookie_value.len()
        );
        return None;
    }

    let Some(source) = sharedid_partner_source(registry) else {
        log::debug!("SharedID: no partner configured for a SharedID source");
        return None;
    };

    Some(PartnerIdUpdate::new(source, cookie_value))
}

fn eids_cookie_exceeds_size_limit(cookie_value: &str) -> bool {
    cookie_value.len() > MAX_EIDS_COOKIE_BYTES
}

fn eid_id_exceeds_size_limit(uid: &str) -> bool {
    uid.len() > MAX_UID_LENGTH
}

fn sharedid_cookie_exceeds_size_limit(cookie_value: &str) -> bool {
    cookie_value.len() > MAX_UID_LENGTH
}

fn structured_cookie_eids_to_openrtb(entries: Vec<StructuredCookieEid>) -> Vec<Eid> {
    let mut eids = Vec::new();

    for entry in entries {
        if entry.source.is_empty() {
            continue;
        }

        let uids: Vec<_> = entry
            .uids
            .into_iter()
            .filter_map(structured_cookie_uid_to_openrtb)
            .collect();
        if uids.is_empty() {
            continue;
        }

        eids.push(Eid::new(entry.source, uids));
    }

    eids
}

fn structured_cookie_uid_to_openrtb(uid: StructuredCookieUid) -> Option<Uid> {
    // Cookie UIDs keep the browser limit; only provider writes may be longer.
    if uid.id.is_empty() || uid.id.len() > MAX_UID_LENGTH {
        return None;
    }

    let atype = uid.atype.filter(|atype| *atype >= 0);
    let ext = match uid.ext {
        Some(JsonValue::Object(_)) => uid.ext,
        _ => None,
    };

    Some(Uid {
        id: uid.id,
        atype,
        ext,
    })
}

fn legacy_cookie_eids_to_openrtb(entries: Vec<LegacyCookieEid>) -> Vec<Eid> {
    entries
        .into_iter()
        .filter(|entry| {
            !entry.source.is_empty() && !entry.id.is_empty() && entry.id.len() <= MAX_UID_LENGTH
        })
        .map(|entry| {
            Eid::new(
                entry.source,
                vec![Uid {
                    id: entry.id,
                    atype: (entry.atype >= 0).then_some(entry.atype),
                    ext: None,
                }],
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use serde_json::json;

    use crate::ec::registry::PartnerRegistry;
    use crate::redacted::Redacted;
    use crate::settings::EcPartner;

    fn make_test_partner(_id: &str, source_domain: &str) -> EcPartner {
        EcPartner {
            name: format!("Partner {source_domain}"),
            source_domain: source_domain.to_owned(),
            openrtb_atype: EcPartner::default_openrtb_atype(),
            bidstream_enabled: true,
            mirror_enabled: false,
            uid_lifetime_days: None,
            api_token: Some(Redacted::new(format!(
                "token-{source_domain}-32-bytes-minimum-value"
            ))),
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

    fn make_registry(partners: Vec<(&str, &str)>) -> PartnerRegistry {
        let partners: Vec<_> = partners
            .into_iter()
            .map(|(id, source_domain)| make_test_partner(id, source_domain))
            .collect();
        PartnerRegistry::from_config(&partners).expect("should build partner registry")
    }

    fn encode_json(value: &serde_json::Value) -> String {
        BASE64.encode(serde_json::to_vec(value).expect("should serialize EID JSON"))
    }

    #[test]
    fn parses_structured_and_legacy_eids_with_bounded_uids() {
        let long = "x".repeat(MAX_UID_LENGTH + 1);
        let at_limit = "y".repeat(MAX_UID_LENGTH);
        for (case, payload, expected) in [
            (
                "legacy flat",
                json!([
                    {"source": "id5-sync.com", "id": "ID5_abc", "atype": 1},
                    {"source": "liveramp.com", "id": "LR_xyz", "atype": 3},
                    {"source": "google.com", "id": "pair-id", "atype": 571187},
                ]),
                vec![
                    ("id5-sync.com", vec![("ID5_abc", Some(1), None)]),
                    ("liveramp.com", vec![("LR_xyz", Some(3), None)]),
                    ("google.com", vec![("pair-id", Some(571187), None)]),
                ],
            ),
            (
                "structured UIDs",
                json!([{"source": "sharedid.org", "uids": [
                    {"id": "shared_123", "atype": 3},
                    {"id": "shared_456", "ext": {"provider": "example"}},
                    {"id": "shared_invalid", "atype": -1},
                ]}]),
                vec![(
                    "sharedid.org",
                    vec![
                        ("shared_123", Some(3), None),
                        ("shared_456", None, Some(json!({"provider": "example"}))),
                        ("shared_invalid", None, None),
                    ],
                )],
            ),
            (
                "structured PAIR",
                json!([{"source": "google.com", "uids": [{"id": "pair-id", "atype": 571187}]}]),
                vec![("google.com", vec![("pair-id", Some(571187), None)])],
            ),
            (
                "structured size cap",
                json!([{"source": "ids.example.com", "uids": [
                    {"id": long, "atype": 1}, {"id": at_limit, "atype": 1},
                ]}]),
                vec![("ids.example.com", vec![(at_limit.as_str(), Some(1), None)])],
            ),
            (
                "over-limit legacy UID",
                json!([{"source": "ids.example.com", "id": long, "atype": 1}]),
                vec![],
            ),
        ] {
            let eids = parse_prebid_eids_cookie(&encode_json(&payload))
                .expect("should decode valid payload");
            let projected: Vec<_> = eids
                .iter()
                .map(|eid| {
                    (
                        eid.source.as_str(),
                        eid.uids
                            .iter()
                            .map(|uid| (uid.id.as_str(), uid.atype, uid.ext.clone()))
                            .collect::<Vec<_>>(),
                    )
                })
                .collect();

            assert_eq!(
                projected, expected,
                "{case}: should preserve exact eligible sources and UIDs"
            );
        }

        for (case, input) in [
            ("malformed base64", "not-valid-base64!!!".to_owned()),
            ("malformed JSON", BASE64.encode(b"not json")),
        ] {
            assert!(
                parse_prebid_eids_cookie(&input).is_err(),
                "{case}: should reject malformed cookie"
            );
        }
    }

    #[test]
    fn ts_eids_cookie_rejects_oversized_payloads() {
        let oversized = "x".repeat(MAX_EIDS_COOKIE_BYTES + 1);
        let exact_limit = "x".repeat(MAX_EIDS_COOKIE_BYTES);

        assert!(
            eids_cookie_exceeds_size_limit(&oversized),
            "should reject cookies larger than the raw size cap"
        );
        assert!(
            !eids_cookie_exceeds_size_limit(&exact_limit),
            "should allow cookies exactly at the raw size cap"
        );
    }

    #[test]
    fn sharedid_cookie_rejects_values_larger_than_uid_limit() {
        let oversized = "x".repeat(MAX_UID_LENGTH + 1);
        let exact_limit = "x".repeat(MAX_UID_LENGTH);

        assert!(
            sharedid_cookie_exceeds_size_limit(&oversized),
            "should reject sharedId values larger than MAX_UID_LENGTH"
        );
        assert!(
            !sharedid_cookie_exceeds_size_limit(&exact_limit),
            "should allow sharedId values exactly at MAX_UID_LENGTH"
        );
    }

    #[test]
    fn first_valid_uid_skips_blank_and_oversized_values() {
        let oversized = "x".repeat(MAX_UID_LENGTH + 1);
        let limit = "x".repeat(MAX_UID_LENGTH);
        assert!(
            eid_id_exceeds_size_limit(&oversized),
            "over limit: should reject by length"
        );
        assert!(
            !eid_id_exceeds_size_limit(&limit),
            "at limit: should accept by length"
        );
        for (case, ids, expected) in [
            (
                "later usable UID",
                &[oversized.as_str(), "valid-uid"][..],
                Some("valid-uid"),
            ),
            ("oversized only", &[oversized.as_str()], None),
            ("blank only", &["   "], None),
            ("exact cap", &[limit.as_str()], Some(limit.as_str())),
        ] {
            let uids: Vec<_> = ids
                .iter()
                .map(|&id| Uid {
                    id: id.to_owned(),
                    atype: Some(1),
                    ext: None,
                })
                .collect();
            assert_eq!(
                first_valid_uid(&uids).map(|uid| uid.id.as_str()),
                expected,
                "{case}: should keep the first usable UID"
            );
        }
    }

    #[test]
    fn collect_prebid_updates_selects_configured_sources_and_first_usable_uid() {
        let registry = make_registry(vec![("id5", "id5-sync.com"), ("liveramp", "liveramp.com")]);
        for (case, payload, expected) in [
            (
                "two partners",
                json!([
                    {"source": "id5-sync.com", "uids": [{"id": "ID5_abc", "atype": 1}]},
                    {"source": "liveramp.com", "uids": [{"id": "LR_xyz", "atype": 3}]}
                ]),
                vec![
                    PartnerIdUpdate::new("id5-sync.com", "ID5_abc"),
                    PartnerIdUpdate::new("liveramp.com", "LR_xyz"),
                ],
            ),
            (
                "unknown source",
                json!([{"source": "unknown.example", "uids": [{"id": "unknown", "atype": 1}]}]),
                vec![],
            ),
            (
                "oversized first UID",
                json!([{"source": "id5-sync.com", "uids": [
                    {"id": "x".repeat(MAX_UID_LENGTH + 1), "atype": 1}, {"id": "ID5_valid", "atype": 1}
                ]}]),
                vec![PartnerIdUpdate::new("id5-sync.com", "ID5_valid")],
            ),
        ] {
            let updates = collect_eid_updates(
                Some(&encode_json(&payload)),
                None,
                None,
                &registry,
                &ConsentContext::default(),
            )
            .storable;

            assert_eq!(
                updates, expected,
                "{case}: should collect precisely the configured usable updates"
            );
        }
    }

    #[test]
    fn collect_sharedid_update_maps_configured_sharedid_partner() {
        let registry = make_registry(vec![("sharedid", "sharedid.org")]);

        let update = collect_sharedid_update(" shared-cookie-id ", &registry)
            .expect("should collect sharedId update");

        assert_eq!(
            update,
            PartnerIdUpdate::new("sharedid.org", "shared-cookie-id")
        );
    }

    #[test]
    fn collects_configured_prebid_and_sharedid_cookie_updates() {
        let id5 = ("id5", "id5-sync.com");
        let liveramp = ("liveramp", "liveramp.com");
        let sharedid = ("sharedid", "sharedid.org");
        let pubcid = ("pubcid", "pubcid.org");
        let id5_cookie =
            json!([{"source": "id5-sync.com", "uids": [{"id": "ID5_abc", "atype": 1}]}]);
        let shared_cookie =
            json!([{"source": "sharedid.org", "uids": [{"id": "prebid-shared", "atype": 3}]}]);
        let uuid = "11111111-2222-4333-8444-555555555555";
        for (case, partners, payload, sharedid_cookie, expected) in [
            (
                "trim direct SharedID beside Prebid EID",
                vec![id5, sharedid],
                Some(id5_cookie.clone()),
                Some(" shared-1 "),
                vec![
                    PartnerIdUpdate::new("id5-sync.com", "ID5_abc"),
                    PartnerIdUpdate::new("sharedid.org", "shared-1"),
                ],
            ),
            (
                "empty registry",
                vec![],
                Some(id5_cookie),
                Some("shared-1"),
                vec![],
            ),
            (
                "merge both Prebid EIDs and direct cookie",
                vec![id5, liveramp, sharedid],
                Some(json!([
                    {"source": "id5-sync.com", "uids": [{"id": "ID5_abc", "atype": 1}]},
                    {"source": "liveramp.com", "uids": [{"id": "LR_xyz", "atype": 3}]}
                ])),
                Some("shared-cookie-id"),
                vec![
                    PartnerIdUpdate::new("id5-sync.com", "ID5_abc"),
                    PartnerIdUpdate::new("liveramp.com", "LR_xyz"),
                    PartnerIdUpdate::new("sharedid.org", "shared-cookie-id"),
                ],
            ),
            (
                "direct cookie overrides EID",
                vec![sharedid],
                Some(shared_cookie.clone()),
                Some("cookie-shared"),
                vec![PartnerIdUpdate::new("sharedid.org", "cookie-shared")],
            ),
            (
                "legacy EID filed under pubcid",
                vec![pubcid, sharedid],
                Some(shared_cookie),
                None,
                vec![PartnerIdUpdate::new("pubcid.org", "prebid-shared")],
            ),
            (
                "direct cookie filed under pubcid",
                vec![pubcid, sharedid],
                None,
                Some("cookie-shared"),
                vec![PartnerIdUpdate::new("pubcid.org", "cookie-shared")],
            ),
            (
                "duplicate SharedID aliases and cookie",
                vec![pubcid],
                Some(json!([
                    {"source": "pubcid.org", "uids": [{"id": uuid, "atype": 1}]},
                    {"source": "sharedid.org", "uids": [{"id": uuid, "atype": 3}]}
                ])),
                Some(uuid),
                vec![PartnerIdUpdate::new("pubcid.org", uuid)],
            ),
            (
                "unmatched source",
                vec![id5],
                Some(
                    json!([{"source": "unknown.example", "uids": [{"id": "unknown", "atype": 1}]}]),
                ),
                None,
                vec![],
            ),
        ] {
            let registry = make_registry(partners);
            let eids = payload.as_ref().map(encode_json);

            let updates = collect_eid_updates(
                eids.as_deref(),
                sharedid_cookie,
                None,
                &registry,
                &ConsentContext::default(),
            )
            .storable;

            assert_eq!(
                updates, expected,
                "{case}: should collect exact eligible updates"
            );
        }
    }

    #[test]
    fn collect_eid_updates_body_eids_ingest_partners_the_cookie_trimmed() {
        // Simulates a `ts-eids` cookie that the browser trimmed to fit
        // `MAX_EID_COOKIE_BYTES`, dropping the `liveramp.com` source, while
        // the `/auction` request body still carried it (and the newer,
        // updated `id5-sync.com` uid) in full.
        let registry = make_registry(vec![("id5", "id5-sync.com"), ("liveramp", "liveramp.com")]);
        let eids_cookie = encode_json(&json!([
            {"source": "id5-sync.com", "uids": [{"id": "ID5_stale", "atype": 1}]}
        ]));
        let body_eids = vec![
            Eid::new(
                "id5-sync.com".to_owned(),
                vec![Uid {
                    id: "ID5_fresh".to_owned(),
                    atype: Some(1),
                    ext: None,
                }],
            ),
            Eid::new(
                "liveramp.com".to_owned(),
                vec![Uid {
                    id: "LR_xyz".to_owned(),
                    atype: Some(3),
                    ext: None,
                }],
            ),
        ];

        let updates = collect_eid_updates(
            Some(&eids_cookie),
            None,
            Some(&body_eids),
            &registry,
            &ConsentContext::default(),
        )
        .storable;

        assert_eq!(
            updates,
            vec![
                PartnerIdUpdate::new("id5-sync.com", "ID5_fresh"),
                PartnerIdUpdate::new("liveramp.com", "LR_xyz"),
            ],
            "body EIDs should ingest every configured partner present in the \
             request, including the one the cookie trimmed, and should win \
             over a stale cookie value for a partner both carry"
        );
    }

    #[test]
    fn dedupe_partner_updates_uses_last_partner_value() {
        let updates = vec![
            PartnerIdUpdate::new("sharedid.org", "prebid-shared"),
            PartnerIdUpdate::new("id5-sync.com", "id5-uid"),
            PartnerIdUpdate::new("sharedid.org", "cookie-shared"),
        ];

        let deduped = dedupe_partner_updates(updates);

        assert_eq!(deduped.len(), 2, "should keep one update per partner");
        assert_eq!(
            deduped,
            vec![
                PartnerIdUpdate::new("id5-sync.com", "id5-uid"),
                PartnerIdUpdate::new("sharedid.org", "cookie-shared"),
            ],
            "should keep the last value for duplicate partners"
        );
    }

    #[test]
    fn collect_liveramp_eid_cookie_updates_preserves_the_opaque_envelope() {
        let registry = make_registry(vec![("liveramp", "liveramp.com")]);
        let cookie = encode_json(&json!([
            {
                "source": "liveramp.com",
                "uids": [{"id": "opaque-test-envelope", "atype": 3}]
            }
        ]));

        let updates = collect_eid_updates(
            Some(&cookie),
            None,
            None,
            &registry,
            &ConsentContext::default(),
        )
        .storable;

        assert_eq!(
            updates,
            vec![PartnerIdUpdate::new("liveramp.com", "opaque-test-envelope")],
            "should preserve the opaque envelope without decoding it"
        );
    }
}
