//! Plans a navigation's single row change.
//!
//! Combines browser ingest (fill missing) and validated provider results
//! (replace the provider's sources, or remove them on an opt-out), prunes expired UIDs and enforces
//! [`MAX_ENTRY_BYTES`]. Pure: no I/O.
//!
//! Browser ingest skips provider-owned sources entirely (spec §8.4), so a
//! source the provider cleared on an opt-out is never refilled from the
//! browser's `ts-eids` cookie.

use std::collections::btree_map;

use super::EcKvSnapshot;
use super::coordinator::results::{LookupResults, LookupStatus, OptOutMemory, SkipReason};
use super::coordinator::stored_outlives_incoming;
use super::eid_types::{SourceDomain, UnixSeconds};
use super::kv::PartnerIdUpdate;
use super::kv_types::{KvEntry, KvPartnerId, MAX_ENTRY_BYTES};
use super::page_load::{Generation, RowChange};
use super::registry::PartnerRegistry;
use super::sharedid::refile_legacy_sharedid;

/// Inputs to [`plan_write`].
#[derive(Debug, Clone, Copy)]
pub struct WritePlanInput<'a> {
    /// Active EC ID.
    pub ec_id: &'a str,
    /// Row snapshot read for this request.
    pub snapshot: &'a EcKvSnapshot,
    /// The new row when this navigation creates one (new EC or recovery).
    pub new_entry: Option<&'a KvEntry>,
    /// Browser updates from `ts-eids` and the `SharedID` cookie, already reduced by the
    /// ingest rules and consent-gated.
    pub browser_ingest: &'a [PartnerIdUpdate],
    /// Validated provider results.
    pub lookups: &'a LookupResults,
    /// Partner registry, for provider ownership.
    pub registry: &'a PartnerRegistry,
    /// Request time.
    pub now: UnixSeconds,
    /// The request's consent strings, to store on an existing row whose
    /// strings differ. `None` leaves the stored consent untouched.
    pub consent_refresh: Option<ConsentRefresh<'a>>,
}

/// Consent strings a navigation carries, stored with an existing row so
/// batch sync reads the reader's current consent.
///
/// Built only from a request that carries at least one string: a request
/// without consent cookies never clears what the row stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConsentRefresh<'a> {
    /// Raw TC string, if the request carries one.
    pub tcf: Option<&'a str>,
    /// Raw GPP string, if the request carries one.
    pub gpp: Option<&'a str>,
    /// The CMP's applicable GPP sections (`__gpp_sid`), kept only with `gpp`.
    pub gpp_sid: Option<&'a [i32]>,
}

impl<'a> ConsentRefresh<'a> {
    /// The refresh for a request's consent strings, or `None` when it carries
    /// neither TC nor GPP string.
    ///
    /// `gpp_sid` is the request's applicable GPP section list; it is stored
    /// only alongside a GPP string, which it qualifies.
    #[must_use]
    pub fn from_request(
        tcf: Option<&'a str>,
        gpp: Option<&'a str>,
        gpp_sid: Option<&'a [i32]>,
    ) -> Option<Self> {
        (tcf.is_some() || gpp.is_some()).then_some(Self {
            tcf,
            gpp,
            gpp_sid: gpp.and(gpp_sid),
        })
    }
}

/// Plans the navigation's single row change.
///
/// Returns `None` when nothing would change, when the row is a tombstone, or
/// when an update has no generation to guard it.
#[must_use]
pub fn plan_write(input: &WritePlanInput<'_>) -> Option<RowChange> {
    let (base, expected) = match input.new_entry {
        Some(entry) => (entry.clone(), None),
        None => {
            let entry = input.snapshot.entry_for(input.ec_id)?;
            if !entry.consent.ok {
                return None;
            }
            let Some(expected) = Generation::of(input.snapshot, input.ec_id) else {
                log::info!(
                    "EC write planner: skipping update for '{}' (no_generation)",
                    super::log_id(input.ec_id)
                );
                return None;
            };
            (entry.clone(), Some(expected))
        }
    };

    // Prune first so an expired record frees its slot for browser ingest.
    // Pruning alone never triggers a write; it rides along with a real change.
    let mut entry = base;
    prune_for_write(&mut entry, input.now);
    // Re-filing a legacy `SharedID` rides along with a real change too.
    refile_legacy_sharedid(&mut entry, input.registry);
    let pruned = entry.clone();

    let for_ec = input.lookups.is_for(input.ec_id);
    // A row withdrawn and granted consent again since dispatch carries a new
    // revival marker. IDs return only after that new grant (D9, §5.7), so
    // results dispatched under the earlier consent, an opt-out included, are
    // never written to it.
    let same_grant = input.lookups.dispatched_against(entry.consent.revival);
    let ingested = apply_browser_ingest(&mut entry, input.browser_ingest, input.registry);
    let written = if for_ec && same_grant {
        apply_lookups(&mut entry, input.lookups, input.now)
    } else {
        if !input.lookups.is_empty() {
            if for_ec {
                log::info!(
                    "EC write planner: discarding lookups dispatched before '{}' was withdrawn and revived",
                    super::log_id(input.ec_id)
                );
            } else {
                log::info!(
                    "EC write planner: discarding lookups made for another EC ID than '{}'",
                    super::log_id(input.ec_id)
                );
            }
        }
        Vec::new()
    };
    let had_change = entry != pruned;
    enforce_size_cap(&mut entry, &pruned, &written, &ingested);
    // The cap may trim the only real change away; trimming alone never writes.
    let changed = had_change && entry != pruned;
    // On an update without a real change the cap's trimming must not be
    // written either, so a refresh alone starts from the pruned row; a row
    // still over the cap then keeps its strings. A new row is always
    // written, trimmed to fit.
    if expected.is_some() && !changed {
        entry = pruned;
    }
    // A new row already stores this request's consent. The refresh comes
    // after the cap, so longer consent strings never cost a UID.
    let consent_refreshed = expected.is_some()
        && input
            .consent_refresh
            .is_some_and(|refresh| refresh_consent(&mut entry, refresh));

    match expected {
        None => Some(RowChange::Create(entry)),
        Some(_) if !changed && !consent_refreshed => None,
        Some(expected) => Some(RowChange::Update { entry, expected }),
    }
}

/// Stores the request's consent strings when they differ from the row's.
///
/// Both strings, and the GPP section list, are replaced, so a reader who
/// moved from a TC string to GPP does not keep the stale one, which batch
/// sync would read first. The row
/// keeps its strings when the new ones would push it past
/// [`MAX_ENTRY_BYTES`]. `consent.updated` is left alone: it records when
/// the row's `ok` state last changed, which withdrawal handling relies on.
///
/// Returns whether the strings changed.
fn refresh_consent(entry: &mut KvEntry, refresh: ConsentRefresh<'_>) -> bool {
    if entry.consent.tcf.as_deref() == refresh.tcf
        && entry.consent.gpp.as_deref() == refresh.gpp
        && entry.consent.gpp_sid.as_deref() == refresh.gpp_sid
    {
        return false;
    }
    let previous = (
        entry.consent.tcf.take(),
        entry.consent.gpp.take(),
        entry.consent.gpp_sid.take(),
    );
    entry.consent.tcf = refresh.tcf.map(ToOwned::to_owned);
    entry.consent.gpp = refresh.gpp.map(ToOwned::to_owned);
    entry.consent.gpp_sid = refresh.gpp_sid.map(<[i32]>::to_vec);
    if serialized_len(entry) > MAX_ENTRY_BYTES {
        (entry.consent.tcf, entry.consent.gpp, entry.consent.gpp_sid) = previous;
        log::info!("EC write planner: keeping stored consent, the refreshed row would not fit");
        return false;
    }
    true
}

/// Prunes `entry` as the planner does before applying a navigation's
/// changes: drops expired UIDs and opt-outs, then records left empty.
pub(crate) fn prune_for_write(entry: &mut KvEntry, now: UnixSeconds) {
    for record in entry.ids.values_mut() {
        record.prune_expired(now);
    }
    entry.prune_opt_outs(now);
    entry.ids.retain(|_, record| !record.uid.is_empty());
}

