# Auction and access telemetry

Trusted Server can emit bounded auction observations and sampled request-timing
rows directly to Tinybird. Both sinks are opt-in and currently wired only by the
Fastly adapter. Axum can emit the `Server-Timing` response header, but not Tinybird
rows. Cloudflare and Spin collect timings for GPT diagnostics only; their
`server_timing_enabled` and `tinybird.access_enabled` settings have no effect on
header or access-row emission.

## Auction data path

The request entry point derives coarse `DeviceSignals`. Auction execution
combines those signals with request and navigation facts in an
`AuctionObservationContext`. The terminal auction outcome is converted into
an `AuctionEventBatch` containing summary, provider-call, and bid rows.
Provider-call rows cover the bidders the auction called or tried to call. A
bidder that routing skipped because none of its slots were eligible gets none.
Fastly serializes the batch as NDJSON and queues it for the request. After the
response is delivered, the entry point sends one Tinybird Events API request
per queued batch to the configured auction datasource. It sends nothing when
delivery did not commit the application's response body.

Emission is best effort. Failure to construct, queue, or send telemetry is
logged and does not change the customer response, which the client already
has. Each batch is limited to 512 rows and `tinybird.max_body_bytes` bytes.
Each request has a 2 s total timeout and a 1 s connect timeout, and bypasses
the cache. When a synchronous auction launch failure exceeds the batch limit,
Fastly queues the summary first and splits the rows that fit across up to four
requests. Those requests share one 2 s budget and retain the 512-row limit for
the auction. Rows that exceed the limits are logged as dropped. Provider rows
are never sent without their summary: Fastly rejects the batch when the summary
alone exceeds the body limit, and skips the auction's remaining requests when
the summary's request fails.

## Auction privacy boundary

Telemetry records operational auction facts, not the EC identifier. The event
model includes coarse device classification, auction source and outcome,
provider status and timing, slot dimensions, media type, seat, price,
currency, win state, and selected creative identifiers. Tests reject the
request's derived EC ID from serialized NDJSON.

`browser_family` is a coarse User-Agent classification. Recognized values
are `chrome`, `safari`, `firefox`, `edge`, and `opera`; unrecognized
clients produce no value. Edge, Opera, and iOS-specific tokens are matched
before generic Chrome or Safari tokens so embedded UA tokens do not
misclassify them.

## Access data path

Fastly attaches one request clock, records phases, and freezes it in the entry
point's `finalize` step, after terminal response effects and before the response
head commits. The freeze stamps headers-ready, appends `Server-Timing` when
allowed, and samples the response: one random draw against the configured
`access_sample_rate`, made before constructing the snapshot. `EdgeZero` then
delivers the response. After a committed application body, the entry point
completes the row from `EdgeZero`'s delivery report and queues it with the
request's auction batches. The row stores the same sample rate; joins to auction
rows therefore represent only the sampled access population.

```mermaid
flowchart TB
    A[Request clock and recorded phases] --> B[finalize: terminal response effects]
    B --> C[Headers-ready, Server-Timing and sampling]
    C --> D[Capture selected response dimensions]
    D --> E[EdgeZero delivers the response]
    E --> F[Complete the row from the delivery report]
    F --> G[Post-delivery: send auction batches, then the access row]
    G --> H[After-response identity lookups]
```

Auction-wait duration measures the actual collection interval after a provider or
mediator request started. `/auction` and `/_ts/page-bids` record this interval with
`pre_header` placement. Publisher HTML records `pre_header` or `in_stream` according
to where collection runs. A measured wait under one millisecond is `0`, with its
placement retained. Empty plans, routing-only or immediate outcomes with no network
work, and failures before collection leave wait timing null with `none` placement.

`auction_dispatched_ms` records the bidder dispatch offset, not the time a
response arrived. If every bidder fails registration or request preparation,
including failures reported during collection, the offset stays null. When
collection is abandoned or cut off, a pending request is counted unless the
deadline had already expired before handoff. The adapter does not confirm
whether bytes reached the wire in those cases. Mediator-only collection can
therefore have a wait, `auction_collected_ms` and commit offset while bidder
dispatch is null. A configured mediator alone is not launch evidence; the mediator
request must have been sent, whether it answered or failed in transport. An
immediate mediator result or a request that failed to launch is not network work.
Instrumentation does not start new mediator requests on paths that otherwise
return without dispatch.
Page-bids browser diagnostics use the same measured wait, not R minus D. Browser
wire fields retain the name `auctionResolvedMs`; the persisted access column is
`auction_collected_ms` to describe the collection-return point accurately.

Emission is best effort and uses the auction sink's post-delivery path. The access
row is sent after the request's auction batches and before after-response identity
lookups, as one Events API request with the same 2 s timeout, to the access
datasource with the access token. The client already has its response; the send
only extends the sandbox's work for this callback, and in a reusable sandbox it
delays the next request by up to that timeout. Ingest is not included in
`request_elapsed_ms`. A failed send or a non-2xx answer is logged once and not
retried. Accepted requests are not confirmed ingestion: check workspace ingestion
and quarantine during rollout.

