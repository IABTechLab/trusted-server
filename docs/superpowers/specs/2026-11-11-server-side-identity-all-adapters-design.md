# Server-side identity on every adapter: design

Status: approved in #1559 and kept as the design record; the plan's GitHub tasks
ran on 2026-11-13. The state described here is a snapshot (see [Where things
stand](#where-things-stand)).
Read at Trusted Server main `598a85170` and EdgeZero main `e11ea308` (crates at
`v0.0.11`) on 2026-11-11 and 2026-11-12. [Integration
branches](#integration-branches) and the State lines that cite it were read on
2026-11-17, at Trusted Server main `1810c763a`. Epics: #1558 (Trusted Server) and IABTechLab/edgezero#468 (EdgeZero). Plan:
[server-side identity
plan](../plans/2026-11-11-server-side-identity-all-adapters.md).

## Goals

1. Axum is deployable from main as a production service on AWS, behind
   CloudFront and a load balancer.
2. Server-side identity works on every adapter whose platform can meet the
   record contract in [Platform support](#platform-support), delivered in the
   order Fastly, Axum, Cloudflare, Spin (DEC-4). Fastly and Axum are the MVP
   (DEC-2) and ship complete without any Cloudflare or Spin work. An adapter
   that cannot meet the contract rejects identity configuration at startup with
   a clear error and never runs identity without a record.
3. SharedID is read, stored and passed to bidders the way Prebid defines it,
   and shared state is passed through each adapter the right way.
4. Identity is written back as first-party cookies on the HTML document
   response, and on a same-origin EC route that the script Trusted Server
   injects into the page calls once the reader consents.

Target deployment profile: a publisher that runs client-side Prebid and wants
identity without the auction orchestrator. Its pages pass through Trusted
Server, so cookies can be set on the document response, which Safari does not
cap.

## Relationship to other work

- This is a program-level design across Trusted Server and EdgeZero. It is not
  the design that #1236 asks for. #1236 keeps its own scope; A1 to A10 under
  #1558 deliver the AX requirements. #1236's own open choices (key rotation,
  backup and restore, which Fastly-only features stay unsupported on Axum) stay
  with #1236.
- Each ticket's implementation PR carries its own design notes, and a plan
  when it needs one. This design fixes the requirements, the platform support
  matrix and the order.
- The EdgeZero cutover is #1506 (DEC-1).

## Where things stand

> **Snapshot as of 2026-11-17.** This section, [Platform
> support](#platform-support), the `State:` lines and the open decisions
> describe the code and plan as read from 2026-11-11 to 2026-11-17, apart from
> notes that give a later date. They record what the requirements were written
> against and are not kept up to date. [After the
> snapshot](#after-the-snapshot) lists the main changes since. #1558 and
> IABTechLab/edgezero#468 are the live trackers.

### After the snapshot

Read on 2026-12-30 at Trusted Server main `6d6e1feb6`:

- **Both integration branches landed.** IABTechLab/edgezero#495 merged on
  2026-12-07 and shipped in EdgeZero `v1.0.0`. #1608 merged on 2026-12-07
  (DEC-20). Main now pins EdgeZero by released tag (`v1.1.0`), so the SHA pins
  in AX-7 and EZI-6 are history.
- **The record backend is shared.** `ec/record_backend.rs` in core implements
  `EcKvStore` over EdgeZero's record store, and Fastly's `ec_kv.rs` is gone.
- **The EC route is live** at `/_ts/api/v1/ec`, and SharedID is sent as
  `pubcid.org`. #1535's `/_ts/consent` stays a separate core route (ID-9).
- **Stable IDs outlast WB-4's 30 days.** #1733 keeps SharedID and pull-sync IDs
  for up to 365 days in the record and the mirror cookie.
- **Decisions that were open.** DEC-13 is decided ([EC lifetime and
  renewal](2026-11-23-ec-sliding-expiration-proposal-design.md), #1655). The
  rate limiting in DEC-15 and the portable providers in EZI-2p were dropped
  (#1590, IABTechLab/edgezero#477 and IABTechLab/edgezero#474 closed as not
  planned). #1549, the only ticket DEC-12 blocked, closed with #1640. For DEC-8,
  EdgeZero's Cloudflare record store uses Durable Objects
  (IABTechLab/edgezero#615, merged after `v1.1.0`), and Spin's store is still
  open in IABTechLab/edgezero#484.
- **Tickets still open from the plan.** A7 (#1578), T8 (#1588), T9 (#1589) and
  T18 (#1597).

### State at the snapshot

Two lines of code carry Axum today.

- **Main.** Axum is a dev server. It binds loopback, reads config and secrets
  from env vars only, takes the client IP from the socket peer, has no geo,
  and stops on Ctrl-C only. Only Fastly has server-side identity. Axum,
  Cloudflare and Spin build an `EcContext` for consent alone, with no record
  store and no `ts-ec` cookie. They build a partner registry per request, for
  `/_ts/admin/eids` only.
- **Axum RC line.** Tag `v0.1.1-rc-axum.202611.2` (`7c6e68d94`) was the head of
  draft #1541 when read on 2026-11-11; #1541 has moved since. It adds production
  startup, the EC record in DynamoDB and celld, CloudFront geo, a container
  image and AWS examples. It branches from main at `2dd968aee` (2026-10-20),
  carries 74 commits that are not on main and is 29 commits behind it. It pins
  EdgeZero tag `v0.0.12-rc-axum.202611.1`, which is IABTechLab/edgezero#431
  (marked DO NOT MERGE). It has none of the provider stack: no server-side ID5
  or LiveRamp, no SharedID write-back and no mirror cookie.

Capability by adapter on main, and the open PR that adds each elsewhere:

| Capability                          | Fastly         | Axum                                  | Cloudflare                       | Spin                             |
| ----------------------------------- | -------------- | ------------------------------------- | -------------------------------- | -------------------------------- |
| EC minted and `ts-ec` set           | main           | #1536 (RC line)                       | none                             | none                             |
| `EcKvStore` backend for the record  | main (KV, CAS) | #1536 DynamoDB, #1537 celld (RC line) | none                             | none                             |
| Identify                            | main           | #1536 (RC line)                       | none                             | none                             |
| Batch sync, pull sync, admin lookup | main           | admin lookup answers 501 locally      | admin lookup answers 501 locally | admin lookup answers 501 locally |
| Auction EIDs from the record        | main           | #1536 (RC line)                       | none                             | none                             |
| Server-side providers               | #1487          | refused at startup on #1487           | refused at startup on #1487      | refused at startup on #1487      |
| Trusted client IP and geo           | main           | #1528, #1532 (EdgeZero RC revisions)  | `cf-connecting-ip`, country only | TCP peer, no geo                 |
| After-response work                 | main           | none                                  | none                             | none                             |
| Rate limiting                       | main (ERL)     | none                                  | none                             | none                             |
| First-party cookie write-back       | main           | RC line                               | none                             | none                             |

EdgeZero main provides none of these for Axum: production startup, SIGTERM
drain, trusted client IP, AWS config and secret stores, DynamoDB, geo, or
concurrent outbound HTTP with deadlines. Open PRs IABTechLab/edgezero#275
through IABTechLab/edgezero#439 add them. No EdgeZero PR adds a portable
after-response hook, conditional writes on the `KvStore` trait
(IABTechLab/edgezero#422's celld store has them on a separate API), a portable
client-IP accessor, geo
on Fastly, Cloudflare or Spin, or a rate limiter. EdgeZero main has no geo
module; `ctx.geo()` exists only on the IABTechLab/edgezero#439 stack, and only
Axum fills it there.

Main has no server-side providers. The single page-load write, the navigation
permit and the startup refusal of providers off Fastly exist only on #1487 and
the PRs stacked on it.

### Integration branches

Read on 2026-11-17. Each repository keeps an integration branch named
`rc/identity` (DEC-5, DEC-20). Each joins ready pull requests with
history-preserving merges and moves only forward: a pull request whose head
moves is merged again on top, and the branch is never force-pushed. Neither
branch has tags or branch protection. Each included pull request keeps its own
review. The intent on this date was that each would also land on main by itself;
DEC-20 records how Trusted Server's branch landed instead. Each branch carries
every pull request that delivers an in-review issue under its epic and is not a
draft.

| Branch                       | Pull request            | Head        | Carries                                                                                                                                                                                                                                                                                                   |
| ---------------------------- | ----------------------- | ----------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| EdgeZero `rc/identity`       | IABTechLab/edgezero#495 | `b6ada1cc`  | Main `e11ea308` with IABTechLab/edgezero#275, IABTechLab/edgezero#499, IABTechLab/edgezero#460, IABTechLab/edgezero#406, IABTechLab/edgezero#407, IABTechLab/edgezero#409, IABTechLab/edgezero#414, IABTechLab/edgezero#422, IABTechLab/edgezero#439, IABTechLab/edgezero#469 and IABTechLab/edgezero#502 |
| Trusted Server `rc/identity` | #1608                   | `7b4a43f00` | Main `1810c763a` with #1557, #1503 and the chain #1506, #1614, #1525, #1526, #1487, #1488 and #1489 (DEC-21)                                                                                                                                                                                              |

#1506 pins EdgeZero's branch at `f84ffbbb` by SHA. That revision carries
IABTechLab/edgezero#275 through IABTechLab/edgezero#439, so it holds R1's
content (EZI-6), and it becomes Trusted Server main's pin when #1506 merges.
IABTechLab/edgezero#422 now carries the celld record operations that
IABTechLab/edgezero#463 held until it closed on 2026-11-13.
IABTechLab/edgezero#502 delivers EZI-4a. It also reports country and region
through `ctx.geo()` on Fastly and on Cloudflare, which delivers EZI-4c.

The provider stack now sends its lookups through EdgeZero's outbound client and
keeps its records on #1526's async store. A lookup response first observed
after the batch cutoff is dropped, as the cutover already does for auction
bids, and #1489 runs pull sync as an after-response provider on that client.

### How the EC record write is split

The record logic is shared. `KvIdentityGraph` in
`crates/trusted-server-core/src/ec/kv.rs` owns the compare-and-swap retry
loops, consent tombstones and entry validation for every adapter. On #1487 it
also owns the page-load write. An adapter supplies only the `EcKvStore` trait
in `crates/trusted-server-core/src/ec/kv_backend.rs`, which has five
operations:

- a lookup that returns a generation marker
- a strongly consistent `key_exists`
- `insert` with `Add`, `Overwrite` or `IfGenerationMatch`
- a strongly consistent prefix listing
- delete

Each backend is written by hand because EdgeZero's `KvStore` gives none of
these guarantees. The Fastly backend calls the Fastly SDK directly
(`crates/trusted-server-adapter-fastly/src/ec_kv.rs`). The RC line adds DynamoDB
and celld backends inside the Axum adapter. EdgeZero's Fastly store drops what
the record needs: at EdgeZero main and at IABTechLab/edgezero#275's head its
read calls `lookup` without the generation, `exists` is a read, and inserts
carry no mode. So the Fastly backend can move onto EdgeZero only once EZI-2a
covers the Fastly provider. IABTechLab/edgezero#463's `CelldRecordStore`, now
in IABTechLab/edgezero#422, has the semantics on a separate API; IABTechLab/edgezero#414's DynamoDB provider
has strong existence and listing but no CAS and keeps every key in one
partition; IABTechLab/edgezero#410 and IABTechLab/edgezero#437 rule out
conditional writes today; and the `edgezero-store-aws` and
`edgezero-store-celld` crates compile only for native targets.

The target is one `EcKvStore` implementation in core over EdgeZero's
`KvStore` (DEC-3). The per-adapter backends are then deleted, and the DynamoDB
and celld conditional logic lives in EdgeZero's providers.

## Platform support

Identity runs on an adapter only where the record contract and geo are
supported. Elsewhere, startup rejects identity configuration (ID-2). Delivery
follows DEC-4: Fastly, Axum, Cloudflare, Spin.

| Capability                                                                    | Fastly                                                                                          | Axum                                                                 | Cloudflare                                                                                                                                                                                    | Spin                                                                                                                                                                                                                                                                                             |
| ----------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------- | -------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Record contract (generation read, create-if-absent, CAS, strong exists, list) | Supported. Fastly KV generations through EZI-2a; DynamoDB or celld through EZI-2p after the MVP | Supported. DynamoDB or celld through EZI-2b                          | DynamoDB or celld through EZI-2p and EZI-2c. Workers KV is eventually consistent with no CAS, and EdgeZero has no Durable Objects or D1 store on main, IABTechLab/edgezero#275 or the RC tags | DynamoDB or celld through EZI-2p and EZI-2s. Spin's own `spin-sdk` 7.0.0 `key_value` has get, set, delete, exists and get_keys only, with no prefix listing; the SDK exposes `wasi:keyvalue/atomics`, which defines a CAS resource, only as raw bindings in its doc-hidden `experimental` module |
| After-response work                                                           | Supported (after send)                                                                          | EZI-1, drained on SIGTERM                                            | EZI-1 over `waitUntil`                                                                                                                                                                        | Unsupported; the work runs before the response (DEC-14)                                                                                                                                                                                                                                          |
| Rate limiter                                                                  | Supported (Edge Rate Limiting)                                                                  | None in the MVP; the load balancer limits (DEC-11, DEC-15)           | EZI-5, backend per DEC-15                                                                                                                                                                     | EZI-5, backend per DEC-15                                                                                                                                                                                                                                                                        |
| Geo with region                                                               | Supported                                                                                       | CloudFront headers (A4, IABTechLab/edgezero#439)                     | `ctx.geo()` gives country and region (EZI-4c, IABTechLab/edgezero#502); Trusted Server still reads country only, from `cf-ipcountry`                                                          | None; needs EZI-4                                                                                                                                                                                                                                                                                |
| TLS fingerprint (JA4)                                                         | Runtime TLS through EdgeZero's `ctx.ja4()` (EZI-3)                                              | `ctx.ja4()` from a trusted proxy header such as CloudFront's (EZI-3) | `ctx.ja4()` from Bot Management, otherwise absent                                                                                                                                             | Absent (`NotExposed`)                                                                                                                                                                                                                                                                            |
| Trusted client IP                                                             | Supported                                                                                       | IABTechLab/edgezero#409                                              | `cf-connecting-ip`; EZI-3 accessor                                                                                                                                                            | TCP peer; EZI-3 accessor                                                                                                                                                                                                                                                                         |

Cloudflare and Spin move to Supported only when EZI-2c, EZI-2s, EZI-4c and
EZI-4s deliver for them (DEC-8 picks their store). Until then their startup
rejects identity configuration, and Goal 2 is met for them by that rejection.

## Requirements

Each requirement states behavior, then `Accept:` with the check that proves
it. "Supported adapter" means one where [Platform support](#platform-support)
marks the record contract and geo as supported.

### AX: Axum deployable

- **AX-1 Production serving.** The service binds a configured address, exits
  non-zero before listening when config, secrets or a required store fails to
  load, and on SIGTERM stops accepting, finishes in-flight requests and
  after-response tasks, and exits within a configured grace shorter than the
  ECS stop timeout. Accept: an ECS-style stop during a request with a pending
  record write completes the request and the write, and CI runs that test;
  startup with a missing secret exits non-zero before the port opens. State:
  the RC line has startup, SIGTERM and connection drain, and
  `scripts/test-native-ec-image.mjs` from #1536 passes locally but not in CI.
  Draining after-response tasks needs EZI-1; IABTechLab/edgezero#406 drains
  connections only.
- **AX-2 Managed config and secrets.** Config and secrets load from AWS stores
  through EdgeZero store providers. Environment overrides use the full
  `TRUSTED_SERVER__` prefix only. Accept: an Axum startup test loads config
  and secrets through the providers in IABTechLab/edgezero#414, and no runtime
  code reads a `TS_*` or `TRUSTED_SERVER_CONFIG_*` / `TRUSTED_SERVER_SECRET_*`
  name. State: main reads `TRUSTED_SERVER_CONFIG_*` and
  `TRUSTED_SERVER_SECRET_*`, which #1528 removes; the RC adds
  `TS_NATIVE_GEO_PROFILE_FILE`, `TS_NATIVE_BINDINGS_TOML` and
  `TS_APPCONFIG_TOKEN`. On 2026-11-23 #1532 renamed the first to
  `TRUSTED_SERVER__NATIVE_GEO_PROFILE_FILE`, which #1637 reads through
  `runtime_env!`.
- **AX-3 Trusted IP and geo.** The client IP comes only from trusted CloudFront
  and load balancer hops, IPv4 and IPv6. Country and US region come from
  CloudFront headers only from a trusted hop. The reference deployment enables
  geo, because an unknown country fails closed and issues no EC. Accept: an
  untrusted peer with forged forwarded and geo headers gets its own IP and no
  geo; a trusted IPv6 CloudFront hop is accepted; the reference deployment
  applies with geo on. State: IABTechLab/edgezero#409, IABTechLab/edgezero#439
  and #1532 accept IPv6; the reference Terraform in #1540 trusts IPv4 ranges
  only. At `db1ba337a` its example inputs turn on a CloudFront front door with
  geo, which reaches the application through `TS_NATIVE_GEO_PROFILE_TOML` rather
  than EdgeZero's geo binding (EZI-4a).
- **AX-4 Record store fit for production.** Writes are spread across partition
  keys by listing prefix: an EC row's partition is its IP hash, and a
  withdrawal marker's is the marker prefix and its EC ID, so no item is updated
  by every insert and listing stays strong within a partition (EZI-2a).
  Retries are bounded. Accept: a load test at the target page-load rate with
  provider refreshes (A5 sets the rate) shows no throttling, and rows from
  different IP hashes land in different partitions. State: #1536 puts every
  row under one partition key and updates one allocator item per insert, and
  IABTechLab/edgezero#414's DynamoDB store keeps every key in one partition.
- **AX-5 Production image.** An image built from source runs the production
  server. Accept: its entrypoint starts the production server with
  `STOPSIGNAL SIGTERM`. Publishing and attesting the image are outside this
  design (DEC-19). State: #1539 builds the production image; #1543 publishes
  the dev-server image (`STOPSIGNAL SIGINT`).
- **AX-6 Reference infrastructure.** The reference stack wires the DynamoDB
  table, port 443 egress for vendor APIs, a readiness signal, JSON logs, two or
  more tasks and an example rate-based rule at the load balancer, since Axum's
  own limits are off by default (DEC-11). A store outage only degrades identity
  (Failure handling), so the load balancer health check stays green while
  identity reports itself degraded. IABTechLab/edgezero#275 serves Axum on a
  current-thread runtime, so capacity comes from task count. Accept: the stack
  applies with those properties, the rate rule refuses traffic over its
  threshold, and with DynamoDB unreachable pages keep serving while identity
  reports degraded. State: #1540 at `db1ba337a` has the 443 egress (IPv4 only),
  a `/health` check, one task, a CloudFront front door for geo that its example
  inputs select, and a DynamoDB table whose IAM policy allows one partition key
  and one allocator item (AX-4); EdgeZero's readiness probe does not poll
  dependencies.
- **AX-7 Ships from main.** Main never pins an EdgeZero RC tag
  (IABTechLab/edgezero#431, IABTechLab/edgezero#462) or a revision that exists
  only on an RC branch, such as `456313675`, which #1528 pins today. Main may
  pin IABTechLab/edgezero#275's head under DEC-1, or a commit of EdgeZero's
  integration branch `rc/identity` under DEC-5, which carries only work headed
  for EdgeZero main; despite its prefix it is not an RC branch. Accept:
  `Cargo.lock` on main resolves every EdgeZero crate to a released tag,
  IABTechLab/edgezero#275's head or an `rc/identity` commit.

### ID: Server-side identity on every adapter

- **ID-1 One EC lifecycle.** On every supported adapter a consented document
  navigation or EC route call (ID-9) mints the EC, creates the record and sets
  `ts-ec` together. A cookie is never issued without a record. An existing EC is
  kept when geo is unknown. Accept: the conformance suite (T5) asserts on each
  supported adapter that a consented navigation creates the record and sets
  `ts-ec` in the same response, that a store failure sets no `ts-ec`, and that
  an existing EC survives unknown geo; on an unsupported adapter, startup with
  identity configuration fails.
- **ID-2 One shared record store.** The identity logic stays in core and
  becomes awaitable (#1526). It runs on one `EcKvStore` over EdgeZero's
  `KvStore` (DEC-3). A store that cannot meet the contract makes startup
  reject identity configuration with a clear error. Accept: no adapter crate's
  non-test code implements `EcKvStore`, and a store reporting
  `KvError::Unsupported` for the contract fails startup with identity enabled.
- **ID-3 Partner APIs answered locally.** Identify, batch sync, pull sync and
  admin lookup run on every adapter with a record store. Without one, identify
  and batch sync return a local error and never reach the publisher origin.
  Admin lookup already answers 501 locally; pull sync is outbound only. Accept:
  in each adapter's tests a capturing origin receives no identify or batch-sync
  request; with a store they run, without one they return 501.
- **ID-4 Providers on every supported adapter.** Lookups start at navigation
  alongside the origin fetch, share one deadline, and are awaited before
  finalization, so their IDs reach the record and the cookies of the same
  document response. A page load writes the record once. Accept: a mock
  provider that answers within the deadline has its ID in the record and in
  the mirror cookie of that navigation's response; one that misses the
  deadline is skipped and does not delay the response past it. The
  hashed-email status call (ID-10) counts against the same deadline. State:
  #1488 starts the status call and the lookups beside the origin fetch on
  Fastly.
- **ID-5 After-response work.** Only pull sync and guarded follow-up writes run
  after the response is sent: after send on Fastly, a task drained on SIGTERM
  on Axum, `waitUntil` on Cloudflare. On Spin the work runs before the response
  (DEC-14; DEC-16 rules out skipping it). Accept: on Fastly, Axum and Cloudflare
  a follow-up write recorded after send is in the record before the next
  navigation, and on Axum SIGTERM waits for it (A3). On Spin the follow-up write
  lands before the response.
- **ID-6 Rate limiting (after the MVP, DEC-15).** In the MVP, Fastly keeps
  main's limits on batch sync and pull sync and #1487's per-provider lookup
  limit, and Axum has none because the deployer's load balancer limits
  traffic (DEC-11). Until EZI-5, Fastly's limiter stays the existing
  `fastly::erl` bridge in the Fastly adapter, and T21 keeps it when it moves
  the handlers into core. After the MVP, provider lookups, batch sync, pull
  sync and record creation are rate limited on every supported adapter except
  Axum, where every limit stays off by default; batch sync is keyed per partner
  and the other keys follow DEC-15, and an Axum limit turned on in
  configuration runs per task, divided by the configured task count. Accept: in
  the MVP, Fastly's existing limits still refuse or skip over-limit requests
  after T21 and Axum's default configuration applies no limit; after the MVP,
  per-adapter tests hit each limit, and an Axum limit turned on for two tasks
  refuses at half the limit. State: Fastly Edge Rate Limiting is the only
  limiter; record creation is limited nowhere; #1487 keys lookups on the
  IP-derived EC prefix, so everyone behind one IPv4 address or IPv6 /64 shares
  a budget. #1488 makes the hashed-email status call (ID-10) before it checks
  that limit, so a provider over its limit can still cause a status call.
- **ID-7 Abuse resistance.** Where a trusted JA4 is available, record creation
  is refused when the JA4's TLS client family contradicts the User-Agent's
  browser family; a JA4 the rule does not recognize, or no trusted JA4 at all,
  does not block (DEC-18). The family rule and its data live in core with T12,
  which owns keeping them current; JA4 comes only from EdgeZero's `ctx.ja4()`
  (EZI-3). Accept: on each supported adapter a scripted client with a browser
  User-Agent and a non-browser JA4 creates no record, a current Chrome, Safari
  and Firefox JA4 that no list names still creates one, and a request with no
  trusted JA4 is not refused for lacking one. State: Fastly checks only that a
  JA4 exists plus a browser User-Agent platform; main's known-browser table
  (`ec/device.rs`) feeds analytics only and needs an HTTP/2 fingerprint that
  Axum behind CloudFront lacks; the RC's Axum checks only the User-Agent, with
  request filters, because it has no trusted JA4 (EZI-3); Cloudflare and Spin
  create no records yet. CloudFront sends JA4 to the origin only in the
  `CloudFront-Viewer-JA4-Fingerprint` header, which an origin request policy
  must forward. IABTechLab/edgezero#469 at `52f4a09f`, in EdgeZero's
  integration branch, fills Axum's `ctx.ja4()` from a trusted proxy header
  (`Ja4Source::TrustedProxyHeader`) and reports `NotExposed` otherwise.
- **ID-8 Body EIDs keep being saved.** EIDs sent in the `/auction` body are
  saved to the record. Accept: on each supported adapter a body EID is in the
  record after the request. State: main saves them on Fastly; the provider
  stack and the RC's Axum lifecycle do not.
- **ID-9 EC route.** A same-origin route, `/_ts/api/v1/ec` by default, lets the
  script Trusted Server injects into proxied pages report consent and receive
  identity, so a reader who consents after the page loads gets an EC on that
  page view instead of the next navigation. The script calls the route only for
  consent, so a reader who signs in after the page loads gets hashed-email IDs
  (ID-10) on the next navigation or route call. A `POST` whose `Origin` matches the
  page mints the EC when the reader has none and consent allows, creates the
  record, runs the providers as a navigation does, and sets `ts-ec`, the
  SharedID cookie and the mirror cookie on its own response. It carries what the
  script reads from the CMP: the TCF string from `__tcfapi`, and from `__gpp` the
  GPP string together with its applicable sections, because the sections can
  change while the string does not. The [EC route request
  contract](2026-11-18-ec-route-consent-script-design.md#request-contract-for-t19)
  defines the fields. Each field sent replaces its consent cookie for that
  request, and the script always sends the GPP string and its sections as a pair.
  An explicit EC withdrawal, such as Purpose 1 denied under GDPR, expires
  `ts-ec`, the SharedID cookie and the mirror cookie and tombstones the record in
  that response. Denying only Purpose 4 is not an EC withdrawal: `ts-ec` and the
  record stay, and the mirror cookie expires (WB-3 covers SharedID). When the
  tombstone write fails, the cookies still expire, but the route answers with an
  error instead of acknowledging the withdrawal. The `POST` answers with JSON
  holding exactly what WB-4 would put in the mirror cookie for that request, and
  the SharedID only under SID-2 and SID-6; the script merges it into Prebid, and
  nothing else in the record reaches the page. A plain `GET` answers Prebid's
  SharedID `pixelUrl` with an empty 204: it never mints, calls a provider or
  changes consent, and only re-sets an existing SharedID cookie from the record
  (WB-3).
  The script sends consent changes in order with at most one call in flight.
  While a call is in flight, a newer change replaces a waiting one, except a
  waiting withdrawal, which is never replaced: later changes wait behind it. So
  a withdrawal is sent after any grant in progress and before any later grant.
  The queue keeps that order while the page can send requests; it cannot
  guarantee delivery once the tab closes. The script discards a result that
  arrives while a newer consent change is waiting, and a withdrawal removes the
  IDs it merged into Prebid. Every response carries `Cache-Control: no-store`; a
  rate limit on the route waits with ID-6 (DEC-15). The route is served from the
  page's own host, which WebKit's cap on cookies from non-document responses
  exempts when the IP matches the page's (read from WebKit's source; the Accept
  tests it). Accept:
  on Fastly and Axum, a consented same-origin `POST` with no `ts-ec` creates the
  record and sets `ts-ec` and the SharedID cookie in that response; its JSON
  omits a non-mirrored partner's ID, an ID whose vendor's TCF consent is denied
  and an expired ID; a withdrawal issued while a grant call with no EC and
  delayed providers is in flight leaves no identity cookie, no live record and
  no ID in Prebid; with grant A in flight, a withdrawal B and then a grant C
  reach the server as A, B, C, so B expires the identity cookies and tombstones
  A's record and C is handled as a first consent with no `ts-ec`; a withdrawal
  whose tombstone write fails expires the identity cookies and gets an error
  status; a call whose GPP string is unchanged but whose applicable sections
  differ is evaluated with the new sections; a cross-site `Origin`, a `GET` and a
  client ID-7 refuses mint nothing and call no provider; an unchanged returning
  reader gets no `Set-Cookie`; and in Safari, with default cookie lifetimes,
  `ts-ec` and the SharedID cookie set by the route keep their one-year `Max-Age`
  on Fastly and on Axum behind CloudFront. State: on main only a real-browser
  navigation through the publisher proxy mints an EC, and no such route exists.
  #1535 (RC line) posts Sourcepoint's GPP string to a separate, non-minting
  `/_ts/consent` route, wired into each adapter's router. Update, 2026-12-30:
  main keeps `/_ts/consent` on purpose. With Sourcepoint enabled it is the page's
  only consent writer, so two queues never race, and that page does not mint an
  EC until the next navigation (the [script
  design](2026-11-18-ec-route-consent-script-design.md#activation)). The route
  lives in core (`ec/consent_update.rs`), so DEC-16 holds. #1692 tracks reporting
  through one queue.
- **ID-10 Hashed email from the publisher (DEC-9).** A publisher status
  endpoint, `[ec.hashed_email]`, returns the signed-in reader's hashed email.
  Trusted Server calls it with the request's whole `Cookie` header, at most once
  per collection phase (at navigation and after the response) and only when a
  provider that takes a hashed email has a source due for a new lookup; a
  refresh never calls it. A request with no cookies makes no call. When the
  endpoint's settings take a header or query parameter from a named session
  cookie, a request without that cookie makes no call either. Without such a
  setting Trusted Server cannot tell whether the reader is signed in, so any
  request with cookies makes the call when a lookup is due. Each such provider
  reads its value with its own jq-style path and sends it on unchanged; the value
  is never stored in the record or a cookie. LiveRamp looks up an envelope with
  it (`it=4`) and refreshes a live envelope without it (`it=19`); ID5 sends it as
  partner data (`pd`). Accept: on Fastly and Axum, a signed-in navigation makes
  one status call and LiveRamp's and ID5's IDs from it are in the record and
  the mirror cookie of that response; with a session cookie configured, a request
  that carries an unrelated cookie but not that one makes no call; an invalid or
  expired session may still cause a call, but supplies no hashed email; a refresh
  and a provider without the capability make no status call; a status call that
  misses the deadline skips only the providers that needed it. State: #1488
  implements it on Fastly.

### SH: Shared state passed the right way

- **SH-1 Built once.** Settings, the partner registry, store clients and the
  HTTP client are built once per process or isolate. Accept: an adapter test
  shows settings, the partner registry and store clients built once across two
  requests, and the HTTP client too, except Axum's, which stays per request
  until a measurement shows the Next.js regression gone; after that measurement
  Axum's client is held to the same rule. State: Cloudflare and Spin rebuild app
  state per request; Axum builds the partner registry per request (`app.rs:495`
  at #1506's head `9ec4711d3`) and the HTTP client per request on purpose,
  because a pooled client regressed a Next.js flow (main `platform.rs:620-623`).
  Keep that client choice unless a measurement shows the regression gone.
- **SH-2 Per-request state in the request.** Per-request values travel in the
  request context, never in a `thread_local` or in retained app state. Accept:
  no `thread_local!` or atomic in app state holds a per-request value. State:
  #1487 (and #1488, #1489 on it) keeps lookups in a `thread_local`; #1527 and
  #1528 keep a per-request `AtomicBool` in the Fastly `AppState`.
- **SH-3 No executor nesting.** No `block_on` runs inside async code. Accept:
  the remaining `block_on` calls are only at adapter entry points. State: #1526
  wraps finalize in `block_on` (Fastly `main.rs:550`) and #1487 calls
  `block_on` inside finalize (`main.rs:699`), which panic together. Core pull
  sync and Cloudflare and Spin config reads also call `block_on` on main;
  #1526, #1506 and the RC remove the pull-sync one, RC commit `933de5921`
  removes Spin's, and Cloudflare's remains everywhere.
- **SH-4 No first-request capture.** Cloudflare does not keep the first
  request's `Env` in a set-once `thread_local`. Accept: two requests with
  different `Env` values each see their own.
- **SH-5 One app for every adapter.** The identity routes (identify, batch
  sync, admin lookup and the EC route), pull sync, the EC lifecycle, provider
  lookups and cookie write-back run from one app built in core, which every
  adapter mounts and which builds its state once (SH-1). An adapter crate
  supplies only platform services: through EdgeZero where it offers them, and
  otherwise through the adapter's existing platform bridge until the EdgeZero
  ask lands and Trusted Server adopts it (today Fastly's limiter, ID-6, and
  Fastly's geo: IABTechLab/edgezero#502 fills `ctx.geo()` there, but Trusted
  Server's Fastly adapter still looks geo up itself, EZI-4). A capability an
  adapter lacks is an EdgeZero ask, never new code in that adapter (DEC-16). The
  app fills every provider signal from the request, including the `Referer` and
  `Accept-Language` headers that ID5's fetch sends (#1488). Accept: no adapter
  crate's non-test code calls EC generation, finalization or an identity handler
  directly, and the same conformance suite (T5) runs on each supported adapter.
  State: at #1506's head only the Fastly adapter wires identity (EC generation
  and finalization are called from its `app.rs` and `main.rs`); Axum, Cloudflare
  and Spin each build their own router without it.

### SID: SharedID handled the way Prebid defines it

- **SID-1 Cookie name from config.** The server reads SharedID from the cookie
  named by the publisher's Prebid `storage.name`, held in
  `managed_user_ids[].storage.name`. Prebid has no default; `_sharedid` and
  `_pubcid` are common. Accept: with `storage.name = "_pubcid"` a `_pubcid`
  cookie is read on every supported adapter, and a cookie named `sharedId` is
  not. State: main reads only `sharedId` (`constants.rs:10`), Prebid's module
  name, on Fastly for the record and on every adapter for `/_ts/admin/eids`.
- **SID-2 Opt-out.** A `_pubcid_optout` cookie stops SharedID reads, storage,
  sending, creation and write-back. Prebid also reads the opt-out from
  localStorage, which the server cannot see, so the injected script copies a
  localStorage `_pubcid_optout` into the cookie (T20). Accept: with
  `_pubcid_optout` present nothing SharedID-related is read, stored, sent,
  created or written, and a localStorage-only opt-out stops creation from the
  next request on.
- **SID-3 One canonical EID.** SharedID is stored and sent as source
  `pubcid.org`, atype 1, once. Accept: a bidder request built from cookie,
  `ts-eids`, body and record that carry the same UUID has exactly one EID
  `{source: "pubcid.org", atype: 1}`. State: a `pubcid.org` partner already
  stores and sends the right EID from `ts-eids` and the body; the `sharedId`
  cookie path is hard-wired to `sharedid.org` (`ec/prebid_eids.rs:241`);
  browser-written records default to atype 3; the outbound merge dedupes only
  within one source.
- **SID-4 OpenRTB placement.** EIDs go in `user.eids` for OpenRTB 2.6, and in
  `user.ext.eids` only for a named downstream that needs it. Accept: the
  bidder, Prebid Server and APS requests carry `user.eids`, and every test
  that asserts EIDs are absent checks both fields. State: every builder writes
  only `user.ext.eids` (`auction/openrtb.rs:372`,
  `integrations/prebid.rs:2882`, `integrations/aps.rs:1131`).
- **SID-5 Retention** (proposed; open under DEC-7). The record keeps a SharedID
  for as long as the record lives, and the stored value wins over a different
  browser value. When neither has one, the server creates it (decided, DEC-7;
  WB-3). Accept: a stored SharedID survives a request carrying a different cookie
  value. State: main does this on Fastly (`ec/kv.rs:134-174`); #1488 keeps a
  cookie-read SharedID for 24 hours and lets the cookie replace it.
- **SID-6 EID consent.** Reading SharedID into the record, storing it, sending
  it and writing it back each need EID permission (TCF Purposes 1 and 4,
  through the consent module's EID predicate in `consent/mod.rs`), in
  addition to EC permission and the SID-2 opt-out. EC permission alone
  (`consent_allows_ec`, Purpose 1) is not enough. Where consent is required
  but missing, permission is denied. Accept: on each supported adapter, with a
  populated record, an absent or different browser cookie, Purpose 1 granted
  and Purpose 4 denied, no SharedID is read, sent or written back.

### WB: First-party write-back

- **WB-1 Issue and refresh on document and EC route responses only.** Identity
  cookies are issued or refreshed only on top-level HTML document responses and
  EC route responses (ID-9), on every supported adapter. Expiry is wider: a
  header core generates to expire an identity cookie may also appear on any
  response that already runs identity finalization, such as a publisher API
  response. Accept: no asset or other API response issues or refreshes an
  identity cookie, even when the origin supplies one, and an API response that
  already runs identity finalization still expires a withdrawn cookie. State:
  main mints `ts-ec` on Fastly navigations, and the RC adds Axum.
- **WB-2 `ts-ec` lifetime.** `ts-ec` keeps
  `Domain=.<publisher>; Path=/; Secure; SameSite=Lax; HttpOnly; Max-Age=31536000`.
  Whether returning readers get a refresh is DEC-13. Accept: once DEC-13 is
  decided, its rule holds and a returning reader whose cookie needs no refresh
  gets no `Set-Cookie`. State: set only for a new or rotated EC.
- **WB-3 SharedID cookie.** When SID-2 and SID-6 allow it, the server sets the
  SharedID cookie from the record if the request has none or a different value.
  When neither the record nor the request has one, the server creates a SharedID
  in the format Prebid writes (a UUID v4), stores it in the record and sets it
  the same way, because a browser may block Prebid.js from loading at all
  (DEC-7). It creates and writes back a SharedID only when the configured
  `storage.type` is `cookie` (Prebid's `cookie&html5` counts as `cookie`): with
  `html5` Prebid never reads the cookie, so a server-made SharedID would split
  the reader's identity (SID-3). It uses Prebid's storage name and the Domain
  Prebid writes with, is not HttpOnly, and is `Secure; SameSite=Lax`. It applies
  Prebid's configured `storage.expires` to both the cookie and its `<name>_cst`
  companion, and one year when that is unset. It keeps the companion consistent,
  since a missing or different one makes Prebid rewrite the cookie from script,
  which Safari caps. Prebid's `extend` with a `pixelUrl` keeps working alongside
  it. Accept: record present and cookie absent gives both cookies with those
  attributes; `storage.expires = 30` gives both a 30-day `Max-Age`; a consented
  first visit with no SharedID anywhere gets one created, stored and set, and a
  reader with `_pubcid_optout` gets none; with `storage.type = html5` the server
  neither creates nor sets a SharedID; an equal cookie with a consistent
  `<name>_cst` gives no `Set-Cookie`; an equal cookie with a missing or different
  `<name>_cst` re-sets only the companion; Purpose 1 denied or `_pubcid_optout`
  expires both; Purpose 4 denied with Purpose 1 granted gives no `Set-Cookie` and
  leaves the browser's cookie alone. State: no branch writes it.
- **WB-4 Mirror cookie.** `__Host-ts-eids-mirror` as in #1489: opt-in per
  partner (DEC-10), dropped per vendor when TCF consent is denied, needs
  `bidstream_enabled` and Purpose 4, 3,584-byte budget, host-only. Every
  mirrored ID expires within 30 days. Accept: an ID written with no stated
  expiry is mirrored with an expiry of at most 30 days. State: in #1489 such an
  ID never expires (`Expiry::Never`); closed #1461 capped mirrored IDs at 24
  hours.
- **WB-5 Cacheable pages.** An unchanged cookie gets no `Set-Cookie`, and a
  response carrying `Set-Cookie` is not stored in a shared cache. Accept: a
  returning reader with unchanged cookies gets no `Set-Cookie`, and the
  template-cache deny list uses the configured SharedID name. State: main
  enforces the cache rule on every adapter (`response_privacy.rs:122-148`) and
  does not re-set `ts-ec`, but re-sets the `ts-ec-pull-complete` marker about
  hourly, which #1489 retires; the deny list names only `sharedId`.
- **WB-6 Identity-only page script.** A tsjs mode captures Prebid's IDs without
  the auction shim, reads the mirror cookie and merges the IDs into Prebid.
  Accept: in that mode Prebid receives the mirrored IDs and no Trusted Server
  bidder is added to ad units. State: the `ts-eids` capture runs only inside
  the shim, and nothing reads the mirror.

### EZI: asks of EdgeZero

Behavior and acceptance only. EZI IDs are distinct from #1506's EZ-n
requirement IDs. Each ask is split by platform, in DEC-4 order: the Fastly
and Axum parts ship in R1, R1b, R2 and R2b, except EZI-2p and EZI-5, and never
wait on a Cloudflare or Spin part.

- **EZI-1 After-response work.** A task registered during a request runs after
  the response is delivered, bounded in time. Accept: on Fastly and Axum the
  task runs after delivery, and on Axum SIGTERM waits for registered tasks up
  to the grace; later, on Cloudflare the task runs after delivery, and Spin
  returns a capability error.
- **EZI-2a Record contract, the Fastly provider and the local store.** `KvStore`
  gains a read that returns a generation marker, writes in `Add`, `Overwrite`
  and `IfGenerationMatch` modes with a precondition-failed outcome, strongly
  consistent existence, and prefix listing that is strongly consistent within
  a partition: the caller declares how a key maps to its partition, and a
  listing whose prefix is a whole partition reads strongly. A store that cannot
  meet this reports `KvError::Unsupported`. Accept: an EdgeZero contract suite
  passes against the Fastly provider under Viceroy and against EdgeZero's local
  persistent store (`PersistentKvStore`), which the Axum development server
  uses.
- **EZI-2b DynamoDB and celld providers on Axum.** Both meet the EZI-2a
  contract on Axum. DynamoDB uses each key's partition as its partition key, so
  writes spread across partitions and no item is updated by every insert
  (AX-4). Accept: the contract suite passes against both on Axum, listing
  within a partition is strong, and keys in different partitions land in
  different DynamoDB partitions.
- **EZI-2p Portable DynamoDB and celld providers.** The same providers run on
  every adapter over EdgeZero's outbound HTTP, while the native stores (Fastly
  KV, Cloudflare KV, Spin KV) stay on their own platform (DEC-3). Each states
  the credential source it uses on WASM targets and a latency budget for a
  conditional write. Accept: the contract suite passes against both on Fastly;
  EZI-2c and EZI-2s run it on Cloudflare and Spin.
- **EZI-2c and EZI-2s Cloudflare and Spin stores.** On each platform the
  portable DynamoDB and celld providers (EZI-2p) pass the EZI-2a contract, and
  the native store meets it or reports `KvError::Unsupported`; DEC-8 picks the
  default. Accept: the contract suite passes for every store offered there, and
  a native store that cannot meet it reports `Unsupported`, so identity on it is
  rejected at startup.
- **EZI-3 Trusted client metadata.** One accessor returns the trusted client IP,
  and one the JA4 fingerprint where a trusted provider supplies it
  (IABTechLab/edgezero#283), on every adapter, Fastly and Axum first. JA4 is an
  EdgeZero abstraction, `ctx.ja4()`, that each adapter fills from its own
  source: Fastly from runtime TLS, Cloudflare from Bot Management, Axum from a
  trusted proxy header such as CloudFront's `CloudFront-Viewer-JA4-Fingerprint`
  set by a hop EdgeZero's checked ingress trusts, and Spin never (`NotExposed`).
  Trusted Server reads JA4 only through it. Accept: the same accessors work on
  each adapter as its part lands, and a JA4 header from an untrusted peer reads
  as absent.
- **EZI-4 Geo with region on every adapter.** `ctx.geo()` gives country and
  region. Fastly keeps its existing geo. Axum uses CloudFront geo from
  IABTechLab/edgezero#439, bound from EdgeZero's manifest so an application
  reads `ctx.geo()` without its own boot profile (EZI-4a). Cloudflare reads its
  request metadata (EZI-4c, delivered by IABTechLab/edgezero#502). Spin, whose
  requests carry no geo, reads a trusted ingress header the platform sets or a
  KV- or API-backed provider (EZI-4s, as #1518 describes for WASM targets).
  Accept: a US request on Cloudflare and on Spin reports country and region, and
  Axum's geo loads with no Trusted Server geo setting.
- **EZI-5 Rate limiter (after the MVP, DEC-15).** A limiter with Fastly Edge
  Rate Limiting and
  an in-memory backend for Axum, then Cloudflare and Spin backends per
  DEC-15. Accept: a contract test passes per backend.
- **EZI-6 Integration points.** EdgeZero keeps the integration branch
  `rc/identity` for this work (DEC-5, IABTechLab/edgezero#495). Each
  integration point is a commit on it that Trusted Server main pins by SHA
  until EdgeZero releases the work; there are no tags. R1 is the first commit
  that carries IABTechLab/edgezero#275 through IABTechLab/edgezero#439, so Axum
  production serving does not wait for the record contract. R1b adds EZI-2a and
  EZI-2b. R2 adds the Fastly and Axum parts of EZI-1. R2b adds EZI-3,
  IABTechLab/edgezero#90, IABTechLab/edgezero#92, the JA4 accessor
  (IABTechLab/edgezero#283) and Axum's geo binding (EZI-4a), so providers never
  wait on JA4. Together R1, R1b, R2 and R2b cover Fastly and Axum. R3 adds the
  Cloudflare parts of EZI-1 to EZI-4, and R4 the Spin parts. EZI-2p and EZI-5
  follow the MVP (DEC-15). Accept: each integration point is a commit on
  `rc/identity` that Trusted Server main pins; R1, R1b, R2 and R2b contain no
  Cloudflare or Spin part.

## Configuration

- The SharedID cookie name comes from `managed_user_ids[].storage.name`; no
  new setting (SID-1).
- The existing EC settings enable identity; startup rejects them where
  identity is unsupported (ID-2).
- Provider `rate_limit_per_hour` and `mirror_enabled` from #1487 and #1489
  follow DEC-15 and DEC-10; on Axum no limit applies by default (DEC-11).
- The reference deployment turns geo on (AX-3).
- Environment overrides use the `TRUSTED_SERVER__` prefix only (AX-2).
- Record stores are EdgeZero logical stores in `edgezero.toml`, with no
  adapter-local store setting (ID-2).
- The EC route path is configurable; the default is `/_ts/api/v1/ec` (ID-9).

## Consent and privacy

- Creating an EC needs TCF Purpose 1 (`consent_allows_ec`). EIDs, SharedID
  included, need Purposes 1 and 4 (SID-6).
- An unknown jurisdiction blocks new ECs (fail closed) and keeps an existing
  one.
- The mirror cookie is readable by page scripts, so it is opt-in per partner
  and filtered per vendor (WB-4, DEC-10).
- The `_pubcid_optout` cookie is honored; a localStorage opt-out is invisible
  to the server (SID-2).
- The EC route reads consent from the request's cookies and `Sec-GPC`, as a
  navigation does, except for what the injected script reads from the CMP and
  sends with the call: the TCF string, and the GPP string paired with its
  applicable sections. Each value sent replaces its consent cookie for that
  request. Both sources pass through the same decoding and the same Purpose 1
  rule (ID-9).
- Only an explicit EC withdrawal expires `ts-ec` and tombstones the record.
  Losing Purpose 4 alone stops EIDs and keeps the EC (ID-9).

## Failure handling

- A store that fails or keeps failing a precondition after bounded retries
  means no new EC and no `ts-ec` on that response; an existing `ts-ec` stays
  (ID-1).
- An explicit EC withdrawal whose tombstone write fails still expires the
  reader's identity cookies. The failure is logged, and a consent call answers
  with an error, so it never acknowledges a withdrawal the record does not hold
  (ID-9, WB-1).
- A provider that times out, errors or is rate limited is skipped and never
  delays the response past the deadline (ID-4).
- A failed after-response task is logged and retried on the next navigation,
  and never holds shutdown past the grace (AX-1, ID-5).
- An unsupported capability fails startup with an error that names the
  capability and the adapter (ID-2).

## Compatibility and rollout

- Fastly records holding a SharedID under `sharedid.org` are re-filed under
  `pubcid.org`, atype 1, on their next write (T3). There is no bulk migration.
- `user.ext.eids` stays only for the downstreams T2 names.
- `ts-ec` format and attributes do not change.
- Adapters gain identity in the order Fastly, Axum, Cloudflare, Spin. The MVP
  is Fastly and Axum; Cloudflare and Spin follow it. Until an adapter's
  tickets land, its startup rejects identity configuration.
- The RC tag keeps its current use until main reaches parity; RC units close
  as their ports land.

## Out of scope

- A narrow install with one path rule and no page proxy. The EC route (ID-9)
  serves pages that Trusted Server proxies; that install would also need the
  script served without the page proxy.
- Conformance with the SharedID Edge specification.
- Binary attestation and package publishing (#1449, #1463, #1543). They
  continue on their own track at lower priority (DEC-19).
- An Akamai adapter.

## Decisions

Decided:

- **DEC-1 Cutover** (user, 2026-11-11). #1506 is the EdgeZero cutover. #1527
  closes once #1506 covers its tests.
- **DEC-2 MVP** (user, 2026-11-12). Fastly and Axum are the MVP: plan waves 0 to 9.
  Since DEC-9 it rests on one point nobody has decided, SharedID retention
  (DEC-7, under Open), which the plan assumed. Cloudflare, Spin and the
  decision-gated work follow it.
- **DEC-3 Shared record store** (user, 2026-11-11). The EC record runs on one
  `EcKvStore` over EdgeZero's `KvStore`, with no per-adapter backends. The user
  reaffirmed it on 2026-11-12: Axum's record uses EdgeZero's pluggable `KvStore`
  adapters (DynamoDB and celld through EZI-2b in the MVP), never an Axum-only
  store such as #1536's. The DynamoDB and celld adapters are available to every
  adapter (EZI-2p, after the MVP); the native stores (Fastly KV, Cloudflare KV,
  Spin KV) only to their own platform.
- **DEC-4 Platform order** (user, 2026-11-12). Fastly, then Axum, then
  Cloudflare, then Spin. Fastly and Axum (the MVP, DEC-2) must ship without any
  Cloudflare or Spin work: no Fastly or Axum item is blocked by a Cloudflare or
  Spin item. Shared work may touch every adapter (the shared app and the
  rejection, 501 and absence paths in the plan's Global Constraints). Cloudflare
  and Spin follow the MVP.
- **DEC-5 EdgeZero integration branch** (user, 2026-11-12; no tags,
  2026-11-14). EdgeZero keeps an integration branch, `rc/identity`
  (IABTechLab/edgezero#495), that carries the unreleased work headed for
  EdgeZero main: IABTechLab/edgezero#275, the IABTechLab/edgezero#406 to
  IABTechLab/edgezero#439 chain and the EZI tickets. Trusted Server main pins
  its commits by SHA (R1, R1b, R2 and R2b in the MVP) instead of waiting for an
  EdgeZero release, and repins to a released tag once EdgeZero publishes one.
  The user ruled out tags on the branch on 2026-11-14. It moves only forward,
  by merges, and is never force-pushed. A fix for an included pull request
  goes into that pull request, and the branch takes it as a plain merge.
- **DEC-6 Base for the Axum line** (user, 2026-11-12). Forward-port the RC line
  to main rather than back-port the provider stack to it, which conflicted in 13
  to 23 files at the heads first measured and 21 to 24 at the round-4 heads.
  #1531 restacks on #1506 for A1 and #1532 on #1531 for #1529. The image and
  Terraform units (#1539, #1538, #1540) restack on #1531: #1539 and #1538 apply
  cleanly, and #1540 at `db1ba337a` conflicts in one file,
  `docs/guide/native-ec-persistence.md`. #1536 and #1537 are not restacked:
  their Axum-only stores, store selection and wiring give way to EZI-2b, T6 and
  T21, and their tests move into A2, A8 and T5. #1535 goes into the EC route
  (T19, T20), and #1533 and #1534 close as copies of #1525 and #1526. As landed,
  #1535's `/_ts/consent` stayed a separate core route (ID-9).
- **DEC-7 SharedID creation** (user, 2026-11-12). When neither the record nor
  the request has a SharedID, the server creates one, because a browser may
  block Prebid.js from loading at all (WB-3). Retention is listed under Open.
- **DEC-9 LiveRamp identifier** (user, 2026-11-25). LiveRamp drops the Custom
  ID, which was the IP-derived EC prefix shared by everyone behind one IP,
  because LiveRamp confirmed that every ATS route needs a hashed email. It looks
  up envelopes from the publisher's hashed email instead (ID-10), and ID5 takes
  the same value as partner data. T22 enables LiveRamp on it.
- **DEC-10 Mirror partners** (user, 2026-11-12). ID5 and LiveRamp, the
  important identity providers, get `mirror_enabled`, and the MVP's provider
  and mirror checks (T11, A10) use them.
- **DEC-11 Axum rate limiting** (user, 2026-11-12). Every limit is off on Axum
  by default, inbound and outbound, because deployers rate-limit at their own
  load balancer; the reference stack shows one rule (AX-6). Once rate limiting
  returns (DEC-15), a limit a deployer turns on keeps its own in-memory counter
  in each task and enforces the limit divided by the configured task count. No
  shared counter is planned.
- **DEC-16 One implementation for every adapter** (user, 2026-11-12). Every
  feature is built once and works on every adapter, delivered in DEC-4's
  order. Shared logic lives in Trusted Server core; a platform capability an
  adapter lacks is an EdgeZero ask, never code in one adapter crate (SH-5).
  SH-5 records the existing platform bridges that stay until their asks land.
- **DEC-17 celld in the MVP** (user, 2026-11-12). EZI-2b delivers both the
  DynamoDB and the celld provider before R1b.
- **DEC-18 JA4 when available** (user, 2026-11-12). ID-7 relies on a trusted
  JA4 where the adapter supplies one; without one, record creation is not
  blocked. JA4 is EdgeZero's abstraction (EZI-3), never read by Trusted
  Server from a header or a platform SDK.
- **DEC-19 Attestation and packaging excluded** (user, 2026-11-12). Binary
  attestation and package publishing (#1449, #1463, #1543) are not part of
  this work and carry lower priority. The MVP builds the production image
  from source (AX-5) without publishing or attesting it.
- **DEC-20 Trusted Server integration branch** (user, 2026-11-14; fixes
  upstream, 2026-11-17). Trusted Server keeps its own `rc/identity` (#1608)
  under DEC-5's rules: main and the ready Trusted Server pull requests the
  identity work builds on, joined by merges, on the EdgeZero revision #1506
  pins. Since 2026-11-17 a conflict between included pull requests is fixed in
  the pull request that lands second, which merges the one below it, and the
  branch takes plain merges; an issue under the epic is filed only when no open
  pull request can carry the fix. The earlier resolutions in its own merges
  (`30a74def1`, `4a414a00b`, `6b32d2b61`) stay in its history, and #1608 lists
  them. The branch landed on main on 2026-12-07 as one squash, `9553e828d`, not
  one pull request at a time. Its tree equals the branch's final head, and the
  commits main took next for included pull requests, through `070d07dd6`,
  change no file. DEC-21's order therefore shaped the stack, not the landing.
- **DEC-21 Merge order: the cutover first** (user, 2026-11-17). The Trusted
  Server pull requests stack linearly on #1506: #1614 (T1), #1525, #1526,
  #1487, #1488 and #1489, each based on the one before it, with #1487 also
  merging #1557. On GitHub the chain is stack 1621. Each pull request carries
  its own adaptation to the ones below it, so T1, #1525 and #1526 now land after
  #1506 instead of before it.

Open at the snapshot; [After the snapshot](#after-the-snapshot) says what has
been settled since:

- **DEC-7 SharedID retention.** The plan assumed, without a recorded decision,
  that the stored value wins over a different browser value and lives as long as
  the record (SID-5). T13 depends on it. Main ships the first half: a live stored
  SharedID wins. For lifetime, main keeps the SharedID of an enabled `sharedid`
  provider for 365 days from its write by default (`uid_lifetime_days`, #1733),
  and never past the record.
- **DEC-8 Cloudflare and Spin store.** Which store Cloudflare and Spin use by
  default for the record: the DynamoDB or celld adapter, or a native store that
  meets the contract, per [Platform support](#platform-support). Blocks EZI-2c,
  EZI-2s, R3, T8 and T9.
- **DEC-12 EC EID source.** Which source name the EC uses, and whether it keeps
  going out as `user.id`. Blocks #1549; no other ticket until decided.
- **DEC-13 `ts-ec` refresh** for returning readers. Blocks T16.
- **DEC-14 Spin after-response work.** The work runs before the response,
  because DEC-16 rules out skipping it. Open: the latency it may add and its
  bound. Blocks T9.
- **DEC-15 Rate limiting after the MVP** (user, 2026-11-12, deferred). Rate
  limiting is punted past the MVP: the keys (batch sync stays per partner),
  EdgeZero's limiter with its Cloudflare and Spin backends, and new limits on
  record creation and on Axum. Blocks EZI-5, EZI-5c, EZI-5s and T10.

## How the claims were checked

Every state and "not implemented" claim comes from reading code at named
revisions, not from PR descriptions:

- Code: `git grep` and `git show` across Trusted Server main, every open PR
  head in both repositories, the RC tags, branches with no open PR, and PRs
  merged or closed since 2026-10-01.
- Overlaps and conflicts: `git diff --name-only` between heads and
  `git merge-tree --write-tree` trial merges.
- PR and issue state: `gh pr view` and `gh api graphql`, read on the dates in
  the status line.
- The full CI gate list ran at this PR's first head, and the docs gates at
  each later head; results are in the review threads and the PR's head-move
  comments.

## Review log

### Round 1, 2026-11-12

Reviews 5871533635 and 5871619954 at `00df85414`, from fresh agent sessions
covering factual claims, consistency and coverage, merge-order feasibility, and
repository policy. 34 findings: 8 blocking, 17 should-fix, 9 nits. This
revision addresses them; each thread holds its disposition.

### Round 2, 2026-11-12

Review 5875159165 at `7cb8933f7`. It accepted and resolved 28 round-1 findings
and left six open: the fallback clock (thread 1), the review log and draft gate
(7), SH-1's acceptance against the Axum HTTP client exception (14), the RC-unit
baseline (15), ID-5's acceptance on Spin (18) and decision gates missing from
plan cells (23). It added two should-fix findings: Task 1 must re-parent the
EdgeZero issues it moves (35), and WB-3's no-write case must require a
consistent `<name>_cst` (36). No blocking finding. The revision after it
addresses all eight. The PR stays in draft while known changes remain and is
marked ready for each review round, as CONTRIBUTING.md asks.

### Round 3, 2026-11-12

Review 5877498110 at `fbdfbedef` accepted and resolved threads 1, 7, 14, 15,
18, 23, 35 and 36, found nothing blocking and opened one should-fix, thread 37:
the plan's `gh issue view` and `gh pr view` calls did not name the repository.
The decision commits that followed (`ba106e554` to `c4417b7f8`) are recorded
below.

### Ticket audit, 2026-11-12

At the user's request, an audit of every plan ticket's order, priority, size
and MVP need, with each blocker checked against code at the PR heads. In the
spec, EZI-3 adds JA4, because ID-7 cannot pass on Axum without it, and ID-7's
state and the platform table say so; EZI-6 moves the record contract into R1b,
so A1 no longer waits for it; DEC-2's MVP is plan waves 0 to 9; and DEC-8,
DEC-9, DEC-11 and DEC-12 list every ticket they block. The plan's changes are
listed in the PR conversation.

Later that day the user decided the Axum half of DEC-11: each task keeps its
own counter with every limit divided by the task count, and the MVP has no
shared counter. EZI-5 no longer waits on a decision, and the rest of the old
DEC-11 (keys, task count, Cloudflare and Spin backends) is now DEC-15.

The user then brought the EC route into the MVP (ID-9): the script Trusted
Server injects into proxied pages calls a same-origin route that mints the EC
and writes the cookies on its own response, and the route answers both
Prebid's `pixelUrl` and the script's JSON call. ID-1 and WB-1 now include that
route, and the Axum mirror cookie (T14) is P1.

The user then required every feature to be built once and work on every
adapter, with platform gaps sent to EdgeZero (DEC-16). SH-5 adds one identity
app in core that every adapter mounts (T21). The per-adapter identity tickets
shrink to turning that app on with each adapter's EdgeZero capabilities and
passing the conformance suite, and T7, T14 and A11 fold into A2 and A10.
EZI-2a adds EdgeZero's local store for Axum development, and EZI-4 binds
Axum's geo provider from EdgeZero's manifest.

The user then turned every Axum limit off by default, inbound and outbound,
because deployers rate-limit at their own load balancer (DEC-11), and asked
for an example rate rule in the reference stack (AX-6). A7 no longer waits on
DEC-15.

The user then punted rate limiting past the MVP (DEC-15): EZI-5 and its
Cloudflare and Spin parts and T10 move to a later row, and Fastly keeps main's
limits. The user also decided DEC-7: the server creates a SharedID when the
reader has none, because a browser may block Prebid.js from loading (WB-3,
T13).

The user then decided DEC-5: EdgeZero keeps an integration branch for the
unreleased work, and Trusted Server main pins its revisions instead of waiting
for a release. AX-7 allows those revisions, EZI-6 calls R1 to R4 integration
points, and A1 no longer waits on a decision for its pin.

The user then kept celld in the MVP (DEC-17), named ID5 and LiveRamp as the
mirrored providers (DEC-10), which makes DEC-9 a launch need, and required
#1535's Sourcepoint consent sync. ID-9's route now also takes later consent
changes, so #1535's separate per-adapter `/_ts/consent` route folds into it
(T19, T20).

The user then reaffirmed DEC-3 for Axum: the record uses EdgeZero's pluggable
`KvStore` adapters. DEC-6 now covers only the base, restacking the RC units on
#1506, and DEC-9 waits on a LiveRamp test setup.

The user then made the DynamoDB and celld adapters available to every adapter,
with native stores only on their own platform: EZI-2b builds them over
EdgeZero's outbound HTTP, EZI-2c and EZI-2s run them on Cloudflare and Spin,
and DEC-8 now picks each of those platforms' default store.

The user then decided DEC-6. Rechecking the restack against DEC-3 and DEC-16
showed that #1536 and #1537 are mostly Axum-only stores and wiring, so A2 is a
new pull request on T21 and T6 that takes their tests, and that the image unit
belongs on #1543, with which it shares `.dockerignore`.

The user then decided DEC-18: ID-7 relies on a trusted JA4 where one exists and
otherwise does not block, and JA4 is an EdgeZero abstraction. Axum's JA4
therefore needs the trusted proxy header that IABTechLab/edgezero#469's draft
defers to its section 13.1, which the plan asks to ship in R2.

The user then excluded attestation and packaging (DEC-19): AX-5 keeps only the
source-built production image, #1449 and #1543 leave the plan, and the image
and Terraform units restack on #1531 instead of #1543.

### Round 4, 2026-11-12

Reviews 5881124556 and 5881450878 at `c4417b7f8` reviewed those decisions and
opened 66 threads; four of the second duplicate the first (the LiveRamp gate,
Fastly's limiter under T21, withdrawal ordering and the EC route's JSON). Three
were blocking: LiveRamp had no MVP ticket (T22 now checks it, gated by DEC-9),
the record contract asked DynamoDB for strong listing across partitions (EZI-2a
now lists strongly within a partition, and AX-4 partitions by listing prefix),
and the EC route's JSON exposed every EID (it now carries only the mirror's
view). EZI-2b now covers Axum only, with the portable providers in EZI-2p after
the MVP, and R2 splits so providers no longer wait on JA4 (R2b). The revision
after it addresses every open thread, including thread 37; each thread holds its
disposition.

### Round 5, 2026-11-13

Review 5884927046 at `8e564f24c` accepted and resolved 65 of the 67 round-4
threads, 101 in all, and opened nothing new. Threads 40 and 58 stayed open on
one issue: sending only the latest waiting consent could drop a withdrawal made
between a grant in flight and a later regrant. ID-9 and T20 now keep a waiting
withdrawal as a barrier that later changes wait behind, and ID-9's Accept adds
the grant, withdrawal and regrant case. After it, #1516 merged on main and #1540
and #1541 moved, so Part A, Part C, AX-6 and DEC-6 now record their new state.

### Round 6, 2026-11-13

Review 5885768720 at `de7b2268c`, a merge of main onto `3bbd297ed`, accepted
and resolved threads 40 and 58, so all 103 were resolved, found nothing new
and gave an APPROVE verdict. `403a62a5f` then recorded #1516's merge and the
moved #1540 and #1541, which moved the head past that verdict.

### Round 7, 2026-11-13

Review 5885982220 at `403a62a5f` kept all 103 resolutions and opened one
should-fix, thread 104: at its new head #1540's example inputs already select
CloudFront geo, so AX-3's State and Part C's "turn geo on" were stale. Both
now describe that head, and Part C asks #1540 to bind geo through EdgeZero's
manifest (EZI-4a) instead of `TS_NATIVE_GEO_PROFILE_TOML`.

### Round 8, 2026-11-13

Review 5886170878 at `c7dc9de77` kept all 104 resolutions, found nothing new
and gave an APPROVE verdict. After it, `10c5e436d` put #1567 in #1246's place
under #1558, because #1567 is the story the provider stack delivers.

### Plan run, 2026-11-13

At the user's request the plan's Tasks 1 to 8 ran from `c7dc9de77` before
this PR merged. They moved 26 issues, created 51 (IABTechLab/edgezero#472 to
IABTechLab/edgezero#493 and #1573 to #1601) and linked 117 blocked-by pairs;
comment 6845859429 on #1559 records each one.

### State refresh, 2026-11-15

At the user's request, this revision records the state since the run. Both
repositories now keep an integration branch named `rc/identity`, so
[Integration branches](#integration-branches) lists what each carries and
which included heads have moved since. The user ruled out tags, so AX-7, EZI-6
and DEC-5 describe integration points as commits pinned by SHA. DEC-20 records
Trusted Server's own branch. ID-7's State records that
IABTechLab/edgezero#469 now reads Axum's JA4 from a trusted proxy header, and
EZI-2b's celld work moved from closed IABTechLab/edgezero#463 to
IABTechLab/edgezero#422. The plan's Part A gains a State section, and its
counts include the issues filed or moved after the run.

### Chain and resync, 2026-11-17

At the user's request both integration branches now carry every in-review
issue's non-draft pull request, with each conflict fixed in the pull request
that owns it. DEC-20 records that rule, and DEC-21 the merge order the user
chose for it. [Integration branches](#integration-branches) lists the new
heads and the provider stack's move onto EdgeZero's outbound client and #1526's
async store.

### Hashed email, 2026-11-25

At the user's request this revision records the hashed-email intake #1488 now
carries. The user decided DEC-9: LiveRamp drops the Custom ID for the
publisher's hashed email, which ID5 also takes (ID-10), so the MVP waits on no
open decision and T22 no longer waits on DEC-9. ID-4 adds the status call to
the provider deadline; ID-6 records that the status call comes before the
per-provider limit; ID-9 notes that a reader who signs in mid-page gets those
IDs on the next navigation or route call; and SH-5 has the shared app fill the
`Referer` and `Accept-Language` signals ID5 sends. T11's check needs a
production ID5 partner number: ID5's test partner 173 answers 204 to every
fetch, including the example in ID5's own documentation.

### Approval reviews, 2026-12-30

Three approvals between 2026-12-08 and 2026-12-10 left 12 comments. This
revision answers them:

- The documents are now a dated record. Where things stand and the plan's State
  carry a snapshot notice, and After the snapshot lists what changed on main.
- ID-9 sends the GPP string with its applicable sections, separates an explicit
  EC withdrawal from losing Purpose 4 alone, returns an error when the tombstone
  write fails, and claims ordering but not delivery after the tab closes. Its
  State says why `/_ts/consent` stays a separate route.
- ID-10 says when the status call is skipped and when an unrelated cookie can
  still cause one.
- WB-1 limits issuing and refreshing, not expiry, to document and EC route
  responses. WB-3 follows Prebid's `storage.expires`.
- DEC-7 keeps SharedID creation as decided and moves retention to Open. DEC-20
  records that the branch landed as one squash.
- IABTechLab/edgezero#502 is credited with Cloudflare's country and region
  (EZI-4c), and the celld store is attributed to IABTechLab/edgezero#422.
- The plan states DEC-21's rows as the exception to wave order and corrects
  their blockers.
