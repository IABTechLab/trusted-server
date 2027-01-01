# API Reference

Quick reference for all Trusted Server HTTP endpoints.

## Endpoint Categories

- [First-Party Endpoints](#first-party-endpoints) - Core ad serving and proxying
- [Edge Cookie Endpoints](#edge-cookie-endpoints) - Identity sync and enrichment
- [Request Signing](#request-signing-endpoints) - Cryptographic signing and key management
- [Admin Diagnostics](#admin-diagnostic-endpoints) - Protected EC troubleshooting
- [TSJS Library](#tsjs-library-endpoint) - JavaScript library serving
- [Utility Endpoints](#utility-endpoints) - Optional operational helpers
- [Integration Endpoints](#integration-endpoints) - Third-party service proxying

---

## Adapter and startup support

| Adapter      | Release status     | Liveness | Startup failure | Readiness (ready/failed) | Provider fan-out | Trusted-client-IP handling     | Request normalization            |
| ------------ | ------------------ | -------- | --------------- | ------------------------ | ---------------- | ------------------------------ | -------------------------------- |
| `axum`       | production startup | `200`    | `503`           | `200` / `503`            | multiple         | outermost sanitize             | none                             |
| `cloudflare` | development        | `200`    | `503`           | `200` / `503`            | multiple         | outermost sanitize             | none                             |
| `fastly`     | production         | `200`    | `503`           | `200` / `503`            | multiple         | entry-point resolve + sanitize | none                             |
| `spin`       | experimental       | `200`    | `503`           | `200` / `503`            | multiple         | outermost sanitize             | innermost Spin-header derivation |

All adapters serve GET/HEAD `/health` and `/ready`. Liveness covers both
initialized and failed-startup states; readiness shows each state separately. See the [operational response contract](#operational-probe-contract)
for exact responses and timing limits.

`trusted client IP handling` describes the optional
`[trusted_client_ip]` configuration. Fastly resolves the authenticated header
at the entry point and sanitizes all forwarding headers. The other adapters
install the sanitizer as the outermost router middleware but do not resolve
that configuration. Spin additionally normalizes its runtime-provided
authority, scheme, and client-address headers in the innermost middleware.

## Route availability

| Router  | Path                                   | Methods                                                    | Shape          | Predicate                                    | Fastly                | Axum                  | Cloudflare            | Spin                  |
| ------- | -------------------------------------- | ---------------------------------------------------------- | -------------- | -------------------------------------------- | --------------------- | --------------------- | --------------------- | --------------------- |
| normal  | `/.well-known/trusted-server.json`     | `GET`                                                      | literal        | `always`                                     | real                  | real                  | real                  | real                  |
| normal  | `/__ts/page-bids`                      | `GET`                                                      | literal        | `always`                                     | real                  | real                  | real                  | real                  |
| normal  | `/__ts/page-bids`                      | `OPTIONS`                                                  | literal        | `always`                                     | guarded               | guarded               | guarded               | guarded               |
| normal  | `/_ts/admin/ec/{id}`                   | `GET`                                                      | template       | `always`                                     | real                  | real                  | unsupported           | unsupported           |
| normal  | `/_ts/admin/ec`                        | `GET`                                                      | literal        | `always`                                     | real                  | real                  | unsupported           | unsupported           |
| normal  | `/_ts/admin/eids`                      | `GET`                                                      | literal        | `always`                                     | real                  | real                  | real                  | real                  |
| normal  | `/_ts/admin/keys/deactivate`           | `POST`                                                     | literal        | `always`                                     | real                  | unsupported           | unsupported           | unsupported           |
| normal  | `/_ts/admin/keys/rotate`               | `POST`                                                     | literal        | `always`                                     | real                  | unsupported           | unsupported           | unsupported           |
| normal  | `/_ts/api/v1/batch-sync`               | `POST`                                                     | literal        | `always`                                     | real                  | real                  | unsupported           | unsupported           |
| normal  | `/_ts/api/v1/ec`                       | `GET`, `POST`                                              | literal        | `always`                                     | real                  | real                  | unsupported           | unsupported           |
| normal  | `/_ts/api/v1/ec`                       | `DELETE`, `HEAD`, `OPTIONS`, `PATCH`, `PUT`                | literal        | `always`                                     | guarded               | guarded               | guarded               | guarded               |
| normal  | `/_ts/api/v1/ec`                       | `CONNECT`, `TRACE`                                         | literal        | `always`                                     | guarded               | guarded               | guarded               | guarded               |
| normal  | `/_ts/api/v1/identify`                 | `GET`                                                      | literal        | `always`                                     | real                  | real                  | unsupported           | unsupported           |
| normal  | `/_ts/api/v1/identify`                 | `OPTIONS`                                                  | literal        | `always`                                     | real                  | real                  | real                  | real                  |
| normal  | `/_ts/clear-tester`                    | `GET`                                                      | literal        | `settings.tester_cookie.enabled`             | real                  | —                     | —                     | —                     |
| normal  | `/_ts/consent`                         | `POST`                                                     | literal        | `always`                                     | real                  | real                  | unsupported (`503`)   | unsupported (`503`)   |
| normal  | `/_ts/consent`                         | `DELETE`, `GET`, `HEAD`, `OPTIONS`, `PATCH`, `PUT`         | literal        | `always`                                     | guarded               | guarded               | guarded               | guarded               |
| normal  | `/_ts/debug/ja4`                       | `GET`                                                      | literal        | `settings.debug.ja4_endpoint_enabled`        | real                  | real                  | real                  | real                  |
| normal  | `/_ts/page-bids`                       | `GET`                                                      | literal        | `always`                                     | real                  | real                  | real                  | real                  |
| normal  | `/_ts/page-bids`                       | `OPTIONS`                                                  | literal        | `always`                                     | guarded               | guarded               | guarded               | guarded               |
| normal  | `/_ts/set-tester`                      | `GET`                                                      | literal        | `settings.tester_cookie.enabled`             | real                  | —                     | —                     | —                     |
| normal  | `/admin/keys/deactivate`               | `DELETE`, `GET`, `HEAD`, `OPTIONS`, `PATCH`, `POST`, `PUT` | literal        | `always`                                     | guarded               | guarded               | guarded               | guarded               |
| normal  | `/admin/keys/rotate`                   | `DELETE`, `GET`, `HEAD`, `OPTIONS`, `PATCH`, `POST`, `PUT` | literal        | `always`                                     | guarded               | guarded               | guarded               | guarded               |
| normal  | `/auction`                             | `POST`                                                     | literal        | `settings.auction.enabled`                   | real                  | real                  | real                  | real                  |
| normal  | `/first-party/click`                   | `GET`                                                      | literal        | `settings.auction.rewrites_auction_clicks()` | real                  | real                  | real                  | real                  |
| normal  | `/first-party/proxy-rebuild`           | `GET`, `POST`                                              | literal        | `settings.auction.rewrites_auction_clicks()` | real                  | real                  | real                  | real                  |
| normal  | `/first-party/proxy`                   | `GET`                                                      | literal        | `settings.auction.rewrite_creatives`         | real                  | real                  | real                  | real                  |
| normal  | `/first-party/sign`                    | `GET`, `POST`                                              | literal        | `settings.auction.rewrite_creatives`         | real                  | real                  | real                  | real                  |
| normal  | `/health`                              | `GET`, `HEAD`                                              | literal        | `always`                                     | real                  | real                  | real                  | real                  |
| normal  | `/ready`                               | `GET`, `HEAD`                                              | literal        | `always`                                     | real                  | real                  | real                  | real                  |
| normal  | `/static/tsjs=<file>`                  | `GET`                                                      | template       | `path.starts_with(/static/tsjs=)`            | real                  | real                  | real                  | real                  |
| normal  | `/verify-signature`                    | `POST`                                                     | literal        | `always`                                     | real                  | real                  | real                  | real                  |
| normal  | `/{*rest}`                             | `DELETE`, `GET`, `HEAD`, `OPTIONS`, `PATCH`, `POST`, `PUT` | template       | `publisher_fallback`                         | publisher fallback    | publisher fallback    | publisher fallback    | publisher fallback    |
| normal  | `/`                                    | `DELETE`, `GET`, `HEAD`, `OPTIONS`, `PATCH`, `POST`, `PUT` | literal        | `publisher_fallback`                         | publisher fallback    | publisher fallback    | publisher fallback    | publisher fallback    |
| normal  | `<proxy.asset_routes[].prefix>{*rest}` | `GET`, `HEAD`                                              | config derived | `settings.proxy.asset_routes[]`              | real                  | —                     | —                     | —                     |
| startup | `/health`                              | `GET`, `HEAD`                                              | literal        | `startup_error`                              | real (`200`)          | real (`200`)          | real (`200`)          | real (`200`)          |
| startup | `/ready`                               | `GET`, `HEAD`                                              | literal        | `startup_error`                              | unavailable (`503`)   | unavailable (`503`)   | unavailable (`503`)   | unavailable (`503`)   |
| startup | `/{*rest}`                             | `DELETE`, `GET`, `HEAD`, `OPTIONS`, `PATCH`, `POST`, `PUT` | template       | `startup_error`                              | startup error (`503`) | startup error (`503`) | startup error (`503`) | startup error (`503`) |
| startup | `/`                                    | `DELETE`, `GET`, `HEAD`, `OPTIONS`, `PATCH`, `POST`, `PUT` | literal        | `startup_error`                              | startup error (`503`) | startup error (`503`) | startup error (`503`) | startup error (`503`) |

`real`, `unsupported`, `guarded`, `publisher fallback`, `unavailable`, and
`startup error` are distinct observable dispositions. Cloudflare supports discovery and
verification with an [operator-managed keyring](./key-rotation#operator-managed-keyring).
Without it, discovery returns `500` and verification returns `200` with
`verified: false`. An em dash means that the adapter has no local route, so the path reaches the
publisher fallback. Outside `/_ts/` the fallback can forward it to the
publisher origin. A `/_ts/` path gets a local `404` instead, as the publisher
fallback contract below describes. The startup rows show what
each path answers when startup fails, in place of every normal route. Axum,
Cloudflare, and Spin serve a separate failure router. Fastly answers `/health`
before it assembles the app and the other startup rows at its entry point; a
method outside the listed seven gets EdgeZero's JSON error at the failure's
status, normally `500`.

For `/auction` and the four `/first-party/` creative routes, the predicate
names the switch that turns the endpoint on. The route stays registered while
its switch is off. Its listed methods then return `404` with the plain-text
body `This endpoint is turned off` and `Cache-Control: no-store, private`, and
the request never reaches the publisher fallback. Other methods on these paths
still go to the publisher fallback. On Fastly, an integration request filter
such as DataDome runs before routing, so its answer keeps precedence over this
`404`.

## Contract conventions

Each endpoint contract below states authentication, request and response shape,
status behavior, cache and CORS behavior, configuration gates, rate limiting,
and an example or an explicit not-applicable value.

`Auth: none` means that the endpoint has no built-in authentication. An
operator can wrap ordinary paths with a `[[handlers]]` Basic-auth rule; operational
probes bypass those rules. Unless
an endpoint says otherwise, it has no endpoint-specific CORS policy and no
in-process rate limiter. Responses still pass through the adapter's standard
response finalizer. Upstream proxies can preserve selected upstream headers;
that is not a blanket CORS grant.

There is no repository-wide error body schema. Some handlers return structured
JSON, some return an empty body, and shared adapter errors are plain text with
safe client-facing messages. EdgeZero's own errors, such as a canonical 404 or
405, a 414 or 431 head-limit rejection, or a 400 for ambiguous request framing,
are JSON with redacted text. A startup failure answers the fixed plain-text
response of the [operational response contract](#operational-probe-contract);
only a Fastly method outside the publisher fallback set gets EdgeZero's JSON.
Treat the status and body documented for each endpoint as authoritative.

An endpoint that reads a request body returns `413` when the declared or
received length passes its cap, and `408` when the body is still unread 30 s
after the request arrived.

## Utility Endpoints

### GET /\_ts/set-tester

Sets a first-party tester marker cookie for QA or troubleshooting workflows.

**Contract:** Auth: none. Request body: not applicable. Rate limit: none.
Endpoint-specific CORS: none.

**Configuration:** Disabled by default. Enable with:

```toml
[tester_cookie]
enabled = true
```

**Response when enabled:**

- **Status:** `204 No Content`
- **Headers:**

```http
Set-Cookie: ts-tester=true; Domain=<publisher.cookie_domain>; Path=/; Secure; SameSite=Lax; Max-Age=<max_age_seconds>
Cache-Control: no-store, private
```

The cookie domain comes from `[publisher].cookie_domain`. The lifetime comes
from `[tester_cookie].max_age_seconds` and defaults to 30 days (2592000).

**Response when disabled:**

- **Status:** `404 Not Found`
- **Set-Cookie:** none

**Example:**

```bash
curl -i "https://edge.example.com/_ts/set-tester"
```

### GET /\_ts/clear-tester

Clears the first-party tester marker cookie for QA or troubleshooting workflows.

**Contract:** Auth: none. Request body: not applicable. Rate limit: none.
Endpoint-specific CORS: none.

**Configuration:** Uses the same `[tester_cookie].enabled` flag as `/_ts/set-tester`.

**Response when enabled:**

- **Status:** `204 No Content`
- **Headers:**

```http
Set-Cookie: ts-tester=; Domain=<publisher.cookie_domain>; Path=/; Secure; SameSite=Lax; Max-Age=0
Cache-Control: no-store, private
```

The cookie domain comes from `[publisher].cookie_domain`.

**Response when disabled:**

- **Status:** `404 Not Found`
- **Set-Cookie:** none

**Example:**

```bash
curl -i "https://edge.example.com/_ts/clear-tester"
```

---

## First-Party Endpoints

### POST /auction

Browser and programmatic auction endpoint. It accepts the Trusted Server ad-unit
request shape and returns an OpenRTB response. Creative markup follows the
independent `[auction].sanitize_creatives`, `[auction].rewrite_creatives` and
`[auction].rewrite_clicks` settings; sanitization is opt-in, asset rewriting is
enabled by default, and click wrapping follows `rewrite_creatives` unless set.

Outbound bid requests omit OpenRTB `user.id` by default. Set
`send_to_bidders = true` under `[ec]` to forward an eligible EC, subject to
the existing consent and record checks. See
[Sending the EC to bidders](/guide/configuration#sending-the-ec-to-bidders).

Configured provider IDs appear in response metadata and provider responses.
Consumers that previously matched the literal provider name `prebid` must use
the configured provider ID, such as `pbs-main`.

**Contract:** Auth: none. The buffered JSON body is limited to 256 KiB. A
successful auction and an intentional no-bid both return `200` JSON; denying
consent produces the no-bid form without calling a provider. An oversized body
returns `413`; malformed input and validation failures use the shared adapter
error mapping; provider failures use the shared `5xx` mapping. The endpoint
sets no dedicated cache or CORS policy and has no in-process rate limiter.
Provider selection, timeouts, and fan-out are governed by `[auction]` and the
enabled provider profiles.

While `[auction].enabled = false`, the default, the endpoint returns `404` with
the plain-text body `This endpoint is turned off` and
`Cache-Control: no-store, private` instead. It answers before any body size
or parse check, so an oversized or malformed body also gets this `404`. It
calls no provider, emits no telemetry event and saves no body EIDs. An enabled
`/auction` saves only body EIDs; no adapter records the browser's EID cookies
from it. See [Route availability](#route-availability).

The optional `eids` and `forwardOnlyEids` fields each hold OpenRTB-style EIDs,
`[{ "source": "...", "uids": [{ "id": "...", "atype": 1 }] }]`. Both pass the
same identity-consent, opt-out and provider-policy filters and reach bidders as
`user.eids`, after the EIDs stored in the EC record. `eids` carries the
browser's persistent IDs and can fill missing partner UIDs in an existing live
EC record. `forwardOnlyEids` carries IDs found only in the auction's
first-party data, such as those a Prebid RTD provider adds. They reach bidders
on this auction only and are never stored. A forward-only uid already in
`eids` or the stored EIDs is sent once. One for a source an enabled identity
provider owns is dropped when the EC record already holds that source's value.

**Request Body:**

```json
{
  "adUnits": [
    {
      "code": "header-banner",
      "mediaTypes": { "banner": { "sizes": [[728, 90]] } },
      "bids": [
        {
          "bidder": "example-server-bidder",
          "params": { "placement": "example-placement" }
        }
      ],
      "bidfloor": 0.5,
      "bidfloorcur": "USD"
    }
  ],
  "config": { "permutive_segments": ["111", "222"] },
  "eids": [
    {
      "source": "ids.example.com",
      "uids": [{ "id": "example-uid", "atype": 1 }]
    }
  ],
  "forwardOnlyEids": [
    {
      "source": "rtd.example.com",
      "uids": [{ "id": "example-rtd-uid", "atype": 3 }]
    }
  ]
}
```

`bidfloor` and `bidfloorcur` are optional. A `bidfloor` that is a JSON number,
`>= 0` and in USD becomes the slot floor: providers receive it as
`imp.bidfloor` with `bidfloorcur: "USD"`. The server doesn't drop winning bids
below it, so check the returned bids if you need the floor enforced. Prebid.js
does that when the publisher's build includes the `priceFloors` module. An
absent or `null` `bidfloorcur` means USD, and a `null` `bidfloor` means no
floor. Any other floor is ignored with a debug log, and the unit is
auctioned without one: a negative `bidfloor`, one that isn't a JSON number
(such as the string `"1.0"`, a boolean or an object), a currency other than
`"USD"`, or a `bidfloorcur` that isn't a string. A bad floor never rejects the
request. JSON can't carry NaN or infinity, and a number too large for a 64-bit
float, such as `1e400`, fails JSON parsing anywhere in the body. `/auction`
doesn't apply the `floor_price` of a configured slot with the same ID. See
[Floor Prices](/guide/auction-orchestration#floor-prices).

`config` is optional auction context. Both `tsjs.requestAds()` and the Prebid
`trustedServer` adapter send it, built from the context that browser
integrations such as Permutive register. The Prebid adapter leaves it out when
no integration returns data. The server keeps only the keys listed in
[`[auction].allowed_context_keys`](/guide/configuration#auction-configuration),
which defaults to none, and silently drops the rest and any value of an
unsupported type. A value may be a string list, a string or a number; only
`permutive_bidder_ortb2` holds an object. Only the `adserver_mock` mediator
reads the context, except `permutive_bidder_ortb2`, which Prebid Server
providers send to the bidders they route as `ext.prebid.bidderconfig`. See
[Permutive data reaching bidders](/guide/integrations/prebid#permutive-data-reaching-bidders).

**Example:**

```bash
curl -X POST https://edge.example.com/auction \
  -H "Content-Type: application/json" \
  -d '{"adUnits":[{"code":"banner","mediaTypes":{"banner":{"sizes":[[300,250]]}}}]}'
```

#### PBS stored-request intent

The reserved `trustedServer` bid accepts `storedRequest` inside `params`, beside
`bidderParams` and `zone`. It does not accept provider IDs, endpoints, or stored IDs.
Bidder keys still resolve through the server's `[auction.bidders]` routes.

| `params.storedRequest` | PBS behavior                                                                                                                                                                                                         |
| ---------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `false`                | Disable stored fallback for this slot on every PBS provider. Usable inline demand still runs.                                                                                                                        |
| `true`                 | Permit stored fallback using the slot `code` as the stored impression ID. Usable inline params take precedence within each provider.                                                                                 |
| Omitted                | Preserve legacy inference for existing callers and server-generated opportunities. Missing, `null`, or empty `bidderParams` permits stored demand; routed empty bidder objects also retain fallback after overrides. |

`storedRequest: null` is invalid, as are strings, numbers, arrays, and objects.
JavaScript `undefined` is removed by JSON serialization, so the server receives an
omitted value and applies legacy inference. An invalid serialized value rejects the
whole envelope, including its inline params and zone, and increments the
malformed-envelope diagnostic. Independent valid direct bidder entries and eligible
non-PBS providers still run; this is not whole-request HTTP rejection. An absent or
empty `bids` list also retains legacy stored inference.

PBS applies provider-local overrides before checking inline demand. If no usable
inline params remain, it uses stored demand only when permitted, otherwise it
omits the impression. If none remain, it makes no PBS request. Eligible APS and
standard providers are unaffected.

A generated envelope that should not request PBS stored demand:

```json
{
  "bidder": "trustedServer",
  "params": { "bidderParams": {}, "storedRequest": false }
}
```

An intentional stored request, posted to `https://edge.example.com/auction`:

```json
{
  "adUnits": [
    {
      "code": "homepage-banner",
      "mediaTypes": { "banner": { "sizes": [[728, 90]] } },
      "bids": [
        {
          "bidder": "trustedServer",
          "params": { "bidderParams": {}, "storedRequest": true }
        }
      ]
    }
  ]
}
```

Stored demand retains existing PBS fanout. Each participating PBS instance must
have the requested slot-code ID. This filtering does not prevent errors from
unrelated invalid bidder params. See [deployment ordering](/guide/integrations/prebid#stored-intent-deployment).

### GET /\_ts/page-bids and GET /\_\_ts/page-bids

Runs the page-level auction used by the TSJS single-page-application hook. The
`/__ts/page-bids` spelling is a deprecated compatibility alias and adds a
`Link` header pointing to its removal issue.

**Request schema:** `path` is optional and defaults to `/`; query and fragment
text inside it are removed before creative-opportunity matching. `format` is
optional and must be `json` when present. A request is admitted only when
`Sec-Fetch-Site: same-origin`, or when `Sec-Fetch-Site` is absent and the
request carries `X-TSJS-Page-Bids`. Every `OPTIONS` request is denied so a
cross-origin caller cannot acquire permission to send that non-simple header.

**Response schema:** `200 application/json` with `{ "slots": [...], "bids":
{...} }`. The ad-stack kill switch, an auction kill switch, or denied consent
returns empty collections. Unknown `format` returns `400`; a rejected GET or
any `OPTIONS` returns `403`; missing `[creative_opportunities]` returns `404`.
The `200`, `400`, and `403` terminal responses are `private, no-store`. The
endpoint has no built-in authentication, CORS grant, or rate limiter.

**Configuration:** `[creative_opportunities]`, `[auction]`, slot page patterns,
provider profiles, and consent settings. Bot and prefetch requests retain slot
shape but skip live provider calls.

Outbound bid requests omit OpenRTB `user.id` by default. Setting
`[ec].send_to_bidders` to `true` permits eligible EC forwarding under the
same consent and record checks used by publisher navigation and `/auction`.

**Example:**

```bash
curl 'https://edge.example.com/_ts/page-bids?path=%2Fnews&format=json' \
  -H 'Sec-Fetch-Site: same-origin'
```

---

## Edge Cookie Endpoints

Partners are configured statically in `[[ec.partners]]` and loaded into an in-memory registry at startup. There is no runtime partner-registration endpoint and the legacy browser pixel sync endpoint has been removed; browser-resolved IDs are ingested through Prebid EID cookies.

---

### GET, POST /\_ts/api/v1/ec

The shared identity app serves this endpoint on Fastly and Axum. It is always
answered locally and uses the configured record service. Without application
identity storage it returns `501`. Every response is private and `no-store`.

A same-origin `POST` accepts a JSON snapshot with optional `tcString`,
`gppString` and `applicableSections` fields. `tcString` follows the IAB
`__tcfapi` name; `tcfString` and other unknown fields are rejected. A posted
string replaces its matching request cookie (`euconsent-v2` or `__gpp`).
Omitted fields retain their matching request cookies, including `__gpp_sid`
when sections are omitted. Present fields must have the declared string or
array type; null is rejected. Posted
`applicableSections` replaces `__gpp_sid`; an empty array clears that hint.
Sections default to empty when neither a posted array nor a request cookie
exists. Missing consent still stays denied where required.

Posted strings must use the client's cookie-safe alphabets: `[A-Za-z0-9._-]+`
for TCF and `[A-Za-z0-9._~=-]+` for GPP. The complete string is validated before
reconstructing request cookies, including any TCF supplementary segments.

The body limit is 16 KiB. TCF strings have an effective 4 KiB decoder limit;
GPP strings are limited to 8 KiB. A posted sections array accepts at most
32 integer IDs, each in `-1..=65535`: `-1` means no section applies, and `0` is
the CMP stub value, which behaves like an absent `__gpp_sid`. The browser
client must match this cap.
Malformed snapshots return `400`, oversized bodies `413`, and missing or
cross-site `Origin` returns `403` before record or provider work.
A `POST` with a `Cookie` field that is not valid UTF-8 also returns `400`,
after the `Origin` check. Cookie values in UTF-8, such as `city=Zürich`, are
accepted. `GET` does not validate a snapshot and still drops malformed
`Cookie` fields during diagnostics preparation.

The shared request/response fixture is
`crates/trusted-server-js/lib/test/fixtures/ec-route-contract.json`; Axum and
Fastly conformance tests POST each case through their real routes. An empty
client snapshot makes no call; the fixture also covers a server-only `{}` POST.
In Prebid identity mode, the server injects this route as
`window.__tsjs_prebid.ecRoute`; see
[Consent reporting to the EC route](./integrations/prebid.md#consent-reporting-to-the-ec-route).

With consent and no EC, the app creates the record before setting `ts-ec`.
SharedID and mirror cookies follow their existing consent, configuration and
opt-out rules. A storage failure never issues an unbacked identity. A withdrawal
tombstones the existing record and expires identity cookies on this response.
If authoritative withdrawal cannot be persisted, it returns `503` while still
clearing the browser identity, so the caller can retry reconciliation.
The JSON contains only the permitted mirror view, `{"v":1,"eids":[...]}`,
excluding expired, non-mirrored and vendor-denied IDs. When the response builds
the mirror, the JSON is that value, the same as the `__Host-ts-eids-mirror`
cookie it sets or keeps unchanged. It lists no EIDs when the response expires
the mirror, or leaves it untouched because the record or the clock could not
be read; the server never echoes a mirror it could not rebuild, so in that case
the JSON does not match the cookie the browser keeps. When the SharedID storage
type is `cookie`, the reader has not set `_pubcid_optout` and Purpose 4 allows
EIDs, the JSON also carries `"sharedId"`: the SharedID this response sets or the
browser already holds. Otherwise the field is absent.

`GET` returns an empty `204` and can restore an existing SharedID cookie from
its record only when current EC and EID permission both allow. It never
creates an EC, changes consent or runs providers. A denied GET emits no identity
cookies and leaves the stored record unchanged; consent reconciliation and
withdrawal use POST. Other methods return `405` with `Allow: GET, POST`.
Browser CMP capture and ordered client consent updates are qualified separately
from this server contract.

---

### GET /\_ts/api/v1/identify

Returns EC identity plus the authenticated partner's UID and EID for the current user.

**Auth:** Bearer token (`Authorization: Bearer <partner-api-key>`)

**Contract:** The request has no body and uses the `ts-ec` cookie plus the
request consent context. `200` returns the JSON shape below; `204` means there
is no active EC ID; `401` means the Bearer token is unknown; and `403` means
consent or the request origin was denied, or the EC record is tombstoned or
missing. Disclosure requires both EC consent and EID-persistence consent
(TCF Purposes 1 and 4). When the partner's source belongs to an identity
provider, disclosure also requires that provider's TCF vendor consent and no
opt-out from that provider, whether this request's cookies carry it or the EC
record remembers it; otherwise identify answers `403`, as Trusted Server makes
no lookup to that provider either. When the partner sets `tcf_vendor_id`,
disclosure also requires that vendor's consent wherever TCF applies. A source its
provider excludes where GDPR applies still answers `200` for a GDPR visitor,
without `uid` and `eid`. Consent and record denials return `{"consent":"denied"}`
without `ec`. A KV read failure returns `503` with `{"error":"kv_unavailable"}`
and no `ec`. Every response is `no-store`, varies on `Origin` and
`Authorization`, and also sends `Pragma: no-cache`. HTTPS origins equal to or
below `[publisher].domain` receive reflected credentialed CORS for
`GET, OPTIONS`; every other supplied origin receives `403`. `OPTIONS` returns
`200` for no origin or an allowed origin. There is no endpoint rate limiter.
The endpoint requires the EC store and a statically configured
`[[ec.partners]]` token. Without an EC store, `GET` returns
`501 {"error":"ec_store_not_configured"}` locally, after the same origin
policy (`403` for a denied origin, reflected CORS for an allowed one).
Fastly and Axum use the shared identity app when a record store is configured.
Cloudflare and Spin reject unsupported storage configuration and answer `501`
to `GET`; `OPTIONS` preflight is still answered locally. Every other
method returns `405` with `Allow: GET, OPTIONS`. No request on this path is
proxied to the publisher origin.

**Request:**

- Uses `ts-ec` cookie and consent signals

**Response (example):**

```json
{
  "ec": "954d...e0c3.nZ1GxL",
  "consent": "ok",
  "degraded": false,
  "source_domain": "ssp.example.com",
  "uid": "mock-user-123",
  "eid": {
    "source": "ssp.example.com",
    "uids": [{ "id": "mock-user-123", "atype": 3 }]
  },
  "cluster_size": 3
}
```

`degraded` is retained for compatibility and is always `false`; KV read failures
return `503`.

`uid`, `eid`, and `cluster_size` are optional and omitted when unavailable
(e.g. no partner UID synced yet or cluster size evaluation failed).

---

### POST /\_ts/api/v1/batch-sync

Server-to-server batch sync endpoint for writing EC ID to partner UID mappings. Mapping timestamps are retained in the request schema for compatibility, but they no longer order writes because EC identity entries do not store per-partner sync timestamps.

**Auth:** Bearer token (`Authorization: Bearer <partner-api-key>`)

**Contract:** The JSON body is limited to 2 MiB and 1,000 mappings. The
per-partner, per-minute limit is `ec.partners[].batch_rate_limit`. Responses are
`200` when every mapping is accepted or `207` when at least one is rejected;
item reasons are `invalid_ec_id`, `invalid_partner_uid`, `ineligible`,
`provider_owned` (the source belongs to a server-side identity provider),
`row_full` (the EC's row would exceed its 16 KiB limit; retrying gives the
same result), or `kv_unavailable`. Authentication failure returns `401 {"error":"invalid_token"}`;
rate exhaustion returns `429`; an oversized body returns `413`; too many
mappings returns `400`. The endpoint emits JSON but defines no dedicated cache
or CORS headers. It requires the EC KV store; without one it returns
`501 {"error":"ec_store_not_configured"}` locally. Fastly and Axum execute
batch sync through the shared record store; Cloudflare and Spin answer `501`. Every method other
than `POST` returns `405 {"error":"method_not_allowed"}` with `Allow: POST`. No
request on this path is proxied to the publisher origin.

**Batch processing behavior:**

- Every mapping is validated before any KV update. Validation errors retain their
  original input index.
- Valid mappings are grouped by normalized EC ID: only the 64-character hex
  prefix is lowercased; the six-character suffix remains case-sensitive.
- Groups are processed in first-valid-occurrence order, with one call to the
  CAS-protected KV update path per distinct normalized EC ID. Within a group, the
  last valid `partner_uid` in request order is persisted. An invalid mapping
  never replaces a group's final UID.
- A successful or unchanged update accepts every valid mapping in its group.
  Missing and withdrawn EC entries reject every valid mapping in their group as
  `ineligible`. So does an entry whose stored consent withholds TCF vendor
  consent from the partner's `tcf_vendor_id` or from a provider vendor that
  gates its source. The request carries no reader consent, so the TCF or GPP
  string stored with the entry decides, with the applicable GPP sections
  (`__gpp_sid`) stored alongside a GPP string deciding, as on a request,
  whether its EU TCF section applies. It is stored when the entry is created
  and replaced by the reader's current strings whenever a later page load
  writes the entry, never cleared by a request without consent cookies. While
  `[consent].check_expiration` is on (the default), a stored TCF source older
  than `[consent].max_consent_age_days` is ignored, and an entry whose every
  stored TCF source is that old counts as refused, as on a request. When the
  entry stored both a TC string and a GPP string with an EU TCF section, a
  refusal in either fresh one counts. An entry stored without either
  string is not gated.
- If a KV infrastructure failure occurs, every valid mapping in the failing
  group and each unprocessed valid group is rejected as `kv_unavailable`; no
  later group is updated. Already processed groups keep their outcomes, and
  validation errors are preserved.
- Each input receives exactly one outcome, so `accepted + rejected` equals the
  number of submitted mappings. `errors` is sorted by original input index. The
  endpoint returns `200 OK` only when all mappings are accepted; otherwise it
  returns `207 Multi-Status`.

Groupwise failure behavior is intentional: for `A(valid), B(valid), A(valid)`,
if A's group succeeds and B's group has an infrastructure failure, both A
mappings are accepted even though the second A appears after B in the input.

**Request Body:**

```json
{
  "mappings": [
    {
      "ec_id": "954d8e7398dd993f78e3875ca1ef7841249781240e913157c1f2d6a6c960e0c3.nZ1GxL",
      "partner_uid": "mock-user-123",
      "timestamp": 1775147300
    }
  ]
}
```

**Response:**

```json
{
  "accepted": 1,
  "rejected": 0,
  "errors": []
}
```

**Example:** `curl -X POST https://edge.example.com/_ts/api/v1/batch-sync -H
'Authorization: Bearer <partner-api-key>' -H 'Content-Type: application/json'
--data @mappings.json`.

---

### GET /first-party/proxy

Unified proxy for resources referenced by creatives (images, scripts, CSS, etc.).

**Query Parameters:**

| Parameter | Type    | Required | Description                                                                 |
| --------- | ------- | -------- | --------------------------------------------------------------------------- |
| `tsurl`   | string  | Yes      | Target URL without query parameters (base URL)                              |
| `tstoken` | string  | Yes      | Base64url SHA-256 token derived from the encrypted `proxy` label and target |
| `tsexp`   | integer | No       | Unix expiry carried by newly minted URLs and covered by `tstoken`           |
| `*`       | any     | No       | Original target URL query parameters (preserved as-is)                      |

`tsurl` must be the first parameter and `tstoken` the last; every parameter
between them is signed in order. `tsurl` must be exactly the base the signer
emits (an absolute `http`/`https` URL in canonical form, with no query or
fragment), and the request URL must not carry a fragment. When several signed
parameters are named `tsexp`, the last one is the expiry.

The signature is bound to the endpoint: `tstoken` covers the label `proxy`
followed by the reconstructed target. A `/first-party/click` URL whose path is
rewritten to `/first-party/proxy` returns `403`.

**Response:**

- **Content-Type:** Mirrors upstream or inferred from content
- **Body:** Proxied resource content
  - HTML responses: Rewritten with creative processor
  - Image responses: Proxied with content-type inference
  - Other: Passed through
- **Isolation:** Every proxied response carries a `Content-Security-Policy`
  with the `sandbox` directive and `X-Content-Type-Options: nosniff`, so a
  proxied document runs in an opaque origin. See
  [Response Isolation](/guide/first-party-proxy#response-isolation)

**Behavior:**

- Validates `tstoken` against the proxy label and the reconstructed URL
- Follows redirects (301/302/303/307/308, max 4 hops)
- Injects `ts-ec` only when the request has a canonical `ts-ec` cookie,
  current-request consent permits disclosure, and the destination matches a
  `[[proxy.identity_endpoints]]` grant; every other fetch has `ts-ec` removed
- Logs 1×1 pixel impressions
- Enforces `proxy.allowed_domains` on the initial fetch and every redirect;
  an empty list is open mode

**Contract:** Auth: signed query token, not HTTP credentials. Success preserves
the upstream status and selected headers; HTML and CSS can be rewritten and
image content type can be inferred. Missing or misplaced `tsurl`/`tstoken`,
a non-canonical `tsurl`, malformed or expired `tsexp`, and upstream proxy failures currently use the shared `502`
proxy-error mapping; a mismatched token or blocked host returns `403`.
Redirects are followed for 301/302/303/307/308, with at most four hops. Cache
and CORS are derived from the sanitized upstream response and response
finalization; there is no endpoint CORS grant or rate limiter. This endpoint
validates an existing signature—it does not mint one. Signing depends on
`publisher.proxy_secret`; server-side fetches also enforce
`proxy.allowed_domains`.

While `[auction].rewrite_creatives = false`, the endpoint returns `404` with
`Cache-Control: no-store, private` before it validates the token or fetches
anything. See [Route availability](#route-availability).

**Example:**

```bash
# Original URL: https://ad.doubleclick.net/pixel?id=123&type=view
# Signed proxy URL:
curl "https://edge.example.com/first-party/proxy?tsurl=https://ad.doubleclick.net/pixel&id=123&type=view&tstoken=abc123xyz..."
```

**Error Responses:**

- `403 Forbidden` - Token validation or allowed-domain validation failed, or a
  [service worker script request](./first-party-proxy.md#service-workers)
- `404 Not Found` - `[auction].rewrite_creatives` is off
- `502 Bad Gateway` - Missing signing fields, invalid/expired expiration, or
  upstream proxy failure

---

### GET /first-party/click

Click tracking redirect endpoint.

**Query Parameters:**

| Parameter | Type    | Required | Description                                                                 |
| --------- | ------- | -------- | --------------------------------------------------------------------------- |
| `tsurl`   | string  | Yes      | Target redirect URL without query parameters                                |
| `tstoken` | string  | Yes      | Base64url SHA-256 token derived from the encrypted `click` label and target |
| `tsexp`   | integer | No       | Optional Unix expiry covered by `tstoken`                                   |
| `*`       | any     | No       | Original target URL query parameters                                        |

The layout rules are the same as for `/first-party/proxy`. The signature is
bound to the click endpoint (label `click`), so a `/first-party/proxy` or
`/first-party/sign` URL whose path is rewritten to `/first-party/click`
returns `403`.

**Response:**

- **Status:** `302 Found`
- **Location:** Reconstructed target URL, with the request's EC ID injected
  only when the target matches a `[[proxy.identity_endpoints]]` grant and
  current-request consent permits disclosure

**Behavior:**

- Validates `tstoken` against the click label and the reconstructed URL
- Injects `ts-ec` only when the request has a canonical `ts-ec` cookie,
  current-request consent permits both EC use and EID disclosure, and the
  target matches an identity endpoint grant (HTTPS, no userinfo, no
  percent-escaped path). The injected value replaces any existing `ts-ec`.
  Otherwise the validated target and its existing query are preserved. The
  `x-ts-ec` request header is never forwarded.
- Logs `redirect params_present=… rule=… disclosure=<reason> ec_id=…`.
  `rule` reports the matched grant ID or `(none)` even when nothing is disclosed.
  `disclosure` is `Eligible`, `ConsentWithheld` or `NoCanonicalCookie`, and
  `ec_id` is a redacted EC ID only when `ts-ec` was appended; it omits target
  URLs, referer and user agent
- Does not proxy content (redirect only)

**Contract:** Auth: signed query token. A valid request returns `302` with
`Cache-Control: no-store, private`; it does not apply `proxy.allowed_domains`
because it performs no server-side fetch. Signature errors have the same `403`
versus shared `502` split as `/first-party/proxy`. The route has no dedicated
CORS grant or rate limiter and validates rather than mints a signature.

While click wrapping is off, the endpoint returns `404` with
`Cache-Control: no-store, private` before it validates the token. Click
wrapping is off when `[auction].rewrite_clicks = false`, or when
`rewrite_creatives = false` and `rewrite_clicks` is unset. See
[Route availability](#route-availability).

**Example:**

```bash
curl -I "https://edge.example.com/first-party/click?tsurl=https://advertiser.example.com/landing&campaign=123&tstoken=xyz..."
# → 302 Location: https://advertiser.example.com/landing?campaign=123&ts-ec=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.abc123
#   (ts-ec only when a grant matches the landing page and consent allows it)
```

---

### GET/POST /first-party/sign

URL signing endpoint. Returns a signed first-party proxy URL for a valid HTTP or HTTPS target. When `proxy.allowed_domains` is non-empty, the endpoint checks the parsed target host before signing. An empty list permits every valid host.

**Contract:** Auth: none unless an operator adds a handler. GET accepts a `url`
query value; POST accepts `{ "url": "..." }` and is limited to 64 KiB. `200`
returns `{href, base}` and gives `href` a 30-second `tsexp`. A disallowed host
returns `403`, an oversized POST returns `413`, and malformed/unsupported URLs
or JSON use the current shared error mapping. The endpoint sets JSON content
type but no dedicated cache or CORS policy and has no rate limiter. It mints a
new proxy signature; it does not validate a caller-supplied `tstoken`.
Signing depends on `publisher.proxy_secret` and checks
`proxy.allowed_domains` before minting.

While `[auction].rewrite_creatives = false`, GET and POST return `404` with
`Cache-Control: no-store, private` before any body or URL check. The creative
runtime then loads the original URL. See
[Route availability](#route-availability).

**Request Methods:** GET or POST

**GET Request:**

```bash
curl "https://edge.example.com/first-party/sign?url=https://cdn.example.com/pixel.gif"
```

**POST Request:**

```bash
curl -X POST https://edge.example.com/first-party/sign \
  -H "Content-Type: application/json" \
  -d '{"url":"https://cdn.example.com/pixel.gif"}'
```

**Response:**

```json
{
  "href": "https://ads.publisher.example/first-party/proxy?tsurl=https%3A%2F%2Fcdn.example.com%2Fpixel.gif&tsexp=1234567890&tstoken=abc123...",
  "base": "https://cdn.example.com/pixel.gif"
}
```

`href` is an absolute signed proxy URL on
[`publisher.public_origin`](/guide/configuration#public_origin). See that section
for the default authority, EC cookie scope, and coordinated upgrade/rollback
warning. `base` is the normalized target without its query or fragment.

**Error Responses:**

- `403 Forbidden`: The target has a valid host that does not match a non-empty `proxy.allowed_domains` list
- `404 Not Found`: `[auction].rewrite_creatives` is off
- `413 Payload Too Large`: The POST body exceeds 64 KiB
- `502 Bad Gateway`: The target host matches `rewrite.exclude_domains` or is outside a non-empty `rewrite.include_domains`
- Shared `5xx`: Malformed JSON or an invalid/unsupported target under the
  current proxy-error mapping

**Use Cases:**

- TSJS creative runtime (image/iframe proxying)
- Dynamic URL signing in client-side code
- Testing proxy URL generation

---

### POST /first-party/proxy-rebuild

URL mutation recovery endpoint. Re-signs a click URL after creative JavaScript modifies its query parameters. The original `tstoken` is validated first, and `tsurl`, `tstoken`, and `tsexp` can never be added or removed. `tsclick` must carry a click signature: a proxy or `/first-party/sign` URL whose path is rewritten to `/first-party/click` returns `403`. The rebuilt URL is signed for the click endpoint.

**Contract:** Auth: the original signed click URL. JSON and form POST bodies
are limited to 64 KiB. A JSON POST returns `200` with the response below; GET
and form-encoded POST return `302` to the rebuilt click URL. All success forms
are `no-store, private`. A bad original token returns `403`; malformed input,
an expired token, a non-click `tsclick`, a reserved-field mutation, or an
attempt to add a key still present after deletions uses the shared error
mapping; oversized bodies return `413`. To replace an ordinary parameter,
list it in `del` and supply its new value in `add`. There is no dedicated CORS
grant or rate limiter. Rebuild validates the old signature before minting its
replacement and never permits `tsurl`, `tstoken`, or `tsexp` mutation.
Validation and re-signing depend on `publisher.proxy_secret`.

While click wrapping is off, any `POST` returns `404` with
`Cache-Control: no-store, private` before its content type, body or token is
checked. The switch is the same as for
[`/first-party/click`](#get-first-party-click). See
[Route availability](#route-availability).

**Request Body:**

```json
{
  "tsclick": "/first-party/click?tsurl=https%3A%2F%2Fadvertiser.example%2F&campaign=123&old_param=1&tstoken=original...",
  "add": {
    "utm_source": "banner"
  },
  "del": ["old_param"]
}
```

`tsclick` accepts absolute URLs emitted by the rewriter and existing
root-relative signed URLs. The rebuilt `href` is absolute on
[`publisher.public_origin`](/guide/configuration#public_origin).

**Response:**

```json
{
  "href": "https://ads.publisher.example/first-party/click?tsurl=https%3A%2F%2Fadvertiser.example%2F&campaign=123&utm_source=banner&tstoken=new...",
  "base": "https://advertiser.example/",
  "added": { "utm_source": "banner" },
  "removed": ["old_param"]
}
```

**Use Cases:**

- TSJS click guard (automatic URL repair) on same-origin pages
- Handling creative JavaScript that modifies tracking URLs

---

### GET /first-party/proxy-rebuild

Navigation form of the same recovery, for creatives rendered in a sandboxed iframe without `allow-same-origin`. Their opaque origin makes the JSON POST a CORS-preflighted cross-origin request that the endpoint does not answer, so the click guard navigates here instead. Navigations are not subject to CORS.

**Query Parameters:**

| Parameter | Required | Description                                       |
| --------- | -------- | ------------------------------------------------- |
| `tsclick` | Yes      | URL-encoded signed click URL                      |
| `add`     | No       | URL-encoded JSON object of parameters to add      |
| `del`     | No       | URL-encoded JSON array of parameter names to drop |

**Response:** `302` with an absolute rebuilt click URL on
[`publisher.public_origin`](/guide/configuration#public_origin), in
`Location` and `Cache-Control: no-store, private`. The browser follows it to
`/first-party/click`, which redirects on to the advertiser.

Validation is identical to the POST form. While click wrapping is off, the GET
form also returns `404` with `Cache-Control: no-store, private`.

**Form-encoded POST (navigation, no URL length limit):** when the GET recovery URL would exceed the platform's request-URL limit (Fastly Compute rejects request URLs over 8192 bytes before the handler runs), the click guard submits a form instead. A `POST` carrying `Content-Type: application/x-www-form-urlencoded` with the same `tsclick`/`add`/`del` fields is treated as a navigation and answered with the same `302`, not the JSON body.

---

## Request Signing Endpoints

Fastly uses linked stores. Axum, Cloudflare and Spin support an
[operator-managed keyring](./key-rotation#operator-managed-keyring) for signing, discovery and
verification. Spin also supports legacy stores. The admin routes below
only manage Fastly keys. Reserved IDs include
`active-kids`, `current-kid`, `.` and `..`.
Only active IDs verify, even if a retired public JWK remains in storage.

### GET /.well-known/trusted-server.json

Returns the Trusted Server discovery document, which includes active public keys in JWKS
format for signature verification.

**Contract:** Auth: none. Request body: not applicable. `200 application/json`
returns `{version, jwks}`; signing-store lookup, parse, or serialization failure
uses the shared `500` response. The endpoint has no dedicated cache, CORS, or
rate-limit policy. It requires usable `[request_signing]` storage and at least
the store state needed to enumerate active public keys.

**Response:**

```json
{
  "version": "1.0",
  "jwks": {
    "keys": [
      {
        "kty": "OKP",
        "crv": "Ed25519",
        "kid": "ts-2025-01-A",
        "use": "sig",
        "x": "UVTi04QLrIuB7jXpVfHjUTVN5aIdcbPNr50umTtN8pw"
      }
    ]
  }
}
```

**Example:**

```bash
curl https://edge.example.com/.well-known/trusted-server.json
```

**Use Cases:**

- Signature verification by downstream systems
- Key rotation validation
- Integration testing

---

### POST /verify-signature

Verifies a signature against a payload and key ID. Supply the exact signed
text as `payload`, preserving whitespace and field order. Encode only the
signature as unpadded base64url.

**Contract:** Auth: none. The JSON body is limited to 4 KiB. A syntactically
valid request always returns `200 application/json`: `verified` is false for an
invalid signature, missing key, or internal verification failure, and the
internal failure is exposed only as the sanitized `internal verification error`
value. An oversized body returns `413`; malformed JSON uses the shared `500`
configuration-error mapping. There is no dedicated cache, CORS, or rate-limit
policy. `[request_signing]` storage must be readable.

**Request Body:**

```json
{
  "payload": "Hello World",
  "signature": "base64-signature",
  "kid": "ts-2025-01-A"
}
```

**Response (Success):**

```json
{
  "verified": true,
  "kid": "ts-2025-01-A",
  "message": "Signature verified successfully"
}
```

**Response (Failure):**

```json
{
  "verified": false,
  "kid": "ts-2025-01-A",
  "message": "Signature verification failed",
  "error": "Invalid signature"
}
```

**Example:**

```bash
curl -X POST https://edge.example.com/verify-signature \
  -H "Content-Type: application/json" \
  -d '{"payload":"Hello World","signature":"abc123...","kid":"ts-2025-01-A"}'
```

---

### POST /\_ts/admin/keys/rotate

Generates and activates a new signing key.

**Authentication:** Requires basic auth (configured via `handlers` in `trusted-server.toml`)

**Contract:** Fastly implements this route; Axum, Cloudflare, and Spin return
`501`. Startup requires complete Basic-auth coverage of `/_ts/admin`. The body
is empty or JSON `{ "kid": "..." }`, limited to 4 KiB. A supplied KID must be
1–128 characters, use ASCII alphanumerics plus `-_.:`, and start with a
lowercase ASCII letter. Success returns `200`; invalid KIDs return structured
`400`; store/rotation failures return structured `500`. Successful and failure
bodies use the same schema and set `success` accordingly. The handler defines
no dedicated cache, CORS, or rate-limit policy.

**Request Body (Optional):**

```json
{
  "kid": "custom-key-id"
}
```

If omitted, auto-generates date-based ID (e.g., `ts-2025-01-15-A`).

**Response:**

```json
{
  "success": true,
  "message": "Key rotated successfully",
  "new_kid": "ts-2025-01-15-A",
  "previous_kid": "ts-2025-01-14-A",
  "active_kids": ["ts-2025-01-15-A", "ts-2025-01-14-A"],
  "jwk": { "kty": "OKP", "crv": "Ed25519", "kid": "ts-2025-01-15-A" }
}
```

**Example:**

```bash
# TRUSTED_SERVER_ADMIN_PASSWORD holds the admin password
ts keys rotate --service https://edge.example.com [--kid custom-key-id]
```

`ts keys rotate --service` reads the password from `TRUSTED_SERVER_ADMIN_PASSWORD` only,
so it never reaches shell history or `ps`. Fallback with curl, reading
credentials from a netrc file (mode `600`) that holds one line,
`machine edge.example.com login admin password <admin-password>`:

```bash
curl -X POST https://edge.example.com/_ts/admin/keys/rotate \
  --netrc-file ~/.ts-admin.netrc \
  -H "Content-Type: application/json"
```

**Behavior:**

- Keeps both new and previous key active
- Updates `current-kid` to new key
- Preserves old key for graceful transition

See [Key Rotation Guide](./key-rotation.md) for workflow details.

---

### POST /\_ts/admin/keys/deactivate

Deactivates or deletes a signing key.

**Authentication:** Requires basic auth

**Contract:** Fastly implements this route; Axum, Cloudflare, and Spin return
`501`. The JSON body is limited to 4 KiB. Deactivation accepts legacy KIDs that
satisfy the 1–128 character and safe-character rules but do not satisfy the
new-key lowercase-leading rule. Success returns `200`; invalid KIDs return a
structured `400`; storage failures return a structured `500`. The handler
defines no dedicated cache, CORS, or rate-limit policy.

**Request Body:**

```json
{
  "kid": "ts-2025-01-14-A",
  "delete": false
}
```

| Field    | Type    | Required | Description                                       |
| -------- | ------- | -------- | ------------------------------------------------- |
| `kid`    | string  | Yes      | Key ID to deactivate                              |
| `delete` | boolean | No       | If true, permanently removes key (default: false) |

**Response:**

```json
{
  "success": true,
  "message": "Key deactivated successfully",
  "deactivated_kid": "ts-2025-01-14-A",
  "deleted": false,
  "remaining_active_kids": ["ts-2025-01-15-A"]
}
```

**Example:**

```bash
# TRUSTED_SERVER_ADMIN_PASSWORD holds the admin password
ts keys deactivate --service https://edge.example.com --kid ts-2025-01-14-A [--delete [--yes]]
```

`--delete` asks for confirmation before sending; a run whose stdin or stderr
is not a terminal must add `--yes`. Fallback with curl:

```bash
curl -X POST https://edge.example.com/_ts/admin/keys/deactivate \
  --netrc-file ~/.ts-admin.netrc \
  -H "Content-Type: application/json" \
  -d '{"kid":"ts-2025-01-14-A","delete":true}'
```

---

## Admin Diagnostic Endpoints

These endpoints expose sensitive identity and cookie data and require HTTP Basic Authentication. Configure a handler that covers the entire `/_ts/admin` namespace; startup rejects configurations that do not protect every admin route, including handlers that match only some `/_ts/admin/ec/{id}` values — the dynamic route needs a prefix-level matcher such as `^/_ts/admin` or `^/_ts/admin/ec/`. The whole `/_ts/admin` prefix is reserved: any admin path that reaches publisher fallback — unknown, malformed, or percent-encoded (`/_ts/admin%2Fec`) — is answered locally with `404` and is never proxied, so an admin `Authorization` header and request body never reach the publisher origin. The retired non-`/_ts` `/admin/keys` aliases are reserved the same way. Normal diagnostic-handler responses after successful authentication are JSON with `Cache-Control: no-store`. Missing or invalid credentials receive the shared plaintext `401 Unauthorized` Basic-auth challenge. Unexpected configuration or KV failures use the adapter's shared plaintext `5xx` error response. Those authentication and internal-error responses are outside the diagnostic JSON and cache-header contract.

The diagnostic handlers have no CORS grant or in-process rate limiter. Apply an
edge policy if operator access also needs request-rate enforcement.

The `ts ec` commands call these routes without putting the admin password on the
command line. They read it from `TRUSTED_SERVER_ADMIN_PASSWORD`, take the admin
username from `--username` (default `admin`), and require an HTTPS `--service`
URL (plain HTTP only for `localhost`, `127.0.0.1`, or `::1`). They print the
response to standard output and write nothing to disk or to the CLI log. The
responses carry raw consent strings and partner UIDs, so treat the output as
sensitive. `curl` remains a fallback.

Human-readable summaries and refusal messages escape control characters in response
values, so decoded identifiers cannot change terminal state or insert extra report lines.
`--json` preserves the service's JSON encoding and formatting.

The examples below use fictional IDs and values only.

### GET /\_ts/admin/ec

### GET /\_ts/admin/ec/`{id}`

Reads an EC identity-graph record for troubleshooting. The explicit route accepts an EC ID in `{64 lowercase hex}.{6 alphanumeric}` format. The bare route uses the request's `ts-ec` cookie.

Fastly and Axum implement this lookup through the shared record service when identity storage is configured. Without a record service, the route returns `501 Not Implemented`, as it does on Cloudflare and Spin.

**Response fields:**

- `ec_id`, `store`, and `generation` identify the raw KV lookup.
- `entry` preserves the stored JSON shape, including unknown and legacy fields, except where provider IDs could not be checked: an `ids` member that cannot be read as a partner ID is left out and reported in `auction.skipped` as `unreadable`, an `ids` that is not an object is removed, and a body that is not a JSON object is shown as `null`. An accepted `ids` member's `uid` and `eids` show as this build decodes them, so fields it does not know inside an EID or a UID are not shown; the member's other fields are kept. Derived `created_iso` and `consent.updated_iso` fields are added only when absent.
- `metadata` preserves the stored metadata JSON shape.
- Provider refresh state is private: every `refresh.state` in `entry` is shown as `"[redacted]"`, while `refresh.from` stays visible.
- `tombstone` reports whether consent has been withdrawn. It is absent when the entry body cannot be deserialized as the typed EC schema, even if it parses as JSON.
- `auction.eids` previews the partner EIDs the stored record can contribute; `auction.skipped` explains filtered IDs.
- `entry_error` and `metadata_error` describe malformed or schema-incompatible records. A body that is not valid JSON is withheld, because its provider IDs cannot be checked. Provider IDs in `entry` and `auction` follow the same owner and lifetime policy as the live read, and refresh state is redacted. A provider UID an older build stored without an expiry shows the `exp` that policy derives, even before the row stores it.

The auction preview validates the stored record and partner configuration, but cannot reproduce live per-request consent checks. It must not be treated as proof that a specific auction request will receive those EIDs.

**Status codes:**

| Status | Meaning                                                     |
| ------ | ----------------------------------------------------------- |
| `200`  | Record found, including inspectable corrupt records         |
| `400`  | Invalid explicit EC ID                                      |
| `401`  | Missing or invalid Basic credentials                        |
| `404`  | Record not found, or the bare route has no `ts-ec` cookie   |
| `405`  | Method other than `GET` (`Allow: GET`)                      |
| `501`  | EC identity graph unavailable on this adapter or deployment |
| `5xx`  | Unexpected configuration or KV failure (plaintext)          |

`ts ec show` checks the EC ID format before sending anything, then prints the
tombstone state, the auction EIDs, and each skipped partner ID with its reason.
`--json` prints the full response unchanged. A `404` is reported as no record for
the EC ID, or a service that may predate the EC lookup endpoint, and a `501` as a deployment without an identity graph. The bare
`/_ts/admin/ec` route has no command; pass the `ts-ec` cookie's value to
`ts ec show` instead.

```bash
# Prompts without echoing, so the password stays out of shell history.
read -rs TRUSTED_SERVER_ADMIN_PASSWORD && export TRUSTED_SERVER_ADMIN_PASSWORD
ts ec show --service https://edge.example.com \
  aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.abc123
```

With `curl`:

```bash
curl -u 'admin:<resolved-admin-password>' \
  "https://edge.example.com/_ts/admin/ec/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.abc123"

curl -u 'admin:<resolved-admin-password>' \
  --cookie "ts-ec=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.abc123" \
  "https://edge.example.com/_ts/admin/ec"
```

### GET /\_ts/admin/eids

Parses the request's `ts-eids` cookie and the SharedID cookie (Prebid's configured `storage.name`, or `sharedId` without one) and previews which configured partner IDs cookie ingestion would match or drop. Either a `_pubcid_optout` or `_pbjs_id_optout` cookie, with any value (including empty), keeps the SharedID out of the preview and sets `sharedid_opted_out`. It performs request inspection only: it does not read or write KV and is available on every adapter. The preview lists candidate matches from the cookies alone; it does not apply the TCF Purpose 1 + 4 consent gate on identity-graph writes, does not see `/auction` request-body EIDs, and does not account for partner UIDs already stored in KV.

After successful authentication this endpoint always returns `200 OK`; missing or malformed cookies are represented by `cookie_present`, `sharedid_present`, and `parse_error`. The `ingest.matched` and `ingest.unmatched` arrays show the ingestion preview. Each unmatched entry contains its `source` and either a `no_partner` reason when no configured partner recognizes it or `no_valid_uid` when the partner exists but every supplied UID is empty or exceeds the storage limit.

The request body is not applicable. The `200` JSON response is `no-store`.
`401`, `405`, and unexpected `5xx` responses follow the shared admin behavior
above. The route is available on every adapter and depends on configured EC
partners, but not on the EC KV store.

```json
{
  "ingest": {
    "matched": [
      {
        "source_domain": "configured.example",
        "uid": "fictional-uid"
      }
    ],
    "unmatched": [
      {
        "source": "unknown.example",
        "reason": "no_partner"
      }
    ]
  }
}
```

`ts ec eids` sends the values you pass as the request's `ts-eids` and SharedID
cookies and prints the matched and unmatched partner IDs with their reasons. It
requires at least one of `--ts-eids` and `--shared-id`. The SharedID value goes
under `--shared-id-cookie`, default `sharedId`: set it to the `storage.name` of
Prebid's `sharedId` module, for example `_pubcid`, because the service reads the
SharedID from that cookie whenever Prebid configures SharedID storage. The
summary reports `sharedid_opted_out` as well. Copy each value from the
browser's cookie storage; a value containing `;` or whitespace is refused. `--json`
prints the full response unchanged.

```bash
# Prompts without echoing, so the password stays out of shell history.
read -rs TRUSTED_SERVER_ADMIN_PASSWORD && export TRUSTED_SERVER_ADMIN_PASSWORD
ts ec eids --service https://edge.example.com \
  --ts-eids '<ts-eids-cookie-value>' \
  --shared-id '<sharedid-cookie-value>' --shared-id-cookie _pubcid
```

With `curl`:

```bash
curl -u 'admin:<resolved-admin-password>' \
  --cookie "sharedId=fictional-shared-id" \
  "https://edge.example.com/_ts/admin/eids"
```

Malformed diagnostic paths return a local `404`, and unsupported methods return a local `405`; they are never forwarded to the publisher origin.

### Legacy /admin/keys/rotate and /admin/keys/deactivate aliases

All seven fallback methods return local `404 text/plain`. These retired aliases
accept no schema, invoke no key operation, forward nothing to the publisher,
and define no cache, CORS, or rate-limit policy. Example: `curl -i
https://edge.example.com/admin/keys/rotate` must not reach the origin.

---

## Operational and fallback endpoints

### Operational probe contract

GET and HEAD `/health` report liveness. GET and HEAD `/ready` report whether
this instance initialized the application. Use `/ready` for load-balancer
admission and deployment checks. This is the normative operational response
contract for every adapter. Bodies are exact UTF-8 bytes; `\n` is one newline.

| Adapter    | State                 | GET `/health` | GET `/ready`                   | Ordinary supported routes      |
| ---------- | --------------------- | ------------- | ------------------------------ | ------------------------------ |
| Fastly     | Initialized           | `200`, `ok`   | `200`, `ready`                 | Existing behavior              |
| Fastly     | Initialization failed | `200`, `ok`   | `503`, `Service Unavailable\n` | `503`, `Service Unavailable\n` |
| Axum       | Initialized           | `200`, `ok`   | `200`, `ready`                 | Existing behavior              |
| Axum       | Initialization failed | `200`, `ok`   | `503`, `Service Unavailable\n` | `503`, `Service Unavailable\n` |
| Cloudflare | Initialized           | `200`, `ok`   | `200`, `ready`                 | Existing behavior              |
| Cloudflare | Initialization failed | `200`, `ok`   | `503`, `Service Unavailable\n` | `503`, `Service Unavailable\n` |
| Spin       | Initialized           | `200`, `ok`   | `200`, `ready`                 | Existing behavior              |
| Spin       | Initialization failed | `200`, `ok`   | `503`, `Service Unavailable\n` | `503`, `Service Unavailable\n` |

HEAD returns the corresponding GET status and contract headers with an empty
body. Exactness applies to the URI path delivered by the runtime, after any
platform normalization; it does not promise raw request-target spelling. Only
exact delivered paths match, ignoring the query: `/health?check=1` is a probe;
`/health/`, `/ready/`, nested paths, and differently cased paths use ordinary
routing. Other methods on these paths retain ordinary routing. Failed-startup
ordinary routes cover GET, POST, HEAD, OPTIONS, PUT, PATCH, and DELETE on `/`
and nested paths. Unsupported methods retain router behavior on Axum,
Cloudflare, and Spin, and EdgeZero's assembly-error response on Fastly.

Successful probes use `Content-Type: text/plain`. Unavailable readiness and
ordinary startup failures use `Content-Type: text/plain; charset=utf-8`.
All these fixed responses use `Cache-Control: no-store`, include the compiled
`x-ts-version` when available, and omit `Set-Cookie`, `WWW-Authenticate`, and
`Retry-After`. Transport-generated headers can differ. Probes omit Fastly
runtime/environment and geo headers, including `x-ts-fastly-version`.

Probes have no configuration gate, CORS policy, or rate limiter. They bypass
Basic authentication, configured response headers, trace capture, EC processing,
integrations, and publisher forwarding. They do not consume caller credentials
or reflect request data. Startup failures disclose only the fixed unavailable
body and optional compiled version; detailed reports remain in server logs.
Errors after successful initialization retain their existing status mapping.

Readiness uses existing settings loading, secret resolution, target validation,
auction construction, and integration-registry construction. It does not poll
origins, bidders, or identity stores. On native Axum, optional Geo-KV can perform
a bounded uncached direct-peer lookup before pre-dispatch; the probe hook cannot
skip that earlier SDK work. Other application request-time services are bypassed. It
represents the selected instance's configuration snapshot, not the latest
external configuration, another instance, or guaranteed publisher success.

| Adapter    | Timing and boundary                                                                                                                                                                                                                                                                                                                                                                                |
| ---------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Fastly     | Liveness answers before settings and app construction. Readiness follows ordinary initialization, including required configuration-store access; failed initialization remains retryable.                                                                                                                                                                                                          |
| Axum       | App or failure-router construction completes before the listener binds; probes answer after that selection. Optional Geo-KV lookup can be awaited before pre-dispatch on an uncached direct peer. A failure before that selection, including provider preparation, config extraction limits, the hosting or Geo profile, ingress limits, or the bind, exits before listening, so no probe answers. |
| Cloudflare | Probes answer after Worker and SDK application dispatch begins; caught app initialization errors are covered.                                                                                                                                                                                                                                                                                      |
| Spin       | Probes answer after component and SDK application dispatch begins; caught app initialization errors are covered.                                                                                                                                                                                                                                                                                   |

No response is promised when a runtime cannot start, imports fail, a listener
cannot bind, execution traps or hangs, conversion fails before dispatch, or the
SDK fails outside caught application initialization. On Fastly, liveness runs
after EdgeZero installs its managed logger: when the logger fails to install,
EdgeZero answers every route with its JSON `500`, `/health` included (see the
[Fastly guide](/guide/fastly#when-the-logger-fails-to-install)). Spin's
`/.well-known/spin/health` is a separate platform endpoint.

Examples: `curl -fsS https://edge.example.com/health` and
`curl -fsS https://edge.example.com/ready`; use `curl -I` for HEAD.

**Migration:** Reserve GET/HEAD `/ready` on every adapter and GET/HEAD `/health`
on Cloudflare before upgrading publishers that own those paths. Move application
admission checks from `/health` to `/ready`: Axum liveness now remains green on
caught startup failure. Catch-all auth rules no longer challenge either probe.
Update monitors expecting startup `500` or other error-derived statuses to
expect `503`. Keep a separate publisher request in deployment verification.

### GET /\_ts/debug/ja4

**Contract:** All four adapters reserve this GET. Matching Basic auth rules
run before the flag check, including on Fastly, which previously bypassed
authentication and app startup. With `[debug].ja4_endpoint_enabled = false`
(the default), the route returns a local `404` with `This endpoint is turned off`
after authentication. Enable it only for debugging: it reveals the caller's
full JA4 when available.

The request needs no body. A successful response is `200 text/plain` with
`Cache-Control: no-store, private` and
`Vary: User-Agent, Sec-CH-UA-Mobile, Sec-CH-UA-Platform`. `[response_headers]`
entries cannot change its `Content-Type`, `Cache-Control` or `Vary`; other
entries still apply. The route has no dedicated CORS policy or rate limiter.
Example: `curl -i https://edge.example.com/_ts/debug/ja4`.

| Adapter    | `ja4`                | `h2_fp` | `cipher` and `tls_version` |
| ---------- | -------------------- | ------- | -------------------------- |
| Fastly     | Client TLS           | Runtime | Client TLS                 |
| Axum       | Trusted proxy header | —       | —                          |
| Cloudflare | —                    | —       | —                          |
| Spin       | —                    | —       | —                          |

The route prints `unavailable` for fields marked — and for missing or rejected
captures. Axum requires both `EDGEZERO__ADAPTER__JA4_HEADER` and
`EDGEZERO__ADAPTER__JA4_TRUSTED_PROXY_CIDRS`. Trusted Server does not opt
into EdgeZero's protected CloudFront JA4 source or Cloudflare direct ingress,
so Bot Management alone does not populate this route. The handler never
substitutes unverified TLS headers. All adapters also report `user-agent`
(default `none`) and the `ch-mobile` and `ch-platform` hints (default `not sent`).

### GET or HEAD `<proxy.asset_routes[].prefix>{path}`

**Contract:** Fastly-only and registered once for each
`[[proxy.asset_routes]]` entry. Auth: optional S3 SigV4 origin credentials,
which authenticate Trusted Server to the origin rather than the caller.
Request body: not applicable. The route maps the remainder of the path and the
configured query policy to the selected origin, preserves range and conditional
request semantics, and returns the origin status/body after stripping unsafe
response headers. Cache behavior follows the route's normalized cache policy;
credentialed or otherwise private responses are forced `private, no-store`.
A path that is [not canonical](./asset-routes.md#canonical-paths) gets a local
`404` with `Cache-Control: no-store, private` and no origin request. A
[service worker script request](./first-party-proxy.md#service-workers) gets a
local `403` under the same terms.
No dedicated CORS grant or rate limiter is installed. Example: if the prefix is
`/assets/`, request `curl -I https://edge.example.com/assets/logo.svg`.

### Publisher fallback: `/` and `/{*rest}`

**Contract:** `GET`, `POST`, `HEAD`, `OPTIONS`, `PUT`, `PATCH`, and `DELETE`
proxy to `[publisher].backend`. The request and response schemas are the
publisher origin's schemas. Trusted Server may rewrite eligible HTML, assemble
templates, inject configured integrations, apply EC finalization, and preserve
streaming where supported. The origin status is normally preserved; fetch or
processing failures use shared adapter errors. Cacheability is decided from
the origin response plus personalization, cookie, template, and rewrite
effects. CORS is therefore the sanitized publisher-origin policy, not a global
Trusted Server policy. There is no built-in endpoint rate limiter. Example:
`curl -i https://edge.example.com/article`.

Trusted Server owns the `/_ts/` namespace: a request for a `/_ts/` path that
no route handles is answered locally on every adapter and never reaches the
publisher origin. The rule applies to the percent-decoded path, so `/_ts`,
`/_ts/unknown`, `/%5Fts/unknown` and `/_ts%2Funknown` all get a local `404`
with the JSON body `{"error":"not found"}` and
`Cache-Control: no-store, private`. Publisher paths that only look similar,
such as `/_tsx`, `/_ts-foo` and `/articles/_ts/x`, still reach the origin.
Integration and asset routes configured under `/_ts/` are routes, so they keep
working.

The request body streams to the origin under a 16 MiB cap, and a larger upload
returns `413`. A `GET` or `HEAD` that carries body bytes returns `400`, and so
does a forward the origin request cannot carry, such as a target with a
fragment or a backslash, or a malformed `Connection` header.

When caught application initialization fails, every adapter returns the fixed
`503` response on both fallback shapes and all seven supported methods.
Liveness stays `200`; readiness returns `503`. See the
[operational response contract](#operational-probe-contract).

---

## TSJS Library Endpoint

### GET /static/tsjs=`<filename>`

Serves the TSJS (Trusted Server JavaScript) library.

**Path Pattern:** `/static/tsjs=<filename>?v=<hash>`

**Supported filenames:** `tsjs-unified.js` and `tsjs-unified.min.js` serve the
core plus enabled immediate modules. `tsjs-<integration>.js` and
`tsjs-<integration>.min.js` serve a known enabled deferred module, plus the
enabled standalone `gpt_diagnostics` module. An unknown, disabled, or
non-deferred module filename returns `404`.

**Query Parameters:**

| Parameter | Type   | Required | Description                                    |
| --------- | ------ | -------- | ---------------------------------------------- |
| `v`       | string | No       | Cache-busting hash (SHA256 of bundle contents) |

**Response:**

- **Content-Type:** `application/javascript; charset=utf-8`
- **Body:** TSJS bundle (IIFE format)
- **Headers:** ETag for caching

**Contract:** Auth: none. Request body: not applicable. A known eligible bundle
returns `200 application/javascript`; conditional requests can return `304`;
unknown/disabled filenames return `404`. When `v` exactly equals the generated
content hash, the response is public and immutable for one year. Other bundle
responses retain validator-based static caching without the immutable promise.
The route defines no CORS policy or rate limiter. Its module gate is the
compiled integration registry, not an arbitrary filename lookup.

**Example:**

```html
<script
  src="/static/tsjs=tsjs-unified.min.js?v=a1b2c3d4..."
  id="trustedserver-js"
></script>
```

**Module Selection:**
All integration modules are built at compile time. At runtime, the server concatenates only the modules whose integrations are enabled in `trusted-server.toml` (or env vars). No rebuild is required to change the module set.

---

## Integration Endpoints

Every row below records a compiled integration registration predicate.
An integration with no HTTP route can still contribute a browser module,
rewriter, injector, post-processor, request filter, or auction mediator.

| Integration          | Registration predicate                                           | HTTP routes                                       |
| -------------------- | ---------------------------------------------------------------- | ------------------------------------------------- |
| `adserver_mock`      | `auction.mediator=adserver_mock;enabled=true`                    | None                                              |
| `aps`                | `plan.has_profile(aps);rendering_mode=publisher_native`          | None                                              |
| `aps`                | `plan.has_profile(aps);rendering_mode=trusted_server`            | `GET /integrations/aps/renderer`                  |
| `creative`           | `always`                                                         | None                                              |
| `datadome`           | `enabled=true;enable_protection=false`                           | `GET /integrations/datadome/js/*`                 |
| `datadome`           | `enabled=true;enable_protection=false`                           | `GET /integrations/datadome/js/`                  |
| `datadome`           | `enabled=true;enable_protection=false`                           | `GET /integrations/datadome/tags.js`              |
| `datadome`           | `enabled=true;enable_protection=false`                           | `POST /integrations/datadome/js/*`                |
| `datadome`           | `enabled=true;enable_protection=false`                           | `POST /integrations/datadome/js/`                 |
| `datadome`           | `enabled=true;enable_protection=true`                            | `GET /integrations/datadome/js/*`                 |
| `datadome`           | `enabled=true;enable_protection=true`                            | `GET /integrations/datadome/js/`                  |
| `datadome`           | `enabled=true;enable_protection=true`                            | `GET /integrations/datadome/tags.js`              |
| `datadome`           | `enabled=true;enable_protection=true`                            | `POST /integrations/datadome/js/*`                |
| `datadome`           | `enabled=true;enable_protection=true`                            | `POST /integrations/datadome/js/`                 |
| `didomi`             | `enabled=true;prefix=proxy_path\|\|/integrations/didomi/consent` | `GET <prefix>/*`                                  |
| `didomi`             | `enabled=true;prefix=proxy_path\|\|/integrations/didomi/consent` | `POST <prefix>/*`                                 |
| `google_tag_manager` | `enabled=true`                                                   | `GET /integrations/google_tag_manager/collect`    |
| `google_tag_manager` | `enabled=true`                                                   | `GET /integrations/google_tag_manager/g/collect`  |
| `google_tag_manager` | `enabled=true`                                                   | `GET /integrations/google_tag_manager/gtag.js`    |
| `google_tag_manager` | `enabled=true`                                                   | `GET /integrations/google_tag_manager/gtag/js`    |
| `google_tag_manager` | `enabled=true`                                                   | `GET /integrations/google_tag_manager/gtm.js`     |
| `google_tag_manager` | `enabled=true`                                                   | `POST /integrations/google_tag_manager/collect`   |
| `google_tag_manager` | `enabled=true`                                                   | `POST /integrations/google_tag_manager/g/collect` |
| `gpt_diagnostics`    | `enabled=true`                                                   | None                                              |
| `js_asset_proxy`     | `enabled=true;asset.proxy=enabled`                               | `GET <asset.path>` per configured asset           |
| `gpt`                | `enabled=true`                                                   | `GET /integrations/gpt/pagead/*`                  |
| `gpt`                | `enabled=true`                                                   | `GET /integrations/gpt/script`                    |
| `gpt`                | `enabled=true`                                                   | `GET /integrations/gpt/tag/*`                     |
| `lockr`              | `enabled=true`                                                   | `GET /integrations/lockr/api/*`                   |
| `lockr`              | `enabled=true`                                                   | `GET /integrations/lockr/sdk`                     |
| `lockr`              | `enabled=true`                                                   | `POST /integrations/lockr/api/*`                  |
| `nextjs`             | `enabled=true`                                                   | None                                              |
| `osano`              | `enabled=true`                                                   | None                                              |
| `permutive`          | `enabled=true`                                                   | `GET /integrations/permutive/api/*`               |
| `permutive`          | `enabled=true`                                                   | `GET /integrations/permutive/cdn/*`               |
| `permutive`          | `enabled=true`                                                   | `GET /integrations/permutive/events/*`            |
| `permutive`          | `enabled=true`                                                   | `GET /integrations/permutive/sdk`                 |
| `permutive`          | `enabled=true`                                                   | `GET /integrations/permutive/secure-signal/*`     |
| `permutive`          | `enabled=true`                                                   | `GET /integrations/permutive/sync/*`              |
| `permutive`          | `enabled=true`                                                   | `POST /integrations/permutive/api/*`              |
| `permutive`          | `enabled=true`                                                   | `POST /integrations/permutive/events/*`           |
| `permutive`          | `enabled=true`                                                   | `POST /integrations/permutive/secure-signal/*`    |
| `permutive`          | `enabled=true`                                                   | `POST /integrations/permutive/sync/*`             |
| `prebid`             | `enabled=true;script_patterns=config-derived`                    | `GET /integrations/prebid/bundle.js`              |
| `prebid`             | `enabled=true;script_patterns=config-derived`                    | `GET <integrations.prebid.script_patterns[]>`     |
| `sourcepoint`        | `enabled=true`                                                   | `GET /integrations/sourcepoint/cdn/*`             |
| `sourcepoint`        | `enabled=true`                                                   | `HEAD /integrations/sourcepoint/cdn/*`            |
| `sourcepoint`        | `enabled=true`                                                   | `OPTIONS /integrations/sourcepoint/cdn/*`         |
| `sourcepoint`        | `enabled=true`                                                   | `POST /integrations/sourcepoint/cdn/*`            |
| `testlight`          | `enabled=true`                                                   | `POST /integrations/testlight/auction`            |

### Integration proxy contracts

All integration routes are registered only when the documented predicate is
true. A disabled integration registers no route, so its path continues through
normal routing and can reach the publisher fallback. Duplicate registrations
are startup errors. None of these routes has built-in caller authentication or
an in-process rate limiter; `[[handlers]]` and platform controls remain
available when a deployment needs either.

| Route family      | Request and success contract                                                                                                                                           | Errors, cache, and CORS                                                                                                                                                                                                                              | Example                                                                                                                                   |
| ----------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------- |
| APS renderer      | `GET /integrations/aps/renderer`; no body; `200 text/html` static opaque-frame renderer with CSP, `nosniff`, and `no-referrer`                                         | Present only for an enabled APS profile in `trusted_server` rendering mode; no dedicated cache/CORS headers                                                                                                                                          | Browser-internal iframe target; curl is not a meaningful auction test                                                                     |
| DataDome tag      | `GET /integrations/datadome/tags.js`; query forwarded; successful upstream `200` is rewritten and returned as JavaScript                                               | Non-200 upstream status is preserved; rewritten `200` uses `cache_ttl_seconds`; upstream `Access-Control-Allow-Origin` is copied when present                                                                                                        | `curl -i https://edge.example.com/integrations/datadome/tags.js`                                                                          |
| DataDome signals  | `GET` or `POST /integrations/datadome/js/` and `/js/*`; method, query, bounded POST body, and selected browser headers forwarded to `api_origin`                       | Upstream status/body/headers preserved; transport or size failures use shared integration errors; no added cache/CORS policy                                                                                                                         | Browser SDK traffic; manual payload is upstream-schema-specific                                                                           |
| Didomi consent    | `GET` or `POST` under the configured prefix (default `/integrations/didomi/consent/*`); path selects SDK or API origin; query and bounded POST body forwarded          | Upstream status/body preserved; SDK responses receive the integration's CORS headers; API responses retain selected upstream headers; no local cache policy                                                                                          | `curl -i https://edge.example.com/integrations/didomi/consent/loader.js`                                                                  |
| GTM/gtag scripts  | `GET` the generated `gtm.js`, `gtag.js`, or `gtag/js` paths; query forwarded or configured container ID supplied; successful script is rewritten                       | Non-success upstream status preserved; rewritten scripts use `cache_max_age`; oversized rewritten upstream bodies use shared integration errors                                                                                                      | `curl -i 'https://edge.example.com/integrations/google_tag_manager/gtm.js?id=GTM-XXXX'`                                                   |
| Google collect    | `GET` or `POST` the generated `collect` or `g/collect` paths; query, selected headers, and bounded body proxy to the configured Google origin                          | Malformed `Content-Length` returns `400`; body over `max_beacon_body_size` returns `413`; body unread at 30 s returns `408`; EdgeZero's body framing error returns `400`; any other failed read returns `502`; upstream response otherwise preserved | Browser beacon; body schema belongs to Google Analytics                                                                                   |
| JS asset proxy    | `GET` each configured `[[integrations.js_asset_proxy.assets]]` path whose `proxy = "enabled"`; the exact `origin_url` is fetched and served first-party                | Upstream failures use shared integration errors; successful responses honor the per-asset or integration `cache_ttl_seconds`; `blocked` assets register no route and strip matching tags                                                             | Path is operator-configured, for example `curl -i https://edge.example.com/js/vendor-tag.js`                                              |
| GPT               | `GET` `/script`, `/pagead/*`, or `/tag/*`; path/query proxy to the configured GPT origins and script content can be rewritten                                          | Upstream status is preserved; successful scripts/assets apply integration cache rules; selected upstream CORS is preserved                                                                                                                           | `curl -i https://edge.example.com/integrations/gpt/script`                                                                                |
| Lockr SDK         | `GET /integrations/lockr/sdk`; no body; fetches and returns the configured SDK as JavaScript                                                                           | Successful SDK uses `cache_ttl_seconds`; upstream/transport failures follow integration mapping; no added CORS policy                                                                                                                                | `curl -i https://edge.example.com/integrations/lockr/sdk`                                                                                 |
| Lockr API         | `GET` or `POST /integrations/lockr/api/*`; path, query, selected headers, and bounded body proxy to `api_endpoint`; publisher credentials are stripped                 | Upstream status/body preserved; no local cache/CORS policy                                                                                                                                                                                           | Payload is Lockr-specific; use the SDK for normal calls                                                                                   |
| Permutive SDK     | `GET /integrations/permutive/sdk`; no body; fetches `{organization_id}.edge.permutive.app/{workspace_id}-web.js`                                                       | Successful SDK is JavaScript cached for `cache_ttl_seconds`; transport failures follow integration mapping                                                                                                                                           | `curl -i https://edge.example.com/integrations/permutive/sdk`                                                                             |
| Permutive proxies | Generated `GET`/`POST` API, secure-signal, events, and sync routes plus `GET` CDN; suffix, query, selected headers, and bounded body proxy to the corresponding origin | Upstream status/body preserved; no added cache/CORS policy                                                                                                                                                                                           | `curl -i https://edge.example.com/integrations/permutive/api/settings`                                                                    |
| Prebid bundle     | `GET /integrations/prebid/bundle.js`; no request body; proxies the configured external bundle                                                                          | Requires `external_bundle_url` and its host in `proxy.allowed_domains`; `v` must satisfy the configured cache mode; response strips unsafe headers and applies the bundle cache contract                                                             | `curl -i 'https://edge.example.com/integrations/prebid/bundle.js?v=<configured-sha256>'`                                                  |
| Prebid blockers   | `GET` each exact configured `script_patterns` path; returns `200` empty JavaScript to suppress the publisher bundle                                                    | No upstream call; empty list registers none; dedicated CORS is not applicable                                                                                                                                                                        | `curl -i https://edge.example.com/prebid.js`                                                                                              |
| Sourcepoint CDN   | `GET`, `HEAD`, `OPTIONS`, or `POST /integrations/sourcepoint/cdn/*`; suffix/query and a bounded body proxy to `cdn_origin`; selected consent cookies can round-trip    | Upstream status preserved; cookie-bearing responses are private; eligible static responses use `cache_ttl_seconds`; redirect locations and eligible JS/HTML content are rewritten first-party                                                        | `curl -i https://edge.example.com/integrations/sourcepoint/cdn/unified/wrapperMessagingWithoutDetection.js`                               |
| Testlight auction | `POST /integrations/testlight/auction`; bounded OpenRTB JSON is sent to the configured endpoint with `user.id` from an accepted `ts-ec` cookie                         | Malformed/oversized input and transport errors use shared mappings; upstream status/body preserved; no added cache/CORS policy and no EC response header                                                                                             | `curl https://edge.example.com/integrations/testlight/auction -H Content-Type:application/json -b ts-ec=sample -d '{"imp":[{"id":"1"}]}'` |

`adserver_mock`, `creative`, `gpt_diagnostics`, `nextjs`, and `osano` have no
HTTP endpoint. Their request schema, statuses, cache/CORS contract, rate limit,
and curl example are therefore not applicable; their browser, mediator,
rewriter, or diagnostic behavior is documented in the integration guides.

### Prebid Integration

#### POST /auction

See [First-Party Endpoints](#post-auction) above.

#### GET /integrations/prebid/bundle.js

Proxies the configured external Prebid bundle through the first-party domain.
The optional `v` query value is the configured SHA-256 cache key.

#### GET `<script_patterns>` (Optional)

Each configured Prebid script pattern registers an endpoint that returns empty
JavaScript, preventing the publisher's original Prebid bundle from loading.
The defaults include `/prebid.js`, `/prebid.min.js`, `/prebidjs.js`, and
`/prebidjs.min.js`; set `script_patterns = []` to disable interception.

---

### Permutive Integration

#### GET /integrations/permutive/sdk

Serves Permutive SDK from first-party domain.

**Response:**

- **Content-Type:** `application/javascript; charset=utf-8`
- **Body:** Permutive SDK fetched from `{organization_id}.edge.permutive.app/{workspace_id}-web.js`
- **Cache:** 1 hour (configurable via `cache_ttl_seconds`)

#### GET/POST /integrations/permutive/api/\*

Proxies to `api.permutive.com`.

**Example:**

```bash
curl https://edge.example.com/integrations/permutive/api/settings
# → Proxies to https://api.permutive.com/settings
```

#### GET/POST /integrations/permutive/secure-signal/\*

Proxies to `secure-signals.permutive.app`.

#### GET/POST /integrations/permutive/events/\*

Proxies to `events.permutive.app` for event tracking.

#### GET/POST /integrations/permutive/sync/\*

Proxies to `sync.permutive.com` for ID synchronization.

#### GET /integrations/permutive/cdn/\*

Proxies to `cdn.permutive.com` for static assets.

---

### Testlight Integration

#### POST /integrations/testlight/auction

Development auction proxy. When enabled, it requires an accepted `ts-ec`
cookie and uses the cookie value as upstream `user.id`. Testlight applies
this rewrite independently of `[ec].send_to_bidders`, request consent and
EC record checks.

**Request Body:**

```json
{
  "user": {
    "id": null
  },
  "imp": [{ "id": "slot-1" }]
}
```

**Response:**
Returns the configured endpoint's upstream status and response body. JSON
objects are reserialized and returned as `application/json`. Other response
bodies pass through without a content-type override.

**Response Headers:**

No EC ID response header is emitted. EC identity is maintained with the `ts-ec` cookie.

---

## Authentication and policy boundaries

### Basic Authentication

Endpoints under protected paths require HTTP Basic Authentication:

**Configuration:**

```toml
[[handlers]]
path = "^/_ts/admin"
username = "admin"
password = "admin_password"
```

`password` is a key in the Trusted Server secret store. Provision the actual
Basic Authentication password under `admin_password`.

**Usage:**

```bash
# TRUSTED_SERVER_ADMIN_PASSWORD holds the resolved admin password
ts keys rotate --service https://edge.example.com
```

**Protected Endpoints:**

- `/_ts/admin/keys/rotate`
- `/_ts/admin/keys/deactivate`
- `/_ts/admin/ec`
- `/_ts/admin/ec/{id}`
- `/_ts/admin/eids`
- Any paths matching configured `handlers` patterns

The EC partner APIs use their own Bearer-token contract. Signed first-party
proxy routes use `tstoken` instead of HTTP authentication. All other built-in
routes are unauthenticated unless the operator deliberately wraps them with a
handler.

### Rate limiting

`/_ts/api/v1/batch-sync` is the only endpoint in this reference with a
built-in request-rate limiter. Its limit is per partner and configured with
`ec.partners[].batch_rate_limit`, and only Fastly enforces it: on Axum batch
sync runs with no built-in limit and never answers `429`. Other limits must be implemented with the
deployment platform or an upstream service; this project does not prescribe
universal numeric limits.

### CORS

CORS is endpoint-specific. `/_ts/api/v1/identify` implements a closed,
publisher-domain policy and an explicit `OPTIONS` handler. Page-bids explicitly
denies preflight. Several integration proxies preserve or synthesize only the
headers described in their contract. `response_headers` is standard response
finalization, not a substitute for registering and validating an `OPTIONS`
route; do not infer cross-origin support from a configured header alone.

### Errors

Error representation is also endpoint-specific. Consult the contract above
and [Error Reference](./error-reference.md). Do not write a client that assumes
every failure is JSON or that every upstream failure has the same status.

---

## Next Steps

- Explore [Integrations Overview](./integrations-overview.md)
- Learn about [Configuration](./configuration.md)
- Review [Error Reference](./error-reference.md)
- Understand [Configuration Reference](./configuration.md)
