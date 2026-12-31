# Auction Telemetry

On Fastly Compute, Trusted Server can send auction events to one or more Fastly
log endpoints, directly to Tinybird, to both, or to neither (the default).
BigQuery is a reference destination, not a requirement. Publishers provision
and operate their own destinations.

**New to BigQuery?** [Send your first auction to BigQuery](/guide/auction-bigquery)
walks through Google IAM, Fastly setup and a staging request you can verify in SQL.

## Data path

Trusted Server builds a summary row and, where applicable, provider-call and
bid rows for each terminal auction observation. A bidder skipped because none
of its slots were eligible does not get a provider-call row. When a destination
is enabled, Fastly serializes each deliverable row once and queues it for
the request. When Tinybird is the only destination, an ordinary auction over
512 rows cannot be delivered. Fastly skips serialization for that batch and
queues only its exclusion counts for reporting after commitment. This shortcut
never applies to marked synchronous launch failures or to auctions with a
selected platform destination.

Delivery runs after a routed application response body commits. A stream that
fails after commitment still qualifies, as does a committed application response
from the publisher fallback route. An adapter-generated fallback, detached response, or
uncommitted application body does not. Telemetry is best effort: failures do
not change the browser response, stop other destinations, or prevent existing
after-response identity work.

```mermaid
flowchart TD
    A[Build and queue auction rows] --> B{Routed application body committed?}
    B -->|No| C[Discard request queue]
    B -->|Yes| D[Submit summary then details to each selected Fastly endpoint]
    D --> E[Pack and send Tinybird NDJSON if enabled]
    E --> F[Continue after-response identity work]
```

- **Fastly log endpoints:** Trusted Server submits each row as one JSON object
  without a trailing newline. If an endpoint rejects a summary, it receives no
  details for that auction; a failed detail does not block later rows. There
  are no application retries. Fastly submission is not confirmation of
  downstream ingestion. Tinybird limits do not apply to this path.
- **Direct Tinybird:** Fastly submits one NDJSON request per ordinary auction,
  up to 512 rows and `tinybird.max_body_bytes`, or drops the entire batch if
  either limit is exceeded. When a synchronous launch failure is too large,
  Fastly packs its summary first, considers only the first 512 rows including
  the summary, skips individually oversized details, and sends at most four
  requests in order. If the summary cannot fit or its request fails, no more
  requests are sent for that auction. Requests bypass the cache and have a
  1 s connect timeout and 2 s total timeout. Split requests share one 2 s
  budget.

## Data and privacy

Every row includes the **complete User-Agent** from the auction request in
`user_agent`, or JSON `null` when unavailable. When Trusted Server skips a
publisher auction because consent was denied, the summary still carries the
available User-Agent and sets `terminal_reason` to `consent_denied`. This applies
to both Fastly log endpoints and direct Tinybird delivery. Review what you can
export before enabling either destination.

All rows have the same fields. Fields that do not apply to a row are `null`.
Some applicable fields can also be `null`, such as `terminal_reason` for a
completed auction or `ad_id` when the bid has none.

- **Auction and time.** `event_kind` identifies the row as `summary`,
  `provider_call`, or `bid`. Rows for one auction share a fresh `auction_id`
  UUID, independent of the EC identifier and internal auction request ID.
  `auction_source` distinguishes initial navigation, single-page navigation,
  and the auction API. `event_ts` records the terminal observation time in UTC
  to the millisecond.
- **Page and location.** `publisher_domain`, `page_path`, `country`, and
  nullable `region`. When the country is unknown, `country` is `ZZ`. The normalized
  path excludes the query string and fragment and replaces recognized dynamic
  segments.
- **Device.** Alongside `user_agent`, the coarse flags `is_mobile` (`0` desktop,
  `1` mobile) and `is_known_browser` (`0` bot, `1` browser) use `2` for unknown.
- **Consent and caching.** `gdpr_applies` and `consent_present` are `0`/`1`
  flags. A consent signal can be present even when consent is denied.
  `origin_cache_shareable` records cache eligibility (`0`/`1`). It does not
  indicate a cache hit. A `null` value means the source made no such decision.
- **Summary.** `terminal_status`, `terminal_reason`, `slot_count`,
  `total_time_ms`, and `winning_bid_count`.
- **Provider call.** `provider`, `provider_role`, `status`,
  `provider_response_time_ms`, and `provider_bid_count`.
- **Bid.** `provider`, `seat`, `slot_id`, creative dimensions (`slot_w` and
  `slot_h`), `media_type`, `price_cpm`, `currency`, `is_win`, `ad_domain`,
  and `ad_id`.

The schema has no fields for EC identifiers, internal auction request IDs,
client IP addresses, identity cookies, or raw consent strings. Publishers
control retention and access at each destination, including access to the
complete User-Agent.

## Configuration

