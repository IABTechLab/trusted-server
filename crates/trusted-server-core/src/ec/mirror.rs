//! The JS-readable mirror of provider-owned bidstream UIDs (spec §10).

use std::time::Duration;

use base64::Engine as _;
use serde_json::{Map, Value};

use crate::consent::ConsentContext;
use crate::consent::allows_eid_persistence;
use crate::ec::EcContext;
use crate::ec::consent::ec_consent_granted;
use crate::ec::eid_types::{Expiry, UnixSeconds};
use crate::ec::eids::StoredUidPolicy;
use crate::ec::kv_types::{KvEid, KvEntry, KvUid};
use crate::ec::registry::PartnerRegistry;

/// Largest encoded mirror value.
pub const MAX_MIRROR_BYTES: usize = 3584;

/// Seconds in a day; the cap on a mirrored UID's `exp` counts from the
/// start of the current UTC day.
const SECONDS_PER_DAY: u64 = 24 * 60 * 60;

/// Longest a mirrored UID stays valid on the page, counted from the start of
/// the current UTC day, unless its source has a lifetime of its own
/// ([`PartnerConfig::uid_lifetime`]): 30 days (WB-4).
///
/// [`PartnerConfig::uid_lifetime`]: crate::ec::registry::PartnerConfig::uid_lifetime
const MIRROR_MAX_EXPIRY_SECS: u64 = 30 * SECONDS_PER_DAY;

/// How close a carried mirror UID's `exp` may come before the mirror is
/// re-set with the current `exp`: 7 days. Until then an otherwise unchanged
/// mirror is kept, so a returning reader gets no `Set-Cookie` for it.
const MIRROR_REFRESH_WINDOW_SECS: u64 = 7 * SECONDS_PER_DAY;

/// What to do with the mirror cookie on this response.
#[derive(Debug, PartialEq, Eq)]
pub enum MirrorCookie {
    /// Set the cookie to this value.
    Set(MirrorValue),
    /// Expire the cookie.
    Expire,
}

/// An encoded mirror value within [`MAX_MIRROR_BYTES`], with the JSON it
/// encodes.
#[derive(Debug, PartialEq, Eq)]
pub struct MirrorValue {
    json: String,
    encoded: String,
}

impl MirrorValue {
    /// The encoded cookie value.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.encoded
    }

    /// The JSON `{"v":1,"eids":[...]}` the cookie value encodes.
    #[must_use]
    pub fn json(&self) -> &str {
        &self.json
    }
}

/// Builds the mirror from the row as it stands after this navigation.
///
/// Holds live, provider-written UIDs of partners with both
/// `bidstream_enabled` and `mirror_enabled`, in partner config order, as
/// unpadded base64url JSON `{"v":1,"eids":[...]}`. A source is held while no
/// TCF vendor gating it is denied consent, no provider excludes it where GDPR
/// applies for this visitor, no enabled owner of it or its `SharedID` alias
/// has an active opt-out in the row and no provider's cookies on this request
/// record an opt-out for it. Each UID must also pass [`StoredUidPolicy`]: its
/// recorded owner is still configured for the source and that owner's TCF
/// vendor, if any, has consent. This check does not rely on the row having
/// been pruned. Every UID carries `exp`: its stated expiry,
/// capped at the start of `now`'s UTC day plus 30 days, or that cap when it
/// states none. A source with a UID lifetime of its own uses that lifetime
/// in place of the 30 days. Every mirrored UID therefore expires within 30
/// days, or within its source's lifetime (WB-4).
/// A value built from an unchanged row changes at most once per UTC day;
/// [`current_carried_mirror`] keeps the carried cookie across those changes
/// until a UID nears its `exp`. UIDs that would push the value past
/// [`MAX_MIRROR_BYTES`] are skipped, as are UIDs that fail to serialize.
/// Returns [`MirrorCookie::Expire`] when consent does not allow the EC or EID
/// persistence, the row is missing or withdrawn, or nothing qualifies.
///
/// # Performance
///
/// Linear in the row size: each EID header and UID is serialized once, the
/// encoded length is tracked arithmetically, and the value is base64-encoded
/// once at the end.
#[must_use]
pub fn build_mirror(
    row: Option<&KvEntry>,
    ec_context: &EcContext,
    partners: &PartnerRegistry,
    now: UnixSeconds,
) -> MirrorCookie {
    if ec_context.partner_ids_opted_out() {
        return MirrorCookie::Expire;
    }
    let consent = ec_context.consent();
    let Some(row) = row.filter(|row| row.consent.ok && mirror_consent(consent)) else {
        return MirrorCookie::Expire;
    };
    let policy = StoredUidPolicy::new(partners, consent, now);
    let mut mirror = MirrorBuilder::default();
    // A partner opts in with `mirror_enabled`, and a UID never reaches the
    // page while a TCF vendor gating its source (its partner's own
    // `tcf_vendor_id`, or that of any configured provider claiming it,
    // enabled or disabled) is denied consent, or while
    // a provider excludes its source where GDPR applies, as it never reaches
    // the bidstream (`KvEntry::live_eids`). Nor while any enabled owner of
    // the source has an active opt-out in the row, even when another owner
    // wrote the UID, nor while the provider's cookies on this request record
    // an opt-out the row may not reflect yet. A UID also never reaches the
    // page once its recorded owner is no longer configured for the source or
    // lacks its own vendor consent.
    for partner in partners.in_config_order().filter(|partner| {
        partner.bidstream_enabled
            && partner.mirror_enabled
            && !partner.owner_vendor_consent_denied(consent)
            && !partner.excluded_for(consent)
            && !partners.source_owner_opted_out(&partner.source_domain, row, now)
            && !ec_context.source_opted_out_in_cookies(&partner.source_domain)
    }) {
        let Some(record) = row.ids.get(&partner.source_domain) else {
            continue;
        };
        let source = partner.source_domain.as_str();
        let max_exp = max_exp(now, partner.uid_lifetime());
        // Only provider-written UIDs carry an owner. Ownerless records come
        // from browser ingest, batch sync or legacy pull sync, so they are
        // never mirrored.
        for eid in record.eids() {
            let uids = eid
                .uids()
                .iter()
                .filter(|uid| uid.owner().is_some() && policy.allows(source, uid))
                .map(|uid| serde_json::to_string(&uid_json(uid, max_exp)));
            mirror.push_eid(source, eid_header(source, eid), uids);
        }
    }
    let MirrorBuilder {
        mut json,
        eid_count,
    } = mirror;
    if eid_count == 0 {
        return MirrorCookie::Expire;
    }
    json.push_str(JSON_SUFFIX);
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&json);
    debug_assert!(
        encoded.len() <= MAX_MIRROR_BYTES,
        "should respect the size cap"
    );
    MirrorCookie::Set(MirrorValue { json, encoded })
}