/// Fills missing sources from the browser, skipping sources an enabled
/// configured provider owns. A source owned only by its partner's pull sync
/// is still filled, as it was before pull sync became a provider.
///
/// Returns the sources it inserted, in insertion order.
fn apply_browser_ingest(
    entry: &mut KvEntry,
    updates: &[PartnerIdUpdate],
    registry: &PartnerRegistry,
) -> Vec<String> {
    let mut ingested = Vec::new();
    for update in updates {
        if registry.is_provider_owned(&update.partner_id) {
            log::trace!(
                "EC write planner: skipping browser UID for provider-owned source '{}'",
                update.partner_id
            );
            continue;
        }
        if let btree_map::Entry::Vacant(slot) = entry.ids.entry(update.partner_id.clone()) {
            slot.insert(KvPartnerId::single(update.uid.clone()));
            ingested.push(update.partner_id.clone());
        }
    }
    ingested
}

fn apply_lookups(
    entry: &mut KvEntry,
    lookups: &LookupResults,
    now: UnixSeconds,
) -> Vec<SourceDomain> {
    let mut written = Vec::new();
    for lookup in lookups.iter() {
        let opted_out = entry.opted_out(&lookup.provider, now);
        let remembered_skip = lookup.status == LookupStatus::Skipped(SkipReason::OptedOut);
        // A skip because of a remembered opt-out that lapsed since dispatch
        // is stale: the provider was not asked, so it must not renew the
        // opt-out or clear sources a newer lookup may have written.
        if remembered_skip && !opted_out {
            log::info!(
                "EC write planner: discarding skip on lapsed opt-out of provider '{}'",
                lookup.provider
            );
            continue;
        }
        // A newer request may have recorded this provider's opt-out after
        // the lookup was dispatched; never restore its UIDs over it, unless
        // the vendor's cookies showed the visitor opted back in.
        if opted_out
            && !remembered_skip
            && lookup.status != LookupStatus::OptedOut
            && lookup.opt_out != OptOutMemory::Forget
        {
            log::info!(
                "EC write planner: discarding results of opted-out provider '{}'",
                lookup.provider
            );
            continue;
        }
        // An opt-out recorded after the lookup was dispatched supersedes its
        // results: one that removed sources leaves a new revocation, and one
        // a vendor's server reported leaves a remembered opt-out with an end
        // time the dispatch did not see. Only an opt-out the dispatch saw is
        // one an opt-back-in may forget. An opt-out of its own still applies.
        let revoked_since = entry
            .revocations
            .get(&lookup.provider)
            .is_some_and(|at| Some(*at) != lookups.revocation_at_dispatch(&lookup.provider));
        let remembered_since = opted_out
            && entry.opt_outs.get(&lookup.provider).copied()
                != lookups.opt_out_at_dispatch(&lookup.provider);
        let superseded = revoked_since || remembered_since;
        if superseded && !remembered_skip && lookup.status != LookupStatus::OptedOut {
            log::info!(
                "EC write planner: discarding results of provider '{}' superseded by a newer opt-out",
                lookup.provider
            );
            continue;
        }
        if lookup.opt_out == OptOutMemory::Forget {
            entry.forget_opt_out(&lookup.provider);
        }
        let keeps_fresher = lookups.keeps_fresher_stored_uids(&lookup.provider);
        for (source, eids) in &lookup.entries {
            // A request that ran since dispatch may have stored a UID that
            // outlives the result's, so the row being written decides, not
            // the one dispatch read.
            if keeps_fresher && stored_outlives_incoming(Some(entry), source, eids, now) {
                log::debug!(
                    "EC write planner: keeping the fresher stored UID of '{source}' over the result of provider '{}'",
                    lookup.provider
                );
                continue;
            }
            if let Some(record) = KvPartnerId::from_eids(eids.clone(), now) {
                entry.ids.insert(source.as_str().to_owned(), record);
                written.push(source.clone());
            }
        }
        // Only an opt-out the vendor's server reported in this navigation
        // starts the memory period; a remembered one keeps its end time unless
        // this report knows a UID it did not, and a cookie opt-out is re-read
        // on every navigation instead.
        if lookup.opt_out == OptOutMemory::Remember {
            entry.remember_opt_out(&lookup.provider, now, lookups.known_uids(&lookup.provider));
        }
        let mut removed = false;
        for source in &lookup.cleared {
            if entry.ids.remove(source.as_str()).is_some() {
                removed = true;
                log::info!(
                    "EC write planner: removing '{source}' after provider '{}' opt-out",
                    lookup.provider
                );
            }
        }
        // Only an opt-out that changes the row records a revocation, so it
        // never adds a write of its own.
        if removed && lookup.status == LookupStatus::OptedOut {
            entry.record_revocation(&lookup.provider, now);
        }
    }
    written
}

/// Serialized bytes of `entry`, or `usize::MAX` when it cannot serialize.
pub(crate) fn serialized_len(entry: &KvEntry) -> usize {
    serde_json::to_vec(entry).map_or(usize::MAX, |bytes| bytes.len())
}

/// Serialized bytes one `ids` member adds to the row: its record, its
/// escaped key, the colon and a separating comma.
pub(crate) fn member_len(source: &str, record: &KvPartnerId) -> usize {
    let key = serde_json::to_vec(source).map_or(usize::MAX, |bytes| bytes.len());
    let value = serde_json::to_vec(record).map_or(usize::MAX, |bytes| bytes.len());
    key.saturating_add(value).saturating_add(2)
}

/// Shrinks `entry` until it serializes within [`MAX_ENTRY_BYTES`].
///
/// `base` is the stored row before this navigation's changes. A row that was
/// already over the cap (written before the cap existed) loses its largest
/// stored records first, so the change that triggered the write still lands.
/// This navigation's provider UIDs then compete with the stored row only, and
/// its browser UIDs, which the browser offers again, make way for them. A
/// provider refresh that no longer fits keeps the record it would replace
/// when that record fits.
///
/// # Performance
///
/// Tracks the row size by the bytes each drop removes and serializes the
/// whole row again only when that estimate reaches the cap, so the cost is
/// linear in the number of dropped UIDs and records.
fn enforce_size_cap(
    entry: &mut KvEntry,
    base: &KvEntry,
    written: &[SourceDomain],
    ingested: &[String],
) {
    let mut size = serialized_len(entry);
    if size <= MAX_ENTRY_BYTES {
        return;
    }
    if serialized_len(base) > MAX_ENTRY_BYTES {
        drop_largest_records(entry, &mut size, |source| {
            !written.iter().any(|written| written.as_str() == source)
                && !ingested.iter().any(|ingested| ingested == source)
        });
    }
    let browser_len: usize = ingested
        .iter()
        .filter_map(|source| {
            entry
                .ids
                .get(source)
                .map(|record| member_len(source, record))
        })
        .sum();
    // Drop this navigation's provider UIDs that do not fit, newest source
    // last-in first.
    for source in written.iter().rev() {
        if size.saturating_sub(browser_len) <= MAX_ENTRY_BYTES {
            break;
        }
        drop_provider_uids(entry, &mut size, base, source.as_str(), browser_len);
    }
    // Then this navigation's browser UIDs, newest first: the browser offers
    // them again, while a stored record would be lost.
    for source in ingested.iter().rev() {
        if size <= MAX_ENTRY_BYTES {
            break;
        }
        if let Some(record) = entry.ids.remove(source) {
            log::info!(
                "EC write planner: dropping browser UID for '{source}' to fit the row size cap"
            );
            size = size.saturating_sub(member_len(source, &record));
            if size <= MAX_ENTRY_BYTES {
                size = serialized_len(entry);
            }
        }
    }
    if size > MAX_ENTRY_BYTES {
        drop_largest_records(entry, &mut size, |_| true);
        if size > MAX_ENTRY_BYTES {
            log::warn!("EC write planner: row exceeds size cap with no partner IDs left to drop");
        }
    }
}

/// Drops `source`'s provider UIDs, last first, until the row without this
/// navigation's browser UIDs (`browser_len`) fits [`MAX_ENTRY_BYTES`].
///
/// When every UID is dropped, the record `base` stored for `source` is put
/// back if it fits, so a refresh that no longer fits never deletes it.
fn drop_provider_uids(
    entry: &mut KvEntry,
    size: &mut usize,
    base: &KvEntry,
    source: &str,
    browser_len: usize,
) {
    let Some(record) = entry
        .ids
        .get_mut(source)
        .filter(|record| record.is_provider_written())
    else {
        return;
    };
    while size.saturating_sub(browser_len) > MAX_ENTRY_BYTES && !record.uid.is_empty() {
        let before = member_len(source, record);
        record.drop_last_uid();
        if record.uid.is_empty() {
            break;
        }
        *size = size.saturating_sub(before.saturating_sub(member_len(source, record)));
        if size.saturating_sub(browser_len) <= MAX_ENTRY_BYTES {
            *size = serialized_len(entry);
            return;
        }
    }
    if !record.uid.is_empty() {
        return;
    }
    entry.ids.remove(source);
    *size = serialized_len(entry);
    if let Some(previous) = base.ids.get(source) {
        let restored = size.saturating_add(member_len(source, previous));
        if restored.saturating_sub(browser_len) <= MAX_ENTRY_BYTES {
            log::info!(
                "EC write planner: keeping the stored record for '{source}' as its refresh does not fit the row size cap"
            );
            entry.ids.insert(source.to_owned(), previous.clone());
            *size = serialized_len(entry);
        }
    }
}

