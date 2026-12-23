//! Shared EID resolution and formatting helpers.
//!
//! Used by both `/_ts/api/v1/identify` and `/auction` to view source-domain
//! keyed IDs from KV entries as `OpenRTB` EID structures, and to build
//! base64-encoded response headers.

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use error_stack::{Report, ResultExt as _};

use crate::consent::ConsentContext;
use crate::error::TrustedServerError;
use crate::openrtb::{Eid, Uid};

use super::eid_types::{RawJson, UnixSeconds};
use super::kv_types::{KvEid, KvEntry, KvPartnerId, KvUid};
use super::registry::PartnerRegistry;
use super::sharedid::{SHAREDID_ATYPE, canonical_source, is_sharedid_source};

/// Maximum size (in bytes) for the base64-encoded `x-ts-eids` header value.
pub const MAX_EIDS_HEADER_BYTES: usize = 4096;

/// Shared request policy for serving stored provider UIDs.
#[derive(Debug, Clone, Copy)]
pub struct StoredUidPolicy<'a> {
    registry: &'a PartnerRegistry,
    consent: &'a ConsentContext,
    now: UnixSeconds,
}

impl<'a> StoredUidPolicy<'a> {
    /// Combines configured owners, request consent and the request time.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// let policy = StoredUidPolicy::new(&registry, &consent, now);
    /// ```
    #[must_use]
    pub fn new(
        registry: &'a PartnerRegistry,
        consent: &'a ConsentContext,
        now: UnixSeconds,
    ) -> Self {
        Self {
            registry,
            consent,
            now,
        }
    }

    /// Whether this UID is live and its recorded owner is still configured
    /// and permits egress.
    pub(crate) fn allows(self, source: &str, uid: &KvUid) -> bool {
        uid.is_live(self.now) && self.registry.uid_allowed(source, uid, self.consent)
    }
}

/// A borrowed EID entry: a single legacy UID or a full-fidelity provider entry.
#[derive(Debug, Clone, Copy)]
pub enum EidView<'row> {
    /// A record holding one UID and no EID-level fields.
    Single {
        /// Source domain.
        source: &'row str,
        /// The UID.
        uid: &'row str,
        /// The partner's configured agent type.
        atype: i32,
    },
    /// A provider-written entry; only live UIDs are emitted.
    Full {
        /// Source domain.
        source: &'row str,
        /// The stored entry.
        eid: &'row KvEid,
        /// Shared ownership, consent and lifetime policy.
        policy: StoredUidPolicy<'row>,
    },
}

impl From<EidView<'_>> for Eid {
    fn from(view: EidView<'_>) -> Self {
        match view {
            EidView::Single { source, uid, atype } => Eid::new(
                source,
                vec![Uid {
                    id: uid.to_owned(),
                    atype: Some(atype),
                    ext: None,
                }],
            ),
            EidView::Full {
                source,
                eid,
                policy,
            } => {
                let fields = eid.fields();
                let uids = eid
                    .uids()
                    .iter()
                    .filter(|uid| policy.allows(source, uid))
                    .map(|uid| Uid {
                        id: uid.id().as_str().to_owned(),
                        atype: Some(uid.atype().get()),
                        ext: uid.ext().map(RawJson::to_value),
                    })
                    .collect();
                Eid {
                    inserter: fields.inserter.as_deref().map(str::to_owned),
                    matcher: fields.matcher.as_deref().map(str::to_owned),
                    mm: fields.mm.map(i32::from),
                    ext: fields.ext.as_ref().map(RawJson::to_value),
                    ..Eid::new(source, uids)
                }
            }
        }
    }
}

/// Yields the live views of one stored record.
///
/// Legacy records yield one [`EidView::Single`]; provider records yield one
/// [`EidView::Full`] per entry that still has a live UID.
pub fn source_views<'row>(
    source: &'row str,
    record: &'row KvPartnerId,
    default_atype: i32,
    policy: StoredUidPolicy<'row>,
) -> impl Iterator<Item = EidView<'row>> + 'row {
    let single =
        (!record.is_provider_written() && !record.uid.is_empty()).then_some(EidView::Single {
            source,
            uid: record.uid.as_str(),
            atype: default_atype,
        });
    let full = record
        .eids()
        .iter()
        .filter(move |eid| eid.uids().iter().any(|uid| policy.allows(source, uid)))
        .map(move |eid| EidView::Full {
            source,
            eid,
            policy,
        });
    single.into_iter().chain(full)
}