/// Returns the carried mirror when it still serves the reader as `rebuilt`
/// would, so the response need not re-set it.
///
/// The carried value must decode to the same EIDs and UIDs as `rebuilt`, in
/// the same order, apart from `exp`. Each carried UID's `exp` must equal the
/// rebuilt one, or be no later than it (so it stays within the cap and any
/// shortened stated expiry) and at least [`MIRROR_REFRESH_WINDOW_SECS`] after
/// `now`. Every kept UID therefore still expires within its cap (WB-4), and
/// an unchanged returning reader gets a mirror `Set-Cookie` only when a UID
/// nears its `exp`. Returns `None` when the carried value does not qualify or
/// does not decode as a mirror.
#[must_use]
pub(crate) fn current_carried_mirror(
    carried: &str,
    rebuilt: &MirrorValue,
    now: UnixSeconds,
) -> Option<MirrorValue> {
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(carried)
        .ok()?;
    let json = String::from_utf8(bytes).ok()?;
    let mut carried_exps = Vec::new();
    let mut rebuilt_exps = Vec::new();
    let carried_uids = without_exps(serde_json::from_str(&json).ok()?, &mut carried_exps)?;
    let rebuilt_uids = without_exps(serde_json::from_str(&rebuilt.json).ok()?, &mut rebuilt_exps)?;
    let refresh_at = now.get().saturating_add(MIRROR_REFRESH_WINDOW_SECS);
    let current = carried_uids == rebuilt_uids
        && carried_exps.len() == rebuilt_exps.len()
        && carried_exps
            .iter()
            .zip(&rebuilt_exps)
            .all(|(carried, rebuilt)| {
                carried == rebuilt || (refresh_at <= *carried && carried <= rebuilt)
            });
    current.then(|| MirrorValue {
        json,
        encoded: carried.to_owned(),
    })
}

/// Removes every UID's `exp` from a mirror JSON value, appending each to
/// `exps` in order. Returns `None` when the value is not a mirror or a UID
/// has no integer `exp`.
fn without_exps(mut value: Value, exps: &mut Vec<u64>) -> Option<Value> {
    for eid in value.get_mut("eids")?.as_array_mut()? {
        for uid in eid.get_mut("uids")?.as_array_mut()? {
            exps.push(uid.as_object_mut()?.remove("exp")?.as_u64()?);
        }
    }
    Some(value)
}

/// Accumulates the mirror JSON, tracking its encoded size so each part is
/// serialized once.
struct MirrorBuilder {
    json: String,
    eid_count: usize,
}

impl Default for MirrorBuilder {
    fn default() -> Self {
        Self {
            json: String::from(JSON_PREFIX),
            eid_count: 0,
        }
    }
}

impl MirrorBuilder {
    /// Appends one EID with every UID that still fits; drops the EID when
    /// none does. Parts that fail to serialize are skipped and logged.
    fn push_eid(
        &mut self,
        source: &str,
        header: Option<String>,
        uids: impl IntoIterator<Item = Result<String, serde_json::Error>>,
    ) {
        let Some(header) = header else {
            log::warn!("Skipping mirror EID for '{source}': header does not serialize");
            return;
        };
        let eid_start = self.json.len();
        let mut kept = 0_usize;
        for uid in uids {
            let Ok(uid) = uid else {
                log::warn!("Skipping mirror UID for '{source}': does not serialize");
                continue;
            };
            let added = if kept == 0 {
                usize::from(self.eid_count > 0) + header.len() + uid.len() + EID_SUFFIX.len()
            } else {
                1 + uid.len() + EID_SUFFIX.len()
            };
            if encoded_len(self.json.len() + added + JSON_SUFFIX.len()) > MAX_MIRROR_BYTES {
                continue;
            }
            if kept == 0 {
                if self.eid_count > 0 {
                    self.json.push(',');
                }
                self.json.push_str(&header);
            } else {
                self.json.push(',');
            }
            self.json.push_str(&uid);
            kept += 1;
        }
        if kept > 0 {
            self.json.push_str(EID_SUFFIX);
            self.eid_count += 1;
        } else {
            self.json.truncate(eid_start);
        }
    }
}

