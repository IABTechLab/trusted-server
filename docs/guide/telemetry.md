# Auction Telemetry

On Fastly Compute, Trusted Server can send auction events to one or more Fastly
log endpoints, directly to Tinybird, to both, or to neither (the default).
BigQuery is a reference destination, not a requirement. Publishers provision
and operate their own destinations.

## Data path

Trusted Server builds a summary row and, where applicable, provider-call and
bid rows for each terminal auction observation. A bidder skipped because none
of its slots were eligible does not get a provider-call row. When a destination
is enabled, Fastly serializes each row once and queues it for the request.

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

Compare the candidate to the same pre-change revision with the pinned Fastly
simulator, release builds, and synthetic auction data. Use disposable local
configs, a deterministic bidder/origin fixture, and local named log capture.
Point `tinybird.api_host` at a local HTTPS fixture with a locally trusted
certificate, a synthetic append-token secret, and a fixed response. Capture
its request bodies. Verify that each enabled sink receives the expected
records before timing it;
otherwise a missing sink or a rejected fixture measures the wrong path. Do not
send traffic to a real destination for this benchmark.

Run each mode with the same request sequence, concurrency, response size,
warmup, and sample count. Include a typical auction and large auctions at 511,
512, and 513 rows, including a payload over the Tinybird byte limit. Include a
marked synchronous launch failure as a separate workload. Keep the bidder
fixture unchanged between modes for each workload.

| Candidate mode                                       | Baseline comparisons                                                                 |
| ---------------------------------------------------- | ------------------------------------------------------------------------------------ |
| Neither destination                                  | Old implementation with Tinybird disabled                                            |
| Tinybird only                                        | Old implementation with Tinybird enabled, including its early-rejected large batches |
| One Fastly endpoint                                  | Old implementation with telemetry disabled and candidate with neither                |
| Tinybird and one Fastly endpoint                     | Old implementation with Tinybird enabled and candidate Tinybird-only                 |
| Multiple Fastly endpoints, with and without Tinybird | Corresponding single-endpoint candidate and the same old-revision controls           |

Record client time to first byte and time to response EOF separately from
request execution time through completion of the post-delivery callback. Use
client timing (such as `curl -w`) for the former and the simulator's per-request
completion trace or guest profile for the latter; response EOF alone does not
measure telemetry work. Collect p50/p95/p99 and the simulator process's peak
RSS for each cell (for example, use `/usr/bin/time -v` on a fresh simulator
process per cell and record an idle-process control). Record input and delivered
row/byte counts per destination, including the cases the old implementation
skipped before serialization. Retain the fixture seed, revisions, versions,
load parameters, and raw measurements. Compare paired runs on the same host;
local results are relative measurements, not Fastly production latency or
memory limits.
