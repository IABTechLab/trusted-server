//! Plans a navigation's single row change.
//!
//! Combines browser ingest (fill missing) and validated provider results
//! (replace the provider's sources, or remove them on an opt-out), prunes expired UIDs and enforces
//! [`MAX_ENTRY_BYTES`]. Pure: no I/O.
//!
//! Browser ingest skips provider-owned sources entirely (spec §8.4), so a
//! source the provider cleared on an opt-out is never refilled from the
//! browser's `ts-eids` cookie.

use std::collections::{BTreeMap, btree_map};

use super::EcKvSnapshot;
use super::coordinator::results::{
    LookupResults, LookupStatus, OptOutMemory, RetryAction, SkipReason,
};
use super::eid_types::{ProviderId, SourceDomain, UnixSeconds};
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
    entry.apply_provider_policy(input.registry);
    prune_for_write(&mut entry, input.now);
    // Re-filing a legacy `SharedID` rides along with a real change too.
    refile_legacy_sharedid(&mut entry, input.registry);
    let pruned = entry.clone();

    let lookups_apply = input.lookups.is_for(input.ec_id);
    let ingested = apply_browser_ingest(&mut entry, input.browser_ingest, input.registry);
    let written = if lookups_apply {
        apply_lookups(&mut entry, input.lookups, input.now)
    } else {
        if !input.lookups.is_empty() {
            log::info!(
                "EC write planner: discarding lookups made for another EC ID than '{}'",
                super::log_id(input.ec_id)
            );
        }
        Vec::new()
    };
    let had_change = entry != pruned;
    // A stored row is never trimmed to make room for retry memory alone, so
    // a row already over the cap keeps every record it holds.
    if expected.is_some() && entry.retry_after != pruned.retry_after {
        let retry_after = std::mem::replace(&mut entry.retry_after, pruned.retry_after.clone());
        let retry_only = entry == pruned;
        entry.retry_after = retry_after;
        if retry_only && serialized_len(&entry) > MAX_ENTRY_BYTES {
            return None;
        }
    }
    enforce_size_cap(&mut entry, &pruned, &written, &ingested);
    // The cap may trim the only real change away; trimming alone never writes.
    let changed = had_change && entry != pruned;

    match expected {
        None => Some(RowChange::Create(entry)),
        Some(_) if !changed => None,
        Some(expected) => Some(RowChange::Update { entry, expected }),
    }
}

/// Prunes `entry` as the planner does before applying a navigation's
/// changes: drops expired UIDs and opt-outs, then records left empty.
pub(crate) fn prune_for_write(entry: &mut KvEntry, now: UnixSeconds) {
    for record in entry.ids.values_mut() {
        record.prune_expired(now);
    }
    entry.prune_opt_outs(now);
    entry.prune_retry_after(now);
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
        // An opt-out recorded after the lookup was dispatched, which a cookie
        // opt-out leaves only as a revocation, supersedes its results. An
        // opt-out of its own still applies.
        let superseded = entry.revocations.get(&lookup.provider).copied()
            != lookups.revocation_at_dispatch(&lookup.provider);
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
        if let Some(seconds) = lookup.retry.delay_seconds() {
            entry.set_retry_after(&lookup.provider, now.saturating_add_secs(seconds));
        } else if lookup.retry == RetryAction::Clear {
            entry.clear_retry_after(&lookup.provider);
        }
        for (source, eids) in &lookup.entries {
            if let Some(record) = KvPartnerId::from_eids(eids.clone(), now) {
                entry.ids.insert(source.as_str().to_owned(), record);
                written.push(source.clone());
            }
        }
        // Only an opt-out the vendor's server reported in this navigation
        // starts the memory period; a remembered one keeps its end time, and
        // a cookie opt-out is re-read on every navigation instead.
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

/// Takes `entry`'s retry memory out of the row.
///
/// Retry memory yields to every partner ID under [`MAX_ENTRY_BYTES`], so the
/// planner, the pull-sync room check and the batch-sync writer all size IDs
/// without it.
pub(crate) fn set_aside_retry_after(entry: &mut KvEntry) -> BTreeMap<ProviderId, u64> {
    std::mem::take(&mut entry.retry_after)
}

/// Shrinks `entry` until it serializes within [`MAX_ENTRY_BYTES`].
///
/// `base` is the stored row before this navigation's changes.
/// Retry memory never costs a UID: UIDs are trimmed with it set aside, and it
/// is then put back as far as it fits. A row that was already over the cap
/// (written before the cap existed) loses its largest stored records first,
/// so the change that triggered the write still lands. This navigation's
/// provider UIDs then compete with the stored row only, and its browser UIDs,
/// which the browser offers again, make way for them. A provider refresh that
/// no longer fits keeps the record it would replace when that record fits.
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
    if serialized_len(entry) <= MAX_ENTRY_BYTES {
        return;
    }
    let retry_after = set_aside_retry_after(entry);
    trim_uids(entry, base, written, ingested);
    restore_retry_after(entry, base, retry_after);
}

