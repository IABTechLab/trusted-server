# Auction Orchestration

Learn how Trusted Server coordinates multiple demand sources in parallel to maximize revenue and minimize latency.

## Overview

The auction orchestrator is the core system that manages server-side ad auctions. It launches bid requests to multiple demand providers simultaneously, collects responses, and selects winners.

Key capabilities:

- **Parallel execution** — Bid requests to all providers leave together as one EdgeZero request batch on every adapter
- **Strategy-based winner selection** — Automatic strategy detection based on configuration
- **Mediator support** — Optional external mediator for final winner selection and unified floor pricing
- **Provider abstraction** — Pluggable provider interface for adding new demand sources
- **Creative processing** — Winning creatives are rewritten to first-party proxy URLs by default, with opt-in sanitization

## System Flow (Prebid + APS)

The following diagram shows the full auction flow when both Prebid and APS providers are configured with a mediator:

```mermaid
%%{init: {
  "theme": "base",
  "themeVariables": {
    "background": "#ffffff",
    "primaryColor": "#dbeafe",
    "primaryTextColor": "#1e3a8a",
    "primaryBorderColor": "#2563eb",
    "lineColor": "#334155",
    "secondaryColor": "#fef3c7",
    "tertiaryColor": "#d1fae5",
    "actorBkg": "#eff6ff",
    "actorBorderColor": "#3b82f6",
    "actorTextColor": "#1e40af",
    "actorLineColor": "#64748b",
    "signalColor": "#1e293b",
    "signalTextColor": "#0f172a",
    "labelBoxBkgColor": "#f1f5f9",
    "labelBoxBorderColor": "#cbd5e1",
    "labelTextColor": "#1e293b",
    "loopTextColor": "#1e293b",
    "noteBkgColor": "#fef3c7",
    "noteBorderColor": "#d97706",
    "noteTextColor": "#78350f",
    "activationBorderColor": "#059669",
    "activationBkgColor": "#d1fae5",
    "sequenceNumberColor": "#0f172a"
  },
  "themeCSS": ".sequenceNumber{font-size:26px!important;font-weight:900!important;fill:#ffffff!important;paint-order:stroke fill;stroke:#1e293b;stroke-width:1px;} .sequenceNumber circle{r:32px!important;stroke-width:3px!important;stroke:#1e293b!important;fill:#2563eb!important;} .mermaid svg{background:#ffffff!important;border-radius:8px;box-shadow:0 2px 4px rgba(0,0,0,0.06);} .actor{font-weight:600!important;} .messageText{font-weight:600!important;font-size:16px!important;} .activation0{stroke-width:3px!important;} .messageLine0,.messageLine1{stroke-width:3px!important;} .messageText tspan{font-size:16px!important;} path.messageLine0,path.messageLine1{stroke-width:3px!important;} marker#arrowhead path,marker#crosshead path{stroke-width:2px!important;}"
}}%%
sequenceDiagram
  autonumber

  participant Client as Browser/TSJS
  participant TS as Trusted Server
  participant Orch as Orchestrator
  participant APS as APS Provider
  participant Prebid as Prebid Provider
  participant Med as AdServer Mediator
  participant Mock as Mocktioneer

  %% === Auction Request Initiation ===
  rect rgb(243,244,246)
    Note over Client,Mock: Auction Request Initiation
    activate Client
    activate TS
    Client->>TS: POST /auction<br/>AdRequest with adUnits[]
    Note right of Client: { "adUnits": [{ "code": "header-banner",<br/>  "mediaTypes": { "banner": { "sizes": [[728,90]] } } }] }

    TS->>TS: Parse AdRequest<br/>Transform to AuctionRequest<br/>Generate user IDs<br/>Build context
    deactivate Client
    deactivate TS
  end

  %% === Orchestrator Strategy Detection ===
  rect rgb(239,246,255)
    Note over Client,Mock: Auction Strategy Detection
    activate TS
    activate Orch
    TS->>Orch: orchestrator.run_auction()
    Orch->>Orch: Detect strategy<br/>mediator? parallel_mediation : parallel_only
    deactivate TS

    Note over Orch: Strategy determined by config:<br/>[auction]<br/>mediator = "adserver_mock" → parallel_mediation<br/>No mediator → parallel_only
  end

  %% === Parallel Provider Execution ===
  rect rgb(243,232,255)
    Note over Client,Mock: Parallel Provider Execution
    activate APS
    activate Prebid
    activate Mock

    par Parallel Provider Calls
      Orch->>APS: POST /e/pb/bid<br/>APS OpenRTB
      Note right of Orch: { "id": "request",<br/>  "imp": [{ "id": "header-banner",<br/>    "banner": { "w": 728, "h": 90 } }],<br/>  "ext": { "account": "example-account" } }

      APS->>Mock: APS OpenRTB request
      Mock-->>APS: OpenRTB bid response<br/>(decoded price and renderer URL)
      Note right of Mock: { "seatbid": [{ "bid": [{<br/>  "impid": "header-banner", "price": 2.50,<br/>  "ext": { "creativeurl": "https://creative.example/render",<br/>    "tagtype": "iframe" } }] }] }

      APS-->>Orch: AuctionResponse<br/>(decoded price and typed renderer)
    and
      Orch->>Prebid: POST /openrtb2/auction<br/>OpenRTB 2.x format
      Note right of Orch: { "id": "request",<br/>  "imp": [{ "id": "header-banner",<br/>    "banner": { "w": 728, "h": 90 } }] }

      Prebid->>Mock: OpenRTB request
      Mock-->>Prebid: OpenRTB response<br/>(decoded price with creative)
      Note right of Mock: { "seatbid": [{ "seat": "prebid",<br/>  "bid": [{ "price": 2.00, "adm": "<html>..." }] }] }

      Prebid-->>Orch: AuctionResponse<br/>(Prebid bids)
    end

    Note over Orch: Collected decoded-price bids<br/>APS: typed renderer, no adm<br/>Prebid: sanitized creative or cache source
    deactivate Mock
    deactivate APS
    deactivate Prebid
  end

  %% === Winner Selection Strategy ===
  alt Mediator Configured (parallel_mediation)
    rect rgb(236,253,245)
      Note over Client,Mock: Mediation Flow
      activate Med
      Orch->>Med: POST /adserver/mediate<br/>Decoded-price bids for final selection
      Note right of Orch: APS price: 2.50<br/>Prebid price: 2.00

      Med->>Med: Apply mediation policy and floors<br/>Select highest CPM per slot
      Med-->>Orch: OpenRTB response with winners
      Note right of Med: APS renderer state is restored from<br/>the reduced source bid after mediation
      deactivate Med
    end
  else No Mediator (parallel_only)
    rect rgb(253,243,235)
      Note over Client,Mock: Direct Winner Selection
      Orch->>Orch: Compare decoded prices<br/>Apply slot floor<br/>Select highest CPM
      Note right of Orch: Winner: APS at $2.50 vs Prebid at $2.00
    end
  end

  %% === Response Assembly ===
  rect rgb(243,244,246)
    Note over Client,Mock: Response Assembly
    activate TS
    activate Client
    Orch->>Orch: Transform to OpenRTB response<br/>Preserve typed render source<br/>Optionally sanitize creative HTML<br/>Optionally rewrite creative URLs<br/>Add orchestrator metadata

    Orch-->>TS: OpenRTB BidResponse
    Note right of Orch: APS winner carries ext.trusted_server.renderer<br/>with no adm; ordinary winners retain sanitized adm/cache data

    TS-->>Client: 200 OpenRTB response<br/>with winning render capability
    deactivate Orch
    deactivate TS
  end

  %% === Creative Rendering ===
  rect rgb(239,246,255)
    Note over Client,Mock: Creative Rendering
    alt APS winner
      Client->>Client: Validate renderer descriptor<br/>Create opaque sandbox iframe<br/>Load /integrations/aps/renderer
      Note right of Client: Fragment-bound nonce and one-time acknowledgement<br/>No allow-same-origin on the outer frame
    else Ordinary creative
      Client->>Client: Inject winning creative<br/>Render iframe<br/>Load creative resources
      Note right of Client: Default: absolute first-party proxy/click URLs<br/>rewrite_creatives=false: asset URLs direct; links wrapped only if rewrite_clicks=true
    end
    deactivate Client
  end
```

