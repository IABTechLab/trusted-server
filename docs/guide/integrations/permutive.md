# Permutive Integration

**Category**: Data
**Status**: Production
**Type**: Audience Data Platform

## Overview

The Permutive integration enables first-party audience segmentation and data collection by proxying Permutive's SDK and API endpoints through your domain.

## What is Permutive?

Permutive is a real-time data platform that helps publishers build and activate audience segments for advertising without relying on third-party cookies.

## Configuration

```toml
[integrations.permutive]
enabled = true
organization_id = "your-org-id"
workspace_id = "your-workspace-id"
project_id = "your-project-id"
api_endpoint = "https://api.permutive.com"
secure_signals_endpoint = "https://secure-signals.permutive.app"
cache_ttl_seconds = 3600
rewrite_sdk = true
```

## Endpoints

- `GET /integrations/permutive/sdk` - SDK serving
- `GET/POST /integrations/permutive/api/*` - API proxy
- `GET/POST /integrations/permutive/secure-signal/*` - Secure Signals (GAM integration)
- `GET/POST /integrations/permutive/events/*` - Event collection
- `GET/POST /integrations/permutive/sync/*` - ID synchronization
- `GET /integrations/permutive/cdn/*` - CDN proxy

## SDK URL rewriting

Server-side attribute rewriting and the browser script guard recognize URLs on
`cdn.permutive.com` or a subdomain of `edge.permutive.app` whose pathname ends in
`-web.js`, case-insensitively. Absolute HTTP(S) and protocol-relative URLs are
supported. The bare `edge.permutive.app` host, unrelated scripts, lookalike hosts,
and vendor names embedded in another URL's path or query are not claimed.

Query strings and fragments do not prevent SDK recognition. Matching URLs use
`/integrations/permutive/sdk`, which serves the SDK selected by `organization_id`
and `workspace_id`; the original query and fragment are not forwarded to upstream.

## Permutive data in auctions

The browser integration registers an auction context provider. Before every
`/auction` request, it reads Permutive's localStorage and returns up to two
keys, which reach the server in the request's `config` object:

| Key                      | Value                                                                             | Where it goes                                                                                         |
| ------------------------ | --------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------- |
| `permutive_segments`     | Every cohort the reader belongs to (`core.cohorts.all` in `permutive-app`)        | Only the `adserver_mock` mediator, through `context_query_params`. It never reaches a bidder.         |
| `permutive_bidder_ortb2` | Each bidder's `ortb2` fragment, as Permutive's Prebid RTD provider would write it | Prebid Server, as `ext.prebid.bidderconfig`, for the bidders the auction routes there. APS gets none. |

The server drops both keys unless `auction.allowed_context_keys` lists them:

```toml
[auction]
allowed_context_keys = ["permutive_segments", "permutive_bidder_ortb2"]
```

`permutive_segments` is sent whether or not the server keeps it. The browser
sends `permutive_bidder_ortb2` only when the list includes that key: the server
then adds `window.__tsjs_permutive={"sendBidderOrtb2":true}` to the page head,
and without it the integration neither builds nor sends the per-bidder data.
Open tabs and cached pages keep the setting they were served with until they
are reloaded or the cache expires.

### Per-bidder data

On a page without Trusted Server, Permutive's Prebid RTD provider
(`permutiveRtdProvider`) gives each bidder its own first-party data. When
Trusted Server routes a bidder to Prebid Server, that data would otherwise be
lost. The Permutive integration computes the same data itself, following
`setBidderRtb` in Prebid.js `modules/permutiveRtdProvider.js`:

- `user.data` named `permutive.com` with the cohorts Permutive activated for the
  bidder. Bidders in `acBidders` get `_pcrprs`, `_ppam` and `_psegs`. Bidders in
  Permutive's own SSP list (`_pssps.ssps`) also get `_pssps.cohorts`, capped at
  `maxSegs`.
- `user.data` named `permutive` with the bidder's custom cohorts (`_pindexs` for
  `ix`, `_prubicons` for `rubicon`, `_papns` for `appnexus`, `_pdfps` for
  `gam`).
- `user.data` named `permutive.com` with `ext.segtax` for each topics taxonomy
  in `_ppsts`.
- `user.keywords`, `user.ext.data.p_standard`, `user.ext.data.permutive` and
  `site.ext.permutive.p_standard`.
- One extra `user.data` entry for each configured `iab` transformation.

The settings come from the same places Permutive's module reads them. It starts
from Permutive's defaults (`maxSegs` 500, no `acBidders`), merges the params the
Permutive SDK reports (or its `permutive-prebid-rtd` cache when the SDK hasn't
loaded), then merges the publisher's `realTimeData.dataProviders` entry named
`permutive` from `pbjs.getConfig('realTimeData')`. Without that entry, only
Permutive's SSP list selects bidders. A test runs Prebid's own module from the
`prebid.js` package against the same storage and settings, so a Prebid upgrade
that changes the module's output fails the JS tests.

