# First-Party Proxy

Learn how Trusted Server proxies third-party assets through first-party domains to give the deployer control over routing, security, and ad performance.

## Overview

The First-Party Proxy system rewrites third-party URLs in ad creatives to route through your domain, providing:

- **First-Party Routing** - Rewritten asset requests route through your domain
- **EC ID Forwarding** - Controlled identity propagation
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
  server["Trusted Server<br/>1. Validate tstoken<br/>2. Append ts-ec<br/>3. Proxy to tracker.example.com<br/>4. Return response"]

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

**Request**:

```
GET /first-party/proxy?tsurl=https://example.com/ad.html&tstoken=signature
```

**Query Parameters**:
| Parameter | Required | Description |
|-----------|----------|-------------|
| `tsurl` | Yes | Base URL of the resource (without query params) |
| `tstoken` | Yes | HMAC-SHA256 signature of the full URL |
| `tsexp` | No | Unix timestamp expiration (30s default from signing) |
| _(others)_ | No | Original query parameters from target URL |

**Behavior**:

1. **Validates** the `tstoken` signature against reconstructed URL
2. **Appends** `ts-ec` query parameter (if available)
3. **Proxies** request to target URL with forwarded headers:
   - `User-Agent`
   - `Accept`
   - `Accept-Language`
   - `Accept-Encoding`
   - `Referer`
   - `X-Forwarded-For`
4. **Processes** response based on content type:
   - **HTML** (`text/html`) - Rewrites all URLs, returns `text/html`
   - **CSS** (`text/css`) - Rewrites `url()` values, returns `text/css`
   - **Images** - Detects pixels, sets `application/octet-stream` if missing
   - **Other** - Passthrough without modification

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

Final proxied request:

```
https://tracker.example.com/pixel.gif?campaign=123&uid=abc&ts-ec=xyz
```

### `/first-party/click` - Click Redirects

Handles click tracking with first-party redirects.

**Request**:

```
GET /first-party/click?tsurl=https://advertiser.example.com/landing&tstoken=signature
```

**Query Parameters**: Same as `/first-party/proxy`

**Behavior**:

1. **Validates** the `tstoken` signature
2. **Appends** `ts-ec` parameter to target URL
3. **Issues** 302 redirect to target (browser navigates directly)
4. **Logs** click metadata:
   - Target URL base (`tsurl`)
   - Whether parameters were present
   - Full reconstructed URL
   - Referer, User-Agent
   - EC ID (if available)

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

User clicks → Server responds:

```
HTTP/1.1 302 Found
Location: https://advertiser.example.com/buy?product=widget&ts-ec=xyz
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
  "href": "https://ads.publisher.example/first-party/proxy?tsurl=https://example.com/resource.jpg&param=value&tstoken=signature&tsexp=1234567890",
  "base": "https://example.com/resource.jpg"
}
```

**Response Fields**:
| Field | Description |
|-------|-------------|
| `href` | Complete signed proxy URL ready to use |
| `base` | Original base URL (without query parameters) |

A host excluded by `rewrite.exclude_domains`, or outside a non-empty `rewrite.include_domains`, returns `502`. The creative runtime treats it as a non-policy failure and loads the URL directly. These checks run before `proxy.allowed_domains`.

A valid host outside a non-empty allowlist returns `403 Forbidden`. The creative runtime treats this response as a policy rejection and does not assign the attempted raw image or iframe URL. Network failures, malformed success responses, and non-403 errors keep the existing direct-load fallback. An empty allowlist permits every valid host.

This blocked-assignment behavior applies when the runtime intercepts a `src` setter or `setAttribute` call before native assignment. Markup inserted through `innerHTML` or `document.write` may begin a native load before the `MutationObserver` requests a signature. A later `403` does not retract that existing attribute.

**Expiration**:

- Default: 30 seconds from signing
- `tsexp` parameter included in signed URL
- Validation fails after expiration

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

JSON POST, GET navigation, and form-encoded POST navigation are supported,
differing only in transport and response.

**POST (JSON) — used by the click guard on a same-origin page**:

```
POST /first-party/proxy-rebuild
Content-Type: application/json

{
  "tsclick": "/first-party/click?tsurl=https%3A%2F%2Fexample.com&product=A&tstoken=sig1",
  "add": { "variant": "red" },
  "del": ["product"]
}
```

| Field     | Required | Description                                              |
| --------- | -------- | -------------------------------------------------------- |
| `tsclick` | Yes      | The signed click URL, root-relative or absolute          |
| `add`     | No       | Object of parameters to add; keys must not already exist |
| `del`     | No       | Array of parameter names to remove                       |

Responds `200` with the rebuilt URL and diagnostics:

```json
{
  "href": "https://ads.publisher.example/first-party/click?tsurl=https%3A%2F%2Fexample.com&variant=red&tstoken=sig2",
  "base": "https://example.com",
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

Trusted Server signs proxy and click URLs using the publisher `proxy_secret`. Signed URLs include a `tstoken` and may include `tsexp` for expiration.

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
proxy: likely pixel detected size=43 url=https://tracker.example.com/p.gif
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

1. Follow up to **4 redirect hops**
2. Re-apply `ts-ec` on each hop
3. Switch to `GET` after `303` response
4. Log when redirect limit reached
5. Preserve request headers across hops

**Example Flow**:

```
Request: /first-party/proxy?tsurl=https://short.link&tstoken=sig
  → 302 to https://cdn.example.com/ad.html
  → 200 with HTML content
  → Rewrite HTML and return
