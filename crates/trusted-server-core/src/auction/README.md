# Auction orchestration

The auction module compiles operator configuration into one immutable plan,
routes browser demand to providers, sends provider requests concurrently as
one EdgeZero request batch, and returns normalized OpenRTB bids.

The maintained operator guide is
[`docs/guide/auction-orchestration.md`](../../../../docs/guide/auction-orchestration.md).
This file describes the code layout and runtime flow for contributors.

## Runtime flow

```mermaid
flowchart TB
    A[Adapter app.rs routes POST /auction] --> B[endpoints::handle_auction]
    B --> C[endpoints::convert_tsjs_to_auction_request]
    C --> D[routing::route_auction]
    D --> E[provider::GenericOpenRtbProvider builds requests]
    E --> F[orchestrator::AuctionOrchestrator dispatches providers]
    F --> G[Provider responses are normalized]
    G --> H{Mediator configured?}
    H -->|Yes| I[Mediator selects bids]
    H -->|No| J[Orchestrator ranks bids locally]
    I --> K[formats::convert_to_openrtb_response]
    J --> K
    K --> L[HTTP 200 OpenRTB response]
```

Each adapter owns transport routing in its `app.rs`. Core request handling stays
in `auction::endpoints`, so no provider or profile depends on Fastly types.

`handle_auction` performs these steps:

1. Answer the turned-off `404` while the auction is off, before any other work.
2. Enforce the body limit and parse the Trusted Server ad-unit request.
3. Apply the consent gate before provider work.
4. Consume the request's existing EC and consent context. The endpoint does not
   generate an EC ID.
5. Convert the request with `convert_tsjs_to_auction_request`.
6. Route slots and bidder params through the compiled `AuctionPlan`.
7. Run the plan-backed orchestrator and optional mediator.
8. Build the OpenRTB response with `convert_to_openrtb_response`.

## Configuration boundary

`auction::compile_auction_plan` is the single settings-to-plan boundary used by
startup and operator validation. It validates:

- provider IDs, protocols, profiles, endpoints, timeouts, and routing modes;
- bidder-to-provider ownership;
- profile-specific configuration;
- mediator and request-signing references;
- bounded configuration values.

The Fastly state builder then calls `plan::validate_fastly_backend_bound`,
which rejects an enabled plan that could need more than 160 Fastly backend
configurations. Fastly and Cloudflare present client certificates. Axum and
Spin call `plan::reject_auction_mtls` at startup for any provider that sets
`mtls = true`, even when the auction is disabled. The CLI applies the same
restriction to those targets during config push and diff.

A plan-backed orchestrator contains generic OpenRTB providers compiled from the
plan. The `cfg(test)` `AuctionProvider` impls on the concrete Prebid and APS
providers remain test-only parity code. They are not extension APIs.

## Routing

`routing::route_auction` normalizes the browser `trustedServer` envelope and
produces one `ProviderAuctionInput` per provider.

- `explicit` sends a slot only when it has bidder demand assigned to that
  provider, or trusted stored-request demand where the profile supports it.
- `all_eligible` sends every compatible banner slot without copying another
  provider's bidder params.
- `prebid-server` requires `explicit`. PBS rejects impressions that have neither
  bidder demand nor a stored-request reference.
- APS normally uses `all_eligible` because APS participates across eligible
  inventory without browser bidder params.

Each `[auction.bidders.<bidder-id>]` route has one provider owner. Unlisted page
bidders remain browser demand.

## Provider execution

`provider::GenericOpenRtbProvider` owns the shared transport path for the
`standard`, `prebid-server`, and `aps` profiles. Profiles receive routed and
privacy-approved facts, not the raw inbound request.

The orchestrator builds and signs every routed provider's request, then sends
them together with `HttpClient::start_batch_until`, whose cutoff is the auction
deadline. Batch results are positional, so each result maps back to its
provider. A bid that has not arrived by the cutoff becomes a provider timeout,
and dropping the batch cancels the requests still in flight. Provider launch,
transport, HTTP, parse, and admission failures are provider-local when another
provider can continue.