## Architecture

### Request Flow

The auction system processes requests through a pipeline of transformations:

```
POST /auction (AdRequest in Prebid.js format)
  │
  ├─ Parse body → AdRequest { adUnits[] }
  ├─ Generate EC + fresh user IDs
  ├─ Convert adUnits → AdSlots with formats and bidder params
  ├─ Extract device info (User-Agent, geo)
  │
  ▼
AuctionOrchestrator.run_auction()
  │
  ├─ Detect strategy (parallel_only or parallel_mediation)
  ├─ Send all bidder requests as one EdgeZero batch
  ├─ Collect responses as they complete
  │
  ├─[parallel_only]─── Select highest decoded CPM per slot
  └─[parallel_mediation]─── Forward decoded-price bids to mediator for final selection
  │
  ▼
Convert OrchestrationResult → OpenRTB 2.x Response
  │
  ├─[sanitize_creatives=true] Strip executable markup
  ├─[rewrite_creatives or rewrite_clicks] Rewrite assets and/or links, inject creative TSJS
  ├─ Add ext.orchestrator metadata
  └─ Set consent and optional EID response headers
```

### Key Components

The orchestrator is composed of several modules:

| Module            | Path                                      | Purpose                                      |
| ----------------- | ----------------------------------------- | -------------------------------------------- |
| `orchestrator.rs` | `crates/trusted-server-core/src/auction/` | Parallel execution and bid selection         |
| `plan.rs`         | `crates/trusted-server-core/src/auction/` | Provider-plan compilation and validation     |
| `profile.rs`      | `crates/trusted-server-core/src/auction/` | Typed OpenRTB profile policies               |
| `routing.rs`      | `crates/trusted-server-core/src/auction/` | Bidder ownership and provider routing        |
| `openrtb.rs`      | `crates/trusted-server-core/src/auction/` | Shared OpenRTB request and response handling |
| `provider.rs`     | `crates/trusted-server-core/src/auction/` | `AuctionProvider` trait and planned provider |
| `telemetry.rs`    | `crates/trusted-server-core/src/auction/` | Auction event construction                   |
| `types.rs`        | `crates/trusted-server-core/src/auction/` | Auction request, response, and bid types     |
| `formats.rs`      | `crates/trusted-server-core/src/auction/` | TSJS and OpenRTB format conversions          |
| `endpoints.rs`    | `crates/trusted-server-core/src/auction/` | HTTP handler for `POST /auction`             |
| `config.rs`       | `crates/trusted-server-core/src/auction/` | Auction configuration types                  |

### Configuration-first plan

At startup, Trusted Server compiles `[auction.providers]` and
`[auction.bidders]` through one registry into an immutable `AuctionPlan`.
Provider IDs, endpoints, profile defaults, routes, static extensions, and
notification policy are resolved once. The same `Arc<AuctionPlan>` is shared by
the orchestrator and integration registry; request handling does not reinterpret
raw provider configuration.

The first version registers three OpenRTB 2.6 profiles in Rust:

- `standard` for the common banner subset and bounded static extensions;
- `prebid-server` for PBS request, response, cache, override, and diagnostics
  behavior; and
- `aps` for APS account/SDK fields, response eligibility, and renderer output.

Each configured provider is an instance of the generic planned OpenRTB path.
Multiple instances may select the same profile or endpoint and remain distinct
through their provider IDs. The existing `adserver_mock` mediator stays in a
separate static integration path selected by `[auction].mediator`.

## Auction Strategies

The orchestrator automatically selects a strategy based on whether a `mediator` is configured.

### Parallel Only

When no mediator is set, the orchestrator runs all providers in parallel and selects winners by comparing decoded prices directly. This is the simplest strategy.

```toml
[auction]
enabled = true
timeout_ms = 2000

[auction.providers.pbs-main]
protocol = "openrtb-2.6"
profile = "prebid-server"
endpoint = "https://prebid.example.com/openrtb2/auction"
routing = "explicit"

[auction.providers.aps-main]
protocol = "openrtb-2.6"
profile = "aps"
endpoint = "https://aps.example.com/e/pb/bid"
routing = "all_eligible"
profile_config = { account_id = "example-aps-account" }

[auction.bidders.example-server]
provider = "pbs-main"

# No mediator — direct price comparison
```

**How winner selection works:**

1. Collect bids from all providers.
2. Group bids by slot ID.
3. Skip bids without a decoded numeric price.
4. Select the highest CPM for each slot.
5. Apply floor prices and drop winners below the slot's floor.

APS OpenRTB supplies decoded prices, so eligible APS bids participate directly without requiring a mediator.

### Parallel Mediation

When a `mediator` is configured, provider responses are forwarded to the mediator service for final winner selection and unified floor pricing.

```toml
[auction]
enabled = true
timeout_ms = 2000
mediator = "adserver_mock"  # Enables mediation

[auction.providers.pbs-main]
protocol = "openrtb-2.6"
profile = "prebid-server"
endpoint = "https://prebid.example.com/openrtb2/auction"
routing = "explicit"

[auction.providers.aps-main]
protocol = "openrtb-2.6"
profile = "aps"
endpoint = "https://aps.example.com/e/pb/bid"
routing = "all_eligible"
profile_config = { account_id = "example-aps-account" }

[auction.bidders.example-server]
provider = "pbs-main"

[integrations.adserver_mock]
enabled = true
endpoint = "https://mediator.example.com/mediate"
timeout_ms = 500
```

**How mediation works:**

1. Run all providers in parallel (same as parallel_only).
2. Collect all responses.
3. Forward bids with decoded numeric prices to the mediator.
4. Let the mediator apply policy and choose a winner.
5. Restore render/accounting state from the selected source bid.
6. Filter any mediator winner without a decoded price.