const JSON_PREFIX: &str = r#"{"v":1,"eids":["#;
const JSON_SUFFIX: &str = "]}";
const EID_SUFFIX: &str = "]}";

/// Unpadded base64 length of `bytes` input bytes.
fn encoded_len(bytes: usize) -> usize {
    (bytes * 4).div_ceil(3)
}

/// Serializes an EID without its UIDs, ending in an open `"uids":[`.
///
/// `uids` sorts last among the EID's keys, so the empty array closes the
/// serialized object.
fn eid_header(source: &str, eid: &KvEid) -> Option<String> {
    open_uids_array(serde_json::to_string(&eid_json(source, eid)).ok()?)
}

/// Turns a serialized EID ending in `"uids":[]}` into one ending in an open
/// `"uids":[`.
fn open_uids_array(mut header: String) -> Option<String> {
    let open = header.strip_suffix(EID_SUFFIX)?.len();
    header.ends_with(r#""uids":[]}"#).then(|| {
        header.truncate(open);
        header
    })
}

/// The `source` of each EID in an encoded mirror value, or `None` when the
/// value does not decode as a mirror.
pub(crate) fn mirror_sources(value: &str) -> Option<Vec<String>> {
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(value)
        .ok()?;
    let mirror: Value = serde_json::from_slice(&bytes).ok()?;
    mirror
        .get("eids")?
        .as_array()?
        .iter()
        .map(|eid| eid.get("source")?.as_str().map(str::to_owned))
        .collect()
}

/// Whether consent allows the mirror: EC consent and EID persistence.
#[must_use]
pub(crate) fn mirror_consent(consent: &ConsentContext) -> bool {
    ec_consent_granted(consent) && allows_eid_persistence(consent)
}

fn eid_json(source: &str, eid: &KvEid) -> Value {
    let fields = eid.fields();
    let mut object = Map::new();
    object.insert("source".to_owned(), Value::from(source));
    if let Some(inserter) = &fields.inserter {
        object.insert("inserter".to_owned(), Value::from(inserter.as_ref()));
    }
    if let Some(matcher) = &fields.matcher {
        object.insert("matcher".to_owned(), Value::from(matcher.as_ref()));
    }
    if let Some(mm) = fields.mm {
        object.insert("mm".to_owned(), Value::from(i32::from(mm)));
    }
    if let Some(ext) = &fields.ext {
        object.insert("ext".to_owned(), ext.to_value());
    }
    object.insert("uids".to_owned(), Value::Array(Vec::new()));
    Value::Object(object)
}

/// The latest mirror `exp` for a source: the start of `now`'s UTC day plus
/// the source's UID `lifetime`, or plus [`MIRROR_MAX_EXPIRY_SECS`] when it
/// has none, so at most that far ahead and stable within the day.
fn max_exp(now: UnixSeconds, lifetime: Option<Duration>) -> UnixSeconds {
    let day_start = now.get() - now.get() % SECONDS_PER_DAY;
    let cap = lifetime.map_or(MIRROR_MAX_EXPIRY_SECS, |lifetime| lifetime.as_secs());
    UnixSeconds::new(day_start).saturating_add_secs(cap)
}

