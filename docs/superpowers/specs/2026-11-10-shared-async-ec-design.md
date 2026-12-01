# Shared async EC persistence contract

**Issue:** #1522. **Status:** implemented in #1526 by `8118581bc`, which extracts the shared async EC store and caller conversion from `812354b8e` (#1424) without its native persistence. Merge `f87078412` adapts the Fastly bridge to the EdgeZero lifecycle from #1506.

## Purpose and scope

Make shared Edge Cookie identity-graph I/O awaitable without requiring a multithreaded executor. Migrate the existing Fastly backend and all affected core callers together, while retaining consent, issuance, snapshot, write-precondition and failure policy.

The unit changes 15 Rust files and adds one CI lint. It adds no provider, configuration, dependency, Cargo feature, manifest or lockfile change. It does not implement or qualify native EC persistence. Axum, Cloudflare and Spin still pass no identity graph on their shared EC-consuming routes at this head.

The [request-snapshot design](2026-07-10-kv-eid-request-snapshot-ec-recovery-design.md) explains the existing policy. This document specifies the async boundary and its actual implementation, not a replacement policy or an extension of that older document's approval.

## Core contract

`crates/trusted-server-core/src/ec/kv_backend.rs` defines the object-safe `EcKvStore` boundary with `#[async_trait::async_trait(?Send)]`.

- `store_name` remains synchronous. Lookup, exact-key existence, insert, prefix listing, capped counting and delete return local futures. Neither stores nor futures require `Send` or `Sync`.
- `KvIdentityGraph` retains `Arc<dyn EcKvStore>`. Cloning that handle shares one backend; `Arc` does not make a non-`Send` backend safe to move to another thread. Callers drive and await work on their local executor. The unit adds no detached task or Tokio runtime requirement to the production interface.
- Lookup returns owned body bytes, optional owned metadata and a generation token, or `Ok(None)` for a missing key. Infrastructure errors remain `Report<TrustedServerError>`. Insert borrows the serialized body and metadata for its future's lifetime and retains TTL and `Add`, `Overwrite` or `IfGenerationMatch(u64)` intent.
- `Written` and `PreconditionFailed` remain distinct normal outcomes. An atomic Add must reject an existing key; a generation-conditional write must reject a stale token. Core, not the backend, owns retry and merge policy.
- Exact-key existence and bounded prefix listing must use strong state. A recently completed issuance must be visible even if ordinary lookup lags. A backend that cannot establish the required answer returns an error, not an eventually consistent guess. A full list page is potentially truncated, and counting is capped, not a total.

Making a method async permits suspension; it does not guarantee that every implementation yields. It also adds no operation deadline, transaction, automatic retry, cancellation rollback or guarantee that a dropped future did not commit a write. Callers must not infer completion without the returned outcome. Failure halfway through multiple store operations retains the existing partial-effect behavior.

## Preserved graph and privacy policy

`ec/kv.rs`, `ec/mod.rs` and `ec/finalize.rs` retain the following rules across every new await point.

1. Request snapshots remain `NotRead`, `Missing`, `Failed`, or `Present` tied to a particular EC ID. Present rows carry an optional generation. A successful write retains only persisted entry data and clears the generation because insert does not return its replacement token. A later writer refreshes before CAS. Read failure is not proof of absence.
2. Generation and orphan recovery use fresh IDs and Add, with at most five collision attempts. New browser issuance is not emitted without backing-row proof. Orphan rotation remains limited to eligible browser document navigations after a second lookup and a strong exact-key absence check. Generic enrichment and batch sync do not create missing roots. `create_or_revive` remains a separate explicit same-key operation, not the production generation path.
3. Partner-owned mutations and snapshot withdrawals retain at most five CAS write attempts, rereading on precondition conflict. Partner mutations re-merge; withdrawal still writes a tombstone. Snapshot APIs resolve their initial usable generation outside that write budget. There is no retry sleep or new backend retry layer.
4. Browser-cookie EID synchronization still preserves a different stored UID because cookies have no value-owned freshness. It may add missing IDs with one conditional write; after conflict it performs one follow-up read and never retries that write. A stale or failed refresh may retain prior existence proof, but never upgrades unpersisted IDs into stored state. Actual write failure produces failed state.
5. Explicit withdrawal still expires the browser cookie and strips identity headers even when storage fails. The finalizer awaits each distinct valid active/cookie identity sequentially and keeps the request snapshot on the active identity. Existing tombstones short-circuit; stale misses use completion-marker checks and strong exact-key existence before the existing unconditional privacy-write fallback. Marker-recording failure does not undo a successful tombstone. Saturated marker cleanup fails before revival or hard deletion. Live TTL remains one year and tombstone TTL remains 24 hours.
6. A failed withdrawal can leave a live server row despite cookie expiry; it is logged, not represented as success. Consent gates and tombstone rejection still control enrichment and partner disclosure. Strong existence followed by an overwrite is not a newly atomic multi-operation transaction.

These rules are existing behavior at the scoped baseline. Async conversion does not claim stronger serialization, global linearizability, or production replication guarantees.

## Consumers and ownership

