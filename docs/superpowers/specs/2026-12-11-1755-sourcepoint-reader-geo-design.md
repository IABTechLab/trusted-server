# Send the reader's location to Sourcepoint and stop sharing its API answers (#1755)

## Problem and scope

Trusted Server serves Sourcepoint first-party under
`/integrations/sourcepoint/cdn/*` and fetches each request from
`cdn.privacy-mgmt.com`. Issue #1755 shows two faults on that route.

1. **Geo.** Sourcepoint decides `gdpr.applies` and the `usnat` rules from the
   IP address that connects to it. For proxied traffic that is the Fastly POP's
   egress address. A German reader served by BER got `false` 7 of 7 times, and a
   Serbian reader served by FRA got `true` 6 of 6 times. Sourcepoint ignored
   `X-Forwarded-For`, `True-Client-IP`, `Fastly-Client-IP`, `X-Real-IP`,
   `Forwarded` and `CloudFront-Viewer-Country`.
2. **Cache.** Sourcepoint sends `max-age=3600, s-maxage=3600` and
   `Vary: Accept-Encoding` on `wrapper/v2/meta-data`. The proxy sends with the
   platform's default cache policy, so Fastly's readthrough cache keys the
   answer on the URL and serves it to every reader at the POP for up to an hour,
   including requests with a `consentUUID` cookie.

With `gdprApplies=false`, the page sent Google Ad Manager requests with `gdpr=0`
and ran client-side Prebid bidders before the reader made a choice. TS's own
consent gate is unaffected because it uses Fastly geo and the TC string.

This change covers the Sourcepoint proxy in
`crates/trusted-server-core/src/integrations/sourcepoint.rs`: the upstream URL,
the outbound cache policy and the response `Cache-Control`. It does not change
the browser bundles, the `_sp_` config trap, the JavaScript and HTML rewriters,
cookie forwarding, or `X-Forwarded-For`.

## Sourcepoint's location parameter

Sourcepoint documents `_sp_geo_override=CC-RR` on the page URL as a way to test
locations. The wrapper (`wrapperMessagingWithoutDetection.js`) reads that page
parameter, stores it as `geoOverride`, and its `fetch` helper appends
`geoOverride=<value>` to every API URL it calls. It adds the same value to the
message iframe URLs. So the API accepts the location as a query parameter.

Checked on 2026-12-11 from a US connection, with cache-busted `meta-data`
requests sent straight to `cdn.privacy-mgmt.com` for a test account and property:

| `geoOverride`     | `gdpr.applies` | `usnat`                                                             |
| ----------------- | -------------- | ------------------------------------------------------------------- |
| none              | `false`        | `applies: true`, `legislation: usnat`, sections `[7]`               |
| `DE-XX`           | `true`         | `applies: false`, `legislation: fallback`                           |
| `NL-XX`           | `true`         | fallback                                                            |
| `GB-ENG`, `GB-XX` | `true`         | fallback                                                            |
| `DE-BE`, `de-be`  | `true`         | fallback                                                            |
| `RS-XX`           | `false`        | fallback                                                            |
| `US-CA`           | `false`        | `applies: true`, `legislation: state`, sections `[8]`               |
| `US-TX`           | `false`        | `applies: true`, `legislation: usnat`, sections `[7]`               |
| `US-XX`           | `false`        | `applies: false`, `legislation: fallback`                           |
| `DE` (no region)  | `false`        | `applies: true`, `legislation: usnat` (ignored, connecting IP used) |

Sourcepoint still applies its own vendor-list "applies scope" rules. It gets
the reader's location in place of the POP's, so its server-side records match
what the page shows. The value needs a region part. A bare country is ignored.

Sourcepoint describes the parameter as a testing feature. We will ask them to
confirm it is supported for proxied production traffic. The fix does not wait
on that answer.

## Alternatives considered