/// Eligibility of one stored record under the enabled providers' read policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StoredRecordPolicy {
    /// The record remains eligible for caller-specific consent and liveness checks.
    Eligible,
    /// An enabled owner of the emitted source has an active remembered opt-out.
    ProviderOptedOut,
    /// An enabled provider owns a legacy single that can no longer be served.
    ExpiredLegacy,
}

/// Applies the shared owner opt-out and legacy expiry rules to a stored record.
///
/// Bidstream, mirror and consent permissions remain with each caller. This
/// rule neither reads nor changes the row and also checks `SharedID` aliases.
pub(crate) fn stored_record_policy(
    source: &str,
    record: &KvPartnerId,
    entry: &KvEntry,
    registry: &PartnerRegistry,
    now: UnixSeconds,
) -> StoredRecordPolicy {
    if registry.source_owner_opted_out(source, entry, now) {
        StoredRecordPolicy::ProviderOptedOut
    } else if registry.source_has_enabled_provider_owner(source) && !record.is_provider_written() {
        StoredRecordPolicy::ExpiredLegacy
    } else {
        StoredRecordPolicy::Eligible
    }
}

impl KvEntry {
    /// Iterates live entries for registered, `bidstream_enabled` sources in
    /// source order, borrowing from the row.
    ///
    /// A source is skipped while `consent` withholds consent from a TCF vendor
    /// that gates it: its partner's own `tcf_vendor_id` or that of a provider
    /// claiming it ([`gating_tcf_vendor_ids`]). A source a provider excludes
    /// where GDPR applies is skipped for a GDPR visitor. Active owner
    /// opt-outs also withhold the source. Legacy single-UID records expire as
    /// soon as an enabled provider owns their source.
    /// A stored `SharedID` is viewed under `pubcid.org` with agent type 1.
    ///
    /// [`gating_tcf_vendor_ids`]: super::registry::PartnerConfig::gating_tcf_vendor_ids
    pub fn live_eids<'row>(
        &'row self,
        registry: &'row PartnerRegistry,
        consent: &'row ConsentContext,
        now: UnixSeconds,
    ) -> impl Iterator<Item = EidView<'row>> + 'row {
        self.ids.iter().flat_map(move |(source, record)| {
            let partner = registry.get(source).filter(|partner| {
                partner.bidstream_enabled
                    && !partner.owner_vendor_consent_denied(consent)
                    && !partner.excluded_for(consent)
                    && stored_record_policy(source, record, self, registry, now)
                        == StoredRecordPolicy::Eligible
            });
            partner.into_iter().flat_map(move |partner| {
                // A stored SharedID is sent as `pubcid.org` with atype 1,
                // whichever SharedID source holds it.
                let atype = if is_sharedid_source(source) {
                    SHAREDID_ATYPE
                } else {
                    partner.openrtb_atype
                };
                source_views(
                    canonical_source(source),
                    record,
                    atype,
                    StoredUidPolicy::new(registry, consent, now),
                )
            })
        })
    }
}

