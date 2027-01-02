# Sourcepoint Integration

Sourcepoint provides consent and privacy messaging for publishers. This integration captures its GPP signals for Trusted Server and can proxy its SDK through a first-party path.

## Overview

The Sourcepoint integration:

- Proxies `cdn.privacy-mgmt.com` requests through `/integrations/sourcepoint/cdn/*`
- Rewrites matching `src` and `href` attributes during HTML processing
- Rewrites JavaScript response bodies so webpack chunks and API calls route through the proxy
- Injects a `window._sp_` property trap for config URLs set by Next.js hydration chunks
- Installs a client-side script guard for dynamically inserted Sourcepoint assets

## Configuration

Add the following to `trusted-server.toml`:

```toml
[integrations.sourcepoint]
enabled = true
rewrite_sdk = true
cdn_origin = "https://cdn.privacy-mgmt.com"
# Optional: forward a custom Sourcepoint authCookie name upstream.
# auth_cookie_name = "sp_auth"
cache_ttl_seconds = 3600
```

::: warning Migration note
The Sourcepoint browser module is now opt-in through `[integrations.sourcepoint].enabled = true`. Existing deployments that relied on unconditional Sourcepoint JavaScript inclusion should enable this integration explicitly before upgrading.
:::

### Configuration Options

| Option              | Type             | Default                        | Description                                                                                                                                                                |
| ------------------- | ---------------- | ------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `enabled`           | boolean          | `false`                        | Enable the Sourcepoint integration                                                                                                                                         |
| `rewrite_sdk`       | boolean          | `true`                         | Rewrite matching Sourcepoint URLs in HTML                                                                                                                                  |
| `cdn_origin`        | string           | `https://cdn.privacy-mgmt.com` | Sourcepoint CDN origin                                                                                                                                                     |
| `auth_cookie_name`  | string or `null` | `null`                         | Optional custom Sourcepoint `authCookie` name to forward upstream alongside built-in cookies. Names must be 1-64 characters and contain only letters, numbers, `_`, or `-` |
| `cache_ttl_seconds` | integer          | `3600`                         | Cache TTL for successful static-asset responses without upstream cache headers; always applied to rewritten static JavaScript unless the response sets cookies             |

## Endpoints

| Method                  | Path                              | Description                                   |
| ----------------------- | --------------------------------- | --------------------------------------------- |
| `GET/POST/HEAD/OPTIONS` | `/integrations/sourcepoint/cdn/*` | Proxy Sourcepoint CDN assets and wrapper APIs |

## HTML Rewriting

When `rewrite_sdk = true`, Trusted Server rewrites matching Sourcepoint URLs in HTML responses:

```html
<!-- Original -->
<script src="https://cdn.privacy-mgmt.com/wrapperMessagingWithoutDetection.js"></script>

<!-- Becomes -->
<script src="https://publisher.example.com/integrations/sourcepoint/cdn/wrapperMessagingWithoutDetection.js"></script>
```

If a publisher uses a Content Security Policy, `script-src` must allow the first-party Trusted Server host after rewriting. A policy that only allows `https://cdn.privacy-mgmt.com` can block the rewritten first-party script URLs.

## Response body rewriting

With `rewrite_sdk = true`, successful `GET` responses with status 200 and a JavaScript or HTML content type are eligible for body rewriting when `Content-Encoding` is absent or explicitly `identity`. JavaScript CDN URLs and privacy-manager HTML root-relative `src` / `href` assets are routed through the first-party proxy.

The input body limit is 5 MiB:

- Bodies at or below the limit are rewritten, including chunked or HTTP/2 responses without `Content-Length`.
- A declared `Content-Length` above the limit skips rewriting and leaves the body unchanged.
- If collection exceeds the limit, Trusted Server stops reading and returns `502 Bad Gateway`. This also applies when `Content-Length` understates the size. The partial body is discarded, not returned to the browser.
- Compressed responses, unsupported or malformed encoding headers, other content types, disabled rewriting, and ineligible methods or statuses do not collect the body for rewriting. Their bytes and encoding headers pass through unchanged.

On every adapter, upstream responses remain streaming until the bounded collector reads them. It reads at most 5 MiB of input plus the current transport chunk, but its buffer grows by doubling, so a body over 4 MiB occupies an 8 MiB allocation before rewriting adds its own bounded copies. Non-rewritten responses remain streaming.

Likely JavaScript and HTML paths, including `/mms/v2/get_site_data`, request `Accept-Encoding: identity`. Rewritten bodies discard the upstream `Content-Length` and `Content-Encoding`, and remove `Accept-Encoding` from `Vary`. Non-UTF-8 bodies pass through unchanged after bounded collection.

## Runtime Config Rewriting

Trusted Server also injects a `window._sp_` property trap that rewrites known Sourcepoint URL-bearing config fields (`baseEndpoint`, `mmsDomain`, `wrapperAPIOrigin`, `cmpOrigin`, and `metricUrl`). If Sourcepoint introduces another URL-bearing field and third-party `cdn.privacy-mgmt.com` requests remain after enabling this integration, report the missed field so it can be added to the trap.