fn uid_json(uid: &KvUid, max_exp: UnixSeconds) -> Value {
    let mut object = Map::new();
    object.insert("id".to_owned(), Value::from(uid.id().as_str()));
    object.insert("atype".to_owned(), Value::from(uid.atype().get()));
    if let Some(ext) = uid.ext() {
        object.insert("ext".to_owned(), ext.to_value());
    }
    let exp = match uid.expiry() {
        Expiry::At(at) => at.min(max_exp),
        Expiry::Never => max_exp,
    };
    object.insert("exp".to_owned(), Value::from(exp.get()));
    Value::Object(object)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ec::eid_types::{AgentType, EidFields, ProviderId, UidValue};
    use crate::ec::kv_types::KvPartnerId;
    use crate::ec::registry::pull_sync_provider_id;
    use crate::test_support::tests::consent_granting_vendors;
    use serde_json::json;
    use std::num::NonZeroU16;

    fn partners(bidstream: bool) -> PartnerRegistry {
        partners_with(bidstream, true)
    }

    fn partners_with(bidstream: bool, mirror: bool) -> PartnerRegistry {
        let partner = serde_json::from_value(json!({
            "name": "ids", "source_domain": "ids.example.com",
            "bidstream_enabled": bidstream, "mirror_enabled": mirror
        }))
        .expect("should build partner");
        PartnerRegistry::from_config(&[partner])
            .expect("should build registry")
            .with_stored_owner("p", &["ids.example.com"], None)
    }

    fn uid(id: &str, expiry: Expiry) -> KvUid {
        KvUid::new(
            UidValue::try_from(id).expect("should build"),
            AgentType::try_from(1).expect("should build"),
            None,
            Some(ProviderId::new("p")),
            expiry,
        )
    }

    fn row(uids: Vec<KvUid>) -> KvEntry {
        let mut entry = KvEntry::tombstone(1000);
        entry.consent.ok = true;
        let record = KvPartnerId::from_eids(
            vec![KvEid::new(EidFields::default(), uids)],
            UnixSeconds::new(0),
        )
        .expect("should build record");
        entry.ids.insert("ids.example.com".to_owned(), record);
        entry
    }

    fn granting() -> ConsentContext {
        ConsentContext {
            jurisdiction: crate::consent::jurisdiction::Jurisdiction::NonRegulated,
            ..Default::default()
        }
    }

    fn context(consent: ConsentContext) -> EcContext {
        EcContext::new_for_test(None, consent)
    }

    fn decode(value: &MirrorValue) -> Value {
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(value.as_str())
            .expect("should decode");
        serde_json::from_slice(&bytes).expect("should parse")
    }

    #[test]
    fn mirrors_live_provider_uids_with_exp() {
        let entry = row(vec![
            uid("live", Expiry::At(UnixSeconds::new(2000))),
            uid("old", Expiry::At(UnixSeconds::new(10))),
        ]);

        let MirrorCookie::Set(value) = build_mirror(
            Some(&entry),
            &context(granting()),
            &partners(true),
            UnixSeconds::new(1000),
        ) else {
            panic!("should set the mirror");
        };

        assert_eq!(
            decode(&value),
            json!({ "v": 1, "eids": [{ "source": "ids.example.com", "uids": [{ "id": "live", "atype": 1, "exp": 2000 }] }] }),
            "should hold only the live UID with its exp"
        );
        assert_eq!(
            serde_json::from_str::<Value>(value.json()).expect("should parse the JSON"),
            decode(&value),
            "should carry the JSON the cookie value encodes"
        );
    }

    #[test]
    fn mirror_expiry_uses_source_limits_rounded_to_the_utc_day() {
        // A partner that keeps its UIDs for 365 days.
        let partner = serde_json::from_value(json!({
            "name": "ids", "source_domain": "ids.example.com",
            "bidstream_enabled": true, "mirror_enabled": true,
            "uid_lifetime_days": 365
        }))
        .expect("should build partner");
        let registry = PartnerRegistry::from_config(&[partner])
            .expect("should build registry")
            .with_stored_owner("p", &["ids.example.com"], None);

        let default_registry = partners(true);
        let day_start = 1_767_225_600;
        let now = UnixSeconds::new(day_start + 13 * 60 * 60);
        for (case, registry, lifetime_secs, far, near) in [
            // A stated expiry 40 days out, past the 30-day cap, and one 10 days
            // out, within it.
            (
                "default cap",
                &default_registry,
                MIRROR_MAX_EXPIRY_SECS,
                40,
                10,
            ),
            // One stated expiry past the 365-day lifetime and one within it but
            // past 30 days.
            ("configured cap", &registry, 365 * SECONDS_PER_DAY, 400, 200),
        ] {
            let far = now.saturating_add_secs(far * SECONDS_PER_DAY);
            let near = now.saturating_add_secs(near * SECONDS_PER_DAY);
            let entry = row(vec![
                uid("never", Expiry::Never),
                uid("far", Expiry::At(far)),
                uid("near", Expiry::At(near)),
            ]);

            let MirrorCookie::Set(value) =
                build_mirror(Some(&entry), &context(granting()), registry, now)
            else {
                panic!("{case}: should build mirror");
            };
            let json = decode(&value);
            let uids = json["eids"][0]["uids"]
                .as_array()
                .expect("should decode UIDs");
            let expiries: Vec<_> = uids.iter().map(|uid| uid["exp"].as_u64()).collect();
            let cap = day_start + lifetime_secs;
            assert_eq!(
                expiries,
                [Some(cap), Some(cap), Some(near.get())],
                "{case}: should cap missing and far expiries and preserve earlier expiry"
            );
            assert!(
                cap > now.get() && cap <= now.get() + lifetime_secs,
                "{case}: should expire within the source lifetime"
            );
        }

        let entry = row(vec![uid("never", Expiry::Never)]);
        let morning = built_at(&entry, day_start + 60);
        let evening = built_at(&entry, day_start + SECONDS_PER_DAY - 1);
        let next_day = built_at(&entry, day_start + SECONDS_PER_DAY);
        assert_eq!(
            morning, evening,
            "same UTC day: should build the same mirror"
        );
        assert_ne!(
            evening, next_day,
            "next UTC day: should move expiry forward"
        );
    }

    fn built_at(entry: &KvEntry, now: u64) -> MirrorValue {
        match build_mirror(
            Some(entry),
            &context(granting()),
            &partners(true),
            UnixSeconds::new(now),
        ) {
            MirrorCookie::Set(value) => value,
            MirrorCookie::Expire => panic!("should build a mirror"),
        }
    }

    #[test]
    fn carried_mirror_is_reused_only_if_valid_current_and_not_near_expiry() {
        let day_start = 1_767_225_600;
        let original = || row(vec![uid("never", Expiry::Never)]);
        let carried = built_at(&original(), day_start + 60);
        let without_exp = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            r#"{"v":1,"eids":[{"source":"ids.example.com","uids":[{"id":"never","atype":1}]}]}"#,
        );
        for (case, previous, entry, now, keep) in [
            (
                "same IDs, more than seven days left",
                carried.as_str(),
                original(),
                day_start + 22 * SECONDS_PER_DAY + 60,
                true,
            ),
            (
                "same IDs, within seven days",
                carried.as_str(),
                original(),
                day_start + 23 * SECONDS_PER_DAY + 61,
                false,
            ),
            (
                "different UID",
                carried.as_str(),
                row(vec![uid("other", Expiry::Never)]),
                day_start + SECONDS_PER_DAY,
                false,
            ),
            (
                "added UID",
                carried.as_str(),
                row(vec![
                    uid("never", Expiry::Never),
                    uid("added", Expiry::Never),
                ]),
                day_start + SECONDS_PER_DAY,
                false,
            ),
            (
                "earlier stated expiry",
                carried.as_str(),
                row(vec![uid(
                    "never",
                    Expiry::At(UnixSeconds::new(day_start + 20 * SECONDS_PER_DAY)),
                )]),
                day_start + SECONDS_PER_DAY,
                false,
            ),
            ("not base64", "not base64!", original(), day_start, false),
            ("missing mirror fields", "e30", original(), day_start, false),
            (
                "missing exp",
                without_exp.as_str(),
                original(),
                day_start,
                false,
            ),
        ] {
            let rebuilt = built_at(&entry, now);
            if keep {
                assert_ne!(
                    carried, rebuilt,
                    "{case}: should move expiry forward when rebuilding"
                );
            }
            assert_eq!(
                current_carried_mirror(previous, &rebuilt, UnixSeconds::new(now)).as_ref(),
                keep.then_some(&carried),
                "{case}: should keep only a valid current mirror"
            );
        }
    }

    #[test]
    fn mirror_requires_a_consented_live_row_and_enabled_partner() {
        let entry = row(vec![uid("live", Expiry::Never)]);
        let mut withdrawn = entry.clone();
        withdrawn.consent.ok = false;
        for (case, entry, consent, registry) in [
            (
                "no verified consent",
                Some(&entry),
                ConsentContext::default(),
                partners(true),
            ),
            (
                "bidstream disabled",
                Some(&entry),
                granting(),
                partners_with(false, false),
            ),
            (
                "mirror disabled",
                Some(&entry),
                granting(),
                partners_with(true, false),
            ),
            ("no row", None, granting(), partners(true)),
            (
                "withdrawn row",
                Some(&withdrawn),
                granting(),
                partners(true),
            ),
        ] {
            let result = build_mirror(entry, &context(consent), &registry, UnixSeconds::new(1000));
            assert_eq!(
                result,
                MirrorCookie::Expire,
                "{case}: should expire a carried mirror"
            );
        }
        assert!(
            !serde_json::from_value::<crate::settings::EcPartner>(json!({
                "name": "ids", "source_domain": "ids.example.com"
            }))
            .expect("should build partner")
            .mirror_enabled,
            "default partner: should disable mirroring"
        );
    }

    #[test]
    fn withholds_uids_whose_partner_vendor_lacks_consent() {
        let entry = row(vec![uid("live", Expiry::Never)]);
        let partner = serde_json::from_value(json!({
            "name": "ids", "source_domain": "ids.example.com",
            "bidstream_enabled": true, "mirror_enabled": true, "tcf_vendor_id": 9999
        }))
        .expect("should build partner");
        let mut registry = PartnerRegistry::from_config(&[partner]).expect("should build registry");
        assert!(
            registry.mark_provider_owned("ids.example.com", ProviderId::new("p"), None),
            "should mark the source as owned by the UID's writer"
        );
        let now = UnixSeconds::new(1000);

        let denied = build_mirror(
            Some(&entry),
            &context(consent_granting_vendors(vec![1])),
            &registry,
            now,
        );
        let granted = build_mirror(
            Some(&entry),
            &context(consent_granting_vendors(vec![9999])),
            &registry,
            now,
        );

        assert_eq!(
            denied,
            MirrorCookie::Expire,
            "should not mirror a UID whose partner's vendor consent is denied"
        );
        assert!(
            matches!(granted, MirrorCookie::Set(_)),
            "should mirror the UID once the partner's vendor has consent"
        );
    }

    #[test]
    fn mirror_honors_source_policy_and_cookie_opt_outs() {
        let entry = row(vec![uid("live", Expiry::Never)]);
        let ordinary = partners(true);
        let mut vendor = partners(true);
        let mut regional = partners(true);
        assert!(
            vendor.mark_provider_owned(
                "ids.example.com",
                ProviderId::new("example-provider"),
                NonZeroU16::new(9999)
            ),
            "vendor cases: should mark source owned"
        );
        assert!(
            regional.exclude_where_gdpr_applies("ids.example.com"),
            "region cases: should exclude source under GDPR"
        );
        let mut ec = crate::test_support::tests::create_test_settings().ec;
        ec.partners = vec![
            serde_json::from_value(json!({
                "name": "ids", "source_domain": "ids.example.com",
                "bidstream_enabled": true, "mirror_enabled": true
            }))
            .expect("should build partner"),
        ];
        // Enabled provider `new` (vendor 7) owns the source that disabled
        // provider `old` (vendor 42) claimed, so both vendors gate it.
        ec.identity_providers = vec![
            toml::from_str(
                "id = \"new\"\nkind = \"k\"\ntcf_vendor_id = 7\nendpoint = \"https://ids.example.com/\"\nsources = [\"ids.example.com\"]",
            )
            .expect("should parse enabled provider"),
            toml::from_str(
                "id = \"old\"\nkind = \"k\"\nenabled = false\ntcf_vendor_id = 42\nendpoint = \"https://ids.example.com/\"\nsources = [\"ids.example.com\"]",
            )
            .expect("should parse disabled provider"),
        ];
        let several_vendors = PartnerRegistry::from_ec_with_kinds(&ec, |kind| kind == "k")
            .expect("should build registry");
        // The enabled provider wrote the UID. Its owner consent passes, leaving
        // only the source-level gate on the disabled provider's vendor.
        let several_vendor_entry = row(vec![owned_uid("live", "new")]);

        let mut browser_ingest = KvEntry::tombstone(1000);
        browser_ingest.consent.ok = true;
        browser_ingest
            .ids
            .insert("ids.example.com".to_owned(), KvPartnerId::single("browser"));
        let pull_partner = serde_json::from_value(json!({
            "name": "ids", "source_domain": "ids.example.com", "bidstream_enabled": true,
            "mirror_enabled": true, "pull_sync_enabled": true, "pull_sync_url": "https://sync.example.com/pull",
            "pull_sync_allowed_domains": ["sync.example.com"],
            "ts_pull_token": "example-pull-token-32-bytes-minimum"
        }))
        .expect("should build partner");
        let pull = PartnerRegistry::from_config(&[pull_partner]).expect("should build registry");

        let mut opted_out = context(granting());
        opted_out.set_cookie_opted_out_sources(vec!["IDS.example.com".to_owned()]);
        let mut other_opted_out = context(granting());
        other_opted_out.set_cookie_opted_out_sources(vec!["other.example.com".to_owned()]);

        for (case, entry, registry, context, allowed) in [
            (
                "missing vendor grant",
                &entry,
                &vendor,
                context(consent_granting_vendors(vec![1])),
                false,
            ),
            (
                "matching vendor grant",
                &entry,
                &vendor,
                context(consent_granting_vendors(vec![9999])),
                true,
            ),
            (
                "regional exclusion with GDPR",
                &entry,
                &regional,
                context(consent_granting_vendors(Vec::new())),
                false,
            ),
            (
                "same source outside GDPR",
                &entry,
                &regional,
                context(granting()),
                true,
            ),
            (
                "missing disabled owner's grant",
                &several_vendor_entry,
                &several_vendors,
                context(consent_granting_vendors(vec![7])),
                false,
            ),
            (
                "both vendor grants",
                &several_vendor_entry,
                &several_vendors,
                context(consent_granting_vendors(vec![7, 42])),
                true,
            ),
            (
                "cookie opt-out of same source",
                &entry,
                &ordinary,
                opted_out,
                false,
            ),
            (
                "cookie opt-out of another source",
                &entry,
                &ordinary,
                other_opted_out,
                true,
            ),
            (
                "browser UID for pull-sync source",
                &browser_ingest,
                &pull,
                context(granting()),
                false,
            ),
        ] {
            let decision = build_mirror(Some(entry), &context, registry, UnixSeconds::new(1000));
            assert_eq!(
                matches!(decision, MirrorCookie::Set(_)),
                allowed,
                "{case}: should mirror only permitted UID sources"
            );
        }
    }

    #[test]
    fn withholds_uids_while_another_owner_remembers_an_opt_out() {
        // Distinct owners of the SharedID aliases share one emitted namespace.
        // Owner `a` opted out until 2000, then owner `b` wrote its alias's UID.
        let mut ec = crate::test_support::tests::create_test_settings().ec;
        ec.partners = ["pubcid.org", "sharedid.org"]
            .map(|source| {
                serde_json::from_value(json!({
                    "name": source, "source_domain": source,
                    "bidstream_enabled": true, "mirror_enabled": true
                }))
                .expect("should build partner")
            })
            .to_vec();
        ec.identity_providers = [("a", "pubcid.org"), ("b", "sharedid.org")]
            .map(|(id, source)| {
                serde_json::from_value(json!({
                    "id": id, "kind": "k", "sources": [source]
                }))
                .expect("should parse provider")
            })
            .to_vec();
        let registry = PartnerRegistry::from_ec_with_kinds(&ec, |kind| kind == "k")
            .expect("should build registry");
        let mut entry = row(vec![KvUid::new(
            UidValue::try_from("from-b").expect("should build"),
            AgentType::try_from(1).expect("should build"),
            None,
            Some(ProviderId::new("b")),
            Expiry::Never,
        )]);
        let record = entry
            .ids
            .remove("ids.example.com")
            .expect("should hold the fixture UID");
        entry.ids.insert("sharedid.org".to_owned(), record);
        crate::ec::provider::validate_enabled_configs(&ec.identity_providers, &registry)
            .expect("should admit distinct alias owners through startup validation");
        entry.opt_outs.insert(ProviderId::new("a"), 2000);
        let consent = granting();
        let ec_context = context(granting());
        let (active, lapsed) = (UnixSeconds::new(1000), UnixSeconds::new(2000));

        // Act
        let withheld = build_mirror(Some(&entry), &ec_context, &registry, active);
        let kept = build_mirror(Some(&entry), &ec_context, &registry, lapsed);

        // Assert
        assert_eq!(
            entry.live_eids(&registry, &consent, active).count(),
            0,
            "should withhold the source from the bidstream while `a` is opted out"
        );
        assert_eq!(
            withheld,
            MirrorCookie::Expire,
            "should not mirror `b`'s UID while `a` has an active opt-out, as the bidstream does not"
        );
        assert_eq!(
            entry.live_eids(&registry, &consent, lapsed).count(),
            1,
            "should send the source once `a`'s opt-out lapses"
        );
        assert!(
            matches!(kept, MirrorCookie::Set(_)),
            "should mirror `b`'s UID once `a`'s opt-out lapses"
        );
    }

    #[test]
    fn mirror_serialization_keeps_complete_eids_within_budget() {
        let registry = partners(true);
        let context = context(granting());
        let build = |case: &str, entry: &KvEntry, now| {
            let MirrorCookie::Set(value) = build_mirror(Some(entry), &context, &registry, now)
            else {
                panic!("{case}: should set the mirror");
            };
            assert!(
                value.as_str().len() <= MAX_MIRROR_BYTES,
                "{case}: should fit the byte cap"
            );
            value
        };
        {
            let case = "expiry bytes exceed budget";
            // Arrange: four equal UIDs whose mirror JSON fits the budget without
            // `exp`, but not with the 17 bytes `,"exp":<10 digits>` adds to each.
            let ids: Vec<String> = (0..4).map(|i| format!("{i}{}", "x".repeat(629))).collect();
            let without_exp = json!({ "v": 1, "eids": [{
            "source": "ids.example.com",
            "uids": ids.iter().map(|id| json!({ "id": id, "atype": 1 })).collect::<Vec<_>>()
        }] })
            .to_string();
            assert!(
                encoded_len(without_exp.len()) <= MAX_MIRROR_BYTES,
                "{case}: should fit all four UIDs without exp"
            );
            let entry = row(ids.iter().map(|id| uid(id, Expiry::Never)).collect());

            let value = build(case, &entry, UnixSeconds::new(1_767_225_600));
            let kept: Vec<_> = decode(&value)["eids"][0]["uids"]
                .as_array()
                .expect("should hold uids")
                .iter()
                .map(|uid| uid["id"].as_str().expect("should carry an id").to_owned())
                .collect();
            assert_eq!(
                kept,
                ids[..3],
                "{case}: should drop the UID that no longer fits once each UID carries exp"
            );
        }
        {
            let case = "many oversized UIDs";
            let big: Vec<KvUid> = (0..20)
                .map(|i| uid(&format!("{i:02}{}", "x".repeat(300)), Expiry::Never))
                .collect();
            let entry = row(big);

            let value = build(case, &entry, UnixSeconds::new(1000));
            let kept = decode(&value)["eids"][0]["uids"]
                .as_array()
                .expect("should hold uids")
                .len();
            assert!(
                kept > 0 && kept < 20,
                "{case}: should keep a prefix that fits"
            );
        }
        {
            let case = "multiple EIDs";
            let mut entry = row(vec![uid("one", Expiry::Never), uid("two", Expiry::Never)]);
            let record = KvPartnerId::from_eids(
                vec![
                    KvEid::new(EidFields::default(), vec![uid("a", Expiry::Never)]),
                    KvEid::new(EidFields::default(), vec![uid("b", Expiry::Never)]),
                ],
                UnixSeconds::new(0),
            )
            .expect("should build record");
            entry.ids.insert("ids.example.com".to_owned(), record);

            let value = build(case, &entry, UnixSeconds::new(1000));
            assert_eq!(
                decode(&value),
                json!({ "v": 1, "eids": [
                { "source": "ids.example.com", "uids": [{ "id": "a", "atype": 1, "exp": 2_592_000 }] },
                { "source": "ids.example.com", "uids": [{ "id": "b", "atype": 1, "exp": 2_592_000 }] }
            ] }),
                "{case}: should join EIDs into valid JSON"
            );
        }

        // Three fixed UIDs fill most of the budget; growing the last UID one
        // byte at a time crosses the cap at every possible offset.
        for tail in 1..400 {
            let mut uids: Vec<KvUid> = (0..3)
                .map(|i| uid(&format!("{i}{}", "x".repeat(800)), Expiry::Never))
                .collect();
            uids.push(uid(&"y".repeat(tail), Expiry::Never));
            let entry = row(uids);

            let case = format!("tail {tail}");
            let value = build(&case, &entry, UnixSeconds::new(1000));
            let kept = decode(&value)["eids"][0]["uids"]
                .as_array()
                .expect("should hold uids")
                .len();
            assert!(kept >= 3, "should keep the fixed UIDs with tail {tail}");
        }
    }

    fn owned_uid(id: &str, owner: &str) -> KvUid {
        KvUid::new(
            UidValue::try_from(id).expect("should build"),
            AgentType::try_from(1).expect("should build"),
            None,
            Some(ProviderId::new(owner)),
            Expiry::Never,
        )
    }

    fn mirrored_ids(cookie: &MirrorCookie) -> Vec<String> {
        let MirrorCookie::Set(value) = cookie else {
            panic!("should set the mirror");
        };
        decode(value)["eids"]
            .as_array()
            .expect("should hold EIDs")
            .iter()
            .flat_map(|eid| eid["uids"].as_array().expect("should hold UIDs").clone())
            .map(|uid| uid["id"].as_str().expect("should hold an id").to_owned())
            .collect()
    }

    #[test]
    fn withholds_a_removed_owners_uid_from_an_unpruned_row() {
        // Arrange: provider `old` was renamed to `new`, and the row still
        // holds `old`'s UID because no write has pruned it yet.
        let mut ec = crate::test_support::tests::create_test_settings().ec;
        ec.partners = vec![
            serde_json::from_value(json!({
                "name": "ids", "source_domain": "ids.example.com",
                "bidstream_enabled": true, "mirror_enabled": true
            }))
            .expect("should build partner"),
        ];
        ec.identity_providers = vec![
            serde_json::from_value(json!({
                "id": "new", "kind": "k", "sources": ["ids.example.com"]
            }))
            .expect("should parse provider"),
        ];
        let registry = PartnerRegistry::from_ec_with_kinds(&ec, |kind| kind == "k")
            .expect("should build registry");
        let entry = row(vec![
            owned_uid("from-new", "new"),
            owned_uid("from-old", "old"),
        ]);

        // Act
        let mirror = build_mirror(
            Some(&entry),
            &context(granting()),
            &registry,
            UnixSeconds::new(1000),
        );

        // Assert
        assert_eq!(
            mirrored_ids(&mirror),
            vec!["from-new".to_owned()],
            "should mirror only the UID whose owner is still configured"
        );
    }

    #[test]
    fn withholds_a_sharedid_alias_owners_uid_without_its_vendor_consent() {
        // Arrange: `a` owns `pubcid.org` with no vendor, and disabled `b`
        // (vendor 42) claims the `sharedid.org` alias. `b`'s UID stored under
        // `pubcid.org` passes that partner's own vendor gates, so only its
        // owner's vendor can withhold it.
        let mut ec = crate::test_support::tests::create_test_settings().ec;
        ec.partners = ["pubcid.org", "sharedid.org"]
            .map(|source| {
                serde_json::from_value(json!({
                    "name": source, "source_domain": source,
                    "bidstream_enabled": true, "mirror_enabled": true
                }))
                .expect("should build partner")
            })
            .to_vec();
        ec.identity_providers = vec![
            serde_json::from_value(json!({
                "id": "a", "kind": "k", "sources": ["pubcid.org"]
            }))
            .expect("should parse enabled provider"),
            serde_json::from_value(json!({
                "id": "b", "kind": "k", "enabled": false,
                "tcf_vendor_id": 42, "sources": ["sharedid.org"]
            }))
            .expect("should parse disabled provider"),
        ];
        let registry = PartnerRegistry::from_ec_with_kinds(&ec, |kind| kind == "k")
            .expect("should build registry");
        let mut entry = row(vec![owned_uid("from-a", "a"), owned_uid("from-b", "b")]);
        let record = entry
            .ids
            .remove("ids.example.com")
            .expect("should hold the fixture UIDs");
        entry.ids.insert("pubcid.org".to_owned(), record);
        let now = UnixSeconds::new(1000);

        // Act
        let denied = build_mirror(
            Some(&entry),
            &context(consent_granting_vendors(Vec::new())),
            &registry,
            now,
        );
        let granted = build_mirror(
            Some(&entry),
            &context(consent_granting_vendors(vec![42])),
            &registry,
            now,
        );

        // Assert
        assert_eq!(
            mirrored_ids(&denied),
            vec!["from-a".to_owned()],
            "should withhold the alias owner's UID while its vendor lacks consent"
        );
        assert_eq!(
            mirrored_ids(&granted),
            vec!["from-a".to_owned(), "from-b".to_owned()],
            "should mirror the alias owner's UID once its vendor has consent"
        );
    }

    #[test]
    fn withholds_a_uid_pulled_under_the_other_sharedid_alias_without_its_pullers_vendor() {
        // Arrange: `sharedid.org` (vendor 9998) pulled `pulled`, which sits
        // under `pubcid.org` (vendor 9999) beside `a`'s UID; `a` sets no
        // vendor.
        let mut ec = crate::test_support::tests::create_test_settings().ec;
        ec.partners = vec![
            serde_json::from_value(json!({
                "name": "sharedid.org", "source_domain": "sharedid.org",
                "bidstream_enabled": true, "mirror_enabled": true, "tcf_vendor_id": 9998,
                "pull_sync_url": "https://sync.example.com/pull",
                "pull_sync_allowed_domains": ["sync.example.com"],
                "ts_pull_token": "example-pull-token-32-bytes-minimum"
            }))
            .expect("should build the pulling partner"),
            serde_json::from_value(json!({
                "name": "pubcid.org", "source_domain": "pubcid.org",
                "bidstream_enabled": true, "mirror_enabled": true, "tcf_vendor_id": 9999
            }))
            .expect("should build the alias partner"),
        ];
        ec.identity_providers = vec![
            serde_json::from_value(json!({
                "id": "a", "kind": "k", "sources": ["pubcid.org"]
            }))
            .expect("should parse enabled provider"),
        ];
        let registry = PartnerRegistry::from_ec_with_kinds(&ec, |kind| kind == "k")
            .expect("should build registry");
        let mut entry = row(vec![
            owned_uid("from-a", "a"),
            owned_uid("pulled", &pull_sync_provider_id("sharedid.org")),
        ]);
        let record = entry
            .ids
            .remove("ids.example.com")
            .expect("should hold the fixture UIDs");
        entry.ids.insert("pubcid.org".to_owned(), record);
        let now = UnixSeconds::new(1000);

        // Act
        let denied = build_mirror(
            Some(&entry),
            &context(consent_granting_vendors(vec![9999])),
            &registry,
            now,
        );
        let granted = build_mirror(
            Some(&entry),
            &context(consent_granting_vendors(vec![9998, 9999])),
            &registry,
            now,
        );

        // Assert
        assert_eq!(
            mirrored_ids(&denied),
            vec!["from-a".to_owned()],
            "should withhold the pulled UID while the pulling partner's vendor lacks consent"
        );
        assert_eq!(
            mirrored_ids(&granted),
            vec!["from-a".to_owned(), "pulled".to_owned()],
            "should mirror the pulled UID once both vendors have consent"
        );
    }
}