Mediation is optional for APS. APS reduces to one candidate per impression before mediation so the selected renderer can be restored without same-slot ambiguity.

## Providers

### Provider Interface

Demand sources implement the async, platform-neutral
[`AuctionProvider`](https://github.com/IABTechLab/trusted-server/blob/main/crates/trusted-server-core/src/auction/provider.rs).
The trait receives an `AuctionRequest` and `AuctionContext` and returns a
`ProviderRequestOutcome`: `Ready` with an unsent EdgeZero `OutboundRequest`, or
an immediate response that needs no upstream call. It parses the
`OutboundResponse` into an `AuctionResponse`, and also supplies media-type
support, its timeout, and enablement. Providers that need request-local
response state use the context-aware parsing hooks instead of storing mutable
state on the shared provider instance.

The orchestrator builds and signs every bidder request before it sends any, then
sends them together as one batch, so providers run concurrently without
depending on a Fastly-specific API.

### Prebid Provider

Transforms auction requests into OpenRTB 2.x format and sends them to a Prebid Server instance.

**Request transformation:**

- `AdSlot` → `Imp` with `Banner { format: [Format { w, h }] }`
- Bidder params from slot config → `ext.prebid.bidder` map
- EC and fresh user IDs injected into `User` object
- Device info, geo data, and GPC signals included
- Optional Ed25519 request signing (see [Request Signing](/guide/request-signing))

**Response parsing:**

- Bids include decoded `price` as a decimal CPM.
- Missing bid dimensions inherit the routed impression size only when that
  impression has one banner format. Ambiguous or mismatched dimensions are
  rejected.
- Creative HTML comes from the `adm` field.
- Winning creative URLs are rewritten to first-party proxy format by default
  when the `/auction` response is assembled.
- Per-bidder timing (`responsetimemillis`), errors, and warnings are attached as
  response metadata.
- `response_admission` reports bounded rejected-bid and reason counts without
  retaining raw bid payloads.
- When `debug` is enabled, PBS debug payload and per-bid status (`bidstatus`) are
  also included.

```toml
[auction.providers.pbs-main]
protocol = "openrtb-2.6"
profile = "prebid-server"
endpoint = "https://prebid.example.com/openrtb2/auction"
routing = "explicit"

[auction.providers.pbs-main.profile_config]
debug = false

[auction.bidders.example-server]
provider = "pbs-main"
```

### APS Provider

Builds an independent banner OpenRTB request for Amazon Publisher Services.

**Request transformation:**

- banner `AdSlot` formats become secure OpenRTB impressions;
- `ext.account` uses canonical `account_id`;
- `ext.sdk` identifies the compatible Prebid contract; and
- existing page, device, consent, identity, and geo privacy gates are preserved.

**Response parsing:**

- decoded USD prices compete directly with other providers;
- positive compatible dimensions and an HTTPS `creativeurl` are required;
- script creatives are rejected before winner selection unless explicitly enabled;
- one candidate per impression is retained deterministically; and
- a minimized typed renderer is preserved instead of creative markup or APS notifications.

```toml
[auction.providers.aps-main]
protocol = "openrtb-2.6"
profile = "aps"
endpoint = "https://aps.example.com/e/pb/bid"
routing = "all_eligible"

[auction.providers.aps-main.profile_config]
account_id = "example-aps-account"
debug = false
allow_script_creatives = false
```

See [APS OpenRTB Integration](/guide/integrations/aps) for rollout and rendering requirements.

### AdServer Mock Mediator

An external mediation service that receives decoded-price bidder responses and performs final winner selection. APS prices are already decoded at the provider boundary.

**Mediation request format:**

```json
{
  "id": "auction-123",
  "imp": [
    { "id": "header-banner", "banner": { "format": [{ "w": 728, "h": 90 }] } }
  ],
  "ext": {
    "bidder_responses": [
      {
        "bidder": "aps",
        "bids": [{ "imp_id": "header-banner", "price": 2.5, "adm": null }]
      },
      {
        "bidder": "prebid",
        "bids": [
          { "imp_id": "header-banner", "price": 2.0, "adm": "<html>..." }
        ]
      }
    ],
    "config": { "price_floor": 0.5 }
  }
}
```

**Mediation response:** Standard OpenRTB with decoded prices and selected winners.

```toml
[integrations.adserver_mock]
enabled = true
endpoint = "https://your-mediator.example.com/adserver/mediate"
timeout_ms = 500
price_floor = 0.50
```

## Data Structures

### AuctionRequest

The internal representation of an auction, converted from the incoming `AdRequest`:

```rust
pub struct AuctionRequest {
    pub id: String,                                    // UUID
    pub slots: Vec<AdSlot>,                            // Ad placements
    pub publisher: PublisherInfo,                       // Domain, page URL
    pub user: UserInfo,                                // EC ID, fresh ID, consent
    pub device: Option<DeviceInfo>,                    // UA, IP, geo
    pub site: Option<SiteInfo>,                        // Domain, page
    pub context: HashMap<String, serde_json::Value>,   // Additional metadata
}
```

### AdSlot

Represents a single ad placement on the page:

```rust
pub struct AdSlot {
    pub id: String,
    pub formats: Vec<AdFormat>,                         // Supported sizes
    pub floor_price: Option<f64>,                       // Minimum CPM
    pub targeting: HashMap<String, serde_json::Value>,  // Key-value targeting
    pub bidders: HashMap<String, serde_json::Value>,    // Per-bidder params
}
```

### Bid

The unified bid format used across all providers:

```rust
pub struct Bid {
    pub slot_id: String,
    pub price: Option<f64>,           // Missing prices fail closed
    pub currency: String,
    pub creative: Option<String>,     // APS uses renderer instead of markup
    pub adomain: Option<Vec<String>>,
    pub bidder: String,
    pub width: u32,
    pub height: u32,
    pub nurl: Option<String>,         // Win notification URL
    pub burl: Option<String>,         // Billing URL
    pub renderer: Option<BidRenderer>,
    pub metadata: HashMap<String, serde_json::Value>,
}
```

The `price` field remains optional so missing-price bids fail closed. APS supplies a decoded price and a typed renderer instead of creative HTML; the renderer is retained through direct winner selection and mediation.

### OrchestrationResult

The complete result of an auction:

```rust
pub struct OrchestrationResult {
    pub provider_responses: Vec<AuctionResponse>,       // All provider results
    pub mediator_response: Option<AuctionResponse>,     // Mediator result (if used)
    pub winning_bids: HashMap<String, Bid>,             // Slot ID → winning bid
    pub total_time_ms: u64,
    pub metadata: HashMap<String, serde_json::Value>,
}
```

## Input and Output Formats

### Request Format (TSJS / Prebid.js)

The `POST /auction` endpoint accepts a Prebid.js-compatible `AdRequest`:

```json
{
  "adUnits": [
    {
      "code": "header-banner",
      "mediaTypes": {
        "banner": {
          "sizes": [
            [728, 90],
            [970, 250]
          ]
        }
      },
      "bids": [
        {
          "bidder": "appnexus",
          "params": { "placementId": 12345 }
        }
      ]
    }
  ]
}
```

### Response Format (OpenRTB 2.x)

Auction results are returned in standard OpenRTB format with an `ext.orchestrator` metadata block:

```json
{
  "id": "auction-abc123",
  "seatbid": [
    {
      "seat": "prebid",
      "bid": [
        {
          "id": "bid-1",
          "impid": "header-banner",
          "price": 2.5,
          "adm": "<iframe src=\"https://ads.publisher.example/first-party/proxy?tsurl=...&tstoken=sig\">...</iframe>",
          "w": 728,
          "h": 90
        }
      ]
    }
  ],
  "ext": {
    "orchestrator": {
      "strategy": "parallel_mediation",
      "providers": 2,
      "total_bids": 3,
      "time_ms": 145
    }
  }
}
```

APS renderer winners use the same OpenRTB response with a typed renderer extension instead of `adm`:

```json
{
  "id": "auction-abc123",
  "seatbid": [
    {
      "seat": "aps",
      "bid": [
        {
          "id": "upstream-aps-bid-id",
          "impid": "header-banner",
          "price": 2.5,
          "w": 728,
          "h": 90,
          "ext": {
            "trusted_server": {
              "renderer": {
                "type": "aps",
                "version": 1,
                "accountId": "example-account",
                "bidId": "upstream-aps-bid-id",
                "tagType": "iframe",
                "creativeUrl": "https://creative.example/render",
                "aaxResponse": "fictional-base64-envelope",
                "width": 728,
                "height": 90
              }
            }
          }
        }
      ]
    }
  ]
}
```

For these bids, `id` preserves APS's upstream bid ID, `crid` is present only when APS supplies one, and `adm` is absent. TSJS understands this contract; other `/auction` consumers must render `ext.trusted_server.renderer` explicitly.

EC identity is maintained with the `ts-ec` cookie; auction responses do not emit EC ID headers.

## Creative Processing

Winning creatives returned by `POST /auction` pass through two independent
transforms. `sanitize_creatives` (opt-in, default `false`) strips executable
markup with its inner content. `rewrite_creatives` (default `true`) converts
eligible external asset and inline CSS `url(...)` URLs to signed
`/first-party/proxy` paths. `rewrite_clicks` (unset by default, following
`rewrite_creatives`) wraps `<a href>`/`<area href>` in `/first-party/click` and
adds `data-tsclick`; see
[Creative Processing](/guide/creative-processing#assets-and-clicks). When
either is on, the pass drops a bidder `<base>` URL (keeping its `target`) and
injects the unified creative TSJS runtime exactly once, whether or not the
bidder supplied a `<body>` element. In every mode, a creative larger than the 1 MiB per-creative cap is rejected and its
`adm` is dropped.

```toml
[auction]
sanitize_creatives = false
rewrite_creatives = true
```

The table below assumes `rewrite_clicks` is unset, so links follow
`rewrite_creatives`. An explicit `rewrite_clicks` decides link wrapping and
click-guard attributes on its own; `rewrite_clicks = true` also drops a bidder
`<base>` URL and injects creative TSJS on `POST /auction` even when
`rewrite_creatives = false`. See
[Assets and clicks](/guide/creative-processing#assets-and-clicks).

| `sanitize_creatives` | `rewrite_creatives` | Winning-bid `adm` behavior                                                                                                              |
| -------------------- | ------------------- | --------------------------------------------------------------------------------------------------------------------------------------- |
| `false` (default)    | `false`             | Deliver the creative exactly as the bidder returned it (subject to the size cap).                                                       |
| `true`               | `false`             | Strip executable markup, then deliver without rewriting. Accepted asset and click URLs remain direct.                                   |
| `false`              | `true` (default)    | Rewrite eligible URLs, add click-guard attributes, and inject creative TSJS into the raw bidder markup. Executable markup is preserved. |
| `true`               | `true`              | Sanitize first, then rewrite eligible URLs, add click-guard attributes, and inject creative TSJS.                                       |

When sanitization is enabled, scripts, stylesheets, style blocks, forms, event
handlers, dangerous URL schemes, and other rejected content are removed together
with their inner content — which blanks script-based creatives. Disabling
both `rewrite_creatives` and `rewrite_clicks` removes the injected creative runtime and first-party proxy/click
mediation from the resulting `adm`, so the browser may contact third-party hosts
without mediation. Sanitizer-accepted hosts are not allowlisted or trusted
merely because their URLs remain in the output.

All three settings apply to winning-bid `adm` in both the shared `POST /auction`
response converter and the production publisher SSAT/page-bids path. The former
emits absolute first-party URLs on `publisher.public_origin` and injects
creative TSJS; the latter retains its request-origin override for its
foreign-origin renderer and does not inject that bundle. See
[public origin configuration](/guide/configuration#public_origin) for the default
authority, EC cookie scope, and coordinated upgrade/rollback warning.
HTML/CSS returned by `/first-party/proxy` is rewritten only while that
endpoint is on, which needs `rewrite_creatives = true`. It is still
independent of `[auction].enabled`, and an explicit `rewrite_clicks` still
changes its link wrapping. `[debug].inject_adm_for_testing` adds the diagnostic
`debug_bid` blob and enables a testing-only direct GAM replacement; it does not
control whether processed `adm` is delivered.

**Elements handled by the rewrite pass:**

| Element                          | Attributes                  | Target                                                      |
| -------------------------------- | --------------------------- | ----------------------------------------------------------- |
| `<img>`                          | `src`, `data-src`, `srcset` | `https://ads.publisher.example/first-party/proxy?tsurl=...` |
| `<script>`                       | `src`                       | `https://ads.publisher.example/first-party/proxy?tsurl=...` |
| `<link>`                         | `href`, `imagesrcset`       | `https://ads.publisher.example/first-party/proxy?tsurl=...` |
| `<iframe>`                       | `src`                       | `https://ads.publisher.example/first-party/proxy?tsurl=...` |
| `<video>`, `<audio>`, `<source>` | `src`                       | `https://ads.publisher.example/first-party/proxy?tsurl=...` |
| `<a>`, `<area>`                  | `href`                      | `https://ads.publisher.example/first-party/click?tsurl=...` |
| `<style>`, `[style]`             | `url()` references          | `https://ads.publisher.example/first-party/proxy?tsurl=...` |
| SVG `<image>`, `<use>`           | `href`, `xlink:href`        | `https://ads.publisher.example/first-party/proxy?tsurl=...` |

The rewrite pass leaves relative URLs and non-network schemes unchanged. When
`sanitize_creatives` is also enabled, sanitization runs first and strips
dangerous schemes, so only sanitizer-accepted values reach this pass; with
sanitization disabled, the rewriter operates on the raw bidder markup. Domains
in the `rewrite.exclude_domains` config list (supports wildcards like
`*.cdn.example.com`) are also skipped.

Each proxied URL includes a `tstoken` HMAC signature for tamper protection. See [Proxy Signing](/guide/proxy-signing) for details.

## Configuration

### Full example

```toml
[auction]
enabled = true
sanitize_creatives = false     # Opt-in; blanks script-based creatives when enabled
rewrite_creatives = true
# rewrite_clicks = true       # Unset follows rewrite_creatives
timeout_ms = 2000
mediator = "adserver_mock"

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

[auction.providers.aps-main]
protocol = "openrtb-2.6"
profile = "aps"
endpoint = "https://aps.example.com/e/pb/bid"
routing = "all_eligible"

[auction.providers.aps-main.profile_config]
account_id = "example-aps-account"
debug = false
allow_script_creatives = false

[auction.bidders.example-server]
provider = "pbs-main"

[integrations.prebid]
enabled = true
timeout_ms = 1000
debug = false
client_side_bidders = ["example-browser"]
external_bundle_url = "https://assets.example.com/prebid/trusted-prebid.js"

[proxy]
allowed_domains = ["assets.example.com"]

[integrations.adserver_mock]
enabled = true
endpoint = "https://mediator.example.com/mediate"
timeout_ms = 500
```

`[auction.providers]` is a map, not a provider-name list. Each provider ID owns
endpoint correlation and telemetry. `[auction.bidders]` maps each
client-visible bidder ID to one provider. The mediator remains a separately
registered integration selected by `[auction].mediator`.

Common provider fields and defaults:

| Field                 | Default         | Meaning                                                                            |
| --------------------- | --------------- | ---------------------------------------------------------------------------------- |
| `protocol`            | Required        | `openrtb-2.6`                                                                      |
| `profile`             | `standard`      | Typed OpenRTB behavior                                                             |
| `endpoint`            | Required        | Fixed absolute HTTPS endpoint; plain HTTP only with `allow_insecure_http`          |
| `allow_insecure_http` | `false`         | Per-provider plain HTTP opt-in for approved demo/test endpoints; see warning below |
| `mtls`                | `false`         | Present the active slot's client certificate; see [Provider mTLS](#provider-mtls)  |
| `timeout_ms`          | Profile default | PBS 1000 ms, APS 800 ms, standard inherits auction timeout                         |
| `routing`             | `explicit`      | `explicit`, or `all_eligible` for non-PBS profiles                                 |
| `profile_config`      | `{}`            | Profile-owned typed settings                                                       |
| `notifications`       | No suppression  | Common `nurl`/`burl` suppression by all bids or returned seats                     |

HTTPS remains the default. The existing plain-HTTP exception for literal
`127.0.0.1` and `[::1]` endpoints remains available without the opt-in.
`localhost` and `127.0.0.2` do not qualify for that exception. Other HTTP endpoints
require that provider's `allow_insecure_http = true`. Credentials, fragments and
non-HTTP schemes remain invalid even with the opt-in. A provider with
`mtls = true` needs an `https` endpoint; plain HTTP fails validation even
through the loopback exception or `allow_insecure_http`.

::: warning Plaintext provider traffic
`allow_insecure_http = true` sends that provider's requests without TLS. Their
headers and OpenRTB bodies, including client IP, User-Agent, geo, consent
signals and identifiers such as the EC ID and EIDs, are readable on the
network, and bid prices, creatives and notification URLs in its responses can
be altered in transit. The flag does not restrict which hosts are reachable.
Settings load logs an `INSECURE:` warning naming each such provider.
:::

APS normally uses `all_eligible`, which sends every compatible banner slot but
never another provider's bidder parameters. `explicit` providers receive only
centrally routed or trusted stored-request demand. The `prebid-server` profile
rejects `all_eligible` because PBS requires bidder or stored-request demand on
each impression.

For PBS, `trustedServer.params.storedRequest` controls stored fallback, not
provider selection. `false` suppresses stored demand on every PBS instance;
`true` permits it; omission retains legacy empty-envelope and routed-empty-param
fallback. Invalid intent, including `null`, rejects the envelope atomically.
After provider-local overrides, usable inline params win. Otherwise only permitted
stored demand becomes `imp.ext.prebid.storedrequest.id`, using the slot code.
Demandless impressions are omitted, and a provider with no remaining impressions
makes no transport request. Server-owned explicit routes remain internal and do
not authorize demandless PBS wire impressions. APS and standard `all_eligible`
participation is unchanged. Intentional and legacy stored demand still fan out to
PBS instances and can fail if a slot-code ID is absent there.

New TSJS envelopes explicitly disable stored fallback, while publisher-authored
omission remains compatible. Follow the [server-first deployment sequence](/guide/integrations/prebid#stored-intent-deployment)
before serving new JS; Rust builds embed those bundles.

Provider IDs must match `^[a-z][a-z0-9-]{0,62}$`. Bidder IDs are limited to 128
UTF-8 bytes and cannot be the exact reserved browser envelope ID
`trustedServer`. Static standard-profile `request_ext` and `imp_ext` objects
are each limited to 16 KiB, eight container levels, and 256 keys at one object
level. Notification seat lists are limited to 128 unique entries of at most 128
UTF-8 bytes each.

### Validation and the Fastly backend bound

Target-independent `ts config validate` compiles profiles, defaults, routes,
endpoints, bounds, signing structure, and mediator selection. Every adapter
startup compiles the same plan, and every adapter runs multi-provider auctions.
Fastly startup adds one check: an enabled plan may need at most 160 Fastly
backend configurations, which leaves 40 of Fastly's 200 dynamic backends for
other outbound traffic. Each distinct tuple of provider scheme, host, port,
timeout, and `mtls` counts as one configuration, because a backend that presents
a client certificate is separate from one that does not. Config validation and
push do not run this check, so Fastly startup is where it applies.

### Provider mTLS

A provider can require Trusted Server to present a TLS client certificate, for
example a self-hosted Prebid Server behind a load balancer that verifies
clients. Set `mtls = true` on that provider:

```toml
[auction.providers.pbs-main]
protocol = "openrtb-2.6"
profile = "prebid-server"
endpoint = "https://pbs.example.com/openrtb2/auction"
mtls = true
```

Every provider with `mtls = true` presents the client identity of the active
rotation slot. Trusted Server declares two in `edgezero.toml`,
`auction-providers-blue` and `auction-providers-green`, and
`[auction] mtls_slot` selects one, `blue` by default. See
[Fastly rotation](#rotation) or
[Cloudflare provisioning and rotation](./auction-provider-mtls.md#cloudflare-workers).
Axum and Spin refuse to start when any provider sets `mtls`, even with the
auction disabled. `ts config push` and `ts config diff` also reject this
setting for those adapters.

#### Certificates

The party that verifies the certificate owns the CA that issues it: the
publisher for a self-hosted Prebid Server, or the host of a third-party one.
Public CAs are ending client-authentication certificates, so use a private CA.
For commands to issue and install certificates for a self-hosted Prebid Server,
see [Provision auction provider mTLS with OpenSSL](auction-provider-mtls.md).

The recommended flow uses an offline CA:

1. The CA owner keeps the CA private key offline.
2. The Trusted Server operator generates a client key and a certificate signing
   request locally.
3. The CA signs a certificate with the `clientAuth` extended key usage and
   about a one-year lifetime.
4. On Fastly, put the key in the Secret Store and the certificate in the
   Config Store. On Cloudflare, upload both with Wrangler and bind the
   certificate to the Worker. Trusted Server presents the certificate to
   the provider on each new TLS connection.
5. The CA certificate goes to the verifier, such as an AWS load balancer trust
   store.

The provider's server certificate is verified as usual, so it needs a publicly
trusted certificate.

The certificate identifies the Trusted Server deployment, not a user. Give it a
service name as its subject, with no personal information. The verifier sees
the certificate on each connection and may record it; an AWS load balancer in
verify mode passes its details to the targets in `X-Amzn-Mtls-Clientcert-*`
headers, and its connection logs record the subject, serial and source IP.
Bid request bodies, consent and forwarded headers do not change. The
[Prebid Server AWS example](https://github.com/IABTechLab/trusted-server/tree/main/deploy/pbs-example)
can require client certificates at its load balancer.

#### Fastly entries

Each slot has three entries in the stores that `trusted_server_config` and
`trusted_server_secrets` link to. `<identity>` is `auction-providers-blue` or
`auction-providers-green`. Provision the active slot before you turn on `mtls`.

| Store                                   | Key                      | Value                                                                                                    |
| --------------------------------------- | ------------------------ | -------------------------------------------------------------------------------------------------------- |
| Config Store (`trusted_server_config`)  | `<identity>.certificate` | PEM certificate chain, leaf first, at most 8,000 bytes                                                   |
| Config Store (`trusted_server_config`)  | `<identity>.hosts`       | The origin of every provider with `mtls = true`, one per line, at most 4,000 bytes including line breaks |
| Secret Store (`trusted_server_secrets`) | `<identity>.private-key` | Unencrypted PEM private key                                                                              |

An origin is the endpoint's scheme, host and port, such as
`https://pbs.example.com` or `https://pbs.example.com:8443`. A request to an
origin missing from the list is refused before it is sent. A list over the limit makes the
whole identity invalid, so every `mtls` provider fails with
`hosts list is invalid`. The two Config Store
entries count toward the store's entry limit, and `ts config push` leaves them
alone.

#### Secret Store reads

Fastly allows 5 Secret Store reads per Compute request by default, and Trusted
Server uses some for its own secrets, such as request signing keys. EdgeZero
reads the private key each time a sandbox tries to register a backend for a new
combination of origin, port, timeout and certificate; a failed registration
reads again on the next try. Without the
`reusable-sandbox` feature every request starts with no backends, so each
auction spends one read per distinct mTLS origin and timeout (timeouts that
round to the same backend timer share one). One Prebid Server
endpoint costs one read per auction. A Secret Store read that fails, which
likely includes one past the limit, fails that provider with
`store is missing`. Measure the reads with your real provider set before
relying on several mTLS origins.

#### Rotation

The steps below apply to Fastly. For Cloudflare, follow
[Cloudflare provisioning and rotation](./auction-provider-mtls.md#cloudflare-workers).

Rotate by switching slots. Never rewrite the active slot's entries in place.
The key and the chain live in different stores, and each write reaches Fastly
POPs on its own schedule, usually within a minute or two. Without
`reusable-sandbox` every request registers its backend, reading the current key
and the current chain, so an in-place rewrite fails every `mtls` auction until
both writes have arrived. A staging test saw about three minutes of failures.

To rotate from `blue` to `green`:

1. Check the new pair before writing it: the key matches the certificate
   (`openssl x509 -noout -pubkey` against `openssl pkey -pubout`), and the
   verifier accepts the certificate, for example with
   `curl --cert <certificate> --key <key> https://pbs.example.com/status`.
2. Write `auction-providers-green.private-key`,
   `auction-providers-green.certificate` and `auction-providers-green.hosts`.
   Nothing reads the idle slot, so these writes cannot fail an auction.
3. Wait for the entries to propagate. Five minutes is a safe margin.
4. Push the config with `mtls_slot = "green"`. While the push propagates, each
   request reads one slot or the other, and both hold a complete, matching
   pair.
5. Confirm with auctions, and with the verifier's logs, that the new
   certificate is in use.
6. Leave the `blue` entries in place as the rollback until you retire the old
   certificate. Rolling back is another push of `mtls_slot`.

Each slot names its own backends, because EdgeZero names a backend after the
identity and its certificate chain. With `reusable-sandbox`, a sandbox keeps the
old slot's backend until it loads the new config, and both certificates stay
valid during that window. The verifier must trust both certificates until the
switch is complete, which holds when one CA issues both. To change CAs, follow
the verifier's own procedure, such as the PBS example's three-step bundle
change.

#### Rollout and rollback

These steps apply to Fastly. For Workers, follow the
[Cloudflare rollout and rotation procedure](./auction-provider-mtls.md#cloudflare-workers).

Versions of Trusted Server without this setting reject a config that has
`mtls`, so the order matters:

1. Deploy a Trusted Server version that supports `mtls`, with no `mtls` in the
   config, and confirm every version serving traffic is on it.
2. Provision the three Fastly entries.
3. Push the config with `mtls = true`. With `reusable-sandbox`, a running
   sandbox keeps its old settings until it is recycled, so allow for that
   before the next step.
4. Turn on client verification at the provider and confirm auctions succeed.
   The PBS AWS example does this one region at a time.

`mtls_slot = "green"` follows the same rule: versions without the field reject
it, so deploy a version that supports it before the first push that sets it.
The default `blue` is omitted from the stored config.

To roll back, reverse the order: turn client verification off at the provider,
then push a config without `mtls`, and only then deploy an older Trusted Server
version.

#### Failures

When Trusted Server refuses to send a request because the identity's material
or hosts list is wrong, the provider returns no bids for that auction, with
`error_type` `transport`; other providers are unaffected. The request is never
retried without the certificate. Trusted Server logs one warning that names the
identity and the reason.

On Cloudflare, a missing or invalid certificate calls for checking the
active slot's `[[mtls_certificates]]` binding and uploaded certificate ID.
For a missing or invalid hosts list, or an origin absent from the list,
check the slot's `EDGEZERO_MTLS_HOSTS_*` variable. Verify the bindings are
deployed in the environment that serves the auction. See
[Cloudflare provisioning](./auction-provider-mtls.md#cloudflare-workers).

On Fastly, the warning can identify a missing private key:

```text
Planned provider 'pbs-main' request failed: ... outbound client identity auction-providers-blue: private key is missing
```

| Reason in the log                                    | Fix                                                                                           |
| ---------------------------------------------------- | --------------------------------------------------------------------------------------------- |
| `certificate is missing` or `certificate is invalid` | Provision a PEM chain, leaf first, in the named identity's `.certificate` entry               |
| `private key is missing`                             | Provision an unencrypted PEM key in the named identity's `.private-key` entry                 |
| `hosts list is missing` or `hosts list is invalid`   | Provision the named identity's `.hosts` entry, one `https` origin per line                    |
| `<origin> is not in the identity's hosts`            | Add the provider's origin; the logged origin includes the port, such as `:443`                |
| `store is missing`                                   | Link both stores to the service; if they are linked, check the Secret Store read budget above |
| `identity is not declared in the manifest`           | Deploy a Trusted Server build whose `edgezero.toml` declares it                               |

Other failures follow the existing paths. Fastly reads the private key only as
a handle, so a key that does not match the certificate is found later: either
Fastly rejects the backend registration, which records `launch_failed`, or the
handshake fails, which records `transport`. If every routed provider fails to
launch, direct `/auction` returns `502 Bad Gateway`, as described under
[Error Handling](#error-handling). A certificate the provider rejects
is also a `transport` failure; check the provider's TLS logs, such as AWS
connection logs, for the reason. Reading the store entries is
bounded by the auction deadline, and running out of it is a `timeout`.

### Timeout behavior

The orchestrator builds and signs every bidder request, then sends them together
as one EdgeZero request batch whose cutoff is the auction deadline, measured
from auction start. The bids progress while the publisher origin loads. Each
bidder request carries the provider's configured timeout as its total timeout
and a 1 s connect timeout, and the batch cutoff bounds it by the remaining
auction budget. Collection waits on the batch until every bidder has answered
or the cutoff passes. A bid that has not arrived by the cutoff becomes a
provider timeout. A slow origin never restarts the budget or discards a bid that
already arrived. The mediator starts after the batch finishes, only with
remaining budget, and uses the earlier of the auction deadline and its own
timeout.

A provider's reported response time runs from the batch start to its bid's
arrival, so a collection that waits after an on-time bid does not increase it.

Personalized auction and mediator requests explicitly bypass intermediary
caches. A `prebid-server` or `aps` bidder response is capped at 2 MiB, a
`standard` bidder response at 1 MiB, and the mediator response at 2 MiB. A
bidder response over its cap fails that provider with `error_type`
`transport`. No cap applies across all bidder responses together.

On Fastly, EdgeZero records a bid's arrival whenever one of its polls services
the provider, including the origin body reads while a page streams. A bid that
completes while nothing polls, and is first observed after the cutoff, is
dropped.

Dropping the batch cancels its in-flight requests on every adapter. An abandoned
auction, an origin error, a non-HTML response, or a client that disconnects
mid-stream therefore cancels the bidder and mediator requests. Only guest-side
cancellation is guaranteed: host cancellation is best effort on Cloudflare,
Fastly, and Spin, so a bidder may still receive and answer a cancelled request. Upstream side effects that
already happened cannot be undone.

Timer granularity and runtime scheduling can add a small overshoot. Parsing,
ranking, HTML processing, and delivery are local work outside network
collection, so this cutoff is not a hard ceiling on the whole publisher response
time.

Browser Prebid `timeout_ms` and `debug` stay under `[integrations.prebid]` and
are independent of all server provider values. Server endpoint, timeout,
routes, profile debug/test/overrides/consent, and notification suppression do
not belong to the browser integration.

### Environment variable overrides

The typed `ts config validate`, `ts config diff`, and `ts config push` flows can
override existing scalar leaves. The pinned EdgeZero loader does not create
missing leaves or replace arrays, tables, maps, or rules. Existing configs must add
`rewrite_creatives = true` and `sanitize_creatives = false` before relying on
those scalar overrides. `rewrite_clicks` is unset by default; add
`rewrite_clicks = true` or `false` under `[auction]` before relying on
`TRUSTED_SERVER__AUCTION__REWRITE_CLICKS`; with `rewrite_creatives = false`, no
explicit value reproduces unset (see
[Configuration](/guide/configuration#auction-configuration)). Edit and re-push TOML for other values. Provider map
keys preserve hyphens, so `pbs-main` uses the `PBS-MAIN` segment and needs
`env` shell syntax:

```bash
env 'TRUSTED_SERVER__AUCTION__ENABLED=true' \
  'TRUSTED_SERVER__AUCTION__REWRITE_CREATIVES=true' \
  'TRUSTED_SERVER__AUCTION__SANITIZE_CREATIVES=false' \
  'TRUSTED_SERVER__AUCTION__TIMEOUT_MS=2000' \
  'TRUSTED_SERVER__AUCTION__PROVIDERS__PBS-MAIN__PROFILE_CONFIG__DEBUG=true' \
  'TRUSTED_SERVER__AUCTION__MEDIATOR=adserver_mock' \
  ts config validate
```

Before rolling back to a binary that does not know a creative-processing field,
remove that field's non-default value (`rewrite_creatives = false`,
`sanitize_creatives = true`, or any explicit `rewrite_clicks`), push the default-compatible blob, and then roll
back. Older binaries tie click wrapping to `rewrite_creatives`, so rolling back
changes link wrapping when `rewrite_clicks` differed from `rewrite_creatives`,
and changes proxied HTML when `rewrite_clicks` was `false`. See
[Configuration](/guide/configuration#auction-configuration) for the
complete migration, upgrade-sequencing, and rollback guidance.

## Floor Prices

A slot's floor is a USD CPM. Every provider (standard OpenRTB, Prebid Server
and APS) sends it as `imp.bidfloor` with `bidfloorcur: "USD"`. The
orchestrator enforces floors from configured slots after winner selection.
`/auction` floors go to bidders only; see the table below:

- In **parallel_only** mode: bids below the floor are dropped after selection
- In **parallel_mediation** mode: the floor is sent to the mediator in `ext.config.price_floor`, and also enforced locally as a safety net
- Bids without a decoded numeric price are dropped before delivery in both strategies

### Where a slot gets its floor

| Auction path                                             | Floor source                                                       | Sent as `imp.bidfloor`                           | Enforced by the orchestrator                   |
| -------------------------------------------------------- | ------------------------------------------------------------------ | ------------------------------------------------ | ---------------------------------------------- |
| Server-side auction on page navigation, `/_ts/page-bids` | `floor_price` on a `[[creative_opportunities.slot]]`               | Yes                                              | Yes                                            |
| `POST /auction`                                          | `bidfloor` and `bidfloorcur` on the ad unit                        | Yes                                              | No. The caller must check returned bids        |
| `POST /auction` from the TSJS Prebid shim                | The publisher's `priceFloors` module                               | Yes, sent as the ad unit's `bidfloor`            | No. `priceFloors` enforces it on returned bids |
| `POST /auction` from the TSJS Prebid shim                | `ortb2Imp.bidfloor`, without `priceFloors`                         | Yes, sent as the ad unit's `bidfloor`            | No. Nothing enforces it                        |
| `POST /auction`                                          | `floor_price` on a configured slot with the same ID as the ad unit | No. `/auction` does not look up configured slots | No                                             |
| Any path                                                 | A bidder's own floor param inside its bidder params                | No. Forwarded to that bidder only, as a param    | No                                             |
| Browser bidders (`client_side_bidders`, unowned demand)  | The publisher's Prebid.js floors                                   | Not applicable                                   | Not applicable. Prebid.js applies them         |

`/auction` applies an ad unit's `bidfloor` only when it is a JSON number,
`>= 0`, and in USD. An absent `bidfloorcur` means USD, as in OpenRTB. A
negative or non-USD floor, a `bidfloor` that isn't a number, or a
`bidfloorcur` that isn't a string is ignored with a debug log, and the unit is
still auctioned without a floor; the request is not rejected. See the
[`/auction` request body](/guide/api-reference#post-auction).

The orchestrator doesn't drop `/auction` winners below the ad unit's floor.
When the publisher's build includes `priceFloors`, that module checks each
returned bid against the floor for that bid's size and applies the publisher's
`enforcement` settings, including deal and per-bidder exemptions. One floor per
slot can't reproduce those rules, so enforcing it on the server would drop bids
Prebid.js accepts. Any other `/auction` floor is only a signal to bidders:
Prebid.js doesn't enforce `ortb2Imp.bidfloor`, so a lower bid can still win.

The Prebid shim computes floors for the `trustedServer` bidder, because it folds
the server-side bidders into that one bid. Floor rules keyed on a bidder code,
and per-bidder bid adjustments, therefore match `trustedServer`, not the folded
bidders. See [Prebid price floors](/guide/integrations/prebid#price-floors).

## Error Handling

The orchestrator is designed to be resilient:

- **Provider launch failure** — The provider records a `launch_failed` outcome when its request cannot be built, Fastly cannot register its backend, or the Spin or Cloudflare adapter cannot prepare the request, and other providers continue. If every routed provider fails before the request batch starts, because Trusted Server cannot build its request or Fastly cannot register its backend, direct `/auction` execution returns `502 Bad Gateway`, and split publisher execution records `dispatch_failed` telemetry and continues the origin response without bids. Spin and Cloudflare prepare each request inside the batch, so their preparation failures are recorded during collection: even when every provider fails that way, the auction completes without bids, and split execution records it as completed.
- **Provider parse failure** — If a response can't be parsed, an `AuctionResponse::error()` is recorded. Other results are unaffected.
- **No providers configured** — Completes as a no-bid without provider I/O.
- **No provider produces a valid bid** — Returns an empty `OrchestrationResult` with zero winning bids after recording provider outcomes.
- **Mediator failure** — If mediation fails (the mediator cannot launch or answer within the auction budget, its request fails, it returns a non-2xx HTTP status or an error-status response, or its response cannot be read or parsed), the orchestrator falls back to local ranking of collected provider bids with floor prices enforced. HTTP status, error-status and response parsing failures log a warning. As with other mediation failures, no mediator response or mediator telemetry row is recorded; the summary counts the locally selected winners. A valid successful no-bid response, including an HTTP 204, remains authoritative and does not trigger fallback.
- **Mediator returns bids without decoded prices** — Those bids are filtered out with a warning.

## Observability

### Logging

The auction system logs at multiple levels throughout execution:

| Level   | Examples                                                                                |
| ------- | --------------------------------------------------------------------------------------- |
| `info`  | Auction request received, in-flight bidders, bid counts, winner selection, total timing |
| `debug` | Bid-drop reasons, mediation restoration notes, creative processing mode and byte counts |
| `warn`  | Provider request failures, parse failures, mediator bids without decoded prices         |

### Response Metadata

Every auction response includes structured metadata in `ext.orchestrator`:

```json
{
  "strategy": "parallel_mediation",
  "providers": 2,
  "total_bids": 3,
  "time_ms": 145
}
```

### SSAT HTML Debug Comment

For local server-side auction template (SSAT) investigation, Trusted Server can
insert a `<!-- ts-debug: ... -->` comment before the page's bids script. Enable
it in `trusted-server.toml`, push the local configuration, restart the local
server, and search the page source for `ts-debug`:

```toml
[debug]
auction_html_comment = true

[debug.auction_html_comment_options]
include_provider_responses = true
include_mediator_response = false
include_bids = false
verbosity = "full"
format = "pretty"
```

```bash
ts config validate
ts config push --adapter fastly --local
fastly compute serve -C crates/trusted-server-adapter-fastly
```

This example is useful when investigating raw Prebid Server requests and
responses without spending the dump budget on winning creatives. Raw PBS
`debug.httpcalls` and `resolvedrequest` metadata also require
`debug = true` under `[auction.providers.<id>.profile_config]` for the relevant
Prebid Server provider.

| Option                       | Default                                | Behavior                                                                                       |
| ---------------------------- | -------------------------------------- | ---------------------------------------------------------------------------------------------- |
| `include_provider_responses` | `true`                                 | Include the provider response array                                                            |
| `include_mediator_response`  | `true`                                 | Include the mediator response when a mediator ran                                              |
| `include_bids`               | `true`                                 | Include bid objects; when `false`, provider status and metadata remain                         |
| `metadata_keys`              | `error_type`, `http_status`, `message` | Subset of the fixed validated keys; gates them in `redacted` and `upstream`, ignored in `full` |
| `verbosity`                  | `redacted`                             | Select `redacted`, `upstream`, or `full` sensitivity                                           |
| `format`                     | `compact`                              | Use compact outer JSON or indented outer JSON with `pretty`                                    |

`metadata_keys` is a subset selector against a fixed allowlist —
`error_type`, `http_status`, and `message` — never a way to add keys. Any other
entry fails config load rather than being silently ignored.

The verbosity modes form an explicit sensitivity ladder:

- `redacted` reconstructs only validated `error_type`, `http_status`, and a
  server-generated `message`, intersected with `metadata_keys`. A successful
  provider response can therefore have `metadata: {}`.
- `upstream` adds provider-controlled errors, warnings, response timings, bid
  statuses, and bounded upstream-message fields. It builds on the redacted
  metadata, so `metadata_keys` still gates the three validated keys, while the
  provider diagnostics are unlocked by `verbosity` alone. It does not include
  raw PBS `httpcalls` or `resolvedrequest`.
- `full` includes raw response metadata and untruncated creatives, ignoring
  `metadata_keys` entirely. It can expose IP addresses, geo data, identifiers,
  consent strings, request signatures, and complete provider request/response
  bodies.

`format = "pretty"` indents only the outer dump. JSON-looking fields such as
`requestbody` and `responsebody` remain strings exactly as captured, so their
contents still appear escaped. Use a local JSON inspection tool when those
nested values need additional formatting.

The summary line's `winning=N` count is computed before section filtering, so
it can be nonzero while `include_bids = false` produces empty bid arrays. Every
mode and format neutralizes HTML-comment terminators and enforces a 256 KiB
total dump cap. A capped dump ends with `…(truncated N bytes)` and is no longer
valid JSON.

::: danger Local debugging only
Do not enable the auction HTML comment in production. Even `redacted` can
contain bid-level data and creative previews, while `upstream` and `full` may
expose identity-bearing request data to anyone who can view the page source.
:::
