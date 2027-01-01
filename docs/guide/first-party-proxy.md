# First-Party Proxy

Learn how Trusted Server proxies third-party assets through first-party domains to give the deployer control over routing, security, and ad performance.

## Overview

The First-Party Proxy system rewrites third-party URLs in ad creatives to route through your domain, providing:

- **First-Party Routing** - Rewritten asset requests route through your domain
- **EC ID Disclosure** - Default-off, explicit endpoint grants
- **Creative Rewrites** - Automatic HTML/CSS URL transformation
- **Click Tracking** - First-party click redirects
- **Content Security** - Validated, signed URLs prevent tampering

## Generated URL authority

Routes remain path-based, but URLs emitted into rewritten creatives and
`/first-party/sign` or `/first-party/proxy-rebuild` responses are absolute on
`[publisher].public_origin`, for example
`https://ads.publisher.example/first-party/proxy?...`. Existing root-relative
signed proxy and click inputs remain accepted. The publisher SSAT/page-bids
path retains its explicit request-origin override. See
[public origin configuration](/guide/configuration#public_origin) for the default
authority, EC cookie scope, and coordinated upgrade/rollback warning.

## How It Works

```mermaid
flowchart TD
  original["`Creative (Original) &lt;img src='tracker.example.com/pixel.gif' /&gt;`"]
  rewritten["Creative (Rewritten)<br/>&lt;img src='https://ads.publisher.example/first-party/proxy?<br/>tsurl=https://tracker.example.com/<br/>pixel.gif&amp;tstoken=abc123...' /&gt;"]
  server["Trusted Server<br/>1. Validate tstoken<br/>2. Evaluate endpoint and consent<br/>3. Proxy to tracker.example.com<br/>4. Return response"]

  original -->|Rewrite| rewritten -->|Browser Request| server
```

## Core Endpoints

Each endpoint answers only while the switch that runs it is on:

| Endpoint                                           | Switch                                                                                                                                |
| -------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------- |
| `/first-party/proxy`, `/first-party/sign`          | `[auction].rewrite_creatives = true`, the default                                                                                     |
| `/first-party/click`, `/first-party/proxy-rebuild` | click wrapping for auction creatives: `rewrite_clicks = true`, or `rewrite_creatives = true` with `rewrite_clicks` unset, the default |

While its switch is off, an endpoint returns `404` with the plain-text body
`This endpoint is turned off` and `Cache-Control: no-store, private`. See
[Route availability](/guide/api-reference#route-availability) and
[Auction Configuration](/guide/configuration#auction-configuration).

::: warning
Creatives already on a page keep their rewritten URLs. Once a switch is turned
off, they stop loading proxied assets or redirecting clicks.
:::

### `/first-party/proxy` - Signed Asset Proxy

Proxies third-party assets with automatic HTML/CSS rewriting.

For publisher-owned asset paths that should route directly to a configured origin without `tstoken`, use [Asset Routes](/guide/asset-routes). Asset routes support path-prefix matching, private S3 origins, and Fastly Image Optimizer profile tables.

The proxy does not serve service worker scripts. See [Service Workers](#service-workers).

**Request**:

```
GET /first-party/proxy?tsurl=https://example.com/ad.html&tstoken=signature
```

**Query Parameters**:

| Parameter  | Required | Description                                          |
| ---------- | -------- | ---------------------------------------------------- |
| `tsurl`    | Yes      | Base URL of the resource (without query params)      |
| `tstoken`  | Yes      | HMAC-SHA256 signature of the full URL                |
| `tsexp`    | No       | Unix timestamp expiration (30s default from signing) |
| _(others)_ | No       | Original query parameters from target URL            |

`tsurl` must come first and `tstoken` last, with the signed parameters between
them in their original order. `tsurl` must be the canonical base the signer
emits, with no query or fragment. Any other layout is rejected. See
[Proxy Signing](/guide/proxy-signing#signature-validation).

**Behavior**:

1. **Validates** the `tstoken` signature and fetch allowlist
2. **Evaluates** the current identity-endpoint policy before every upstream send.
   Removes reserved `ts-ec` query parameters unless the destination matches an
   explicit rule and a canonical existing cookie EC has current-request consent.
3. **Proxies** with fixed `User-Agent: TrustedServer/1.0`, client `Accept` and
   `Accept-Language` when valid/present, and supported normalized
   `Accept-Encoding`. Browser cookies, authorization, referrer, client IP, and
   other browser headers are not forwarded.
4. **Processes** response based on content type:
   - **HTML** (`text/html`) - Rewrites all URLs, returns `text/html`
   - **CSS** (`text/css`) - Rewrites `url()` values, returns `text/css`
   - **Images** - Detects pixels, sets `application/octet-stream` if missing
   - **Other** - Passthrough without modification
5. **Isolates** every response from the publisher origin with a sandbox CSP and
   `nosniff`. See [Response Isolation](#response-isolation).

**Example**:

Original URL:

```
https://tracker.example.com/pixel.gif?campaign=123&uid=abc
```

Signed proxy URL:

```
https://ads.publisher.example/first-party/proxy?
  tsurl=https://tracker.example.com/pixel.gif&
  campaign=123&
  uid=abc&
  tstoken=HmacSha256Signature
```

Final proxied request with the default empty identity policy:

```
https://tracker.example.com/pixel.gif?campaign=123&uid=abc
```

### `/first-party/click` - Click Redirects

Handles click tracking with first-party redirects.

**Request**:

```
GET /first-party/click?tsurl=https://advertiser.example.com/landing&tstoken=signature
```

**Query Parameters**: Same as `/first-party/proxy`

**Behavior**:

1. **Validates** the `tstoken` signature, which must be issued for the click
   endpoint. A `/first-party/proxy` or `/first-party/sign` URL whose path is
   rewritten to `/first-party/click` returns `403`.
2. **Appends** `ts-ec` only when the request has a canonical `ts-ec` cookie,
   current-request consent permits disclosure, and the target matches a
   [`[[proxy.identity_endpoints]]`](#default-off-endpoint-grants) grant
3. **Issues** 302 redirect to target (browser navigates directly)
4. **Logs** whether parameters were present, the matched grant, the disclosure
   reason and a redacted EC ID (only when disclosed), without target URLs,
   Referer or User-Agent

**Example**:

Click URL in creative:

```html
<a
  href="https://ads.publisher.example/first-party/click?
  tsurl=https://advertiser.example.com/buy&
  product=widget&
  tstoken=signature"
>
  Buy Now
</a>
```

With an existing cookie EC, current-request disclosure consent and a grant for
`https://advertiser.example.com/buy`, the server responds:

```
HTTP/1.1 302 Found
Location: https://advertiser.example.com/buy?product=widget&ts-ec=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.abc123
```

::: tip Click vs Proxy
Use `/first-party/click` for navigational links (anchors) since it avoids downloading content. Use `/first-party/proxy` for embedded resources (images, scripts, iframes) that need to be rendered inline.
:::

### `/first-party/sign` - URL Signing

Generates signed proxy URLs for dynamic use cases. Before signing, Trusted Server checks the parsed target host against `proxy.allowed_domains`. Protocol-relative targets inherit the signing request's scheme before this check.

**Request (GET)**:

```
GET /first-party/sign?url=https://example.com/resource.jpg
```

**Request (POST)**:

```json
POST /first-party/sign
{
  "url": "https://example.com/resource.jpg?param=value"
}
```

**Response**:

```json
{
  "href": "https://ads.publisher.example/first-party/proxy?tsurl=https://example.com/resource.jpg&param=value&tsexp=1234567890&tstoken=signature",
  "base": "https://example.com/resource.jpg"
}
```

**Response Fields**:

| Field  | Description                                  |
| ------ | -------------------------------------------- |
| `href` | Complete signed proxy URL ready to use       |
| `base` | Original base URL (without query parameters) |

A host excluded by `rewrite.exclude_domains`, or outside a non-empty `rewrite.include_domains`, returns `502`. The creative runtime treats it as a non-policy failure and loads the URL directly. These checks run before `proxy.allowed_domains`.

A valid host outside a non-empty allowlist returns `403 Forbidden`. The creative runtime treats this response as a policy rejection and does not assign the attempted raw image or iframe URL. Network failures, malformed success responses, and non-403 errors keep the existing direct-load fallback. An empty allowlist permits every valid host except a non-public IP literal; see [Proxy Allowlist](#proxy-allowlist).

This blocked-assignment behavior applies when the runtime intercepts a `src` setter or `setAttribute` call before native assignment. Markup inserted through `innerHTML` or `document.write` may begin a native load before the `MutationObserver` requests a signature. A later `403` does not retract that existing attribute.

**Expiration**:

- Default: 30 seconds from signing
- `tsexp` parameter included in signed URL, after the target's own parameters
- Validation fails after expiration; when several signed parameters are named
  `tsexp`, the last one is the expiry

**Example Usage**:

```javascript
// Client-side JavaScript dynamically signing URLs
fetch('/first-party/sign?url=' + encodeURIComponent(imageUrl))
  .then((r) => r.json())
  .then((data) => {
    img.src = data.href // Use signed URL
  })
```

### `/first-party/proxy-rebuild` - URL Modification

Re-signs an existing signed click URL after creative script adds or removes
query parameters. The original `tstoken` is validated before any change is
applied, and `tsurl`, `tstoken`, and `tsexp` may never be added or deleted.
The server processes `del` before `add`. To replace an ordinary parameter,
include its name in `del` and its new value in `add`.

JSON POST, GET navigation, and form-encoded POST navigation are supported,
differing only in transport and response.

**POST (JSON) — used by the click guard on a same-origin page**:

```
POST /first-party/proxy-rebuild
Content-Type: application/json

{
  "tsclick": "/first-party/click?tsurl=https%3A%2F%2Fexample.com%2F&product=A&tstoken=sig1",
  "add": { "variant": "red" },
  "del": ["product"]
}
```

| Field     | Required | Description                                                  |
| --------- | -------- | ------------------------------------------------------------ |
| `tsclick` | Yes      | The signed click URL, root-relative or absolute              |
| `add`     | No       | Object of parameters to add; keys must be absent after `del` |
| `del`     | No       | Array of parameter names to remove                           |

Responds `200` with the rebuilt URL and diagnostics:

```json
{
  "href": "https://ads.publisher.example/first-party/click?tsurl=https%3A%2F%2Fexample.com%2F&variant=red&tstoken=sig2",
  "base": "https://example.com/",
  "added": { "variant": "red" },
  "removed": ["product"]
}
```

**GET (query) — navigation recovery from an opaque-origin creative frame**:

```
GET /first-party/proxy-rebuild?tsclick=<url-encoded click>&add=<JSON object>&del=<JSON array>
```

| Parameter | Required | Description                                       |
| --------- | -------- | ------------------------------------------------- |
| `tsclick` | Yes      | URL-encoded signed click URL (not base64)         |
| `add`     | No       | URL-encoded JSON object, e.g. `{"variant":"red"}` |
| `del`     | No       | URL-encoded JSON array, e.g. `["product"]`        |

Responds `302` with the absolute rebuilt click URL in `Location`, on
`publisher.public_origin` or its `https://{publisher.domain}` fallback, with
`Cache-Control: no-store, private`. The browser continues to
`/first-party/click`, which then redirects to the advertiser.

**Form-encoded POST (navigation, no URL length limit)**: a `POST` carrying
`Content-Type: application/x-www-form-urlencoded` with the same fields is also
treated as a navigation and answered with the `302`. The click guard uses it
when the GET URL would exceed the platform's request-URL limit (Fastly Compute
rejects request URLs over 8192 bytes before the handler runs), which a long
signed click can do once nested inside another query string.

Creative iframes are sandboxed without `allow-same-origin`, giving them an
opaque origin whose `fetch` to this endpoint is cross-origin (`Origin: null`)
and blocked by CORS. The navigation forms exist for that case: navigations are not
subject to CORS, so the click guard navigates instead of fetching. Both forms
apply identical validation.

::: warning Use Cases
This endpoint is designed for advanced scenarios like A/B testing where you need to modify URLs without re-signing from scratch. Most implementations won't need this.
:::

## URL Signing & Validation

Trusted Server signs proxy and click URLs using the publisher `proxy_secret`. Signed URLs include a `tstoken` and may include `tsexp` for expiration. Each signature is bound to the endpoint it was issued for: a proxy URL does not validate on `/first-party/click`, and a click URL does not validate on `/first-party/proxy`.

For the detailed signing algorithm, validation steps, and security notes, see [Proxy Signing](/guide/proxy-signing).

## Content Type Handling

### HTML Rewriting

**Triggers**: Response `Content-Type: text/html`

**Process**:

1. Parse HTML with streaming processor
2. Rewrite absolute URLs to `/first-party/proxy` or `/first-party/click`
3. Preserve relative URLs unchanged
4. Sign all rewritten URLs with `tstoken`
5. Return as `text/html; charset=utf-8`

**Rewritten Elements**: See [Creative Processing](/guide/creative-processing) for full list.

### CSS Rewriting

**Triggers**: Response `Content-Type: text/css`

**Process**:

1. Parse CSS for `url(...)` values
2. Rewrite absolute URLs to `/first-party/proxy`
3. Sign URLs with `tstoken`
4. Return as `text/css; charset=utf-8`

**Example**:

```css
/* Original */
.banner {
  background: url(https://cdn.example.com/bg.jpg);
}

/* Rewritten */
.banner {
  background: url(https://ads.publisher.example/first-party/proxy?tsurl=https://cdn.example.com/bg.jpg&tstoken=sig);
}
```

### Image Handling

**Triggers**:

- Response `Content-Type` starts with `image/`, OR
- Request `Accept` header contains `image/`

**Process**:

1. Set `Content-Type: application/octet-stream` if missing
2. Detect likely pixels with heuristics:
   - `Content-Length` ≤ 256 bytes
   - URL contains `/pixel`, `/p.gif`, `/1x1`, `/track`
3. Log pixel detection (no response alteration)
4. Passthrough image data

**Logging**:

```
proxy: likely pixel detected size=43
```

### Passthrough (Other Types)

**Triggers**: Any other `Content-Type`

**Process**:

- Forward response without modification
- Preserve original `Content-Type`
- No HTML/CSS/URL rewriting
- Useful for: JSON, JavaScript, binary files, etc.

## Redirect Handling

The proxy automatically follows HTTP redirects:

**Supported Status Codes**:

- `301` - Moved Permanently
- `302` - Found
- `303` - See Other (switches to GET)
- `307` - Temporary Redirect
- `308` - Permanent Redirect

**Behavior**:

1. Follow up to **4 redirect hops** through EdgeZero's redirect follower,
   checking fetch permission before each send.
2. Check each redirect target before it is followed. A non-HTTPS target on a
   route that requires HTTPS fails with `403`, a target without a host fails
   with `502`, and a host outside `proxy.allowed_domains` fails with `403`. A
   target whose scheme is neither `http` nor `https` is not followed, and its
   redirect response is returned.
3. Independently re-evaluate each destination's identity grant; permission for
   one recipient does not authorize the next.
4. Remove carried or echoed reserved EC parameters and append exactly one
   authorized EC only when the next destination and current request qualify.
5. Send `301`, `302`, and `303` hops as a bodiless `GET` (a `HEAD` stays
   `HEAD`); `307` and `308` keep the method and body. A `301` or `302` that
   answers a method other than `GET`, `HEAD`, or `POST` is returned, not
   followed. Every hop sends the same approved headers.
6. Give each hop the request's own timeout, 15 s for a buffered response or 60 s
   for a streamed one, and the whole chain a 60 s deadline.
7. Strip `Authorization` and `Cookie` on a hop to another origin.
8. Fail a `Location` that carries userinfo with `502 Bad Gateway`.
9. Log each hop at `debug` without its query, and log a warning when a redirect
   response is returned instead of followed.
10. On the creative route, reject any terminal 3xx carrying a retained normalized `Location` with
    `502`, without exposing that header to the browser. This includes exhausted
    limits and redirect responses returned instead of followed.

Creative targets containing URL credentials are rejected. A 3xx without
`Location` is returned without creating a browser navigation. At the current
EdgeZero pin, the follower does not expose original Location evidence after
response normalization. A Location removed by the SDK can therefore produce a
headerless terminal 3xx instead of 502; the removed header never reaches the browser.
Rejecting from original evidence is deferred until the SDK preserves that evidence
through its response API. Click redirects retain their separate existing navigation behavior.

## EC ID Disclosure

### Default-off endpoint grants

An empty or omitted `proxy.identity_endpoints` grants no EC disclosure, on
creative fetches or on click redirects. Images, CSS, scripts, iframe HTML and
click landing pages receive no automatic EC merely because they are proxied or
wrapped. File extensions and pixel detection do not grant identity. Fetch
permission remains separate: empty `allowed_domains` permits valid hosts other
than non-public IP literals, while empty `identity_endpoints` denies identity
everywhere.

Configure only reviewed HTTPS origin/path destinations:

```toml
# Default off: leave these entries absent until explicitly approved.
# [[proxy.identity_endpoints]]
# id = "impression-delivery"
# origin = "https://measurement.example.com"
# path_exact = "/events/impression"
#
# [[proxy.identity_endpoints]]
# id = "identity-api"
# origin = "https://identity.example.com"
# path_prefix = "/v1/identity/"
```

A matching endpoint still needs fetch permission. It always bypasses the
platform's upstream cache, including when identity is missing or withheld, so
an event is still fetched without EC. Once any hop visits an identity endpoint,
the final response is `Cache-Control: private, no-store`, including subsequent
resource hops and failures. All creative-route errors are private/no-store.

### Existing cookie and current consent

Disclosure requires a canonical valid existing `ts-ec` cookie, unexpired consent,
no GPC, and both the existing jurisdiction-based EC creation decision and EID
persistence decision. When TCF applies, effective Purpose 1 and Purpose 4 must
permit persistence after signal conflict handling. Unknown jurisdiction, required
missing/undecodable signals, undecoded TCF in proxy mode, explicit opt-out,
expiry, denied Purpose 4, or GPC withhold EC. Known non-regulated requests
without signals follow the existing creation/persistence decisions.

The creative proxy ignores raw `x-ts-ec`, never falls back to it, and does not
generate missing identity, refresh cookies, or perform identity-store I/O for
this disclosure decision. Existing adapter-owned withdrawal and marker
finalization remains authoritative; for example, Fastly may expire TS cookies
or tombstone a withdrawn record. Withholding alone does not delete a retained EC.

### Reserved query parameters

At every send, all reserved `ts-ec` pairs are removed, including values already
in the signed URL or echoed in a redirect. A matching, eligible request receives
exactly one canonical value. Query keys are percent-decoded once for reserved
matching: `ts%2Dec` is reserved, `TS-EC` is different, and nested encoding is not
recursively decoded. Unrelated query components are preserved at the authenticated
reconstructed-target/redirect boundary; signing may already have normalized the
initial query. A vendor signature covering a stripped EC parameter can break;
retaining forbidden EC is not a compatibility workaround.

### Click ID forwarding

::: warning One grant covers fetches and clicks
A `[[proxy.identity_endpoints]]` grant applies to creative fetches and click
redirects alike. When a click discloses the EC, the 302 `Location` URL
contains it. The URL can appear in browser history and, depending on referrer
policy, in the `Referer` header of subsequent requests. The landing host can
also copy the EC into another redirect. Grant only landing pages approved to
receive the EC that way.
:::

`/first-party/click` and click rebuild retain their navigation and no-store
behavior. Click redirects use the same endpoint grants and the same canonical
cookie EC as creative fetches. Grants do not enable query EC on managed
integration assets or change intentional identity in integration payloads, and
`proxy.allowed_domains` does not constrain click redirects.

Click redirects forward an existing cookie EC ID when current-request consent
permits disclosure and the target matches a grant, for example:

```toml
[[proxy.identity_endpoints]]
id = "landing"
origin = "https://advertiser.example.com"
path_exact = "/"
```

```html
<a
  href="https://ads.publisher.example/first-party/click?tsurl=https%3A%2F%2Fadvertiser.example.com%2F&tstoken=sig"
></a>
```

With disclosure consent, the redirect includes the ID:

```
302 Found
Location: https://advertiser.example.com/?ts-ec=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.abc123
```

::: tip Forwarding Conditions
Click redirects forward EC IDs only when the request carries a canonical `ts-ec`
cookie, the target matches an identity endpoint grant, and the current request
permits both EC use and EID disclosure. The `x-ts-ec` request header is never
forwarded. Grant matching is the same as for creative fetches: HTTPS only, no
userinfo, and no percent-escaped paths. TCF requires Purposes 1
and 4 where applicable; expired consent, GPC, applicable US opt-outs and unknown
jurisdiction block disclosure. Consent at the time the EC was issued is not
sufficient.

US opt-outs here apply under the same jurisdiction and consent rules as EC
creation; see the [Consent Model](/guide/edge-cookies#consent-model).

When disclosure is denied or no grant matches, the redirect preserves the
validated signed target and its existing query without appending an EC ID. A
`ts-ec` value already embedded in that signed target is preserved too; this
click gate controls insertion of the request's EC, not arbitrary tracking
parameters supplied by the creative. When the request's EC is disclosed, it
replaces any embedded `ts-ec`.
:::

## Configuration

### Publisher Settings

Configure proxy behavior in `trusted-server.toml`:

```toml
[publisher]
domain = "publisher.example"
cookie_domain = ".publisher.example"
origin_url = "https://origin.publisher.example"
proxy_secret = "publisher_proxy_secret"
```

`proxy_secret` is the key name in the Trusted Server secret store. Provision a
high-entropy value of at least 32 characters under `publisher_proxy_secret`.

### Asset Routes

Use `[[proxy.asset_routes]]` when a first-party path prefix should proxy directly to another asset origin.

```toml
[[proxy.asset_routes]]
prefix = "/assets/"
origin_url = "https://assets.example.com"
```

Asset routes are intended for publisher-owned paths, not third-party creative URLs. They support optional path rewrites, private S3 origin signing, and Fastly Image Optimizer metadata. See [Asset Routes](/guide/asset-routes) for full configuration and operational guidance.

### Proxy Allowlist

Restrict target hosts for signing and proxy fetching via the `[proxy]` section:

```toml
[proxy]
allowed_domains = [
  "assets.example.com",  # Exact match
  "*.cdn.example.com",   # Wildcard: cdn.example.com and all subdomains
]
```

**Semantics**: Trusted Server checks `allowed_domains` before `/first-party/sign` mints a token, before `/first-party/proxy` fetches the initial target, and before it follows each HTTP redirect (301/302/303/307/308). If the parsed target host does not match a pattern, Trusted Server blocks the operation with a 403 error.

**Wildcard matching**:

| Pattern              | Matches                                                            | Does not match           |
| -------------------- | ------------------------------------------------------------------ | ------------------------ |
| `assets.example.com` | `assets.example.com`                                               | `sub.assets.example.com` |
| `*.cdn.example.com`  | `cdn.example.com`, `static.cdn.example.com`, `a.b.cdn.example.com` | `evil-cdn.example.com`   |

- The `*` prefix matches the base domain and any subdomain at any depth.
- Matching is case-insensitive; entries are normalized to lowercase on startup.
- The wildcard requires a dot boundary. `*.example.com` does **not** match `evil-example.com`.
- A bare `"*"` entry is **not** valid and will be removed at startup with a warning. Use an empty list for open mode.

:::note Unicode / Internationalized Domain Names
Matching uses ASCII case-folding (`to_ascii_lowercase`). Internationalized domain names in Punycode form, such as `xn--bcher-kva.example.com`, are matched literally. The Unicode label and its Punycode equivalent are different strings, so add the Punycode form to `allowed_domains` when needed.
:::

**Default behavior**: When `allowed_domains` is omitted or empty, every valid host is permitted for signing, the initial fetch, and redirects, except an IP-literal host that is not publicly routable, such as a loopback, private or link-local address. Host names are not resolved, so Trusted Server does not refuse a name whose DNS points at such an address. This default exists for development convenience and **must be overridden in production**, especially on Axum and self-hosted Spin, where the proxy fetches from inside your network.

::: danger Production Recommendation
Always set `allowed_domains` explicitly in production deployments. Without an allowlist, clients can sign and fetch valid URLs for arbitrary hosts, including redirect targets.

```toml
[proxy]
allowed_domains = [
  "assets.example.com",
  "*.cdn.example.com",
]
```

:::

### URL Rewrite Host Lists

Exclude specific domains from rewriting:

```toml
[rewrite]
exclude_domains = [
  "*.cdn.example.com",      # Wildcard pattern
  "first-party.example.com" # Exact match
]
```

URLs matching these patterns will NOT be rewritten to `/first-party/proxy`.

Limit asset rewriting to listed hosts:

```toml
[rewrite]
include_domains = ["assets.example.com", "*.img.example.com"]
```

When `include_domains` is non-empty, only asset URLs on matching hosts are
rewritten. `exclude_domains` wins when a host matches both lists, and
click-through links ignore `include_domains`.

### Streaming vs Buffered

Control whether responses are streamed or buffered:

```rust
// Integration code example
ProxyRequestConfig::new(url)
    .with_streaming()
```

**Streaming** (buffered rewrites disabled):

- Preserves origin compression (gzip/brotli)
- Lower memory usage
- No HTML/CSS URL rewriting
- Best for: large files, images, videos

**Buffered** (default):

- Enables HTML/CSS rewriting while `[auction].rewrite_creatives = true`; otherwise HTML and CSS pass through unchanged
- Decompresses response
- Higher memory usage
- Best for: ad creatives, landing pages

## Performance Optimization

### Compression

**Buffered Mode**:

- Decompresses origin response
- Processes content
- Returns uncompressed (Fastly can re-compress)

**Streaming Mode**:

- Preserves origin `Content-Encoding`
- No decompression/recompression overhead
- Passes through gzip/brotli/deflate

### Caching

Unmatched resources use the platform-default upstream cache policy and preserve
origin cache policy, including `Vary`, private/no-store directives, and applicable
validators. Identical static URLs across readers allow ordinary cache sharing,
but do not guarantee it: origin freshness, `Vary`, response headers, and platform
behavior still determine cacheability. The proxy does not force public caching.

Every identity-endpoint send uses upstream bypass, even without EC. Once visited,
the chain's final response remains private/no-store; validators, expiry/age, and
edge-cache directives are removed, and terminal privacy is reasserted after late
response-header changes. This cannot control caching or deduplication inside the
recipient's own service.

### Header Forwarding

Creative fetches use the same fixed resource profile on every hop:

| Header                                              | Behavior                          |
| --------------------------------------------------- | --------------------------------- |
| `User-Agent`                                        | Fixed `TrustedServer/1.0`         |
| `Accept`, `Accept-Language`                         | Valid client values when present  |
| `Accept-Encoding`                                   | Supported normalized encoding set |
| `Cookie`, `Authorization`, `x-ts-ec`                | Never forwarded                   |
| `Referer`, `X-Forwarded-For`, other browser headers | Never forwarded                   |

Origins depending on browser UA, referrer, or client IP need migration testing.
This profile does not promise anonymity: negotiation headers and vendor identity
already present elsewhere in a URL may identify a reader. Creative responses
strip upstream `Set-Cookie`, `Strict-Transport-Security`, `Clear-Site-Data`, and
CORS grants, and they add the sandbox `Content-Security-Policy` and
`X-Content-Type-Options: nosniff` described in
[Response Isolation](#response-isolation). An identity rule does not enable CORS. A separate stricter readable
asset capability is future work under #982; it is not part of this policy.

## Error Handling

### Common Errors

For the following signing errors, the response body is always
`An internal error occurred`. Check the server logs for the specific reason.

**Invalid Signature (403 Forbidden)**:

**Solutions**:

- Verify `proxy_secret` matches signing configuration
- Check URL reconstruction includes all parameters in correct order
- Use each signed URL on the endpoint it was issued for: proxy and
  `/first-party/sign` URLs only on `/first-party/proxy`, click URLs only on
  `/first-party/click` and `/first-party/proxy-rebuild`
- Ensure no URL encoding issues

**Expired URL (502 Bad Gateway)**:

**Solutions**:

- URLs signed with `/first-party/sign` expire in 30s
- Re-sign URL if needed
- Check client/server clock sync

**Missing or Malformed Parameters (502 Bad Gateway)**:

**Solutions**:

- Ensure `tsurl` is the first parameter and `tstoken` the last
- Use the signed URL exactly as issued; do not move parameters into `tsurl`
- Verify URL encoding is correct

**Endpoint Turned Off**:

```
HTTP 404 Not Found
This endpoint is turned off
```

**Solutions**:

- Turn on the endpoint's switch: `[auction].rewrite_creatives` for `/first-party/proxy` and `/first-party/sign`, click wrapping for `/first-party/click` and `/first-party/proxy-rebuild` (see [Core Endpoints](#core-endpoints))
- Expect it for creatives served before the switch was turned off

### Redirect Limit

A terminal 3xx with a retained normalized `Location`, including one left after
the four-hop limit, returns `502` with private/no-store and no browser redirect.
An SDK-filtered Location can instead leave a headerless 3xx, as described under
[redirect handling](#redirect-handling). The proxy logs
`returning an unfollowed redirect response: LimitReached` when the limit stops
the chain. Reduce the origin's redirect chain and check every destination's
fetch permission.

## Inspect policy and migrate

Use inventory URLs to inspect the effective policy without sending a request:

```bash
ts config proxy explain https://measurement.example.com/events/impression --json --app-config trusted-server.toml --manifest edgezero.toml --no-env
```

`--app-config` chooses the local file; otherwise `<app.name>.toml` is resolved
beside `--manifest` (default `edgezero.toml`). Environment overlays apply unless
`--no-env` is set, using the existing app-config loader semantics. Explain shares
the runtime evaluator and performs no URL fetch, writes, or publication. It takes
no EC or consent cookie; `identity_eligibility: "conditional"` means a rule
matches, not that any reader has consent. JSON version 1 reports fetch permission,
rule ID, identity eligibility, headers, upstream/downstream cache policy, and
redirect handling without echoing URL queries/fragments. Allowed and blocked
decisions exit 0; malformed input or invalid configuration exits nonzero.

::: warning Click-only grants
`explain` evaluates a URL as a creative fetch, so it applies
`proxy.allowed_domains` first. For a grant whose host is outside
`allowed_domains`, it reports no rule, although `/first-party/click`, which
ignores `allowed_domains`, still discloses the EC to that grant's landing
pages.
:::

Validate reviewed grants with `ts config validate` before publishing them.
Audit observations are advisory and never automatically create identity grants.
See [identity endpoint configuration](/guide/configuration#proxy-identity-endpoints)
for matching and validation rules.

Deploy new binaries first, then publish endpoint configuration. An old config
immediately receives default-off disclosure and the new header/redirect behavior
on a new binary. Empty endpoint lists are omitted from stored JSON; older
binaries reject a nonempty field. The binary-first interval withholds identity;
use a separately configured blue/green service if that gap is unacceptable.
Avoid mixing different disclosure behavior in one traffic pool.

For rollback, first publish an old-compatible config without the field, then
roll back binaries. An old binary restores the old forwarding/header behavior,
which is a privacy regression requiring an operator decision.

Previously signed URLs reaching TS use the current policy on every fetch and
click; removing a rule revokes future EC disclosure without re-signing.

Signed URLs are bound to their endpoint, and that binding is a hard cutover:
URLs minted by a binary without it, including `data-tsclick` values sent to
`/first-party/proxy-rebuild`, return `403` on a binary with it, and the
reverse. During a rolling or canary deploy, old and new binaries reject each
other's signed URLs in both directions, so keep them in separate traffic pools
or limit the overlap to the rollout itself. Purge relevant shared
cache entries at activation where cached responses could skip evaluation. Server
changes cannot retract browser-held responses; bound rollout expectations by
existing TTLs. Immediate reevaluation needs a separately reviewed signed-URL
version/cache-busting transition.

## Security Considerations

### Token Security

**Do**:
✅ Use cryptographically strong `proxy_secret` (32+ bytes random)  
✅ Rotate secrets periodically  
✅ Validate expiration on all requests  
✅ Use constant-time comparison for signatures

**Don't**:
❌ Expose `proxy_secret` in client-side code  
❌ Reuse secrets across environments  
❌ Accept unsigned URLs  
❌ Skip validation for "trusted" domains

### URL Injection Prevention

Signed URLs prevent injection attacks:

```
Attacker tries:
  /first-party/proxy?tsurl=https%3A%2F%2Funtrusted.example.com%2F&tstoken=forged

Trusted Server:
  1. Computes expected token for https://untrusted.example.com/
  2. Compares with provided token
  3. Rejects if mismatch (403 Forbidden)
```

### Response Isolation

`/first-party/proxy` serves upstream responses from the publisher's own origin.
To keep a proxied document from running with that origin's cookies, storage,
and same-origin requests, every proxied response, upstream errors included,
carries two headers:

- `Content-Security-Policy: sandbox allow-forms allow-popups allow-popups-to-escape-sandbox allow-scripts allow-top-navigation-by-user-activation`.
  The policy has no `allow-same-origin`, so a proxied HTML, SVG, or other
  document runs in an opaque origin, whether it is opened directly or embedded
  by an unsandboxed frame. The tokens match the sandbox of the creative frames
  the runtime renders. The header is appended and never replaces an upstream
  policy; the browser enforces each policy, so an upstream policy can only
  tighten the result. Images, scripts, stylesheets, and fonts loaded as
  subresources ignore it.
- `X-Content-Type-Options: nosniff`, replacing any upstream value. The browser
  refuses a proxied script or stylesheet whose `Content-Type` is wrong or
  missing, such as JavaScript served as `text/plain`. In a creative frame,
  Chromium also refuses an image served as `text/plain` or `application/json`,
  and Firefox one served as `application/json`. This applies to ordinary
  `/auction` creatives too, so origins must label their resources correctly.

Operator `[response_headers]` and integration request filters cannot remove
either header. They may still replace an upstream `Content-Security-Policy`.
Integration proxies, such as Google Tag Manager, and [Asset Routes](/guide/asset-routes)
serve publisher-approved content and do not get these headers. Neither do
Trusted Server's own answers, such as the `403` for a rejected signature or the
`404` while the endpoint is off, so check for them with a valid signed URL.

A proxied document therefore has the same limits as a sandboxed creative
frame:

- CORS-mode subresources it loads from `/first-party/proxy`, such as
  `@font-face` fonts, module scripts, and `fetch`, fail.
- Scripts cannot reach `window.top` or `window.parent`.
- Only a user click can navigate the top page. In a nested frame, a `_parent`
  link to a cross-origin parent that is not the top page is blocked.
- Requests from an opaque origin are cross-site, so Chromium and Firefox leave
  `SameSite=Lax` cookies such as `ts-ec` off the resources the document loads
  and off clicks that stay in its frame. Identity endpoints and those click
  redirects then get no EC. A click that navigates the top page or opens a new
  tab still sends the cookie.

The proxy normally keeps the origin's cache policy, so a copy that a browser or
shared cache stored before you upgraded to a release with these headers does not
have them until it expires. Purge any shared cache in front of Trusted Server
after upgrading.

### Service Workers

`/first-party/proxy` and [Asset Routes](/guide/asset-routes) do not serve
service worker scripts. When the proxy is enabled and any required
authentication succeeds, a service worker script request gets a private,
non-cacheable `403` before any proxy fetch. The `Service-Worker: script` header,
which browsers send only for the script being registered, triggers the refusal.
Ordinary scripts still load, including those a publisher service worker imports.

Responses on these routes never carry `Service-Worker-Allowed`, even when an
operator sets it in `[response_headers]`, and their `Vary` covers
`Service-Worker`.

On rollout, purge older cached proxy and asset responses. Forward the
`Service-Worker` request header and honor `Vary` so caches keep ordinary scripts
separate from worker requests. The server cannot identify a worker fetch if an
intermediary removes that header. These protections do not unregister existing
workers.

### Content Security

**Automatic Protection**:

- HTML/CSS rewriting routes URLs through signed first-party endpoints
- Data URIs are skipped (`data:`, `javascript:`, `blob:`)
- Protocol validation (only `http://` and `https://`)

**Considerations**:

- Origin content is still served (validate trusted sources)
- Streaming mode bypasses HTML inspection
- Enable CSP headers for additional protection. A configured
  `Content-Security-Policy` or `X-Content-Type-Options` in `[response_headers]`
  cannot remove the `/first-party/proxy` sandbox or `nosniff`; see
  [Response Isolation](#response-isolation)

## Monitoring & Debugging

### Logging

Creative policy diagnostics use endpoint ID, normalized origin/path, and decision
reason. They omit EC, cookies, query strings, and complete final URLs. This is a
creative-route logging boundary, not repository-wide log redaction.

The click redirect log line is
`redirect params_present=<bool> rule=… disclosure=<reason> ec_id=<redacted>`.
`rule` names the matched grant even when no EC is disclosed, or is `(none)`
when no grant matches. `disclosure` is
`Eligible`, `ConsentWithheld` or `NoCanonicalCookie`, and `ec_id` is set only
when `ts-ec` was appended. It omits target URLs, Referer, User-Agent and the
full EC ID.

### Diagnostic Headers

Add custom headers for debugging:

```toml
[response_headers]
X-Proxy-Mode = "rewrite"
X-Debug-Build = "canary"
```

### Metrics to Track

**Key Metrics**:

- Proxy request count (total)
- Signature validation failures (rate)
- Redirect hops (average/max)
- Response time (p50/p95/p99)
- Content type distribution
- Pixel detection rate

## Next Steps

- Learn about [Creative Processing](/guide/creative-processing) for HTML rewriting details
- Review [Edge Cookies](/guide/edge-cookies) for identity management
- Set up [Configuration](/guide/configuration) for your deployment
- Explore [Integration Guide](/guide/integration-guide) for custom integrations
