# Deliver auction telemetry to Fastly log endpoints through EdgeZero

Date: 2026-12-21. Status: draft implementation; EdgeZero release and staging qualification pending. Base: `ee27150e7`.

Issue: [#1908](https://github.com/IABTechLab/trusted-server/issues/1908). Companion in `IABTechLab/edgezero`: `docs/superpowers/specs/2026-12-21-application-event-writers-design.md`.

## Publisher outcome

A publisher can send the existing auction events to one or more named Fastly log endpoints, directly to Tinybird, to both, or to neither. Changing a destination does not require rebuilding the application. BigQuery is the reference destination, not a dependency. The publisher provisions the endpoints and downstream infrastructure. The application does not install a logger or make an HTTP request to write a Fastly event.

Keep the current auction schema and privacy exclusions. Keep the current delivery condition: a routed application body must have committed. A stream that fails **after** commitment still qualifies; an adapter-generated egress fallback, detached response or uncommitted application body does not. The ordinary publisher fallback route still qualifies when its application response commits. Do not substitute generic after-response scheduling, which can run after an unsuccessful attempt.

## Configuration contract

The runtime app config carries two optional sections. EdgeZero owns the binding types under `events`; Trusted Server owns the stream selection under `telemetry`. Unlike the sketch in #1908, do not ship a temporary `[fastly_log]` section.

```toml
[events.destinations.warehouse.fastly]
endpoint = "ts_auction_events"

[events.destinations.archive.fastly]
endpoint = "ts_auction_archive"

[telemetry.auction]
destinations = ["warehouse", "archive"]
```

- The ordered list enables platform delivery. Omission and `destinations = []` disable it. There is no separate switch. Leave `[tinybird]`, its credentials, validation and enablement independent. A platform-only request must not attempt a Tinybird send or report a missing Tinybird token.
- Embed the typed bindings in `crates/trusted-server-core/src/settings.rs`. Publish the bindings and selections together. Resolve existing environment overlays at push time. Override only a declared scalar endpoint; change the selection array in TOML. The normal environment walk rejects logical siblings differing only by case and names containing `__`, even without a matching override. New logical names are runtime data, not compiled manifest IDs. A warm reusable sandbox retains the settings it loaded successfully. Do not promise hot reload: disabling or retargeting needs both store propagation and turnover of sandboxes running the previous settings.
- Reject malformed bindings and duplicate logical names. For a supported target, reject missing selected bindings and two selected names resolving to the same physical endpoint. Preserve case and order. Permit structurally valid unused bindings without remote lookup, and allow future streams to reuse names. Do not ship access telemetry in this change.
- On an adapter without event writing, warn at startup and disable the unsupported path. Do not reject an otherwise valid shared configuration merely for selecting that capability. Do not silently fall back to application logs. Exercise Axum, Cloudflare and Spin through their real startup paths. Coordinate with [#1148](https://github.com/IABTechLab/trusted-server/issues/1148) without expanding this work into a Tinybird redesign.
- Omit absent and semantically empty new sections from serialized config. Keep explicitly configured bindings even when unused. Older binaries reject unknown keys: disabling delivery is **not** sufficient for rollback if new bindings remain. Do not introduce a new config requirement for existing publishers.

## C. Separate record collection from HTTP packaging

Today `crates/trusted-server-adapter-fastly/src/tinybird.rs` owns collection, packing and sending. Its queue contains HTTP bodies grouped by auction after [#1794](https://github.com/IABTechLab/trusted-server/pull/1794). Reusing those bodies as the shared representation would let Tinybird discard rows before another destination sees them. Keep the grouping, not the packaging.

Keep `AuctionTelemetrySink` and `AuctionEventBatch` as the domain interface. Move the request-local queue and collector out of the Tinybird module. The internal representation needs the following information, not a new public trait:

```rust
struct QueuedAuction {
    summary: String,
    details: Vec<String>,
    synchronous_launch_failure: bool,
}
```

For each nonempty batch, preserve the explicit `is_synchronous_launch_failure()` marker and the ordered summary, provider calls and bids. Do not infer launch failure from row count or terminal status. Never submit details without their summary. Empty batches are no-ops.

Serialize each row once during collection. `AuctionEventRow::to_ndjson_line()` currently appends LF. Share the compact JSON serialization underneath it or remove exactly its known framing delimiter before queueing. Do not trim or rewrite field contents. Store unframed JSON and borrow it across writers. Add the newline back only for Tinybird, including it in the body byte count. Compare packed bytes with the existing serializer for identical rows. Compare fixture values after parsing: the checked-in NDJSON uses different whitespace and field order.

### Preserve Tinybird behavior

Move HTTP packaging to the Tinybird path after delivery. Only run it when Tinybird is enabled. Preserve the current append token, cache bypass, outbound client policy and error redaction.

- For ordinary auctions, keep the existing whole-batch rejection over 512 rows or `tinybird.max_body_bytes`. Otherwise send one NDJSON request.
- For a marked synchronous launch failure, pack the summary first. If it cannot fit, send none of that auction to Tinybird. Consider at most the first 512 rows including the summary, skip individually oversized details, and pack fitting lines in order into at most four requests. Do not extend that exception to other failures.
- Preserve the two-second request timeout and the single shared two-second budget for a split auction. If the summary request fails, skip the remaining bodies for that auction. Do not restart the deadline for each body. Continue with other auctions.

The [original plan](../plans/2026-06-23-auction-telemetry-direct-tinybird.md) describes a defensive row-count cap for direct ingestion, not a measured shared memory ceiling. Do not apply Tinybird limits to platform records. Measure the cost of queuing data previously rejected before serialization. Add no speculative sampling, row caps, destination caps, concurrency or retry settings.

## D. Integrate the released EdgeZero capability

`main.rs` owns the request queue. In `app.rs`, install the collecting sink only when Tinybird auction delivery or a supported selected platform destination is enabled. Otherwise retain the no-op path. Use the same settings snapshot for selection and writer resolution. Never retain queue contents or platform handles across sandbox requests.

```mermaid
flowchart TD
    A[Collect canonical records by auction] --> B{Routed application body committed?}
    B -->|No| C[Discard request queue]
    B -->|Yes| D[Drain once in post_delivery.rs]
    D --> E{Next selected platform destination?}
    E -->|Yes| F[Resolve writer once for this callback]
    F --> G[Process each auction summary before details]
    G --> H[Report destination failures once]
    H --> E
    E -->|No| I[Pack and send Tinybird if enabled]
    I --> J[Existing after-response identity work]
```

Retain `delivery.rs` as the commitment check. Run `post_delivery.rs` even if the qualifying delivery has no identity finalize state. Keep execution in the existing serving callback and executor scope. Do not spawn detached sends or nest an executor in dispatch.

### Submission rules

For each selected logical name, resolve an EdgeZero writer once for the current callback. Submit each borrowed record as one asynchronous write. Do not concatenate records, append LF, reserialize, truncate, retry or send a short-write remainder. The Fastly implementation belongs to EdgeZero. A successful submission says nothing about downstream persistence.

| Failure                                               | Action at this destination                                            |
| ----------------------------------------------------- | --------------------------------------------------------------------- |
| Writer resolution fails                               | Skip its records and continue with the next destination.              |
| Summary is unrepresentable, rejected or short-written | Skip this auction's details. Attempt the next auction.                |
| Detail fails                                          | Continue with later details and auctions.                             |
| Tinybird cannot pack or send a group                  | Apply its own grouping and deadline rules. Never suppress other work. |

Aggregate at most one failure diagnostic per destination per request. Report attempted, submitted, failed and skipped records with safe reason categories and request context. Distinguish records rejected before submission from transport attempts. For HTTP report batch outcomes, not invented per-row ingestion acknowledgements. Never log event contents, raw errors containing URLs or secrets, or private identifiers. A broken destination must not change the browser response or prevent subsequent identity work.

### CLI and publication

`crates/trusted-server-cli/src/run.rs` currently uses typed config pushes and delegates deploy and rollback to EdgeZero. Supply the same projection of selected destinations and bindings through every applicable typed config variant and the managed deploy and rollback paths. Keep provider API calls in EdgeZero's CLI, never in settings parsing or serving code. Operators may use separate resolved configurations for staging and production without changing the binary. Use the direct `ts config push --adapter fastly` CLI with an explicit `FASTLY_SERVICE_ID` and a publisher-specific `--manifest` to enable destinations. Configure the referenced Fastly manifest with the same service ID or omit its ID: contradictory selectors are an error, not an override. The existing EdgeZero `config-push-fastly` action clears that variable and cannot override a bundled service ID. Migrate enabled pushes to the direct CLI using a separate publisher configuration directory before rollout; do not change the immutable release. Adding an action input is outside this change.

- Validate only active physical targets on cloud publication. An enabled push needs a resolvable service ID, the active production or currently staged version, and a matching physical Config Store under the expected logical ID. `--staging` alone does not choose a different store. Validate other live consumers of the affected store on that service. Require repeated production environment pointers on historical versions to agree with the active version; do not treat identical pointers as distinct consumers. Reject known cross-service sharing; disclose visibility limits under scoped credentials.
- For deploy, check the exact reconciled draft before stage or activation. For rollback, check the actual target and its linked config. Never validate an arbitrary `latest` version. Checks and provider writes are not atomic. Serialize config pushes, deploys, rollbacks and endpoint changes for all services and environments sharing the affected resources; a concurrent enabled push could otherwise invalidate a rollback's earlier check. Distinguish missing endpoints from unavailable checks; both block required publication without changing live config or activating an unverified version.
- Removing the last active platform destination requires no endpoint check. Preserve normal publication requirements. Runtime submission failures remain best effort. Local tests and disabled config pushes need no event API lookups. Managed Fastly deploy and rollback must read and verify the target's linked Config Store item before they can determine that delivery is inactive. A missing or unreadable document blocks publication even for an operator who never enabled events. Test both unavailable and readable-but-inactive documents.

## E. Prove delivery and compatibility

### Automated coverage

1. Exercise neither, Tinybird-only, platform-only, both and multiple writers. Cover a reused sandbox, an empty queue, multiple auctions, failed and skipped auctions, committed streaming failure, committed publisher fallback, adapter egress fallback, no commitment and no finalize state. Observe actual writer records, outbound bodies, single drain and ordering.
2. Inject summary, detail, short-write and resolution failures into one recording writer. Check later records, other writers, Tinybird and identity work. Assert one diagnostic with safe counts. Verify a known EC identifier is absent from every serialized record and diagnostic. Use local synthetic records for inspection without cloud credentials.
3. Compare ordinary and marked launch failures at 511, 512 and 513 rows, exact byte boundaries, an oversized summary and oversized details. Force Tinybird splitting and deadline expiry. Confirm a Tinybird-rejected batch can still reach a platform destination and a Fastly-rejected record can still reach Tinybird.
4. Check `AuctionEventRow` against `tinybird/datasources/auction_events_raw.datasource`, `tinybird/fixtures/auction_events_raw.ndjson` and the new reference `bigquery/auction_events_raw.sql`. Use serialized fixtures and field definitions to catch missing columns, incompatible types and nullability. Preserve 0/1 numeric flags, the additional value 2 (unknown) for `is_mobile` and `is_known_browser`, timestamps, UUID representation and nullable fields. Allow derived columns such as Tinybird's `event_date`. Do not assume every warehouse column is producer-supplied.
5. Test old configs on the new binary, unchanged new-CLI output through an older consumer, disabled and empty settings, overlays, unused and duplicate bindings, unsupported startup, wrong store and rollback. Benchmark response time, total execution and peak memory for disabled, individual, combined, multiple and large-auction cases against the same baseline.

### Publisher rollout and staging qualification

Update `trusted-server.example.toml`, `docs/guide/cli.md`, `docs/guide/configuration.md` and `docs/guide/telemetry.md`. Document the existing fields accurately, including full User-Agent ([#1916](https://github.com/IABTechLab/trusted-server/issues/1916)). No new fields or privacy policy changes are proposed. Explain that the publisher controls retention and access at each destination.

Before publishing either new key, upgrade **every** live consumer of the affected store or isolate it. This includes unused bindings with an empty selection. Publication checks establish endpoint and link state, not binary compatibility. Test an older reader with and without an unused binding.

1. Prepare an isolated staging Config Store and compatible base config without the new sections. Deploy the compatible binary. Create the reference BigQuery table and grant write access externally. Document [Fastly CLI setup](https://www.fastly.com/documentation/reference/cli/logging/bigquery/create/) with the exact endpoint name, editable version, Compute placement and service-account impersonation. Publish the endpoint on the intended service version before enabling it. Do not provision it from TS.
2. Push the selected bindings and destinations. Run synthetic completed, failed and skipped auctions with both paths enabled. Include `consent_denied`: the existing publisher path emits a skipped summary, including the available User-Agent, even when the auction does not run. Preserve that behavior and verify the same summary with platform delivery alone. This describes implementation behavior, not a determination that export is permitted. Compare BigQuery and Tinybird by auction ID and record kind, comparing multisets so identical bids and duplicates are not hidden. Check field values, types, nulls, counts and private-ID exclusion. Explain any difference outside the common supported limits. Verify actual ingestion, not only hostcall results.
3. Exercise disabling either path, retargeting and removing the last destination across a warm-to-fresh sandbox boundary. Verify fresh requests use the new selection. Keep old endpoints available until old sandboxes have drained. Staging rollback deactivates staging; it does not reactivate an older production version.
4. On an isolated service in production mode, restore a compatible blob to the store linked to the explicit rollback target and wait for propagation. Roll back to that version and verify older-binary startup and a successful request. Apply schema changes to downstream tables **before** activating a producer of new fields. Record revisions, service version, sanitized results and outstanding failures. Live validation is outside credential-free CI and required for production readiness.

The collection refactor can proceed independently. Merge the integration only after adopting a released EdgeZero tag containing both the writer and publication checks, updating the workspace pins and lockfile together and passing tag-backed tests. Coordinate overlapping work with [PR #1261](https://github.com/IABTechLab/trusted-server/pull/1261) without making access telemetry a dependency. Other adapters, endpoint provisioning and any vendor extraction remain separate work.

## Review log

- Round 1 (Codex): clarified the linked-document read requirement even when disabled, compatibility of every store consumer, consent-denied summaries, the two meanings of fallback, scalar overlays and the correct NDJSON byte comparison.
- Round 2 (Codex): required consistent repeated production pointers, documented warm sandbox turnover and separated staging deactivation from a real production-mode rollback drill.
- Round 3 (Codex): documented the non-atomic publication boundary and coordination across writers, corrected the fresh-store lifecycle runbook, and made the unknown device flags explicit in the wire test.
- Round 4 (Codex): scoped enabled pushes to the direct CLI and documented the migration for publishers whose service differs from the release manifest.
- Round 5 (Codex): corrected the direct CLI example to use a publisher-owned manifest. The environment ID cannot override a conflicting manifest ID.
- Round 6 (Codex): verified manifest resolution and matching or omitted Fastly IDs in the corrected workflow. No remaining blockers in the follow-up.
