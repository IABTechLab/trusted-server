//! Turns a provider's parsed response into stored entries (spec §8.2).

use std::borrow::Cow;
use std::time::Duration;

use crate::ec::coordinator::results::DropCounts;
use crate::ec::eid_types::{
    AgentType, EidFields, EidValidationError, Expiry, MAX_EID_FIELD_BYTES, MAX_EXPIRY_SECS,
    MatchMethod, ProviderId, RawJson, SourceDomain, UidValue, UnixSeconds,
};
use crate::ec::kv_types::{KvEid, KvRefresh, KvUid};
use crate::ec::provider::{EidLevelFields, EidShape, ProviderEid, ProviderExpiry, ProviderUid};
use crate::ec::registry::{PartnerConfig, PartnerRegistry};

/// Largest private refresh state a provider may keep with one UID.
const MAX_REFRESH_STATE_BYTES: usize = 2048;

/// Policy one response is validated against.
pub(crate) struct ValidationPolicy<'a> {
    /// Owner recorded on every kept UID.
    pub provider: &'a ProviderId,
    /// Sources the provider claims in config.
    pub claimed: &'a [SourceDomain],
    /// The provider's declared shape limits.
    pub shape: EidShape,
    /// Partner config, for the default `atype` and the source's UID lifetime.
    pub partners: &'a PartnerRegistry,
    /// Request time.
    pub now: UnixSeconds,
}

/// Validated entries grouped by source, in response order.
pub(crate) type ValidatedEntries = Vec<(SourceDomain, Vec<KvEid>)>;

/// Validates parsed entries, keeping valid ones grouped by source in
/// response order.
pub(crate) fn validate(
    eids: Vec<ProviderEid<'_>>,
    policy: &ValidationPolicy<'_>,
) -> (ValidatedEntries, DropCounts) {
    let mut dropped = DropCounts::default();
    let mut grouped: ValidatedEntries = Vec::new();
    let mut kept_eids = 0_usize;

    for eid in eids {
        let Some(source) = claimed_source(&eid.source, policy.claimed) else {
            dropped.record(EidValidationError::UnclaimedSource);
            continue;
        };
        if kept_eids == policy.shape.max_eids.get() {
            dropped.over_limit = dropped.over_limit.saturating_add(1);
            continue;
        }
        let fields = match eid_fields(&eid, policy.shape.eid_level_fields) {
            Ok(fields) => fields,
            Err(reason) => {
                dropped.record(reason);
                continue;
            }
        };
        let partner = policy.partners.find_by_source_domain(source.as_str());
        let default_atype = partner.map_or(1, |partner| partner.openrtb_atype);
        let lifetime = partner.and_then(PartnerConfig::uid_lifetime);
        let slot = match grouped.iter().position(|(existing, _)| existing == source) {
            Some(index) => index,
            None => {
                grouped.push((source.clone(), Vec::new()));
                grouped.len() - 1
            }
        };
        let max_uids = policy.shape.max_uids_per_eid.get();
        let mut uids = Vec::with_capacity(eid.uids.len().min(max_uids));
        for uid in eid.uids {
            if uids.len() == max_uids {
                dropped.over_limit = dropped.over_limit.saturating_add(1);
                continue;
            }
            match stored_uid(uid, default_atype, lifetime, policy) {
                Ok(uid) if is_duplicate(&grouped[slot].1, &uids, &uid) => {
                    dropped.duplicate = dropped.duplicate.saturating_add(1);
                }
                Ok(uid) => uids.push(uid),
                Err(reason) => dropped.record(reason),
            }
        }
        if !uids.is_empty() {
            grouped[slot].1.push(KvEid::new(fields, uids));
            kept_eids += 1;
        }
    }

    grouped.retain(|(_, eids)| !eids.is_empty());
    (grouped, dropped)
}

fn claimed_source<'p>(raw: &str, claimed: &'p [SourceDomain]) -> Option<&'p SourceDomain> {
    let source = SourceDomain::try_from(raw).ok()?;
    claimed.iter().find(|candidate| **candidate == source)
}

fn bounded_field(value: Option<&Cow<'_, str>>) -> Result<Option<Box<str>>, EidValidationError> {
    match value {
        Some(text) if text.len() > MAX_EID_FIELD_BYTES => Err(EidValidationError::FieldTooLong),
        Some(text) => Ok(Some(Box::from(text.as_ref()))),
        None => Ok(None),
    }
}

