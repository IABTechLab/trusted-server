# Error Reference

Common errors, their causes, and solutions when working with Trusted Server.

## Table of Contents

- [Configuration Errors](#configuration-errors)
- [Runtime Errors](#runtime-errors)
- [Integration Errors](#integration-errors)
- [Request Signing Errors](#request-signing-errors)
- [Build & Deployment Errors](#build-deployment-errors)

---

## Configuration Errors

### Failed to load settings

**Error Message:**

```
Failed to load settings: ParseError
```

**Cause:** Invalid TOML syntax in `trusted-server.toml`

**Solution:**

1. Validate TOML syntax using an online validator
2. Check for missing quotes around strings
3. Ensure array syntax uses square brackets: `["item1", "item2"]`
4. Verify section headers use brackets: `[section]`

**Example Fix:**

```toml
# ❌ Wrong
[publisher]
domain = test-publisher.com  # Missing quotes

# ✅ Correct
[publisher]
domain = "test-publisher.com"
```

---

### Missing required configuration

**Error Message:**

```
Missing required field: publisher.domain
```

**Cause:** Required configuration field not provided

**Solution:** Add the missing field to `trusted-server.toml`. The secret below
is an intentionally rejected placeholder; replace it with `openssl rand -base64 32`
before validation.

```toml
[publisher]
domain = "your-publisher-domain.com"
origin_url = "https://origin.your-publisher-domain.com"
proxy_secret = "publisher_proxy_secret"
```

`proxy_secret` names an entry in the Trusted Server secret store. Provision a
high-entropy value under `publisher_proxy_secret`; do not put that value in the
TOML file.

**Required Fields:**

- `publisher.domain`
- `publisher.origin_url`
- `publisher.proxy_secret`
- `ec.passphrase`

---

### Invalid URL format

**Error Message:**

```
provider `pbs-main` endpoint must be absolute HTTPS, or plain HTTP to 127.0.0.1 or [::1] or to any host when allow_insecure_http is set, with a host and no credentials or fragment
```

**Cause:** Malformed auction provider endpoint.

**Solution:** Configure an absolute HTTPS endpoint with a host and no embedded
credentials or fragment. Plain HTTP is accepted only for `127.0.0.1` and
`[::1]`, which local test bidders use, or when that provider sets
`allow_insecure_http = true` for an approved demo or test endpoint:

```toml
# ❌ Wrong
[auction.providers.pbs-main]
protocol = "openrtb-2.6"
profile = "prebid-server"
endpoint = "prebid.example.com/openrtb2/auction"

# ✅ Correct
[auction.providers.pbs-main]
protocol = "openrtb-2.6"
profile = "prebid-server"
endpoint = "https://prebid.example.com/openrtb2/auction"
```

---

### mTLS provider endpoint is not HTTPS

**Error Message:**

```
provider `pbs-main` sets mtls but its endpoint is not https
```

**Cause:** A provider with `mtls = true` has a plain HTTP endpoint, through the
loopback exception or `allow_insecure_http`. A client certificate can only be
presented over TLS.

**Solution:** Use the provider's `https` endpoint, or remove `mtls`. See
[Provider mTLS](./auction-orchestration.md#provider-mtls).

---

### Adapter cannot present client certificates

**Error Message:**

```
auction providers `pbs-main` set mtls, but the Axum adapter cannot present client certificates
```

**Cause:** A provider sets `mtls = true` and the target adapter is Axum,
Cloudflare or Spin. Only the Fastly adapter presents client certificates. The
adapter refuses to start with such a config, even with the auction disabled,
and `ts config push` and `ts config diff` report it as `target` for those
adapters.

**Solution:** Remove `mtls` from those providers for this adapter, or deploy on
Fastly.

---

### Environment variable override failed

**Error Message:**

```
Failed to parse environment variable: TRUSTED_SERVER__PUBLISHER__DOMAIN
```

**Cause:** Environment variable format doesn't match expected type

**Solution:** Override an existing scalar leaf with the expected type. Provider
map keys preserve hyphens, so shell users must invoke the CLI through `env`:

```bash
env 'TRUSTED_SERVER__PUBLISHER__DOMAIN=example.com' \
  'TRUSTED_SERVER__AUCTION__PROVIDERS__PBS-MAIN__TIMEOUT_MS=1000' \
  'TRUSTED_SERVER__INTEGRATIONS__PREBID__ENABLED=true' \
  ts config validate
```

Edit TOML and re-push it for arrays, tables, maps, and rules; EdgeZero cannot
override those values through environment variables.

See [Configuration Reference](./configuration.md) for complete patterns.

---

## Runtime Errors

### EC ID generation failed

**Error Message:**

```
Failed to generate EC ID: HMAC error
```

**Cause:** HMAC secret key is missing or invalid in the Edge Cookie configuration.

**Solution:**

1. Ensure `passphrase` names a secret-store entry in `trusted-server.toml`:

```toml
[ec]
passphrase = "ec_passphrase"
```

2. If using a typed CLI environment override, set the key name rather than the
   passphrase value:

```bash
TRUSTED_SERVER__EC__PASSPHRASE=ec_passphrase
```

3. Provision a high-entropy value of at least 32 characters under
   `ec_passphrase` in the Trusted Server secret store.

---

### Provider request failed

**Error Message:**

```
Planned provider 'pbs-main' request failed: ...
```

**Cause:** The bidder request did not complete: the connection or TLS
handshake failed, the provider answered with a protocol error, Fastly could not
register the provider's backend, or the Spin or Cloudflare adapter could not
prepare the request. EdgeZero derives Fastly backends from the provider
endpoint; they are not static Fastly backends. A registration or preparation
failure records `launch_failed` for the provider, and other failures record
`transport`. The report in this warning carries the outbound status and kind,
such as `outbound failure: 502 Bad Gateway (response_too_large)`, never the
error's message, and, when EdgeZero reports one, the provider
failure detail (`outbound provider failure detail: ...`), which holds closed
failure codes and no URL. For a provider with `mtls = true`, a client identity
that EdgeZero refuses before sending, because an entry is missing or invalid or
the origin is not in its hosts list, records `transport` and adds
`outbound client identity auction-providers-<slot>: <reason>`, such as
`private key is missing`; the reason names a store entry or the provider's
origin, never certificate or key contents. A key that does not match the
certificate fails later, as `launch_failed` if Fastly rejects the backend
registration or `transport` if the handshake fails.

**Solution:**

- Verify the provider endpoint is HTTPS, reachable from the edge, and serves a
  valid certificate under the selected adapter and platform's TLS policy;
  `proxy.certificate_check` does not change that policy
- For an `outbound client identity` reason, fix the entry it names; see
  [Provider mTLS](./auction-orchestration.md#provider-mtls)
- Read the outbound status and kind in the warning's report, and its
  `outbound provider failure detail` line when it has one
- On Fastly, check the service's dynamic backend use. Fastly allows 200
  dynamic backends per service; the auction may use up to 160, and the
  publisher origin, integrations, and other outbound sites share the rest
- Run `ts config validate`, then restart the adapter and check its startup log

---

### Token validation failed

**Error Message:**

```
Invalid tstoken signature
```

**Cause:** URL was modified after signing, `proxy_secret` mismatch, a URL signed
for `/first-party/proxy` was used on `/first-party/click` (or the reverse), or
the URL was signed before signatures were bound to their endpoint

**Solution:**

1. Verify `publisher.proxy_secret` matches across environments
2. Don't manually modify signed URLs, including their path: a signature is valid
   only on the endpoint it was issued for
3. Use `/first-party/sign` endpoint to generate new proxy signatures; click URLs
   come only from creative processing and `/first-party/proxy-rebuild`
4. After an upgrade, reload pages whose creatives were rendered by the older
   version; its signed URLs stop validating
5. Check for URL encoding issues

**Debug:**

```bash
# Test URL signing
curl "https://edge.example.com/first-party/sign?url=https://external.com/pixel.gif"
```

---

### Request timeout

**Error Message:**

```
Planned provider 'pbs-main' exhausted its response budget
Planned provider 'pbs-main' exhausted its dispatched auction collection budget
```

Both lines log at `debug`, and the auction response reports the provider as
timed out.

**Cause:** An auction provider didn't answer in time:

- `exhausted its response budget`: the provider's own `timeout_ms` passed
  before it answered.
- `exhausted its dispatched auction collection budget`: the auction deadline,
  `[auction].timeout_ms` from auction start, passed before it answered.

**Solution:**

1. Match the remedy to the log line:
   - For `exhausted its response budget`, raise that provider's timeout:

     ```toml
     [auction.providers.pbs-main]
     timeout_ms = 2000
     ```

   - For `exhausted its dispatched auction collection budget`, raise
     `[auction].timeout_ms` or check the bidder's latency. A provider timeout
     longer than the auction timeout does not help, because the auction
     deadline ends collection first.

Browser `[integrations.prebid].timeout_ms` is independent and does not control
Prebid Server transport.

2. Verify upstream service is responsive:

```bash
curl -w "%{time_total}\n" https://upstream-service.example.com
```

3. Integration proxies such as Permutive use fixed timeouts that settings do
   not change: a 1 s connect timeout, and a 15 s total timeout for a buffered
   call or 60 s for a streamed one. Fastly backends have no timeout settings
   of their own to tune.

---

### Cookie domain mismatch

**Error Message:**

```
Warning: Cookie not set due to domain mismatch
```

**Cause:** `publisher.cookie_domain` doesn't match request domain.
Note: EC cookies (`ts-ec`) use a computed domain from `publisher.domain`,
not `cookie_domain`.

**Solution:**

```toml
[publisher]
domain = "example.com"
cookie_domain = ".example.com"  # Leading dot for subdomains
```

**Rules:**

- Use leading dot (`.example.com`) to cover subdomains
- Cookie domain must be parent of request domain
- Don't include protocol or port

### Same-origin consent update rejected

With [`[fronted_consent_origin]`](./configuration.md#fronted-consent-origin),
`POST /_ts/consent` rejects a failed check before reading the snapshot. The
empty `403` does not change cookies or reconcile the identity. Look for this
`info` line on `trusted_server::same_origin`:

```text
same-origin check rejects request path=/_ts/consent policy=fronted_consent_origin reason=invalid_fetch_site source=ingress
```

The reason is the first failed check:

- `missing_ingress`: no runtime ingress origin. A Host or adapter fallback is insufficient.
- `transport_mismatch`: `transport` is not the scheme, hostname and port the runtime receives. This line does not show the received origin. Without the section, the default line below reports it as `expected`.
- `public_origin_mismatch`: the browser must send one exact public `Origin`.
- `invalid_fetch_site`: verify the browser sends one `Sec-Fetch-Site: same-origin` and the CDN preserves it. `same-site` is not sufficient.

**Default check and EC API log message:**

```text
same-origin check rejects request path=/_ts/consent reason=authority_mismatch source=ingress expected=https://ts.example.com scheme_match=true authority_match=false forwarder=no_credential
```

**Cause:** `POST /_ts/consent` or `POST /_ts/api/v1/ec` failed the
same-origin check. The `Origin` header was missing, unparseable or more than
an origin, Trusted Server could not resolve the request origin, or the two
differed. The response is an empty `403` with no `Set-Cookie`. Each rejected
request, including an expected cross-site rejection, logs one `info` line
with target `trusted_server::same_origin`.

| Field             | Meaning                                                                                                                                                                                                                                 |
| ----------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `reason`          | `missing_origin`, `invalid_origin`, `non_origin_url`, `unresolved_request_origin`, `scheme_mismatch` or `authority_mismatch`                                                                                                            |
| `source`          | Where the request origin came from: `forwarder`, `ingress`, `runtime` or `host`                                                                                                                                                         |
| `expected`        | The resolved request origin                                                                                                                                                                                                             |
| `scheme_match`    | Whether the `Origin` scheme matched, for a mismatch                                                                                                                                                                                     |
| `authority_match` | Whether the `Origin` host and written port matched, for a mismatch. A scheme's default port counts as no port.                                                                                                                          |
| `forwarder`       | Why `[trusted_forwarder]` accepted or declined the forwarding: `accepted`, `no_credential`, `bad_credential`, `missing_field`, `repeated_field`, `invalid_field` or `outside_publisher_domain`. `-` when the section is not configured. |

With `source=host`, `expected` can reflect the syntax-validated `Host` or
URI authority. The line never includes the received `Origin`, unauthenticated
forwarded values, cookies, the body or credentials.

**Solution:** A cross-site caller is expected to fail this check. When the
browser's own page fails it with `source=ingress` and a Compute domain as
`expected`, a fronting service is hiding the page origin. Configure
[CDN-fronted public origin](./fastly.md#cdn-fronted-public-origin). Once it is
configured, `forwarder` names why the handoff was declined; see
[Verify the request origin](./fastly.md#verify-the-request-origin).

---

## Integration Errors

### Prebid Server error

**Error Message:**

```
Prebid Server returned 400: Invalid OpenRTB request
```

**Cause:** OpenRTB transformation produced invalid request

**Solution:**

1. Enable debug mode on the Prebid Server profile:

```toml
[auction.providers.pbs-main]
profile_config = { debug = true }
```

`[integrations.prebid].debug` controls browser Prebid.js only.

2. Check logs for request/response details
3. Verify bidders are supported by your Prebid Server
4. Ensure ad unit format is correct:

```javascript
{
  "code": "banner-1",
  "mediaTypes": {
    "banner": {
      "sizes": [[300, 250], [728, 90]]
    }
  }
}
```

---

### Next.js rewriting not working

**Error Message:**

```
Next.js links still pointing to origin domain
```

**Cause:** Rewrite attributes don't match JSON keys in Next.js data

**Solution:**

1. Inspect Next.js data payload in `<script id="__NEXT_DATA__">`
2. Update `rewrite_attributes` to match actual keys:

```toml
[integrations.nextjs]
enabled = true
rewrite_attributes = ["href", "link", "url", "src"]  # Add keys you find
```

3. For streaming payloads, check console for rewrite logs

---

### Permutive SDK not loading

**Error Message:**

```
Failed to fetch Permutive SDK: 404 Not Found
```

**Cause:** Incorrect organization_id or workspace_id

**Solution:**

1. Verify IDs in your Permutive dashboard URL:
   - `https://myorg.edge.permutive.app/workspace-123-web.js`
   - org: `myorg`
   - workspace: `workspace-123`

2. Update configuration:

```toml
[integrations.permutive]
organization_id = "myorg"
workspace_id = "workspace-123"
```

3. Test SDK URL directly:

```bash
curl https://myorg.edge.permutive.app/workspace-123-web.js
```

---

### Integration not proxying requests

**Error Message:**

```
No route matched for /assets/vendor.js
```

**Cause:** Integration not enabled or route not registered

**Solution:**

1. Enable integration:

```toml
[integrations.js_asset_proxy]
enabled = true

[[integrations.js_asset_proxy.assets]]
path = "/assets/vendor.js"
origin_url = "https://cdn.example.com/vendor.js"
```

2. Verify integration is compiled in (check build logs)
3. Restart/redeploy service (integrations loaded at startup)

---

## Request Signing Errors

### Key not found

**Error Message:**

```
Signing key not found: ts-2025-01-A
```

**Cause:** Key ID referenced but not present in Secret Store

**Solution:**

1. Check Config Store `current-kid` value
2. Verify corresponding key exists in Secret Store
3. Run key rotation to generate new key:

```bash
# TRUSTED_SERVER_ADMIN_PASSWORD holds the admin password
ts keys rotate --service https://edge.example.com
```

---

### JWKS endpoint empty

**Error Message:**

```
{
  "keys": []
}
```

**Cause:** No active keys in system

**Solution:**

1. Initialize keys using rotation endpoint:

```bash
# TRUSTED_SERVER_ADMIN_PASSWORD holds the admin password
ts keys rotate --service https://edge.example.com
```

2. Verify Config Store has `active-kids` entry
3. Check Secret Store contains the key

---

### Signature verification failed

**Error Message:**

```
{
  "verified": false,
  "message": "Invalid signature"
}
```

**Causes & Solutions:**

**Wrong payload encoding:**

```bash
# Ensure base64 encoding (not base64url)
echo -n "Hello World" | base64
```

**Wrong key ID:**

```bash
# Check current key ID
curl https://edge.example.com/.well-known/trusted-server.json | jq '.jwks.keys[].kid'
```

**Signature from wrong key:**

- Verify you're using the current signing key
- Check key hasn't been rotated/deactivated

---

### Config/Secret Store not found

**Error Message:**

```
Config store not found: jwks_store
```

**Cause:** Store not created or not linked to Compute service

**Solution:**

1. Create stores in Fastly dashboard:
   - Settings → Config Stores → Create
   - Settings → Secret Stores → Create

2. Link to Compute service:
   - Service → Configuration → Config Stores
   - Add store with exact name from configuration

3. Update `trusted-server.toml`:

```toml
[request_signing]
enabled = true
config_store_id = "your-config-store-id"  # From Fastly dashboard
secret_store_id = "your-secret-store-id"
```

---

## Build & Deployment Errors

### WASM compilation failed

**Error Message:**

```
error: could not compile `trusted-server-adapter-fastly`
```

**Cause:** Rust compilation error or missing dependencies

**Solution:**

1. Update Rust toolchain:

```bash
rustup update
```

2. Install wasm32-wasip1 target:

```bash
rustup target add wasm32-wasip1
```

3. Clean and rebuild:

```bash
cargo clean
cargo build --target wasm32-wasip1 --release
```

---

### Fastly CLI deployment failed

**Error Message:**

```
Error: Service version activation failed
```

**Causes & Solutions:**

**Missing service ID:**

```toml
# Add to fastly.toml
service_id = "YOUR_SERVICE_ID"  # From Fastly dashboard
```

**Missing API token:**

```bash
# Authenticate Fastly CLI
fastly profile create
# Paste API token when prompted
```

**Service validation errors:**

- Check Fastly dashboard for validation messages
- Ensure KV/Config/Secret stores are linked

---

### TSJS build failed

**Error Message:**

```
ERROR: npm run build:custom failed
```

**Cause:** Node.js dependency or build issue

**Solution:**

1. Install Node.js dependencies:

```bash
cd crates/trusted-server-js/lib
npm ci
```

2. Test build manually:

```bash
npm run build
```

3. Run the TypeScript-aware ESLint checks:

```bash
npm run lint
```

4. Embed bundles you built yourself instead of building them during `cargo build`:

```bash
cd crates/trusted-server-js/lib && npm run build && cd -
TSJS_PREBUILT_DIR="$PWD/crates/trusted-server-js/dist" cargo build-fastly
```

`TSJS_PREBUILT_DIR` is checked the same way as a normal build: every expected
bundle must be present and non-empty. Development builds ignore unrelated entries
such as an external Prebid directory.

---

### TSJS build script errors

The `trusted-server-js` build script builds the bundles into a private
directory under Cargo's `OUT_DIR` and fails rather than embed an incomplete
set. It never reads `crates/trusted-server-js/dist`, which only `npm run build`
writes.

| Error message contains                                                                                       | Cause and fix                                                                                                                                                                                                                      |
| ------------------------------------------------------------------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `tsjs: npm not found on PATH`                                                                                | Node.js is not installed or not on `PATH`. Install Node.js, or set `TSJS_PREBUILT_DIR` as shown above.                                                                                                                             |
| `tsjs: TSJS_PREBUILT_DIR must be an absolute path`                                                           | Cargo runs build scripts from `crates/trusted-server-js`, so a relative path would resolve there. Pass an absolute path, for example `"$PWD/crates/trusted-server-js/dist"`.                                                       |
| `tsjs: TSJS_SKIP_BUILD is no longer supported`                                                               | A development build set `TSJS_SKIP_BUILD=1` while asking Cargo to run npm. Unset it, or explicitly select a prebuilt directory for a development build.                                                                            |
| `tsjs: node_modules is out of date with package-lock.json`                                                   | Dependencies changed, for example after switching branches. Run `npm ci` in `crates/trusted-server-js/lib`. The check compares file times, so a checkout that rewrites an unchanged lockfile also triggers it; `npm ci` clears it. |
| `tsjs: npm ci failed`                                                                                        | `node_modules` was missing and the automatic install failed. Run `npm ci` in `crates/trusted-server-js/lib` to see the error.                                                                                                      |
| `tsjs: invalid bundle set` or `tsjs: invalid prebuilt bundle set`, with `missing bundles` or `empty bundles` | The Node build or prebuilt directory did not produce one `tsjs-<id>.js` per expected module.                                                                                                                                       |
| `tsjs: invalid prebuilt bundle set: unexpected bundles`                                                      | `TSJS_PREBUILT_DIR` holds bundles from a different source tree. Rebuild it with `npm run build`.                                                                                                                                   |

When `TRUSTED_SERVER__RELEASE_BUILD=1`, the source must be a full lowercase
40-character `TRUSTED_SERVER__GIT_VERSION`; missing/malformed source and other
present release-control values fail without Git fallback. Release builds generate
fresh private bundles. Unset `TSJS_PREBUILT_DIR` and `TSJS_SKIP_BUILD` when
building a release.

Canonical `x-ts-version` reports that full source commit, while the external
release tag belongs to immutable release metadata. The header alone does not
authenticate executable bytes. See [release verification](/guide/release-verification).

Set `TSJS_TEST=1` to run the TypeScript tests before the build.

---

### Version mismatch error

**Error Message:**

```
Warning: viceroy version mismatch
```

**Cause:** Local test runtime (viceroy) out of date

**Solution:**

```bash
cargo install viceroy --version 0.23.0 --locked --force
```

---

## Debugging Tips

### Enable Debug Logging

Browser Prebid.js debug remains under `[integrations.prebid]`:

```toml
[integrations.prebid]
debug = true
```

For Prebid Server diagnostics, enable debug in that provider's profile:

```toml
[auction.providers.pbs-main]
profile_config = { debug = true }
```

**Check Fastly logs:**

```bash
fastly log-tail
```

---

### Test Endpoints Locally

The auction call below needs `[auction].enabled = true`. Otherwise
`POST /auction` is turned off and answers `404`.

```bash
# Start local server
fastly compute serve -C crates/trusted-server-adapter-fastly

# Test the auction endpoint
curl -X POST http://localhost:7676/auction \
  -H "Content-Type: application/json" \
  -d '{"adUnits":[{"code":"test","mediaTypes":{"banner":{"sizes":[[300,250]]}}}]}'
```

---

### Validate Configuration

```bash
# Validate the resolved deployment configuration
ts config validate

# Then check startup logs when exercising the runtime
fastly compute serve -C crates/trusted-server-adapter-fastly 2>&1 | grep -i "settings"
```

---

### Inspect KV Store Contents

```bash
# List KV store keys (Fastly CLI)
fastly kv-store list --store-id=your-store-id

# Get specific key
fastly kv-store get --store-id=your-store-id --key=your-key
```

---

## Getting Help

If you encounter an error not listed here:

1. **Check logs** - Most errors include context in log messages
2. **Search GitHub Issues** - Someone may have encountered the same issue
3. **Enable debug mode** - Get detailed request/response logging
4. **Isolate the problem** - Test components individually
5. **Open an issue** - Provide error message, configuration, and steps to reproduce

**Useful Information to Include:**

- Complete error message
- Relevant configuration (redact secrets)
- Rust version (`cargo --version`)
- Fastly CLI version (`fastly version`)
- Steps to reproduce

---

## Common HTTP Status Codes

| Code    | Meaning                         | Common Causes                                                                          | Quick Fix                                                                       |
| ------- | ------------------------------- | -------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------- |
| **400** | Bad Request                     | Missing parameters, invalid JSON                                                       | Check request format                                                            |
| **401** | Unauthorized                    | Missing/invalid auth                                                                   | Check credentials                                                               |
| **403** | Forbidden                       | Invalid token, disabled feature                                                        | Verify token/config                                                             |
| **403** | Forbidden                       | [Service worker script](./first-party-proxy.md#service-workers) on a proxied path      | Serve the worker from another path                                              |
| **404** | Not Found                       | Unknown endpoint, or the endpoint's switch is off (body `This endpoint is turned off`) | Check URL path; see [Route availability](./api-reference.md#route-availability) |
| **404** | Not Found                       | Asset path that is [not canonical](./asset-routes.md#canonical-paths)                  | Request the resolved path                                                       |
| **408** | Request Timeout                 | Request body still unread 30 s after the request arrived                               | Check the client's upload                                                       |
| **413** | Payload Too Large               | Body over the endpoint's cap, or a publisher upload over 16 MiB                        | Reduce the body size                                                            |
| **414** | URI Too Long                    | Request target over 8192 bytes                                                         | Shorten the URL or query                                                        |
| **431** | Request Header Fields Too Large | More than 100 header fields or 64 KiB of headers                                       | Trim headers and cookies                                                        |
| **500** | Internal Error                  | Configuration error, bug                                                               | Check logs                                                                      |
| **502** | Bad Gateway                     | Backend unavailable or timed out; Trusted Server has no 504                            | Verify the backend and its latency                                              |

---

## Next Steps

- Review [Configuration Reference](./configuration.md)
- Check [Configuration Reference](./configuration.md)
- Explore [API Reference](./api-reference.md)
- Learn about [Testing](./testing.md)