The fragments are keyed by Prebid.js bidder code. For each bidder that the
auction routes to a Prebid Server provider, the server writes one entry:

```json
{
  "ext": {
    "prebid": {
      "bidderconfig": [
        {
          "bidders": ["exampleBidder"],
          "config": {
            "ortb2": {
              "user": {
                "data": [
                  { "name": "permutive.com", "segment": [{ "id": "10000001" }] }
                ],
                "keywords": "p_standard=10000001"
              }
            }
          }
        }
      ]
    }
  }
}
```

The bidder name is the `[auction.bidders.<code>]` route key, the same name the
request uses in `imp.ext.prebid.bidder`. Data for bidders the request doesn't
route to that provider is dropped. APS and standard OpenRTB providers get no
Permutive data.

The server keeps only the paths listed above: `user.data` entries with a
`name`, `segment[].id` and a numeric `ext.segtax`, the `user.keywords` string,
`user.ext.data.p_standard` and `user.ext.data.permutive`, and
`site.ext.permutive.p_standard`. It drops every other field, and drops a
`user.data` entry whose `ext` has no numeric `segtax`.

```mermaid
flowchart TB
    A["Permutive localStorage and pbjs realTimeData config"] --> B["Permutive context provider"]
    B -- permutive_segments --> C["POST /auction config"]
    B -- permutive_bidder_ortb2 --> J{"Server keeps the key, and no GPP US refusal in the CMP?"}
    J -- no --> Y["Not sent"]
    J -- yes --> C
    C --> D{"Key in auction.allowed_context_keys?"}
    D -- no --> X["Dropped"]
    D -- yes --> E["Typed per-bidder value, unlisted paths dropped"]
    E --> K{"Consent lets this request's EIDs reach bidders?"}
    K -- no --> X
    K -- yes --> F{"Bidder routed to this Prebid Server provider?"}
    F -- no --> X
    F -- yes --> G["ext.prebid.bidderconfig entry for that bidder"]
    E -. never .-> H["APS and standard providers"]
```

### Consent

Per-bidder data is audience data, so Trusted Server sends it only when consent
would also let the request's EIDs reach bidders. Prebid Server gets no
`bidderconfig` entry when any of these holds:

- GDPR applies and the TCF consent doesn't grant both Purpose 1 (store and
  access information) and Purpose 4 (personalised ads), GDPR applies with no TC
  string, or the TC string has expired.
- The reader opted out through GPC, a GPP US section or the US Privacy string.
- The request comes from a US state and carries no consent signal, or its
  jurisdiction is unknown.

The auction still runs where the consent rules allow it; only the Permutive
data is withheld. This covers what Prebid in the page checks for the same data:
Permutive's module needs Purpose 1, and Prebid's `transmitUfpd` activity needs
Purpose 4 with its TCF control module and no opt-out with its US consent
modules. Permutive's
`enforceVendorConsent` param isn't applied to data sent through Trusted
Server, which needs Purposes 1 and 4 whether or not it is set.

The browser also withholds `permutive_bidder_ortb2` from the request when the
CMP's latest ready GPP reading holds a US refusal, by the same rule Prebid EIDs
follow; see [GPP US opt-out](/guide/integrations/prebid#gpp-us-opt-out). It
asks the CMP before each auction. With no GPP CMP, or before its first ready
reading, it sends the data and the server's checks above decide. This browser
check doesn't cover `permutive_segments`, which never reaches a bidder.

### Size

Each fragment repeats the bidder's cohort IDs in `user.data`, `user.keywords`,
`user.ext.data` and `site.ext`, so the data grows with bidders times cohorts.
The integration keeps `permutive_bidder_ortb2` within 128 KiB of JSON, half of
the 256 KiB `/auction` body limit. When the fragments are larger, it
recomputes them with `maxSegs` halved until they fit: each bidder gets fewer
cohorts, but the same data Permutive's module would write at that `maxSegs`.
If one cohort per list still doesn't fit, it sends no per-bidder data. Either
way the auction runs.

## Features

- **Real-time segmentation**: Build audience cohorts in real-time
- **First-party data**: All data collection through your domain
- **Secure Signals**: Integrate with Google Ad Manager
- **SDK caching**: Performance optimization (1 hour TTL)
- **Consent-based activation**: Segment activation subject to available consent signals

## Use Cases

### Publisher Audience Monetization

Collect first-party data, build segments, activate in programmatic auctions to increase CPMs.

### Contextual Targeting

Combine page context with user behavior for audience segment targeting.

### Cross-Site Insights

Aggregate audience data across your property portfolio.

## Implementation

See [crates/trusted-server-core/src/integrations/permutive.rs](https://github.com/IABTechLab/trusted-server/blob/main/crates/trusted-server-core/src/integrations/permutive.rs) for implementation details.

## Next Steps

- Review [Integrations Overview](/guide/integrations-overview) for comparison
- Check [Configuration Reference](/guide/configuration) for options
- Learn about [First-Party Proxy](/guide/first-party-proxy) architecture