/// Puts `planned` retry memory back once the UIDs are final, keeping as much
/// as fits: all of it, else only the deadlines `base` already stored, at
/// their stored times, else none. A rejected change therefore never writes
/// just to remove another provider's backoff.
fn restore_retry_after(entry: &mut KvEntry, base: &KvEntry, planned: BTreeMap<ProviderId, u64>) {
    entry.retry_after = planned;
    if serialized_len(entry) <= MAX_ENTRY_BYTES {
        return;
    }
    entry.retry_after.retain(|provider, until| {
        if let Some(previous) = base.retry_after.get(provider) {
            *until = *previous;
            true
        } else {
            false
        }
    });
    if serialized_len(entry) > MAX_ENTRY_BYTES {
        entry.retry_after.clear();
    }
}

/// Trims UIDs from `entry`, which holds no retry memory, until it fits
/// [`MAX_ENTRY_BYTES`], in the order [`enforce_size_cap`] describes.
fn trim_uids(entry: &mut KvEntry, base: &KvEntry, written: &[SourceDomain], ingested: &[String]) {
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
    use crate::ec::after_response::{AfterResponseOutcome, commit_after_response_lookups};
    use crate::ec::coordinator::results::{DropCounts, LookupStatus, ProviderLookup, SkipReason};
    use crate::ec::current_timestamp;
    use crate::ec::eid_types::{
        AgentType, EidFields, Expiry, MAX_EXPIRY_SECS, ProviderId, SourceDomain, UidValue,
    };
    use crate::ec::kv::KvIdentityGraph;
    use crate::ec::kv_backend::test_support::InMemoryEcKv;
    use crate::ec::kv_backend::{EcKvStore as _, EcKvWrite, EcKvWriteMode};
    use crate::ec::kv_types::{KvEid, KvMetadata, KvPartnerId, KvUid, OPT_OUT_MEMORY_SECONDS};
    use crate::ec::page_load::AfterResponseWrite;
    use crate::settings::EcPartner;
    use std::sync::Arc;
    use std::time::Duration;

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
        registry = registry.with_stored_owner(
            "example-provider",
            &["ids.example.com", "browser.example.com"],
            None,
        );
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

    /// A lookup that found `ids`, stored as validation stores UIDs with no
    /// stated expiry, so they stay live for after-response writes too.
    fn found(source: &str, ids: &[&str]) -> LookupResults {
        let uids = ids
            .iter()
            .map(|id| {
                KvUid::new(
                    UidValue::try_from(*id).expect("should build uid"),
                    AgentType::try_from(1).expect("should build atype"),
                    None,
                    Some(ProviderId::new("example-provider")),
                    Expiry::At(UnixSeconds::new(current_timestamp() + MAX_EXPIRY_SECS)),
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
                retry: RetryAction::Clear,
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
    async fn legacy_sharedid_is_refiled_under_pubcid_on_the_next_write() {
        let registry = sharedid_registry();
        let mut entry = live_entry();
        entry
            .ids
            .insert("sharedid.org".to_owned(), KvPartnerId::single("shared-1"));
        let snapshot = present(&entry).await;
        let ingest = [PartnerIdUpdate::new("browser.example.com", "b-1")];
        let lookups = LookupResults::default();

        let change = plan_write(&input(&snapshot, None, &ingest, &lookups, &registry))
            .expect("should plan an update for the new browser uid");

        let RowChange::Update { entry, .. } = change else {
            panic!("should update the returning row")
        };
        assert!(
            !entry.ids.contains_key("sharedid.org"),
            "should drop the legacy SharedID source"
        );
        assert_eq!(
            entry.ids["pubcid.org"].uid, "shared-1",
            "should re-file the SharedID under pubcid.org"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn refiling_alone_plans_no_write() {
        let registry = sharedid_registry();
        let mut entry = live_entry();
        entry
            .ids
            .insert("sharedid.org".to_owned(), KvPartnerId::single("shared-1"));
        let snapshot = present(&entry).await;
        let lookups = LookupResults::default();

        assert!(
            plan_write(&input(&snapshot, None, &[], &lookups, &registry)).is_none(),
            "should wait for a real change before re-filing"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn refiled_sharedid_keeps_the_stored_value_over_the_cookie() {
        let registry = sharedid_registry();
        let mut entry = live_entry();
        entry
            .ids
            .insert("sharedid.org".to_owned(), KvPartnerId::single("stored"));
        let snapshot = present(&entry).await;
        let ingest = [
            PartnerIdUpdate::new("pubcid.org", "cookie"),
            PartnerIdUpdate::new("browser.example.com", "b-1"),
        ];
        let lookups = LookupResults::default();

        let change = plan_write(&input(&snapshot, None, &ingest, &lookups, &registry))
            .expect("should plan an update");

        let RowChange::Update { entry, .. } = change else {
            panic!("should update the returning row")
        };
        assert_eq!(
            entry.ids["pubcid.org"].uid, "stored",
            "should keep the stored SharedID over a different cookie value"
        );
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
    async fn tombstoned_row_plans_nothing() {
        let registry = registry(&[]);
        let snapshot = present(&KvEntry::tombstone(1000)).await;
        let lookups = found("ids.example.com", &["p-1"]);
        assert!(
            plan_write(&input(&snapshot, None, &[], &lookups, &registry)).is_none(),
            "should never write over a tombstone"
        );
    }

    #[test]
    fn snapshot_without_generation_plans_nothing() {
        let registry = registry(&[]);
        let snapshot = EcKvSnapshot::Present {
            ec_id: EC_ID.to_owned(),
            entry: Box::new(live_entry()),
            generation: None,
        };
        let ingest = [PartnerIdUpdate::new("browser.example.com", "b-1")];
        let lookups = LookupResults::default();
        assert!(
            plan_write(&input(&snapshot, None, &ingest, &lookups, &registry)).is_none(),
            "should not overwrite blindly"
        );
    }

    #[test]
    fn oversized_row_without_provider_uids_drops_records_until_it_fits() {
        let registry = registry(&[]);
        let mut entry = live_entry();
        for i in 0..40 {
            entry.ids.insert(
                format!("source{i:02}.example.com"),
                KvPartnerId::single(format!("{i:03}{}", "x".repeat(500))),
            );
        }
        let snapshot = EcKvSnapshot::Missing {
            ec_id: EC_ID.to_owned(),
        };
        let lookups = LookupResults::default();

        let change = plan_write(&input(&snapshot, Some(&entry), &[], &lookups, &registry))
            .expect("should plan create");

        let RowChange::Create(entry) = change else {
            panic!("should create")
        };
        let size = serde_json::to_vec(&entry).expect("should serialize").len();
        assert!(
            size <= MAX_ENTRY_BYTES,
            "should fit the row cap, got {size}"
        );
        assert!(!entry.ids.is_empty(), "should keep the records that fit");
    }

    #[test]
    fn oversized_row_drops_provider_uids_until_it_fits() {
        let registry = registry(&["ids.example.com"]);
        let snapshot = EcKvSnapshot::Missing {
            ec_id: EC_ID.to_owned(),
        };
        let new_entry = live_entry();
        let big: Vec<String> = (0..40)
            .map(|i| format!("{i:03}{}", "x".repeat(500)))
            .collect();
        let ids: Vec<&str> = big.iter().map(String::as_str).collect();
        let lookups = found("ids.example.com", &ids);

        let change = plan_write(&input(
            &snapshot,
            Some(&new_entry),
            &[],
            &lookups,
            &registry,
        ))
        .expect("should plan create");

        let RowChange::Create(entry) = change else {
            panic!("should create")
        };
        let size = serde_json::to_vec(&entry).expect("should serialize").len();
        assert!(
            size <= MAX_ENTRY_BYTES,
            "should fit the row cap, got {size}"
        );
        let kept = entry.ids["ids.example.com"].eids()[0].uids();
        assert!(kept.len() < 40, "should drop some uids");
        assert_eq!(kept[0].id().as_str(), ids[0], "should drop from the end");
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
                retry: status.retry_action(),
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
        );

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

    fn row_with_retry_after() -> KvEntry {
        let mut json = serde_json::to_value(live_entry()).expect("should serialize");
        json["retry_after"] = serde_json::json!({"example-provider": 5000, "other-provider": 6000});
        let entry: KvEntry = serde_json::from_value(json).expect("should read retry state");
        assert_eq!(
            serde_json::to_value(&entry).expect("should serialize")["retry_after"]["example-provider"],
            5000,
            "should retain retry state on read"
        );
        entry
    }

    #[tokio::test(flavor = "current_thread")]
    async fn success_and_opt_out_clear_only_their_providers_retry_after() {
        let registry = registry(&["ids.example.com"]);
        for lookups in [
            found("ids.example.com", &["p-1"]),
            failed_lookup(LookupStatus::OptedOut),
        ] {
            // Arrange
            let snapshot = present(&row_with_retry_after()).await;
            // Act
            let Some(RowChange::Update { entry, .. }) =
                plan_write(&input(&snapshot, None, &[], &lookups, &registry))
            else {
                panic!("should update the provider's state")
            };
            // Assert
            let json = serde_json::to_value(entry).expect("should serialize");
            assert!(
                json["retry_after"].get("example-provider").is_none(),
                "should forget only this provider's retry state"
            );
            assert_eq!(
                json["retry_after"]["other-provider"], 6000,
                "should preserve another provider's retry state"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn skipped_lookup_keeps_retry_after_without_renewing_it() {
        let registry = registry(&["ids.example.com"]);
        let snapshot = present(&row_with_retry_after()).await;
        for reason in [
            SkipReason::NotDue,
            SkipReason::RetryPending,
            SkipReason::Consent,
            SkipReason::RateLimited,
        ] {
            let lookups = failed_lookup(LookupStatus::Skipped(reason));
            assert!(
                plan_write(&input(&snapshot, None, &[], &lookups, &registry)).is_none(),
                "should neither clear nor renew retry state on a skip"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn expired_retry_after_is_pruned_only_alongside_a_real_write() {
        let registry = registry(&["ids.example.com"]);
        let snapshot = present(&row_with_retry_after()).await;
        let lookups = LookupResults::default();
        let mut request = input(&snapshot, None, &[], &lookups, &registry);
        request.now = UnixSeconds::new(5000);
        assert!(
            plan_write(&request).is_none(),
            "should not write solely to prune retry state"
        );
        let ingest = [PartnerIdUpdate::new("browser.example.com", "b-1")];
        request.browser_ingest = &ingest;
        let Some(RowChange::Update { entry, .. }) = plan_write(&request) else {
            panic!("should persist browser ingest");
        };
        assert!(
            !entry
                .retry_after
                .contains_key(&ProviderId::new("example-provider")),
            "should prune a deadline at its exact expiry"
        );
        assert_eq!(
            entry.retry_after[&ProviderId::new("other-provider")],
            6000,
            "should preserve live retry state during unrelated writes"
        );
    }

    fn nearly_full_entry() -> KvEntry {
        let mut entry = fill_to(provider_entry(&["p-1"]), MAX_ENTRY_BYTES - 600);
        entry
            .ids
            .insert("filler.example.com".to_owned(), KvPartnerId::single(""));
        let room = MAX_ENTRY_BYTES - serialized_len(&entry) - 20;
        entry
            .ids
            .get_mut("filler.example.com")
            .expect("should hold filler")
            .uid = "u".repeat(room);
        assert_eq!(
            serialized_len(&entry),
            MAX_ENTRY_BYTES - 20,
            "should exercise a nearly full row"
        );
        entry
    }

    #[tokio::test(flavor = "current_thread")]
    async fn retry_after_metadata_never_evicts_stored_ids() {
        // Arrange
        let registry = registry(&["ids.example.com"]);
        let original = nearly_full_entry();
        let graph = KvIdentityGraph::in_memory("full-retry");
        graph
            .create(EC_ID, &original)
            .await
            .expect("should seed row");
        let snapshot = graph.load_snapshot(EC_ID).await;
        let lookups = failed_lookup(LookupStatus::NoMatch);

        // Act and assert: a retry-only navigation has nothing worth writing.
        assert!(
            plan_write(&input(&snapshot, None, &[], &lookups, &registry)).is_none(),
            "should discard retry metadata rather than any stored ID"
        );
        let outcome = commit_after_response_lookups(
            &graph,
            AfterResponseWrite::for_test(),
            &registry,
            EC_ID,
            &lookups,
        )
        .await;
        assert_eq!(
            outcome,
            AfterResponseOutcome::Unchanged,
            "should also skip a retry-only follow-up write on a full row"
        );
        let snapshot = graph.load_snapshot(EC_ID).await;
        assert_eq!(
            snapshot.entry_for(EC_ID),
            Some(&original),
            "should preserve every stored record"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn retry_only_result_never_trims_an_over_cap_row() {
        // Arrange: a row written before the cap existed.
        let registry = registry(&["ids.example.com"]);
        let original = fill_to(provider_entry(&["p-1"]), MAX_ENTRY_BYTES + 400);
        assert!(
            serialized_len(&original) > MAX_ENTRY_BYTES,
            "should start over the cap"
        );
        let snapshot = EcKvSnapshot::Present {
            ec_id: EC_ID.to_owned(),
            entry: Box::new(original.clone()),
            generation: Some(1),
        };
        let lookups = failed_lookup(LookupStatus::NoMatch);
        let store = Arc::new(InMemoryEcKv::new("over-cap-retry"));
        let body = serde_json::to_string(&original).expect("should serialize the row");
        let metadata = serde_json::to_string(&KvMetadata::from_entry(&original))
            .expect("should serialize the metadata");
        store
            .insert(
                EC_ID,
                EcKvWrite {
                    body: &body,
                    metadata: &metadata,
                    ttl: Duration::from_secs(60),
                    mode: EcKvWriteMode::Overwrite,
                },
            )
            .await
            .expect("should seed the over-cap row");
        let graph = KvIdentityGraph::shared_with_record_update(store);

        // Act
        let change = plan_write(&input(&snapshot, None, &[], &lookups, &registry));
        let outcome = commit_after_response_lookups(
            &graph,
            AfterResponseWrite::for_test(),
            &registry,
            EC_ID,
            &lookups,
        )
        .await;

        // Assert
        assert!(
            change.is_none(),
            "should not drop stored IDs to record retry memory"
        );
        assert_eq!(
            outcome,
            AfterResponseOutcome::Unchanged,
            "should skip a retry-only follow-up write on an over-cap row"
        );
        assert_eq!(
            graph.load_snapshot(EC_ID).await.entry_for(EC_ID),
            Some(&original),
            "should keep every stored record"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn retry_only_full_row_preserves_existing_backoff_without_writing() {
        // Arrange: a live deadline already fits alongside all stored IDs.
        let registry = registry(&["ids.example.com"]);
        let mut original = nearly_full_entry();
        original
            .retry_after
            .insert(ProviderId::new("other-provider"), 6000);
        let excess = serialized_len(&original) - (MAX_ENTRY_BYTES - 20);
        let filler = &mut original
            .ids
            .get_mut("filler.example.com")
            .expect("should hold filler")
            .uid;
        filler.truncate(filler.len() - excess);
        let snapshot = present(&original).await;
        let lookups = failed_lookup(LookupStatus::NoMatch);

        // Act and assert
        assert!(
            plan_write(&input(&snapshot, None, &[], &lookups, &registry)).is_none(),
            "should keep existing backoff and skip a write when new retry memory cannot fit"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn retry_after_yields_to_a_new_provider_uid() {
        let mut registry =
            PartnerRegistry::from_config(&[partner("ids.example.com"), partner("new.example.com")])
                .expect("should build registry");
        for source in ["ids.example.com", "new.example.com"] {
            assert!(
                registry.mark_provider_owned(
                    source,
                    crate::ec::eid_types::ProviderId::new("example-provider"),
                    None
                ),
                "should mark provider source"
            );
        }
        registry = registry.with_stored_owner(
            "example-provider",
            &["ids.example.com", "new.example.com"],
            None,
        );
        let found = found("new.example.com", &["p-new"]);
        let new_record = found
            .iter()
            .next()
            .expect("should hold found result")
            .entries[0]
            .1
            .clone();
        let new_record =
            KvPartnerId::from_eids(new_record, UnixSeconds::new(2000)).expect("should hold UID");
        for stored_retry in [false, true] {
            // Arrange: either existing or newly added retry memory competes with a new ID.
            let mut original = nearly_full_entry();
            let room = member_len("new.example.com", &new_record);
            original
                .ids
                .get_mut("filler.example.com")
                .expect("should hold filler")
                .uid
                .truncate(100);
            // Fill to exactly enough space for the new record, but not the retry deadline.
            let missing = MAX_ENTRY_BYTES - 10 - room - serialized_len(&original);
            original
                .ids
                .get_mut("filler.example.com")
                .expect("should hold filler")
                .uid
                .push_str(&"u".repeat(missing));
            let provider = ProviderId::new("other-provider");
            let mut lookups: Vec<_> = found.iter().cloned().collect();
            if stored_retry {
                original.retry_after.insert(provider, 6000);
            } else {
                lookups.push(ProviderLookup {
                    provider,
                    status: LookupStatus::NoMatch,
                    retry: RetryAction::NoMatch,
                    entries: Vec::new(),
                    cleared: Vec::new(),
                    opt_out: OptOutMemory::Unchanged,
                });
            }
            assert!(
                serialized_len(&original) <= MAX_ENTRY_BYTES,
                "should seed a valid row"
            );
            let snapshot = present(&original).await;
            let lookups = LookupResults::new(EC_ID, lookups);

            // Act
            let Some(RowChange::Update { entry, .. }) =
                plan_write(&input(&snapshot, None, &[], &lookups, &registry))
            else {
                panic!("should store the new provider UID");
            };

            // Assert
            assert_eq!(
                entry.ids["new.example.com"], new_record,
                "should prefer a found UID over retry memory"
            );
            for (source, record) in &original.ids {
                assert_eq!(
                    entry.ids.get(source),
                    Some(record),
                    "should preserve stored source {source}"
                );
            }
            assert!(
                entry.retry_after.is_empty(),
                "should discard retry state before trimming UIDs"
            );
            assert_fits(&entry);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn request_failure_records_the_short_retry_after() {
        let registry = registry(&["ids.example.com"]);
        let snapshot = present(&live_entry()).await;
        let lookups = failed_lookup(LookupStatus::RequestFailed);
        let Some(RowChange::Update { entry, .. }) =
            plan_write(&input(&snapshot, None, &[], &lookups, &registry))
        else {
            panic!("should persist a request-build failure")
        };
        assert_eq!(
            serde_json::to_value(entry).expect("should serialize")["retry_after"]["example-provider"],
            2000 + 5 * 60,
            "should use the short failure interval"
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
                retry: RetryAction::Clear,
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
                retry: RetryAction::Preserve,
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
    async fn lapsed_opt_out_alone_plans_no_write() {
        let registry = registry(&["ids.example.com"]);
        let ingest: [PartnerIdUpdate; 0] = [];
        let mut entry = live_entry();
        entry
            .opt_outs
            .insert(ProviderId::new("example-provider"), 1000);
        let lookups = LookupResults::default();

        let change = plan_write(&input(
            &present(&entry).await,
            None,
            &ingest,
            &lookups,
            &registry,
        ));

        assert!(change.is_none(), "should not write only to prune");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn lapsed_opt_out_is_pruned_with_a_real_change() {
        let registry = registry(&["ids.example.com"]);
        let ingest = [PartnerIdUpdate::new("browser.example.com", "b-1")];
        let mut entry = live_entry();
        entry
            .opt_outs
            .insert(ProviderId::new("example-provider"), 1000);
        let lookups = LookupResults::default();

        let change = plan_write(&input(
            &present(&entry).await,
            None,
            &ingest,
            &lookups,
            &registry,
        ))
        .expect("should plan update");

        let RowChange::Update { entry, .. } = change else {
            panic!("should update existing row")
        };
        assert!(entry.opt_outs.is_empty(), "should forget a lapsed opt-out");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn not_due_skip_with_an_expired_uid_plans_no_write() {
        let registry = registry(&["ids.example.com"]);
        let ingest: [PartnerIdUpdate; 0] = [];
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
        let lookups = LookupResults::new(
            EC_ID,
            vec![ProviderLookup {
                provider: ProviderId::new("example-provider"),
                status: LookupStatus::Skipped(SkipReason::NotDue),
                retry: RetryAction::Preserve,
                entries: Vec::new(),
                cleared: Vec::new(),
                opt_out: OptOutMemory::Unchanged,
            }],
        );

        let change = plan_write(&input(
            &present(&entry).await,
            None,
            &ingest,
            &lookups,
            &registry,
        ));

        assert!(
            change.is_none(),
            "should not write only to prune an expired UID"
        );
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
    async fn browser_ingest_skips_a_provider_owned_source() {
        // Arrange
        let registry = registry(&["ids.example.com"]);
        let snapshot = present(&live_entry()).await;
        let ingest = ingest_owned();

        for (status, deadline) in [
            (LookupStatus::NoMatch, Some(2000 + 60 * 60)),
            (LookupStatus::Timeout, Some(2000 + 5 * 60)),
            (LookupStatus::Skipped(SkipReason::NotDue), None),
        ] {
            let lookups = failed_lookup(status);

            // Act
            let change = plan_write(&input(&snapshot, None, &ingest, &lookups, &registry));

            // Assert
            match (deadline, change) {
                (Some(deadline), Some(RowChange::Update { entry, .. })) => {
                    assert!(
                        !entry.ids.contains_key("ids.example.com"),
                        "should not store a browser UID for a provider-owned source"
                    );
                    assert_eq!(
                        entry.retry_after.get(&ProviderId::new("example-provider")),
                        Some(&deadline),
                        "should record the retry deadline for {status:?}"
                    );
                }
                (None, None) => {}
                (_, other) => panic!("unexpected plan for {status:?}: {other:?}"),
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn browser_ingest_fills_a_source_owned_only_by_pull_sync() {
        // Arrange: pull sync runs for the source, but no configured provider owns it.
        let registry = registry(&[]);
        let snapshot = present(&live_entry()).await;
        let ingest = ingest_owned();
        let lookups = failed_lookup(LookupStatus::Skipped(SkipReason::NotDue));

        // Act
        let change = plan_write(&input(&snapshot, None, &ingest, &lookups, &registry))
            .expect("should plan an update");

        // Assert
        let RowChange::Update { entry, .. } = change else {
            panic!("should update the existing row")
        };
        assert_eq!(
            entry.ids["ids.example.com"].uid, "browser-id",
            "should store the browser UID for a pull-sync source"
        );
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

    #[test]
    fn new_row_skips_browser_uid_for_a_provider_owned_source() {
        let registry = registry(&["ids.example.com"]);
        let snapshot = EcKvSnapshot::Missing {
            ec_id: EC_ID.to_owned(),
        };
        let new_entry = live_entry();
        let ingest = ingest_owned();
        let lookups = LookupResults::default();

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
        assert!(
            !entry.ids.contains_key("ids.example.com"),
            "should not store a browser UID when creating the row"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn browser_fallback_is_not_stored_when_provider_found_the_source() {
        let registry = registry(&["ids.example.com"]);
        let snapshot = present(&live_entry()).await;
        let ingest = ingest_owned();
        let lookups = found("ids.example.com", &["p-1"]);

        let change = plan_write(&input(&snapshot, None, &ingest, &lookups, &registry))
            .expect("should plan update");

        let RowChange::Update { entry, .. } = change else {
            panic!("should update existing row")
        };
        let record = &entry.ids["ids.example.com"];
        assert_eq!(record.uid, "p-1", "should store the provider uid");
        assert!(record.is_provider_written(), "should keep provider eids");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn browser_fallback_never_overwrites_a_live_provider_uid() {
        let registry = registry(&["ids.example.com"]);
        let snapshot = present(&provider_entry(&["p-1"])).await;
        let ingest = ingest_owned();
        let lookups = failed_lookup(LookupStatus::NoMatch);

        let Some(RowChange::Update { entry, .. }) =
            plan_write(&input(&snapshot, None, &ingest, &lookups, &registry))
        else {
            panic!("should persist retry memory");
        };
        assert_eq!(
            entry.ids,
            snapshot.entry_for(EC_ID).expect("should hold row").ids,
            "should leave the live provider UID untouched"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn browser_fallback_does_not_overwrite_an_existing_fallback() {
        let registry = registry(&["ids.example.com"]);
        let mut entry = live_entry();
        entry
            .ids
            .insert("ids.example.com".to_owned(), KvPartnerId::single("older"));
        let snapshot = present(&entry).await;
        let ingest = ingest_owned();
        let lookups = failed_lookup(LookupStatus::NoMatch);

        let Some(RowChange::Update { entry, .. }) =
            plan_write(&input(&snapshot, None, &ingest, &lookups, &registry))
        else {
            panic!("should persist retry memory");
        };
        assert_eq!(
            entry.ids,
            snapshot.entry_for(EC_ID).expect("should hold row").ids,
            "should not overwrite an existing browser UID"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn later_provider_result_replaces_browser_fallback() {
        let registry = registry(&["ids.example.com"]);
        let mut entry = live_entry();
        entry.ids.insert(
            "ids.example.com".to_owned(),
            KvPartnerId::single("browser-id"),
        );
        let snapshot = present(&entry).await;
        let lookups = found("ids.example.com", &["p-1"]);

        let change = plan_write(&input(
            &snapshot,
            None,
            &ingest_owned(),
            &lookups,
            &registry,
        ))
        .expect("should plan update");

        let RowChange::Update { entry, .. } = change else {
            panic!("should update existing row")
        };
        let record = &entry.ids["ids.example.com"];
        assert_eq!(record.uid, "p-1", "should replace the fallback");
        assert!(record.is_provider_written(), "should store provider eids");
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

    #[test]
    fn over_cap_row_with_no_change_plans_no_write() {
        // Arrange: a row written before the cap existed.
        let registry = registry(&[]);
        let entry = over_cap_legacy_entry();
        assert!(
            serde_json::to_vec(&entry).expect("should serialize").len() > MAX_ENTRY_BYTES,
            "should start over the cap"
        );
        let lookups = LookupResults::default();
        let snapshot = EcKvSnapshot::Present {
            ec_id: EC_ID.to_owned(),
            entry: Box::new(entry),
            generation: Some(1),
        };

        // Act
        let change = plan_write(&input(&snapshot, None, &[], &lookups, &registry));

        // Assert
        assert!(
            change.is_none(),
            "should not write when only the cap would trim"
        );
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

    fn assert_fits(entry: &KvEntry) {
        let size = serde_json::to_vec(entry).expect("should serialize").len();
        assert!(
            size <= MAX_ENTRY_BYTES,
            "should fit the row cap, got {size}"
        );
    }

    #[test]
    fn over_cap_row_keeps_this_navigations_browser_uid() {
        // Arrange
        let registry = registry(&[]);
        let snapshot = over_cap_snapshot();
        let ingest = [PartnerIdUpdate::new("browser.example.com", "b-1")];
        let lookups = LookupResults::default();

        // Act
        let change = plan_write(&input(&snapshot, None, &ingest, &lookups, &registry));

        // Assert
        let Some(RowChange::Update { entry, .. }) = change else {
            panic!("should plan an update")
        };
        assert_fits(&entry);
        assert_eq!(
            entry
                .ids
                .get("browser.example.com")
                .map(|record| record.uid.as_str()),
            Some("b-1"),
            "should keep the browser UID that triggered the write"
        );
    }

    #[test]
    fn over_cap_row_keeps_this_navigations_provider_uid() {
        // Arrange
        let registry = registry(&["ids.example.com"]);
        let snapshot = over_cap_snapshot();
        let lookups = found("ids.example.com", &["p-1"]);

        // Act
        let change = plan_write(&input(&snapshot, None, &[], &lookups, &registry));

        // Assert
        let Some(RowChange::Update { entry, .. }) = change else {
            panic!("should plan an update")
        };
        assert_fits(&entry);
        assert_eq!(
            entry
                .ids
                .get("ids.example.com")
                .map(|record| record.uid.as_str()),
            Some("p-1"),
            "should keep the provider UID that triggered the write"
        );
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
    async fn provider_uid_wins_over_browser_uid_when_only_one_fits() {
        // Arrange: room for either new UID alone, not both.
        let registry = registry(&["ids.example.com"]);
        let entry = fill_to(live_entry(), MAX_ENTRY_BYTES - 800);
        let ingest = [PartnerIdUpdate::new("browser.example.com", "b".repeat(300))];
        let provider_uid = "p".repeat(300);
        let lookups = found("ids.example.com", &[provider_uid.as_str()]);

        // Act
        let change = plan_write(&input(
            &present(&entry).await,
            None,
            &ingest,
            &lookups,
            &registry,
        ));

        // Assert
        let Some(RowChange::Update { entry, .. }) = change else {
            panic!("should plan an update")
        };
        assert_fits(&entry);
        assert_eq!(
            entry
                .ids
                .get("ids.example.com")
                .map(|record| record.uid.as_str()),
            Some(provider_uid.as_str()),
            "should store the provider UID"
        );
        assert!(
            !entry.ids.contains_key("browser.example.com"),
            "should drop the browser UID, which the browser offers again"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn refresh_that_no_longer_fits_keeps_the_stored_provider_record() {
        // Arrange: the stored provider UID fits; its larger refresh does not.
        let registry = registry(&["ids.example.com"]);
        let entry = fill_to(provider_entry(&["p-old"]), MAX_ENTRY_BYTES - 300);
        let fresh = "p".repeat(900);
        let lookups = found("ids.example.com", &[fresh.as_str()]);

        // Act
        let change = plan_write(&input(
            &present(&entry).await,
            None,
            &[],
            &lookups,
            &registry,
        ));

        // Assert
        assert!(
            change.is_none(),
            "should keep the stored provider record rather than delete it"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rejected_refresh_keeps_another_providers_backoff_without_writing() {
        // Arrange: the stored record and another provider's deadline fit; the
        // larger refresh does not.
        let registry = registry(&["ids.example.com"]);
        let mut original = fill_to(provider_entry(&["p-old"]), MAX_ENTRY_BYTES - 300);
        original
            .retry_after
            .insert(ProviderId::new("other-provider"), 6000);
        let graph = KvIdentityGraph::in_memory("rejected-refresh");
        graph
            .create(EC_ID, &original)
            .await
            .expect("should seed row");
        let snapshot = graph.load_snapshot(EC_ID).await;
        let fresh = "p".repeat(900);
        let lookups = found("ids.example.com", &[fresh.as_str()]);

        // Act
        let change = plan_write(&input(&snapshot, None, &[], &lookups, &registry));
        let outcome = commit_after_response_lookups(
            &graph,
            AfterResponseWrite::for_test(),
            &registry,
            EC_ID,
            &lookups,
        )
        .await;

        // Assert
        assert!(
            change.is_none(),
            "should not write when the cap rejects the refresh"
        );
        assert_eq!(
            outcome,
            AfterResponseOutcome::Unchanged,
            "should skip the after-response write too"
        );
        assert_eq!(
            graph.load_snapshot(EC_ID).await.entry_for(EC_ID),
            Some(&original),
            "should keep the stored record and the other provider's deadline"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn refresh_trimmed_to_fit_keeps_the_backoff_that_still_fits() {
        // Arrange: the refresh's second UID does not fit, but after it is
        // dropped there is room for another provider's stored deadline.
        let registry = registry(&["ids.example.com"]);
        let mut original = fill_to(provider_entry(&["p-old"]), MAX_ENTRY_BYTES - 300);
        let provider = ProviderId::new("other-provider");
        original.retry_after.insert(provider.clone(), 6000);
        let oversized = "p".repeat(900);
        let lookups = found("ids.example.com", &["p-new", oversized.as_str()]);

        // Act
        let change = plan_write(&input(
            &present(&original).await,
            None,
            &[],
            &lookups,
            &registry,
        ));

        // Assert
        let Some(RowChange::Update { entry, .. }) = change else {
            panic!("should store the trimmed refresh, got {change:?}")
        };
        assert_eq!(
            entry.ids["ids.example.com"].uid, "p-new",
            "should keep the refresh's first UID"
        );
        assert_eq!(
            entry.retry_after.get(&provider),
            Some(&6000),
            "should keep the stored deadline that fits beside the final UIDs"
        );
        assert_fits(&entry);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn browser_ingest_never_evicts_a_stored_record_to_fit() {
        // Arrange: a stored provider record plus fillers, just under the cap.
        let registry = registry(&["ids.example.com"]);
        let big: Vec<String> = (0..18)
            .map(|i| format!("{i:03}{}", "x".repeat(500)))
            .collect();
        let ids: Vec<&str> = big.iter().map(String::as_str).collect();
        let mut entry = provider_entry(&ids);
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
                > MAX_ENTRY_BYTES - 200
            {
                break;
            }
            entry = candidate;
            filler += 1;
        }
        let ingest = [PartnerIdUpdate::new("browser.example.com", "b".repeat(500))];
        let lookups = LookupResults::default();

        // Act
        let change = plan_write(&input(
            &present(&entry).await,
            None,
            &ingest,
            &lookups,
            &registry,
        ));

        // Assert: the browser UID is dropped, so nothing changes.
        assert!(
            change.is_none(),
            "should drop the new browser UID rather than evict a stored record"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn found_result_never_restores_uids_over_a_newer_opt_out() {
        // Arrange: another request recorded the opt-out after this lookup ran.
        let registry = registry(&["ids.example.com"]);
        let mut entry = live_entry();
        entry.opt_outs.insert(
            ProviderId::new("example-provider"),
            2000 + OPT_OUT_MEMORY_SECONDS,
        );
        let lookups = found("ids.example.com", &["p-restored"]);

        // Act
        let change = plan_write(&input(
            &present(&entry).await,
            None,
            &[],
            &lookups,
            &registry,
        ));

        // Assert
        assert!(
            change.is_none(),
            "should not write the opted-out provider's older result"
        );
    }

    fn cookie_opt_out() -> LookupResults {
        LookupResults::new(
            EC_ID,
            vec![ProviderLookup {
                provider: ProviderId::new("example-provider"),
                status: LookupStatus::OptedOut,
                retry: RetryAction::Clear,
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

    #[tokio::test(flavor = "current_thread")]
    async fn found_result_dispatched_before_a_newer_cookie_opt_out_is_discarded() {
        // Arrange: a cookie opt-out removed the source at 1990, after this
        // lookup was dispatched against a row without that revocation.
        let registry = registry(&["ids.example.com"]);
        let provider = ProviderId::new("example-provider");
        let mut entry = live_entry();
        entry.revocations.insert(provider.clone(), 1990);
        let stale = found("ids.example.com", &["late-result"]);
        let fresh = found("ids.example.com", &["new-id"])
            .dispatched_with(std::iter::once((provider, 1990)).collect());

        // Act
        let stale_change = plan_write(&input(&present(&entry).await, None, &[], &stale, &registry));
        let fresh_change = plan_write(&input(&present(&entry).await, None, &[], &fresh, &registry))
            .expect("should plan update");

        // Assert
        assert!(
            stale_change.is_none(),
            "should not restore the source with a result the opt-out superseded"
        );
        let RowChange::Update { entry, .. } = fresh_change else {
            panic!("should update existing row")
        };
        assert_eq!(
            entry.ids["ids.example.com"].uid, "new-id",
            "should write a result dispatched after the opt-out"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn removed_owners_uid_is_pruned_with_the_next_real_write() {
        // Arrange: no provider owns the stored UID any more.
        let registry = PartnerRegistry::from_config(&[
            partner("browser.example.com"),
            partner("ids.example.com"),
        ])
        .expect("should configure partners without providers");
        let snapshot = present(&provider_entry(&["orphan-uid"])).await;

        // Act
        let change = plan_write(&WritePlanInput {
            ec_id: EC_ID,
            snapshot: &snapshot,
            new_entry: None,
            browser_ingest: &[PartnerIdUpdate::new("browser.example.com", "browser-uid")],
            lookups: &LookupResults::default(),
            registry: &registry,
            now: UnixSeconds::new(1001),
        });

        // Assert
        let Some(RowChange::Update { entry, .. }) = change else {
            panic!("should plan the browser write")
        };
        assert!(
            !entry.ids.contains_key("ids.example.com"),
            "should prune the orphan record and its legacy alias"
        );
        assert_eq!(
            entry.ids["browser.example.com"].uid, "browser-uid",
            "should preserve the unrelated write"
        );
    }
}