## Client-Side Guard

Single-page apps often insert CMP scripts after the initial HTML response. The `sourcepoint` tsjs module installs a DOM insertion guard so dynamically inserted Sourcepoint script and preload URLs are rewritten to first-party paths before the browser fetches them.

## Consent capture

To capture consent without rewriting the publisher's existing CMP URLs:

```toml
[integrations.sourcepoint]
enabled = true
rewrite_sdk = false
```

The browser module observes the publisher's existing `__gpp` API. With API 1.1 it subscribes to events and reads callback `ping` snapshots only when `signalStatus` is `ready`. With API 1.0 it uses synchronous `ping` and `getGPPData`. It observes late SDK publication without polling, removes replaced listeners, and ignores superseded asynchronous reads. It does not install a CMP or infer permission from Sourcepoint's accept-all flags.

Actual applicable GPP signals become host-scoped, Secure, SameSite=Lax session cookies named `__gpp` and `__gpp_sid`. The `_ts_gpp_src=sp` marker identifies cookies maintained by this integration. A ready CMP with no usable GPP data, a failed GPP command or a removed API clears only Sourcepoint-owned mirrors. While the CMP is a stub, loading or not ready, the last mirrored decision stays in place. Cookies owned by another writer are not overwritten or cleared. The older localStorage formats remain a compatibility fallback only when no GPP API exists.

`__gpp_sid` mirrors `applicableSections` when every value is an integer in `-1..=65535`, including `-1` (no section applies) and `0` (not yet determined). When `applicableSections` is absent, empty, or contains invalid values, `__gpp_sid` is cleared rather than synthesized from `consentStrings`, so Trusted Server falls back to the decoded GPP header.

```mermaid
flowchart TD
    CMP[Publisher CMP readiness or choice event] --> Read[Read current GPP snapshot]
    Read --> Mirror[Update Sourcepoint-owned consent cookies]
    Mirror --> POST[With an identity graph, POST /_ts/consent with the same snapshot]
    POST --> Policy[Existing server consent and Geo policy]
    Policy --> Finalize[Finalize EC and persist authoritative withdrawal]
```

`POST /_ts/consent` requires a matching same-origin `Origin`. Behind a CDN that changes the host, the page's `Origin` does not match by default and every update gets `403`; see [CDN-fronted public origin](../fastly.md#cdn-fronted-public-origin). The endpoint accepts a bounded JSON snapshot containing `gppString` and at most 32 `applicableSections` (each section ID in `-1..=65535`), not identity or partner credentials. As on `POST /_ts/api/v1/ec`, every section the GPP string declares, its EU TCF string included, must decode, or the request gets `400`. Each request carries its own decision so a later cookie update cannot replace an intervening opt-out. It preserves other privacy inputs, including GPC. Missing GPP state is not fabricated into an opt-out or permission grant.

The endpoint never creates or recovers identities, ingests EIDs, or restores a revoked row. Creation occurs on eligible publisher navigation or an admitted EC POST after consent is available. This keeps an older grant response from recreating identity after withdrawal. Explicit withdrawal follows the existing server jurisdiction/consent policy and tombstones its stored identity. This compatibility endpoint does not issue identities. Explicit withdrawal expires the HttpOnly EC cookie on the same response as reconciliation, including when the tombstone write fails; it does not wait for a later document response.

Only `204` confirms processing; generic publisher `200` responses do not. Store absence or a failed withdrawal write returns `503`. Responses are private and no-store. Fastly uses its EC identity graph; native reconciliation requires native EC persistence. Adapters without an identity graph reserve the path and report failure rather than forwarding its payload to the publisher. Network failures are reported without logging consent values and can retry on a later CMP or focus event.

The browser module posts snapshots only when the deployment has an EC identity graph. Trusted Server sets `syncConsent` in `window.__tsjs_sourcepoint` from the adapter's record store, with no separate setting. Without an identity graph, such as on Cloudflare and Spin today, the module still mirrors consent cookies but sends no `/_ts/consent` request. A decision equal to the Sourcepoint-owned mirror the page request already carried is not re-sent, because that navigation already reconciled it; a failed update is retried on a later CMP or focus event. Reload already-open pages to load the new observer. Validate actual CMP readiness, same-tab opt-out, the backing tombstone, and EC expiry on the reconciliation response before treating withdrawal as verified.

## TCF Consent Mirror

On HTTPS publisher pages, the browser integration also listens to Sourcepoint's
TCF API. When the CMP has a settled GDPR decision and has not supplied
`euconsent-v2`, it mirrors the original TC string into the host-only session
cookie `__Host-ts-tcf`. Trusted Server prefers `euconsent-v2` when present and
otherwise decodes the mirror through its existing TCF consent rules. The
mirror is independent of GPP and does not create or change consent.