fn eid_fields(
    eid: &ProviderEid<'_>,
    level: EidLevelFields,
) -> Result<EidFields, EidValidationError> {
    if level == EidLevelFields::Ignored {
        return Ok(EidFields::default());
    }
    Ok(EidFields {
        inserter: bounded_field(eid.inserter.as_ref())?,
        matcher: bounded_field(eid.matcher.as_ref())?,
        mm: eid.mm.map(MatchMethod::try_from).transpose()?,
        ext: eid.ext.as_deref().map(RawJson::try_from).transpose()?,
    })
}

fn stored_uid(
    uid: ProviderUid<'_>,
    default_atype: i32,
    lifetime: Option<Duration>,
    policy: &ValidationPolicy<'_>,
) -> Result<KvUid, EidValidationError> {
    let id = UidValue::try_from(uid.id.into_owned())?;
    let atype = AgentType::try_from(uid.atype.unwrap_or(default_atype))?;
    let ext = uid.ext.as_deref().map(RawJson::try_from).transpose()?;
    let expiry = Expiry::At(resolve_uid_expiry(uid.expiry, lifetime, policy.now));
    if !expiry.is_live(policy.now) {
        return Err(EidValidationError::Expired);
    }
    let stored = KvUid::new(id, atype, ext, Some(policy.provider.clone()), expiry);
    let Some(refresh) = uid.refresh else {
        return Ok(stored);
    };
    // Unusable refresh state is dropped, never the UID: a refresh with no
    // stated time or with empty or oversized state is simply not stored.
    // State that is already due is kept, so a live UID imported after its
    // refresh time, or held through a failed refresh, can still be
    // refreshed; `rate_limit_per_hour` bounds the retries.
    let usable = !refresh.state.is_empty() && refresh.state.len() <= MAX_REFRESH_STATE_BYTES;
    match resolve_expiry(refresh.from, policy.now) {
        Some(from) if usable => Ok(stored.with_refresh(KvRefresh {
            state: refresh.state.into_owned(),
            from,
        })),
        _ => {
            log::debug!(
                "Identity lookup: provider={} drops unusable refresh state",
                policy.provider
            );
            Ok(stored)
        }
    }
}

/// Resolves a provider-stated UID expiry against `now`. A UID with no
/// stated expiry is kept for the source's `lifetime`, or for
/// [`MAX_EXPIRY_SECS`] without one, so every provider UID is looked up again
/// at some point.
///
/// A source without a `lifetime` otherwise follows [`resolve_expiry`]. With
/// one, a relative expiry is the provider's own choice of how long to keep
/// the UID, so the lifetime replaces it. An exact time comes from the vendor
/// (a token or cookie expiry), so it is kept when it is earlier than the
/// lifetime. A zero relative expiry still reports a UID that has already
/// expired.
fn resolve_uid_expiry(
    expiry: ProviderExpiry,
    lifetime: Option<Duration>,
    now: UnixSeconds,
) -> UnixSeconds {
    let Some(lifetime) = lifetime else {
        return resolve_expiry(expiry, now)
            .unwrap_or_else(|| now.saturating_add_secs(MAX_EXPIRY_SECS));
    };
    let kept_until = now.saturating_add_secs(lifetime.as_secs());
    match expiry {
        ProviderExpiry::Unspecified => kept_until,
        ProviderExpiry::At(at) => at.min(kept_until),
        ProviderExpiry::After(after) if after.is_zero() => now,
        ProviderExpiry::After(_) => kept_until,
    }
}

/// Resolves a provider-stated time against `now`. `None` when no time was
/// stated.
fn resolve_expiry(expiry: ProviderExpiry, now: UnixSeconds) -> Option<UnixSeconds> {
    match expiry {
        ProviderExpiry::Unspecified => None,
        ProviderExpiry::At(at) => Some(at.min(now.saturating_add_secs(MAX_EXPIRY_SECS))),
        ProviderExpiry::After(after) => {
            Some(now.saturating_add_secs(after.as_secs().min(MAX_EXPIRY_SECS)))
        }
    }
}

