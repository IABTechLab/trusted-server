//! The follow-up write of after-response identity lookups.
//!
//! Providers configured with `collect = "after_response"` are dispatched only
//! after the navigation's response has been sent, so their latency never
//! delays the page. Their validated results reach the row in one follow-up
//! update, guarded by the row's current generation, and are served from the
//! next page load. An update that loses its CAS is re-planned once against a
//! fresh read, in the store's bounded update that
//! [`KvIdentityGraph::commit_after_response`] makes. Browser
//! ingest never runs here: it belongs to the navigation's own write.

use super::coordinator::results::LookupResults;
use super::eid_types::UnixSeconds;
use super::kv::KvIdentityGraph;
use super::kv_types::KvEntry;
use super::page_load::{AfterResponseRejection, AfterResponseWrite, RowChange};
use super::registry::PartnerRegistry;
use super::write_plan::{WritePlanInput, plan_write};
use super::{EcKvSnapshot, current_timestamp, log_id};

/// What the follow-up write did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, derive_more::Display)]
pub enum AfterResponseOutcome {
    /// The row was updated with the after-response results.
    #[display("written")]
    Written,
    /// The results would not change the row.
    #[display("unchanged")]
    Unchanged,
    /// The row is missing or withdrawn, so nothing was written.
    #[display("no_row")]
    NoRow,
    /// The row changed since each read, the retry's included; the results
    /// are dropped.
    #[display("conflict")]
    Conflict,
    /// After a conflict, the re-read returned the generation that lost or no
    /// row, so it was stale; the results are dropped without a second write.
    #[display("stale_read")]
    StaleRead,
    /// Reading the row or writing it failed.
    #[display("failed")]
    Failed,
}

/// Whether after-response lookups may be dispatched for `ec_id`.
///
/// They run only for an EC that existed before this navigation and whose row,
/// read after the response was sent, is live and consented. An EC minted on
/// this navigation is skipped: no partner can know it yet, and its new row
/// may not be readable so soon. Its lookups run from the next navigation.
#[must_use]
pub fn after_response_lookups_allowed(
    snapshot: &EcKvSnapshot,
    ec_id: &str,
    ec_generated: bool,
) -> bool {
    !ec_generated
        && snapshot
            .entry_for(ec_id)
            .is_some_and(|entry| entry.consent.ok)
}

/// Applies after-response lookup results to the row of `ec_id`.
///
/// Re-reads the row just before writing, plans an update from `lookups`
/// alone against it, and writes it, guarded by that read's generation.
/// Reading here rather than before dispatch keeps the window in which another
/// write can conflict to the gap between this read and the write. When the
/// write conflicts, [`KvIdentityGraph::commit_after_response`] reads the row
/// and plans the update once more, so the retry sees every write since, a
/// newer opt-out's revocation or a withdrawal's tombstone included, and never
/// resends the stale plan. The `permit` is consumed whether or not a write is
/// made, and at most one write lands.
///
/// Logs one line with the outcome and the number of conflicts.
///
/// # Performance
///
/// At most two KV reads, skipped when no lookup can change the row, and as
/// many conditional KV writes; the second of each only after a conflict.
/// Runs after the response has been sent, so it adds no page latency.
pub async fn commit_after_response_lookups(
    graph: &KvIdentityGraph,
    permit: AfterResponseWrite,
    registry: &PartnerRegistry,
    ec_id: &str,
    lookups: &LookupResults,
) -> AfterResponseOutcome {
    let (outcome, conflicts) = write_lookups(graph, permit, registry, ec_id, lookups).await;
    log::info!("After-response lookups: write outcome={outcome} conflicts={conflicts}");
    outcome
}

/// Plans and writes the follow-up update, returning its outcome and the
/// number of attempts that conflicted.
async fn write_lookups(
    graph: &KvIdentityGraph,
    permit: AfterResponseWrite,
    registry: &PartnerRegistry,
    ec_id: &str,
    lookups: &LookupResults,
) -> (AfterResponseOutcome, u8) {
    // Fresh misses and failures also change retry memory. A newly reported
    // opt-out clears every source of its provider, which claims at least one;
    // a remembered one clears only sources the row still stores, so a
    // navigation that finds nothing left to clear needs no re-read.
    let can_change = lookups.iter().any(|lookup| {
        !lookup.entries.is_empty()
            || !lookup.cleared.is_empty()
            || lookup.retry.delay_seconds().is_some()
    });
    if !can_change {
        return (AfterResponseOutcome::Unchanged, 0);
    }
    let commit = graph
        .commit_after_response(permit, ec_id, |snapshot| {
            plan_follow_up(snapshot, registry, ec_id, lookups)
        })
        .await;
    let outcome = match commit.result {
        Ok(()) => AfterResponseOutcome::Written,
        Err(AfterResponseRejection::Skipped(outcome)) => outcome,
        Err(AfterResponseRejection::Conflict) => AfterResponseOutcome::Conflict,
        Err(AfterResponseRejection::StaleRead) => AfterResponseOutcome::StaleRead,
        Err(AfterResponseRejection::StoreFailed(report)) => {
            log::warn!(
                "After-response lookups: the store fails for the row of '{}': {}",
                log_id(ec_id),
                report.current_context()
            );
            AfterResponseOutcome::Failed
        }
        Err(AfterResponseRejection::WriteFailed(report)) => {
            log::warn!(
                "After-response write for '{}' fails: {}",
                log_id(ec_id),
                report.current_context()
            );
            AfterResponseOutcome::Failed
        }
    };
    (outcome, commit.conflicts)
}

