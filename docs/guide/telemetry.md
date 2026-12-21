# Auction Telemetry

On Fastly Compute, Trusted Server can send auction events to one or more Fastly
log endpoints, directly to Tinybird, to both, or to neither (the default).
BigQuery is a reference destination, not a requirement. Publishers provision
and operate their own destinations.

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

Rows share a fresh telemetry UUID in `auction_id`, independent of the EC
identifier and internal auction request ID. `event_ts` is the terminal UTC
observation time at millisecond precision. Other shared fields include the
auction source, publisher domain, normalized page path, country and nullable
region, coarse device flags, and numeric GDPR and consent-presence flags. The
page path excludes the query string and fragment and replaces recognized
dynamic segments. The telemetry schema does not include EC identifiers,
internal auction request IDs, client IP addresses, identity cookies, or raw
consent strings.

A publisher auction skipped for `consent_denied` still produces a summary
with the available User-Agent. This also applies to platform-only delivery.
Review whether you can export these records before enabling a destination.

`user_agent` is the **complete** User-Agent string from the auction request
when available, not a browser-family label. It is copied to each row and is
JSON `null` when unavailable. `is_mobile` (`0` desktop, `1` mobile) and
`is_known_browser` (`0` bot, `1` browser) are separate coarse flags; `2`
means unknown for either. `origin_cache_shareable` is a nullable `0`/`1`
eligibility flag, not a cache-hit indicator. `null` means the source did not
make that decision.

Summary rows add terminal status, reason and aggregate counts and timing;
provider-call rows add provider role, status, timing and bid count; bid rows
carry slot and creative dimensions, provider and seat, price, currency, win
state, and selected creative identifiers. Fields that do not apply are
nullable. The publisher controls retention and access at every destination,
including access to the complete User-Agent.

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

1. Use an isolated physical staging Config Store under the normal logical ID.
   Save the rollback version and an older-compatible config with no `events`
   or `telemetry` subsections from this feature. Push that base config and
   stage the compatible binary with platform delivery still disabled. See the
   [Fastly staging workflow](/guide/cli#lifecycle-commands).
2. Create a dataset and the
   [reference `auction_events_raw` table](https://github.com/IABTechLab/trusted-server/blob/main/bigquery/auction_events_raw.sql)
   in BigQuery. Substitute the publisher's project and dataset in the DDL. Enable
   the BigQuery API, grant the logging service account write access to the
   destination, and set up
   [Google IAM service-account impersonation for Fastly](https://www.fastly.com/documentation/guides/integrations/streaming-logs/configuring-google-iam-service-account-impersonation-for-fastly-logging/).
   Neither the table nor the endpoint is provisioned by Trusted Server.
3. Clone the compatible version to an editable service version if needed,
   retaining the staging store link and compatible package. Create the
   [Fastly BigQuery logging endpoint](https://www.fastly.com/documentation/reference/cli/service/logging/bigquery/create/)
   on that exact numeric version. `$GOOGLE_SERVICE_ACCOUNT_ID` is the name before
   `@` in the service-account email. `--placement none` is for Compute; do not
   configure a VCL formatter because Trusted Server already writes JSON.

   ```bash
   fastly service logging bigquery create \
     --service-id "$FASTLY_SERVICE_ID" --version "$EDITABLE_VERSION" \
     --name ts_auction_events --placement none \
     --project-id "$GOOGLE_CLOUD_PROJECT" --dataset "$BIGQUERY_DATASET" \
     --table auction_events_raw --account-name "$GOOGLE_SERVICE_ACCOUNT_ID"
   ```

4. Stage that exact version before enabling event delivery. In the staging app
   config, bind `warehouse` to the exact endpoint name `ts_auction_events` and
   select `destinations = ["warehouse"]`. Enable direct Tinybird with a staging
   datasource for comparison. Use the release's CLI directly: EdgeZero's
   `config-push-fastly` action clears `FASTLY_SERVICE_ID`, so it cannot select
   a service different from the release manifest. Use a separate publisher
   `edgezero.toml` (`$PUBLISHER_MANIFEST`) with the same logical stores. Its
   referenced `fastly.toml` must omit `service_id` or match the environment ID.
   With the API token available, select the same physical staging store and service:

   ```bash
   FASTLY_SERVICE_ID="$STAGING_SERVICE_ID" \
     EDGEZERO__STORES__CONFIG__TRUSTED_SERVER_CONFIG__NAME="$STAGING_STORE" \
     ts config push --adapter fastly --staging \
       --manifest "$PUBLISHER_MANIFEST" --app-config "$STAGING_CONFIG"
   ```

   Wait for store propagation and test with a fresh sandbox. A warm
   reusable sandbox retains its original settings, including old destinations.

5. Run synthetic completed, failed, and skipped (including `consent_denied`)
   auctions whose application responses commit. Read back rows from both warehouses. Group by `auction_id`
   and `event_kind`; compare counts and full row **multisets**, not sets or a
   single row per key. Normalize warehouse timestamp and UUID representations
   and exclude derived columns such as Tinybird's `event_date` from the wire
   field comparison. Check types, values, nulls, and the complete test
   User-Agent. Confirm that known synthetic EC and internal request IDs are
   absent from records and diagnostics. Explain deviations outside the common
   supported limits; a successful submission alone does not qualify ingestion.
6. Disable and retarget delivery across warm and fresh sandboxes. Check that
   fresh requests use the new selection and let old sandboxes drain before
   retiring an endpoint. Remove the last selection. Rolling back staging only
   deactivates the staged version; it does not reactivate an older binary.
7. On an isolated service, test production-mode rollback separately. Restore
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