Select Fastly endpoints using [`[events.destinations.*.fastly]` and
`[telemetry.auction]`](/guide/configuration#fastly-auction-event-destinations).
Direct Tinybird delivery is controlled separately: set `tinybird.enabled = true`,
provide the regional API host, and set `auction_token_secret` to the store key
holding the datasource's APPEND token. See
[the Tinybird settings](/guide/configuration#tinybird-configuration) and the
[tracked Tinybird project](https://github.com/IABTechLab/trusted-server/blob/main/tinybird/README.md).
Neither path enables access telemetry.

## Check Fastly logging volume

Fastly documents a [standard monthly average of two log statements per request per service](https://www.fastly.com/resources/datasheets/fastly-high-volume-logging).
This is not a two-row limit on an individual auction. Estimate the service's
total monthly log statements, including existing logging, divided by its
monthly requests. Count one write per auction row per selected endpoint:
one summary, one provider call and three bids add five writes to one endpoint
or ten to two. Direct Tinybird delivery does not use these log writes.

Confirm the service's allowance with Fastly before rollout. Ask about High
Volume Logging if the projected average exceeds the standard allowance.

## Qualify BigQuery delivery on staging

1. Follow [Send your first auction to BigQuery](/guide/auction-bigquery)
   to stage the endpoint on an isolated store and verify one synthetic auction.
   Keep the original version number and older-compatible configuration.
2. Enable [direct Tinybird delivery](/guide/configuration#tinybird-configuration)
   with a staging datasource for comparison. Keep the BigQuery selection,
   push the updated staging config and verify a fresh sandbox loads it.
3. Run synthetic completed, failed, and skipped (including `consent_denied`)
   auctions whose application responses commit. Read back rows from both warehouses. Group by `auction_id`
   and `event_kind`; compare counts and full row **multisets**, not sets or a
   single row per key. Normalize warehouse timestamp and UUID representations
   and exclude derived columns such as Tinybird's `event_date` from the wire
   field comparison. Check types, values, nulls, and the complete test
   User-Agent. Confirm that known synthetic EC and internal request IDs are
   absent from records and diagnostics. Explain deviations outside the common
   supported limits; a successful submission alone does not qualify ingestion.
4. Disable and retarget delivery across warm and fresh sandboxes. Check that
   fresh requests use the new selection and let old sandboxes drain before
   retiring an endpoint. Remove the last selection. Rolling back staging only
   deactivates the staged version; it does not reactivate an older binary.
5. On an isolated service, test production-mode rollback separately. Restore
   the older-compatible blob in the store linked to the rollback target, wait
   for propagation, then reactivate the explicit prior version. Confirm startup
   and a successful request. Apply future downstream schema changes **before**
   activating a producer of new fields.

Keep the tested revisions, service version, sanitized results, and any
outstanding failures. Credential-free CI checks the wire schema and local
delivery behavior; live ingestion qualification is required before production
rollout.

## Local benchmark design

Run from the repository root on Linux. The script builds committed `HEAD`
and the supplied baseline revision as release Fastly WASM, then runs both
against the same synthetic `POST /auction` fixtures. Uncommitted Rust edits
are not benchmarked. Use a baseline with direct Tinybird support; it may
also have platform writers, which stay disabled for the baseline controls.
Use the pinned toolchains, including Node, npm, Rust
with `wasm32-wasip1`, and the [repaired Viceroy 0.23.0](https://github.com/IABTechLab/edgezero/tree/1e0802362d0c4291a5dea71078524f480335ceb2/patches/viceroy).
The build may fetch dependencies. The run needs OpenSSL, `ip`, Linux
user/network namespaces (`unshare`) and access to the child process's
`/proc` memory counters. No credentials or running server are needed.

```sh
VICEROY_BIN=/absolute/path/to/viceroy ./scripts/benchmark.sh --telemetry ee27150e7 \
  --warmup 5 --samples 50 --rounds 4 --concurrency 1
```

Use `--warmup 1 --samples 2 --rounds 1` for a smoke test. Increase rounds
rather than batch size for more observations: the harness retains a batch
of log records in memory to verify it. Each round starts a fresh simulator
per cell and reverses mode order relative to the previous round. Builds and
the compilation cache stay under `target/telemetry-bench/`. The temporary
manifest, certificate and synthetic token are isolated from the checkout.
The load generator, bidder, HTTPS Tinybird fixture on port 443 and simulator
share a loopback-only network namespace. No real destination receives data.

Compare both revisions with telemetry off and with Tinybird only. The
candidate also runs one and two named log endpoints, each with and without
Tinybird. Each successful auction has one provider, one slot and one winner.
The five-row case has three bids; 511, 512 and 513 rows have 509, 510 and
511 bids. A separate 512-row case pads the User-Agent to exceed 1 MiB of
NDJSON. The last case deliberately fails provider request construction:
expect HTTP 502, no bidder call and a marked launch failure whose two rows
require separate 1 KiB-limited Tinybird requests.

The harness verifies the warmup before timing. It checks measured batches
again, including winner, row counts, auction IDs, per-auction order, matching
bytes across enabled sinks, and explicit rejection diagnostics for the two
Tinybird overflow cases. A missing receipt alone is not a successful rejection.

Read `benchmark-results/auction-*/summary.md` for pooled p50/p95/p99 and
`results.json` for revisions, binary hashes, parameters, per-round counts,
bytes and raw measurements. Platform bytes exclude framing; `tinybirdBytes`
includes LF delimiters. Client TTFB is observed at response headers and EOF
at the end of the body. Guest time runs from Viceroy’s handling trace through
request completion, including post-delivery work. Clients start the next
request at EOF, so callbacks can overlap even with one client. Guest/s counts
completions over the full batch including the final drain. Do not subtract
percentiles to estimate callback duration.

Heap is the simulator’s reported WASM allocation. RSS covers the whole
simulator process; the harness records idle and warm controls and resets
the peak counter after warmup. Local log capture, loopback TLS and simulator
overhead affect these comparisons. They do not establish hosted latency,
CPU or memory limits, or downstream ingestion.