/// Plans the update `lookups` make to the row of `ec_id` as `snapshot` holds
/// it.
///
/// Returns the outcome to report when there is nothing to write.
fn plan_follow_up(
    snapshot: &EcKvSnapshot,
    registry: &PartnerRegistry,
    ec_id: &str,
    lookups: &LookupResults,
) -> Result<KvEntry, AfterResponseOutcome> {
    if !matches!(snapshot, EcKvSnapshot::Present { .. }) {
        log::info!(
            "After-response lookups: no row for '{}', skipping write",
            log_id(ec_id)
        );
        return Err(AfterResponseOutcome::NoRow);
    }
    let change = plan_write(&WritePlanInput {
        ec_id,
        snapshot,
        new_entry: None,
        browser_ingest: &[],
        lookups,
        registry,
        now: UnixSeconds::new(current_timestamp()),
        consent_refresh: None,
    });
    let Some(change) = change else {
        // A withdrawn row also plans no change.
        return Err(match snapshot.entry_for(ec_id) {
            Some(entry) if entry.consent.ok => AfterResponseOutcome::Unchanged,
            _ => AfterResponseOutcome::NoRow,
        });
    };
    // The store guards the write with the generation it read, which is the
    // one this plan expects.
    let RowChange::Update { entry, .. } = change else {
        log::warn!(
            "After-response lookups: unexpected row change for '{}', skipping write",
            log_id(ec_id)
        );
        return Err(AfterResponseOutcome::Failed);
    };
    Ok(entry)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ec::coordinator::results::{
        DropCounts, LookupStatus, OptOutMemory, ProviderLookup, RetryAction, SkipReason,
    };
    use crate::ec::eid_types::{
        AgentType, EidFields, Expiry, MAX_EXPIRY_SECS, ProviderId, SourceDomain, UidValue,
        UnixSeconds,
    };
    use crate::ec::kv_backend::test_support::{
        ConflictInjectingEcKv, FailingEcKv, InMemoryEcKv, WriteFailingEcKv,
    };
    use crate::ec::kv_backend::{
        EcKvLookup, EcKvStore, EcKvWrite, EcKvWriteMode, EcKvWriteOutcome,
    };
    use crate::ec::kv_types::{KvEid, KvPartnerId, KvUid};
    use crate::error::TrustedServerError;
    use crate::settings::EcPartner;
    use error_stack::Report;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    /// A graph over `store`, seeded with a live row, sharing the store so a
    /// test can inspect it afterwards.
    async fn seeded_graph(store: &Arc<ConflictInjectingEcKv>) -> KvIdentityGraph {
        store.seed(EC_ID, &live_entry()).await;
        KvIdentityGraph::shared_with_record_update(
            Arc::clone(store) as Arc<dyn EcKvStore + Send + Sync>
        )
    }

    /// A store where `race` changes the row before each of the first
    /// `conflicts` conditional writes.
    fn racing(
        conflicts: u32,
        race: impl Fn(&mut KvEntry) + Send + Sync + 'static,
    ) -> Arc<ConflictInjectingEcKv> {
        Arc::new(ConflictInjectingEcKv::racing(conflicts, race))
    }

    fn browser_write(entry: &mut KvEntry) {
        entry.ids.insert(
            "browser.example.com".to_owned(),
            KvPartnerId::single("b-2".to_owned()),
        );
    }

    const EC_ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.ABC123";

    fn registry() -> PartnerRegistry {
        let partners: Vec<EcPartner> = ["browser.example.com", "ids.example.com"]
            .iter()
            .map(|source| {
                serde_json::from_value(serde_json::json!({
                    "name": source,
                    "source_domain": source,
                    "bidstream_enabled": true,
                }))
                .expect("should build partner")
            })
            .collect();
        let mut registry = PartnerRegistry::from_config(&partners).expect("should build registry");
        assert!(
            registry.mark_provider_owned(
                "ids.example.com",
                crate::ec::eid_types::ProviderId::new("example-provider"),
                None
            ),
            "should mark the provider source as owned"
        );
        registry = registry.with_stored_owner("example-provider", &["ids.example.com"], None);
        registry
    }

    fn live_entry() -> KvEntry {
        let mut entry = KvEntry::tombstone(1000);
        entry.consent.ok = true;
        entry
    }

    /// A lookup that found `id`, stored as validation stores a UID with no
    /// stated expiry.
    fn found(ec_id: &str, id: &str) -> LookupResults {
        let uid = KvUid::new(
            UidValue::try_from(id).expect("should build uid"),
            AgentType::try_from(1).expect("should build atype"),
            None,
            Some(ProviderId::new("example-provider")),
            Expiry::At(UnixSeconds::new(current_timestamp() + MAX_EXPIRY_SECS)),
        );
        LookupResults::new(
            ec_id,
            vec![ProviderLookup {
                provider: ProviderId::new("example-provider"),
                status: LookupStatus::Found {
                    kept: 1,
                    dropped: DropCounts::default(),
                },
                retry: RetryAction::Clear,
                entries: vec![(
                    SourceDomain::try_from("ids.example.com").expect("should build source"),
                    vec![KvEid::new(EidFields::default(), vec![uid])],
                )],
                cleared: Vec::new(),
                opt_out: OptOutMemory::Unchanged,
            }],
        )
    }

    async fn stored_uid(graph: &KvIdentityGraph, source: &str) -> Option<String> {
        graph
            .load_snapshot(EC_ID)
            .await
            .entry_for(EC_ID)
            .and_then(|entry| entry.ids.get(source).map(|record| record.uid.clone()))
    }

    #[tokio::test(flavor = "current_thread")]
    async fn results_with_nothing_to_persist_skip_the_row_read() {
        let not_due = LookupResults::new(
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

        for (case, results) in [
            ("no results", LookupResults::new(EC_ID, Vec::new())),
            ("all providers not due", not_due),
            (
                "already-accounted opt-out",
                opt_out(LookupStatus::Skipped(SkipReason::OptedOut), Vec::new()),
            ),
        ] {
            let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let graph = KvIdentityGraph::counting("counting-store", std::sync::Arc::clone(&reads));

            let outcome = commit_after_response_lookups(
                &graph,
                AfterResponseWrite::for_test(),
                &registry(),
                EC_ID,
                &results,
            )
            .await;

            assert_eq!(
                outcome,
                AfterResponseOutcome::Unchanged,
                "{case}: should stop without work"
            );
            assert_eq!(
                reads.load(std::sync::atomic::Ordering::Relaxed),
                0,
                "{case}: should not re-read the row"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn writes_only_new_after_response_results_for_the_same_ec() {
        let other = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb.ABC123";
        for (case, ec, expected, uid) in [
            (
                "matching EC",
                EC_ID,
                AfterResponseOutcome::Written,
                Some("p-1"),
            ),
            ("wrong EC", other, AfterResponseOutcome::Unchanged, None),
        ] {
            let graph = KvIdentityGraph::in_memory("after-response");
            let mut entry = live_entry();
            entry.ids.insert(
                "browser.example.com".to_owned(),
                KvPartnerId::single("b-1".to_owned()),
            );
            graph.create(EC_ID, &entry).await.expect("should seed row");
            let results = found(ec, "p-1");

            let outcome = commit_after_response_lookups(
                &graph,
                AfterResponseWrite::for_test(),
                &registry(),
                EC_ID,
                &results,
            )
            .await;
            let repeated = commit_after_response_lookups(
                &graph,
                AfterResponseWrite::for_test(),
                &registry(),
                EC_ID,
                &results,
            )
            .await;

            assert_eq!(outcome, expected, "{case}: should classify the first write");
            assert_eq!(
                repeated,
                AfterResponseOutcome::Unchanged,
                "{case}: should not rewrite identical results"
            );
            assert_eq!(
                stored_uid(&graph, "ids.example.com").await.as_deref(),
                uid,
                "{case}: should store results only for the right EC"
            );
            assert_eq!(
                stored_uid(&graph, "browser.example.com").await.as_deref(),
                Some("b-1"),
                "{case}: should keep the browser UID written by the page load"
            );
        }
    }

    /// A found result for `ids.example.com` carrying `id`, expiring at
    /// `until`, from a provider that keeps fresher stored UIDs.
    fn expiring_found(id: &str, until: u64) -> LookupResults {
        let uid = KvUid::new(
            UidValue::try_from(id).expect("should build uid"),
            AgentType::try_from(1).expect("should build atype"),
            None,
            Some(ProviderId::new("example-provider")),
            Expiry::At(UnixSeconds::new(until)),
        );
        let found = found(EC_ID, id);
        let mut lookup = found.iter().next().expect("should hold a lookup").clone();
        lookup.entries = vec![(
            SourceDomain::try_from("ids.example.com").expect("should build source"),
            vec![KvEid::new(EidFields::default(), vec![uid])],
        )];
        let mut results = LookupResults::new(EC_ID, vec![lookup]);
        results.set_keeps_fresher_stored_uids(
            std::iter::once(ProviderId::new("example-provider")).collect(),
        );
        results
    }

    /// A competing request storing a token that expires at `until`.
    fn refresh_write(until: u64) -> impl Fn(&mut KvEntry) + Send + Sync + 'static {
        move |entry| {
            let uid = KvUid::new(
                UidValue::try_from("fresh").expect("should build uid"),
                AgentType::try_from(1).expect("should build atype"),
                None,
                Some(ProviderId::new("example-provider")),
                Expiry::At(UnixSeconds::new(until)),
            );
            entry.ids.insert(
                "ids.example.com".to_owned(),
                KvPartnerId::from_eids(
                    vec![KvEid::new(EidFields::default(), vec![uid])],
                    UnixSeconds::new(1000),
                )
                .expect("should build record"),
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_retry_keeps_a_fresher_uid_stored_while_the_lookup_was_in_flight() {
        // Arrange: the row is read before a competing request refreshes the
        // source, so the first plan loses its CAS and the retry re-plans.
        let store = racing(1, refresh_write(current_timestamp() + 10_000));
        let graph = seeded_graph(&store).await;

        // Act
        let (outcome, conflicts) = write_lookups(
            &graph,
            AfterResponseWrite::for_test(),
            &registry(),
            EC_ID,
            &expiring_found("stale", current_timestamp() + 60),
        )
        .await;

        // Assert
        assert_eq!(conflicts, 1, "should lose the first CAS to the refresh");
        assert_eq!(
            outcome,
            AfterResponseOutcome::Unchanged,
            "should find nothing to write once the retry sees the fresher UID"
        );
        assert_eq!(
            stored_uid(&graph, "ids.example.com").await.as_deref(),
            Some("fresh"),
            "should keep the token the competing request stored"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn writes_against_the_row_as_read_just_before_the_write() {
        // Arrange
        let graph = KvIdentityGraph::in_memory("after-response-reread");
        graph
            .create(EC_ID, &live_entry())
            .await
            .expect("should seed row");
        let read_before_dispatch = graph.load_snapshot(EC_ID).await;
        graph
            .upsert_partner_id(EC_ID, "browser.example.com", "b-2")
            .await
            .expect("should rewrite the row as another request would");
        assert_ne!(
            graph.load_snapshot(EC_ID).await,
            read_before_dispatch,
            "should change the row after the dispatch read"
        );

        // Act
        let outcome = commit_after_response_lookups(
            &graph,
            AfterResponseWrite::for_test(),
            &registry(),
            EC_ID,
            &found(EC_ID, "p-1"),
        )
        .await;

        // Assert
        assert_eq!(
            outcome,
            AfterResponseOutcome::Written,
            "should not conflict with a write made while the lookups ran"
        );
        assert_eq!(
            stored_uid(&graph, "browser.example.com").await.as_deref(),
            Some("b-2"),
            "should keep the other request's write"
        );
        assert_eq!(
            stored_uid(&graph, "ids.example.com").await.as_deref(),
            Some("p-1"),
            "should store the provider UID"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn after_response_retries_only_against_an_eligible_fresh_read() {
        let stale = Arc::new(ConflictInjectingEcKv::new(2));
        let missing = Arc::new(ConflictInjectingEcKv::new(2).missing_reads_after_conflict());
        let failing = Arc::new(
            ConflictInjectingEcKv::racing(1, browser_write).failing_reads_after_conflict(),
        );
        let opted_out = racing(1, |entry| {
            entry
                .revocations
                .insert(ProviderId::new("example-provider"), current_timestamp());
        });
        let withdrawn = racing(1, |entry| *entry = KvEntry::tombstone(1000));

        for (case, store, expected, attempts, remaining, expected_uid) in [
            (
                "retry succeeds after a competing write",
                racing(1, browser_write),
                AfterResponseOutcome::Written,
                1,
                Some(0),
                Some(Some("p-1")),
            ),
            (
                "retry also conflicts",
                racing(3, browser_write),
                AfterResponseOutcome::Conflict,
                2,
                Some(1),
                Some(None),
            ),
            (
                "stale generation",
                stale,
                AfterResponseOutcome::StaleRead,
                1,
                Some(1),
                Some(None),
            ),
            (
                "stale replica misses a known row",
                missing,
                AfterResponseOutcome::StaleRead,
                1,
                Some(1),
                None,
            ),
            (
                "read error",
                failing,
                AfterResponseOutcome::Failed,
                1,
                None,
                None,
            ),
            (
                "new provider opt-out",
                opted_out,
                AfterResponseOutcome::Unchanged,
                1,
                None,
                Some(None),
            ),
            (
                "new withdrawal",
                withdrawn,
                AfterResponseOutcome::NoRow,
                1,
                None,
                Some(None),
            ),
        ] {
            let graph = seeded_graph(&store).await;

            let (outcome, conflicts) = write_lookups(
                &graph,
                AfterResponseWrite::for_test(),
                &registry(),
                EC_ID,
                &found(EC_ID, "p-1"),
            )
            .await;

            assert_eq!(outcome, expected, "{case}: should report the write outcome");
            assert_eq!(
                conflicts, attempts,
                "{case}: should count the expected conflicts"
            );
            if let Some(remaining) = remaining {
                assert_eq!(
                    store.conflicts_remaining(),
                    remaining,
                    "{case}: should stop after the expected attempts"
                );
            }
            if let Some(expected_uid) = expected_uid {
                assert_eq!(
                    stored_uid(&graph, "ids.example.com").await.as_deref(),
                    expected_uid,
                    "{case}: should store the UID only after a successful write"
                );
            }
            if expected == AfterResponseOutcome::Written {
                assert_eq!(
                    stored_uid(&graph, "browser.example.com").await.as_deref(),
                    Some("b-2"),
                    "{case}: should keep the write that won the first CAS"
                );
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_failed_read_reports_failed() {
        // Arrange
        let graph = KvIdentityGraph::with_record_update(FailingEcKv::new("after-response-failing"));

        // Act
        let (outcome, conflicts) = write_lookups(
            &graph,
            AfterResponseWrite::for_test(),
            &registry(),
            EC_ID,
            &found(EC_ID, "p-1"),
        )
        .await;

        // Assert
        assert_eq!(
            outcome,
            AfterResponseOutcome::Failed,
            "should report a failed read as failed, not as a missing row"
        );
        assert_eq!(conflicts, 0, "should count no conflict");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_store_error_is_not_retried() {
        // Arrange: reads succeed, every write fails.
        let store = Arc::new(WriteFailingEcKv::new());
        let (body, metadata) =
            KvIdentityGraph::serialize_entry_for_test(&live_entry(), "write-failing-store")
                .expect("should serialize the seeded row");
        store.seed(EC_ID, &body, &metadata).await;
        let graph = KvIdentityGraph::shared_with_record_update(
            Arc::clone(&store) as Arc<dyn EcKvStore + Send + Sync>
        );

        // Act
        let (outcome, conflicts) = write_lookups(
            &graph,
            AfterResponseWrite::for_test(),
            &registry(),
            EC_ID,
            &found(EC_ID, "p-1"),
        )
        .await;

        // Assert
        assert_eq!(
            outcome,
            AfterResponseOutcome::Failed,
            "should report the store error"
        );
        assert_eq!(conflicts, 0, "should count no conflict");
        assert_eq!(store.inserts(), 1, "should not retry a store error");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn single_write_fallback_requires_a_live_row() {
        for (case, entry, expected, uid) in [
            (
                "live",
                live_entry(),
                AfterResponseOutcome::Written,
                Some("p-1"),
            ),
            (
                "withdrawn",
                KvEntry::tombstone(1000),
                AfterResponseOutcome::NoRow,
                None,
            ),
            (
                "revived since dispatch",
                revived_entry(),
                AfterResponseOutcome::Unchanged,
                None,
            ),
        ] {
            let graph = KvIdentityGraph::new(InMemoryEcKv::new("single-write-store"));
            graph.create(EC_ID, &entry).await.expect("should seed row");

            let (outcome, conflicts) = write_lookups(
                &graph,
                AfterResponseWrite::for_test(),
                &registry(),
                EC_ID,
                &found(EC_ID, "p-1"),
            )
            .await;

            assert_eq!(
                outcome, expected,
                "{case}: should report the fallback outcome"
            );
            assert_eq!(conflicts, 0, "{case}: should see no conflicts");
            assert_eq!(
                stored_uid(&graph, "ids.example.com").await.as_deref(),
                uid,
                "{case}: should store the UID only for the live row the dispatch read"
            );
        }
    }

    /// A found UID for `id` that the vendor's cookies showed as an opt-back-in,
    /// dispatched while the row remembered an opt-out ending at `until`.
    fn opt_back_in(id: &str, until: u64) -> LookupResults {
        let found = found(EC_ID, id);
        let lookup = found.iter().next().expect("should hold a lookup").clone();
        LookupResults::new(
            EC_ID,
            vec![ProviderLookup {
                opt_out: OptOutMemory::Forget,
                ..lookup
            }],
        )
        .dispatched_with_opt_outs(
            std::iter::once((ProviderId::new("example-provider"), until)).collect(),
        )
    }

    /// The end time of a remembered opt-out the lookups were dispatched with.
    const DISPATCHED_OPT_OUT_UNTIL: u64 = 1;

    /// A live opt-out of the provider, remembered with no UID after dispatch.
    fn newer_opt_out(entry: &mut KvEntry) {
        entry.opt_outs.insert(
            ProviderId::new("example-provider"),
            current_timestamp() + 60 * 60,
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_opt_back_in_does_not_erase_an_opt_out_remembered_before_the_first_read() {
        // Arrange: a newer request remembered the provider's opt-out, with no
        // UID to remove, after the opt-back-in was dispatched and before its
        // first read.
        let store = racing(0, |_| {});
        let mut row = live_entry();
        newer_opt_out(&mut row);
        store.seed(EC_ID, &row).await;
        let graph = KvIdentityGraph::shared_with_record_update(
            Arc::clone(&store) as Arc<dyn EcKvStore + Send + Sync>
        );

        // Act
        let (outcome, conflicts) = write_lookups(
            &graph,
            AfterResponseWrite::for_test(),
            &registry(),
            EC_ID,
            &opt_back_in("p-1", DISPATCHED_OPT_OUT_UNTIL),
        )
        .await;

        // Assert
        assert_eq!(
            outcome,
            AfterResponseOutcome::Unchanged,
            "should discard the opt-back-in the newer opt-out superseded"
        );
        assert_eq!(conflicts, 0, "should not conflict");
        let stored = graph.load_snapshot(EC_ID).await;
        let entry = stored.entry_for(EC_ID).expect("should keep the row");
        assert!(
            entry
                .opt_outs
                .contains_key(&ProviderId::new("example-provider")),
            "should keep the newer opt-out"
        );
        assert!(
            stored_uid(&graph, "ids.example.com").await.is_none(),
            "should not store the stale UID"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_retry_discards_an_opt_back_in_superseded_by_an_opt_out_remembered_since() {
        // Arrange: a newer request remembers the provider's opt-out, with no
        // UID to remove, between the first read and its CAS.
        let store = racing(1, newer_opt_out);
        let graph = seeded_graph(&store).await;

        // Act
        let (outcome, conflicts) = write_lookups(
            &graph,
            AfterResponseWrite::for_test(),
            &registry(),
            EC_ID,
            &opt_back_in("p-1", DISPATCHED_OPT_OUT_UNTIL),
        )
        .await;

        // Assert
        assert_eq!(
            outcome,
            AfterResponseOutcome::Unchanged,
            "should re-plan against the newer opt-out and find nothing to write"
        );
        assert_eq!(conflicts, 1, "should count the first attempt's conflict");
        let stored = graph.load_snapshot(EC_ID).await;
        let entry = stored.entry_for(EC_ID).expect("should keep the row");
        assert!(
            entry
                .opt_outs
                .contains_key(&ProviderId::new("example-provider")),
            "should keep the newer opt-out"
        );
        assert!(
            stored_uid(&graph, "ids.example.com").await.is_none(),
            "should not store the stale UID"
        );
    }

    /// The revival marker of [`revived_entry`].
    const REVIVAL: u64 = 7;

    /// The row as withdrawn and granted again since a dispatch that read
    /// [`live_entry`]: live, with a revival marker that dispatch did not see.
    fn revived_entry() -> KvEntry {
        let mut entry = live_entry();
        entry.consent.revival = Some(REVIVAL);
        entry
    }

    /// Withdraws the row with a tombstone stamped `at`, as a node whose clock
    /// reads `at` writes it, then grants consent again through the revive
    /// path.
    async fn withdraw_and_revive(graph: &KvIdentityGraph, store: &ConflictInjectingEcKv, at: u64) {
        let (body, metadata) =
            KvIdentityGraph::serialize_entry_for_test(&KvEntry::tombstone(at), store.store_name())
                .expect("should serialize the tombstone");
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
            .expect("should write the tombstone");
        graph
            .create_or_revive(EC_ID, &live_entry())
            .await
            .expect("should revive the row");
    }

    /// The revival marker of the stored row, as a dispatch reads it.
    async fn stored_revival(graph: &KvIdentityGraph) -> Option<u64> {
        graph
            .load_snapshot(EC_ID)
            .await
            .entry_for(EC_ID)
            .expect("should hold a row")
            .consent
            .revival
    }

    #[tokio::test(flavor = "current_thread")]
    async fn discards_results_dispatched_before_a_withdrawal_and_revive() {
        let created = live_entry().created;
        for (case, earlier_revivals, tombstone_at) in [
            // A node whose clock runs a second behind stamps the tombstone
            // before the withdrawn row's creation.
            ("one revival after an early tombstone", 0, created - 1),
            ("a second revival in the same second", 1, created),
        ] {
            // Arrange: the lookups read the row, which was then withdrawn and
            // revived before the follow-up read.
            let store = racing(0, |_| {});
            let graph = seeded_graph(&store).await;
            for _ in 0..earlier_revivals {
                withdraw_and_revive(&graph, &store, tombstone_at).await;
            }
            let lookups = found(EC_ID, "p-1").dispatched_for_revival(stored_revival(&graph).await);
            withdraw_and_revive(&graph, &store, tombstone_at).await;

            // Act
            let (outcome, conflicts) = write_lookups(
                &graph,
                AfterResponseWrite::for_test(),
                &registry(),
                EC_ID,
                &lookups,
            )
            .await;

            // Assert
            assert_eq!(
                outcome,
                AfterResponseOutcome::Unchanged,
                "{case}: should write nothing to the revived row"
            );
            assert_eq!(conflicts, 0, "{case}: should not conflict");
            assert!(
                stored_uid(&graph, "ids.example.com").await.is_none(),
                "{case}: should not restore a UID from the earlier consent"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn writes_results_dispatched_against_a_revived_row_after_an_ordinary_write() {
        // Arrange: the lookups read a revived row, and a browser write lands
        // between the follow-up's first read and its CAS.
        let store = racing(1, browser_write);
        store.seed(EC_ID, &revived_entry()).await;
        let graph = KvIdentityGraph::shared_with_record_update(
            Arc::clone(&store) as Arc<dyn EcKvStore + Send + Sync>
        );
        let lookups = found(EC_ID, "p-1").dispatched_for_revival(stored_revival(&graph).await);

        // Act
        let (outcome, conflicts) = write_lookups(
            &graph,
            AfterResponseWrite::for_test(),
            &registry(),
            EC_ID,
            &lookups,
        )
        .await;

        // Assert
        assert_eq!(
            outcome,
            AfterResponseOutcome::Written,
            "should write the results on the retry"
        );
        assert_eq!(conflicts, 1, "should count the first attempt's conflict");
        assert_eq!(
            stored_uid(&graph, "ids.example.com").await.as_deref(),
            Some("p-1"),
            "should store the provider UID"
        );
        assert_eq!(
            stored_uid(&graph, "browser.example.com").await.as_deref(),
            Some("b-2"),
            "should keep the concurrent browser write"
        );
        assert_eq!(
            stored_revival(&graph).await,
            Some(REVIVAL),
            "should keep the row's revival marker through both writes"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_retry_discards_results_dispatched_before_a_withdrawal_and_revive() {
        // Arrange: the row is withdrawn and revived between the first read
        // and its CAS.
        let store = racing(1, |entry| *entry = revived_entry());
        let graph = seeded_graph(&store).await;
        let lookups = found(EC_ID, "p-1").dispatched_for_revival(stored_revival(&graph).await);

        // Act
        let (outcome, conflicts) = write_lookups(
            &graph,
            AfterResponseWrite::for_test(),
            &registry(),
            EC_ID,
            &lookups,
        )
        .await;

        // Assert
        assert_eq!(
            outcome,
            AfterResponseOutcome::Unchanged,
            "should write nothing on the retry to the revived row"
        );
        assert_eq!(conflicts, 1, "should count the first attempt's conflict");
        assert!(
            stored_uid(&graph, "ids.example.com").await.is_none(),
            "should not restore a UID from the earlier consent"
        );
    }

    /// A store without a conditional update whose first write is preceded by
    /// a concurrent withdrawal's tombstone, landing between the follow-up's
    /// read and its write.
    struct WithdrawnBeforeWriteEcKv {
        inner: InMemoryEcKv,
        withdraw_next_write: Arc<AtomicBool>,
    }

    #[async_trait::async_trait(?Send)]
    impl EcKvStore for WithdrawnBeforeWriteEcKv {
        fn store_name(&self) -> &str {
            self.inner.store_name()
        }

        async fn lookup(
            &self,
            key: &str,
        ) -> Result<Option<EcKvLookup>, Report<TrustedServerError>> {
            self.inner.lookup(key).await
        }

        async fn key_exists(&self, key: &str) -> Result<bool, Report<TrustedServerError>> {
            self.inner.key_exists(key).await
        }

        async fn insert(
            &self,
            key: &str,
            write: EcKvWrite<'_>,
        ) -> Result<EcKvWriteOutcome, Report<TrustedServerError>> {
            if self.withdraw_next_write.swap(false, Ordering::SeqCst) {
                let (body, metadata) = KvIdentityGraph::serialize_entry_for_test(
                    &KvEntry::tombstone(1000),
                    self.store_name(),
                )
                .expect("should serialize the withdrawal");
                self.inner
                    .insert(
                        key,
                        EcKvWrite {
                            body: &body,
                            metadata: &metadata,
                            ttl: write.ttl,
                            mode: EcKvWriteMode::Overwrite,
                        },
                    )
                    .await?;
            }
            self.inner.insert(key, write).await
        }

        async fn list_keys_with_prefix(
            &self,
            prefix: &str,
            limit: u32,
        ) -> Result<Vec<String>, Report<TrustedServerError>> {
            self.inner.list_keys_with_prefix(prefix, limit).await
        }

        async fn delete(&self, key: &str) -> Result<(), Report<TrustedServerError>> {
            self.inner.delete(key).await
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_store_without_a_conditional_update_never_revives_a_concurrent_withdrawal() {
        // Arrange: a live row on a store without a conditional update, and a
        // withdrawal that lands between the follow-up's read and its write.
        let withdraw_next_write = Arc::new(AtomicBool::new(false));
        let graph = KvIdentityGraph::new(WithdrawnBeforeWriteEcKv {
            inner: InMemoryEcKv::new("no-update-store"),
            withdraw_next_write: Arc::clone(&withdraw_next_write),
        });
        graph
            .create(EC_ID, &live_entry())
            .await
            .expect("should seed row");
        withdraw_next_write.store(true, Ordering::SeqCst);

        // Act
        let (outcome, _conflicts) = write_lookups(
            &graph,
            AfterResponseWrite::for_test(),
            &registry(),
            EC_ID,
            &found(EC_ID, "p-1"),
        )
        .await;

        // Assert
        let (row, _generation) = graph
            .get(EC_ID)
            .await
            .expect("should read the row")
            .expect("should keep the row");
        assert!(
            !row.consent.ok,
            "should keep the concurrent withdrawal's tombstone, outcome {outcome}"
        );
        assert_eq!(
            outcome,
            AfterResponseOutcome::Conflict,
            "should drop the results when the row changed after the read"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn replaces_a_browser_fallback_for_an_owned_source() {
        let graph = KvIdentityGraph::in_memory("after-response");
        let mut entry = live_entry();
        entry.ids.insert(
            "ids.example.com".to_owned(),
            KvPartnerId::single("from-browser".to_owned()),
        );
        graph.create(EC_ID, &entry).await.expect("should seed row");

        let outcome = commit_after_response_lookups(
            &graph,
            AfterResponseWrite::for_test(),
            &registry(),
            EC_ID,
            &found(EC_ID, "p-1"),
        )
        .await;

        assert_eq!(
            outcome,
            AfterResponseOutcome::Written,
            "should write the row"
        );
        assert_eq!(
            stored_uid(&graph, "ids.example.com").await.as_deref(),
            Some("p-1"),
            "should replace the browser fallback with the provider UID"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn writes_nothing_without_a_row() {
        let graph = KvIdentityGraph::in_memory("after-response");

        let outcome = commit_after_response_lookups(
            &graph,
            AfterResponseWrite::for_test(),
            &registry(),
            EC_ID,
            &found(EC_ID, "p-1"),
        )
        .await;

        assert_eq!(
            outcome,
            AfterResponseOutcome::NoRow,
            "should not create a row"
        );
        assert!(
            graph.load_snapshot(EC_ID).await.entry_for(EC_ID).is_none(),
            "should leave the row absent"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn writes_nothing_to_a_withdrawn_row() {
        let graph = KvIdentityGraph::in_memory("after-response");
        graph
            .create(EC_ID, &KvEntry::tombstone(1000))
            .await
            .expect("should seed tombstone");

        let outcome = commit_after_response_lookups(
            &graph,
            AfterResponseWrite::for_test(),
            &registry(),
            EC_ID,
            &found(EC_ID, "p-1"),
        )
        .await;

        assert_eq!(
            outcome,
            AfterResponseOutcome::NoRow,
            "should not revive a tombstone"
        );
        assert!(
            stored_uid(&graph, "ids.example.com").await.is_none(),
            "should not store the provider UID on a tombstone"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn retry_after_only_results_are_persisted_after_response() {
        for status in [
            LookupStatus::NoMatch,
            LookupStatus::Timeout,
            LookupStatus::HttpError(http::StatusCode::BAD_GATEWAY),
        ] {
            // Arrange
            let graph = KvIdentityGraph::in_memory("after-response-retry");
            graph
                .create(EC_ID, &live_entry())
                .await
                .expect("should seed row");
            let results = LookupResults::new(
                EC_ID,
                vec![ProviderLookup {
                    provider: ProviderId::new("example-provider"),
                    status,
                    retry: status.retry_action(),
                    entries: Vec::new(),
                    cleared: Vec::new(),
                    opt_out: OptOutMemory::Unchanged,
                }],
            );
            let before = current_timestamp();
            // Act
            let outcome = commit_after_response_lookups(
                &graph,
                AfterResponseWrite::for_test(),
                &registry(),
                EC_ID,
                &results,
            )
            .await;
            // Assert
            assert_eq!(
                outcome,
                AfterResponseOutcome::Written,
                "should not discard a retry-only outcome"
            );
            let snapshot = graph.load_snapshot(EC_ID).await;
            let entry = snapshot.entry_for(EC_ID).expect("should hold updated row");
            let json = serde_json::to_value(entry).expect("should serialize");
            let until = json["retry_after"]["example-provider"]
                .as_u64()
                .expect("should store retry deadline");
            let seconds = if status == LookupStatus::NoMatch {
                60 * 60
            } else {
                5 * 60
            };
            assert!(
                (before + seconds..=current_timestamp() + seconds).contains(&until),
                "should persist the distinct duration for this outcome"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_opt_out_alone_still_re_reads_and_clears_the_source() {
        // Arrange: the provider's UID is stored, then it reports an opt-out.
        let graph = KvIdentityGraph::in_memory("after-response");
        graph
            .create(EC_ID, &live_entry())
            .await
            .expect("should seed row");
        let seeded = commit_after_response_lookups(
            &graph,
            AfterResponseWrite::for_test(),
            &registry(),
            EC_ID,
            &found(EC_ID, "p-1"),
        )
        .await;
        assert_eq!(
            seeded,
            AfterResponseOutcome::Written,
            "should store the provider UID first"
        );
        let opted_out = opt_out(
            LookupStatus::OptedOut,
            vec![SourceDomain::try_from("ids.example.com").expect("should build source")],
        );

        // Act
        let outcome = commit_after_response_lookups(
            &graph,
            AfterResponseWrite::for_test(),
            &registry(),
            EC_ID,
            &opted_out,
        )
        .await;

        // Assert
        assert_eq!(
            outcome,
            AfterResponseOutcome::Written,
            "should write the opt-out"
        );
        assert_eq!(
            stored_uid(&graph, "ids.example.com").await,
            None,
            "should clear the opted-out provider's source"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_delayed_lookup_does_not_restore_a_source_after_a_newer_cookie_opt_out() {
        // Arrange: the provider's UID is stored; a lookup is dispatched
        // against that row, then a newer request's cookie opt-out clears the
        // source before the lookup's result is written.
        let graph = KvIdentityGraph::in_memory("after-response");
        graph
            .create(EC_ID, &live_entry())
            .await
            .expect("should seed row");
        let seeded = commit_after_response_lookups(
            &graph,
            AfterResponseWrite::for_test(),
            &registry(),
            EC_ID,
            &found(EC_ID, "p-before-optout"),
        )
        .await;
        assert_eq!(
            seeded,
            AfterResponseOutcome::Written,
            "should store the provider UID first"
        );
        let dispatched_revocations = graph
            .load_snapshot(EC_ID)
            .await
            .entry_for(EC_ID)
            .map(|entry| entry.revocations.clone())
            .unwrap_or_default();
        let delayed = found(EC_ID, "late-result").dispatched_with(dispatched_revocations);
        let cleared = commit_after_response_lookups(
            &graph,
            AfterResponseWrite::for_test(),
            &registry(),
            EC_ID,
            &opt_out(
                LookupStatus::OptedOut,
                vec![SourceDomain::try_from("ids.example.com").expect("should build source")],
            ),
        )
        .await;
        assert_eq!(
            cleared,
            AfterResponseOutcome::Written,
            "should clear the source on the cookie opt-out"
        );

        // Act
        let outcome = commit_after_response_lookups(
            &graph,
            AfterResponseWrite::for_test(),
            &registry(),
            EC_ID,
            &delayed,
        )
        .await;

        // Assert
        assert_eq!(
            outcome,
            AfterResponseOutcome::Unchanged,
            "should discard the delayed result"
        );
        assert_eq!(
            stored_uid(&graph, "ids.example.com").await,
            None,
            "should keep the opted-out source cleared"
        );
    }

    fn opt_out(status: LookupStatus, cleared: Vec<SourceDomain>) -> LookupResults {
        LookupResults::new(
            EC_ID,
            vec![ProviderLookup {
                provider: ProviderId::new("example-provider"),
                status,
                retry: status.retry_action(),
                entries: Vec::new(),
                cleared,
                opt_out: OptOutMemory::Unchanged,
            }],
        )
    }

    #[tokio::test(flavor = "current_thread")]
    async fn lookups_run_only_for_an_existing_consented_row() {
        // Arrange
        let graph = KvIdentityGraph::in_memory("after_response_allowed");
        let missing = graph.load_snapshot(EC_ID).await;
        graph
            .create(EC_ID, &live_entry())
            .await
            .expect("should seed row");
        let present = graph.load_snapshot(EC_ID).await;
        let withdrawn_graph = KvIdentityGraph::in_memory("after_response_withdrawn");
        withdrawn_graph
            .create(EC_ID, &KvEntry::tombstone(1000))
            .await
            .expect("should seed tombstone");
        let withdrawn = withdrawn_graph.load_snapshot(EC_ID).await;

        // Act + Assert
        assert!(
            after_response_lookups_allowed(&present, EC_ID, false),
            "should run for a returning EC with a live row"
        );
        assert!(
            !after_response_lookups_allowed(&present, EC_ID, true),
            "should not run for an EC minted on this navigation"
        );
        assert!(
            !after_response_lookups_allowed(&missing, EC_ID, false),
            "should not run when the row does not exist"
        );
        assert!(
            !after_response_lookups_allowed(&withdrawn, EC_ID, false),
            "should not run for a withdrawn row"
        );
    }
}