fn is_duplicate(earlier: &[KvEid], current: &[KvUid], uid: &KvUid) -> bool {
    earlier
        .iter()
        .flat_map(KvEid::uids)
        .chain(current)
        .any(|existing| existing.id() == uid.id())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ec::provider::ProviderRefresh;
    use crate::settings::EcPartner;
    use serde_json::value::RawValue;
    use std::num::NonZeroUsize;

    const DAY_SECS: u64 = 24 * 60 * 60;

    /// A registry whose one partner keeps provider-written UIDs for 90 days.
    fn registry_with_lifetime() -> PartnerRegistry {
        let partner: EcPartner = serde_json::from_value(serde_json::json!({
            "name": "ids",
            "source_domain": "ids.example.com",
            "openrtb_atype": 3,
            "bidstream_enabled": true,
            "uid_lifetime_days": 90
        }))
        .expect("should build partner");
        PartnerRegistry::from_config(&[partner]).expect("should build registry")
    }

    fn registry() -> PartnerRegistry {
        let partner: EcPartner = serde_json::from_value(serde_json::json!({
            "name": "ids", "source_domain": "ids.example.com", "openrtb_atype": 3, "bidstream_enabled": true
        }))
        .expect("should build partner");
        PartnerRegistry::from_config(&[partner]).expect("should build registry")
    }

    fn uid(id: &str) -> ProviderUid<'_> {
        ProviderUid {
            id: Cow::Borrowed(id),
            atype: None,
            ext: None,
            expiry: ProviderExpiry::Unspecified,
            refresh: None,
        }
    }

    fn eid<'a>(source: &'a str, uids: Vec<ProviderUid<'a>>) -> ProviderEid<'a> {
        ProviderEid {
            source: Cow::Borrowed(source),
            inserter: None,
            matcher: None,
            mm: None,
            ext: None,
            uids,
        }
    }

    fn policy<'a>(
        provider: &'a ProviderId,
        claimed: &'a [SourceDomain],
        partners: &'a PartnerRegistry,
    ) -> ValidationPolicy<'a> {
        ValidationPolicy {
            provider,
            claimed,
            shape: EidShape {
                max_eids: NonZeroUsize::new(2).expect("should be non-zero"),
                max_uids_per_eid: NonZeroUsize::new(2).expect("should be non-zero"),
                eid_level_fields: EidLevelFields::Preserved,
            },
            partners,
            now: UnixSeconds::new(1000),
        }
    }

    fn claimed() -> [SourceDomain; 1] {
        [SourceDomain::try_from("ids.example.com").expect("should parse")]
    }

    #[test]
    fn keeps_valid_uids_and_fills_owner_atype_and_expiry() {
        let partners = registry();
        let provider = ProviderId::new("example-provider");
        let claimed = claimed();
        let mut timed = uid("u-2");
        timed.expiry = ProviderExpiry::After(Duration::from_secs(60));

        let (entries, dropped) = validate(
            vec![eid("IDS.example.com", vec![uid("u-1"), timed])],
            &policy(&provider, &claimed, &partners),
        );

        assert_eq!(dropped, DropCounts::default(), "should drop nothing");
        let uids = entries[0].1[0].uids();
        assert_eq!(uids[0].atype().get(), 3, "should fill atype from partner");
        assert_eq!(uids[0].owner(), Some(&provider), "should record owner");
        assert_eq!(
            uids[1].expiry(),
            Expiry::At(UnixSeconds::new(1060)),
            "should resolve relative expiry"
        );
    }

    #[test]
    fn keeps_due_refresh_state_and_drops_only_unusable_state() {
        let partners = registry();
        let provider = ProviderId::new("example-provider");
        let claimed = claimed();
        let in_a_minute = ProviderExpiry::After(Duration::from_secs(60));
        let cases = [
            (
                "state".to_owned(),
                in_a_minute,
                Some(UnixSeconds::new(1060)),
            ),
            (String::new(), in_a_minute, None),
            ("x".repeat(MAX_REFRESH_STATE_BYTES + 1), in_a_minute, None),
            ("state".to_owned(), ProviderExpiry::Unspecified, None),
            (
                "state".to_owned(),
                ProviderExpiry::After(Duration::ZERO),
                Some(UnixSeconds::new(1000)),
            ),
            (
                "state".to_owned(),
                ProviderExpiry::At(UnixSeconds::new(1000)),
                Some(UnixSeconds::new(1000)),
            ),
            (
                "state".to_owned(),
                ProviderExpiry::At(UnixSeconds::new(999)),
                Some(UnixSeconds::new(999)),
            ),
        ];

        for (state, from, expected) in cases {
            let mut refreshed = uid("u-1");
            refreshed.refresh = Some(ProviderRefresh {
                state: Cow::Owned(state),
                from,
            });

            let (entries, dropped) = validate(
                vec![eid("ids.example.com", vec![refreshed])],
                &policy(&provider, &claimed, &partners),
            );

            assert_eq!(dropped, DropCounts::default(), "should drop no UID");
            assert_eq!(
                entries[0].1[0].uids()[0]
                    .refresh()
                    .map(|refresh| refresh.from),
                expected,
                "should keep usable refresh state, due or not"
            );
        }
    }

    #[test]
    fn clamps_relative_expiry_to_thirty_days() {
        let partners = registry();
        let provider = ProviderId::new("example-provider");
        let claimed = claimed();
        let mut far = uid("u-far");
        far.expiry = ProviderExpiry::After(Duration::from_secs(u64::MAX));

        let (entries, dropped) = validate(
            vec![eid("ids.example.com", vec![far])],
            &policy(&provider, &claimed, &partners),
        );

        assert_eq!(dropped, DropCounts::default(), "should drop nothing");
        assert_eq!(
            entries[0].1[0].uids()[0].expiry(),
            Expiry::At(UnixSeconds::new(1000 + MAX_EXPIRY_SECS)),
            "should clamp a far relative expiry to now plus 30 days"
        );
    }

    #[test]
    fn clamps_absolute_expiry_to_thirty_days() {
        let partners = registry();
        let provider = ProviderId::new("example-provider");
        let claimed = claimed();
        let mut far = uid("u-far");
        far.expiry = ProviderExpiry::At(UnixSeconds::new(u64::MAX));
        let mut near = uid("u-near");
        near.expiry = ProviderExpiry::At(UnixSeconds::new(5000));

        let (entries, dropped) = validate(
            vec![eid("ids.example.com", vec![far, near])],
            &policy(&provider, &claimed, &partners),
        );

        assert_eq!(dropped, DropCounts::default(), "should drop nothing");
        let uids = entries[0].1[0].uids();
        assert_eq!(
            uids[0].expiry(),
            Expiry::At(UnixSeconds::new(1000 + MAX_EXPIRY_SECS)),
            "should clamp a far expiry to now plus 30 days"
        );
        assert_eq!(
            uids[1].expiry(),
            Expiry::At(UnixSeconds::new(5000)),
            "should keep a near expiry"
        );
    }

    #[test]
    fn source_lifetime_replaces_a_relative_expiry() {
        let partners = registry_with_lifetime();
        let provider = ProviderId::new("example-provider");
        let claimed = claimed();
        let mut short = uid("u-short");
        short.expiry = ProviderExpiry::After(Duration::from_secs(60));
        let mut far = uid("u-far");
        far.expiry = ProviderExpiry::After(Duration::from_secs(u64::MAX));

        let (entries, dropped) = validate(
            vec![eid("ids.example.com", vec![short, far])],
            &policy(&provider, &claimed, &partners),
        );

        assert_eq!(dropped, DropCounts::default(), "should drop nothing");
        let kept_until = Expiry::At(UnixSeconds::new(1000 + 90 * DAY_SECS));
        let uids = entries[0].1[0].uids();
        assert_eq!(
            uids[0].expiry(),
            kept_until,
            "should keep a short-lived UID for the source's lifetime"
        );
        assert_eq!(
            uids[1].expiry(),
            kept_until,
            "should keep a long-lived UID for the source's lifetime, past 30 days"
        );
    }

    #[test]
    fn source_lifetime_keeps_an_earlier_exact_expiry_and_bounds_no_expiry() {
        let partners = registry_with_lifetime();
        let provider = ProviderId::new("example-provider");
        let claimed = claimed();
        let mut token = uid("u-token");
        token.expiry = ProviderExpiry::At(UnixSeconds::new(5000));
        let mut far = uid("u-far");
        far.expiry = ProviderExpiry::At(UnixSeconds::new(u64::MAX));

        let (entries, dropped) = validate(
            vec![
                eid("ids.example.com", vec![token, far]),
                eid("ids.example.com", vec![uid("u-never")]),
            ],
            &policy(&provider, &claimed, &partners),
        );

        assert_eq!(dropped, DropCounts::default(), "should drop nothing");
        let first = entries[0].1[0].uids();
        assert_eq!(
            first[0].expiry(),
            Expiry::At(UnixSeconds::new(5000)),
            "should keep a vendor's exact expiry that is earlier than the lifetime"
        );
        assert_eq!(
            first[1].expiry(),
            Expiry::At(UnixSeconds::new(1000 + 90 * DAY_SECS)),
            "should cap a far exact expiry at the source's lifetime"
        );
        assert_eq!(
            entries[0].1[1].uids()[0].expiry(),
            Expiry::At(UnixSeconds::new(1000 + 90 * DAY_SECS)),
            "should keep a UID with no stated expiry for the source's lifetime"
        );
    }

    #[test]
    fn unspecified_uid_expiry_is_bounded_without_inventing_a_refresh_time() {
        // Arrange: no source lifetime, and neither time stated.
        let partners = registry();
        let provider = ProviderId::new("example-provider");
        let claimed = claimed();
        let mut unstated = uid("u-unstated");
        unstated.refresh = Some(ProviderRefresh {
            state: Cow::Borrowed("state"),
            from: ProviderExpiry::Unspecified,
        });

        // Act
        let (entries, dropped) = validate(
            vec![eid("ids.example.com", vec![unstated])],
            &policy(&provider, &claimed, &partners),
        );

        // Assert
        assert_eq!(dropped, DropCounts::default(), "should drop nothing");
        let stored = &entries[0].1[0].uids()[0];
        assert_eq!(
            stored.expiry(),
            Expiry::At(UnixSeconds::new(1000 + MAX_EXPIRY_SECS)),
            "should keep a UID with no stated expiry for the 30-day maximum"
        );
        assert!(
            stored.refresh().is_none(),
            "should not schedule a refresh the provider did not ask for"
        );
    }

    #[test]
    fn source_lifetime_does_not_revive_an_expired_uid() {
        let partners = registry_with_lifetime();
        let provider = ProviderId::new("example-provider");
        let claimed = claimed();
        let mut past = uid("u-past");
        past.expiry = ProviderExpiry::At(UnixSeconds::new(999));
        let mut zero = uid("u-zero");
        zero.expiry = ProviderExpiry::After(Duration::ZERO);

        let (entries, dropped) = validate(
            vec![eid("ids.example.com", vec![past, zero])],
            &policy(&provider, &claimed, &partners),
        );

        assert!(entries.is_empty(), "should keep neither expired UID");
        assert_eq!(dropped.expired, 2, "should count both as expired");
    }

    #[test]
    fn source_lifetime_leaves_the_refresh_time_clamped_to_thirty_days() {
        let partners = registry_with_lifetime();
        let provider = ProviderId::new("example-provider");
        let claimed = claimed();
        let mut refreshed = uid("u-refresh");
        refreshed.expiry = ProviderExpiry::After(Duration::from_secs(60));
        refreshed.refresh = Some(ProviderRefresh {
            state: Cow::Borrowed("state"),
            from: ProviderExpiry::After(Duration::from_secs(u64::MAX)),
        });

        let (entries, dropped) = validate(
            vec![eid("ids.example.com", vec![refreshed])],
            &policy(&provider, &claimed, &partners),
        );

        assert_eq!(dropped, DropCounts::default(), "should drop nothing");
        assert_eq!(
            entries[0].1[0].uids()[0]
                .refresh()
                .map(|refresh| refresh.from),
            Some(UnixSeconds::new(1000 + MAX_EXPIRY_SECS)),
            "should keep the 30-day bound on the refresh time"
        );
    }

    #[test]
    fn drops_invalid_values_by_reason() {
        let partners = registry();
        let provider = ProviderId::new("example-provider");
        let claimed = claimed();
        let long = "x".repeat(crate::ec::kv_types::MAX_STORED_UID_LENGTH + 1);
        let mut expired = uid("u-old");
        expired.expiry = ProviderExpiry::At(UnixSeconds::new(1000));
        let array_ext = RawValue::from_string("[1]".to_owned()).expect("should build raw");
        let mut bad_ext = uid("u-ext");
        bad_ext.ext = Some(Cow::Borrowed(&array_ext));

        let (entries, dropped) = validate(
            vec![
                eid(
                    "ids.example.com",
                    vec![uid(" "), uid(&long), expired, bad_ext, uid("ok"), uid("ok")],
                ),
                eid("unclaimed.example.com", vec![uid("u-3")]),
            ],
            &policy(&provider, &claimed, &partners),
        );

        assert_eq!(dropped.invalid_uid, 2, "should drop blank and long UIDs");
        assert_eq!(dropped.expired, 1, "should drop expired UID");
        assert_eq!(
            dropped.invalid_field, 1,
            "should drop UID with non-object ext"
        );
        assert_eq!(dropped.duplicate, 1, "should drop duplicate UID");
        assert_eq!(dropped.unclaimed_source, 1, "should drop unclaimed source");
        assert_eq!(entries.len(), 1, "should keep the claimed source only");
        assert_eq!(entries[0].1[0].uids().len(), 1, "should keep one valid UID");
    }

    #[test]
    fn enforces_shape_limits_from_the_end() {
        let partners = registry();
        let provider = ProviderId::new("example-provider");
        let claimed = claimed();

        let (entries, dropped) = validate(
            vec![
                eid("ids.example.com", vec![uid("a"), uid("b"), uid("c")]),
                eid("ids.example.com", vec![uid("d")]),
                eid("ids.example.com", vec![uid("e")]),
            ],
            &policy(&provider, &claimed, &partners),
        );

        assert_eq!(
            dropped.over_limit, 2,
            "should drop third entry and third UID"
        );
        let ids: Vec<&str> = entries[0]
            .1
            .iter()
            .flat_map(KvEid::uids)
            .map(|uid| uid.id().as_str())
            .collect();
        assert_eq!(
            ids,
            ["a", "b", "d"],
            "should keep the first entries and UIDs"
        );
    }

    #[test]
    fn ignored_eid_level_fields_are_stripped_not_rejected() {
        let partners = registry();
        let provider = ProviderId::new("example-provider");
        let claimed = claimed();
        let mut with_fields = eid("ids.example.com", vec![uid("a")]);
        with_fields.inserter = Some(Cow::Borrowed("inserter.example.com"));
        with_fields.mm = Some(99);
        let mut policy = policy(&provider, &claimed, &partners);
        policy.shape.eid_level_fields = EidLevelFields::Ignored;

        let (entries, dropped) = validate(vec![with_fields], &policy);

        assert_eq!(
            dropped,
            DropCounts::default(),
            "should not count ignored fields"
        );
        assert_eq!(
            entries[0].1[0].fields(),
            &EidFields::default(),
            "should strip EID-level fields"
        );
    }

    #[test]
    fn preserved_eid_level_fields_are_validated() {
        let partners = registry();
        let provider = ProviderId::new("example-provider");
        let claimed = claimed();
        let mut bad_mm = eid("ids.example.com", vec![uid("a")]);
        bad_mm.mm = Some(99);
        let mut kept = eid("ids.example.com", vec![uid("b")]);
        kept.inserter = Some(Cow::Borrowed("inserter.example.com"));
        kept.mm = Some(3);

        let (entries, dropped) =
            validate(vec![bad_mm, kept], &policy(&provider, &claimed, &partners));

        assert_eq!(dropped.invalid_field, 1, "should drop unknown mm entry");
        assert_eq!(
            entries[0].1[0].fields().inserter.as_deref(),
            Some("inserter.example.com"),
            "should keep valid inserter"
        );
        assert_eq!(
            entries[0].1[0].fields().mm,
            Some(MatchMethod::Authenticated),
            "should keep valid mm"
        );
    }

    #[test]
    fn preserves_an_eid_ext_the_provider_built() {
        let partners = registry();
        let provider = ProviderId::new("example-provider");
        let claimed = claimed();
        let mut built = eid("ids.example.com", vec![uid("a")]);
        built.ext = Some(Cow::Owned(
            RawValue::from_string(serde_json::json!({ "segments": ["s1"] }).to_string())
                .expect("should build raw"),
        ));

        let (entries, dropped) = validate(vec![built], &policy(&provider, &claimed, &partners));

        assert_eq!(dropped, DropCounts::default(), "should drop nothing");
        assert_eq!(
            entries[0].1[0].fields().ext.as_ref().map(RawJson::to_value),
            Some(serde_json::json!({ "segments": ["s1"] })),
            "should keep the built ext"
        );
    }
}