/// Drops whole records that `droppable` accepts, largest first, until `entry`
/// fits [`MAX_ENTRY_BYTES`] or none is left.
fn drop_largest_records(entry: &mut KvEntry, size: &mut usize, droppable: impl Fn(&str) -> bool) {
    let mut by_size: Vec<(usize, String)> = entry
        .ids
        .iter()
        .filter(|(source, _)| droppable(source))
        .map(|(source, record)| (member_len(source, record), source.clone()))
        .collect();
    // A stable ascending sort pops the last of equally large records first.
    by_size.sort_by_key(|(len, _)| *len);
    while *size > MAX_ENTRY_BYTES {
        let Some((len, largest)) = by_size.pop() else {
            return;
        };
        log::warn!("EC write planner: dropping '{largest}' to fit the row size cap");
        entry.ids.remove(&largest);
        *size = size.saturating_sub(len);
        if *size <= MAX_ENTRY_BYTES {
            *size = serialized_len(entry);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ec::coordinator::results::{DropCounts, LookupStatus, ProviderLookup, SkipReason};
    use crate::ec::eid_types::{AgentType, EidFields, Expiry, ProviderId, SourceDomain, UidValue};
    use crate::ec::kv::KvIdentityGraph;
    use crate::ec::kv_types::{
        KvEid, KvPartnerId, KvUid, OPT_OUT_MEMORY_SECONDS, REVOCATION_MEMORY_SECONDS,
    };
    use crate::settings::EcPartner;

    const EC_ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.ABC123";

    fn partner(source: &str) -> EcPartner {
        serde_json::from_value(serde_json::json!({ "name": source, "source_domain": source, "bidstream_enabled": true }))
            .expect("should build partner")
    }

    fn registry(owned: &[&str]) -> PartnerRegistry {
        let mut registry = PartnerRegistry::from_config(&[
            partner("browser.example.com"),
            partner("ids.example.com"),
        ])
        .expect("should build registry");
        for source in owned {
            assert!(
                registry.mark_provider_owned(
                    source,
                    crate::ec::eid_types::ProviderId::new("example-provider"),
                    None
                ),
                "should mark {source}"
            );
        }
        registry
    }

    fn live_entry() -> KvEntry {
        let mut entry = KvEntry::tombstone(1000);
        entry.consent.ok = true;
        entry
    }

    async fn present(entry: &KvEntry) -> EcKvSnapshot {
        let graph = KvIdentityGraph::in_memory("plan");
        graph.create(EC_ID, entry).await.expect("should seed row");
        graph.load_snapshot(EC_ID).await
    }

    fn found(source: &str, ids: &[&str]) -> LookupResults {
        let uids = ids
            .iter()
            .map(|id| {
                KvUid::new(
                    UidValue::try_from(*id).expect("should build uid"),
                    AgentType::try_from(1).expect("should build atype"),
                    None,
                    Some(ProviderId::new("example-provider")),
                    Expiry::Never,
                )
            })
            .collect();
        LookupResults::new(
            EC_ID,
            vec![ProviderLookup {
                provider: ProviderId::new("example-provider"),
                status: LookupStatus::Found {
                    kept: 1,
                    dropped: DropCounts::default(),
                },
                entries: vec![(
                    SourceDomain::try_from(source).expect("should build source"),
                    vec![KvEid::new(EidFields::default(), uids)],
                )],
                cleared: Vec::new(),
                opt_out: OptOutMemory::Unchanged,
            }],
        )
    }

    fn input<'a>(
        snapshot: &'a EcKvSnapshot,
        new_entry: Option<&'a KvEntry>,
        ingest: &'a [PartnerIdUpdate],
        lookups: &'a LookupResults,
        registry: &'a PartnerRegistry,
    ) -> WritePlanInput<'a> {
        WritePlanInput {
            ec_id: EC_ID,
            snapshot,
            new_entry,
            browser_ingest: ingest,
            lookups,
            registry,
            now: UnixSeconds::new(2000),
            consent_refresh: None,
        }
    }

    #[test]
    fn new_ec_creates_row_with_ingest_and_lookups() {
        let registry = registry(&["ids.example.com"]);
        let snapshot = EcKvSnapshot::Missing {
            ec_id: EC_ID.to_owned(),
        };
        let new_entry = live_entry();
        let ingest = [
            PartnerIdUpdate::new("browser.example.com", "b-1"),
            PartnerIdUpdate::new("ids.example.com", "client"),
        ];
        let lookups = found("ids.example.com", &["p-1"]);

        let change = plan_write(&input(
            &snapshot,
            Some(&new_entry),
            &ingest,
            &lookups,
            &registry,
        ))
        .expect("should plan create");

        let RowChange::Create(entry) = change else {
            panic!("should create a new row")
        };
        assert_eq!(
            entry.ids["browser.example.com"].uid, "b-1",
            "should ingest browser uid"
        );
        assert_eq!(
            entry.ids["ids.example.com"].uid, "p-1",
            "should store provider uid, not client uid"
        );
    }

    #[test]
    fn lookups_for_another_ec_id_are_discarded() {
        let registry = registry(&["ids.example.com"]);
        let snapshot = EcKvSnapshot::Missing {
            ec_id: EC_ID.to_owned(),
        };
        let new_entry = live_entry();
        let lookups_for_old = LookupResults::new(
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb.OLD123",
            found("ids.example.com", &["p-1"]).iter().cloned().collect(),
        );

        let change = plan_write(&input(
            &snapshot,
            Some(&new_entry),
            &[],
            &lookups_for_old,
            &registry,
        ))
        .expect("should plan create");

        let RowChange::Create(entry) = change else {
            panic!("should create a new row")
        };
        assert!(
            !entry.ids.contains_key("ids.example.com"),
            "should not attribute the old EC ID's lookups to the new row"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unchanged_returning_row_plans_no_write() {
        let registry = registry(&[]);
        let mut entry = live_entry();
        entry
            .ids
            .insert("browser.example.com".to_owned(), KvPartnerId::single("b-1"));
        let snapshot = present(&entry).await;
        let ingest = [PartnerIdUpdate::new("browser.example.com", "b-2")];
        let lookups = LookupResults::default();

        assert!(
            plan_write(&input(&snapshot, None, &ingest, &lookups, &registry)).is_none(),
            "should not overwrite an existing browser uid"
        );
    }

    fn sharedid_registry() -> PartnerRegistry {
        PartnerRegistry::from_config(&[
            partner("browser.example.com"),
            partner("pubcid.org"),
            partner("sharedid.org"),
        ])
        .expect("should build registry")
    }

    #[tokio::test(flavor = "current_thread")]
    async fn refiles_stored_sharedid_only_with_a_real_update() {
        let registry = sharedid_registry();
        for (case, stored, ingest, writes) in [
            (
                "real change",
                "shared-1",
                vec![PartnerIdUpdate::new("browser.example.com", "b-1")],
                true,
            ),
            ("refiling alone", "shared-1", vec![], false),
            (
                "different carried value",
                "stored",
                vec![
                    PartnerIdUpdate::new("pubcid.org", "cookie"),
                    PartnerIdUpdate::new("browser.example.com", "b-1"),
                ],
                true,
            ),
        ] {
            let mut entry = live_entry();
            entry
                .ids
                .insert("sharedid.org".to_owned(), KvPartnerId::single(stored));
            let snapshot = present(&entry).await;
            let lookups = LookupResults::default();

            let change = plan_write(&input(&snapshot, None, &ingest, &lookups, &registry));

            if writes {
                let Some(RowChange::Update { entry, .. }) = change else {
                    panic!("{case}: should update returning row");
                };
                assert!(
                    !entry.ids.contains_key("sharedid.org"),
                    "{case}: should drop legacy source"
                );
                assert_eq!(
                    entry.ids["pubcid.org"].uid, stored,
                    "{case}: should refile and preserve stored value"
                );
            } else {
                assert!(change.is_none(), "{case}: should wait for a real change");
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn lookup_replaces_provider_source_with_cas_update() {
        let registry = registry(&["ids.example.com"]);
        let mut entry = live_entry();
        entry
            .ids
            .insert("ids.example.com".to_owned(), KvPartnerId::single("legacy"));
        let snapshot = present(&entry).await;
        let lookups = found("ids.example.com", &["p-1", "p-2"]);

        let change = plan_write(&input(&snapshot, None, &[], &lookups, &registry))
            .expect("should plan update");

        let RowChange::Update { entry, .. } = change else {
            panic!("should update existing row")
        };
        assert_eq!(
            entry.ids["ids.example.com"].eids()[0].uids().len(),
            2,
            "should keep both provider uids"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn write_plan_requires_live_row_with_generation() {
        let registry = registry(&[]);
        for (case, snapshot, ingest, lookups) in [
            (
                "withdrawn row",
                present(&KvEntry::tombstone(1000)).await,
                vec![],
                found("ids.example.com", &["p-1"]),
            ),
            (
                "generation unavailable",
                EcKvSnapshot::Present {
                    ec_id: EC_ID.to_owned(),
                    entry: Box::new(live_entry()),
                    generation: None,
                },
                vec![PartnerIdUpdate::new("browser.example.com", "b-1")],
                LookupResults::default(),
            ),
        ] {
            assert!(
                plan_write(&input(&snapshot, None, &ingest, &lookups, &registry)).is_none(),
                "{case}: should not plan a write"
            );
        }
    }

    fn entry_with_consent(tcf: Option<&str>, gpp: Option<&str>) -> KvEntry {
        let mut entry = live_entry();
        entry.consent.tcf = tcf.map(ToOwned::to_owned);
        entry.consent.gpp = gpp.map(ToOwned::to_owned);
        entry
    }

    fn plan_with_refresh(
        snapshot: &EcKvSnapshot,
        registry: &PartnerRegistry,
        refresh: Option<ConsentRefresh<'_>>,
    ) -> Option<RowChange> {
        let lookups = LookupResults::default();
        plan_write(&WritePlanInput {
            consent_refresh: refresh,
            ..input(snapshot, None, &[], &lookups, registry)
        })
    }

    fn updated_entry(change: Option<RowChange>) -> KvEntry {
        match change {
            Some(RowChange::Update { entry, .. }) => entry,
            other => panic!("should plan an update, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn changed_request_consent_refreshes_the_stored_strings() {
        // Arrange
        let registry = registry(&[]);
        let snapshot = present(&entry_with_consent(Some("old-tc"), None)).await;

        // Act
        let entry = updated_entry(plan_with_refresh(
            &snapshot,
            &registry,
            ConsentRefresh::from_request(Some("new-tc"), None, None),
        ));

        // Assert
        assert_eq!(
            entry.consent.tcf.as_deref(),
            Some("new-tc"),
            "should store the request's TC string"
        );
        assert_eq!(
            entry.consent.updated, 1000,
            "should leave the consent state timestamp alone"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_move_to_gpp_drops_the_stale_tc_string() {
        let registry = registry(&[]);
        let snapshot = present(&entry_with_consent(Some("old-tc"), None)).await;

        let entry = updated_entry(plan_with_refresh(
            &snapshot,
            &registry,
            ConsentRefresh::from_request(None, Some("new-gpp"), None),
        ));

        assert_eq!(
            (entry.consent.tcf.as_deref(), entry.consent.gpp.as_deref()),
            (None, Some("new-gpp")),
            "should store the request's pair so batch sync does not read the stale TC string"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_changed_gpp_section_list_refreshes_the_stored_consent() {
        // Arrange: same GPP string, but the CMP now declares only section 7.
        let registry = registry(&[]);
        let snapshot = present(&entry_with_consent(None, Some("same-gpp"))).await;

        // Act
        let entry = updated_entry(plan_with_refresh(
            &snapshot,
            &registry,
            ConsentRefresh::from_request(None, Some("same-gpp"), Some(&[7])),
        ));

        // Assert
        assert_eq!(
            entry.consent.gpp_sid.as_deref(),
            Some(&[7][..]),
            "should store the CMP's applicable sections with the GPP string"
        );
    }

    #[test]
    fn a_gpp_section_list_is_kept_only_with_a_gpp_string() {
        let refresh = ConsentRefresh::from_request(Some("tc"), None, Some(&[2]))
            .expect("should build a refresh from a TC string");

        assert_eq!(
            refresh.gpp_sid, None,
            "should not store a section list without the GPP string it qualifies"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unchanged_or_absent_request_consent_plans_no_write() {
        let registry = registry(&[]);
        let snapshot = present(&entry_with_consent(Some("same-tc"), Some("same-gpp"))).await;

        assert!(
            plan_with_refresh(
                &snapshot,
                &registry,
                ConsentRefresh::from_request(Some("same-tc"), Some("same-gpp"), None),
            )
            .is_none(),
            "should not write when the strings already match"
        );
        assert!(
            ConsentRefresh::from_request(None, None, None).is_none(),
            "should build no refresh from a request without consent strings"
        );
        assert!(
            plan_with_refresh(&snapshot, &registry, None).is_none(),
            "should leave the stored strings alone without a refresh"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_consent_refresh_alone_never_writes_a_trimmed_over_cap_row() {
        // Arrange: a legacy row already over the size cap, written before it.
        // The store refuses to write such a row now, so the snapshot of a
        // seeded row is grown past the cap in place.
        let registry = registry(&[]);
        let mut snapshot = present(&entry_with_consent(Some("old-tc"), None)).await;
        let EcKvSnapshot::Present { entry: base, .. } = &mut snapshot else {
            panic!("should hold the seeded row");
        };
        for index in 0..40 {
            base.ids.insert(
                format!("legacy{index}.example.com"),
                KvPartnerId::single("u".repeat(500)),
            );
        }
        assert!(
            serialized_len(base) > MAX_ENTRY_BYTES,
            "should start over the cap"
        );

        // Act
        let change = plan_with_refresh(
            &snapshot,
            &registry,
            ConsentRefresh::from_request(Some("new-tc"), None, None),
        );

        // Assert
        assert!(
            change.is_none(),
            "should neither write the cap's trimming nor the refresh alone"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_consent_refresh_never_writes_over_a_tombstone() {
        let registry = registry(&[]);
        let snapshot = present(&KvEntry::tombstone(1000)).await;

        assert!(
            plan_with_refresh(
                &snapshot,
                &registry,
                ConsentRefresh::from_request(Some("new-tc"), None, None),
            )
            .is_none(),
            "should never revive a withdrawn row"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_oversized_consent_refresh_keeps_the_old_strings_and_every_uid() {
        // Arrange: a row with a UID, and a GPP string too long to fit.
        let registry = registry(&[]);
        let mut base = entry_with_consent(Some("old-tc"), None);
        base.ids.insert(
            "browser.example.com".to_owned(),
            KvPartnerId::single("b-1".to_owned()),
        );
        let snapshot = present(&base).await;
        let huge = "g".repeat(MAX_ENTRY_BYTES);

        // Act
        let change = plan_with_refresh(
            &snapshot,
            &registry,
            ConsentRefresh::from_request(None, Some(&huge), None),
        );

        // Assert
        assert!(
            change.is_none(),
            "should not write a refresh that would not fit"
        );

        // A real change still lands, with the old strings and every UID.
        let ingest = [PartnerIdUpdate::new("ids.example.com", "i-1")];
        let lookups = LookupResults::default();
        let entry = updated_entry(plan_write(&WritePlanInput {
            consent_refresh: ConsentRefresh::from_request(None, Some(&huge), None),
            ..input(&snapshot, None, &ingest, &lookups, &registry)
        }));
        assert_eq!(
            entry.consent.tcf.as_deref(),
            Some("old-tc"),
            "should keep the stored strings"
        );
        assert!(
            entry.ids.contains_key("browser.example.com")
                && entry.ids.contains_key("ids.example.com"),
            "should keep every UID"
        );
    }

    #[test]
    fn new_row_keeps_only_uids_that_fit_the_byte_cap() {
        let snapshot = EcKvSnapshot::Missing {
            ec_id: EC_ID.to_owned(),
        };
        let big: Vec<_> = (0..40)
            .map(|i| format!("{i:03}{}", "x".repeat(500)))
            .collect();
        let ids: Vec<_> = big.iter().map(String::as_str).collect();
        for (case, provider_owned, entry, lookups) in [
            (
                "provider UIDs",
                true,
                live_entry(),
                found("ids.example.com", &ids),
            ),
            (
                "legacy records",
                false,
                over_cap_legacy_entry(),
                LookupResults::default(),
            ),
        ] {
            let registry = registry(if provider_owned {
                &["ids.example.com"]
            } else {
                &[]
            });
            let change = plan_write(&input(&snapshot, Some(&entry), &[], &lookups, &registry));

            let Some(RowChange::Create(entry)) = change else {
                panic!("{case}: should plan a new entry");
            };
            let size = serde_json::to_vec(&entry).expect("should serialize").len();
            assert!(
                size <= MAX_ENTRY_BYTES,
                "{case}: should fit row cap, got {size}"
            );
            assert!(
                !entry.ids.is_empty(),
                "{case}: should keep records that fit"
            );
            if provider_owned {
                let kept = entry.ids["ids.example.com"].eids()[0].uids();
                assert!(kept.len() < 40, "{case}: should drop some UIDs");
                assert_eq!(
                    kept[0].id().as_str(),
                    ids[0],
                    "{case}: should drop from end"
                );
            }
        }
    }

    fn ingest_owned() -> [PartnerIdUpdate; 1] {
        [PartnerIdUpdate::new("ids.example.com", "browser-id")]
    }

    fn failed_lookup(status: LookupStatus) -> LookupResults {
        lookup_with_memory(status, OptOutMemory::Unchanged)
    }

    fn lookup_with_memory(status: LookupStatus, opt_out: OptOutMemory) -> LookupResults {
        LookupResults::new(
            EC_ID,
            vec![ProviderLookup {
                provider: ProviderId::new("example-provider"),
                status,
                entries: Vec::new(),
                cleared: Vec::new(),
                opt_out,
            }],
        )
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_cookie_opt_out_is_not_remembered() {
        // Arrange
        let registry = registry(&["ids.example.com"]);
        let ingest: [PartnerIdUpdate; 0] = [];
        let mut lookups = failed_lookup(LookupStatus::OptedOut);
        let cleared = lookups.iter().next().expect("should hold a lookup").clone();
        lookups = LookupResults::new(
            EC_ID,
            vec![ProviderLookup {
                cleared: vec![SourceDomain::try_from("ids.example.com").expect("should parse")],
                ..cleared
            }],
        );

        // Act
        let change = plan_write(&input(
            &present(&provider_entry(&["p-1"])).await,
            None,
            &ingest,
            &lookups,
            &registry,
        ))
        .expect("should plan update");

        // Assert
        let RowChange::Update { entry, .. } = change else {
            panic!("should update existing row")
        };
        assert!(
            !entry.ids.contains_key("ids.example.com"),
            "should clear the opted-out source"
        );
        assert!(
            entry.opt_outs.is_empty(),
            "should not remember an opt-out read from cookies"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_opt_back_in_forgets_the_opt_out_and_stores_the_ids() {
        // Arrange
        let registry = registry(&["ids.example.com"]);
        let ingest: [PartnerIdUpdate; 0] = [];
        let provider = ProviderId::new("example-provider");
        let mut entry = live_entry();
        entry
            .opt_outs
            .insert(provider.clone(), 2000 + OPT_OUT_MEMORY_SECONDS);
        let found = found("ids.example.com", &["c-1"]);
        let lookup = found.iter().next().expect("should hold a lookup").clone();
        let lookups = LookupResults::new(
            EC_ID,
            vec![ProviderLookup {
                opt_out: OptOutMemory::Forget,
                ..lookup
            }],
        )
        .dispatched_with_opt_outs(entry.opt_outs.clone());

        // Act
        let change = plan_write(&input(
            &present(&entry).await,
            None,
            &ingest,
            &lookups,
            &registry,
        ))
        .expect("should plan update");

        // Assert
        let RowChange::Update { entry, .. } = change else {
            panic!("should update existing row")
        };
        assert!(
            !entry.opt_outs.contains_key(&provider),
            "should forget the remembered opt-out"
        );
        assert!(
            entry.ids.contains_key("ids.example.com"),
            "should store the cookie ID"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn opt_out_removes_the_provider_sources_and_blocks_browser_fallback() {
        // Arrange
        let registry = registry(&["ids.example.com"]);
        let snapshot = present(&provider_entry(&["p-1"])).await;
        let ingest = ingest_owned();
        let lookups = LookupResults::new(
            EC_ID,
            vec![ProviderLookup {
                provider: ProviderId::new("example-provider"),
                status: LookupStatus::OptedOut,
                entries: Vec::new(),
                cleared: vec![SourceDomain::try_from("ids.example.com").expect("should parse")],
                opt_out: OptOutMemory::Unchanged,
            }],
        );

        // Act
        let change = plan_write(&input(&snapshot, None, &ingest, &lookups, &registry))
            .expect("should plan update");

        // Assert
        let RowChange::Update { entry, .. } = change else {
            panic!("should update existing row")
        };
        assert!(
            !entry.ids.contains_key("ids.example.com"),
            "should remove the opted-out source without a browser fallback"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn opt_out_is_remembered_without_extending_it() {
        // Arrange
        let registry = registry(&["ids.example.com"]);
        let ingest: [PartnerIdUpdate; 0] = [];
        let provider = ProviderId::new("example-provider");
        let reported = lookup_with_memory(LookupStatus::OptedOut, OptOutMemory::Remember);
        let skipped = failed_lookup(LookupStatus::Skipped(SkipReason::OptedOut));

        // Act: the reported opt-out is remembered.
        let first = plan_write(&input(
            &present(&provider_entry(&["p-1"])).await,
            None,
            &ingest,
            &reported,
            &registry,
        ))
        .expect("should plan update");

        // Assert
        let RowChange::Update { entry, .. } = first else {
            panic!("should update existing row")
        };
        let until = entry.opt_outs[&provider];
        assert_eq!(
            until,
            2000 + OPT_OUT_MEMORY_SECONDS,
            "should remember the opt-out for the memory period"
        );

        // Act: a skip because of the remembered opt-out, or the provider
        // reporting it again, changes nothing.
        for lookups in [&skipped, &reported] {
            let again = plan_write(&input(
                &present(&entry).await,
                None,
                &ingest,
                lookups,
                &registry,
            ));

            // Assert
            assert!(again.is_none(), "should not extend a remembered opt-out");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn skip_on_an_opt_out_that_lapsed_since_dispatch_is_discarded() {
        // Arrange: the lookup was dispatched while the opt-out was
        // remembered; it lapsed at 1999, before this plan at 2000. A newer
        // lookup has since stored the provider's UID again.
        let registry = registry(&["ids.example.com"]);
        let ingest: [PartnerIdUpdate; 0] = [];
        let provider = ProviderId::new("example-provider");
        let mut entry = provider_entry(&["p-new"]);
        entry.opt_outs.insert(provider.clone(), 1999);
        let lookups = LookupResults::new(
            EC_ID,
            vec![ProviderLookup {
                provider,
                status: LookupStatus::Skipped(SkipReason::OptedOut),
                entries: Vec::new(),
                cleared: vec![SourceDomain::try_from("ids.example.com").expect("should parse")],
                opt_out: OptOutMemory::Unchanged,
            }],
        );

        // Act
        let change = plan_write(&input(
            &present(&entry).await,
            None,
            &ingest,
            &lookups,
            &registry,
        ));

        // Assert
        assert!(
            change.is_none(),
            "should neither renew the lapsed opt-out nor clear the provider's UID"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reported_opt_out_after_a_lapsed_one_is_remembered_again() {
        // Arrange
        let registry = registry(&["ids.example.com"]);
        let ingest: [PartnerIdUpdate; 0] = [];
        let provider = ProviderId::new("example-provider");
        let mut entry = provider_entry(&["p-1"]);
        entry.opt_outs.insert(provider.clone(), 1999);
        let lookups = lookup_with_memory(LookupStatus::OptedOut, OptOutMemory::Remember);

        // Act
        let change = plan_write(&input(
            &present(&entry).await,
            None,
            &ingest,
            &lookups,
            &registry,
        ))
        .expect("should plan update");

        // Assert
        let RowChange::Update { entry, .. } = change else {
            panic!("should update existing row")
        };
        assert_eq!(
            entry.opt_outs[&provider],
            2000 + OPT_OUT_MEMORY_SECONDS,
            "should start a new memory period from the provider's report"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pruning_is_planned_only_alongside_a_real_update() {
        let registry = registry(&["ids.example.com"]);
        let mut lapsed = live_entry();
        lapsed
            .opt_outs
            .insert(ProviderId::new("example-provider"), 1000);
        let mut expired_row = live_entry();
        let expired = KvUid::new(
            UidValue::try_from("old-1").expect("should build uid"),
            AgentType::try_from(1).expect("should build atype"),
            None,
            Some(ProviderId::new("example-provider")),
            Expiry::At(UnixSeconds::new(1500)),
        );
        expired_row.ids.insert(
            "ids.example.com".to_owned(),
            KvPartnerId::from_eids(
                vec![KvEid::new(EidFields::default(), vec![expired])],
                UnixSeconds::new(1000),
            )
            .expect("should build provider record"),
        );
        let not_due = LookupResults::new(
            EC_ID,
            vec![ProviderLookup {
                provider: ProviderId::new("example-provider"),
                status: LookupStatus::Skipped(SkipReason::NotDue),
                entries: Vec::new(),
                cleared: Vec::new(),
                opt_out: OptOutMemory::Unchanged,
            }],
        );

        for (case, entry, lookups, new_uid) in [
            (
                "lapsed opt-out and new UID",
                &lapsed,
                LookupResults::default(),
                true,
            ),
            (
                "lapsed opt-out alone",
                &lapsed,
                LookupResults::default(),
                false,
            ),
            ("expired UID and not-due skip", &expired_row, not_due, false),
        ] {
            let ingest = new_uid.then(|| PartnerIdUpdate::new("browser.example.com", "b-1"));
            let snapshot = present(entry).await;
            let change = plan_write(&input(
                &snapshot,
                None,
                ingest.as_slice(),
                &lookups,
                &registry,
            ));

            if new_uid {
                let Some(RowChange::Update { entry, .. }) = change else {
                    panic!("{case}: should update row");
                };
                assert!(
                    entry.opt_outs.is_empty(),
                    "{case}: should prune lapsed opt-out"
                );
            } else {
                assert!(change.is_none(), "{case}: should not write only to prune");
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn browser_ingest_fills_a_slot_freed_by_an_expired_record() {
        // The source is not provider-owned (its provider was disabled), so the
        // browser may fill it once the expired provider record is pruned.
        let registry = registry(&[]);
        let ingest = [PartnerIdUpdate::new("ids.example.com", "browser-1")];
        let lookups = LookupResults::default();
        let mut entry = live_entry();
        let expired = KvUid::new(
            UidValue::try_from("old-1").expect("should build uid"),
            AgentType::try_from(1).expect("should build atype"),
            None,
            Some(ProviderId::new("example-provider")),
            Expiry::At(UnixSeconds::new(1500)),
        );
        entry.ids.insert(
            "ids.example.com".to_owned(),
            KvPartnerId::from_eids(
                vec![KvEid::new(EidFields::default(), vec![expired])],
                UnixSeconds::new(1000),
            )
            .expect("should build provider record"),
        );

        let change = plan_write(&input(
            &present(&entry).await,
            None,
            &ingest,
            &lookups,
            &registry,
        ));

        let Some(RowChange::Update { entry, .. }) = change else {
            panic!("should plan an update that fills the freed slot");
        };
        assert_eq!(
            entry
                .ids
                .get("ids.example.com")
                .map(|record| record.uid.as_str()),
            Some("browser-1"),
            "should store the browser UID in place of the expired record"
        );
    }

    /// A single-UID provider record for `ids.example.com` that expires at
    /// `until`.
    fn expiring_eids(id: &str, until: u64) -> Vec<KvEid> {
        let uid = KvUid::new(
            UidValue::try_from(id).expect("should build uid"),
            AgentType::try_from(1).expect("should build atype"),
            None,
            Some(ProviderId::new("example-provider")),
            Expiry::At(UnixSeconds::new(until)),
        );
        vec![KvEid::new(EidFields::default(), vec![uid])]
    }

    fn row_holding(id: &str, until: u64) -> KvEntry {
        let mut entry = live_entry();
        entry.ids.insert(
            "ids.example.com".to_owned(),
            KvPartnerId::from_eids(expiring_eids(id, until), UnixSeconds::new(1000))
                .expect("should build record"),
        );
        entry
    }

    /// A found result for `ids.example.com` whose UID expires at `until`,
    /// from a provider that keeps fresher stored UIDs when `keeps_fresher`.
    fn expiring_lookup(id: &str, until: u64, keeps_fresher: bool) -> LookupResults {
        let found = found("ids.example.com", &[id]);
        let mut lookup = found.iter().next().expect("should hold a lookup").clone();
        lookup.entries = vec![(
            SourceDomain::try_from("ids.example.com").expect("should build source"),
            expiring_eids(id, until),
        )];
        let mut lookups = LookupResults::new(EC_ID, vec![lookup]);
        if keeps_fresher {
            lookups.set_keeps_fresher_stored_uids(
                std::iter::once(ProviderId::new("example-provider")).collect(),
            );
        }
        lookups
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_result_never_replaces_a_fresher_uid_the_row_holds_at_the_write() {
        // Arrange: the row already holds a token that outlives the result's,
        // as when a newer request refreshed it while the lookup was in flight.
        let registry = registry(&["ids.example.com"]);
        let snapshot = present(&row_holding("fresh", 9000)).await;
        let stale = expiring_lookup("stale", 5000, true);
        let newer = expiring_lookup("newer", 12_000, true);
        let unguarded = expiring_lookup("stale", 5000, false);

        // Act
        let kept = plan_write(&input(&snapshot, None, &[], &stale, &registry));
        let replaced = plan_write(&input(&snapshot, None, &[], &newer, &registry));
        let overwritten = plan_write(&input(&snapshot, None, &[], &unguarded, &registry));

        // Assert
        assert!(
            kept.is_none(),
            "should write nothing when the row's UID outlives the result's"
        );
        let Some(RowChange::Update { entry, .. }) = replaced else {
            panic!("should update the row with a fresher result");
        };
        assert_eq!(
            entry.ids["ids.example.com"].uid, "newer",
            "should store a result that outlives the row's UID"
        );
        let Some(RowChange::Update { entry, .. }) = overwritten else {
            panic!("should update the row for a provider with no freshness rule");
        };
        assert_eq!(
            entry.ids["ids.example.com"].uid, "stale",
            "should leave providers without the rule as they were"
        );
    }

    fn provider_entry(ids: &[&str]) -> KvEntry {
        let mut entry = live_entry();
        let lookups = found("ids.example.com", ids);
        let (_, eids) = lookups.iter().next().expect("should hold a lookup").entries[0].clone();
        entry.ids.insert(
            "ids.example.com".to_owned(),
            KvPartnerId::from_eids(eids, UnixSeconds::new(1000)).expect("should build record"),
        );
        entry
    }

    #[tokio::test(flavor = "current_thread")]
    async fn browser_ingest_skips_provider_owned_sources_but_can_fill_pull_sync() {
        let new = live_entry();
        let existing = present(&new).await;
        let missing = EcKvSnapshot::Missing {
            ec_id: EC_ID.to_owned(),
        };
        let ingest = ingest_owned();
        for (case, provider_owned, create, lookups) in [
            (
                "provider no match",
                true,
                false,
                failed_lookup(LookupStatus::NoMatch),
            ),
            (
                "provider timeout",
                true,
                false,
                failed_lookup(LookupStatus::Timeout),
            ),
            (
                "provider not due",
                true,
                false,
                failed_lookup(LookupStatus::Skipped(SkipReason::NotDue)),
            ),
            (
                "pull sync only",
                false,
                false,
                failed_lookup(LookupStatus::Skipped(SkipReason::NotDue)),
            ),
            (
                "new row with provider owner",
                true,
                true,
                LookupResults::default(),
            ),
        ] {
            let registry = registry(if provider_owned {
                &["ids.example.com"]
            } else {
                &[]
            });
            let snapshot = if create { &missing } else { &existing };
            let change = plan_write(&input(
                snapshot,
                create.then_some(&new),
                &ingest,
                &lookups,
                &registry,
            ));
            if create {
                let Some(RowChange::Create(entry)) = change else {
                    panic!("{case}: should create row");
                };
                assert!(
                    !entry.ids.contains_key("ids.example.com"),
                    "{case}: should not store provider-owned browser UID"
                );
            } else if provider_owned {
                assert!(
                    change.is_none(),
                    "{case}: should not store provider-owned browser UID"
                );
            } else {
                let Some(RowChange::Update { entry, .. }) = change else {
                    panic!("{case}: should update existing row");
                };
                assert_eq!(
                    entry.ids["ids.example.com"].uid, "browser-id",
                    "{case}: should store browser UID"
                );
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn opted_out_source_is_not_refilled_from_the_browser_on_the_next_navigation() {
        // Arrange: the row after an opt-out holds nothing for the source.
        let registry = registry(&["ids.example.com"]);
        let snapshot = present(&live_entry()).await;
        let ingest = ingest_owned();
        let lookups = LookupResults::default();

        // Act
        let change = plan_write(&input(&snapshot, None, &ingest, &lookups, &registry));

        // Assert
        assert!(
            change.is_none(),
            "should not restore an opted-out provider UID from the browser cookie"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn browser_fallback_never_overwrites_live_ids_and_yields_to_provider() {
        let registry = registry(&["ids.example.com"]);
        let ingest = ingest_owned();
        let legacy = |uid| KvEntry::minimal("ids.example.com", uid, 1000);

        for (case, entry, fresh) in [
            ("provider fills source", live_entry(), true),
            ("held live provider UID", provider_entry(&["p-1"]), false),
            ("held browser fallback", legacy("older"), false),
            (
                "later provider replaces browser fallback",
                legacy("browser-id"),
                true,
            ),
        ] {
            let lookups = if fresh {
                found("ids.example.com", &["p-1"])
            } else {
                failed_lookup(LookupStatus::NoMatch)
            };
            let snapshot = present(&entry).await;
            let change = plan_write(&input(&snapshot, None, &ingest, &lookups, &registry));

            if fresh {
                let Some(RowChange::Update { entry, .. }) = change else {
                    panic!("{case}: should update returning row");
                };
                let record = &entry.ids["ids.example.com"];
                assert_eq!(record.uid, "p-1", "{case}: should write provider ID");
                assert!(
                    record.is_provider_written(),
                    "{case}: should retain provider EIDs"
                );
            } else {
                assert!(change.is_none(), "{case}: should not rewrite held record");
            }
        }
    }

    fn over_cap_legacy_entry() -> KvEntry {
        let mut entry = live_entry();
        for i in 0..40 {
            entry.ids.insert(
                format!("source{i:02}.example.com"),
                KvPartnerId::single(format!("{i:03}{}", "x".repeat(500))),
            );
        }
        entry
    }

    fn over_cap_snapshot() -> EcKvSnapshot {
        let entry = over_cap_legacy_entry();
        assert!(
            serde_json::to_vec(&entry).expect("should serialize").len() > MAX_ENTRY_BYTES,
            "should start over the cap"
        );
        EcKvSnapshot::Present {
            ec_id: EC_ID.to_owned(),
            entry: Box::new(entry),
            generation: Some(1),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn write_budget_keeps_new_or_existing_uids_by_priority() {
        let plain = registry(&[]);
        let owned = registry(&["ids.example.com"]);
        let short_browser = vec![PartnerIdUpdate::new("browser.example.com", "b-1")];
        let large_browser = vec![PartnerIdUpdate::new("browser.example.com", "b".repeat(300))];
        let large_provider = "p".repeat(300);
        let refresh = "p".repeat(900);
        let big: Vec<String> = (0..18)
            .map(|i| format!("{i:03}{}", "x".repeat(500)))
            .collect();
        let ids: Vec<&str> = big.iter().map(String::as_str).collect();
        // A stored provider record plus fillers, just under the cap.
        let mut near_full = provider_entry(&ids);
        let mut filler = 0;
        loop {
            let mut candidate = near_full.clone();
            candidate.ids.insert(
                format!("filler{filler:03}.example.com"),
                KvPartnerId::single("f".repeat(100)),
            );
            if serde_json::to_vec(&candidate)
                .expect("should serialize")
                .len()
                > MAX_ENTRY_BYTES - 200
            {
                break;
            }
            near_full = candidate;
            filler += 1;
        }

        for (case, registry, snapshot, browser, lookups, expected, absent) in [
            (
                "no change on over-cap legacy row",
                &plain,
                over_cap_snapshot(),
                vec![],
                LookupResults::default(),
                None,
                None,
            ),
            (
                "legacy row accepts new browser UID",
                &plain,
                over_cap_snapshot(),
                short_browser,
                LookupResults::default(),
                Some(("browser.example.com", "b-1")),
                None,
            ),
            (
                "legacy row accepts new provider UID",
                &owned,
                over_cap_snapshot(),
                vec![],
                found("ids.example.com", &["p-1"]),
                Some(("ids.example.com", "p-1")),
                None,
            ),
            // Room for either new UID alone, not both.
            (
                "provider wins shared space",
                &owned,
                present(&fill_to(live_entry(), MAX_ENTRY_BYTES - 800)).await,
                large_browser,
                found("ids.example.com", &[large_provider.as_str()]),
                Some(("ids.example.com", large_provider.as_str())),
                Some("browser.example.com"),
            ),
            // The stored provider UID fits; its larger refresh does not.
            (
                "oversized refresh leaves existing record",
                &owned,
                present(&fill_to(provider_entry(&["p-old"]), MAX_ENTRY_BYTES - 300)).await,
                vec![],
                found("ids.example.com", &[refresh.as_str()]),
                None,
                None,
            ),
            (
                "browser ingestion cannot evict provider record",
                &owned,
                present(&near_full).await,
                vec![PartnerIdUpdate::new("browser.example.com", "b".repeat(500))],
                LookupResults::default(),
                None,
                None,
            ),
        ] {
            let change = plan_write(&input(&snapshot, None, &browser, &lookups, registry));

            if let Some((source, uid)) = expected {
                let Some(RowChange::Update { entry, .. }) = change else {
                    panic!("{case}: should update existing row");
                };
                let size = serde_json::to_vec(&entry).expect("should serialize").len();
                assert!(
                    size <= MAX_ENTRY_BYTES,
                    "{case}: should fit row cap, got {size}"
                );
                assert_eq!(
                    entry.ids.get(source).map(|record| record.uid.as_str()),
                    Some(uid),
                    "{case}: should keep the priority UID"
                );
                if let Some(absent) = absent {
                    assert!(
                        !entry.ids.contains_key(absent),
                        "{case}: should drop lower-priority update"
                    );
                }
            } else {
                assert!(
                    change.is_none(),
                    "{case}: should preserve the stored row unchanged"
                );
            }
        }
    }

    fn fill_to(mut entry: KvEntry, limit: usize) -> KvEntry {
        let mut filler = 0;
        loop {
            let mut candidate = entry.clone();
            candidate.ids.insert(
                format!("filler{filler:03}.example.com"),
                KvPartnerId::single("f".repeat(100)),
            );
            if serde_json::to_vec(&candidate)
                .expect("should serialize")
                .len()
                > limit
            {
                return entry;
            }
            entry = candidate;
            filler += 1;
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn result_dispatched_before_a_newer_opt_out_cannot_restore_uids() {
        let registry = registry(&["ids.example.com"]);
        let provider = ProviderId::new("example-provider");
        let mut server_opt_out = live_entry();
        server_opt_out
            .opt_outs
            .insert(provider.clone(), 2000 + OPT_OUT_MEMORY_SECONDS);
        // A cookie opt-out removed the source at 1990, after the stale lookup was
        // dispatched against a row without that revocation.
        let mut cookie_opt_out = live_entry();
        cookie_opt_out.revocations.insert(provider.clone(), 1990);
        let fresh = found("ids.example.com", &["new-id"])
            .dispatched_with(std::iter::once((provider, 1990)).collect());
        for (case, entry, lookups, allowed) in [
            (
                "stale result after provider opt-out",
                &server_opt_out,
                found("ids.example.com", &["p-restored"]),
                false,
            ),
            (
                "stale result after cookie opt-out",
                &cookie_opt_out,
                found("ids.example.com", &["late-result"]),
                false,
            ),
            (
                "fresh result dispatched with cookie revocation",
                &cookie_opt_out,
                fresh,
                true,
            ),
        ] {
            let snapshot = present(entry).await;
            let change = plan_write(&input(&snapshot, None, &[], &lookups, &registry));

            if allowed {
                let Some(RowChange::Update { entry, .. }) = change else {
                    panic!("{case}: should plan update");
                };
                assert_eq!(
                    entry.ids["ids.example.com"].uid, "new-id",
                    "{case}: should write fresh result"
                );
            } else {
                assert!(
                    change.is_none(),
                    "{case}: should not restore an opted-out UID"
                );
            }
        }
    }

    fn cookie_opt_out() -> LookupResults {
        LookupResults::new(
            EC_ID,
            vec![ProviderLookup {
                provider: ProviderId::new("example-provider"),
                status: LookupStatus::OptedOut,
                entries: Vec::new(),
                cleared: vec![SourceDomain::try_from("ids.example.com").expect("should parse")],
                opt_out: OptOutMemory::Unchanged,
            }],
        )
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cookie_opt_out_that_removes_a_source_records_a_revocation() {
        // Arrange
        let registry = registry(&["ids.example.com"]);
        let provider = ProviderId::new("example-provider");

        // Act
        let removing = plan_write(&input(
            &present(&provider_entry(&["p-1"])).await,
            None,
            &[],
            &cookie_opt_out(),
            &registry,
        ))
        .expect("should plan update");
        let removing_nothing = plan_write(&input(
            &present(&live_entry()).await,
            None,
            &[],
            &cookie_opt_out(),
            &registry,
        ));

        // Assert
        let RowChange::Update { entry, .. } = removing else {
            panic!("should update existing row")
        };
        assert_eq!(
            entry.revocations.get(&provider).copied(),
            Some(2000),
            "should record when the opt-out removed the provider's sources"
        );
        assert!(
            entry.opt_outs.is_empty(),
            "should not remember a cookie opt-out"
        );
        assert!(
            removing_nothing.is_none(),
            "should not write only to record a revocation"
        );
    }

    /// An opt-back-in for `ids.example.com` dispatched while the row
    /// remembered an opt-out ending at `dispatched_until`.
    fn opt_back_in_dispatched_with(dispatched_until: u64) -> LookupResults {
        let found = found("ids.example.com", &["c-1"]);
        let lookup = found.iter().next().expect("should hold a lookup").clone();
        LookupResults::new(
            EC_ID,
            vec![ProviderLookup {
                opt_out: OptOutMemory::Forget,
                ..lookup
            }],
        )
        .dispatched_with_opt_outs(
            std::iter::once((ProviderId::new("example-provider"), dispatched_until)).collect(),
        )
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pruned_revocation_does_not_supersede_an_opt_back_in() {
        // Arrange: dispatch saw the old revocation and the still-live opt-out.
        let registry = registry(&["ids.example.com"]);
        let provider = ProviderId::new("example-provider");
        let mut entry = live_entry();
        entry.revocations.insert(provider.clone(), 1000);
        entry.remember_opt_out(&provider, UnixSeconds::new(1000), &[]);
        let lookups = opt_back_in_dispatched_with(entry.opt_outs[&provider])
            .dispatched_with(entry.revocations.clone());
        let now = UnixSeconds::new(1000 + REVOCATION_MEMORY_SECONDS + 1);

        // Act
        let change = plan_write(&WritePlanInput {
            now,
            ..input(&present(&entry).await, None, &[], &lookups, &registry)
        });

        // Assert
        let Some(RowChange::Update { entry, .. }) = change else {
            panic!("should write the opt-back-in despite the expired revocation")
        };
        assert_eq!(
            entry.ids["ids.example.com"].uid, "c-1",
            "should store the fresh UID"
        );
        assert!(
            !entry.revocations.contains_key(&provider),
            "should prune the expired revocation"
        );
        assert!(
            !entry.opted_out(&provider, now),
            "should forget the opt-out seen at dispatch"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn newer_remembered_opt_out_still_wins_when_a_revocation_is_pruned() {
        // Arrange: the newer opt-out removed no UIDs, so it left the old revocation alone.
        let registry = registry(&["ids.example.com"]);
        let provider = ProviderId::new("example-provider");
        let mut entry = live_entry();
        entry.revocations.insert(provider.clone(), 1000);
        let stale = opt_back_in_dispatched_with(1000 + OPT_OUT_MEMORY_SECONDS)
            .dispatched_with(entry.revocations.clone());
        let now = UnixSeconds::new(1000 + REVOCATION_MEMORY_SECONDS + 1);
        entry.remember_opt_out(&provider, now, &[]);

        // Act
        let change = plan_write(&WritePlanInput {
            now,
            ..input(&present(&entry).await, None, &[], &stale, &registry)
        });

        // Assert
        assert!(
            change.is_none(),
            "should neither forget the newer opt-out nor store the stale UID"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn opt_back_in_dispatched_before_a_newer_remembered_opt_out_is_discarded() {
        // Arrange: the opt-back-in was dispatched while an opt-out ending at
        // 2500 was remembered. Since then that opt-out was forgotten and the
        // vendor's server reported a new one that removed no UID, so the row
        // holds only its memory, with no revocation.
        let registry = registry(&["ids.example.com"]);
        let provider = ProviderId::new("example-provider");
        let mut entry = live_entry();
        entry.remember_opt_out(&provider, UnixSeconds::new(1990), &[]);
        let stale = opt_back_in_dispatched_with(2500);

        // Act
        let change = plan_write(&input(&present(&entry).await, None, &[], &stale, &registry));

        // Assert
        assert!(
            change.is_none(),
            "should neither forget the newer opt-out nor store the stale UID"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn opt_back_in_applies_when_the_dispatched_opt_out_lapsed_before_the_write() {
        // Arrange: the opt-out the opt-back-in was dispatched against lapsed
        // at 1999, before this plan at 2000.
        let registry = registry(&["ids.example.com"]);
        let provider = ProviderId::new("example-provider");
        let mut entry = live_entry();
        entry.opt_outs.insert(provider.clone(), 1999);
        let lookups = opt_back_in_dispatched_with(1999);

        // Act
        let change = plan_write(&input(
            &present(&entry).await,
            None,
            &[],
            &lookups,
            &registry,
        ))
        .expect("should plan update");

        // Assert
        let RowChange::Update { entry, .. } = change else {
            panic!("should update existing row")
        };
        assert_eq!(
            entry.ids["ids.example.com"].uid, "c-1",
            "should store the UID of an opt-back-in whose opt-out lapsed"
        );
        assert!(
            !entry.opt_outs.contains_key(&provider),
            "should hold no opt-out for the provider"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_server_opt_out_on_a_remembered_one_restarts_the_memory() {
        // Arrange: an opt-out ending at 2500 is remembered; a lookup that
        // asked the vendor's server, after the cookies showed a renewed ID,
        // reports an opt-out again at 2000, knowing that renewed ID.
        let registry = registry(&["ids.example.com"]);
        let provider = ProviderId::new("example-provider");
        let mut entry = live_entry();
        entry.opt_outs.insert(provider.clone(), 2500);
        let renewed = vec![crate::ec::kv_types::opt_out_uid_hash("c-renewed")];
        let mut reported = lookup_with_memory(LookupStatus::OptedOut, OptOutMemory::Remember);
        reported.set_known_uids(std::iter::once((provider.clone(), renewed.clone())).collect());

        // Act
        let change = plan_write(&input(
            &present(&entry).await,
            None,
            &[],
            &reported,
            &registry,
        ))
        .expect("should plan update");

        // Assert
        let RowChange::Update { entry, .. } = change else {
            panic!("should update existing row")
        };
        assert_eq!(
            entry.opt_outs[&provider],
            2000 + OPT_OUT_MEMORY_SECONDS,
            "should restart the memory period from the newer report"
        );
        assert!(
            entry.repeats_opted_out_uids(&provider, &renewed),
            "should recognise the UID the newer opt-out knew"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn results_dispatched_before_a_withdrawal_and_revive_are_discarded() {
        // Arrange: the row was withdrawn and revived after the stale dispatch,
        // which saw no revival marker, and holds a UID from the new grant.
        let registry = registry(&["ids.example.com"]);
        let mut entry = provider_entry(&["p-1"]);
        entry.consent.revival = Some(7);
        let snapshot = present(&entry).await;

        for (case, lookups, written) in [
            (
                "stale found UID",
                found("ids.example.com", &["late-result"]),
                false,
            ),
            (
                "stale opt-out",
                lookup_with_memory(LookupStatus::OptedOut, OptOutMemory::Remember),
                false,
            ),
            (
                "found UID dispatched against the revived row",
                found("ids.example.com", &["new-id"]).dispatched_for_revival(Some(7)),
                true,
            ),
        ] {
            // Act
            let change = plan_write(&input(&snapshot, None, &[], &lookups, &registry));

            // Assert
            assert_eq!(
                change.is_some(),
                written,
                "{case}: should write only results dispatched against the revived row"
            );
        }
    }
}
