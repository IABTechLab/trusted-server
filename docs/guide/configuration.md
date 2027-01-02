# Configuration

Learn how to configure Trusted Server for your deployment.

## Overview

Trusted Server uses a flexible configuration system based on:

1. **TOML Files** - `trusted-server.toml` for ordinary configuration and secret key names
2. **Environment Variables** - Typed CLI overrides with the `TRUSTED_SERVER__` prefix
3. **EdgeZero Stores** - Config and secret stores for the pushed blob and runtime secret values

## Quick Start

### Minimal Configuration

Create `trusted-server.toml` in your project root. Generate both secret values
first with `openssl rand -base64 32`; the placeholders below are intentionally
rejected until replaced.

```toml
[publisher]
domain = "publisher.example"
cookie_domain = ".publisher.example"
origin_url = "https://origin.publisher.example"
public_origin = "https://ads.publisher.example"
proxy_secret = "publisher_proxy_secret"

[ec]
passphrase = "ec_passphrase"
```

### Environment Variable Overrides

Environment variables are merged into existing TOML values by the typed
`ts config validate`, `ts config diff`, and `ts config push` flows. They are not
read by the deployed application at request time.

```bash
# Format: TRUSTED_SERVER__SECTION__FIELD
export TRUSTED_SERVER__PUBLISHER__DOMAIN=publisher.example
export TRUSTED_SERVER__PUBLISHER__ORIGIN_URL=https://origin.publisher.example
# Secret overrides, when needed, are key names—not secret values.
export TRUSTED_SERVER__PUBLISHER__PROXY_SECRET=publisher_proxy_secret
export TRUSTED_SERVER__EC__PASSPHRASE=ec_passphrase

# Replace the rejected placeholder values in trusted-server.toml, then validate.
ts config validate
ts config push --adapter fastly
```

### Static secret references

Static app-config credentials contain stable key names only. This includes
publisher, trusted-client-IP, EC, handler, Tinybird, DataDome, and S3 fields:

- `publisher.proxy_secret`
- `trusted_client_ip.shared_secret`, when trusted client-IP forwarding is configured
- `trusted_forwarder.shared_secret`, when public-origin forwarding is configured
- `ec.passphrase`
- `ec.partners[*].api_token`, when inbound identify or batch sync is used
- `ec.partners[*].ts_pull_token`, when pull sync is enabled
- `ec.identity_providers[*].secrets.token`, when a provider needs an API token
- `handlers[*].password`
- `tinybird.auction_token_secret`, when Tinybird auction telemetry is enabled
- `integrations.datadome.server_side_key_secret_name`, when protection is enabled
- `integrations.datadome.protection_test_bypass.credential_secret_name`, when the bypass is enabled
- `proxy.asset_routes[*].auth.access_key_id`, `secret_access_key`, and optional `session_token`

Their values belong in the logical `trusted_server_secrets` store and are
resolved only while an instance builds runtime settings. An adapter can map the
logical ID to a different physical name. For example, Fastly commonly maps
`trusted_server_secrets` to physical store `ts_secrets`.

One accepted secret-shaped field is deliberately different:

- `tinybird.access_token_secret` is deprecated input. It is accepted for
  migration, then discarded and omitted from serialized config; use
  `tinybird.auction_token_secret` as the store key name instead.

The four deprecated `secret_store` selectors under Tinybird, DataDome, its
protection-test bypass, and S3 route authentication are also accepted and
discarded. Store selection comes from the adapter's EdgeZero mapping.

::: warning CLI output and inline secrets
`ts config diff`, `ts config push --dry-run`, and the interactive push preview
can print deliberately inline values. Use `ts config push --no-diff` when that
output is not safe for the current terminal or CI log. The flag suppresses the
diff; it does not move inline values to a secret store.
:::

The following table records the independent lifecycle, key-identity,
serialization, runtime, and secret axes for every exceptional field:

| Path                                                         | Lifecycle  | Key identity                        | Serialization | Runtime              | Secret handling          |
| ------------------------------------------------------------ | ---------- | ----------------------------------- | ------------- | -------------------- | ------------------------ |
| `AssetOriginAuth.s3_sig_v4`                                  | deprecated | alias of `AssetOriginAuth.s3_sigv4` | skipped       | deserialization only | none                     |
| `DataDomeConfig.server_side_key_secret_name`                 | canonical  | canonical                           | serialized    | active               | store resolved           |
| `DataDomeConfig.server_side_key_secret_store`                | deprecated | canonical                           | skipped       | normalized away      | none                     |
| `DataDomeProtectionTestBypassConfig.credential_secret_name`  | canonical  | canonical                           | serialized    | active               | store resolved           |
| `DataDomeProtectionTestBypassConfig.credential_secret_store` | deprecated | canonical                           | skipped       | normalized away      | none                     |
| `Ec.passphrase`                                              | canonical  | canonical                           | serialized    | active               | store resolved           |
| `EcPartner.api_token`                                        | canonical  | canonical                           | serialized    | active               | store resolved           |
| `EcPartner.ts_pull_token`                                    | canonical  | canonical                           | serialized    | active               | store resolved           |
| `Handler.password`                                           | canonical  | canonical                           | serialized    | active               | store resolved           |
| `Publisher.proxy_secret`                                     | canonical  | canonical                           | serialized    | active               | store resolved           |
| `S3SigV4AuthConfig.access_key_id`                            | canonical  | canonical                           | serialized    | active               | store resolved           |
| `S3SigV4AuthConfig.secret_access_key`                        | canonical  | canonical                           | serialized    | active               | store resolved           |
| `S3SigV4AuthConfig.secret_store`                             | deprecated | canonical                           | skipped       | normalized away      | none                     |
| `S3SigV4AuthConfig.session_token`                            | canonical  | canonical                           | serialized    | active               | store resolved           |
| `TinybirdSettings.access_token_secret`                       | deprecated | canonical                           | skipped       | normalized away      | accepted, then discarded |
| `TinybirdSettings.auction_token_secret`                      | canonical  | canonical                           | serialized    | active               | store resolved           |
| `TinybirdSettings.secret_store`                              | deprecated | canonical                           | skipped       | normalized away      | none                     |
| `TrustedClientIpConfig.shared_secret`                        | canonical  | canonical                           | serialized    | active               | store resolved           |

Prepare an initial reference-based deployment in this order:

1. Create the physical store and configure its `trusted_server_secrets` mapping.
2. Choose a stable key name for each active credential field in the app config.
3. Write each credential value under its referenced key without exposing it in
   command arguments, shell history, logs, or CI output.
4. Run `ts config validate`, then `ts config push --adapter fastly`.
5. Start or deploy instances after the store and pushed config are both ready.

Migrate an existing deployment in this order:

1. Populate the physical store mapped from `trusted_server_secrets` with the
   existing credential values without printing them in shell history, logs, or
   CI output.
2. Replace each active credential value with a stable key name and remove the
   legacy Tinybird, DataDome, and S3 `secret_store` selectors.
3. Run `ts config validate`, then `ts config push --adapter fastly --no-diff`.
4. Restart/redeploy instances as needed to load the new values. Rotation is
   startup-scoped; changing a store value does not alter already-built state.

Keep `publisher.proxy_secret` and `ec.passphrase` stable unless intentionally
rotating signed URLs or EC identifiers. On Spin, the app-config blob is stored
under the `trusted_server_config` key in Spin's built-in `default` key-value
store. Set the corresponding CLI store mapping before pushing so the write
matches the runtime lookup:

```bash
export EDGEZERO__STORES__CONFIG__TRUSTED_SERVER_CONFIG__NAME=default
ts config push --adapter spin
```

For local Spin development, add `--local` to the push command. Also declare a
component variable for each chosen secret key name using the encoder documented
in `spin.toml`. Missing stores, keys, invalid UTF-8, and empty values fail
closed; inline plaintext fallback is not supported.

### Tinybird auction telemetry

Tinybird uses the same typed secret-reference path as the other static
credentials. Do not configure a feature-specific store:

```toml
[tinybird]
enabled = true
api_host = "api.example.com"
auction_dataset = "auction_events_raw"
auction_token_secret = "tinybird_auction_append_token"
```

Store the APPEND token value under `tinybird_auction_append_token` in the
physical store mapped from `trusted_server_secrets`. The token is resolved once
at startup. Disabled Tinybird telemetry does not require or resolve the token.
The legacy `tinybird.secret_store` field is accepted for one migration release,
but it is ignored and omitted from newly pushed config.

### Generate Secure Secrets

Generate values locally and write them directly to the platform secret store;
do not put the generated output in `trusted-server.toml` or the app-config blob.

```bash
openssl rand -base64 32
```

### Strict Key Validation

`ts config validate` and `ts config push` reject unknown integration IDs and list
the supported IDs. Unknown fields in known integration tables are rejected,
including when `enabled = false`. The error names the integration and offending
field. `[tester_cookie]` and `[tinybird]` also reject unknown fields. Payload maps
such as Prebid managed-user-ID `params` and Adserver Mock `context_query_params`
remain open for application-defined keys.

A disabled block may omit fields that are required only when the integration is
enabled. One limit applies: if a disabled block contains an incomplete nested
entry, such as a Prebid managed user ID without `name`, parsing stops at that
entry and unknown keys that follow it are not reported until the entry is
completed. Enabling the block reports the incomplete entry first.

Runtime startup rejects unknown fields in known tables. For compatibility with
previously stored configurations, an unknown integration ID only logs a warning
and its table is ignored at runtime.

This warning is emitted each time runtime settings are loaded. On Fastly without
reusable sandboxes, that means every request; remove unknown IDs before the next
config push to avoid repeated warnings.

Before upgrading, use the new CLI to run `ts config validate` against the current
config, correct the reported settings, and push the cleaned config while the old
binary is still running. On Fastly, wait for the config-store propagation window
to elapse before activating the new binary; a successful push does not mean every
point of presence (POP) has the new config. Otherwise a stored unknown field can
prevent startup and cause the service to return its startup-error response.

## Configuration Files

| File                                               | Purpose                         |
| -------------------------------------------------- | ------------------------------- |
| `trusted-server.toml`                              | Main application configuration  |
| `crates/trusted-server-adapter-fastly/fastly.toml` | Fastly Compute service settings |
| `.env.dev`                                         | Local development overrides     |

## Key Sections

| Section                    | Purpose                                                                 |
| -------------------------- | ----------------------------------------------------------------------- |
| `[auction]`                | Auction orchestration, provider instances, bidder routes, and mediation |
| `[cache]`                  | Static and rehosted asset cache policy                                  |
| `[consent]`                | Consent interpretation, forwarding, and conflict resolution             |
| `[creative_opportunities]` | Server-side page ad opportunities and templates                         |
| `[debug]`                  | Explicit non-production diagnostics                                     |
| `[ec]`                     | Edge Cookie identity, persistence, and partner sync                     |
| `[events.destinations.*]`  | Bindings from logical event destination names to platform endpoints     |
| `[[handlers]]`             | Ordered HTTP Basic-auth rules                                           |
| `[image_optimizer]`        | Reusable Fastly Image Optimizer profiles                                |
| `[integrations.*]`         | Typed partner and browser integration settings                          |
| `[proxy]`                  | Proxy allowlist, TLS policy, and asset routes                           |
| `[publisher]`              | Publisher domain, origin, and proxy signing key                         |
| `[request_signing]`        | Outbound Ed25519 request signing and management-store IDs               |
| `[response_headers]`       | Headers added to Trusted Server responses                               |
| `[rewrite]`                | First-party URL rewrite exclusions                                      |
| `[telemetry.auction]`      | Ordered selection of platform destinations for auction events           |
| `[tester_cookie]`          | Optional tester-cookie endpoints                                        |
| `[tinybird]`               | Direct Tinybird auction telemetry                                       |
| `[trusted_forwarder]`      | Authenticated browser-facing host and scheme forwarding                 |
| `[fronted_consent_origin]` | Single public HTTPS origin for consent updates behind a host override   |
| `[trusted_client_ip]`      | Authenticated front-door client-IP forwarding                           |

## Example: Production Setup

Generate and substitute every `replace-with-*` value before validation or
deployment.

```toml
[publisher]
domain = "publisher.com"
cookie_domain = ".publisher.com"
origin_url = "https://origin.publisher.com"
proxy_secret = "publisher_proxy_secret"

[ec]
passphrase = "ec_passphrase"

[request_signing]
enabled = true
config_store_id = "01GXXX"
secret_store_id = "01GYYY"

[integrations.prebid]
enabled = true
client_side_bidders = ["example-browser-bidder"]
external_bundle_url = "https://assets.example.com/prebid/trusted-prebid.js"

[proxy]
allowed_domains = ["assets.example.com"]

[auction]
enabled = true
timeout_ms = 2000

[auction.providers.pbs-main]
protocol = "openrtb-2.6"
profile = "prebid-server"
endpoint = "https://prebid.example.com/openrtb2/auction"
timeout_ms = 1200
routing = "explicit"

[auction.providers.pbs-main.profile_config]
debug = false

[auction.bidders.example-server-bidder]
provider = "pbs-main"
```

## Detailed Reference

The sections below consolidate the full configuration reference on this page.

## Environment Variable Overrides (Typed CLI)

Environment variables with the `TRUSTED_SERVER__` prefix are merged into the
base TOML configuration by `ts config validate`, `ts config diff`, and
`ts config push`. The resolved values are validated and, for `config push`,
stored in the app-config blob. Changing an environment variable requires
rerunning validation and pushing the resolved config, not rebuilding the binary.

The pinned EdgeZero loader only overrides leaves that already exist in the
parsed TOML; it does not create missing fields. Add newly introduced defaulted
fields to an existing config before relying on their environment overrides.
Secret overlays still contain key names, never secret values. Pass `--no-env`
to use file values without the overlay.

### Format

```
TRUSTED_SERVER__SECTION__SUBSECTION__FIELD
```

**Rules**:

- Prefix: `TRUSTED_SERVER`
- Separator: `__` (double underscore)
- Case: UPPERCASE
- Sections: Match TOML hierarchy
- Map keys: Preserve TOML punctuation. For example, provider key `pbs-main`
  uses the `PBS-MAIN` segment, not `PBS_MAIN`.

Shell assignment syntax cannot contain a hyphenated variable name. Use `env`
to apply a provider override to a command:

```bash
env 'TRUSTED_SERVER__AUCTION__PROVIDERS__PBS-MAIN__PROFILE_CONFIG__DEBUG=true' \
  ts config validate
```

This example changes an existing scalar leaf. Edit TOML and run `ts config
validate` followed by `ts config push` when changing an array, table, map, or
rule.

## Publisher Configuration

Core publisher settings for domain, origin, and proxy configuration.

### `[publisher]`

| Field                          | Type    | Required | Description                                                                          |
| ------------------------------ | ------- | -------- | ------------------------------------------------------------------------------------ |
| `domain`                       | String  | Yes      | Publisher's apex domain name                                                         |
| `cookie_domain`                | String  | Yes      | Domain for non-EC cookies (typically with leading dot)                               |
| `origin_url`                   | String  | Yes      | Full URL of publisher origin server                                                  |
| `public_origin`                | String  | No       | Browser-facing Trusted Server origin used in rewritten creative URLs                 |
| `origin_host_header_override`  | String  | No       | Outbound Host header to send while connecting to `origin_url`                        |
| `origin_client_ip_header`      | String  | No       | Header that carries the resolved client IP to `origin_url`                           |
| `proxy_secret`                 | String  | Yes      | Secret-store key name for the proxy URL secret                                       |
| `max_buffered_body_bytes`      | Integer | No       | Buffered-body cap / Fastly stream raw+decoded byte ceiling (default 16 MiB)          |
| `allow_async_html_finish`      | Boolean | No       | Explicit permission for async HTML EOF work and its delivery cost (default false)    |
| `html_finalization_timeout_ms` | Integer | No       | Shared optional EOF budget after decoder/parser EOF (default 5000 ms; range 1–60000) |

> **Note:** EC cookies (`ts-ec`) derive their domain automatically as `.{domain}` and
> do not use `cookie_domain`. The `cookie_domain` field is used by other cookie helpers.

**Example** (replace the rejected secret placeholder before validation):

```toml
[publisher]
domain = "publisher.example"
cookie_domain = ".publisher.example"
origin_url = "https://origin.publisher.example"
# Browser-facing origin within the EC cookie scope .publisher.example.
public_origin = "https://ads.publisher.example"
# Optional: connect to origin_url but send this outbound Host header.
# origin_host_header_override = "www.publisher.example"
proxy_secret = "publisher_proxy_secret"
```

**Environment Override**:

```bash
TRUSTED_SERVER__PUBLISHER__DOMAIN=publisher.example
TRUSTED_SERVER__PUBLISHER__COOKIE_DOMAIN=.publisher.example
TRUSTED_SERVER__PUBLISHER__ORIGIN_URL=https://origin.publisher.example
TRUSTED_SERVER__PUBLISHER__PUBLIC_ORIGIN=https://ads.publisher.example
TRUSTED_SERVER__PUBLISHER__ORIGIN_HOST_HEADER_OVERRIDE=www.publisher.example
TRUSTED_SERVER__PUBLISHER__PROXY_SECRET=publisher_proxy_secret
TRUSTED_SERVER__PUBLISHER__MAX_BUFFERED_BODY_BYTES=16777216
TRUSTED_SERVER__PUBLISHER__ALLOW_ASYNC_HTML_FINISH=false
TRUSTED_SERVER__PUBLISHER__HTML_FINALIZATION_TIMEOUT_MS=5000
```

Environment overlays replace existing TOML scalar leaves only. In particular,
add `public_origin` under `[publisher]` before relying on
`TRUSTED_SERVER__PUBLISHER__PUBLIC_ORIGIN`; an override for a missing leaf is
silently ignored. The example TOML above includes that leaf.

### Field Details

#### `domain`

**Purpose**: Primary domain for the publisher.

**Usage**:

- Used for publisher routing and logging
- Part of request context for proxy/origin handling

**Format**: Hostname without protocol or path

- ✅ `publisher.com`
- ✅ `www.publisher.com`
- ❌ `https://publisher.com`
- ❌ `publisher.com/path`

#### `cookie_domain`

**Purpose**: Domain scope for non-EC cookies.

**Usage**:

- Used by non-EC cookie helpers for domain scoping
- EC cookies (`ts-ec`) use a separate computed domain derived from `domain`

**Format**: Domain with optional leading dot

- `.publisher.com` - Shares across all subdomains
- `publisher.com` - Exact domain only

**Best Practice**: Use leading dot (`.publisher.com`) for subdomain sharing.

#### `origin_url`

**Purpose**: Backend origin server URL for publisher content.

**Usage**:

- Fallback proxy target for non-integration requests
- HTML processing rewrites origin URLs to request host
- Base for relative URL resolution

**Format**: Full URL with protocol

- ✅ `https://origin.publisher.com`
- ✅ `https://origin.publisher.com:8080`
- ✅ `http://192.168.1.1:9000`
- ❌ `origin.publisher.com` (missing protocol)
- ❌ `https://user:secret@origin.example.com` (userinfo)

**Port Handling**: Includes port if non-standard (not 80/443).

**Userinfo**: `ts config validate` and `ts config push` reject an `origin_url`
with a username or password, and the error does not echo the URL. A live
config that still has one answers every publisher request with 400, because
the origin request cannot carry userinfo. Send origin credentials in a header
instead.

#### `public_origin` {#public_origin}

**Purpose**: Browser-facing Trusted Server origin used for first-party URLs emitted into rewritten creatives, including proxy, click, and injected TSJS URLs.

This is distinct from `origin_url`, which is only the backend connection target.
It is static configuration, not a value derived from request headers or
`[trusted_forwarder]`. General creative rewriting, sign/rebuild responses and
injected creative runtime URLs use this setting or its HTTPS/domain fallback.

The publisher inline SSAT/page-bids path instead uses its nonempty request
origin, which can come from an authenticated `[trusted_forwarder]`. Only an empty
request origin falls back to `publisher.public_origin` or its default. Inline
creatives do not inject the creative runtime. Configure `publisher.public_origin`
to match the browser-facing request origin if both paths should emit the same
authority.

Use `publisher.domain` or one of its subdomains for deployed traffic. The EC
cookie is scoped to `.{publisher.domain}`, independently of `cookie_domain`.
Proxy and click requests to a host outside that scope carry no EC cookie and
cannot forward the EC ID. For example, `domain = "publisher.example"` allows
`public_origin = "https://ads.publisher.example"` within that cookie scope.
This does not enable cross-origin credentials: runtime fetches still use
`credentials: 'same-origin'`, so even an in-scope endpoint on a different origin
does not receive cookies on those fetches. No CORS grants are added.

**Format**: An `http` or `https` origin with a host and optional port, without userinfo, path, query, fragment, or a trailing slash. HTTPS is recommended for deployed publisher traffic; HTTP remains supported.

App-config loading warns when an explicit origin is outside the EC cookie scope
or uses HTTP on a non-loopback host. These are advisories, not validation errors;
intentional local fixtures can still use `domain = "localhost"` with an origin
such as `http://127.0.0.1:8080`. Loopback HTTP does not trigger the transport
warning, but the differing host still triggers the cookie-scope advisory.
Diagnostics run once per normalized app-config load or construction, not on
repeated validation of the same object.

After validation, the shared configuration loader normalizes accepted values to
the URL parser's serialized origin for output and stored config. For example,
`HTTPS://ADS.EXAMPLE.COM:443` becomes `https://ads.example.com`. Parser-accepted
shorthand such as `https:ads.example.com` also becomes
`https://ads.example.com`. Invalid origin components are rejected before
normalization, not silently discarded.

**Default**: When omitted, Trusted Server uses `https://{publisher.domain}`.
Omission keeps old configuration files deserializable, not their previous URL
authority behavior. Previously root-relative creative URLs followed the serving
page's scheme, host, and port; the new default does not preserve those values.
App-config loading, including `ts config validate`, `ts config push`, and
`ts config diff`, warns when this field is omitted.
Set this field to the actual browser-facing Trusted Server endpoint, including
its port when needed, rather than the backend `origin_url`. For direct local
development on port 8080, for example, use `http://localhost:8080`.

::: warning Upgrade sequencing and rollback for `public_origin`
Older publisher schemas deny unknown fields and reject an explicit
`public_origin`. Deploy the new binary before pushing a config that sets it.
During a rolling upgrade, omitted `public_origin` emits absolute URLs on
`https://{publisher.domain}` from new binaries and root-relative URLs from old
ones. Verify that the fallback endpoint serves the proxy, click, and TSJS routes
before using that sequence. If it does not, activate the new binary and explicit
config together.

Before rolling back, remove `public_origin` and its environment override, run
`ts config validate`, and push the resulting config before restoring the old
binary. New binaries use the fallback during that interval; coordinate the
binary and config rollback if that endpoint cannot serve traffic. Old binaries
resume root-relative output. Omitting the field from a config does not preserve
an explicit origin's scheme, host, or port. Keep the public endpoint available
while previously emitted absolute creative URLs may still be used.
:::

#### `origin_host_header_override`

**Purpose**: Optional Host header to send to the publisher origin while still
connecting to the host in `origin_url`.

**Usage**:

- Connects, uses SNI, and checks certificates against `origin_url`
- Sends the configured value as the outbound HTTP `Host` header
- Useful when the origin endpoint expects a canonical publisher hostname

**Format**: Hostname with optional port, without protocol, path, query, or fragment

- ✅ `www.publisher.com`
- ✅ `www.publisher.com:8443`
- ❌ `https://www.publisher.com`
- ❌ `www.publisher.com/path`

**Default**: When omitted, Trusted Server sends the host from `origin_url`.

**Spin**: EdgeZero's Spin client cannot send a `Host` that differs from the
connection target, so Spin ignores this setting and logs a warning at settings
load. Fastly and Axum send it. Cloudflare
sends it too, which EdgeZero rates best effort because Cloudflare's routing of
the override is unqualified.

#### `origin_client_ip_header`

**Purpose**: Optional request header that carries the client IP to the publisher
origin.

The Fastly and Spin adapters strip client-spoofable forwarding headers such as
`Fastly-Client-IP` at request entry, so on those adapters the publisher origin
gets no client address in that header and sees Trusted Server's own egress
address as the peer. Set this when the origin's WAF rules, logging, rate limits,
or geolocation read a client-IP header.

**Usage**:

- Writes the client IP Trusted Server resolved into this header on every
  publisher-origin request
- Removes any client-supplied copy first, so the origin receives exactly one
  value that the client cannot choose
- Omits the header when no client IP was resolved
- Reaches the origin on template cache misses only: a template cache hit never
  contacts the origin