/// Encodes a pre-built EID slice into a base64 header value with truncation.
///
/// Returns `(encoded_value, was_truncated)`. If the full set of EIDs exceeds
/// [`MAX_EIDS_HEADER_BYTES`] after base64 encoding, EIDs are removed from the
/// end until it fits.
///
/// # Errors
///
/// Returns an error if JSON serialization fails.
pub fn encode_eids_header(eids: &[Eid]) -> Result<(String, bool), Report<TrustedServerError>> {
    let try_encode = |size: usize| -> Result<String, Report<TrustedServerError>> {
        let json = serde_json::to_vec(&eids[..size]).change_context(
            TrustedServerError::Configuration {
                message: "Failed to serialize eids header payload".to_owned(),
            },
        )?;
        Ok(BASE64.encode(json))
    };

    // Fast path: try the full slice first (common case — no truncation).
    let encoded = try_encode(eids.len())?;
    if encoded.len() <= MAX_EIDS_HEADER_BYTES {
        return Ok((encoded, false));
    }

    // Binary search for the largest count that fits within the limit.
    // Invariant: lo always fits, hi never fits.
    let mut lo: usize = 0;
    let mut hi: usize = eids.len();

    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        let encoded = try_encode(mid)?;
        if encoded.len() <= MAX_EIDS_HEADER_BYTES {
            lo = mid;
        } else {
            hi = mid;
        }
    }

    // `lo` is the largest size that fits. Re-encode it for the final value.
    if lo == 0 && !eids.is_empty() {
        log::warn!(
            "encode_eids_header: no EIDs fit within {MAX_EIDS_HEADER_BYTES}B; emitting empty truncated header"
        );
    }
    let encoded = try_encode(lo)?;
    Ok((encoded, true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ec::eid_types::{AgentType, EidFields, Expiry, ProviderId, UidValue, UnixSeconds};
    use crate::ec::kv_types::{KvEid, KvPartnerId, KvUid};
    use crate::ec::registry::pull_sync_provider_id;
    use crate::redacted::Redacted;
    use crate::settings::EcPartner;
    use crate::test_support::tests::consent_granting_vendors;
    use std::num::NonZeroU16;

    fn make_test_partner(source_domain: &str) -> EcPartner {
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

    fn header_eid(source_domain: String, uid: String) -> Eid {
        Eid::new(
            source_domain,
            vec![Uid {
                id: uid,
                atype: Some(3),
                ext: None,
            }],
        )
    }

    #[test]
    fn encode_eids_header_obeys_the_wire_budget() {
        let large = (0..64)
            .map(|idx| {
                header_eid(
                    format!("partner-{idx}.example.com"),
                    format!("uid_{}", "x".repeat(100)),
                )
            })
            .collect();
        for (case, eids, expected) in [
            (
                "within budget",
                vec![header_eid("ssp.example.com".to_owned(), "u1".to_owned())],
                false,
            ),
            ("over budget", large, true),
        ] {
            let (encoded, truncated) = encode_eids_header(&eids).expect("should build EID header");
            assert_eq!(
                truncated, expected,
                "{case}: should report only required truncation"
            );
            assert!(!encoded.is_empty(), "{case}: should emit a header");
            assert!(
                encoded.len() <= MAX_EIDS_HEADER_BYTES,
                "{case}: should obey byte cap"
            );
        }
    }

    fn registry_with(source: &str, bidstream: bool) -> PartnerRegistry {
        let mut partner = make_test_partner(source);
        partner.bidstream_enabled = bidstream;
        PartnerRegistry::from_config(&[partner])
            .expect("should build registry")
            .with_stored_owner("example-provider", &[source], Some(9999))
    }

    fn provider_record(ids: &[(&str, Expiry)]) -> KvPartnerId {
        let uids = ids
            .iter()
            .map(|(id, expiry)| {
                KvUid::new(
                    UidValue::try_from(*id).expect("should build uid"),
                    AgentType::try_from(1).expect("should build atype"),
                    None,
                    Some(ProviderId::new("example-provider")),
                    *expiry,
                )
            })
            .collect();
        let fields = EidFields {
            inserter: Some("inserter.example.com".into()),
            ..EidFields::default()
        };
        KvPartnerId::from_eids(vec![KvEid::new(fields, uids)], UnixSeconds::new(0))
            .expect("should build record")
    }

    #[test]
    fn live_eids_preserve_shape_of_live_provider_and_legacy_uids() {
        let registry = registry_with("ids.example.com", true);
        for (case, record, uid, atype, inserter) in [
            (
                "provider with one expired UID",
                provider_record(&[
                    ("old", Expiry::At(UnixSeconds::new(10))),
                    ("new", Expiry::Never),
                ]),
                "new",
                1,
                Some("inserter.example.com"),
            ),
            ("legacy single UID", KvPartnerId::single("v"), "v", 3, None),
        ] {
            let mut entry = KvEntry::minimal("ids.example.com", "placeholder", 1);
            entry.ids.insert("ids.example.com".to_owned(), record);
            let eids: Vec<_> = entry
                .live_eids(&registry, &ConsentContext::default(), UnixSeconds::new(20))
                .map(Eid::from)
                .collect();

            assert_eq!(eids.len(), 1, "{case}: should emit one EID");
            assert_eq!(
                eids[0].inserter.as_deref(),
                inserter,
                "{case}: should preserve EID-level fields"
            );
            let ids: Vec<_> = eids[0]
                .uids
                .iter()
                .map(|uid| (uid.id.as_str(), uid.atype))
                .collect();
            assert_eq!(
                ids,
                [(uid, Some(atype))],
                "{case}: should emit only the live UID with its agent type"
            );
        }
    }

    #[test]
    fn live_eids_enforce_visibility_and_provider_ownership() {
        let source = "ids.example.com";
        let ordinary = registry_with(source, true);
        let disabled = registry_with(source, false);
        let mut vendor = registry_with(source, true);
        let mut owned = registry_with(source, true);
        let mut regional = registry_with(source, true);
        assert!(
            vendor.mark_provider_owned(
                source,
                ProviderId::new("example-provider"),
                NonZeroU16::new(9999)
            ),
            "vendor grant cases: should mark source owned"
        );
        assert!(
            owned.mark_provider_owned(source, ProviderId::new("example-provider"), None),
            "legacy tracking cases: should mark source owned"
        );
        assert!(
            regional.exclude_where_gdpr_applies(source),
            "regional cases: should mark GDPR exclusion"
        );
        let legacy = KvEntry::minimal(source, "browser-uid", 1);
        let mut live = KvEntry::minimal(source, "placeholder", 1);
        live.ids.insert(
            source.to_owned(),
            provider_record(&[("p-1", Expiry::Never)]),
        );
        let granted = consent_granting_vendors(vec![9999]);
        let denied = consent_granting_vendors(vec![1]);
        let default = ConsentContext::default();

        for (case, entry, registry, consent, now, count) in [
            ("wrong vendor grant", &live, &vendor, &denied, 0, 0),
            ("matching vendor grant", &live, &vendor, &granted, 0, 1),
            ("region excluded", &live, &regional, &denied, 0, 0),
            ("outside GDPR", &live, &regional, &default, 0, 1),
            (
                "legacy record without owner",
                &legacy,
                &ordinary,
                &default,
                20,
                1,
            ),
            (
                "legacy record owned by provider",
                &legacy,
                &owned,
                &default,
                20,
                0,
            ),
            ("bidstream disabled", &legacy, &disabled, &default, 0, 0),
        ] {
            assert_eq!(
                entry
                    .live_eids(registry, consent, UnixSeconds::new(now))
                    .count(),
                count,
                "{case}: should emit only eligible EIDs"
            );
        }
    }

    #[test]
    fn live_eids_withhold_a_source_whose_partner_vendor_lacks_consent() {
        // Arrange: no provider claims the source; the partner's own vendor
        // gates it.
        let mut partner = make_test_partner("ids.example.com");
        partner.tcf_vendor_id = NonZeroU16::new(9999);
        let registry = PartnerRegistry::from_config(&[partner]).expect("should build registry");
        let entry = KvEntry::minimal("ids.example.com", "partner-uid", 1);
        let denied = consent_granting_vendors(vec![1]);
        let granted = consent_granting_vendors(vec![9999]);

        // Act + Assert
        assert_eq!(
            entry
                .live_eids(&registry, &denied, UnixSeconds::new(0))
                .count(),
            0,
            "should withhold the partner's UIDs without its vendor consent"
        );
        assert_eq!(
            entry
                .live_eids(&registry, &granted, UnixSeconds::new(0))
                .count(),
            1,
            "should serve the partner's UIDs with its vendor consent"
        );
    }

    #[test]
    fn live_eids_apply_provider_opt_out_at_the_deadline_across_aliases() {
        for (case, owner, stored) in [
            ("direct source", "ids.example.com", "ids.example.com"),
            ("pubcid owns legacy alias", "pubcid.org", "sharedid.org"),
            ("legacy alias owns pubcid", "sharedid.org", "pubcid.org"),
        ] {
            let mut ec = crate::test_support::tests::create_test_settings().ec;
            ec.partners = if owner == stored {
                vec![make_test_partner(stored)]
            } else {
                vec![
                    make_test_partner("pubcid.org"),
                    make_test_partner("sharedid.org"),
                ]
            };
            ec.identity_providers = vec![
                toml::from_str(&format!(
                    "id = \"example-provider\"\nkind = \"test\"\nsources = [\"{owner}\"]"
                ))
                .expect("should parse provider"),
            ];
            let registry =
                PartnerRegistry::from_ec_with_kinds(&ec, |_| true).expect("should build registry");

            let mut entry = KvEntry::minimal(stored, "legacy-browser-uid", 1);
            let consent = ConsentContext::default();
            assert_eq!(
                entry
                    .live_eids(&registry, &consent, UnixSeconds::new(19))
                    .count(),
                0,
                "{case}: should withhold a legacy UID from an owned source"
            );

            entry.ids.insert(
                stored.to_owned(),
                provider_record(&[("provider-uid", Expiry::Never)]),
            );
            entry
                .opt_outs
                .insert(ProviderId::new("example-provider"), 20);
            for (now, expected) in [(19, 0), (20, 1)] {
                assert_eq!(
                    entry
                        .live_eids(&registry, &consent, UnixSeconds::new(now))
                        .count(),
                    expected,
                    "{case}/{now}: should withhold live EIDs until the opt-out deadline"
                );
            }
        }
    }

    #[test]
    fn removed_or_renamed_owner_is_not_emitted_even_when_the_partner_remains() {
        let mut entry = KvEntry::minimal("ids.example.com", "placeholder", 1000);
        entry.ids.insert(
            "ids.example.com".to_owned(),
            provider_record(&[("old-owner-uid", Expiry::Never)]),
        );
        let partner = make_test_partner("ids.example.com");
        for owners in [
            serde_json::json!([]),
            serde_json::json!([{
                "id": "new-provider", "kind": "example", "sources": ["ids.example.com"]
            }]),
        ] {
            // Arrange: the owner is removed, or renamed to `new-provider`.
            let ec = crate::settings::Ec {
                partners: vec![partner.clone()],
                identity_providers: serde_json::from_value(owners)
                    .expect("should build provider configuration"),
                ..crate::settings::Ec::default()
            };
            let registry =
                PartnerRegistry::from_ec_with_kinds(&ec, |_| true).expect("should build registry");

            // Act
            let eids: Vec<Eid> = entry
                .live_eids(
                    &registry,
                    &ConsentContext::default(),
                    UnixSeconds::new(1001),
                )
                .map(Eid::from)
                .collect();

            // Assert
            assert!(
                eids.is_empty(),
                "should never emit the previous owner's UID or its legacy alias"
            );
        }
    }

    #[test]
    fn mixed_owner_entry_omits_a_removed_owners_uid_and_keeps_the_rest() {
        // Arrange
        let ec = crate::settings::Ec {
            partners: vec![make_test_partner("ids.example.com")],
            identity_providers: serde_json::from_value(serde_json::json!([
                {
                    "id": "old-provider",
                    "kind": "example",
                    "enabled": false,
                    "sources": ["ids.example.com"],
                    "tcf_vendor_id": 9998
                },
                {
                    "id": "new-provider",
                    "kind": "example",
                    "sources": ["ids.example.com"],
                    "tcf_vendor_id": 9999
                }
            ]))
            .expect("should build provider policy"),
            ..crate::settings::Ec::default()
        };
        let registry =
            PartnerRegistry::from_ec_with_kinds(&ec, |_| true).expect("should build registry");
        let mut entry = KvEntry::minimal("ids.example.com", "placeholder", 1000);
        let record: KvPartnerId = serde_json::from_value(serde_json::json!({
            "uid":"old-uid", "eids":[{"inserter":"inserter.example.com", "uids":[
                {"id":"old-uid", "atype":1, "owner":"old-provider"},
                {"id":"removed-uid", "atype":1, "owner":"removed-provider"},
                {"id":"new-uid", "atype":1, "owner":"new-provider"}
            ]}]
        }))
        .expect("should build mixed-owner record");
        entry.ids.insert("ids.example.com".to_owned(), record);
        let consent = consent_granting_vendors(vec![9998, 9999]);

        // Act
        let eids: Vec<Eid> = entry
            .live_eids(&registry, &consent, UnixSeconds::new(1001))
            .map(Eid::from)
            .collect();

        // Assert
        assert_eq!(
            eids.len(),
            1,
            "should keep the entry of the owners still configured"
        );
        let ids: Vec<&str> = eids[0].uids.iter().map(|uid| uid.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["old-uid", "new-uid"],
            "should filter each UID independently and omit removed owners"
        );
        assert_eq!(
            eids[0].inserter.as_deref(),
            Some("inserter.example.com"),
            "should preserve EID fields"
        );
    }

    #[test]
    fn duplicate_disabled_owner_policies_cannot_overwrite_vendor_consent() {
        let denied = serde_json::json!({
            "id": "example-provider",
            "kind": "example",
            "enabled": false,
            "sources": ["ids.example.com"],
            "tcf_vendor_id": 9998
        });
        let allowed = serde_json::json!({
            "id": "example-provider",
            "kind": "example",
            "sources": ["ids.example.com"],
            "tcf_vendor_id": 9999
        });
        let consent = consent_granting_vendors(vec![9999]);
        let mut entry = KvEntry::minimal("ids.example.com", "placeholder", 1000);
        entry.ids.insert(
            "ids.example.com".to_owned(),
            provider_record(&[("owned-uid", Expiry::Never)]),
        );
        for providers in [vec![denied.clone(), allowed.clone()], vec![allowed, denied]] {
            // Arrange
            let ec = crate::settings::Ec {
                partners: vec![make_test_partner("ids.example.com")],
                identity_providers: serde_json::from_value(serde_json::Value::Array(providers))
                    .expect("should build duplicate owner config"),
                ..crate::settings::Ec::default()
            };
            let registry = PartnerRegistry::from_ec_with_kinds(&ec, |_| true)
                .expect("should preserve valid disabled duplicate config");

            // Act
            let served = entry
                .live_eids(&registry, &consent, UnixSeconds::new(1001))
                .count();
            let uid = &entry.ids["ids.example.com"].eids()[0].uids()[0];
            let owner_allowed = registry.uid_allowed("ids.example.com", uid, &consent);

            // Assert
            assert_eq!(
                served, 0,
                "should retain all applicable vendor gates in either config order"
            );
            assert!(
                !owner_allowed,
                "should keep every instance's vendor gate on the owner in either config order"
            );
        }
    }

    #[test]
    fn sharedid_alias_uid_needs_its_owners_vendor_consent() {
        // Arrange: the owner claims `pubcid.org` behind vendor 9998 and its
        // UID sits under the `sharedid.org` alias, whose source gate does not
        // list that vendor.
        let ec = crate::settings::Ec {
            partners: vec![
                make_test_partner("pubcid.org"),
                make_test_partner("sharedid.org"),
            ],
            identity_providers: serde_json::from_value(serde_json::json!([{
                "id": "sharedid",
                "kind": "sharedid",
                "sources": ["pubcid.org"],
                "tcf_vendor_id": 9998
            }]))
            .expect("should build the owner config"),
            ..crate::settings::Ec::default()
        };
        let registry =
            PartnerRegistry::from_ec_with_kinds(&ec, |_| true).expect("should build registry");
        let uid = KvUid::new(
            UidValue::try_from("alias-uid").expect("should build UID"),
            AgentType::try_from(1).expect("should build atype"),
            None,
            Some(ProviderId::new("sharedid")),
            Expiry::At(UnixSeconds::new(5000)),
        );
        let mut entry = KvEntry::minimal("other.example.com", "placeholder", 1000);
        entry.ids.insert(
            "sharedid.org".to_owned(),
            KvPartnerId::from_eids(
                vec![KvEid::new(EidFields::default(), vec![uid])],
                UnixSeconds::new(1000),
            )
            .expect("should build the alias record"),
        );
        let now = UnixSeconds::new(1001);

        // Act
        let denied: Vec<Eid> = entry
            .live_eids(&registry, &consent_granting_vendors(vec![9999]), now)
            .map(Eid::from)
            .collect();
        let granted: Vec<Eid> = entry
            .live_eids(&registry, &consent_granting_vendors(vec![9998]), now)
            .map(Eid::from)
            .collect();

        // Assert
        assert!(
            denied.is_empty(),
            "should withhold the alias UID while its owner's vendor lacks consent"
        );
        assert_eq!(
            granted.len(),
            1,
            "should serve the alias UID once its owner's vendor has consent"
        );
        assert_eq!(
            granted[0].source, "pubcid.org",
            "should serve the alias UID under the canonical SharedID source"
        );
    }

    #[test]
    fn a_pulled_uid_under_the_other_sharedid_alias_needs_its_pulling_partners_vendor() {
        for (pulling, stored) in [
            ("sharedid.org", "pubcid.org"),
            ("pubcid.org", "sharedid.org"),
        ] {
            // Arrange: each alias partner has its own vendor, and a UID the
            // `pulling` partner pulled sits under the other alias, whose own
            // gate lists only vendor 9999.
            let mut puller =
                pull_sync_partner(pulling, false, Some("https://sync.example.com/pull"));
            puller.tcf_vendor_id = NonZeroU16::new(9998);
            let mut other = make_test_partner(stored);
            other.tcf_vendor_id = NonZeroU16::new(9999);
            let ec = crate::settings::Ec {
                partners: vec![puller, other],
                ..crate::settings::Ec::default()
            };
            let registry = PartnerRegistry::from_ec(&ec).expect("should build registry");
            let uid = KvUid::new(
                UidValue::try_from("pulled-uid").expect("should build UID"),
                AgentType::try_from(1).expect("should build atype"),
                None,
                Some(ProviderId::new(&pull_sync_provider_id(pulling))),
                Expiry::At(UnixSeconds::new(5000)),
            );
            let mut entry = KvEntry::minimal("other.example.com", "placeholder", 1000);
            entry.ids.insert(
                stored.to_owned(),
                KvPartnerId::from_eids(
                    vec![KvEid::new(EidFields::default(), vec![uid])],
                    UnixSeconds::new(1000),
                )
                .expect("should build the pulled record"),
            );
            let now = UnixSeconds::new(1001);

            // Act
            let denied = entry
                .live_eids(&registry, &consent_granting_vendors(vec![9999]), now)
                .count();
            let granted = entry
                .live_eids(&registry, &consent_granting_vendors(vec![9998, 9999]), now)
                .count();

            // Assert
            assert_eq!(
                denied, 0,
                "should withhold the UID `{pulling}` pulled, stored under `{stored}`, \
                 while the pulling partner's vendor lacks consent"
            );
            assert_eq!(
                granted, 1,
                "should serve the UID `{pulling}` pulled once both vendors have consent"
            );
        }
    }

    /// A partner on `source_domain` whose pull sync is `enabled` and calls
    /// `url`.
    fn pull_sync_partner(source_domain: &str, enabled: bool, url: Option<&str>) -> EcPartner {
        EcPartner {
            pull_sync_enabled: enabled,
            pull_sync_url: url.map(str::to_owned),
            pull_sync_allowed_domains: vec!["sync.example.com".to_owned()],
            ts_pull_token: Some(Redacted::new(
                "pull-token-32-bytes-minimum-value".to_owned(),
            )),
            ..make_test_partner(source_domain)
        }
    }

    #[test]
    fn pull_sync_owner_stays_configured_while_its_partner_keeps_a_pull_sync_url() {
        let url = Some("https://sync.example.com/pull");
        for spelling in ["IDS.Example.com", "ids.example.com"] {
            for (label, partner, configured) in [
                ("pull sync on", pull_sync_partner(spelling, true, url), true),
                (
                    "pull sync off with its URL kept",
                    pull_sync_partner(spelling, false, url),
                    true,
                ),
                (
                    "its URL removed",
                    pull_sync_partner(spelling, false, None),
                    false,
                ),
                (
                    "its partner removed",
                    make_test_partner("other.example.com"),
                    false,
                ),
            ] {
                // Arrange: pull sync writes as its partner's configured spelling.
                let ec = crate::settings::Ec {
                    partners: vec![partner],
                    ..crate::settings::Ec::default()
                };
                let registry = PartnerRegistry::from_ec(&ec).expect("should build registry");
                let uid = KvUid::new(
                    UidValue::try_from("pulled-uid").expect("should build UID"),
                    AgentType::try_from(1).expect("should build atype"),
                    None,
                    Some(ProviderId::new(&pull_sync_provider_id(spelling))),
                    Expiry::Never,
                );
                let mut entry = KvEntry::minimal("ids.example.com", "placeholder", 1000);
                entry.ids.insert(
                    "ids.example.com".to_owned(),
                    KvPartnerId::from_eids(
                        vec![KvEid::new(EidFields::default(), vec![uid])],
                        UnixSeconds::new(1000),
                    )
                    .expect("should build the pulled record"),
                );

                // Act
                let served = entry
                    .live_eids(
                        &registry,
                        &ConsentContext::default(),
                        UnixSeconds::new(1001),
                    )
                    .count();
                entry.apply_provider_policy(&registry);

                // Assert
                assert_eq!(
                    served,
                    usize::from(configured),
                    "should serve the `{spelling}` partner's pulled UID only while configured, \
                     here with {label}"
                );
                assert_eq!(
                    entry.ids.contains_key("ids.example.com"),
                    configured,
                    "should prune the `{spelling}` partner's pulled UID only once unconfigured, \
                     here with {label}"
                );
            }
        }
    }

    #[test]
    fn refiled_legacy_pull_sync_uid_keeps_its_pulling_partners_lifetime() {
        const DAY: u64 = 24 * 60 * 60;
        let created = 1000;
        for (configured_days, expected_days) in [(None, 365), (Some(90), 90)] {
            // Arrange: a legacy row was refiled under the canonical SharedID
            // alias before the lifetime policy was introduced.
            let mut pulling =
                pull_sync_partner("sharedid.org", false, Some("https://sync.example.com/pull"));
            pulling.uid_lifetime_days = configured_days.map(|days| {
                crate::settings::UidLifetimeDays::try_from(days).expect("should accept lifetime")
            });
            let ec = crate::settings::Ec {
                partners: vec![pulling, make_test_partner("pubcid.org")],
                ..crate::settings::Ec::default()
            };
            let registry = PartnerRegistry::from_ec(&ec).expect("should build registry");
            let mut row =
                serde_json::to_value(KvEntry::minimal("sharedid.org", "pulled-uid", created))
                    .expect("should encode row");
            row["ids"]["sharedid.org"]["eids"] = serde_json::json!([{"uids": [
                {"id": "pulled-uid", "atype": 1, "owner": "pull-sync:sharedid.org"}
            ]}]);
            let mut entry = serde_json::from_value::<KvEntry>(row).expect("should decode row");
            crate::ec::sharedid::refile_legacy_sharedid(&mut entry, &registry);

            // Act
            entry.apply_provider_policy(&registry);
            let stored = &entry.ids["pubcid.org"].eids()[0].uids()[0];

            // Assert
            let bound = created + expected_days * DAY;
            assert_eq!(
                stored.expiry(),
                Expiry::At(UnixSeconds::new(bound)),
                "should use the pulling partner's lifetime"
            );
            assert_eq!(
                entry
                    .live_eids(
                        &registry,
                        &ConsentContext::default(),
                        UnixSeconds::new(bound - 1)
                    )
                    .count(),
                1,
                "should serve until the original partner's bound"
            );
            assert_eq!(
                entry
                    .live_eids(
                        &registry,
                        &ConsentContext::default(),
                        UnixSeconds::new(bound)
                    )
                    .count(),
                0,
                "should expire at the original partner's bound"
            );
        }
    }

    #[test]
    fn a_pulled_uid_keeps_the_stable_lifetime_while_pull_sync_is_off() {
        // Arrange: pull sync is off but the partner keeps its URL, and a UID
        // it pulled before UIDs carried an expiry sits on a 40-day-old row.
        const DAY: u64 = 24 * 60 * 60;
        let url = Some("https://sync.example.com/pull");
        let ec = crate::settings::Ec {
            partners: vec![pull_sync_partner("ids.example.com", false, url)],
            ..crate::settings::Ec::default()
        };
        let registry = PartnerRegistry::from_ec(&ec).expect("should build registry");
        let uid = KvUid::new(
            UidValue::try_from("pulled-uid").expect("should build UID"),
            AgentType::try_from(1).expect("should build atype"),
            None,
            Some(ProviderId::new(&pull_sync_provider_id("ids.example.com"))),
            Expiry::Never,
        );
        let mut entry = KvEntry::minimal("ids.example.com", "placeholder", 1000);
        entry.ids.insert(
            "ids.example.com".to_owned(),
            KvPartnerId::from_eids(
                vec![KvEid::new(EidFields::default(), vec![uid])],
                UnixSeconds::new(1000),
            )
            .expect("should build the pulled record"),
        );

        // Act: the identity graph applies the policy on read.
        entry.apply_provider_policy(&registry);
        let served = entry
            .live_eids(
                &registry,
                &ConsentContext::default(),
                UnixSeconds::new(1000 + 40 * DAY),
            )
            .count();

        // Assert
        assert_eq!(
            served, 1,
            "should keep the source's 365-day lifetime while the partner keeps its pull sync URL"
        );
    }
}