```

## EC ID Propagation

### Automatic Forwarding

When proxying, Trusted Server automatically appends the `ts-ec` parameter:

**Source Priority**:

1. `ts-ec` cookie
2. Generate new ID if missing

**Example**:

```
Original request to proxy:
  /first-party/proxy?tsurl=https://tracker.example.com/pixel.gif&tstoken=sig
  Cookie: ts-ec=user123

Proxied backend request:
  https://tracker.example.com/pixel.gif?ts-ec=user123
```

### Redirect Propagation

EC IDs are re-applied on **every redirect hop**:

```
/first-party/proxy?tsurl=https://redirect1.com&tstoken=sig
  → https://redirect1.com?ts-ec=user123
  → 302 to https://redirect2.com
  → https://redirect2.com?ts-ec=user123
  → 302 to https://final.com
  → https://final.com?ts-ec=user123
  → 200 response
```

This ensures downstream endpoints receive consistent IDs even through redirect chains.

### Click ID Forwarding

Click redirects also forward EC IDs:

```html
<a
  href="https://ads.publisher.example/first-party/click?tsurl=https%3A%2F%2Fadvertiser.example.com%2F&tstoken=sig"
></a>
```

User clicks → redirect includes ID:

```
302 Found
Location: https://advertiser.example.com?ts-ec=user123
```

::: tip Forwarding Conditions
EC IDs are only forwarded when:

1. Consent rules permitted the EC ID to be issued (issuance is gated per jurisdiction)
2. ID exists in request (header/cookie)
3. Integration hasn't disabled forwarding (`forward_ec_id: false`)
   :::

## Configuration

### Publisher Settings

Configure proxy behavior in `trusted-server.toml`:

```toml
[publisher]
domain = "publisher.com"
cookie_domain = ".publisher.com"
origin_url = "https://origin.publisher.com"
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

**Default behavior**: When `allowed_domains` is omitted or empty, every valid host is permitted for signing, the initial fetch, and redirects. This default exists for development convenience and **must be overridden in production**.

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
  "*.cdn.trusted.com",      # Wildcard pattern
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
    .with_streaming()  // Enable streaming (no HTML/CSS rewrites)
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

Proxy responses respect origin cache headers:

- `Cache-Control`
- `Expires`
- `ETag`
- `Last-Modified`

**Best Practices**:

```http
Cache-Control: public, max-age=3600
Vary: Accept-Encoding
```

### Header Forwarding

Only essential headers are forwarded to reduce overhead:

**Forwarded Headers**:

- `User-Agent` - Client identification
- `Accept` - Content negotiation
- `Accept-Language` - Language preferences
- `Accept-Encoding` - Compression support
- `Referer` - Page context
- `X-Forwarded-For` - Client IP chain

**Not Forwarded**:

- Authentication headers (unless explicitly added)
- Cookies (except EC ID appended as query param)
- Custom headers (unless added via `ProxyRequestConfig`)

## Error Handling

### Common Errors

**Invalid Signature**:

```
HTTP 502 Bad Gateway
tstoken validation failed: signature mismatch
```

**Solutions**:

- Verify `proxy_secret` matches signing configuration
- Check URL reconstruction includes all parameters in correct order
- Ensure no URL encoding issues

**Expired URL**:

```
HTTP 502 Bad Gateway
tstoken expired
```

**Solutions**:

- URLs signed with `/first-party/sign` expire in 30s
- Re-sign URL if needed
- Check client/server clock sync

**Missing Parameters**:

```
HTTP 400 Bad Request
Missing required parameter: tsurl
```

**Solutions**:

- Ensure `tsurl` parameter is present
- Include `tstoken` in request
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

When redirect limit (4 hops) is reached:

```
Log: proxy: redirect limit reached for url=https://...
```

Response: Returns last redirect response (302/307/308) without following.

**Solutions**:

- Contact origin to reduce redirect chain
- Increase limit in code (modify `MAX_REDIRECTS` constant)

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
  /first-party/proxy?tsurl=https://evil.com&tstoken=forged

Trusted Server:
  1. Computes expected token for https://evil.com
  2. Compares with provided token
  3. Rejects if mismatch (502 Bad Gateway)
```

### Content Security

**Automatic Protection**:

- HTML/CSS rewriting routes URLs through signed first-party endpoints
- Data URIs are skipped (`data:`, `javascript:`, `blob:`)
- Protocol validation (only `http://` and `https://`)

**Considerations**:

- Origin content is still served (validate trusted sources)
- Streaming mode bypasses HTML inspection
- Enable CSP headers for additional protection

## Monitoring & Debugging

### Logging

Proxy requests emit detailed logs:

```
proxy: origin response status=200 ct=text/html cl=1234 accept=text/html url=https://...
proxy: likely pixel detected size=43 url=https://tracker.example.com/p.gif
click: tsurl=https://advertiser.example.com had_params=true target=... referer=... ua=... tsid=...
```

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