- On Fastly behind a fronting CDN, configure
  [`[trusted_client_ip]`](./fastly.md#cdn-fronted-client-ip) as well; without
  it the resolved address is the CDN node, not the reader. Axum, Cloudflare and
  Spin send the address their runtime reports, which `[trusted_client_ip]` does
  not change. Behind a load balancer or another CDN that is the proxy address.
  On Axum, set `EDGEZERO__ADAPTER__TRUSTED_PROXY_CIDRS` to the proxy's address
  and `EDGEZERO__ADAPTER__FORWARDING_HEADER_FAMILY` to the header family it
  sends (`forwarded` or `x-forwarded`) to send the reader's address instead

**Format**: `fastly-client-ip`, `true-client-ip`, `x-forwarded-for`, or another
`x-` header that Trusted Server does not reserve. Names starting with `x-ts-`,
the forwarding headers `x-forwarded-host` and `x-forwarded-proto`, and internal
headers such as `x-geo-country` are rejected.

- Accepted: `fastly-client-ip`, `x-real-ip`
- Rejected: `forwarded`, `x-forwarded-host`, `x-ts-client-ip-auth`

**Default**: When omitted, Trusted Server adds no client-IP header, and a
client-supplied copy of a name the adapter does not strip at request entry (for
example `X-Real-IP`) reaches the origin unchanged.

#### `proxy_secret`

**Purpose**: Secret-store key name for the HMAC-SHA256 value used to sign proxy URLs.

The referenced value is resolved from `trusted_server_secrets` at startup.
Generate it with a cryptographically secure random source; at least 32 random
bytes are recommended. Keep that value confidential, rotate it only
intentionally, and never put it in the TOML file or pushed app-config blob.

**Usage**:

- Signs `/first-party/proxy` URLs
- Signs `/first-party/click` URLs
- Validates incoming proxy requests
- Prevents URL tampering

::: danger Security Warning
Changing `proxy_secret` invalidates all existing signed URLs. Plan rotations carefully and use graceful transition periods.
:::

#### `allow_async_html_finish`

Explicit permission for integrations declaring asynchronous HTML processor completion.
Defaults to `false`. An enabled integration requiring EOF I/O without permission is
rejected with a configuration error; its requested work is not silently skipped.
Permission alone does not change processing when no async factories are registered.
No built-in integration currently declares async completion, so this setting has no
effect in a stock build.

Non-retaining processors can release ready HTML before EOF I/O on Fastly. A factory
requesting output retention delays initial delivery until EOF or overflow. Axum,
Workers and Spin currently buffer publisher responses, so enabled EOF I/O can add to
TTFB there even without stage retention. Enable only when accepting that delivery cost.

::: warning Template caching is disabled
Once an integration requiring async completion is enabled, processed HTML bypasses
shared-template caching for every page, including pages where the stage leaves the
output unchanged. Responses use `Cache-Control: no-store, private`. Caching
document-deterministic async output is tracked in
[#1397](https://github.com/IABTechLab/trusted-server/issues/1397).
:::

#### `html_finalization_timeout_ms`

Shared budget for optional asynchronous processor EOF work in milliseconds. The default
is `5000`; accepted values are `1` through `60000`. It begins after decoder/parser EOF
and does not change the auction deadline. The initial 5-second default follows the
issue example; 60 seconds is a configuration ceiling, not a recommended delivery
latency or a measured optimum. Timer expiry skips later optional I/O while
still completing downstream synchronous EOF. Timeout retains the current un-emitted
stage output; it cannot undo bytes already delivered or remote side effects.

The setting is inert without async processors. Axum, Workers and Spin enforce it with
a cooperative timer that can cancel yielding callbacks. Fastly has no timer: core
checks the budget only before and after each callback, so an integration that does
not bound its own blocking host calls can hold the response past this value.
Opted-in processed HTML bypasses shared-template caching and uses private/no-store
policy. Opted-in HTML with 206 or any
`Content-Range` bypasses rewriting and EOF work while preserving encoded bytes and
range/framing metadata. Full error HTML remains eligible and exposes actual status.
See [Asynchronous HTML processor completion](/guide/integration-guide#asynchronous-html-processor-completion).

#### `max_buffered_body_bytes`

**Purpose**: Upper bound on individual publisher body buffers: the post-rewrite
output buffer on buffered adapters, and the cumulative raw/decoded byte ceiling
on the Fastly streaming path. Opted-in async HTML processing enforces the same
cumulative raw/decoded input ceilings on every adapter and body representation.
Each buffer is limited separately; this is not an aggregate request-memory budget.
Async retention collectors, replacement candidates, auction suffixes, codec state
and adapter response buffers can coexist, so total memory may exceed this setting.
Integration-owned allocations are outside the framework's bound.

**Usage**:

- On **buffered adapters without async HTML processing** (Axum, Cloudflare, Spin)
  it caps the _decoded, post-rewrite_ output buffer for a publisher response
  processed in full. The decoder also charges a cumulative total of _decoded_
  input against the adapter's input cap (see the Axum, Cloudflare and Spin item
  below), so a decompression bomb is rejected mid-decode rather than after its
  full expansion. A compressed response whose decoded size exceeds that input
  cap fails even when the rewrite would shrink it below this value.
- On the **Fastly streaming path** the origin body is preserved as a stream, so
  the same value caps the stream twice over: the cumulative _raw_ (still
  compressed) bytes pulled from origin, and the cumulative _decoded_ bytes
  emitted by the decompressor. The decoded cap is enforced _during_
  decompression, so a decompression bomb is rejected before its expansion is
  materialized rather than after.
- On **opted-in async HTML paths**, all adapters enforce cumulative _raw_ and
  _decoded_ input ceilings for both materialized and streamed bodies, using the
  same capped decoder as the Fastly streaming path. Buffered responses also keep
  their separate post-rewrite output cap. A processor that reduces the document
  size cannot bypass these input limits.
- On **Axum, Cloudflare, and Spin** it also caps the publisher origin input for
  every response, raw ones included, before egress: the origin's encoded bytes,
  and the decoded bytes of processed HTML, or of every response on Cloudflare,
  which decodes the origin body. Cloudflare and Spin keep their
  10 MiB and 8 MiB caps when this setting is higher. On Axum it is the only
  input cap, and a raw origin response over it now fails with `502` where Axum
  buffered it with no cap.

**Behavior when exceeded**:

- On **buffered adapters** the response fails before any bytes are committed.
- On the **streaming path** the response headers are already committed when
  either cap trips, so the body is **truncated mid-stream** and the error is
  logged — the client receives a short (incomplete) body rather than a `5xx`.
  Size the cap above your largest expected decoded page so legitimate responses
  are never truncated.

**Default**: `16777216` (16 MiB). On the Fastly streaming path this is now the
sole ceiling: origin bodies are streamed rather than materialized in full, so
the previous ~10 MiB raw-body limit no longer applies.

**Minimum**: Must be at least `1`. A value of `0` is rejected at startup because
a zero-byte cap fails every non-empty publisher response.

**Environment Override**:

```bash
TRUSTED_SERVER__PUBLISHER__MAX_BUFFERED_BODY_BYTES=16777216
```

## Trusted Client IP Configuration

Use this optional section when a trusted CDN service forwards requests to the
Fastly service running Trusted Server. It lets Trusted Server use the reader's
address instead of the immediate fronting edge node's address. Fastly applies this section throughout request handling. Cloudflare, Spin,
and Axum apply it to trace setup and traced publisher-document metadata; their
ordinary request handling keeps using the runtime client address.

### `[fronted_consent_origin]` {#fronted-consent-origin}

Use this optional section when one public page origin already routes
`POST /_ts/consent` through a CDN that changes the host. For example, with
`publisher.domain = "www.example.com"`:

```toml
[fronted_consent_origin]
public = "https://www.example.com"
transport = "https://ts.example.com"
```

- `public` is the page origin, on `publisher.domain` or a subdomain.
  Only the exact configured origin matches a request.
- `transport` is the distinct HTTPS origin the runtime receives after the
  override. It can be a sibling of the public host. To find it, leave this
  section out and read the
  [log line for a rejected update](./error-reference.md#same-origin-consent-update-rejected)
  from the public page: copy its `expected` value. The line must also say
  `source=ingress`, or this mapping rejects every request.
- Write both as canonical HTTPS origins with lowercase DNS names, no trailing
  dot, credentials, path (even `/`), query or fragment. Omit port 443.
  Include a non-default port without leading zeros. IP literals and wildcards
  are not accepted.

This **replaces**, rather than extends, the normal check for this one route.
The runtime must capture the configured HTTPS ingress, and the browser must
send exactly one `Origin` matching `public` and one `Sec-Fetch-Site: same-origin`.
Direct posts from the transport page, sibling origins, and clients or proxies
that omit Fetch Metadata get `403`. A rejected withdrawal does not reach the
identity store. [Verify the browser path](./fastly.md#verify-the-request-origin)
before enabling this for readers.

These browser headers do not authenticate the CDN. If you need that assurance,
multiple page origins, URL rewriting or an origin change for `POST /_ts/api/v1/ec`,
use [authenticated forwarding](#trusted-forwarder) instead. Configuring both
sections is an error. Neither `publisher.public_origin` nor `publisher.domain`
enables the mapping by itself.

Fastly Compute supports HTTPS ingress. The managed Axum listener sees HTTP
even behind a TLS terminator, and Spin's path-only request with `spin-full-url`
does not supply ingress. Both cases fail this check. Cloudflare and Spin still
return `503` for admitted valid snapshots without an identity graph.

Deploy the updated runtime and CLI **before** pushing this section. Remove it
and push the compatible config **before** a rollback; older readers reject
unknown settings. Without it the original origin check applies again.

### `[trusted_forwarder]`

Trusted Server can accept the browser-facing authority and scheme from an
explicitly authenticated forwarder. This preserves the public origin when the
upstream leg uses plain HTTP or sends a different Host. Leave the section absent
for direct traffic. Unauthenticated forwarding headers never establish a public
origin.

```toml
[trusted_forwarder]
auth_header = "x-ts-forwarder-auth"
shared_secret = "trusted_forwarder_shared_secret"
```

Both fields are required. `shared_secret` names a key in the logical
`trusted_server_secrets` store. Generate a cryptographically random token, such
as 32 random bytes encoded as hex; the stored value must contain at least 32
ASCII graphic bytes. Length validation does not establish entropy. The
credential is redacted in diagnostics; temporary fixed-size digests are compared
in constant time and are never stored or exposed. Configure the forwarder to send
the same actual value in the header named by `auth_header`. For `ts dev proxy`,
use `auth_header = "x-ts-forwarder-auth"` and pass the local token file through
`--forwarder-secret-file`; see its
[authenticated forwarding setup](./ts-dev-proxy.md#authenticated-forwarding).

The forwarder must replace client-supplied `X-Forwarded-Host` and
`X-Forwarded-Proto` with the actual browser-facing authority and HTTP/HTTPS
scheme. The authority includes a non-default browser port. Exactly one field of
each kind and one matching authentication field are required. Lists, ambiguous
or malformed values, and hosts outside `publisher.domain` or its subdomains
cannot establish trust. Missing or invalid authentication falls back to the
runtime transport origin. Hostname case and default ports canonicalize for
comparison.

The validated request origin supplies publisher-page URL rewriting, inline
SSAT/page-bids creative URLs and trace Origin checks. It does not override the
static [`publisher.public_origin`](#public_origin) used by general creative
rewriting, sign/rebuild responses and injected creative runtime URLs. Without
an explicit `publisher.public_origin`, those paths use
`https://{publisher.domain}` even when the forwarder establishes a different
request origin.
The actual ingress URI, Host, TLS metadata, target provenance and cookie-header
fidelity remain transport facts. Trace actions still require an exact browser
Origin, same-origin Fetch Metadata, the action control, no query and an empty
body; forwarding does not expand identify CORS or relax cookie policy.

Forwarding credentials and raw forwarding fields are removed before routing,
including trace preflight returns. Authentication names cannot overlap
forwarding sources, internal controls or configured trusted-client-IP fields.
Omitted configuration stays omitted from serialized blobs. Deploy a compatible
server before enabling this section, and remove it before rolling back to an
older server.

Behind a fronting Fastly service, the request origin is the Compute domain
unless this section is configured. See
[CDN-fronted public origin](./fastly.md#cdn-fronted-public-origin) for the
front-door setup and how to verify it.

### `[trusted_client_ip]`

| Field           | Type   | Required | Description                                                      |
| --------------- | ------ | -------- | ---------------------------------------------------------------- |
| `ip_header`     | String | Yes      | Header containing exactly one reader IP address                  |
| `auth_header`   | String | Yes      | Header containing exactly one shared-secret value                |
| `shared_secret` | String | Yes      | Key in `trusted_server_secrets` for the front-door shared secret |

All three fields are required when the section exists. When the section is
absent, Trusted Server continues to use the immediate peer address, and
`ts config push` omits the section from the published config blob so instances
running an older binary keep accepting the blob.

::: warning Deploy the code before pushing the config
Once the section is configured, the pushed blob carries it, and `Settings`
rejects unknown fields. A binary that predates trusted client-IP support fails
to load a blob containing this section and returns its startup-error response.
Upgrade every instance before pushing a config that enables the section, and
restore a config without the section before rolling instances back. Getting
this order wrong takes the service down rather than degrading it.
:::

```toml
[trusted_client_ip]
ip_header = "x-ts-client-ip"
auth_header = "x-ts-client-ip-auth"
shared_secret = "trusted_client_ip_shared_secret"
```

Prefer a dedicated `x-` name for `ip_header`, as shown. `fastly-client-ip` is
also accepted and suits a fronting service dedicated to Trusted Server, but on
a service carrying other traffic a dedicated name means the front door never
modifies `Fastly-Client-IP`, so other consumers of that header keep working
unchanged. See [Fastly Setup](/guide/fastly#cdn-fronted-client-ip) for the
front-door configuration this section depends on.

The front door must overwrite both headers on every request it forwards to
Trusted Server, and must remove client-supplied copies on its other routes.
Trusted Server resolves `shared_secret` from `trusted_server_secrets` at startup.
It accepts the forwarded address only when the request has exactly one
`auth_header` value that matches the resolved secret byte-for-byte and exactly
one `ip_header` value that parses directly as IPv4 or IPv6. Values are not
trimmed or normalized. Missing, empty, duplicate, non-UTF-8, mismatched, or malformed
values do not reject the request; Trusted Server safely falls back to the
immediate peer address. Both configured headers are removed before routing.

Header names are validated case-insensitively. `ip_header` must be
`fastly-client-ip` or start with `x-`, while `auth_header` must start with `x-`.
The names must differ. Neither field may use a header name reserved for
Trusted Server's own internal signals (for example `x-forwarded-for`,
`x-geo-info-available`, `x-ts-ec`, `x-ts-tls-protocol`, or `x-ts-tls-cipher`);
the full reserved set is the internal-header list that Trusted Server strips
before forwarding to third parties. These restrictions exclude standard
sensitive headers such as `Host`, `Content-Length`, `Cookie`, and
`Authorization`, as well as every Trusted Server internal header. Choose
dedicated `x-` names that no other application or routing logic uses, because
Trusted Server removes the configured headers before routing.

Generate the referenced secret value with a cryptographically secure random
generator, encode it as hex or base64url, and store the same value only in the
front door and the physical store mapped from `trusted_server_secrets`. Put only
the key name in Trusted Server configuration. The resolved value must contain at
least 32 ASCII graphic bytes (`!` through `~`) with no whitespace, controls, DEL,
or non-ASCII bytes.

Independently of this section, the Fastly adapter treats `fastly-client-ip` as
client-spoofable and strips it at request entry, so Trusted Server does not
forward an inbound `Fastly-Client-IP` to the publisher origin. This applies
even when `[trusted_client_ip]` is absent. If the origin reads that header, set
[`publisher.origin_client_ip_header`](#origin-client-ip-header) so Trusted
Server sends the address it resolved instead. Enable it only after this section
is verified; until then the resolved address is the fronting POP.

Startup fails closed if the configured key is missing, empty, invalid UTF-8, or
resolves to an invalid shared-secret value. Every adapter removes the configured
IP and authentication headers before ordinary routing. Fastly uses them for
client-IP resolution throughout request handling. Axum, Cloudflare and Spin also
use them for the masked client IP in both trace setup and traced publisher
documents; their ordinary request
handling continues to use the runtime-provided address. Both trace surfaces omit
runtime geolocation when it describes a different address from the authenticated
reader.

**Environment Overrides**:

```bash
TRUSTED_SERVER__TRUSTED_CLIENT_IP__IP_HEADER=x-ts-client-ip
TRUSTED_SERVER__TRUSTED_CLIENT_IP__AUTH_HEADER=x-ts-client-ip-auth
TRUSTED_SERVER__TRUSTED_CLIENT_IP__SHARED_SECRET=trusted_client_ip_shared_secret
```

Because the typed environment overlay cannot create a missing section, add
`[trusted_client_ip]` and all three fields to the TOML before using these
overrides.

## Tester Cookie Configuration

Settings for the optional tester-cookie endpoints. This feature is disabled by
default and should only be enabled for intentional QA or troubleshooting flows.

### `[tester_cookie]`

| Field             | Type    | Required | Description                                                                  |
| ----------------- | ------- | -------- | ---------------------------------------------------------------------------- |
| `enabled`         | Boolean | No       | Enables routes to set and clear `ts-tester` cookie                           |
| `max_age_seconds` | Integer | No       | Lifetime of the `ts-tester` cookie in seconds. Defaults to 30 days (2592000) |

When enabled, `GET /_ts/set-tester` returns `204 No Content` and sets:

```http
Set-Cookie: ts-tester=true; Domain=<publisher.cookie_domain>; Path=/; Secure; SameSite=Lax; Max-Age=<max_age_seconds>
Cache-Control: no-store, private
```

`GET /_ts/clear-tester` returns `204 No Content` and clears the cookie:

```http
Set-Cookie: ts-tester=; Domain=<publisher.cookie_domain>; Path=/; Secure; SameSite=Lax; Max-Age=0
Cache-Control: no-store, private
```

When disabled, both routes return `404 Not Found` and do not set a cookie.

::: warning
The cookie is scoped with `[publisher].cookie_domain`, not the EC-specific
computed domain. Keep `cookie_domain` aligned with the browser scope where your
QA tooling expects to read `ts-tester`.
:::

**Example**:

```toml
[tester_cookie]
enabled = true
```

**Environment Override**:

```bash
TRUSTED_SERVER__TESTER_COOKIE__ENABLED=true
```

## EC Configuration

Settings for generating privacy-preserving Edge Cookie identifiers. The shared record service holds identity graph state, minimal consent metadata, source-domain keyed partner UIDs, and withdrawal tombstones. `ec.storage` names a declared logical store; EdgeZero bindings select its provider. The legacy `ec_store` spelling is Fastly-only. Live consent is interpreted from request cookies, headers, geolocation, and policy defaults, not separate KV persistence. See [Native EC persistence](./native-ec-persistence) for provider bindings and startup requirements.

### Migrating from `consent_store`

The legacy `[consent].consent_store` setting has been removed. Trusted Server uses a strict configuration schema, so TOML and JSON/app-config that still contain `consent_store` fail during configuration loading and prevent normal application state from being built. This is not partial consent degradation: user routes return the shared `503` startup-error response until the field is removed. Run `ts config validate` before `ts config push` to catch the stale field before deployment.

Legacy consent-store records are not read or migrated into `ec.ec_store`. Their payload schema is not authoritative EC lifecycle state, so do not copy those records into the identity store. You may retain the old store unchanged for a defined rollback window, then unlink its platform resource binding and delete it. No browser-cookie or EC identity-store migration is required.

### `[ec]`

`passphrase` is a key name in `trusted_server_secrets`; the resolved value must
be at least 32 bytes. Keep it stable to preserve EC identifier continuity.

| Field                               | Type           | Required | Description                                                                           |
| ----------------------------------- | -------------- | -------- | ------------------------------------------------------------------------------------- |
| `passphrase`                        | String         | Yes      | Publisher passphrase used as HMAC key                                                 |
| `max_age_days`                      | Integer        | No       | Positive EC cookie lifetime, 1–400 days; default 365                                  |
| `sliding_refresh`                   | Boolean        | No       | Same-value renewal on every eligible visit; default false                             |
| `send_to_bidders`                   | Boolean        | No       | Send an eligible EC to bidders as OpenRTB `user.id` (default `false`)                 |
| `ec_store`                          | String or null | No       | Legacy Fastly-only logical record-store reference; cannot be combined with `storage`  |
| `storage`                           | Table          | No       | Explicit `provider = "records"` and declared logical `store` for Fastly/Axum identity |
| `pull_sync_concurrency`             | Integer        | No       | Maximum pull-sync lookups dispatched per navigation (0 = no limit)                    |
| `cluster_trust_threshold`           | Integer        | No       | Cluster size threshold for identity trust decisions                                   |
| `cluster_recheck_secs`              | Integer        | No       | Legacy compatibility setting; cluster rechecks no longer use timestamps               |
| `partners`                          | Array          | No       | Static partner registry entries                                                       |
| `identity_budget_ms`                | Integer        | No       | Shared identity lookup budget, 1–1000 ms (default 200)                                |
| `identity_after_response_budget_ms` | Integer        | No       | After-response lookup budget, 1–5000 ms (default 2000)                                |
| `identity_providers`                | Array          | No       | Server-side identity providers (see below)                                            |
| `browser_gate`                      | String         | No       | Device-signal rule for EC creation: `lenient` (default) or `strict` (see below)       |
| `ja4_contradiction_exempt`          | String         | No       | Contradictions that do not block EC creation: `off` (default), `non_browser` or `all` |
| `forward_eids_cookie_to_origin`     | Boolean        | No       | Forward the `ts-eids` cookie to the publisher origin (default `false`)                |

`browser_gate` decides which clients may create an Edge Cookie from their trusted
device signals. Consent and the navigation policy apply under both rules.

- `lenient` (default) blocks only known non-browsers: clients whose trusted
  JA4 names a TLS client family that contradicts the User-Agent's browser
  family, such as a Chrome User-Agent over Python's TLS stack (see
  [Edge Cookies](/guide/edge-cookies#request-lifecycle)). A client without
  trusted JA4, such as one behind a proxy or on a runtime that supplies none,
  or with a JA4 the rule does not recognize, stays eligible for EC creation.
- `strict` also requires a JA4 class and a recognized User-Agent platform. A
  client without trusted JA4 creates no EC. That includes a JA4 the runtime
  returns but EdgeZero rejects as malformed, such as section 1 alone, which
  counts as no JA4 under both rules. `strict` blocks everything `lenient`
  blocks.

`ja4_contradiction_exempt` names the JA4 contradictions that stop blocking
creation under either rule:

- `off` (default) exempts nothing: every contradiction blocks.
- `non_browser` exempts a non-browser TLS stack (the rule lists only Python's
  default TLS context) behind a browser User-Agent. Use it when readers reach the site through a TLS-intercepting
  proxy, which replaces their JA4 with its own. A User-Agent of one browser
  engine over another engine's TLS stack still blocks.
- `all` exempts every contradiction, which turns the JA4 rule off.

An unknown value fails config loading. The rule runs on Fastly and on Axum
with a trusted JA4 proxy header. Cloudflare creates no ECs yet, so both keys
have no effect there.

With `forward_eids_cookie_to_origin` unset or `false`, Trusted Server still reads
`ts-eids` but strips it from the publisher-origin request, so a large EID cookie
cannot push the origin's `Cookie` header past its size limit. Set it to `true`
only for an origin that reads `ts-eids` itself.

::: tip Partner keying
`source_domain` is the canonical partner key. It matches incoming OpenRTB EID `source` values and is also used as the EC KV `ids` map key.
:::

`tcf_vendor_id` is the partner's IAB Global Vendor List ID, from 1 to 65535.
Wherever TCF applies to a reader who refuses that vendor, the partner is
withheld: pull sync skips it, `/_ts/api/v1/identify` answers it `403` without
the EC, batch sync rejects its mappings as `ineligible`, and its source's UIDs
are left out of auction `user.eids`, `x-ts-eids` and the
`__Host-ts-eids-mirror` cookie. Batch sync carries no reader consent, so it
checks the TCF or GPP string stored with the EC row, and the applicable GPP
sections (`__gpp_sid`) stored with a GPP string, which decide as on a request
whether its EU TCF section applies: set when the row is created and replaced
by the reader's current values whenever a later page load writes the row. A navigation with nothing else to write does not read the
row just to refresh them, so they can lag a reader's latest choice until the
next write, and a legacy row still over the size cap keeps its strings until a
write trims it; while `[consent].check_expiration` is on, a stored TCF source
older than `[consent].max_consent_age_days` is ignored, and a row whose every
stored TCF source is that old counts as refused. When the row stored both a TC
string and a GPP string with an EU TCF section, a refusal in either fresh one
counts. Without `tcf_vendor_id`, a partner's vendor gate in batch sync,
identify and egress is only the vendor of any identity provider that claims
its source, enabled or disabled, or of a known provider kind whose default
sources include it (for example vendor 91 for `criteo.com`); identify and
egress also require the EID-persistence purposes. Pull sync checks only the
partner's own `tcf_vendor_id`, so without it no vendor gates the pull. `ts config validate`, `push` and `diff` warn about each partner that sets none, unless such a provider
vendor already gates its source and it does not run pull sync, or it is a
SharedID source (`pubcid.org` or `sharedid.org`), which has no vendor. A
source withheld wherever GDPR applies is still listed: only its stored UIDs
are withheld, while identify and pull sync still give the partner the EC and
batch sync still accepts its mappings. An older Trusted Server rejects a config that
sets the field, so deploy the release that reads it before pushing such a
config.

`api_token` is optional. Set it to a key in `trusted_server_secrets` only when
the partner calls the inbound identify or batch-sync APIs. A partner without
`api_token` remains available for source-domain lookup, bidstream EIDs, and
outbound pull sync, but cannot authenticate to those inbound APIs.

**Example**:

```toml
[ec]
passphrase = "ec_passphrase"

[ec.storage]
provider = "records"
store = "trusted_server_kv"

[[ec.partners]]
name = "Mocktioneer SSP"
source_domain = "mocktioneer.example"
bidstream_enabled = true
# mirror_enabled = true  # mirror provider-written UIDs to a JS-readable cookie (default false)
# uid_lifetime_days = 365  # keep each provider-written UID this many days (1-365)
# tcf_vendor_id = 1234  # the partner's IAB Global Vendor List ID
# api_token = "partner_api_token"  # only for inbound identify or batch sync
# ts_pull_token = "partner_ts_pull_token"  # required when pull sync is enabled
```

**Environment Override**:

```bash
TRUSTED_SERVER__EC__PASSPHRASE=ec_passphrase
TRUSTED_SERVER__EC__STORAGE__STORE=trusted_server_kv
```

### Sending the EC to bidders

Publisher navigation auctions, `/_ts/page-bids` and `/auction` omit the EC
from OpenRTB `user.id` by default. To opt in, set `send_to_bidders = true`
under `[ec]`. Forwarding requires current-request consent, including TCF
Purposes 1 and 4 when applicable, and a matching live, consented EC record
when a store is configured. Stored and browser-supplied EIDs follow their own
consent rules.

To use the environment override `TRUSTED_SERVER__EC__SEND_TO_BIDDERS`, add an
uncommented `send_to_bidders` key to the TOML before running the typed CLI.

::: warning Upgrade sequencing and rollback
Upgrade all readers before publishing a blob with `send_to_bidders = true`.
Before rolling back, set the option to `false` or remove it, clear any
environment override or pass `--no-env`, and republish with the newer CLI.
The CLI omits the key from the blob when its value is `false`. On Fastly,
allow the updated blob to propagate before activating the older runtime.
Axum applies the published configuration at startup, so restart or redeploy
to load it. Remove the key from TOML before using an older CLI or runtime
that reads that file directly.

Rolling back to a runtime without this setting can resume sending eligible
Edge Cookies to bidders. These steps make the configuration compatible with
the older runtime; they do not preserve the new default of withholding the EC.
:::

### Configurable EC lifetime and sliding expiration

**Off by default.** DEC-13 records the team's choice of same-value renewal on
each eligible visit. With renewal on, returning readers receive `Set-Cookie` on
eligible visits.

`ec.max_age_days` defaults to 365 and accepts only integers from 1 through 400.
It controls positive `ts-ec` issuance on creation, rotation and optional renewal;
withdrawal remains Max-Age=0. Omitted defaults produce the existing one-year
cookie attributes and configuration payload. Publish settings through app config
and `ts config push`; no new serving environment read is added.

The backing record keeps a fixed 365-day lifetime that only record writes
refresh, and neither setting changes it. A lifetime above 365 days therefore lets
a cookie outlive its record: until a navigation replaces that orphaned EC,
identify answers `403` and bidders receive no stored EIDs for it.

`ec.sliding_refresh = true` renews the same held EC with its full configured
lifetime on each eligible, consented Fastly/Axum publisher document. The configured
browser gate, including trusted JA4 and strict-mode checks, and the existing
method/status/304 and asset/API eligibility rules are retained. Renewal adds no
record reads or writes; unread/unavailable state permits it, while known missing,
revoked, failed or write-failed state suppresses it. **An out-of-band revocation
of an unread record is not observed until a later request reads that record.**

An origin `ts-ec` mutation suppresses optional renewal for that response, so
renewal cannot undo an origin deletion or replacement.

Every renewing final response is private and non-storable by shared caches.
Some returning pages are already private because of assembly or ad synthesis;
other otherwise-shareable pages lose that cacheability when renewed. A neutral,
cookie-free raw template may still be cached independently. EC renewal does not
extend backing-record retention. SharedID, its consent companion and the EID
mirror keep their independent lifetimes and unchanged-value suppression.

Cloudflare and Spin do not issue EC cookies today; neither switch value enables
issuance or renewal there. Shared egress hardening applies to all four adapters
with renewal on or off: cookie-bearing responses require whole-response cache
privacy, unrelated configured cookies preserve existing cookies, and operator
cache headers cannot weaken origin field-qualified `private` policies. These
shared corrections can change responses independently of the renewal setting.
Enabling renewal on Cloudflare or Spin is follow-up work. With no new setting,
renewal stays disabled and cookie lifetime attributes preserve the live #1661
baseline, including its trusted JA4 contradiction checks. Shared cookie-privacy
and response-cookie preservation fixes also protect responses when renewal is
disabled. Explicitly changing the lifetime affects
positive issuance even when renewal is disabled. Browser retention can still be
shorter than requested; local tests do not qualify Safari/ITP behavior.

The repository design is
`docs/superpowers/specs/2026-11-23-ec-sliding-expiration-proposal-design.md`.
It is intentionally outside the published documentation site.

::: warning Upgrade sequencing and rollback
Older binaries reject unknown EC fields. Upgrade every reader of the shared
config store before publishing either non-default key through `ts config push`.
Before rolling back, remove both keys and their environment overrides and
republish the config while the newer binary is still running.
:::

An override replaces only a key the TOML already sets; it cannot add one. The
starter `[ec.storage]` table has no `provider`, so set `provider = "records"` in
the TOML for Axum rather than through
`TRUSTED_SERVER__EC__STORAGE__PROVIDER`.

### Identity providers

`[[ec.identity_providers]]` entries collect a visitor's IDs from the vendor's
first-party cookies or a provider's server on eligible publisher document
navigations and admitted EC POSTs. On publisher navigations, lookups run beside
the origin fetch. Lookups share the `identity_budget_ms` budget and are collected
before finalization. Results go into that request's single EC row write. A lookup that
times out or fails preserves the stored provider IDs and records a retry
deadline, subject to the pruning and row-size limits described below.

Lookups run only when consent allows EID persistence, and, when
`tcf_vendor_id` is set and TCF applies to the request, only with TCF vendor
consent for that vendor. A provider whose every source has an
`[[ec.partners]]` entry with its own `tcf_vendor_id` also makes no lookup while
TCF refuses each of those vendors; a provider that also resolves other sources
still runs, and egress withholds the refused partners' UIDs. They run for an EC whose row already exists, with one
exception: on the navigation that mints an EC, the page-phase lookups of
providers whose requests do not carry the EC ID (each provider kind declares
this) run against the row the navigation creates, whose consent gates them, and
their results go into the write that creates the row. If that create fails or
loses to another writer, their results are dropped. Providers that send the EC
ID, and `after_response` lookups, wait for a later eligible request. The page's own
auction starts before lookups are collected, so it never carries provider IDs
for a newly minted EC; they reach auctions from the next page load. The same vendor consent gates
egress of the provider's `sources`, even while the provider is disabled: while
it is withheld, every ID for those sources, whether a provider stored it or the
browser sent it in `ts-eids` or the `/auction` body, is left out of auction
`user.eids` and `x-ts-eids`, and `/_ts/api/v1/identify` answers the source's
partner `403` without the EC. Removing the provider's
entry removes that gate, so keep a provider with `enabled = false` while its
stored UIDs may still be live. Without `tcf_vendor_id`, a provider is gated by
the EID-persistence purposes alone, so set it for any provider that has a TCF
vendor ID, and set the partner's own `tcf_vendor_id` on its `[[ec.partners]]`
entry.

A stored provider UID must also pass its recorded `owner`: that owner must
still be configured for the source, and its own vendor consent applies as well.
Disabled providers remain configured and retain their consent gate. Renaming or
removing a provider immediately withholds its old UIDs even when the partner
remains; the next successful row write prunes them. A new owner becomes due
without receiving the former owner's UID or refresh state. Ownerless browser
and batch IDs retain their source-level consent gates. Auction `user.eids`
(including publisher HTML auctions), `x-ts-eids`, identify's `uid` and `eid`,
the `__Host-ts-eids-mirror` cookie and admin row exports all check stored
ownership. Pull-sync requests send the EC ID, not a stored provider UID.
Pruning accompanies writes and does not add a separate cleanup write.
Unparseable admin row bodies are omitted because their UID ownership cannot be
checked; parse errors remain available.

The `__Host-ts-eids-mirror` cookie does not record UID owners. When the server
rebuilds it on an eligible page navigation or EC consent POST, it checks each
UID's recorded owner and that owner's vendor consent. When it cannot rebuild
the mirror, it may leave the carried cookie unchanged. Removing or renaming a
provider does not by itself expire that cookie. Neither does refusing consent
to an alias owner's vendor if that vendor does not gate a source in the cookie.
The existing consent, source and opt-out expiry checks still apply, and readers
drop UIDs past their `exp`.

A partner's generated pull-sync owner stays configured while the
`[[ec.partners]]` entry keeps a `pull_sync_url`, even with
`pull_sync_enabled = false`. Turning pull sync off
keeps the 365-day stable default while the URL remains and no enabled identity
provider owns the source. An explicit `uid_lifetime_days` takes precedence.
Removing the URL or the partner withholds the UIDs pull sync stored and prunes
them on the next write. The generated pull-sync owner ID includes the configured
spelling of `source_domain`. Changing only its capitalization or trailing dot
counts as an owner rename, so previously pulled UIDs are withheld and pruned
even when the normalized source and URL are the same.

Every provider UID expires. One whose provider states no expiry, such as a
pulled UID, is kept for its source's UID lifetime, or 30 days without one, and
then looked up again. A provider UID that an older build stored without an
expiry expires at its row's creation time plus that lifetime; reading the row
again never extends it. A legacy pulled UID refiled between SharedID aliases
uses the lifetime of the partner that pulled it. The row stores that bound as
the UID's `exp` on its next write that has room for every bound the row
derives. Until then every read derives it again, so it never takes the place
of a stored ID, an older build does not see it, and a `uid_lifetime_days`
change moves it.

The first deploy of a build with this bound expires every such UID at once in
rows created longer ago than their source's lifetime: in practice, pulled UIDs
in rows more than a year old, or older than a shorter `uid_lifetime_days`. Each
of those sources is due again on that EC's next eligible navigation, so
returning readers bring a rise in pull-sync calls and provider lookups for them
after the deploy. `rate_limit_per_hour` and `pull_sync_rate_limit` count per EC
hash, and only Fastly enforces them, so they do not bound the total. Tell the
affected partners before deploying.

Identity providers run through the shared application on Fastly and Axum.
`ts config validate`, `push` and `diff` build every enabled provider and reject
one whose `kind` or `settings` is invalid. `ts config validate` is
adapter-agnostic. `ts config push` and `ts config diff` reject enabled providers
for Cloudflare and Spin, whose adapters refuse to start with one configured.
On Fastly and Axum, invalid enabled provider configuration, such as a `kind`
this build does not include or `settings` its kind rejects, prevents
application startup; providers are not silently disabled for individual
requests. On Fastly, lookups verify the provider's TLS
certificate, whatever `proxy.certificate_check` says.

A provider owns its `sources`: its results replace whatever the row holds for
them, and batch sync rejects them. Generic browser EID ingestion from
`ts-eids` and auction bodies cannot fill an owned source, so a source a provider
cleared on an opt-out is not refilled by those client copies. IDs accepted by a
configured provider's own cookie parser follow provider update rules; a genuinely
new valid provider cookie may clear remembered memory at an eligible commit. Legacy single-UID
records in provider-owned sources expire immediately on reads. Provider-written
IDs retain their per-UID expiry, and unowned records retain their existing
behavior. Active remembered provider opt-outs also suppress client copies from
`ts-eids` and the `/auction` body in direct, initial-page and page-bids auctions.
Client EIDs cannot clear that memory. A missing, failed or mismatched row snapshot
retains existing degraded behavior because it establishes no active opt-out.

When a provider reports an opt-out, its sources are cleared. An opt-out the
vendor's server reports is also remembered in the row for 30 days, and the
provider is not called for that EC again until the 30 days pass, unless the
vendor's cookies hold a new ID: that means the visitor opted back in, so the
opt-out is forgotten. A cookie that only repeats an ID the cookies or the row
held when the opt-out was reported does not count, because a server refresh
never rewrites the cookie; the row keeps short hashes of those IDs, not the
IDs. A vendor that issues the same ID again after an opt-back-in is called
again once the 30 days pass. If the vendor's server reports an opt-out again
after such an opt-back-in, the 30 days restart and the renewed ID counts as
opted out. An opt-out read from the vendor's cookies is not
remembered, because the cookies are read again on every navigation. It also
applies to the request it arrives on: on every route, the vendor's cookies are
read before any ID leaves the server, and the provider's sources are withheld
from the publisher auction, `/_ts/page-bids` and `/auction`, whether the ID
comes from the row or from the browser, and identify answers the source's
partner `403` without the EC. No lookup is made to do so.
An opt-out that clears a source also records its time in the row for a day, so
a slower lookup dispatched before it cannot restore the source. A slower lookup
that saw an opt-back-in in the vendor's cookies cannot erase an opt-out the
vendor's server reported after it was dispatched either.

A `NoMatch` result (including a 404 in the core framework) records a
per-provider retry-after for one hour. A request-build, transport, HTTP or
parse failure, or a timeout, records five minutes instead. Five minutes allows
recovery from transient failures; an hour reduces repeated anonymous misses,
at the cost of delaying discovery of a newly available ID. These intervals
apply to both page and after-response collection. The lookup outcome itself
does not clear stored IDs. Retry memory never takes room from an ID under the
row-size cap. IDs are sized without it, including by pull sync and batch sync.
Page-load and after-response writes keep it only as far as it still fits beside
them, and a batch-sync write whose ID fits only without it drops all of it, so
a full row may not retain backoff. A row already over the cap is never
rewritten for retry memory alone, and a change the cap rejects never writes
just to remove backoff.
Recording a miss or failure writes the EC row, so an EC for which a provider
finds no ID causes a row write about once an hour for that provider, or every
five minutes while the vendor is failing. Existing expiry pruning still
applies. While the retry-after is live the provider is skipped, including
refresh lookups. At its deadline the provider becomes eligible again. A
successful lookup or generated result, or a fresh opt-out, clears that
provider's retry-after. Cookie-only updates preserve it. An ID read from the
vendor's cookies does not make another source's failed lookup successful, so
that lookup's miss or failure interval is still recorded. Ordinary skips never
renew it.

The optional `rate_limit_per_hour` default remains unlimited; it is a
separate traffic control, shared by ECs behind one IP.

Some kinds keep private refresh state with a UID, such as a vendor refresh
token, and refresh it server side once it is due, also after the UID expires
while the state is still held. A failing refresh or lookup, a timeout, a
transport error or any non-`2xx` reply, `429` and `5xx` included, records the
retry deadline described above, so later navigations skip the vendor for that
EC until it passes. Trusted Server does not read `Retry-After`, and the deadline
is kept per EC and provider, so it bounds repeat calls for one EC but not the
total during a vendor-wide outage or quota breach.
Refresh state is never served, mirrored, forwarded or shown: the admin view
shows it as `[redacted]`. Kinds without a vendor server may generate an ID into
the EC row when the cookies hold none; only `sharedid` then sets a cookie, by
writing the ID back to Prebid's SharedID cookie (see below).

| Field                 | Type    | Required | Description                                                                           |
| --------------------- | ------- | -------- | ------------------------------------------------------------------------------------- |
| `id`                  | String  | Yes      | Stable provider ID used in logs, metrics and KV ownership                             |
| `kind`                | String  | Yes      | Provider implementation; must be one this build includes                              |
| `enabled`             | Boolean | No       | Whether the provider runs (default `true`)                                            |
| `endpoint`            | String  | No       | HTTPS lookup URL, for kinds that make a lookup; its host must be in `allowed_domains` |
| `allowed_domains`     | Array   | No       | Hosts the provider may call; required with an `endpoint`                              |
| `sources`             | Array   | Yes      | Source domains the provider owns; each needs an `[[ec.partners]]` entry               |
| `tcf_vendor_id`       | Integer | No       | TCF vendor ID that must have vendor consent                                           |
| `collect`             | String  | No       | `"page"` (default) or `"after_response"`; see below                                   |
| `rate_limit_per_hour` | Integer | No       | Most lookups per EC hash per hour; unset means unlimited. See below                   |
| `secrets.token`       | String  | No       | Key in `trusted_server_secrets` for the provider's API token                          |
| `settings`            | Table   | No       | Provider-specific settings, parsed by the provider kind                               |

A `sharedid` provider without `sources` owns `pubcid.org`. Its default
cookie is the one Prebid's SharedID `storage.name` names, before
`_sharedid` and `_pubcid`.

**Example**:

```toml
[ec]
identity_budget_ms = 200

[[ec.partners]]
name = "Example IDs"
source_domain = "ids.example.com"

[[ec.identity_providers]]
id = "example-provider"
kind = "example-kind"
endpoint = "https://ids.example.com/v1/lookup"
allowed_domains = ["ids.example.com"]
sources = ["ids.example.com"]

[ec.identity_providers.secrets]
token = "example_provider_token"
```

#### Built-in kind defaults

Each provider kind ships with defaults for its vendor's endpoint, allowed
hosts, sources, TCF vendor ID and partner entry. List the kind and add only
the values the vendor assigned to you:

```toml
[[ec.identity_providers]]
kind = "sharedid"

[[ec.identity_providers]]
kind = "id5"
[ec.identity_providers.settings]
partner_id = 1234

[[ec.identity_providers]]
kind = "criteo"
```

- A kind runs only when you write an entry for it. A release that adds a kind
  changes nothing for publishers who do not list it.
- Writing an entry turns the kind on. `enabled = false` keeps the entry but
  switches the kind off.
- A field you write replaces its default. Writing `sources` replaces the
  default sources and the partner entries generated for them.
- `id` defaults to the kind. Set it only when two entries share one kind.
- Each default source of an enabled entry that has no `[[ec.partners]]` entry
  gets one generated from the table, with `bidstream_enabled = true`. A
  written entry with the same `source_domain` replaces the generated one.
- Values the vendor assigns to you have no default and stay required: ID5
  `partner_id`, LiveRamp `placement_id` when an endpoint is set, and secret
  tokens. LiveIntent `distributor_id` stays optional.
- On GDPR traffic, IDs from a known kind's default sources reach bidders only
  with that vendor's TCF consent, whether or not the kind is listed.

| Kind         | Endpoint (allowed host)                               | Sources          | TCF vendor | Partner `atype` |
| ------------ | ----------------------------------------------------- | ---------------- | ---------- | --------------- |
| `sharedid`   | none                                                  | `pubcid.org`     | none       | 1               |
| `id5`        | `https://api.id5-sync.com/gs/v2` (`api.id5-sync.com`) | `id5-sync.com`   | 131        | 1               |
| `liveintent` | `https://idx.liadm.com/idex` (`idx.liadm.com`)        | `liveintent.com` | 148        | 3               |
| `liveramp`   | required for the envelope lookup                      | `liveramp.com`   | 97         | 3               |
| `connectid`  | none                                                  | `yahoo.com`      | 25         | 3               |
| `uid2`       | optional; required for refresh (operator and region)  | `uidapi.com`     | none       | 3               |
| `criteo`     | none                                                  | `criteo.com`     | 91         | 1               |
| `unifiedid`  | none                                                  | `adserver.org`   | 21         | 1               |

Why some values have no default:

- `sharedid` is the publisher's own first-party ID, so it has no vendor to
  consent to.
- LiveRamp's envelope lookup is opt-in, so its `endpoint` has no default. Set
  it together with a `placement_id` and the hashed-email capability.
- The UID2 refresh endpoint depends on the operator and region. UID2 is
  withheld wherever GDPR applies, so it has no TCF vendor ID.
- LiveIntent's default source covers only the default `nonId` attribute.
  Write `sources` when `resolve` asks for other attributes.

Full-form entries that write every field keep working unchanged.

`collect = "after_response"` lookups run after the response is sent, within
`identity_after_response_budget_ms`, with a configured record service and an
eligible HTML document navigation or admitted EC POST. Navigation eligibility is method-neutral and includes HTML error documents and cached-document `304` responses without Content-Type. The request's
own write must have succeeded (or had nothing to change), the row must be live,
and the EC must not have been minted on this request. A row recovered from an
orphaned cookie gets a newly minted EC, so its lookups wait for a later request.
Redirect statuses 301, 302, 303, 307 and 308 do not authorize follow-up writes. Non-HTML responses other than cached-document `304` also lose the navigation permit; HTML error documents retain it. The plain-text `5xx` that Trusted Server
generates itself, such as the `502` returned when the publisher origin is
unreachable, is not an HTML document, so no page rendered and no after-response
lookup is sent to a provider behind it. Page-phase lookups run beside the
origin fetch, so they are sent before Trusted Server learns that the origin is
unreachable. An HTML `5xx` page that the origin sends is an HTML error
document, so after-response lookups still run behind it. Results reach the row in a conditional follow-up
write. Providers run on Fastly and Axum; Axum registers this work with EdgeZero's
bounded, shutdown-drained after-response API.

::: warning Rate limit granularity
`rate_limit_per_hour` is counted per EC hash, which is derived from the client
IP, so ECs behind one IP (a NAT or carrier gateway) share the budget. On
Fastly it is enforced as a per-minute budget rounded up to at least one lookup
per minute, so any value below 60 behaves like 60 per hour. Values of 60 and
above are enforced as `ceil(value / 60)` per minute.

Only Fastly enforces Trusted Server's built-in limits. On Axum,
`rate_limit_per_hour`, `pull_sync_rate_limit` and
`ec.partners[].batch_rate_limit` are accepted but not enforced: identity
providers, pull sync and batch sync run with no built-in limit, and batch sync
never answers `429`. Apply limits at the deployment edge.
:::

**Validation**: configuration validation fails when an enabled provider's
`endpoint` is not HTTPS or its host is not in `allowed_domains`, when it claims
no sources, when a source has no `[[ec.partners]]` entry, when two enabled
providers claim the same source, or when its `id` (the kind, by default) is shared with
another enabled provider. `identity_budget_ms` must be 1–1000 and
`identity_after_response_budget_ms` 1–5000. Deploy validation also rejects an
empty `secrets.token` key name and any enabled provider whose `kind` this
build does not include. A disabled provider's `secrets.token` is
not resolved.

::: warning Rollback
A config blob that configures identity providers, or sets either identity
budget to a non-default value, cannot be loaded by a build from before
identity providers. Roll the runtime back only with a blob that leaves them
out. Rows holding a provider UID over 512 bytes also fail to load on such a
build, and an older writer drops a row's `eids` and provider opt-outs when it
rewrites the row. Rows without `retry_after` load with empty retry state.
Builds from before the retry-after fix ignore the new field and discard it
when rewriting a row, so rollback or mixed-version writers lose retry
suppression even though the row remains readable.
:::

`ts config validate`, `ts config push` and `ts config diff` also build every
enabled provider of a registered kind, so a provider-specific setting error
(for example a `liveramp` `endpoint` without `placement_id` and
`hashed_email`, or a `hashed_email` table without `[ec.hashed_email]`) fails
the command before deploy. On Fastly and Axum the same error prevents
application startup.

#### Provider kinds

This build includes the kinds below. Use the endpoint, sources and TCF vendor
ID each vendor gives you; `trusted-server.example.toml` has a commented example
of each.

| `kind`       | Server call                                               | Hashed email | Default `cookie_names`      | Lockr | `atype` | Kept for                                                                  |
| ------------ | --------------------------------------------------------- | ------------ | --------------------------- | ----- | ------- | ------------------------------------------------------------------------- |
| `id5`        | Fetch (`/gs/v2`) when no cookie holds an ID               | Yes (`hem`)  | `id5id`                     | Yes   | 1       | 30 days from each reply, refreshed after 8 hours; bare cookie ID 24 hours |
| `liveintent` | Identity exchange                                         | No           | `_lc2_fpi` (sent as `duid`) | No    | 3       | Reply's `Expires`, else 24 hours (1 h–30 d)                               |
| `liveramp`   | Optional envelope lookup by hashed email, and its refresh | Yes (`it=4`) | `_lr_env`, `idl_env`        | Yes   | 3       | 15 days                                                                   |
| `connectid`  | None                                                      | No           | `connectId`                 | No    | 3       | Cookie's `lastSynced` + `ttl`, at most 14 days                            |
| `uid2`       | Optional token refresh                                    | No           | `__uid2_advertising_token`  | Yes   | 3       | Token's `identity_expires`, else 24 hours                                 |
| `sharedid`   | None                                                      | No           | `_sharedid`, `_pubcid`      | No    | 1       | 365 days                                                                  |
| `criteo`     | None                                                      | No           | `cto_bidid`                 | No    | 1       | 24 hours                                                                  |
| `unifiedid`  | None                                                      | No           | `pbjs-unifiedid`            | No    | 1       | 24 hours                                                                  |

**UID lifetime.** The table gives how long each kind keeps an ID it writes;
without the setting below, no ID is kept past 30 days. A source can have a
lifetime of its own instead: set `uid_lifetime_days`, from 1 to 365, on its
`[[ec.partners]]` entry. Each ID a provider then writes for that source is kept
that many days from the write, in place of the kind's own period, and stays
valid on the mirror cookie for as long. An exact expiry time from the vendor,
such as a token's or a cookie's own, still applies when it is earlier. Two
kinds of source are stable and use 365 days without the setting: the sources
of an enabled `sharedid` provider, and a pull-sync partner's source that no
enabled provider claims. Set `uid_lifetime_days = 30` on such a partner to
keep the shorter period. Do not set a long lifetime for an
ID the vendor expires, such as a LiveRamp envelope: it would be sent after it
stops working. A longer lifetime does not delay a newer ID. Vendor cookies are
still read on every navigation, and a kind's refresh time is unchanged. An ID
cannot outlive its EC record, which lasts one year from its last write.

**First page view.** Every kind runs on the navigation that mints the EC,
within `identity_budget_ms`, and its results go into the write that creates the
row, because none sends the EC ID to the vendor. Partner pull sync (an
`[[ec.partners]]` entry with `pull_sync_enabled`) sends the EC ID to the
partner, so it waits for the next navigation. Kinds without a server call read their
first-party cookie, so on the first page view their IDs come only from that
cookie. In practice the first page's own auction carries no provider IDs;
they reach bid requests from the next page load.

**Lockr.** The `id5`, `liveramp` and `uid2` kinds accept
`[ec.identity_providers.settings.lockr]` (`enabled`, `cookie_names`), read
after the vendor's own cookies and never on a request that carries an EU TCF
signal (a TC string, or GPP sections that include TCF EU). That test is broader
than the visitor's jurisdiction: on a site whose CMP writes a TC string for
every visitor, Lockr cookies are never read. Each kind's
default Lockr key equals one of its own cookie names, which are already read,
so enabling Lockr with the defaults reads no extra cookie: set `cookie_names`
to the key configured in Lockr when it differs. The other kinds reject that
table.

**Hashed email.** The `id5` and `liveramp` kinds accept
`[ec.identity_providers.settings.hashed_email]` (`enabled`, `path`) to send a
signed-in visitor's hashed email. Trusted Server gets it from the publisher
endpoint in `[ec.hashed_email]`:

```toml
[ec.hashed_email]
# Your endpoint; it receives the visitor's whole Cookie header.
endpoint = "https://www.example.com/api/user/status"
# Optional cutoff, 1–1000 ms (default 100); below the phase's identity budget.
timeout_ms = 100
# Optional: the endpoint returns the plain email; Trusted Server hashes it.
# hash = "sha256"
# Optional: "GET" (default) or "POST".
# method = "POST"
# Optional, POST only: sent as is, as application/json unless a
# content-type header below says otherwise.
# body = "{}"
# Optional extra headers: a fixed value, or the value of one of the
# visitor's cookies (unquoted).
# [ec.hashed_email.headers]
# x-session = { cookie = "session" }
# Optional query parameters, in the same two forms, appended to the
# endpoint.
# [ec.hashed_email.query]
# session = { cookie = "session" }
```

The endpoint receives the cookies a browser sends to `publisher.domain`, so it
must be on `publisher.domain` or one of its subdomains, with no username or
password in the URL. `ts config validate` and `ts config push` reject any other
endpoint, and a live config that still has one logs a warning at startup.

An endpoint that authenticates with a header rather than the `Cookie` header
can take that header from a cookie. When the named cookie is missing, the
visitor cannot be signed in, so Trusted Server makes no call. Set such a
header, for example `x-session = { cookie = "session" }`, even when the
endpoint reads the `Cookie` header. Otherwise a signed-out visitor never gets a
LiveRamp envelope, so the source stays due and every navigation with a cookie
calls the endpoint and spends up to `timeout_ms` of the lookups' budget.
`rate_limit_per_hour` does not cover this call. `headers` cannot
set `Cookie`, `Host`, `Content-Length` or `Transfer-Encoding`, and `body` is
rejected without `method = "POST"`. A fixed header value, like `body`, is plain
app config: `ts config push` publishes it and `ts config diff` can print it, and
no secret-store reference exists for it. Never put an API key or other
credential in a fixed value or in `body`.

Trusted Server calls it at most once per collection phase (`page` and
`after_response` providers each make their own call), and only when an enabled
provider has a source with no live ID (a refresh never calls it) and the
request carries cookies. Each provider reads the string at its own `path` in
the JSON reply. A path uses jq path syntax limited to `.key`, `."quoted key"`
and `[index]`, for example `.user.hashes.sha256`. The value is sent as
returned: return what the vendor expects, for LiveRamp and ID5 the lowercase
hex SHA-256 of the normalised email. A value holding `@` or whitespace cannot
be a digest, so Trusted Server refuses it as a likely plain email address and
logs a warning that names the provider, never the value.

An endpoint that takes the session token in its query string rather than a
header can take it from a cookie the same way, under `[ec.hashed_email.query]`,
for example `session = { cookie = "session" }`. The parameters are appended to
the endpoint, form-encoded; a parameter the endpoint already carries fails
validation, and a missing cookie means no call. Trusted Server never logs the
status call's URL.

An endpoint that returns the signed-in visitor's plain email but no hash of it
can be used with `hash = "sha256"`. Each provider's `path` then points at the
email; Trusted Server trims it, lowercases it and sends the lowercase hex
SHA-256 of the result. A value that is not an email (no `@`, more than one, an
empty side, or whitespace inside) is refused with a warning that names the
provider, never the value. The email is held only while it is hashed and is
never sent, stored or logged.

A non-`2xx` reply, a
timeout, a body that is not JSON, a missing path or a refused value means no
hashed email: a `liveramp` lookup is
skipped and an `id5` fetch is sent without one. The hashed email is used for
that request only; it is never stored in KV, cookies, headers or logs. The
call and the lookups after it run beside the origin fetch and share the
phase's identity budget (`identity_budget_ms`, or
`identity_after_response_budget_ms`): the lookups get what the call left, so
the call never delays the origin fetch or extends the deadline. `timeout_ms`
must therefore be below the budget of each phase with a provider that enables
the capability, or validation fails. A sign-out or account change is not noticed while a stored ID
is live. The other kinds reject the table, and a provider that enables it
without `[ec.hashed_email]` fails validation.

**Opt-out.** An `id5` cookie or fetch reply whose ID is `0`, a `liveramp`
envelope lookup answered `204`, a `uid2` `optout` identity or refresh reply, and
SharedID's `_pubcid_optout` cookie report an opt-out: the provider's stored
UIDs are removed. Prebid's `_pbjs_id_optout` cookie, with any value including
empty, suppresses all provider lookups and partner EID delivery. On an eligible
navigation, providers that process the marker remove their stored UIDs. A missing
record or a vendor-consent check that skips the provider can leave stored UIDs in place. Yahoo keeps the ConnectID opt-out in local storage, which the
server cannot see, so a `connectId` cookie left after an opt-out is still read
until it expires.

**GDPR.** UID2 is not offered where GDPR applies: `uid2` is skipped there and
the row's UIDs for its source are removed, and a `liveintent` provider neither
resolves nor keeps the `uid2` attribute (`uidapi.com`).

##### `id5`

Settings: `partner_id` (required), `provider_name` (default
`trusted-server-<partner_id>`), `cookie_names`, `lockr`, `hashed_email`. When
no ID5 cookie holds a usable ID, it posts to ID5's server-side fetch endpoint
(`/gs/v2`), as ID5's
[server-side fetch documentation](https://wiki.id5.io/docs/server-side-fetch-endpoint) <!-- allow-domain: wiki.id5.io -->
describes, with `partner`, `provider`, `o`
(`server-side-fetch-api`), `u` (`https://` and the publisher domain), `top`
(1), `v` (the Trusted Server version; ID5 rejects a fetch without it),
`gdpr`, `gdpr_consent`, `us_privacy`, `gpp_string`, `gpp_sid`
(comma-joined), `ts`, `ua`, `accept_language`, `ref` (the origin of the
visitor's `Referer`), the client IP in `ipv4` or `ipv6` (routable addresses
only), and `signature`, the signature of the previous reply. The EC ID is never sent.
A reply's `ids` are stored as given; a legacy `universal_uid` goes to the
first configured source. As ID5 asks, the IDs are kept for 30 days from each
reply, and the reply's signature is kept privately and used to refresh them
after 8 hours. A reply without a signature keeps the one the fetch sent; a reply's `cache_control` is ignored. A cookie holding a fetch
reply or a bare ID is used instead of a fetch. With a hashed email the fetch also carries it
as the top-level `hem`.

##### `liveintent`

Settings: `publisher_id`, `distributor_id`, `resolve` (default `["nonId"]`),
`cookie_names`. Sends the first present first-party cookie as `duid` with the
consent and network signals; no hashed email. Each `resolve` attribute is
stored under LiveIntent's fixed source for it, which must be in `sources` (see
the example config for the list). Without a `distributor_id` LiveIntent
returns only `nonId`. Its Trade Desk ID (`thetradedesk`) is stored with
`atype` 1.

##### `liveramp`

Settings: `cookie_names`, `placement_id`, `hashed_email`,
`refresh_interval_secs` (default 1800, 60 up to below 15 days), `lockr`.
Reads the RampID envelope from `_lr_env` (LiveRamp ATS) or `idl_env`
(Prebid's identityLink). With an `endpoint` (LiveRamp's
`/api/identity/v2/envelope`), which needs `placement_id` and `hashed_email`,
a signed-in visitor without a live envelope is looked up by hashed email
(`it=4`), with the placement ID, consent and visitor IP; a visitor without a
hashed email is not looked up. An envelope obtained this way is refreshed
every `refresh_interval_secs` at `<endpoint>/refresh` (`it=19`), which needs
no hashed email; envelopes read from cookies are left to ATS. If the refresh
API rejects an envelope (`204`), it is kept for one more interval without
refresh, after which the visitor is looked up by hashed email again. LiveRamp must
approve the publisher origin for the placement. The EC ID is never sent. The
earlier Custom ID lookup and its `custom_id_namespace` setting are removed.

##### `connectid`, `sharedid`, `criteo`, `unifiedid`

Cookie-only kinds: no endpoint and no server call; each takes exactly one
source. `connectid` reads Yahoo's `connectId` JSON cookie. `sharedid` reads
Prebid's `_sharedid`, falling back to `_pubcid`; when Prebid's SharedID uses
cookie storage, it reads the cookie Prebid's SharedID module is configured to
use (its `managed_user_ids` `storage.name`) instead and `generate` defaults to
`true`. With `generate = true` and no cookie or stored ID it stores a random
UUID in the row, and a navigation writes it back to Prebid's cookie. For
SharedID, a live provider-written stored UID wins over a different cookie value.
An immediately ineligible legacy single does not block a valid new provider
cookie, including when `generate = false`. When Prebid keeps the SharedID in local
storage only, `generate` is forced off. `criteo` reads Prebid's `cto_bidid`,
percent-decoded. `unifiedid` reads the `TDID` field of Prebid's
`pbjs-unifiedid` cookie and stores it with UID `ext` `{"rtiPartner":"TDID"}`.

##### `uid2`

Settings: `identity_cookie_name` (default `__uid_2`), `cookie_names`, `lockr`.
Reads the UID2 SDK's `__uid_2` identity, then Prebid's
`__uid2_advertising_token`, then Lockr cookies. Both clients keep the token in
localStorage by default, which the server never sees: enable cookie storage.
With an `endpoint` (the operator's `/v2/token/refresh`), the cookie's refresh
token is kept privately and the token is refreshed server side from
`refresh_from`, with no API key or email. Tokens are never generated. A failed
refresh is retried after five minutes. Once the token is past its
`identity_expires`, though, the write that records that delay also drops the
expired token and its refresh token, so only the browser's cookies can renew it.

### Field Details

#### `passphrase`

**Purpose**: Secret-store key name whose resolved value is the HMAC key for EC ID generation.

**Security**:

- The key name is stored in app config; the value is stored in `trusted_server_secrets`
- Keep the value stable unless intentionally rotating EC identifiers
- Do not place the value in environment overlays or the pushed blob

**Validation**: Application startup fails if:

- Empty string

## Consent Configuration

`[consent]` controls request-local interpretation and forwarding of privacy
signals. It does not create a second consent database. The removed
`consent_store` field is rejected; omit it. Minimal consent metadata and
withdrawal state belong to the one EC record service, while each request's
consent decision comes from its live signals.

### `[consent]`

| Field                                          | Type          | Default                     | Contract                                                              |
| ---------------------------------------------- | ------------- | --------------------------- | --------------------------------------------------------------------- |
| `mode`                                         | String        | `"interpreter"`             | `interpreter` decodes signals; `proxy` forwards raw strings           |
| `check_expiration`                             | Boolean       | `true`                      | Check TCF timestamps                                                  |
| `max_consent_age_days`                         | Integer       | `395`                       | Clamped to `1..=3650`                                                 |
| `gdpr.applies_in`                              | Array[String] | EU/EEA and UK codes         | Observability only; does not synthesize consent                       |
| `us_states.all_states`                         | Boolean       | `false`                     | Apply US state rules to every US reader, including unresolved regions |
| `us_states.privacy_states`                     | Array[String] | Checked built-in state list | Jurisdictions with active comprehensive privacy laws                  |
| `us_privacy_defaults.notice_given`             | Boolean       | `true`                      | Publisher policy used for GPC-only requests                           |
| `us_privacy_defaults.lspa_covered`             | Boolean       | `false`                     | Publisher LSPA posture                                                |
| `us_privacy_defaults.gpc_implies_optout`       | Boolean       | `true`                      | Treat `Sec-GPC: 1` as sale opt-out                                    |
| `conflict_resolution.mode`                     | String        | `"restrictive"`             | `restrictive`, `newest`, or `permissive`                              |
| `conflict_resolution.freshness_threshold_days` | Integer       | `30`                        | Age difference required by `newest`                                   |

`conflict_resolution` applies when a request carries both a standalone TC
string and a GPP EU TCF section that disagree on storage (Purpose 1) or on EID
transmission (Purposes 1 and 4). `restrictive` picks the string that grants
less, `permissive` the one that grants more, and `newest` the string newer by
more than `freshness_threshold_days`, falling back to `restrictive` otherwise.
With `check_expiration = true`, each string older than `max_consent_age_days`
is dropped before conflict resolution, so an expired string never replaces a
fresh one.

In `proxy` mode Trusted Server does not decode the TC string, so it cannot
confirm TCF Purpose 1 + 4. When a TC cookie is present, it fails closed:
browser-supplied EIDs are neither forwarded in bid requests nor written to the
EC identity graph, and server-side pull sync is skipped.

```toml
[consent]
mode = "interpreter"
check_expiration = true
max_consent_age_days = 395

[consent.conflict_resolution]
mode = "restrictive"
freshness_threshold_days = 30
```

With `consent.us_states.all_states = true`, every US reader uses the US state
EC rules, even when the region is absent or is outside `privacy_states`.
Without a signal, those rules block EC creation. With the default `false`,
only listed US regions use those rules among readable regions; a US request
with a missing or unreadable region still uses the strict US rules.

The default `false` is omitted when serializing configuration, so a new CLI
can still push the default policy to a binary that predates this option.
Deploy supporting binaries before publishing `all_states = true`; older
strict readers reject the enabled key. Before rolling back to an older
binary, publish configuration with the option disabled or omitted. Allow the
managed store's propagation window and verify availability of the compatible
payload across the serving group before activating older binaries. Older
tools reading TOML directly require the new key to be removed, even if it is
set to `false`.

In `NonRegulated` jurisdictions, no signal still permits EC creation. A decoded
TCF Purpose 1 refusal (including an effective GPP EU TCF section), GPC, decoded
GPP US opt-out, or US Privacy sale opt-out blocks creation and withdraws a held
EC. The same explicit signals withdraw a held EC when jurisdiction is unknown;
missing geo alone continues to block creation without withdrawing it. Malformed
or absent decoded consent is not an explicit refusal. Proxy mode skips decoding,
so only the directly extracted GPC signal can establish these refusals there.

`applies_in` and `privacy_states` are policy inputs. Review them against the
publisher's operating jurisdictions instead of assuming the built-in lists are
legal advice.

## Response Headers

Custom headers added to all responses.

### `[response_headers]`

**Purpose**: Add custom HTTP headers to every response.

**Format**: Key-value pairs

**Example**:

```toml
[response_headers]
X-Custom-Header = "custom value"
X-Publisher-ID = "pub-12345"
X-Environment = "production"
Cache-Control = "public, max-age=3600"
```

**Environment Override**:

Override an existing header leaf by preserving its TOML key punctuation in the
environment path. Shell assignment syntax cannot contain hyphens, so use `env`:

```bash
env 'TRUSTED_SERVER__RESPONSE_HEADERS__X-CUSTOM-HEADER=updated value' \
  ts config validate
```

The overlay cannot add a header or replace the whole `response_headers` table.
Edit TOML, validate, and push again for those changes.

**Use Cases**:

- Custom measurement headers
- Cache control overrides
- Debugging identifiers
- CORS headers (if needed)

**Rejected names**: Response egress owns message framing, so these eleven names
cannot be set here: `Trailer`, `Content-Length`, and the hop-by-hop fields
`Connection`, `Keep-Alive`, `TE`, `Transfer-Encoding`, `Upgrade`,
`Proxy-Connection`, `Proxy-Authenticate`, `Proxy-Authorization`, and
`HTTP2-Settings`. Names
match case-insensitively. `ts config validate` and `ts config push` reject an
entry with any of them. A live config that predates the rule keeps loading, and
each request skips such an entry with one warning that names it.

Because the `Connection` entry is skipped, egress never sees its value, so a
field that value names still reaches the client. For example, an operator
`X-Example` entry stays on the response even when the skipped `Connection`
entry names `X-Example`.

::: warning Header Precedence
Custom headers may be overwritten by application logic. `Content-Type` is
controlled by the application. A `Content-Security-Policy` or
`X-Content-Type-Options` entry cannot remove the
[isolation headers](/guide/first-party-proxy#response-isolation) on
`/first-party/proxy` responses. A `Service-Worker-Allowed` entry is
[removed](/guide/first-party-proxy#service-workers) from those responses and
from asset-route responses.
:::

### Origin URLs in proxied response headers

Trusted Server rewrites publisher-origin URLs in page bodies to the serving
host. It applies the same mapping to URL-bearing headers on every proxied
publisher response, so the browser stays on the serving host. No configuration
is required.

| Header                                                               | Behavior                                                                                                                                     |
| -------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------- |
| `Location`, `Content-Location`                                       | An absolute or protocol-relative URL on the origin is mapped to the serving host. Relative URLs, other hosts, and other ports are unchanged. |
| `Refresh`                                                            | The URL after the delay (`0; url=...`) is mapped the same way.                                                                               |
| `Link`                                                               | Each `<...>` target and quoted `imagesrcset` candidate on the origin is mapped; `rel`, `as`, and other parameters are kept.                  |
| `Content-Security-Policy`, <br>`Content-Security-Policy-Report-Only` | Every source naming the origin gains a serving-host source beside it. Origin sources are kept; `report-uri` and `report-to` are unchanged.   |

For example, with the origin `origin.example.com` served at `www.example.com`:

```http
Location: https://origin.example.com/landing.html
Content-Security-Policy: img-src https://origin.example.com data:
```

is delivered as:

```http
Location: https://www.example.com/landing.html
Content-Security-Policy: img-src https://origin.example.com https://www.example.com data:
```

Two exceptions prevent a redirect loop. Rewriting either target would send the
browser back to the same URL, and the origin would redirect again:

- When the origin redirects to the URL being requested but under a different
  scheme from `publisher.origin_url` (for example, an `http://` origin forcing
  HTTPS), the `Location` or `Refresh` target is left unchanged.
- When the origin answers a `GET` or `HEAD` with a `Location` to the URL being
  requested, the target is left unchanged if the response sets no cookie, or
  whatever cookies it sets when `publisher.origin_host_header_override` sends a
  different `Host`. The origin is redirecting because of something Trusted
  Server sends unchanged on every retry, such as that `Host`.

Other same-scheme redirects to the current URL, such as after a form POST or
one that sets a cookie without a `Host` override, are rewritten as usual, as
is a `Refresh` reload.

`Set-Cookie` headers are not rewritten. If the origin sets a cookie with a
`Domain` attribute that does not cover the serving host (for example,
`Domain=origin.example.com` served at `www.example.com`), the browser rejects
it. A redirect to the current URL that relies on that cookie then repeats until
the browser reports too many redirects. Have the origin set host-only cookies,
or a `Domain` shared by both hosts.

Each response keeps its own per-page values. A `[response_headers]` entry for
the same header still replaces the rewritten value.

Only response headers are covered. A `<meta http-equiv="refresh">` or
`<meta http-equiv="Content-Security-Policy">` tag in the page body keeps its
origin URLs, so the browser can still navigate to the origin or block rewritten
resources. Deliver these as headers on proxied pages.

::: warning CSP and injected scripts
Host rewriting only adds serving-host sources. It does not authorize inline
content Trusted Server inserts without a nonce, or the `/static/tsjs=` bundle
when the policy allows neither `'self'` nor the serving host. Check
`script-src` (or `default-src`) on pages with a restrictive policy.

A serving-host source without a path also allows Trusted Server's own routes
on that host, including `/first-party/proxy`, which serves any target that
`/first-party/sign` signs. A policy that limited scripts to the origin now
allows those too. Set `proxy.allowed_domains` to bound what the proxy serves.
:::

## Request Signing

Configuration for Ed25519 request signing and JWKS management.

### `[request_signing]`

| Field             | Type    | Required            | Description                             |
| ----------------- | ------- | ------------------- | --------------------------------------- |
| `enabled`         | Boolean | No (default: false) | Enable request signing features         |
| `config_store_id` | String  | If enabled          | Fastly Config Store ID for JWKS         |
| `secret_store_id` | String  | If enabled          | Fastly Secret Store ID for private keys |

**Example**:

```toml
[request_signing]
enabled = true
config_store_id = "01GXXX"  # From Fastly dashboard
secret_store_id = "01GYYY"  # From Fastly dashboard
```

**Environment Override**:

```bash
TRUSTED_SERVER__REQUEST_SIGNING__ENABLED=true
TRUSTED_SERVER__REQUEST_SIGNING__CONFIG_STORE_ID=01GXXX
TRUSTED_SERVER__REQUEST_SIGNING__SECRET_STORE_ID=01GYYY
```

### Store Setup

**Config Store** (for public keys):

```bash
# Create store
fastly config-store create --name=jwks_store

# Get store ID
fastly config-store list
```

**Secret Store** (for private keys):

```bash
# Create store
fastly secret-store create --name=signing_keys

# Get store ID
fastly secret-store list
```

**Local Dev Setup** (`fastly.toml`):

```toml
[local_server.config_stores]
  [local_server.config_stores.jwks_store]
    file = "test-data/jwks_store.json"

[local_server.secret_stores]
  [local_server.secret_stores.signing_keys]
    file = "test-data/signing_keys.json"
```

See [Request Signing](/guide/request-signing) and [Key Rotation](/guide/key-rotation) for usage.

## Basic Authentication Handlers

Path-based HTTP Basic Authentication.

### `[[handlers]]`

**Purpose**: Protect specific paths with username/password authentication.

**Format**: Array of handler objects

| Field      | Type           | Required | Description                       |
| ---------- | -------------- | -------- | --------------------------------- |
| `path`     | String (Regex) | Yes      | Regular expression matching paths |
| `username` | String         | Yes      | HTTP Basic Auth username          |
| `password` | String         | Yes      | HTTP Basic Auth password          |

**Example**:

```toml
# Single handler
[[handlers]]
path = "^/_ts/admin"
username = "admin"
password = "admin_password"

# Multiple handlers
[[handlers]]
path = "^/secure"
username = "user1"
password = "secure_handler_password"

[[handlers]]
path = "^/api/private"
username = "api-user"
password = "api_handler_password"
```

**Environment Override**:

```bash
# Handler 0
TRUSTED_SERVER__HANDLERS__0__PATH="^/_ts/admin"
TRUSTED_SERVER__HANDLERS__0__USERNAME="admin"
TRUSTED_SERVER__HANDLERS__0__PASSWORD="admin_password"

# Handler 1
TRUSTED_SERVER__HANDLERS__1__PATH="^/api/private"
TRUSTED_SERVER__HANDLERS__1__USERNAME="api-user"
TRUSTED_SERVER__HANDLERS__1__PASSWORD="api_handler_password"
```

### Path Patterns

**Regex Syntax**: Standard Rust regex patterns

**Examples**:

```toml
# Exact path
path = "^/_ts/admin$"  # Only /_ts/admin

# Prefix match
path = "^/_ts/admin"   # /_ts/admin, /_ts/admin/users, /_ts/admin/settings

# Multiple paths
path = "^/(admin|secure|private)"

# File extension
path = "\\.pdf$"   # All PDF files

# Complex pattern
path = "^/api/v[0-9]+/private"  # /api/v1/private, /api/v2/private
```

**Validation**: Application startup fails if regex is invalid.

::: warning Admin coverage and passwords are validated at startup

Startup fails when no handler covers an admin route. The dynamic
`/_ts/admin/ec/{id}` route accepts any segment after `/_ts/admin/ec/`, and
Basic Auth runs on the raw path before routing, so coverage cannot be inferred
from ID-shaped samples: a pattern such as
`^/_ts/admin/ec/[a-f0-9]{64}[.][A-Za-z0-9]{6}$` is rejected. Use a prefix-level
matcher (`^/_ts/admin`, or `^/_ts/admin/ec/` alongside the other admin
patterns).

Handler expressions match the raw URI path, while a publisher origin may decode
percent-encoded aliases before routing. For a whole-site staging gate, use
`path = "^/"`; do not rely on a decoded-path prefix such as `^/secure` to protect
equivalent origin paths.

Startup also fails when any handler — admin or not — uses a placeholder or
well-known weak password (`changeme`, `password`, `admin`, or a
`replace-with-…` template value). Handler selection is first-match-wins, so a
narrow handler ahead of the admin pattern governs the paths it matches.

:::

::: warning Scope patterns to the paths you mean

Handler patterns are matched against the full request path, so a broad pattern
covers everything beneath it. The `/_ts/` namespace holds both admin routes and
browser-facing endpoints that anonymous visitors must be able to reach:

| Path                     | Called by                            |
| ------------------------ | ------------------------------------ |
| `/_ts/page-bids`         | Trusted Server JS, on SPA navigation |
| `/_ts/api/v1/identify`   | Trusted Server JS, in the browser    |
| `/_ts/api/v1/batch-sync` | Trusted Server JS, in the browser    |

A pattern such as `path = "^/_ts"` puts those behind Basic Auth. Browser
fetches never carry Basic credentials, so every visitor gets `401` — on
`/_ts/page-bids` that means no ads after any client-side navigation. Match the
admin routes specifically (`^/_ts/admin`) instead.

Upgrading from a release before `/_ts/page-bids` existed: if any handler
pattern covers it, narrow the pattern. The Trusted Server JS bundle falls back
to the deprecated `/__ts/page-bids` alias in the meantime, but that alias is
scheduled for removal
([#970](https://github.com/IABTechLab/trusted-server/issues/970)).

:::

### Security Considerations

**Password Storage**:

- `handlers[*].password` is a key name in `trusted_server_secrets`
- Store the resolved password only in the platform secret store
- Rotate passwords through the store and restart/redeploy instances

**Limitations**:

- HTTP Basic Auth (not OAuth/JWT)
- Single username/password per path
- No role-based access control
- No rate limiting (add at edge)

::: warning Production Use
Do not put handler passwords in `trusted-server.toml`, environment overlays, or
app-config blobs. Provision the referenced key in `trusted_server_secrets`
before pushing the config.
:::

## URL Rewrite Configuration

Control which hosts first-party rewriting covers.

### `[rewrite]`

| Field             | Type          | Required         | Description                                                                                         |
| ----------------- | ------------- | ---------------- | --------------------------------------------------------------------------------------------------- |
| `exclude_domains` | Array[String] | No (default: []) | Hosts never rewritten, for assets and click-through links                                           |
| `include_domains` | Array[String] | No (default: []) | When non-empty, the only hosts whose asset URLs are proxied. Does not apply to click-through links. |

**Example**:

```toml
[rewrite]
exclude_domains = [
    "*.cdn.trusted-partner.com",  # Wildcard
    "first-party.publisher.com",  # Exact match
    "localhost",                  # Development
]
include_domains = ["assets.example.com", "*.img.example.com"]
```

**Environment Override**:

The pinned EdgeZero loader cannot replace these arrays or address their elements
by index. Edit `exclude_domains` and `include_domains` in TOML, then validate and
push the file again.

### Pattern Matching

**Wildcard Patterns** (`*`):

```toml
"*.cdn.example.com"
```

Matches:

- ✅ `assets.cdn.example.com`
- ✅ `images.cdn.example.com`
- ✅ `cdn.example.com` (base domain)
- ❌ `cdn.example.com.evil.com` (different domain)

**Exact Patterns** (no `*`):

```toml
"api.example.com"
```

Matches:

- ✅ `api.example.com`
- ❌ `www.api.example.com`
- ❌ `api.example.com.evil.com`

**Normalization and precedence**:

- Both lists are trimmed and lowercased at load, so matching is case-insensitive.
- `exclude_domains` wins when a host matches both lists.
- Each `include_domains` entry must be able to equal a URL host. After
  lowercasing, an entry must be one of:
  - a host name of ASCII letters, digits, `-`, `_` and `.`, optionally prefixed with
    `*.`, with no leading or trailing `.` and no empty label;
  - an IPv4 address in dotted-quad form, such as `192.0.2.1`;
  - an IPv6 address in brackets, written the way URL hosts render it, such as
    `[2001:db8::1]` or `[::ffff:c000:201]` (not `[::ffff:192.0.2.1]`).
- Settings load and `ts config validate` reject any other `include_domains`
  entry: an empty entry, a bare `*`, a `*` other than a leading `*.`, a scheme
  (`https://`), a port, a path, spaces, an unbracketed IPv6 address, or any
  entry a URL parser would rewrite or reject, such as an invalid `xn--` label.
  Non-ASCII (internationalized) names are rejected too; write them in punycode,
  such as `xn--bcher-kva.example`.
- Empty and bare `*` entries in `exclude_domains` are dropped with a warning,
  because they never match a host. Other `exclude_domains` entries that can
  never match a host (for example `https://cdn.example.com` or
  `cdn.example.com:443`) are kept but logged with a warning at load; fix them,
  or their hosts stay proxied. This check is looser than the `include_domains`
  grammar: a trailing `.` (such as `blocked.example.com.`), a `_` and a
  wildcard IP address all match real URL hosts and are not flagged.
- `include_domains` controls which asset URLs are newly rewritten or signed. It
  is not enforced when a proxy URL is fetched: a proxy URL issued before a host
  was removed from the list (for example, in a cached creative) can still fetch
  that host, subject to `proxy.allowed_domains`. EC disclosure is independently
  evaluated against the current `proxy.identity_endpoints` and request consent
  on every fetch and redirect; old signatures do not preserve a removed grant.

::: tip
When both `include_domains` and `proxy.allowed_domains` are set, keep every
`include_domains` host inside `proxy.allowed_domains`. Otherwise a listed asset
is rewritten to a proxy URL that then fails with `403`.
:::

::: warning Upgrade sequencing and rollback for `include_domains`
An empty `include_domains` is omitted from stored JSON. A non-empty list is
serialized, and older binaries reject a blob that carries it because `[rewrite]`
uses `deny_unknown_fields`.

**Upgrading:** deploy the binary **first**, then add `include_domains` to
`trusted-server.toml`, run `ts config validate`, and push.

**Rolling back:** remove `include_domains` from the TOML, run
`ts config validate`, push the resulting blob, and only then roll back the
binary. Rolling back the binary also restores case-sensitive `exclude_domains`
matching.
:::

### Use Cases

**Trusted Partners**:

```toml
exclude_domains = ["*.approved-cdn.com"]
```

**First-Party Resources**:

```toml
exclude_domains = ["assets.publisher.com", "static.publisher.com"]
```

**Development**:

```toml
exclude_domains = ["localhost", "127.0.0.1", "*.local"]
```

**Performance** (already first-party):

```toml
exclude_domains = ["*.publisher.com"]  # Skip unnecessary proxying
```

See [Creative Processing](/guide/creative-processing#exclude-domains) for details.

## Proxy Configuration

Controls first-party proxy security settings and path-based asset routes.

### `[proxy]`

| Field                | Type          | Required             | Description                                                                                     |
| -------------------- | ------------- | -------------------- | ----------------------------------------------------------------------------------------------- |
| `allowed_domains`    | Array[String] | No (default: `[]`)   | Hosts permitted for signing, initial fetches, and redirects                                     |
| `certificate_check`  | Boolean       | No (default: `true`) | Legacy setting; verification follows adapter/platform policy                                    |
| `identity_endpoints` | Array[Table]  | No (default: `[]`)   | Explicit HTTPS origin/path EC grants for creative fetches and click redirects; empty denies all |
| `asset_routes`       | Array[Table]  | No (default: `[]`)   | Path prefixes proxied directly to configured origins                                            |

**Example**:

```toml
[proxy]
allowed_domains = [
  "assets.example.com",  # Exact match
  "*.cdn.example.com",   # Wildcard: cdn.example.com and all subdomains
]
```

**Environment Override**:

The pinned EdgeZero loader cannot replace this array or address its elements by
index. Edit `allowed_domains` in TOML, then validate and push the file again.

### Field Details

#### `allowed_domains`

**Purpose**: Allowlist of target hosts permitted for `/first-party/sign` and `/first-party/proxy`. When `integrations.prebid.external_bundle_url` is configured, this list must cover its host and any HTTPS redirect targets.

**Behavior**: Trusted Server checks the parsed host before signing a target, before fetching the initial proxy target, and before following each HTTP redirect (301/302/303/307/308). A host that does not match the list is blocked with a 403 error.

**Default - open mode**: When `allowed_domains` is absent or empty and no external Prebid bundle is configured, every valid host is allowed for signing, initial fetches, and redirects. Configuring an external Prebid bundle with an empty list fails deploy validation. Open mode supports zero-config development but should not be used in production.

**Pattern Matching**:

| Pattern              | Matches                                                            | Does not match           |
| -------------------- | ------------------------------------------------------------------ | ------------------------ |
| `assets.example.com` | `assets.example.com`                                               | `sub.assets.example.com` |
| `*.cdn.example.com`  | `cdn.example.com`, `static.cdn.example.com`, `a.b.cdn.example.com` | `evil-cdn.example.com`   |

- `"example.com"` — exact match only.
- `"*.example.com"` — matches the base domain and any subdomain at any depth.
- Matching is case-insensitive; entries are normalized to lowercase at startup.
- Blank entries are ignored.
- The `*` wildcard requires a dot boundary: `*.example.com` does **not** match `evil-example.com`.

::: danger Production Recommendation
Always configure `allowed_domains` in production. Without an explicit allowlist, clients can sign and fetch valid URLs for arbitrary hosts, including redirect targets.

```toml
[proxy]
allowed_domains = [
  "assets.example.com",
  "*.cdn.example.com",
]
```

:::

See [First-Party Proxy](/guide/first-party-proxy#proxy-allowlist) for usage details.

#### `certificate_check`

**Purpose**: Legacy compatibility setting. It does not control certificate
verification for outbound HTTPS requests, including the publisher origin,
asset routes and redirects, integrations, auction providers, and identity
providers such as EC pull sync. The selected adapter and platform determine
verification.

**Default**: `true`

`ts config validate` and `ts config push` reject `certificate_check = false`. A
live config that still sets it keeps loading: settings load logs a warning
and ignores the setting without changing the adapter or platform's TLS
policy. Remove the setting before the next push.

On Fastly, the outbound adapter checks the provider or origin certificate;
this setting cannot disable that check. Other platforms retain their own
verification policy. In particular, Cloudflare documents that
[same-zone Worker subrequests respect zone SSL rules](https://developers.cloudflare.com/workers/configuration/workers-with-page-rules/#ssl),
and [Full mode does not validate the origin certificate](https://developers.cloudflare.com/ssl/origin-configuration/ssl-modes/full/#limitations).
The Trusted Server setting does not override or strengthen that platform
policy. For local development, plain-HTTP origins remain supported.

### `[[proxy.identity_endpoints]]`

Explicitly authorize EC disclosure to selected HTTPS origin/path pairs, both on
creative fetches through `/first-party/proxy` and on `/first-party/click`
redirects. The default is empty and denies identity everywhere, so a default
deployment sends no EC on clicks either. This is independent of
`allowed_domains`, whose empty list permits valid hosts: a grant never widens
fetch permission, constrains click redirects, enables CORS, or enables identity
on managed integration assets.

::: warning One grant covers fetches and clicks
Each grant applies to both creative fetches and click redirects. An EC in
the 302 `Location` URL can appear in browser history, in `Referer` when
referrer policy permits, or in redirects that copy the query string.
`ts config proxy explain` applies `allowed_domains` and so reports no rule
for a grant whose host is outside it, even though clicks still use that grant.
:::

```toml
# DEFAULT OFF: leave absent until destinations are reviewed and approved.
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

| Field         | Validation and matching                                                                             |
| ------------- | --------------------------------------------------------------------------------------------------- |
| `id`          | Unique, 1–64 ASCII letters, digits, underscore, or hyphen; used in diagnostics                      |
| `origin`      | Absolute HTTPS DNS origin, optional nonzero port, no credentials, query, fragment, or non-root path |
| `path_exact`  | Exact case-sensitive path; mutually exclusive with `path_prefix`                                    |
| `path_prefix` | `/` or a path ending in `/`; mutually exclusive with `path_exact`                                   |

Origins reject IP literals, wildcards, non-ASCII input, trailing dots, and empty
labels; use punycode for internationalized names. Host case and explicit `:443`
normalize to the same origin; another port differs. A root slash normalizes away.
Paths begin with `/` and reject percent escapes, backslashes, whitespace/control
characters, query/fragment delimiters, and literal `.`/`..` segments.
`/events/` matches `/events/a`, but not `/events` or `/events-other/a`.
Queries do not participate: paths serving both assets and query-selected events
must be separated before granting identity.

Duplicate normalized selectors are invalid, even with different IDs. Overlaps
are allowed: exact wins, otherwise the longest prefix wins, independently of
entry order. Invalid entries fail settings load and `ts config validate`.

Matching uses the authenticated reconstructed target's serialized path; percent
escapes remaining there withhold identity. Earlier signing may already have
normalized encoded dot segments or backslashes. On redirects, the raw Location
path is also checked for percent escapes/backslashes before resolution; query
escapes alone do not disqualify a path. This policy describes the actual
reconstructed destination, not unavailable original pre-sign text.

Every hop removes reserved `ts-ec` query pairs, including carried signed values
and redirect echoes, then appends one canonical existing cookie EC only when
both the destination and request qualify. Raw `x-ts-ec` is ignored and missing
identity is never generated. Consent must be unexpired, GPC absent, and both
existing jurisdiction-based EC creation and EID persistence decisions affirmative;
when TCF applies this includes effective Purpose 1 and Purpose 4 after signal
conflict handling. Existing adapter withdrawal/marker finalization is preserved.
A vendor signature covering a stripped EC value may break.

Matching endpoints always use upstream cache bypass and make the entire response
chain private/no-store, even without EC. Unmatched resources use platform-default
caching and preserve origin policy and `Vary`; public caching is not guaranteed.
Creative sends use fixed `TrustedServer/1.0` UA, valid client Accept/Language, and
supported normalized encoding only, with no browser cookies, authorization,
referrer, or client IP. Terminal 3xx responses carrying a retained normalized
Location fail with 502. The pinned SDK can remove Location without preserving its
original presence in the finished response; that case can return a headerless
3xx instead. See the [original-evidence limitation](/guide/first-party-proxy#redirect-handling).
Click redirects apply the same grant, cookie and consent checks. When they
withhold the EC, they keep the signed target's query unchanged, including any
`ts-ec` already in it. See [First-Party Proxy](/guide/first-party-proxy)
for execution, response protections, and the separate future #982 capability.

Inspect inventory samples without fetching or changing config:

```bash
ts config proxy explain https://measurement.example.com/events/impression --json --app-config trusted-server.toml --manifest edgezero.toml --no-env
```

Explain uses the runtime evaluator and existing app-config selection/environment
overlay semantics. Without `--app-config`, `<app.name>.toml` resolves beside the
manifest; `--no-env` skips overlays. It takes no EC/consent input; conditional
eligibility is not proof of reader consent. Allowed and blocked decisions exit
0; invalid URL/configuration exits nonzero. Neither explain nor audit creates
identity grants automatically.

**Upgrade:** empty lists are omitted from stored JSON; older binaries reject
nonempty endpoint configuration. Deploy compatible binaries first, then validate
and publish rules. Old configs on new binaries immediately get default-off
identity and new header/redirect behavior. The transition withholds identity;
use a separately configured blue/green service if that gap is unacceptable.

**Rollback:** publish an old-compatible config without this field before rolling
back binaries. The old binary restores old forwarding/header behavior, a privacy
regression requiring an operator decision. Existing signed URLs reaching TS use
current rules, including after rule removal. Purge relevant shared-cache entries
where stale responses could skip evaluation; already cached browser responses
cannot be recalled. Bound rollout expectations by TTLs or use a separately
reviewed signed-URL version/cache-busting transition.

### `[[proxy.asset_routes]]`

Asset routes proxy selected first-party paths to an alternate asset origin without requiring signed `/first-party/proxy` URLs.

| Field             | Type   | Required | Description                                     |
| ----------------- | ------ | -------- | ----------------------------------------------- |
| `prefix`          | String | Yes      | Request path prefix to match                    |
| `origin_url`      | String | Yes      | Absolute `http` or `https` origin URL           |
| `path_pattern`    | String | No       | Regex matched against the incoming request path |
| `target_path`     | String | No       | Replacement path used with `path_pattern`       |
| `auth`            | Table  | No       | Optional origin authentication                  |
| `image_optimizer` | Table  | No       | Optional route-level Image Optimizer settings   |

**Example**:

```toml
[[proxy.asset_routes]]
prefix = "/assets/"
origin_url = "https://assets.example.com"
```

**Path rewrite example**:

```toml
[[proxy.asset_routes]]
prefix = "/.image/"
origin_url = "https://assets-cdn.example.com"
path_pattern = "^/\\.image/(.*)/[^/]+\\.([^/.]+)$"
target_path = "/image/upload/$1.$2"
```

**Behavior**:

- Only `GET` and `HEAD` requests use asset routes.
- Built-in and integration routes take precedence.
- The longest matching asset-route prefix wins.
- A path that is [not canonical](/guide/asset-routes#canonical-paths) gets `404` before any origin request.
- A [service worker script request](/guide/first-party-proxy#service-workers) gets `403` before any origin request.
- `path_pattern` and `target_path` must be configured together. `target_path` must not hold a `.` or `..` segment.
- `origin_url` must not include userinfo, a path, a query string, or a fragment.
- Unsafe origin response headers such as `Set-Cookie` are stripped before the response reaches the browser.

### `[proxy.asset_routes.auth]`

The first supported origin auth type is `s3_sigv4`.

| Field               | Type   | Required | Default             | Description                                                  |
| ------------------- | ------ | -------- | ------------------- | ------------------------------------------------------------ |
| `type`              | String | Yes      | none                | Must be `s3_sigv4`                                           |
| `region`            | String | Yes      | none                | AWS region used in the SigV4 credential scope                |
| `access_key_id`     | String | No       | `access_key_id`     | Default-store secret reference for the AWS access key ID     |
| `secret_access_key` | String | No       | `secret_access_key` | Default-store secret reference for the AWS secret access key |
| `session_token`     | String | No       | unset               | Optional secret key containing a session token               |
| `origin_query`      | String | No       | route default       | `preserve` or `strip`                                        |

**Example**:

```toml
[[proxy.asset_routes]]
prefix = "/.image/"
origin_url = "https://bucket.s3.us-east-1.amazonaws.com"

[proxy.asset_routes.auth]
type = "s3_sigv4"
region = "us-east-1"
origin_query = "strip"
access_key_id = "s3_access_key_id"
secret_access_key = "s3_secret_access_key"
# session_token = "s3_session_token"
```

S3 auth uses header-based AWS SigV4 with `UNSIGNED-PAYLOAD`. It is scoped to read-only asset requests and expects `origin_url` to use the S3 host that AWS validates. Credential references resolve from `trusted_server_secrets` at startup, and request signing performs no secret-store reads.

Effective `origin_query` precedence is auth-level `origin_query`, then enabled Image Optimizer `origin_query`, then the route default.

### `[proxy.asset_routes.image_optimizer]`

Route-level Image Optimizer configuration selects a reusable profile set.

| Field          | Type    | Required         | Default              | Description                                                                 |
| -------------- | ------- | ---------------- | -------------------- | --------------------------------------------------------------------------- |
| `enabled`      | Boolean | No               | `true`               | Enable Image Optimizer for the route                                        |
| `region`       | String  | Yes when enabled | none                 | Fastly IO processing region, such as `us_east`                              |
| `profile_set`  | String  | Yes when enabled | none                 | Name under `[image_optimizer.profile_sets.*]`                               |
| `origin_query` | String  | No               | `strip` when enabled | `preserve` or `strip`; effective `preserve` is rejected while IO is enabled |

**Example**:

```toml
[proxy.asset_routes.image_optimizer]
enabled = true
region = "us_east"
profile_set = "default_images"
```

### `[image_optimizer.profile_sets.<name>]`

Profile sets convert small request query controls into a closed set of Image Optimizer parameters.

| Field                | Type   | Required | Default       | Description                                      |
| -------------------- | ------ | -------- | ------------- | ------------------------------------------------ |
| `base_params`        | String | No       | `""`          | Params applied before profile-specific params    |
| `default_profile`    | String | No       | `default`     | Profile used when no profile is requested        |
| `unknown_profile`    | String | No       | `use_default` | `use_default` or `reject`                        |
| `profile_param`      | String | No       | `profile`     | Query parameter containing the profile name      |
| `aspect_ratio_param` | String | No       | `ar`          | Query parameter containing aspect ratio          |
| `debug_param`        | String | No       | `_io_debug`   | Query parameter that disables IO when set to `1` |

Profile values live under `[image_optimizer.profile_sets.<name>.profiles]` and use query-string syntax.

Profile and profile-set names are trimmed. Names within the same map that become identical after trimming are rejected, even when their values match. Empty names continue to be discarded.

```toml
[image_optimizer.profile_sets.default_images]
base_params = "quality=70&resize-filter=bicubic"
default_profile = "default"
unknown_profile = "use_default"
profile_param = "profile"
aspect_ratio_param = "ar"
debug_param = "_io_debug"

[image_optimizer.profile_sets.default_images.profiles]
default = "width=1920"
medium = "format=auto&width=828"
thumbnail = "width=150&crop=1:1,smart"
```

Supported profile parameters are `quality`, `resize-filter`, `format`, `width`, `height`, and `crop`. Unknown profile parameters fail configuration validation.

### `[image_optimizer.profile_sets.<name>.aspect_ratios]`

| Field      | Type          | Required | Description                                         |
| ---------- | ------------- | -------- | --------------------------------------------------- |
| `allowed`  | Array[String] | No       | Allowed query values such as `1-1` or `16-9`        |
| `profiles` | Array[String] | No       | Defined profiles that accept aspect-ratio overrides |

```toml
[image_optimizer.profile_sets.default_images.aspect_ratios]
allowed = ["1-1", "16-9", "4-3"]
profiles = ["medium", "thumbnail"]
```

### `[image_optimizer.profile_sets.<name>.crop_offsets]`

| Field          | Type           | Required | Default                | Description                                  |
| -------------- | -------------- | -------- | ---------------------- | -------------------------------------------- |
| `enabled`      | Boolean        | No       | `true`                 | Enable offset bucketing                      |
| `x_param`      | String         | No       | `x`                    | Query parameter for x-axis offset            |
| `y_param`      | String         | No       | `y`                    | Query parameter for y-axis offset            |
| `buckets`      | Array[Integer] | No       | `[10, 30, 50, 70, 90]` | Offset buckets in `0..=100`                  |
| `default`      | Integer        | No       | `50`                   | Offset used when input is missing or invalid |
| `when_missing` | String         | No       | `smart`                | `smart` or `none` when neither offset exists |

```toml
[image_optimizer.profile_sets.default_images.crop_offsets]
enabled = true
x_param = "x"
y_param = "y"
buckets = [10, 30, 50, 70, 90]
default = 50
when_missing = "smart"
```

See [Asset Routes](/guide/asset-routes) for request flow, S3 auth details, and Image Optimizer behavior.

## Fastly auction event destinations

For a first deployment, follow the [BigQuery quickstart](/guide/auction-bigquery).

Use `[events.destinations.<name>.fastly]` to bind a logical name to an
existing Fastly Compute log endpoint. Select the bindings in
`[telemetry.auction].destinations` to send auction events to them:

```toml
[events.destinations.warehouse.fastly]
endpoint = "ts_auction_events"

[events.destinations.archive.fastly]
endpoint = "ts_auction_archive"

[telemetry.auction]
destinations = ["warehouse", "archive"]
```

`endpoint` is the exact, case-sensitive name in the Fastly service version.
The destination list is ordered. It may not repeat a logical name or select
multiple bindings to the same physical endpoint. Unselected, structurally
valid bindings can remain configured without provisioning their endpoints.
Omit the list or set `destinations = []` to disable platform delivery. This
does not change direct Tinybird delivery, and platform-only delivery needs no
Tinybird token. Adapters without a platform event writer warn at startup and
skip platform delivery; they do not fall back to application logs.

Bindings and selections are published together in app config, not compiled
into the manifest. Reusable Fastly sandboxes keep the settings they loaded.
Allow for store propagation and old sandboxes draining when changing destinations. To use an environment override for an endpoint, declare
its `endpoint` leaf in the base TOML before running `ts config push`. Edit the
base TOML to change the destination array. With environment overlays enabled,
avoid names containing `__` or differing only by case: they cannot be mapped
unambiguously, even if no override is set.

For Fastly publication with a nonempty list, target the active production or
currently staged version and the physical Config Store linked under the
expected logical ID. `--staging` does not select a separate Config Store;
explicitly set the physical staging store name. The publication check covers
the selected endpoints on the target version and other live versions on the
service that consume that store. Known cross-service sharing is rejected;
scoped credentials can limit what sharing is visible. Managed deploy checks
the reconciled draft, and rollback checks the actual target's linked config.
Missing endpoints and unavailable required checks block publication. Removing
the last active platform destination does not require an endpoint check.

Managed Fastly deploy and rollback need read access to the linked config
document even when no endpoints are selected. A missing or unreadable document
blocks publication. Publish a base config before your first managed deploy.

Before publishing either new section, upgrade all consumers of the store or
isolate them. Endpoint checks cannot tell whether another binary understands
the document. Before rolling back to a binary that predates these settings, restore a
compatible blob that omits the new `events` and `telemetry` sections, and
allow it to propagate. An empty destination list alone is not sufficient if
new binding keys remain. See [Auction Telemetry](/guide/telemetry) for endpoint
setup and staging qualification.

## Tinybird Configuration

`[tinybird]` sends auction events directly to the Tinybird Events API. The
emitter is active only when `enabled = true`, regardless of the Fastly
auction destination list. Access-log emission is not wired.

### `[tinybird]`

| Field                  | Type           | Default                | Contract                                                           |
| ---------------------- | -------------- | ---------------------- | ------------------------------------------------------------------ |
| `enabled`              | Boolean        | `false`                | Enable auction telemetry                                           |
| `api_host`             | String         | `""`                   | Required when enabled; regional host without scheme, port, or path |
| `auction_dataset`      | String         | `"auction_events_raw"` | 1–128 ASCII letters, digits, or `_`                                |
| `auction_token_secret` | String or null | `null`                 | Store key required when enabled; resolved value must be nonempty   |
| `access_enabled`       | Boolean        | `false`                | Reserved; `true` fails startup because no emitter is wired         |
| `access_dataset`       | String         | `"access_logs_raw"`    | Reserved access-log dataset name                                   |
| `access_sample_rate`   | Number         | `0.0`                  | `0.0..=1.0`; reserved while access emission is disabled            |
| `max_body_bytes`       | Integer        | `1048576`              | At least `1024` bytes                                              |

`secret_store` and `access_token_secret` are deprecated compatibility inputs.
Both are removed during normalization; neither reaches runtime or serialized
output. New configurations use only `auction_token_secret`, whose value is
resolved through `trusted_server_secrets`.

The complete enabled example appears in
[Tinybird auction telemetry](#tinybird-auction-telemetry).

## Cache Configuration

Static and rehosted asset cache upgrades are operator-controlled. By default,
Trusted Server leaves arbitrary publisher-origin assets under origin cache
control. Add `[[cache.asset_rules]]` entries only for paths that are known to be
content-addressed or otherwise safe for the configured TTL.

### `[[cache.asset_rules]]`

Rules are evaluated in file order; the first enabled matching rule wins.
Disabled rules never match, and their matcher and policy validation is deferred
until they are enabled. Rule IDs are always normalized and must remain nonempty
and unique, including for disabled placeholders.

| Field                            | Type          | Required | Description                                                                        |
| -------------------------------- | ------------- | -------- | ---------------------------------------------------------------------------------- |
| `id`                             | String        | Yes      | Unique operator-facing rule identifier                                             |
| `enabled`                        | Boolean       | No       | Whether the rule participates in matching (default `false`)                        |
| `preset`                         | String        | Matcher  | Built-in preset such as `nextjs-static`                                            |
| `path_prefix`                    | String        | Matcher  | Request path prefix                                                                |
| `path_glob`                      | String        | Matcher  | Single glob matched against the request path                                       |
| `path_globs`                     | Array[String] | Matcher  | Multiple globs matched against the request path                                    |
| `path_regex`                     | String        | Matcher  | Regex matched against the request path                                             |
| `extensions`                     | Array[String] | Matcher  | Case-insensitive file extensions                                                   |
| `fingerprint_style`              | String        | No       | Required bundler fingerprint convention before matching                            |
| `visibility`                     | String        | No       | `public` or `private` (default `public`)                                           |
| `browser_ttl_seconds`            | Integer       | Policy   | Browser `max-age`; required for private rules and positive with `immutable = true` |
| `edge_ttl_seconds`               | Integer       | Policy   | Public rules only: TTL emitted through the runtime-specific shared-cache directive |
| `stale_while_revalidate_seconds` | Integer       | No       | Optional `stale-while-revalidate`                                                  |
| `stale_if_error_seconds`         | Integer       | No       | Optional `stale-if-error`                                                          |
| `immutable`                      | Boolean       | No       | Add `immutable` for a validated content-addressed rule                             |

An enabled rule must configure exactly one matcher. Public rules must configure
at least one of `browser_ttl_seconds` or `edge_ttl_seconds`; private rules must
configure `browser_ttl_seconds` and must not configure `edge_ttl_seconds`.
`path_glob` and `path_globs` are mutually exclusive. `immutable = true`
additionally requires a positive browser TTL and either the content-addressed
`nextjs-static` preset, `hex`, or `esbuild-base32`.

The filename fingerprint check examines the suffix immediately before the final
extension and requires a nonempty filename prefix separated by `.`, `-`, `_`,
or `~`. The accepted immutable conventions are:

- `hex`: hexadecimal suffixes of at least eight characters containing a letter,
  such as `app.0123abcd.js`;
- `esbuild-base32`: eight-character uppercase Base32 suffixes, such as
  `app-VRTVD5R5.js`.

`vite-base64-url` remains available for non-immutable cache rules, but it cannot
prove content addressing. Ordinary names such as `hero-Portrait.jpg` can match
its eight-character Base64URL shape. A matching rule whose selected fingerprint
style fails emits a debug log with the rule ID and rejected path.

Glob patterns are case-sensitive. `*` matches within a single path component,
while `**` matches recursively: `/assets/*.js` matches `/assets/app.js` but not
`/assets/vendor/app.js`; `/assets/**/*.js` matches both.

**Next.js preset example** (disabled until the publisher confirms
`/_next/static/` is content-addressed):

```toml
[[cache.asset_rules]]
id = "nextjs-static"
enabled = false
preset = "nextjs-static"
visibility = "public"
browser_ttl_seconds = 31536000
edge_ttl_seconds = 31536000
immutable = true
```

**Publisher allowlist example** (enable only for an unambiguous immutable
filename convention):

```toml
[[cache.asset_rules]]
id = "publisher-fingerprinted-assets"
enabled = false
path_globs = [
  "/assets/**/*.js",
  "/assets/**/*.css",
  "/assets/**/*.png",
  "/assets/**/*.webp",
]
fingerprint_style = "hex"
visibility = "public"
browser_ttl_seconds = 31536000
edge_ttl_seconds = 31536000
immutable = true
```

If `[cache]` is omitted or no enabled rule matches, Trusted Server preserves the
origin cache policy for publisher-origin assets. On the publisher pass-through
path, an origin `private` or `no-store` directive vetoes a matching rule. Other
origin cache directives, including `no-cache`, are replaced by the configured
policy. `Vary` is preserved, so do not assign a public immutable rule to paths
that vary by cookies or other user-specific request state.

On a configured Fastly asset-rehost route, a matching rule is authoritative
over the third-party origin's cache defaults, including `no-store`, because
Trusted Server owns the rehosted copy. A later Trusted Server or operator-applied
`private` or `no-store` directive still vetoes public policy reapplication and
removes shared-cache headers.

TS-owned validated hash URLs such as `/static/tsjs=...js?v=<hash>` use their
built-in cache policy and do not require an asset rule. Shared-cache keys for
`/static/tsjs=` must preserve `v`; otherwise a matching immutable response can
collide with the missing or mismatched version's short-TTL response.

`edge_ttl_seconds` only emits the selected runtime's shared-cache directive for
public rules. The runtime or service must also enable and consume that
directive. The checked-in Cloudflare manifests intentionally do not enable
Workers Cache: the Worker serves the full publisher gateway, not an isolated
static-only entrypoint. Emitting `Cloudflare-CDN-Cache-Control` alone must not
be treated as permission to cache every response. Any future Workers Cache
opt-in must isolate or explicitly allowlist cacheable traffic. Fastly synthetic
and final egress responses still require explicit runtime cache integration,
tracked in [#908](https://github.com/IABTechLab/trusted-server/issues/908).

## Integration Configurations

Every deploy-validated integration ID is listed here. A section is optional
unless its integration is enabled or a CLI workflow retains an explicit
disabled stub.

| Section                             | Reference                                                          |
| ----------------------------------- | ------------------------------------------------------------------ |
| `[integrations.adserver_mock]`      | [Ad Server Mock](/guide/integrations/adserver_mock)                |
| `[integrations.aps]`                | [APS](/guide/integrations/aps)                                     |
| `[integrations.datadome]`           | [DataDome](/guide/integrations/datadome)                           |
| `[integrations.didomi]`             | [Didomi](/guide/integrations/didomi)                               |
| `[integrations.google_tag_manager]` | [Google Tag Manager](/guide/integrations/google_tag_manager)       |
| `[integrations.gpt]`                | [GPT](/guide/integrations/gpt)                                     |
| `[integrations.gpt_diagnostics]`    | [GPT diagnostics](/guide/integrations/gpt-diagnostics)             |
| `[integrations.js_asset_proxy]`     | [JS Asset Proxy](#js-asset-proxy-integration) (no dedicated guide) |
| `[integrations.lockr]`              | [lockr](/guide/integrations/lockr)                                 |
| `[integrations.nextjs]`             | [Next.js](/guide/integrations/nextjs)                              |
| `[integrations.osano]`              | [Osano](/guide/integrations/osano)                                 |
| `[integrations.permutive]`          | [Permutive](/guide/integrations/permutive)                         |
| `[integrations.prebid]`             | [Prebid](/guide/integrations/prebid)                               |
| `[integrations.sourcepoint]`        | [Sourcepoint](/guide/integrations/sourcepoint)                     |
| `[integrations.testlight]`          | [Testlight](/guide/integrations/testlight)                         |

### Common Fields

All integrations support an `enabled` flag. Defaults vary by integration and only
apply when the integration section exists in `trusted-server.toml`.

| Field     | Type    | Description                    |
| --------- | ------- | ------------------------------ |
| `enabled` | Boolean | Enable/disable the integration |

### Ad Server Mock Integration

**Section**: `[integrations.adserver_mock]`

This integration is the optional auction mediator selected by
`auction.mediator = "adserver_mock"`; it is not an OpenRTB provider.

| Field                  | Type           | Default  | Contract                                          |
| ---------------------- | -------------- | -------- | ------------------------------------------------- |
| `enabled`              | Boolean        | `false`  | Enable mediator registration                      |
| `endpoint`             | URL            | Required | Mediation service URL                             |
| `timeout_ms`           | Integer        | `500`    | `1..=60000` milliseconds                          |
| `price_floor`          | Number or null | `null`   | Optional minimum accepted CPM                     |
| `context_query_params` | Object         | `{}`     | Maps admitted auction-context keys to query names |

### APS Browser Integration

**Section**: `[integrations.aps]`

| Field            | Type    | Default            | Contract                               |
| ---------------- | ------- | ------------------ | -------------------------------------- |
| `enabled`        | Boolean | `false`            | Enable browser-side APS behavior       |
| `rendering_mode` | String  | `"trusted_server"` | `trusted_server` or `publisher_native` |

Server endpoint, timeout, account, inventory, and debug settings belong to an
`aps` provider and its `profile_config`, not this browser section. See
[APS](/guide/integrations/aps).

### DataDome Integration

**Section**: `[integrations.datadome]`

The [DataDome guide](/guide/integrations/datadome) explains request behavior
and exclusion-rule syntax. This table covers every canonical top-level field:

| Field                                  | Type           | Default                          | Contract                                                        |
| -------------------------------------- | -------------- | -------------------------------- | --------------------------------------------------------------- |
| `enabled`                              | Boolean        | `false`                          | Enable DataDome registration                                    |
| `sdk_origin`                           | URL            | `https://js.datadome.co`         | Browser SDK origin                                              |
| `api_origin`                           | URL            | `https://api-js.datadome.co`     | Browser signal API origin                                       |
| `cache_ttl_seconds`                    | Integer        | `3600`                           | `60..=86400` seconds                                            |
| `rewrite_sdk`                          | Boolean        | `true`                           | Rewrite matching SDK URLs                                       |
| `enable_protection`                    | Boolean        | `false`                          | Call the Protection API before route matching                   |
| `server_side_key_secret_name`          | String or null | `null`                           | Secret-store key required when protection is enabled            |
| `protection_api_origin`                | URL            | `https://api-fastly.datadome.co` | Protection API origin                                           |
| `timeout_ms`                           | Integer        | `1500`                           | `1..=10000` milliseconds                                        |
| `protection_excluded_methods`          | Array[String]  | `["OPTIONS"]`                    | Methods that bypass protection                                  |
| `protection_excluded_asns`             | Array[Integer] | `[]`                             | Client ASNs that bypass protection                              |
| `protection_excluded_ip_cidrs`         | Array[String]  | `[]`                             | Inline client-IP CIDRs that bypass protection                   |
| `protection_excluded_ip_cidr_sources`  | Array[Object]  | `[]`                             | Config-store sources of client-IP CIDRs that bypass protection  |
| `protection_ip_list_cache_ttl_seconds` | Integer        | `300`                            | `1..=86400` seconds                                             |
| `protection_exclusion_rules`           | Array[Object]  | Static-asset path-regex rule     | Ordered typed exclusion rules                                   |
| `protection_test_bypass`               | Object or null | `null`                           | Access-controlled test bypass; disabled when present by default |
| `enable_graphql_support`               | Boolean        | `false`                          | Reserved; `true` is accepted but ignored in v1                  |
| `client_side_key`                      | String         | `""`                             | Key used for browser-tag injection                              |
| `inject_client_side_tag`               | Boolean        | `true`                           | Inject only when `client_side_key` is nonempty                  |
| `client_side_tag_url`                  | String         | `/integrations/datadome/tags.js` | Root-relative or HTTPS injection URL                            |
| `client_side_configuration`            | JSON value     | `{ "ajaxListenerPath": true }`   | Value assigned to `window.ddoptions`                            |

Each `protection_excluded_ip_cidr_sources` item requires `key` and defaults
`config_store` to `datadome-ip-bypass`. Each
`protection_exclusion_rules` item requires `id` (legacy alias `name`), defaults
`enabled` to `true`, defaults `methods` to every method, and selects one typed
matcher: `path_exact`, `path_prefix`, `path_regex`,
`query_param_non_empty`, `asn`, `ip_cidr`, or `ip_cidr_source`.

When `protection_test_bypass` is present, its `enabled` field defaults to
`false`; `credential_secret_name` identifies the secret-store key and becomes
required only when the bypass is enabled. The resolved credential must contain
at least 32 bytes.

The deprecated `server_side_key_secret_store` and nested
`credential_secret_store` inputs are accepted and discarded. Do not add them
to new configurations.

### Didomi Integration

**Section**: `[integrations.didomi]`

| Field        | Type           | Default                          | Contract                                                            |
| ------------ | -------------- | -------------------------------- | ------------------------------------------------------------------- |
| `enabled`    | Boolean        | `true`                           | Enable the reverse proxy when the section exists                    |
| `proxy_path` | String or null | `/integrations/didomi/consent`   | No trailing slash, repeated slash, dot segment, or unsafe character |
| `sdk_origin` | URL            | `https://sdk.privacy-center.org` | SDK upstream                                                        |
| `api_origin` | URL            | `https://api.privacy-center.org` | API upstream                                                        |

See [Didomi](/guide/integrations/didomi) for the routed endpoint shapes.

### Google Tag Manager Integration

**Section**: `[integrations.google_tag_manager]`

| Field                  | Type    | Default                            | Contract                                            |
| ---------------------- | ------- | ---------------------------------- | --------------------------------------------------- |
| `enabled`              | Boolean | `false`                            | Enable tag-gateway routes and rewriting             |
| `container_id`         | String  | Required                           | `GTM-` followed by 4–20 uppercase letters or digits |
| `upstream_url`         | URL     | `https://www.googletagmanager.com` | Script upstream                                     |
| `cache_max_age`        | Integer | `900`                              | `60..=86400` seconds                                |
| `max_beacon_body_size` | Integer | `65536`                            | `1024..=1048576` bytes                              |

See [Google Tag Manager](/guide/integrations/google_tag_manager).

### GPT Integration

**Section**: `[integrations.gpt]`

| Field                     | Type           | Default                 | Contract                                   |
| ------------------------- | -------------- | ----------------------- | ------------------------------------------ |
| `enabled`                 | Boolean        | `true`                  | Enable GPT when the section exists         |
| `gam_attribution_enabled` | Boolean        | `false`                 | Add page-level `ts=true` targeting         |
| `script_url`              | URL            | Google's secure GPT URL | Bootstrap source                           |
| `cache_ttl_seconds`       | Integer        | `3600`                  | `60..=86400` seconds                       |
| `rewrite_script`          | Boolean        | `true`                  | Rewrite matching GPT script URLs           |
| `slim_prebid_url`         | String or null | `null`                  | Optional script loaded after `window.load` |

`slim_prebid_url` does not deliver the Trusted Server Prebid installer, which
ships inside the packaged Prebid artifact. A URL that still points at the
retired standalone route, `/static/tsjs=tsjs-prebid.min.js`, receives a 404.

See [GPT](/guide/integrations/gpt).

### GPT Diagnostics Integration

**Section**: `[integrations.gpt_diagnostics]`

Both fields default to `false`:

| Field                | Type    | Contract                                                         |
| -------------------- | ------- | ---------------------------------------------------------------- |
| `enabled`            | Boolean | Make the GPT diagnostics module available for activated sessions |
| `trace_page_enabled` | Boolean | Enable the mobile trace endpoint; requires `enabled = true`      |

Individual browser sessions still require the activation flow in
[GPT diagnostics](/guide/integrations/gpt-diagnostics). The mobile endpoint does
not activate tracing on a GET. Before enabling it, accept the documented
same-origin visibility and privacy implications of cookie health, masked network
facts and browser-carried auction evidence.

### JS Asset Proxy Integration

**Section**: `[integrations.js_asset_proxy]`

Serves explicitly configured third-party JavaScript assets from first-party
paths. Each asset maps one exact publisher-facing path to one exact HTTPS
upstream URL and can independently enable proxying, disable proxying, or block
matching script tags in publisher HTML. There is no dedicated integration
guide; the registered routes appear in the
[API reference](/guide/api-reference#integration-endpoints).

| Field               | Type    | Default | Contract                                      |
| ------------------- | ------- | ------- | --------------------------------------------- |
| `enabled`           | Boolean | `false` | Enable asset proxying and HTML rewriting      |
| `cache_ttl_seconds` | Integer | None    | Optional downstream cache TTL for every asset |
| `assets`            | Array   | `[]`    | Asset mappings; required when enabled         |

Each `[[integrations.js_asset_proxy.assets]]` entry:

| Field               | Type    | Default   | Contract                                                  |
| ------------------- | ------- | --------- | --------------------------------------------------------- |
| `path`              | String  | Required  | Exact first-party request path served by Trusted Server   |
| `origin_url`        | String  | Required  | Exact upstream JavaScript URL fetched and match-rewritten |
| `proxy`             | String  | `enabled` | `enabled`, `disabled`, or `blocked` (removes script tags) |
| `cache_ttl_seconds` | Integer | None      | Optional per-asset downstream cache TTL override          |

JS Asset Proxy decides first for each script whose `src` matches an asset's
`origin_url`, before other integrations rewrite the tag: `enabled` serves it
from `path`, `blocked` removes the script, and `disabled` leaves it to other
integrations.

While `[integrations.prebid]` is enabled, an `enabled` asset whose `origin_url`
matches Prebid `script_patterns` fails `ts config validate` and server startup,
because it would load a second Prebid.js next to the managed bundle. Use
`proxy = "disabled"` to let Prebid intercept the script, or `proxy = "blocked"`
to remove it.

### lockr Integration

**Section**: `[integrations.lockr]`

| Field               | Type            | Default                                             | Contract                                 |
| ------------------- | --------------- | --------------------------------------------------- | ---------------------------------------- |
| `enabled`           | Boolean         | `true`                                              | Enable lockr when the section exists     |
| `app_id`            | String          | Required                                            | Nonempty lockr application ID            |
| `api_endpoint`      | URL             | `https://identity.loc.kr`                           | API origin                               |
| `sdk_url`           | URL             | `https://aim.loc.kr/identity-lockr-trust-server.js` | SDK source                               |
| `cache_ttl_seconds` | Integer         | `3600`                                              | `60..=86400` seconds                     |
| `rewrite_sdk`       | Boolean         | `true`                                              | Rewrite matching SDK URLs in static HTML |
| `rewrite_sdk_host`  | Boolean or null | `null`                                              | Deprecated and ignored                   |
| `origin_override`   | URL or null     | `null`                                              | Optional upstream `Origin` override      |

The dedicated trust-server SDK uses the relative API prefix `/integrations/lockr/api`.
A browser guard resolves root-relative Lockr XHR API URLs against the page origin,
independently of any `<base href>`. It does not intercept `fetch` or `sendBeacon`,
or reroute arbitrary absolute third-party URLs. Matching static SDK URLs are
rewritten to an absolute first-party URL using the request scheme and host, so
an external `<base href>` does not change the SDK destination either.

::: warning SDK migration
Trusted Server no longer mutates private SDK host fields or polls for SDK
initialization. Custom `sdk_url` builds must route their own API requests through
the first-party proxy; builds that depended on the removed SDK-host shim need
migration. Unreplaced legacy SDKs also need their own proxy routing. In particular,
`rewrite_sdk = false` leaves static HTML SDK tags unchanged, but matching dynamic
SDK insertions remain intercepted by the browser module regardless of that flag.
:::

See [lockr](/guide/integrations/lockr).

### Prebid Integration

`[integrations.prebid]` owns browser behavior only. Server endpoint, provider
timeout, routing, profile debug/test controls, consent forwarding, bidder-param
overrides, and notification suppression belong under `[auction]`.

| Browser field                        | Type          | Default                                                                | Description                                                                    |
| ------------------------------------ | ------------- | ---------------------------------------------------------------------- | ------------------------------------------------------------------------------ |
| `enabled`                            | Boolean       | `true`                                                                 | Enable browser bundle injection, interception, and the `trustedServer` adapter |
| `account_id`                         | String        | `None`                                                                 | Optional account value injected into browser Prebid configuration              |
| `timeout_ms`                         | Integer       | `1000`                                                                 | Browser Prebid.js timeout; independent of every server provider timeout        |
| `debug`                              | Boolean       | `false`                                                                | Browser Prebid.js debug flag; independent of server profile debug              |
| `relay_soft_vendor_exception`        | Boolean       | `false`                                                                | Testing-only relay basic-ads soft vendor exception; omit in production         |
| `client_side_bidders`                | Array[String] | `[]`                                                                   | Bidders kept on native browser adapters                                        |
| `excluded_gam_ad_unit_path_suffixes` | Array[String] | `[]`                                                                   | GAM suffixes excluded from Trusted Server refresh auctions                     |
| `script_patterns`                    | Array[String] | `["/prebid.js", "/prebid.min.js", "/prebidjs.js", "/prebidjs.min.js"]` | Publisher Prebid script paths intercepted by Trusted Server                    |
| `external_bundle_url`                | String        | Required when enabled                                                  | HTTPS publisher-specific Prebid.js bundle URL                                  |
| `external_bundle_sha256` / `*_sri`   | String        | Required when enabled                                                  | Combined artifact integrity and cache metadata                                 |
| `managed_user_ids`                   | Array[Table]  | `[]`                                                                   | Prebid User ID modules Trusted Server installs and keeps installed (see below) |

Server-side bidder codes are derived from validated `[auction.bidders.*]`
routes and injected into the browser. There is no second server bidder list in
`[integrations.prebid]`. Client-side demand needs a native adapter in the
publisher's build. TS preserves all bidder codes the server plan does not own.

**Example**:

```toml
[integrations.prebid]
enabled = true
timeout_ms = 1000
debug = false
client_side_bidders = ["rubicon"]
external_bundle_url = "https://assets.example.com/prebid/trusted-prebid.js"
external_bundle_sha256 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
external_bundle_sri = "sha384-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
script_patterns = ["/prebid.js", "/prebid.min.js"]

[[integrations.prebid.managed_user_ids]]
name = "sharedId"

[integrations.prebid.managed_user_ids.storage]
type = "cookie"
name = "_sharedid"
expires = 15
refresh_in_seconds = 1800

[proxy]
allowed_domains = ["assets.example.com"]

[auction.providers.pbs-main]
protocol = "openrtb-2.6"
profile = "prebid-server"
endpoint = "https://prebid.example.com/openrtb2/auction"
routing = "explicit"

[auction.providers.pbs-main.profile_config]
debug = false
test_mode = false
consent_forwarding = "both"
bid_param_overrides = { example-server = { placement = "example-placement" } }

[[auction.providers.pbs-main.profile_config.bid_param_override_rules]]
when.bidder = "example-server"
when.zone = "header"
set = { placement = "example-header-placement" }

[auction.providers.pbs-main.notifications]
suppress_all = false
suppress_seats = ["example-seat"]

[auction.bidders.example-server]
provider = "pbs-main"
```

**Environment override**:

```bash
env 'TRUSTED_SERVER__INTEGRATIONS__PREBID__ENABLED=true' \
  'TRUSTED_SERVER__INTEGRATIONS__PREBID__TIMEOUT_MS=1000' \
  'TRUSTED_SERVER__AUCTION__PROVIDERS__PBS-MAIN__PROFILE_CONFIG__DEBUG=true' \
  ts config validate
```

Environment overlays only replace existing scalar leaves. Keep
`client_side_bidders`, provider profile tables, bidder-parameter overrides, and
rules in TOML, then validate and push the edited file.

**Managed User ID modules**:

Each `[[integrations.prebid.managed_user_ids]]` entry names a Prebid
`userSync.userIds` module that Trusted Server installs on the page and
reinstates whenever publisher JavaScript replaces the User ID configuration.
Trusted Server does not interpret module-specific fields; every registered
module uses the same vendor-neutral surface. The managed `name` must match a
`configNames` entry in the checked-in `user_id_modules.json` registry:

| Field                        | Type    | Default                        | Description                                                                          |
| ---------------------------- | ------- | ------------------------------ | ------------------------------------------------------------------------------------ |
| `name`                       | String  | Required                       | Prebid `userSync.userIds` entry name, for example `sharedId`. Unique across entries  |
| `params`                     | Table   | `{}`                           | Module-specific parameters, forwarded to Prebid unchanged                            |
| `storage.type`               | String  | `cookie`                       | Browser storage: `cookie` or `html5`                                                 |
| `storage.name`               | String  | Required when `storage` exists | Cookie or local-storage key the module reads and writes                              |
| `storage.expires`            | Integer | Prebid's own default           | Storage lifetime in days; must be at least 1. Any per-module ceiling is the module's |
| `storage.refresh_in_seconds` | Integer | Prebid's own default           | Seconds before the module may refresh the stored value; must be at least 1           |

The publisher's build must include the managed provider, `userId`,
`consentManagementTcf`, and `tcfControl`. The installer checks registered modules
before seeding any TS-managed entry. The operator must qualify the bundle with
the publisher's consent setup. See [Prebid](/guide/integrations/prebid) for the
hard cutover from the previous bundle configuration.

Persisting a resolved ID into the Edge Cookie identity graph additionally
requires a matching `[[ec.partners]]` entry whose `source_domain` equals the
module's OpenRTB EID source, and, when a TCF signal is present, consent to
TCF Purpose 1 and Purpose 4.

`managed_user_ids` is an array of tables, so it cannot be set through a
`TRUSTED_SERVER__` environment variable; the scalar overlay only replaces leaves
the published TOML already declares. See
[Managed User ID modules](/guide/integrations/prebid#managed-user-id-modules)
for consent, timing, privacy, degraded behavior, and validation guidance.

**Script Pattern Matching**:

The `script_patterns` configuration determines which Prebid scripts are intercepted and replaced with empty JavaScript responses. This prevents client-side Prebid.js from loading when using server-side bidding.

- **Suffix matching**: `/prebid.min.js` matches any URL ending with that path
- **Wildcard patterns**: `/static/prebid/*` matches paths under that prefix
- **Disable interception**: Set `script_patterns = []` to keep client-side Prebid

See [Prebid Integration](/guide/integrations/prebid) for full details.

**Server Bid Param Override Surfaces**:

These fields belong under
`[auction.providers.<id>.profile_config]` for a `prebid-server` provider:

- `bid_param_overrides`: static per-bidder shallow-merge overrides;
- `bid_param_zone_overrides`: per-bidder, per-zone shallow-merge overrides; and
- `bid_param_override_rules`: canonical ordered rules with `when` matchers and
  `set` objects.

Compatibility-shaped fields are normalized into the same profile-local runtime
engine. Explicit rules run after compatibility-derived rules, so later rules
win on conflicts.

### Next.js Integration

**Section**: `[integrations.nextjs]`

| Field                        | Type          | Default                   | Contract                                           |
| ---------------------------- | ------------- | ------------------------- | -------------------------------------------------- |
| `enabled`                    | Boolean       | `false`                   | Enable Next.js integration                         |
| `rewrite_attributes`         | Array[String] | `["href", "link", "url"]` | Nonempty set of structured payload keys to rewrite |
| `max_combined_payload_bytes` | Integer       | `10485760`                | Maximum combined RSC payload size in bytes         |

**Example**:

```toml
[integrations.nextjs]
enabled = true
rewrite_attributes = ["href", "link", "url", "src"]
max_combined_payload_bytes = 10485760
```

**Environment Override**:

```bash
TRUSTED_SERVER__INTEGRATIONS__NEXTJS__ENABLED=true
TRUSTED_SERVER__INTEGRATIONS__NEXTJS__MAX_COMBINED_PAYLOAD_BYTES=10485760
```

Edit `rewrite_attributes` in TOML because the overlay cannot replace arrays.

### Osano Integration

**Section**: `[integrations.osano]`

| Field     | Type    | Default | Description                             |
| --------- | ------- | ------- | --------------------------------------- |
| `enabled` | Boolean | `false` | Enable the Osano browser consent mirror |

**Example**:

```toml
[integrations.osano]
enabled = true
```

**Environment Override**:

```bash
TRUSTED_SERVER__INTEGRATIONS__OSANO__ENABLED=true
```

The Osano mirror runs in the browser, so consent cookies it writes are available to Trusted Server on requests after the page where Osano consent APIs become ready. See [Osano Integration](/guide/integrations/osano) for details.

### Permutive Integration

**Section**: `[integrations.permutive]`

| Field                     | Type    | Default                                | Contract                                     |
| ------------------------- | ------- | -------------------------------------- | -------------------------------------------- |
| `enabled`                 | Boolean | `true`                                 | Enable Permutive integration                 |
| `organization_id`         | String  | Required                               | Nonempty Permutive organization ID           |
| `workspace_id`            | String  | Required                               | Nonempty Permutive workspace ID              |
| `project_id`              | String  | `""`                                   | Optional project ID; reserved for future use |
| `api_endpoint`            | URL     | `https://api.permutive.com`            | Permutive API URL                            |
| `secure_signals_endpoint` | URL     | `https://secure-signals.permutive.app` | Secure Signals URL                           |
| `cache_ttl_seconds`       | Integer | `3600`                                 | `60..=86400` seconds                         |
| `rewrite_sdk`             | Boolean | `true`                                 | Rewrite Permutive SDK references             |

**Example**:

```toml
[integrations.permutive]
enabled = true
organization_id = "org-12345"
workspace_id = "ws-67890"
project_id = "proj-abcde"
api_endpoint = "https://api.permutive.com"
secure_signals_endpoint = "https://secure-signals.permutive.app"
cache_ttl_seconds = 7200
rewrite_sdk = true
```

### Sourcepoint Integration

**Section**: `[integrations.sourcepoint]`

| Field               | Type           | Default                        | Contract                                                          |
| ------------------- | -------------- | ------------------------------ | ----------------------------------------------------------------- |
| `enabled`           | Boolean        | `false`                        | Enable Sourcepoint proxying and rewriting                         |
| `rewrite_sdk`       | Boolean        | `true`                         | Rewrite matching Sourcepoint URLs                                 |
| `cdn_origin`        | URL            | `https://cdn.privacy-mgmt.com` | HTTP(S) URL whose host is exactly `cdn.privacy-mgmt.com`          |
| `auth_cookie_name`  | String or null | `null`                         | 1–64 letters, digits, `_`, or `-`; built-in cookies need no entry |
| `cache_ttl_seconds` | Integer        | `3600`                         | `60..=86400` seconds                                              |

See [Sourcepoint](/guide/integrations/sourcepoint).

### Testlight Integration

**Section**: `[integrations.testlight]`

| Field             | Type    | Default                            | Contract                            |
| ----------------- | ------- | ---------------------------------- | ----------------------------------- |
| `enabled`         | Boolean | `false`                            | Enable Testlight integration        |
| `endpoint`        | URL     | Required                           | Testlight auction endpoint          |
| `timeout_ms`      | Integer | `1000`                             | `10..=60000` milliseconds           |
| `shim_src`        | String  | `/static/tsjs=tsjs-unified.min.js` | Nonempty script source for the shim |
| `rewrite_scripts` | Boolean | `false`                            | Rewrite Testlight script references |

The [Testlight development proxy](/guide/integrations/testlight) uses the
`ts-ec` cookie as upstream `user.id` whenever the integration is enabled and
the request carries an accepted cookie. It applies independently of
`[ec].send_to_bidders` and the built-in auction consent checks.

**Example**:

```toml
[integrations.testlight]
enabled = true
endpoint = "https://testlight.example/openrtb2/auction"
timeout_ms = 1500
rewrite_scripts = true
```

## Auction Configuration

`[auction.providers.*]` is the only server-side provider inventory, and
`[auction.bidders.*]` is the only client-visible bidder route map. The optional
`[auction].mediator` remains a separate integration selection; it is not a
provider or bidder route.

### `[auction]`

| Field                  | Type    | Default            | Description                                                                                                                     |
| ---------------------- | ------- | ------------------ | ------------------------------------------------------------------------------------------------------------------------------- |
| `enabled`              | Boolean | `false`            | Enable the auction orchestrator and `POST /auction`                                                                             |
| `sanitize_creatives`   | Boolean | `false`            | Strip executable markup from winning-bid `adm` before delivery                                                                  |
| `rewrite_creatives`    | Boolean | `true`             | Rewrite winning-bid asset URLs through first-party endpoints                                                                    |
| `rewrite_clicks`       | Boolean | unset              | Wrap creative links in `/first-party/click`; unset follows `rewrite_creatives` (proxied HTML keeps wrapping)                    |
| `timeout_ms`           | Integer | `2000`             | Deadline for additional auction network waiting, measured from dispatch                                                         |
| `mediator`             | String  | `None`             | Optional separate `adserver_mock` mediator                                                                                      |
| `creative_store`       | String  | `"creative_store"` | Deprecated; creatives are delivered inline                                                                                      |
| `allowed_context_keys` | Array   | `[]`               | Request context keys admitted into the auction; see [Auction context keys](#auction-context-keys)                               |
| `mtls_slot`            | String  | `"blue"`           | Client identity slot that `mtls` providers present, `blue` or `green`; see [Provider mTLS](./auction-orchestration.md#rotation) |

Creative markup delivered by `POST /auction` and the publisher SSAT/page-bids
path is processed by two independent passes. With `sanitize_creatives = true`
(opt-in, default `false`), executable markup (`script`/`object`/`embed`/`form`
and event handlers) is stripped together with its inner content. This blanks
script-based creatives, so enable it only when creatives render in a context
that shares the publisher's origin. With `rewrite_creatives = true` (the
default), eligible absolute or protocol-relative asset URLs not excluded by
rewrite configuration are converted to signed `/first-party/proxy` endpoints.
`rewrite_clicks` controls click-through links (`<a href>`, `<area href>`)
separately: when it is unset, it follows `rewrite_creatives`, so existing
configs keep their asset and link behavior. One change applies to existing
configs too: whenever either setting is on, a bidder-supplied `<base>` element
loses its `href`; it keeps a `target` and is removed when it has none (before
this release the whole element was removed). With `sanitize_creatives = true`,
the sanitizer removes `<base>` entirely before the rewrite pass. The `POST /auction` path emits
absolute endpoints on the [configured public origin](#public_origin) and,
when either setting is on, injects the
creative TSJS runtime exactly once, whether or not the bidder supplied a
`<body>`, since bare fragments are the common `adm` shape. The foreign-origin
SSAT renderer retains its request-origin override and does not inject that
bundle. With all three disabled,
`adm` ships exactly as the bidder returned it, except that a creative larger than the
1 MiB per-creative cap is rejected in every mode and its `adm` is dropped.
Accepted external URLs are not host allowlisted by the sanitizer.
HTML and CSS fetched through `/first-party/proxy` are rewritten only while that
endpoint is on, which needs `rewrite_creatives = true`; `sanitize_creatives`
does not affect them. An explicitly set `rewrite_clicks` does apply to links in
proxied HTML; unset, proxied HTML keeps wrapping links. See
[Creative Processing](/guide/creative-processing#auction-rewrite-control).

These switches also decide which endpoints answer:

| Endpoint                                 | Answers while                                                                      |
| ---------------------------------------- | ---------------------------------------------------------------------------------- |
| `POST /auction`                          | `enabled = true`                                                                   |
| `GET /first-party/proxy`                 | `rewrite_creatives = true`                                                         |
| `GET`, `POST /first-party/sign`          | `rewrite_creatives = true`                                                         |
| `GET /first-party/click`                 | `rewrite_clicks = true`, or `rewrite_creatives = true` with `rewrite_clicks` unset |
| `GET`, `POST /first-party/proxy-rebuild` | same as `/first-party/click`                                                       |

A turned-off endpoint returns `404` with `Cache-Control: no-store, private`;
see [Route availability](/guide/api-reference#route-availability). The default
creative switches keep all four creative endpoints on, and `enabled = false`,
the default, turns `POST /auction` off.

::: warning Turning a switch off breaks creatives already on a page
Creatives already on a page keep their rewritten URLs. Once `rewrite_creatives`
is turned off, they stop loading proxied assets. Once click wrapping is turned
off, their links land on the `404` instead of the advertiser. Open tabs and
cached copies of pages served before this upgrade, or before `enabled` was
turned off, still call `POST /auction` and get the `404` until they are
reloaded or the cache expires. After `enabled` is turned on, open tabs and
cached copies of pages served while it was off send no `trustedServer` demand
until they are reloaded or the cache expires. Publisher code that calls `tsjs.requestAds` keeps calling
`POST /auction` from fresh pages too, and gets the same `404`.
:::

::: warning Existing configs, upgrade sequencing, and rollback
Default values are omitted from stored JSON; non-default values
(`sanitize_creatives = true`, `rewrite_creatives = false`, and any explicit
`rewrite_clicks`) are serialized, and older `AuctionConfig` schemas reject
unknown fields.

**Upgrading:** binaries that predate `sanitize_creatives` reject a blob that
carries it, so in a rolling deployment upgrade the binary **first**, then push
a config with `sanitize_creatives = true` if you want sanitization. Between the
binary upgrade and the config push, sanitization is off (the new default).
During that interval the creative iframe sandbox is the only isolation for
`/auction` markup. There is no mixed-version-safe value that keeps the old
unconditional sanitization: omission means "sanitize" on old code and "don't"
on new code, while an explicit `true` fails startup on old code.

**Rolling back:** before reverting to a binary that does not know a field,
remove that field's non-default value (and any environment override), run
`ts config validate`, push the resulting default-compatible blob, and only then
roll back the binary. Older binaries tie click wrapping to `rewrite_creatives`
in both directions: rolling back from `rewrite_creatives = true` with
`rewrite_clicks = false` turns click wrapping back on, and rolling back from
`rewrite_creatives = false` with `rewrite_clicks = true` turns it off. Rolling
back from any `rewrite_clicks = false` also turns click wrapping back on in HTML
fetched through `/first-party/proxy`. Binaries that predate the endpoint
switches keep every creative endpoint on whatever the switches say, and answer
`POST /auction` with a `200` no-bid response while `enabled = false`.

**Environment overlays:** The pinned EdgeZero loader cannot create missing TOML
leaves. Existing configs must add **both** leaves under `[auction]`
(`rewrite_creatives` and `sanitize_creatives`) before
`TRUSTED_SERVER__AUCTION__REWRITE_CREATIVES` /
`TRUSTED_SERVER__AUCTION__SANITIZE_CREATIVES` can take effect. An override for a
missing leaf is silently ignored. `rewrite_clicks` is unset by default and so
cannot appear as a TOML leaf until you set it; add `rewrite_clicks = true` or
`false` under `[auction]` before relying on
`TRUSTED_SERVER__AUCTION__REWRITE_CLICKS`. The leaf only preserves today's
behavior when it matches what unset resolves to, which is the value of
`rewrite_creatives`.
:::

#### Auction context keys

Browser integrations send context to `/auction` in the request's `config`
object. The server drops every key that `allowed_context_keys` doesn't list.
The Permutive integration sends two:

| Key                      | Admitted value                                           | Used by                                                                                          |
| ------------------------ | -------------------------------------------------------- | ------------------------------------------------------------------------------------------------ |
| `permutive_segments`     | Every cohort the reader belongs to                       | The `adserver_mock` mediator, through `context_query_params`. Never sent to a bidder.            |
| `permutive_bidder_ortb2` | Each bidder's Permutive `ortb2` fragment, by bidder code | Prebid Server providers, as `ext.prebid.bidderconfig` for the bidders they route. APS gets none. |

```toml
[auction]
allowed_context_keys = ["permutive_segments", "permutive_bidder_ortb2"]
```

The server keeps only the `ortb2` paths Permutive writes and drops the rest,
and sends `permutive_bidder_ortb2` to bidders only when consent would also let
the request's EIDs reach them. See
[Permutive data in auctions](/guide/integrations/permutive#permutive-data-in-auctions).

### Provider map

::: danger Breaking migration from the provider list
The former `[auction].providers = ["prebid", ...]` list and server-owned fields
under `[integrations.prebid]` and `[integrations.aps]` are no longer accepted,
even when an integration is disabled. Replace them with provider instances and
bidder routes before deployment.

For Prebid Server, move `server_url` to provider `endpoint`, server timeout to
provider `timeout_ms`, request controls and bidder-parameter overrides to the
`prebid-server` `profile_config`, notification suppression to `notifications`,
and each server bidder to `[auction.bidders.<id>]`. Origin-only legacy
`server_url` values compile to `/openrtb2/auction`; query parameters survive,
and configured non-root custom endpoint paths remain exact. Browser timeout,
debug, bundle, script interception, refresh exclusions, and
`client_side_bidders` remain under `[integrations.prebid]`. Configure timeout or
debug under both owners when both browser and server behavior should retain the
old value.

For APS, move endpoint and timeout to the provider, then move account,
inventory, debug, and creative controls to the `aps` `profile_config`.

Only bidder codes listed in `[auction.bidders]` are folded into Trusted Server
requests. Unlisted publisher bids remain native browser demand. All provider
endpoints must be absolute HTTPS URLs, except plain HTTP to `127.0.0.1` or
`[::1]` for a local test bidder, or a provider that sets `allow_insecure_http`
for an approved demo or test endpoint.

The old and new blobs are mutually incompatible. Activate the new binary and
map-shaped config together. A binary-first or config-first rolling deployment
will put one version on a schema it rejects. Roll back by restoring the old
binary and old-schema blob together.
:::

Each table name is the provider ID used for configuration, health, response
metadata, and telemetry. Provider IDs must match
`^[a-z][a-z0-9-]{0,62}$`. Multiple instances may select the same profile and
endpoint because the provider ID remains their distinct runtime identity.

**Example**:

```toml
[auction]
enabled = true
sanitize_creatives = false
rewrite_creatives = true
timeout_ms = 2000
mediator = "adserver_mock"

[auction.providers.pbs-main]
protocol = "openrtb-2.6"
profile = "prebid-server"
endpoint = "https://prebid.example.com/openrtb2/auction"
routing = "explicit"
timeout_ms = 1200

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

[integrations.adserver_mock]
enabled = true
endpoint = "https://mediator.example.com/mediate"
timeout_ms = 500
```

| Provider field        | Required | Default         | Description                                                                                             |
| --------------------- | -------- | --------------- | ------------------------------------------------------------------------------------------------------- |
| `protocol`            | Yes      | None            | Must be `openrtb-2.6`                                                                                   |
| `profile`             | No       | `standard`      | `standard`, `prebid-server`, or `aps`                                                                   |
| `endpoint`            | Yes      | None            | Absolute HTTPS URL with host and no credentials or fragment; plain HTTP only with `allow_insecure_http` |
| `allow_insecure_http` | No       | `false`         | Accept a plain `http://` endpoint for this provider only; approved demo/test endpoints only             |
| `timeout_ms`          | No       | Profile default | Provider logical budget before the remaining-auction cap                                                |
| `routing`             | No       | `explicit`      | `explicit`, or `all_eligible` for non-PBS profiles                                                      |
| `profile_config`      | No       | `{}`            | Typed object owned by the selected profile                                                              |
| `notifications`       | No       | No suppression  | Common `nurl`/`burl` suppression after response normalization                                           |
| `mtls`                | No       | `false`         | Present the active `mtls_slot` client certificate (Fastly only)                                         |

A local test bidder's `endpoint` may instead be plain HTTP to `127.0.0.1` or
`[::1]`. Plain HTTP to any other host requires that provider's
`allow_insecure_http = true` and is for approved demo or test endpoints only:
its requests carry client IP, geo, consent signals and identifiers in
cleartext, and its responses can be altered in transit. A provider with
`mtls = true` needs an `https` endpoint; see
[Provider mTLS](./auction-orchestration.md#provider-mtls).

### Profile configuration

The table reflects the typed profile schemas. `Required` refers to the selected
profile's `profile_config` object, not to the provider wrapper.

| Profile         | Field                      | Required | Default | Provider timeout default | Constraints                                                                                                      |
| --------------- | -------------------------- | -------- | ------- | ------------------------ | ---------------------------------------------------------------------------------------------------------------- |
| `aps`           | `account_id`               | Yes      | —       | `800 ms`                 | String or integer; trimmed, nonempty, at most 1024 bytes                                                         |
| `aps`           | `allow_script_creatives`   | No       | `false` | `800 ms`                 | Script creatives are ineligible unless enabled                                                                   |
| `aps`           | `debug`                    | No       | `false` | `800 ms`                 | May expose unredacted request and response data                                                                  |
| `aps`           | `inventory_domain`         | No       | `None`  | `800 ms`                 | DNS name, at most 253 bytes; configure with inventory_page_origin                                                |
| `aps`           | `inventory_page_origin`    | No       | `None`  | `800 ms`                 | HTTPS origin without credentials, port, path, query, or fragment; host must equal or be beneath inventory_domain |
| `prebid-server` | `bid_param_override_rules` | No       | `[]`    | `1000 ms`                | Ordered exact-match rules; at least one matcher and a nonempty set object                                        |
| `prebid-server` | `bid_param_overrides`      | No       | `{}`    | `1000 ms`                | Per-bidder nonempty shallow-merge objects                                                                        |
| `prebid-server` | `bid_param_zone_overrides` | No       | `{}`    | `1000 ms`                | Per-bidder, per-zone nonempty shallow-merge objects                                                              |
| `prebid-server` | `consent_forwarding`       | No       | `both`  | `1000 ms`                | `openrtb_only`, `cookies_only`, or `both`                                                                        |
| `prebid-server` | `debug`                    | No       | `false` | `1000 ms`                | Includes upstream exchange diagnostics                                                                           |
| `prebid-server` | `debug_query_params`       | No       | `None`  | `1000 ms`                | Optional legacy page-URL query fragment                                                                          |
| `prebid-server` | `test_mode`                | No       | `false` | `1000 ms`                | Sets OpenRTB `test = 1`                                                                                          |
| `standard`      | `imp_ext`                  | No       | `{}`    | Auction timeout          | JSON object; at most 16384 bytes, depth 8, and 256 keys per object                                               |
| `standard`      | `request_ext`              | No       | `{}`    | Auction timeout          | JSON object; at most 16384 bytes, depth 8, and 256 keys per object; `trusted_server` is reserved                 |

Timeout defaults are 1000 ms for `prebid-server`, 800 ms for `aps`, and the
auction timeout for `standard`. An explicit provider timeout overrides the
profile default. Runtime uses `min(provider timeout, auction time remaining)`
for launch decisions and OpenRTB `tmax`.

`routing = "explicit"` sends only slots carrying a bidder assigned to that
provider, plus trusted stored-request routes. `routing = "all_eligible"` sends
every banner-compatible slot to the provider, regardless of bidder routes. It
does not disclose bidder parameters assigned to another provider. APS commonly
uses `all_eligible` to preserve its whole-inventory participation. The
`prebid-server` profile rejects `all_eligible` because every PBS impression must
carry routed bidder or stored-request demand.

### Bidder routes and bounds

Each `[auction.bidders.<bidder-id>]` maps one client-visible bidder ID to exactly
one provider. Bidder IDs must be nonempty, no more than 128 UTF-8 bytes, contain
no control characters or surrounding whitespace, and cannot be the reserved
exact ID `trustedServer`. Browser `trustedServer.bidderParams` accepts at most
128 bidder entries; its optional `zone` is at most 256 UTF-8 bytes.

For the `standard` profile, `profile_config.request_ext` and `imp_ext` must be
JSON objects. Each object is limited to 16 KiB serialized, eight container
levels, and 256 keys at any one object level. Within `request_ext`, the
`trusted_server` member is reserved and cannot be overwritten. `imp_ext` has no
reserved-member guard in the current implementation.

Common notification suppression uses exact returned OpenRTB seat values, not
bidder route IDs:

```toml
[auction.providers.pbs-main.notifications]
suppress_all = false
suppress_seats = ["example-seat"]
```

`suppress_seats` permits at most 128 unique nonempty entries, each at most 128
UTF-8 bytes and without ASCII control characters.

### Validation timing and target limits

`ts config validate` and ordinary deploy validation compile the complete
target-independent plan: profiles and defaults, routes, endpoint ownership,
extension bounds, notifications, signing structure, and mediator selection.
Every adapter startup compiles the same plan, and every adapter runs
multi-provider auctions.

Fastly startup adds one target check. An enabled plan may need at most 160
Fastly backend configurations, counted as distinct tuples of provider scheme,
host, port, and timeout; Fastly keeps the other 40 of its 200 dynamic backends
for non-auction traffic. Config validation and push do not run this check, so
Fastly startup is where it applies. Disabled auctions skip it.

### Deadline behavior

All bidder requests leave together as one EdgeZero request batch whose cutoff
is the auction deadline, measured from auction start. A bid that has not
arrived by the cutoff becomes a provider timeout, and mediation cannot start
with an exhausted budget. Each bidder request carries its provider timeout as a
total timeout, and the cutoff bounds it by the remaining budget.

Dropping the batch cancels in-flight bidder and mediator requests on every
adapter; host cancellation is best effort on Cloudflare, Fastly, and Spin. Local processing and delivery
can finish after the network cutoff. See
[Timeout behavior](/guide/auction-orchestration#timeout-behavior) for runtime
semantics and limitations.

Creative sanitization is opt-in. `sanitize_creatives = true` strips executable
markup before delivery. `rewrite_creatives = false` leaves asset URLs
direct; links are wrapped, and creative TSJS injected on `POST /auction`,
only when `rewrite_clicks = true`. See
[Creative Processing](/guide/creative-processing#auction-rewrite-control).

**Environment overrides** replace map leaves that already exist in TOML:

```bash
env 'TRUSTED_SERVER__AUCTION__ENABLED=true' \
  'TRUSTED_SERVER__AUCTION__SANITIZE_CREATIVES=false' \
  'TRUSTED_SERVER__AUCTION__REWRITE_CREATIVES=true' \
  'TRUSTED_SERVER__AUCTION__TIMEOUT_MS=2000' \
  'TRUSTED_SERVER__AUCTION__PROVIDERS__PBS-MAIN__ENDPOINT=https://prebid.example.com/openrtb2/auction' \
  'TRUSTED_SERVER__AUCTION__PROVIDERS__PBS-MAIN__TIMEOUT_MS=900' \
  'TRUSTED_SERVER__AUCTION__MEDIATOR=adserver_mock' \
  ts config validate
```

## Creative Opportunities Configuration

### `[creative_opportunities]`

Defines the ad slots the trusted server offers on a page: which pages each slot
appears on (`page_patterns`), its supported sizes (`formats`), and the GAM ad
unit it maps to (`gam_unit_path`).

`enabled` is the dedicated server-side ad-template switch. It defaults to `true`
for compatibility with existing configurations. Set it to `false` to stop
publisher HTML and SPA page-bids template delivery while retaining the slot
configuration and direct `POST /auction` endpoint.

Each slot `id` must be unique across all creative opportunities, even when the
page patterns do not overlap. If set, `auction_timeout_ms` must be greater than
zero. Omit it to use `[auction].timeout_ms` for page and page-bids auctions.
Direct `POST /auction` requests always use the global timeout.

#### Publisher document cache policy

For a successful GET publisher document, Trusted Server applies the
browser-only `Cache-Control: private, max-age=60` policy from
[#1007](https://github.com/IABTechLab/trusted-server/issues/1007) when the
server-side ad stack is structurally inactive. Trusted Server also applies this
policy to a subsequent `304 Not Modified` response so revalidation cannot
restore the origin freshness policy. This includes an absent
`[creative_opportunities]` section, `enabled = false`, no slot matching the
path, or a disabled auction. The `private` directive prevents shared caches
that use `Cache-Control` from storing the document. The policy replaces the
origin browser cache policy except when the origin sends whole-response
`private` or `no-store`, which are preserved. Bot, prefetch, and consent-denied
requests also retain the origin policy because they can produce a request-specific
representation for the same URL. Error responses and non-document requests
retain the origin policy.

Trusted Server leaves origin validators and CDN-specific cache headers
unchanged. Those headers continue to control supporting CDNs independently of
the browser-only policy. If a response using the generated inactive-stack
policy later carries `Set-Cookie`, cookie privacy finalization replaces it with
`Cache-Control: private, max-age=0` and removes the CDN-specific cache headers.

A reader whose `Sec-GPC: 1` was honored is the exception, prefetches included.
Their HTML carries that reader's decision, so it is served
`Cache-Control: private, no-store` without origin validators or CDN-specific
cache headers. Their `GET` document requests reach the origin without
validators. See
[Showing that GPC was honored](/guide/gdpr-compliance#showing-that-gpc-was-honored).

```toml
[creative_opportunities]
enabled = true # set to false to disable server-side ad templates
gam_network_id = "123456789"
price_granularity = "dense"

# Shared placeholder value for the site root ("/") — see {section} below.
section_root = "home"
# Which path segment names the section, 0-based. Default 0 (first segment).
# Set to 1 for locale-prefixed URLs such as "/en/news/article".
# section_segment = 0

[[creative_opportunities.slot]]
id = "ad-header"
gam_unit_path = "/{network_id}/example/{section}"
# List each section landing page as well as its subtree: `/news/*` matches
# `/news/article` but NOT `/news` — the glob requires the trailing separator.
page_patterns = ["/", "/news", "/news/*", "/reviews", "/reviews/*"]
formats = [{ width = 728, height = 90 }]
```

The same switch can be overridden through the typed CLI environment overlay.
Because EdgeZero only replaces TOML leaves that already exist, first add
`enabled = true` to the `[creative_opportunities]` block in the base config
before using this override. See [Environment Variable Overrides (Typed
CLI)](#environment-variable-overrides-typed-cli) for the general overlay rules.

```bash
TRUSTED_SERVER__CREATIVE_OPPORTUNITIES__ENABLED=false
```

> [!WARNING]
> Setting `enabled = false` writes this field into the pushed configuration blob.
> Binaries released before this setting reject the unknown field and fail to load
> settings, which makes every request fail. Before rolling back to an older binary,
> restore `enabled` to its default, re-push and finalize the configuration, then
> roll back the binary.

### Shared template assembly (`assembly_mode = "esi"`)

`inline` remains the default. `esi` is opt-in per deployment, covered by the
`template-cache-local-test.sh` harness and by rendered-document byte-identity tests, and
originated in
[IABTechLab/trusted-server#1009](https://github.com/IABTechLab/trusted-server/issues/1009).
Enable it deliberately and verify with the harness first; the keys below are the safety
contract that makes it safe to do so.

`assembly_mode` controls how initial-page slot and bid state is delivered:

- `inline` (default) transforms every origin response and injects the current
  reader's slots and bids directly.
- `esi` opts into a reader-neutral transformed-template cache on Fastly. The
  cache stores identity bytes containing one inert, versioned comment. On an
  authorized cold miss, Fastly replaces that comment in a private working copy
  with one synthetic ESI include and resolves it from the already-built reader
  state using the pinned `stackpop/esi` parser. No HTTP fragment request occurs.
  Warm hits use an exact byte split instead, preserving the fast article-prefix
  stream while the auction finishes.

This is deliberately not general publisher-controlled ESI. A transformed origin
document containing any `<esi:` directive bypasses the template cache and the parser, while the
ordinary byte seam still produces the reader's complete response. The stored shared template
object never contains executable ESI markup.

Only Fastly currently supplies the Core Cache backend used by the shared template cache. Other adapters accept
the mode but safely fall back to the inline transform on every request. This is
not a top-level HTTP cache hit: Compute still runs and the final assembled
response is always `Cache-Control: private, no-store`.

All keys below belong directly under `[creative_opportunities]`. They are
one feature contract: `assembly_mode` selects how creative-opportunity state is
delivered, while the other keys constrain when and how long that mode may share
its template.
They are not a general top-level HTTP-cache configuration.

```toml
[creative_opportunities]
assembly_mode = "esi"

# Every request header, except Accept-Encoding, that the publisher origin can
# name in Vary for these documents. Names are validated and de-duplicated.
template_cache_vary = [
  "rsc",
  "next-router-state-tree",
  "next-router-prefetch",
  "next-router-segment-prefetch",
]

# Safety ceiling for the shared template. Defaults to 60; valid range 1–86400.
# The origin's remaining edge freshness may make the actual lifetime shorter.
template_cache_max_age_seconds = 1200

# Optional bounded variant and personal-session policies; omitted means empty.
template_cache_key_cookies = ["ab_bucket"]
template_cache_bypass_cookies = ["session"]

# Default false. With the lists above, false still bypasses every request that
# carries any other cookie, including the TS identity cookie. Set true only
# after proving those unlisted cookies do not change origin HTML.
origin_is_cookie_independent = false
```

The cache fails closed. A template is stored only for a `GET` with a processable
`200 text/html` origin response, a supported content encoding, and explicit
positive shared freshness. `private`, `no-store`, `no-cache`, exhausted or
malformed freshness, `Set-Cookie`, `Vary: *`, `Vary: Cookie`, uncovered `Vary`
names, response-bound CSP nonces, pass-through or ambiguous authorization,
diagnostics sessions, range or conditional requests, positive or malformed
request `max-age`, `min-fresh`, and unsupported CDN-specific cache policy fields
all bypass the template cache. Fastly
`Surrogate-Control` is the narrow exception: the template cache accepts exactly one positive
`max-age` plus optional valid `stale-while-revalidate` and `stale-if-error`
delta-seconds. Restrictive, duplicated, malformed, or unknown directives fail
closed. Stale windows never extend template-cache freshness. Freshness follows Fastly edge
precedence: `Surrogate-Control: max-age`, then `Cache-Control: s-maxage`,
`Cache-Control: max-age`, then `Expires`. Restrictive directives in either policy
still refuse sharing. Origin `Age` and apparent age from `Date` are deducted, time
spent transforming the page continues consuming freshness, and the remaining
lifetime is capped by `template_cache_max_age_seconds`.

A browser reload commonly sends `Cache-Control: max-age=0`. TS may reuse a fresh
reader-neutral shared template for that reload, but it still builds a new private
response and runs a new per-reader auction. Explicit `no-cache`, `no-store`,
positive or malformed request `max-age`, range, and conditional requests still bypass the template cache.
Check `X-TS-Template-Cache: hit` to verify template reuse.

Authorization has one narrow exception. A request carrying exactly the same
single Basic credential that Trusted Server just validated at the edge may share
a template; pass-through, repeated, appended, or replaced values still bypass.
Trusted Server does not remove the validated header, so it remains forwarded to
the publisher origin. If the origin uses that credential to select response
content, it must declare `Vary: Authorization`; that response is deliberately not
stored as a shared template.

`template_cache_vary` is necessary because lookup occurs before the origin can
return `Vary`. Presence, empty values, repeated raw field values, host/scheme,
origin identity, complete template-shaping settings, TSJS content, core build
inputs, and schema version all participate in an opaque SHA-256 cache key. The
build digest covers every core source file (including Rust-inlined head scripts)
except hidden, `#`-prefixed, and `~`-suffixed editor artifacts, plus the core
build script, core and workspace manifests, `edgezero.toml`, and the workspace
lockfile when present. Any change to these inputs causes a cold template fill
per URL variant after deployment, even if the change does not affect rendered
HTML. Core-owned formats (cached metadata, the seam marker, and the assembly
contract) are covered by the same digest. A manual `TEMPLATE_SCHEMA_VERSION`
bump is needed only for template-compatibility changes outside those inputs,
such as the Fastly adapter's template storage or the Rust side of
`trusted-server-js`, unless another fingerprint input already isolates the
change.

`Accept-Encoding` does not participate in the key: the stored template is
decoded identity and the assembled result is encoded for each reader with
`Vary: Accept-Encoding`. This assumes the origin's
`Accept-Encoding` variants differ only by HTTP content coding, as normal
compression negotiation does. Do not enable ESI for an origin that changes the
document's meaning based on `Accept-Encoding`. Never put `Cookie` or
`Authorization` in `template_cache_vary`; startup rejects both because raw cookie
or credential values are not reader-neutral template dimensions. An origin
`Vary: Cookie` always refuses storage, including when a named cookie policy is
configured or `origin_is_cookie_independent` is `true`.
Every other name the origin emits in `Vary`
must appear in the configured list; an uncovered name safely refuses template
storage.

The optional cookie lists control both template lookup and storage:

- `template_cache_key_cookies` includes each named cookie's presence and value in
  the template key. Use bounded, reader-neutral variants such as experiment arms
  or region buckets, never account IDs, session tokens, or TS identity IDs. Missing
  and empty values select different variants. Multiple names form a combined variant.
- `template_cache_bypass_cookies` forces inline processing whenever any named
  cookie is present, including an empty value such as `session=`. This applies
  regardless of the independence assertion or any key cookies in the request.
- When either list is nonempty, `origin_is_cookie_independent` applies only to
  unlisted cookies. The safe default, `false`, bypasses requests containing any
  unlisted cookie; `true` asserts that those cookies do not change origin HTML.
  TS identity and consent cookies have no implicit exception.
- When both lists are omitted or empty, the existing all-cookie behavior remains:
  `false` bypasses every request carrying a `Cookie` header; `true` asserts that
  all cookies are irrelevant to origin HTML.

Cookie names match exactly and case-sensitively: `session` and `Session` are
different names. Use nonempty ASCII HTTP token names; whitespace, `;`, `=`, and
non-ASCII characters are invalid. Configuration rejects invalid names, duplicates
within a list, overlap between lists, and TS identity cookies (`ts-ec`, `ts-eids`,
`__Host-ts-eids-mirror` and the SharedID cookie, which is Prebid's configured
`storage.name` or `sharedId` without one) in the key list. Identity cookies may be listed for bypass. Wildcards,
prefixes, and regular expressions are not supported. With either list nonempty, parsing of all
`Cookie` fields after existing request preparation bypasses duplicate key-cookie names,
invalid names, and malformed key-cookie values. When independence is `true`,
duplicate unlisted names are allowed if every value passes framing checks, and
unlisted values may also contain commas and balanced double quotes, supporting
compact JSON cookies such as `g_state` and comma-separated experiment metadata.
Unmatched quotes, whitespace within values, backslashes, controls, non-ASCII bytes,
and comma-separated fragments resembling another `name=value` cookie still bypass.
The origin must parse semicolon-separated cookies independently and treat these
unlisted values as opaque. If its parser stops at a nonstandard value or changes
how later key cookies are interpreted, the independence assertion is not valid.
Cookies are forwarded unchanged by this policy; their values are not exposed in
cache diagnostics. There is no value allowlist or cardinality limit, so operators
must ensure keyed values stay bounded and account for every origin HTML dependency.

If a downstream CDN translates `ab_bucket=A` into `X-Exp-Variant: A` after the
request passes TS, configure both dimensions:

```toml
[creative_opportunities]
assembly_mode = "esi"
# Retain any other header dimensions required by the origin.
template_cache_vary = ["x-exp-variant"]
template_cache_key_cookies = ["ab_bucket"]
template_cache_bypass_cookies = ["session"]
# Only after verifying that all remaining cookies leave origin HTML unchanged.
origin_is_cookie_independent = true
```

The cookie dimension separates experiment arms at TS even when the header is
absent there; the header dimension covers the origin's `Vary: X-Exp-Variant`.
Configuring the header alone cannot distinguish these readers. TS cannot verify
the downstream mapping or discover other inputs selecting origin HTML. During a
canary, check correct content for each arm, absent and empty experiment values,
and session-bearing requests, as well as cache diagnostics.

The lists can also be used independently within `[creative_opportunities]`. For
experiment-only HTML, omit the bypass list:

```toml
template_cache_vary = ["x-exp-variant"]
template_cache_key_cookies = ["ab_bucket"]
origin_is_cookie_independent = true
```

For anonymous sharing with a logged-in population, omit the key list:

```toml
template_cache_bypass_cookies = ["session"]
origin_is_cookie_independent = true
```

Both examples require the same assertion that unlisted cookies do not change
origin HTML and retain all other ESI eligibility and header-coverage requirements.

For a canary, inspect `X-TS-Template-Cache`. Its bounded values are `hit`,
`miss-stored`, `miss-store-error`, `miss-reserved`, `bypass-request`,
`bypass-response`, `unsupported`, `invalid`, and `backend-error`. No URL, header
value, or cache key is exposed. `invalid` and `backend-error` fail open to a
fresh origin response; they do not fail the page. The corresponding
`template_cache` logs provide server-side observability for this path.

`X-TS-Assembly` identifies how the private response was assembled:

- `esi-parser` — authorized cold miss assembled by the repaired parser;
- `byte-seam` — warm template-cache hit using the streaming byte seam;
- `byte-seam-fallback` — cold response safely assembled by byte seam because
  the platform parser was unavailable or rejected the document.

The two headers together are the reliable verification signal. Timing alone can
vary with the origin, auction, compression, browser connection reuse, and local
proxy buffering.

> **Upgrade note.** This release adds `/_ts/admin/cache/purge` to the admin endpoints
> startup validation covers. A configuration whose `[[handlers]]` enumerate admin paths
> individually, rather than using the `^/_ts/admin` prefix, fails to start until that path
> is covered too. The failure is at startup and explicit, not at request time.

Rollback must preserve configuration compatibility:

1. Change `assembly_mode` to `inline` and deploy/push that configuration.
2. Before rolling back to a binary that predates these fields, remove
   `assembly_mode`, `template_cache_vary`, `template_cache_max_age_seconds`,
   `template_cache_key_cookies`, `template_cache_bypass_cookies`,
   `origin_is_cookie_independent`, and `origin_readthrough_enabled`, then push the
   cleaned configuration. Older binaries
   use `deny_unknown_fields` and intentionally reject unknown keys, even empty lists.
   When rolling back only the named-cookie feature to a binary that supports ESI,
   remove both cookie-list fields and keep `origin_is_cookie_independent = false`
   or disable ESI if the origin depends on cookies. Keeping `true` after removing
   the lists loses variant separation and session bypass.
   Remove `origin_readthrough_enabled` even when rolling it back: `false` still
   serializes the field and older binaries reject it.
3. Purge the template cache with `ts cache purge --service <url> --all`, or
   `--page <url>` for a single reader-facing URL. Use its exact scheme, host, and
   port: `http://example.com/article` and `https://example.com/article` have different
   purge keys. A success acknowledges invalidation of the requested key, not that an
   object existed. `--service` requires HTTPS, except for loopback development
   services (`localhost`, `127.0.0.1`, or `::1`). The admin endpoint
   `POST /_ts/admin/cache/purge` is the same operation for a CMS webhook. Either clears
   the `ts-template` surrogate key; waiting out the bounded origin-derived lifetime also
   works.

Run `scripts/template-cache-local-test.sh esi` before a rollout and
`scripts/template-cache-local-test.sh inline` as its control. The harness uses a temporary
manifest, never edits the tracked `fastly.toml`, verifies cold/warm origin
counts and response integrity, and executes the generated GPT module against
the served seam to require a real `defineSlot` call. Both modes also exercise a
cookie-selected origin: A/B isolation without a client variant header, absent
versus empty buckets, ignored compact JSON and comma-list cookies, and session
bypass on warm and cold URLs. Each request checks the selected HTML, cache
diagnostics, private response policy, winning-bid assembly, and origin fetch count.

### Origin readthrough

Origin readthrough is unavailable. `ts config validate` and `ts config push`
reject `origin_readthrough_enabled = true`. A live config that still sets it
keeps loading: settings load logs a warning and treats it as `false`. Remove
the setting before the next push.

Publisher origin requests keep the default policy. Ad-serving requests bypass
the platform's origin cache, and other publisher requests, ordinary assets
included, keep the platform's default caching. The template cache above is
unaffected.

### `gam_unit_path` templating

`gam_unit_path` is a template. A publisher whose ad unit varies by site section
expresses that in **one** slot rule instead of one rule per (slot × section).

Supported placeholders:

| Placeholder    | Resolves to                                                             |
| -------------- | ----------------------------------------------------------------------- |
| `{network_id}` | `gam_network_id`                                                        |
| `{slot_id}`    | the slot's `id`                                                         |
| `{section}`    | non-empty path segment at `section_segment` (default: first; see below) |

A template with **no** placeholders is used verbatim. A slot with **no**
`gam_unit_path` falls back to `/<network_id>/<slot_id>`. Both preserve the
pre-templating behavior, so existing static configs are unchanged.

Trusted Server conservatively caps the whole rendered dynamic path at 100 UTF-8
bytes, informed by Google's [100-character per-ad-unit-code
limit](https://support.google.com/admanager/answer/1628457?hl=en). If a
request-specific substitution would exceed the dynamic limit, only that slot is
omitted before auction dispatch; the response itself still succeeds. Trusted
Server logs a warning containing the slot ID and request path. Explicit static
paths and absent/default paths retain legacy behavior and are not subject to this
dynamic-only limit.

### `{section}` derivation

`{section}` is derived from the request path at request time:

- It is the non-empty path segment at `section_segment` (0-based, default `0`).
  With the default, `/news/article-123` → `news`. A site that prefixes a locale
  sets `section_segment = 1`, so `/en/news/article` → `news` rather than `en`.
- It is sanitized: each run of characters outside `[A-Za-z0-9_-]` becomes a
  single `_`, and the request-derived result is capped at 100 ASCII bytes.
- Casing is preserved. [Google documents GAM ad-unit codes as
  case-insensitive](https://support.google.com/admanager/answer/10477476?hl=en),
  so do not lowercase the value.
- The path is used **raw — it is not percent-decoded**. So `/new%20s` →
  `new_20s` (only `%` is disallowed; `2` and `0` are kept), never the decoded
  `new_s`. This keeps `{section}` consistent with how `page_patterns` match the
  same raw path.
- When the path has no segment at that index — the site root (`/`, or repeated
  slashes), or a path shorter than `section_segment` — `{section}` is
  `section_root`. So with `section_segment = 1`, the path `/en` renders the root
  section rather than reusing the locale.

`section_root` is **required** whenever any slot's template uses `{section}`,
and must match `[A-Za-z0-9_-]+`. There is no default: the home-section name is
publisher-specific. Startup fails if `{section}` is used without a valid
`section_root`. Startup rejects a blank `gam_network_id` only when an absent
path/default or a `{network_id}` template consumes it; static paths and
templates without `{network_id}` do not consume it. A
`[creative_opportunities]` block with `enabled = false` or no slots is
inactive, so no publisher templates are delivered and its `gam_network_id` is
not checked when no slot uses it.

Both knobs are config-driven, so the URL→section convention stays with the
publisher: `section_segment` selects which segment names the section, and
`section_root` names the section when there is none.

During typed/startup finalization, after templates parse successfully, every
placeholder-bearing dynamic template that omits `section_segment` has
`section_segment = 0` materialized, so an older binary rejects the pushed blob
loudly. Static and absent paths remain compatible with the legacy config schema
only when both `section_root` and `section_segment` are omitted. Before rolling
back below this feature, replace or remove dynamic paths, remove both
`section_root` and `section_segment`, re-push and finalize the config, then
roll back the binary.

Example resolution for `gam_unit_path = "/{network_id}/example/{section}"` with
`gam_network_id = "123456789"`, `section_root = "home"`, and the
`page_patterns` shown above:

| Request path    | `gam_unit_path`              |
| --------------- | ---------------------------- |
| `/`             | `/123456789/example/home`    |
| `/news`         | `/123456789/example/news`    |
| `/news/article` | `/123456789/example/news`    |
| `/reviews/x`    | `/123456789/example/reviews` |

The same config with `section_segment = 1` and locale-prefixed patterns
(`["/en", "/en/news", "/en/news/*"]`):

| Request path       | `gam_unit_path`           |
| ------------------ | ------------------------- |
| `/en`              | `/123456789/example/home` |
| `/en/news`         | `/123456789/example/news` |
| `/en/news/article` | `/123456789/example/news` |

An **unmatched route** — a path matched by no slot's `page_patterns` — produces
no slot at all, so no template is rendered for it.

Startup validation rejects a malformed template: an unknown placeholder (e.g.
`{oops}`), an unmatched or nested `{`, a stray `}`, or an empty `gam_unit_path`.

## Debug Configuration

Every debug switch defaults to `false`. These controls expose request,
auction, TLS, or creative data and are for controlled non-production use only.

### `[debug]`

| Field                                                     | Type          | Default                                | Contract                                                         |
| --------------------------------------------------------- | ------------- | -------------------------------------- | ---------------------------------------------------------------- |
| `ja4_endpoint_enabled`                                    | Boolean       | `false`                                | Expose `GET /_ts/debug/ja4` on all adapters                      |
| `auction_html_comment`                                    | Boolean       | `false`                                | Insert an auction diagnostic comment before `</body>`            |
| `inject_adm_for_testing`                                  | Boolean       | `false`                                | Enable the direct GAM-replace test path and raw `debug_bid` data |
| `auction_html_comment_options.include_provider_responses` | Boolean       | `true`                                 | Include provider response summaries                              |
| `auction_html_comment_options.include_mediator_response`  | Boolean       | `true`                                 | Include mediator response summaries                              |
| `auction_html_comment_options.include_bids`               | Boolean       | `true`                                 | Include provider bid arrays                                      |
| `auction_html_comment_options.metadata_keys`              | Array[String] | `error_type`, `http_status`, `message` | Must be a subset of this fixed allowlist                         |
| `auction_html_comment_options.verbosity`                  | String        | `"redacted"`                           | `redacted`, `upstream`, or `full`                                |
| `auction_html_comment_options.format`                     | String        | `"compact"`                            | `compact` or `pretty`                                            |

The default options table is omitted from serialized config for rollback
compatibility. A non-default table is serialized and therefore requires every
running binary to understand it. `upstream` and `full` can expose
identity-bearing provider data; `inject_adm_for_testing` carries raw creative
markup. Do not enable them in production.

```toml
[debug]
ja4_endpoint_enabled = false
auction_html_comment = false
inject_adm_for_testing = false
```

## Fastly Runtime Config Store

The Fastly adapter serves every request through EdgeZero's canonical Fastly
lifecycle. The former `edgezero_enabled` and `edgezero_rollout_pct` canary keys
are no longer read.

`[stores.config].default` in `edgezero.toml` supplies the logical config store
ID, currently `trusted_server_config`. The Fastly runtime opens the store by
that logical ID and reads the entry under the same key on every target. Store
selection is a deploy-time input: a managed `ts deploy --adapter fastly` links
the physical store named by
`EDGEZERO__STORES__CONFIG__TRUSTED_SERVER_CONFIG__NAME` to the service version
under the logical ID. No selector is read from a Config Store at runtime, and
on Fastly the CLI rejects any `--key` or `__KEY` selector other than the
logical ID.

Keep the `__NAME` selector set in the shell or deploy job for every push, so
`ts config push` writes into the same physical store the deployment links.
Isolate staging by selecting a different physical store. See
[Secret Stores](/guide/fastly#secret-stores) and the
[CLI lifecycle commands](/guide/cli#lifecycle-commands) for the full deploy and
staging flow.

### Local development

The repository's Viceroy configuration uses the logical app-config store ID and
key. Clear any production key override for the local push:

```bash
env -u EDGEZERO__STORES__CONFIG__TRUSTED_SERVER_CONFIG__KEY \
  ts config push --adapter fastly --local
```

`--local` writes under `[local_server.config_stores.trusted_server_config]` in
the tracked `fastly.toml`, the logical store ID, regardless of any `__NAME`
selector. Review the generated diff and do not commit deployment-specific
app-config entries. Credentials belong in secret stores; the app-config blob
contains their key references.

### Rollback

Rollback to the legacy entry point is no longer controlled by runtime config
keys. Use the normal deployment rollback path to restore a pre-cleanup service
version if that is required.

## Validation

### Automatic Validation

Configuration is validated at startup:

**Publisher Validation**:

- All fields non-empty
- `origin_url` is valid URL

**EC Validation**:

- The `passphrase` key name is non-empty at push time
- The resolved passphrase is at least 32 bytes at runtime
- Known placeholder values are rejected after resolution

**Handler Validation**:

- `path` is valid regex
- `username` is ordinary configuration and non-empty
- The resolved `password` is non-empty and is checked for placeholders at runtime

**Integration Validation**:

- Each integration implements `Validate` trait
- Custom rules per integration

### Validation Errors

**Startup Failure** if:

- Required fields missing
- Invalid data types
- Regex compilation fails
- Secret key is default value
- Integration config fails validation

**Error Format**:

```
Configuration error: provider `pbs-main` endpoint must be absolute HTTPS, or plain HTTP to 127.0.0.1 or [::1] or to any host when allow_insecure_http is set, with a host and no credentials or fragment
```

## Best Practices

### Configuration Management

**Development**:

```toml
# trusted-server.dev.toml
[publisher]
domain = "localhost"
origin_url = "http://localhost:3000"
proxy_secret = "publisher_proxy_secret"
```

**Staging and production**:

- Provision the same key names in the target `trusted_server_secrets` store.
- Keep only the key names in `trusted-server.toml` and environment overlays.
- Push the config after provisioning and restart/redeploy after rotation.

### Secret Management

**Do**:

- ✅ Store values in the platform secret store
- ✅ Rotate values deliberately and restart/redeploy instances
- ✅ Generate values locally without printing them to logs
- ✅ Use different values per environment when appropriate
- ✅ Keep stable key names for rotation

**Don't**:

- ❌ Commit secret values to version control
- ❌ Put secret values in environment overlays
- ❌ Put secret values in config diff output or app-config blobs
- ❌ Treat missing secret-store keys as inline values
- ❌ Use default/placeholder values
- ❌ Share secrets across environments
- ❌ Log secret values
- ❌ Expose in error messages

### File Organization

**Recommended Structure**:

```
trusted-server.toml          # Base config
trusted-server.dev.toml      # Development overrides
.env.development             # Dev environment vars
.env.staging                 # Staging environment vars
.env.production              # Production environment vars (not in git)
.env.example                 # Example template (in git)
```

**.gitignore**:

```
.env.production
.env.staging
.env.local
*.secret
```

## Troubleshooting

### Common Issues

**"Failed to build configuration"**:

- Check TOML syntax (trailing commas, quotes)
- Verify all required fields present
- Check environment variable format

**"Configuration field '...' is set to a known placeholder value"**:

- Confirm the referenced key exists in `trusted_server_secrets`
- Ensure the resolved value is non-empty and not a known placeholder
- Do not replace the key name with a plaintext value in the app config
- Rotate the value in the platform secret store, then restart/redeploy

**"Invalid regex"**:

- Handler `path` must be valid regex
- Test pattern: `echo "^/_ts/admin" | grep -E "^/_ts/admin"`
- Escape special characters: `\.`, `\$`, etc.

**"Integration configuration could not be parsed"**:

- Check JSON syntax in env vars
- Verify indexed arrays (0, 1, 2...)
- Check field names match exactly

**Environment Variables Not Applied**:

- Run the override through `ts config validate`, `ts config diff`, or `ts config push`
- Verify the target leaf already exists in `trusted-server.toml`; the pinned EdgeZero loader does not create missing fields
- Verify prefix: `TRUSTED_SERVER__`
- Check separator: `__` (double underscore)
- Confirm the variable is exported: `echo $VARIABLE_NAME`
- Rerun `ts config push` after changing a deploy-time override
- Try explicit string: `VARIABLE='value'` not `VARIABLE=value`

### Inspect Configuration Inputs

Runtime adapters load the app-config envelope with
`get_settings_from_config_store` from the `trusted_server_core::settings_data`
module. For a source file or local fixture, use `Settings::from_toml`; there is
no process-global settings accessor.

**Check Environment**:

```bash
# List all TRUSTED_SERVER variables
env | grep TRUSTED_SERVER
```

**Validate TOML**:

```bash
# Use any TOML validator
cat trusted-server.toml | npx toml-cli validate
```

## Next Steps

- Set up [Request Signing](/guide/request-signing) for secure API calls
- Configure [First-Party Proxy](/guide/first-party-proxy) for URL proxying
- Learn about [Edge Cookies](/guide/edge-cookies) for first-party state management
- Review [Integrations](/guide/integrations-overview) for partner support