## Access privacy boundary

The new `access_logs_v2` datasource has a configured 30-day TTL. Its 31 columns
contain:

- Event timestamp, normalized HTTP method, response status, and sampling rate.
- Fastly service ID, publisher domain, deployment environment, POP, country, and
  `ts_version`, which matches the Trusted Server build identifier in `x-ts-version`.
  It uses the build-pipeline override, exact Git tag, branch name, then six-character
  commit SHA, in that order; absent metadata is `unknown`. It is not the numeric
  Fastly activation version from `x-ts-fastly-version`. A branch name is not an
  immutable source fingerprint.
- Coarse route class and bounded route template, body mode, and template-cache
  state. Publisher paths collapse to `/`, `/other/*`, or an operator-allowlisted
  section such as `/news/*`; named routes retain parameter placeholders. Asset
  routes report `<configured prefix>/*`. A response without Trusted Server route
  metadata, such as a handler error or an `EdgeZero` 404 or 405, reports class
  `other` with the matched `EdgeZero` route pattern, or `unknown` when no route
  matched.
- App-build, filter, geo, KV, origin, template-cache, auction-wait, and stream
  durations, plus headers-ready and request-completion offsets and response bytes
  accepted by the transport. When origin dispatch overlaps other work, `origin_ms`
  measures only the remaining origin wait after overlap, not full origin latency.
  A template-cache hit skips the origin span. Unrecorded timings are null.
- `delivery_result` is `complete`, `partial`, or `error`, from `EdgeZero`'s
  delivery report for the committed application body. It describes local body
  handoff to the transport, not confirmed client receipt. `partial` means body
  bytes went out before the delivery failed; `error` means it failed before any
  body byte. A status of 200 can accompany either failure result. A response whose
  head never committed emits no row.
- Auction wait placement, dispatch/collection/commit offsets, and a random auction
  UUID. The UUID joins to `auction_events_raw.auction_id`, where coarse device
  class and browser family can also be present. Disabled auctions have no access
  UUID; active consent-denied observations retain their join key without launch
  milestones.

`appbuild_ms` measures the Fastly callback's application initialization: the
sandbox check on warm requests and, on cold requests, settings loading and
application construction. A warm sample can be non-null; this is not a cold-start
flag. Axum builds its state at startup and records no per-request app-build phase.
Adapter clocks start at different boundaries: Fastly after its health and debug
probes, before initialization; Axum in its timing middleware, after request
sanitization. Compare timings within one adapter rather than treating their T0
values as equal.

Access rows contain no raw path, query string, IP address, User-Agent, cookie,
EC ID, or creative content. Configuring a route section preserves that operator
value, so allowlist only content categories, not usernames or other identifiers.
The legacy `access_logs_raw` dataset is preserved separately, without backfilling
its raw paths into the new privacy-bounded dataset.

## Configuration and rollout

Both sinks require `tinybird.enabled = true` and the regional API host.
`auction_enabled` defaults to true for existing configurations. Set it to false
for access-only telemetry. The auction sink defaults to `auction_events_raw` and
requires that datasource's APPEND token key in `auction_token_secret`.

To enable access telemetry, deploy `access_logs_v2` first, create its
`ts_access_v2_ingest` APPEND token, and store the token value in the platform's
default app-config secret store. Set `access_enabled = true`,
`access_dataset = "access_logs_v2"`, `access_token_secret` to the stored key name,
and a positive `access_sample_rate`, such as `0.05`. Token values are resolved
when runtime settings load; only key names belong in config. Existing configs
that explicitly name `access_logs_raw` must change their dataset and token before
enabling this sink. Validation rejects exactly the normalized `access_logs_raw`
name when access is enabled. Custom dataset names remain allowed, and disabled
legacy configurations remain accepted. The default body limit is 1 MiB and the
minimum accepted limit is 1 KiB; an individual row exceeding the configured limit
is dropped.

Deploy the datasource before the emitting binary, then push the opt-in config
only after every serving binary understands it. Check ingestion freshness and
workspace quarantine before switching dashboards to the new datasource. Remote
deployment checks are required; source/schema alignment alone does not validate
a workspace cutover.

Before rolling back to a pre-observability binary, disable access telemetry,
remove `[observability]` and `tinybird.auction_enabled` (including overrides),
and re-push compatible config. Access-only deployments must also disable the
Tinybird master switch in that config. Keep both
datasources during rollback; do not drop or recreate the legacy dataset or redeploy
an older Tinybird project that omits `access_logs_v2`.

The exact settings and secret-handling dispositions are in
[Configuration](/guide/configuration#tinybird). Token provisioning and the
versioned cutover are described in
[`tinybird/README.md`](https://github.com/IABTechLab/trusted-server/blob/main/tinybird/README.md).