- **Browser calls `wrapper/v2/*` directly.** Rejected. It needs the `_sp_` trap
  to pin `wrapperAPIOrigin` to the CDN and the JavaScript rewriter to skip that
  URL, and the consent API would no longer be first-party.
- **TS rewrites `gdpr.applies` in the `meta-data` body** from its own
  jurisdiction. Rejected. TS would replace Sourcepoint's applies-scope config
  with its own, and `usnat` would need separate handling.
- **Wait for an allowlisted client-IP header from Sourcepoint.** Rejected. The
  wrong answer stays live until they reply.
- **Keep caching `meta-data` now that the URL carries the location.** Rejected.
  The URL would split the cache key correctly for `meta-data`, but the other
  dynamic endpoints carry reader UUIDs and Sourcepoint cookies, which Fastly
  does not key on. One rule for every dynamic path is easier to defend.
- **Opt-in config flag**, as Didomi has for `geo_query_parameters`. Rejected.
  Didomi's flag guards a browser-visible redirect. Here only the upstream
  request changes, and the change fixes a consent bug.

## Design

### Flow

```mermaid
flowchart TB
    A[Browser request to /integrations/sourcepoint/cdn/path] --> B{Classify target path}
    B -->|Static asset| C[Upstream URL unchanged]
    C --> D[Send with PlatformDefault cache policy]
    D --> E[Existing cache headers: static JS forced public TTL, others keep upstream or default]
    B -->|Dynamic| F{Query already has geoOverride?}
    F -->|Yes| H[Keep the browser's value]
    F -->|No| G{TS geo lookup has a valid country?}
    G -->|Yes| N{Valid region?}
    N -->|Yes| I[Append geoOverride=CC-RR]
    N -->|No, outside the US| O[Append geoOverride=CC-XX]
    N -->|No, US| P[Append nothing, log debug]
    G -->|No or lookup failed| J[Append nothing, log warn]
    H --> K[Send with Bypass cache policy]
    I --> K
    O --> K
    P --> K
    J --> K
    K --> L[Rewrite JS or HTML body if eligible]
    L --> M[enforce_terminal_private_cache_privacy: no-store, private]
```

### Path classes

One function classifies the target path, after the CDN prefix is stripped.

- **Static asset**: the path starts with `/unified/`, or ends in `.js`, `.mjs`,
  `.css`, `.png`, `.jpg`, `.jpeg`, `.gif`, `.svg`, `.webp`, `.ico`, `.woff`,
  `.woff2` or `.ttf`. Extension matching ignores ASCII case.
- **Dynamic**: every other path. This includes `/wrapper/v2/*`,
  `/wrapper/tcfv2/*`, `/consent/*`, `/mms/*` (including
  `/mms/v2/get_site_data`), `/index.html` and `/us_pm/index.html`.

Unknown paths are dynamic. A dynamic path served as static gives readers a
shared answer. A static path served as dynamic costs one cache hit. The first
mistake is the one that hurts readers.

The classifier is a new `is_dynamic_path`. The existing
`is_static_javascript_path` and `is_likely_javascript_path` are unchanged: they
still pick the fixed JavaScript TTL and the `Accept-Encoding: identity`
request.

### Upstream location

For dynamic requests, the handler builds the upstream query this way.

1. If the incoming query has a pair named exactly `geoOverride`, forward the
   query unchanged. This keeps Sourcepoint's `_sp_geo_override` QA workflow
   working through TS. The value doesn't reach TS's consent gate.
2. Otherwise look up geo with
   `services.geo().lookup(services.client_info.client_ip)` and normalize it.
   Normalization uses `GeoInfo::normalized_country` and
   `GeoInfo::normalized_region`, which Didomi's loader also uses.
   - Country: trim, uppercase, exactly two ASCII letters, and not `XX` or `ZZ`.
     Anything else means no country.
   - Region: trim and uppercase. Strip a leading `<country>-` prefix. Accept 1
     to 3 ASCII alphanumerics. Didomi rejects anything else. Outside the US,
     Sourcepoint turns a missing, empty or invalid region, or one with a
     different country prefix, into `XX`. A US reader without a usable region
     gets no override, because `US-XX` turns off Sourcepoint's US rules
     entirely, while the US edge address still gets national `usnat`. That
     case logs at `debug` with reason `missing_region` or `invalid_region`,
     since a Cloudflare zone without the visitor-location managed transform
     supplies no region and it would otherwise warn on every US request.