When no mediator is configured, the orchestrator selects the highest decoded
CPM per slot and applies floors locally. When a mediator is configured, it sends
normalized provider responses to the separately registered mediator and falls
back to local ranking when mediation cannot run.

## Response admission

Providers normalize successful upstream bids into `auction::types::Bid`.
Admission checks keep malformed or unrequested bids out of ranking. Aggregate
metadata reports bounded rejection counts without retaining raw upstream bid
payloads.

Notification suppression runs after normalization and matches exact returned
OpenRTB seats. Provider response identity uses the configured provider ID, such
as `pbs-main`.

## Creative delivery

`formats::convert_to_openrtb_response` assembles the direct `POST /auction`
response.

- `sanitize_creatives = true` strips executable markup. It is opt-in.
- `rewrite_creatives = true` rewrites eligible asset URLs through absolute first-party
  routes on `publisher.public_origin`. It is enabled by default.
- `rewrite_clicks` wraps creative links in `/first-party/click`. Unset, it
  follows `rewrite_creatives`. When either is on, a bidder `<base>` loses its
  `href` (a `target` is kept) and `POST /auction` creatives get the TSJS
  runtime.
- The publisher inline delivery path retains its request-origin override for
  absolute first-party URLs without injecting the direct endpoint's creative
  runtime.
- Creatives over the configured hard cap are rejected.

Existing root-relative signed inputs remain accepted. See
[`public_origin` under Publisher configuration](../../../../docs/guide/configuration.md#publisher-configuration)
for the default authority, EC cookie scope, and coordinated upgrade/rollback warning.

## Example plan

```toml
[auction]
enabled = true
timeout_ms = 2000

[auction.providers.pbs-main]
protocol = "openrtb-2.6"
profile = "prebid-server"
endpoint = "https://prebid.example.com/openrtb2/auction"
timeout_ms = 900
routing = "explicit"

[auction.providers.pbs-main.profile_config]
debug = false
test_mode = false
consent_forwarding = "both"

[auction.providers.pbs-main.notifications]
suppress_all = false
suppress_seats = ["example-seat"]

[auction.bidders.example-server]
provider = "pbs-main"

[auction.providers.aps-main]
protocol = "openrtb-2.6"
profile = "aps"
endpoint = "https://aps.example.com/e/pb/bid"
routing = "all_eligible"
profile_config = { account_id = "example-account" }
```

Provider endpoints must be absolute HTTPS URLs. Plain HTTP is accepted only
for `127.0.0.1` and `[::1]`, which local test bidders use, or when the provider
sets `allow_insecure_http` for an approved demo or test endpoint. Replace all example
values before enabling an auction.

## Code map

- `mod.rs` compiles plans and builds the shared orchestrator.
- `endpoints.rs` handles `POST /auction` and converts the browser request.
- `plan.rs` owns plan validation, the Fastly backend bound and the mTLS refusal
  for the other adapters.
- `profile.rs` owns typed OpenRTB profile configuration.
- `routing.rs` assigns slots and bidder params to providers.
- `openrtb.rs` builds shared requests and parses standard responses.
- `provider.rs` runs plan-backed provider requests and profile-specific parsing.
- `orchestrator.rs` owns fan-out, deadlines, mediation, and local ranking.
- `formats.rs` builds direct endpoint responses and processes creatives.
- `types.rs` contains normalized auction request, response, slot, and bid types.

## Testing

Use `compile_auction_plan` in tests, then construct the orchestrator and
integration registry from the same `Arc<AuctionPlan>`. Profile tests should
cover typed configuration, exact request output, response admission, routing,
provider-local failures, and the Fastly backend bound. Send bidder requests
through the scripted client in `test_support::scripted_client`, which records
each request and answers from a script.

Run target-matched aliases rather than bare workspace tests:

```bash
cargo test-fastly
cargo test-axum
cargo test-cloudflare
cargo test-spin
```