A grant can permit Edge Cookie issuance on the next eligible page navigation.
A later denial replaces the grant so subsequent requests can reconcile
withdrawal. The browser integration neither reloads the page nor issues an Edge
Cookie itself. In Prebid cookie forwarding modes, the selected TCF signal is
sent as `euconsent-v2` rather than using the bridge cookie name.

A second host-only session cookie, `__Host-ts-tcf-at`, records when the mirror
was last written. TC strings only record the day of a decision, so the browser
uses this marker to keep a tab that loaded earlier from replacing a newer
decision made in another tab. A user action on the page always replaces the
mirror. Trusted Server does not read the marker.

An `euconsent-v2` cookie takes precedence even when it differs from Sourcepoint's
live decision, including a withdrawal. If an earlier CMP or an older Sourcepoint
setup left one behind, the mirror removes itself and Trusted Server keeps
reading the leftover cookie. Debug logging reports the mismatch.

## Static assets and dynamic calls

Trusted Server sorts each proxied path into one of two classes.

- **Static assets** are paths under `/unified/` and paths ending in `.js`, `.mjs`, `.css`, `.png`, `.jpg`, `.jpeg`, `.gif`, `.svg`, `.webp`, `.ico`, `.woff`, `.woff2` or `.ttf`, ignoring case.
- **Dynamic calls** are every other path. They include Sourcepoint's APIs (`/wrapper/v2/*`, `/wrapper/tcfv2/*`, `/consent/*`, `/mms/*`) and the message and privacy-manager iframe documents such as `/index.html` and `/us_pm/index.html`. A path Trusted Server doesn't recognize counts as dynamic.

## Reader location

Sourcepoint decides whether GDPR applies, and which US state rules apply, from the location of the IP address that connects to it. Through the proxy, that address is the edge server's, not the reader's, so a reader could get the answer for the city of the edge server that served them. Sourcepoint ignores `X-Forwarded-For` and similar headers.

Trusted Server therefore appends Sourcepoint's `geoOverride` query parameter to every dynamic call. The value is `<country>-<region>` from Trusted Server's own geo lookup, for example `geoOverride=DE-BE` or `geoOverride=US-CA`. Trusted Server never adds it to static assets, so their cache keys stay shared.

- Outside the US, when the region is missing, not a 1 to 3 character code, or a placeholder that names no real region (`XX`, or `AOL` for AOL dial-up addresses), Trusted Server sends `XX` as the region, for example `DE-XX`. Sourcepoint ignores a value without a region, and `XX` keeps the country decision.
- For a US reader without a usable region, including a placeholder region, Trusted Server sends no `geoOverride` and logs at debug level. Sourcepoint applies no US rules at all to `US-XX`, while the edge server's address still gets US national rules. Sourcepoint then uses the state of the edge server rather than the reader's. The Cloudflare adapter supplies no region yet, so on Cloudflare this applies to every US reader.
- When there is no usable country, or the lookup fails, Trusted Server sends no `geoOverride`, logs a warning, and still proxies the request. Sourcepoint then decides from the edge server's address.
- When the browser's request already has a `geoOverride`, Trusted Server forwards it unchanged. Sourcepoint's wrapper sends one when the page URL has `_sp_geo_override=CC-RR`, Sourcepoint's location test parameter, so that test keeps working through the proxy. Trusted Server's own consent decisions don't use this value.

## Cookie Forwarding and Caching

Trusted Server forwards only Sourcepoint's documented cookie names upstream, plus the optional `auth_cookie_name` when configured. Unrelated publisher cookies are deliberately excluded so first-party application state is not leaked to Sourcepoint.

Dynamic calls skip the platform's cache, so one reader's answer is never served to another. Their responses always get `Cache-Control: no-store, private`, and Trusted Server removes `ETag`, `Last-Modified`, `Expires`, `Age` and edge-cache headers. This applies to every response relayed from Sourcepoint, whatever its status, including redirects and errors, and to rewritten JavaScript and HTML. Errors Trusted Server generates itself, such as an upstream timeout or a body too large to rewrite, are plain `502` responses and don't go through this policy.

Static assets use the platform's default cache.

- Responses that include `Set-Cookie` are forced to `Cache-Control: private, no-store`.
- Rewritten static JavaScript receives `public, max-age=<cache_ttl_seconds>`, replacing any upstream `Cache-Control`, unless the response sets cookies.
- Other successful static responses keep upstream `Cache-Control`. When upstream omits it, they use `private, max-age=0` if Sourcepoint cookies were forwarded, or `public, max-age=<cache_ttl_seconds>` otherwise.

## Notes

- This version scopes the integration to `cdn.privacy-mgmt.com`. Additional Sourcepoint domains (e.g., `geo.privacymanager.io`) can be added later if publishers require them.

## See Also

- [Integration Guide](/guide/integration-guide)
- [Integrations Overview](/guide/integrations-overview)