| Boundary                                                                | Required async behavior                                                                                                                                                                                                                                                                             |
| ----------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Core `ec/kv.rs` and `ec/mod.rs`                                         | Await raw I/O, graph mutations and creation before advancing request state.                                                                                                                                                                                                                         |
| Core `publisher.rs`, `auction/endpoints.rs`, `integrations/registry.rs` | Await snapshot preload and organic generation at the existing scheduling points. Publisher origin overlap still depends on the HTTP client's real pending/concurrency capabilities and the existing template-cache conditions.                                                                      |
| Core `ec/identify.rs`, `ec/admin.rs`, `ec/batch_sync.rs`                | Await lookup or grouped writes without changing authentication, eligibility, diagnostic or response policy. Batch groups remain sequential, in first-valid-occurrence order, with the last valid UID per normalized key. Infrastructure failure marks the failing and remaining groups unavailable. |
| Core `ec/finalize.rs`, `ec/pull_sync.rs`                                | Await privacy writes, browser-cookie ingestion, live-row revalidation and the final bulk merge.                                                                                                                                                                                                     |
| Fastly `app.rs`, `ec_kv.rs`, `main.rs`                                  | Await shared callers, supply the unchanged SDK mechanics, and bridge only at the synchronous finalize hook.                                                                                                                                                                                         |

Fastly `EcRequestState` owns the graph during routing. `EcFinalizeState`, unchanged by this unit, carries the `EcContext` (including its request snapshot), the captured `ts-eids` and `sharedId` cookies, the browser classification and a `use_finalize_kv` flag through response extensions; it does not carry the non-`Sync` graph. The entry point rebuilds the configured graph for finalization and post-delivery work.

```mermaid
flowchart TB
    A[EdgeZero dispatch under futures block_on] --> B[Await shared EC handlers and graph I/O]
    B --> C[Response extensions carry EC data, not the graph]
    C --> D[Dispatch returns; EdgeZero calls the synchronous finalize hook]
    D --> E[block_on async EC finalization in finalize_response]
    E --> F[EdgeZero delivers the client response]
    F --> G[run_post_delivery block_on: telemetry, then awaited pull sync]
```

## Fastly mechanics and concurrency

`FastlyEcKvStore` still opens the named SDK store for each operation. Lookup uses the SDK's blocking lookup completion and body extraction. Insert maps modes to `InsertMode::Add`, default overwrite or `if_generation_match`; SDK precondition errors map to `PreconditionFailed`. Delete and prefix listing retain their SDK calls.

Exact-key existence still drives explicit strong-list pages, checking equality rather than accepting a prefix match. It inspects at most four pages of 100 keys and returns an error if continuation prevents a conclusive answer. Ordinary prefix listing returns one bounded strong page.

These SDK operations remain blocking hostcalls inside async methods. This migration does not make Fastly KV nonblocking or add KV parallelism. EdgeZero drives dispatch with `futures::executor::block_on`, so shared EC graph calls run inside that executor. This unit adds one `block_on`, in `finalize_response`, which EdgeZero calls synchronously after dispatch returns and before delivery. Post-delivery pull sync already runs under the separate `block_on` in `run_post_delivery`, after delivery. None of these nest. Shared async code must not call `block_on`; `scripts/lint-core-block-on.sh` enforces that for core production code.

Pull sync is post-delivery work awaited by the entry point, not a durable background job. Snapshot eligibility and EID-persistence consent gate dispatch. If any partner remains eligible, one fresh live-row read precedes the first disclosure. A missing, failed or withdrawn row cancels dispatch. This is a revalidation boundary, not an atomic guarantee against withdrawal after that read. Existing pending-request batching retains its configured concurrency bound, with a minimum of one. Responses across all batches collect into one set of partner updates, followed by one bulk-merge operation, which may itself retry CAS. There is no KV write per network batch. Post-delivery errors remain best effort and cannot change the already-sent client response.

## Evidence and limits

New regressions:

- `graph_lookup_yields_to_other_work_with_a_non_send_store`: a non-`Send` store suspends on a current-thread executor.
- `finalize_completes_under_futures_block_on`, `generate_if_needed_completes_under_futures_block_on` and `dispatch_pull_sync_completes_under_futures_block_on`: withdrawal, orphan recovery, generation and pull sync complete inside `futures::executor::block_on`, where a nested `block_on` would panic. They use in-memory graphs and scripted HTTP clients, not the Fastly entry point.
- `finalize_withdrawal_keeps_the_active_snapshot_when_the_cookie_id_differs`: withdrawal of two present IDs leaves the request snapshot on the active ID.

The existing CAS, issuance, tombstone, withdrawal, grouped-write and snapshot-reuse tests are converted to async without assertion changes. `apply_withdrawal_tombstones_invokes_writer_for_each_ec_id` is removed with its helper; `finalize_withdrawal_tombstones_both_present_ids_once` keeps its coverage. The Fastly backend tests in `ec_kv.rs` run real KV hostcalls under the pinned Viceroy in `cargo test-fastly`; that is not deployed POP or fleet qualification.

The integration suite declares no pull-enabled partner, so the Fastly EC lifecycle job does not run post-delivery pull sync with the real outbound client. Cancellation rollback, production replication and native persistence are not established by this unit. Existing ignored tests remain coverage gaps.

A native backend would map `EcKvStore` onto EdgeZero's `RecordHandle`. At the pinned EdgeZero `1619078a`, it provides Add and generation-conditional writes, generations, metadata, strong exact-key existence and authoritative partition pages. Its Fastly and Axum providers implement records; Cloudflare reports them unsupported and Spin inherits the unsupported defaults. Native backend, restart, outage and provider-selection proof belongs to that follow-on.

## Review log

- 2026-11-10, round 1: independent review of this contract and the 14-file change, before the change was replayed onto this branch. No findings. No new commands were run.
- 2026-11-10, round 2: independent review of the same inputs. No findings.

Review of `8118581bc` as merged happens on #1526.

## Verification

`cargo test-fastly`, `cargo test-fastly-reuse`, the target-matched clippy aliases and `scripts/lint-core-block-on.sh` cover this unit; the full CI gate list in `AGENTS.md` applies. Hosted results are on #1526.