3. With a country, append `geoOverride=<CC>-<RR>` to the original query with
   `Url::query_pairs_mut`. The original pairs keep their order and encoding.
4. With no country, or a failed lookup, append nothing and log
   `Sourcepoint: reader geo unavailable, upstream decides from the connecting IP
(reason=...)` at `warn`, with reason `geo_unavailable`, `lookup_failed`,
   `missing_country` or `invalid_country`. The request still goes through.

TS never adds `geoOverride` to static requests, so their cache keys stay
shared. A value the browser already put on a static URL is forwarded like any
other query pair.

A request that fails instead would stop the CMP from loading for that reader,
which is worse than today's answer from the POP address.

**US readers without a region.** Sourcepoint returns `usnat` `applies: false`
for `US-XX`, while TS treats that reader under strict US-state rules (#1705).
TS therefore sends no override for a US reader without a usable region.
Sourcepoint then applies the rules for the edge server's state, which may not
be the reader's, but national `usnat` still applies.

**Cloudflare region.** The Cloudflare adapter used to hard-code
`region: None`, so every US reader there would have hit this case. It now
reads `cf-region-code`, which Cloudflare adds with the zone's "Add visitor
location headers" managed transform, the same source as the adapter's
existing `cf-ipcity` and `cf-ipcontinent`. A value failing EdgeZero's
`SubdivisionCode` syntax check is dropped, as on Fastly. This also gives TS's
own US-state consent rules a region on Cloudflare: a reader in a listed state
gets that state's rules, and a reader in an unlisted state is `NonRegulated`
unless `all_states` is set, matching Fastly. Reading geo from EdgeZero's
`ctx.geo()` (`cf.regionCode`) instead would need the Cloudflare app to bake
the manifest and declare `direct_ingress = true`, which is out of scope.

### Cache policy

- Dynamic requests are sent with `.cache_policy(OutboundCachePolicy::Bypass)`.
  On Fastly that sets pass mode, and on Cloudflare it sends `cache: no-store`.
  Axum and Spin have no intermediary cache. This is the part that fixes the
  shared answer, because response headers set after the fetch can't reach
  Fastly's readthrough cache.
- Every dynamic response is finished with
  `crate::response_privacy::enforce_terminal_private_cache_privacy`, which sets
  `Cache-Control: no-store, private`, removes `ETag`, `Last-Modified`,
  `Expires`, `Age` and edge-cache headers, and marks the response
  terminal-private. `handle` applies it once, after `forward` returns, so it
  covers the passthrough path, redirects, error statuses, the non-UTF-8
  fallback, and the JavaScript and HTML rewrite paths, and any return path
  added later. It replaces any upstream `Cache-Control`, so a shared cache in
  front of TS can't store the answer either. Errors TS generates itself, such
  as an upstream timeout or a body too large to rewrite, leave `handle` as an
  error report and become a plain `502`, so they don't get this policy. They
  carry no reader-specific answer.
- Static requests keep `OutboundCachePolicy::PlatformDefault` and today's
  response rules. Rewritten static JavaScript gets `public,
max-age=<cache_ttl_seconds>` unless it sets cookies. Other static responses
  keep upstream `Cache-Control`, or get the cookie-aware default when upstream
  omits it. `Set-Cookie` still forces `private, no-store`.

`cache_ttl_seconds` keeps its name and range but only affects static assets.

### Changes to current behavior

| Path                                               | Before                                                       | After                                            |
| -------------------------------------------------- | ------------------------------------------------------------ | ------------------------------------------------ |
| `/wrapper/v2/meta-data`                            | Fastly-cached by URL, upstream `max-age=3600, s-maxage=3600` | Bypass, `geoOverride` added, `no-store, private` |
| `/wrapper/v2/messages` and other API calls         | Fastly-cached when upstream allows it                        | Same as above                                    |
| `/mms/v2/get_site_data` (rewritten JS)             | Upstream `Cache-Control`, or cookie-aware default            | Same as above                                    |
| `/index.html`, `/us_pm/index.html`                 | Upstream `Cache-Control`, or cookie-aware default            | Same as above                                    |
| `.js`, `.mjs`, `/unified/*`, `.css`, images, fonts | Unchanged                                                    | Unchanged                                        |

## Testing

All unit tests live in the `sourcepoint.rs` test module and use the existing
`Cdn` scripted client. A `StubGeo` like Didomi's supplies fixed geo results.

- **Classification table.** Static and dynamic paths from the lists above,
  including mixed-case extensions and `/wrapperMessagingWithoutDetection.js`
  (static).
- **Geo normalization table.** The shared country and region rules are
  tested once in `platform/types.rs`. The Sourcepoint table covers only the
  `CC-RR` format and the `XX` fallback: `de`/`be` → `DE-BE`, `US`/`US-CA` →
  `US-CA`, `DE`/missing → `DE-XX`, `DE`/`FR-IDF` → `DE-XX`, `US`/missing →
  none (`MissingRegion`), `US`/`CAL1` → none (`InvalidRegion`), `XX` country
  → none.
- **Upstream request per class.** A dynamic GET (`/wrapper/v2/meta-data?...`)
  with stub geo DE/BE records the URL with `&geoOverride=DE-BE` appended to
  the original query and `OutboundCachePolicy::Bypass`. Geo handling doesn't
  depend on the method, so POST is covered by `sourcepoint_request_readback`. A static GET (`/wrapper.js?v=1`) records the
  unchanged URL and `PlatformDefault`. The existing
  `sourcepoint_request_readback` test is updated: its POST to
  `/consent/tcfv2` is dynamic and expects `Bypass` and `geoOverride` when geo
  is present.
- **No query.** A dynamic path with no query gets `?geoOverride=DE-BE`.
- **Client value kept.** `...meta-data?geoOverride=RS-XX&accountId=1` is
  forwarded unchanged, with no second pair.
- **No geo.** `Ok(None)`, a lookup failure and a US reader without a region
  all forward the original URL with `Bypass` and still return the upstream
  status.
- **Response cache headers.** For dynamic paths, the passthrough, the rewritten
  JavaScript and the rewritten HTML responses all end with
  `no-store, private` and no `ETag` or `Age`, whatever upstream sent
  (`public, max-age=3600`, none, `private, max-age=60`, or `Set-Cookie`). The
  existing `handle_javascript_cache_policy_follows_static_path_classification`
  and `handle_site_data_requests_identity_and_preserves_dynamic_cache_policy`
  tests are updated to these expectations, not duplicated. Static expectations
  stay as they are.

Live check after a staging deploy: rerun the L001 POP matrix (`sp.sh`) with
cache misses only. Pass when a German reader gets `gdpr.applies=true` at both
BER and FRA, a Serbian reader gets `false` at FRA, a US reader gets state-level
`usnat`, every dynamic response has `x-cache: MISS` or no cache status, and
repeated identical requests never show a rising `Age`.

## Documentation

- `docs/guide/integrations/sourcepoint.md`: replace the caching paragraphs with
  the static and dynamic rules, add a "Reader location" section that explains
  `geoOverride`, the `XX` region fallback, the no-geo fallback and the
  `_sp_geo_override` pass-through, and narrow the `cache_ttl_seconds` row to
  static assets.
- `CHANGELOG.md`: a `Fixed` entry under the top release section.
