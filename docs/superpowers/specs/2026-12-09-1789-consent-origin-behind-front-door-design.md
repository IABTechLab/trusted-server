# Same-origin consent updates behind a fronting service (#1789)

Base: `a3a48f909`. Its tree is identical to the deployed source `9553e828d`
(`v1.0.0`), so every code reference below describes the deployed behavior.

## Summary

A same-origin `POST /_ts/consent` withdrawal on Fastly received an empty
`403`. The code shows only one predicate that both produces an empty `403`
and runs before the body is read: the same-origin guard. A production probe
with no side effects confirmed the cause. For requests arriving through the
public page host, Trusted Server resolves its own dedicated hostname over
HTTPS as the request origin. The browser's page origin never matches it.

The fix keeps the guard and its trust rules. The correction is operational.
The fronting service sends the public origin through the existing
authenticated `[trusted_forwarder]` contract, and Trusted Server enables that
section. The code change is a diagnostic log line that names the resolved
scheme and authority on rejection, plus route-level tests and Fastly
front-door documentation.

## Confirmed behavior

### From the code

- `prepare_consent_update` checks the method, then `same_origin`, then reads
  the body (`crates/trusted-server-core/src/ec/consent_update.rs:121`). A
  rejected origin returns an empty `403` with `no-store, private` and no
  `Set-Cookie`. The body never matters, so a null snapshot and a real opt-out
  get the same answer.
- The Fastly named-route dispatch runs that guard before EC setup and before
  integration request filters (`crates/trusted-server-adapter-fastly/src/app.rs:649`).
- `same_origin` compares the browser `Origin` with the scheme and authority
  from `RequestInfo::from_request`
  (`crates/trusted-server-core/src/http_util.rs:332`). Its precedence is:
  1. the authenticated `[trusted_forwarder]` origin, captured on Fastly
     before header sanitation (`crates/trusted-server-adapter-fastly/src/compat.rs:51`);
  2. the EdgeZero runtime ingress origin, which on Fastly is the client
     request URL scheme plus a single `Host` that must match the URL
     authority;
  3. an adapter runtime origin, then the `Host` header or URI authority, with
     TLS facts for the scheme.
- Raw `Forwarded`, `X-Forwarded-Host` and `X-Forwarded-Proto` are stripped
  before routing and never set the origin.
- The forwarder accepts an authority only when its hostname equals
  `publisher.domain` or is a subdomain of it, and only with exactly one value
  for each field plus one matching credential.
- `POST /_ts/api/v1/ec` uses the same `same_origin` helper
  (`crates/trusted-server-core/src/ec/app/route.rs:288`). Trace actions use a
  separate check and are not affected.
- Existing Fastly router tests send `/_ts/consent` with an origin taken from
  the `Host` header and TLS facts. They cover method rejection, a foreign
  origin and store availability. None covers a runtime ingress origin that
  differs from the page, the forwarder, or the expiry and tombstone of a
  withdrawal. Fastly identity conformance injects an adapter runtime origin
  and bypasses runtime URI capture.
- The Viceroy trace-boundary test accepts a browser `Origin` equal to the
  runtime origin through the real capture path. Direct traffic whose `Host`
  is the page host passes this kind of check.

### From the deployment (private evidence, summarized neutrally)

- The browser loaded the public page host directly. A tester cookie on that
  host selected Trusted Server. No dev proxy, host override or browser proxy
  was involved.
- The active Compute service's domain list holds a dedicated Trusted Server
  hostname and its `edgecompute.app` alias. It does not hold the page host.
  Both public names resolve to Fastly addresses.
- The active linked config store sets `publisher.domain` to exactly the page
  host. `publisher.public_origin` is unset. `[trusted_forwarder]` is absent.
- Safari recorded two `POST /_ts/consent` requests, each with
  `Origin: https://<page host>`, `Sec-Fetch-Site: same-origin` and the edge
  cookie. The first carried a null GPP snapshot, the second a ready US
  National opt-out in section 7. Both got an empty `403` with no
  `Set-Cookie`. Both carried `X-TS-Version: v1.0.0` and the deployed Fastly
  service version header.
- The retained header digest omitted `Cache-Control`. This spec makes no
  claim about it.

### From the origin probe (production, no side effects)

The probe uses the guard's ordering. `prepare_consent_update` checks the
origin before it reads the body. With body `{}`, a rejected origin returns
`403`. An accepted origin returns `400`, because `{}` is not a valid
snapshot. Both answers come back before any EC, KV or cookie work. The
existing core tests already cover both branches.

The probe ran in Chrome with the tester cookie and no edge cookie, against
the deployed `v1.0.0` service. Every response below carried `X-TS-Version:
v1.0.0` and the deployed Fastly version header.

| Probe | Page that sent it             | Request target           | Status |
| ----- | ----------------------------- | ------------------------ | ------ |
| A     | page host                     | page host                | `403`  |
| B     | dedicated Trusted Server host | page host                | `400`  |
| C     | dedicated Trusted Server host | dedicated host, directly | `400`  |

Probe B's `400` response had `Content-Length: 0` and `Cache-Control:
no-store, private`. Its request carried `Origin: https://<dedicated host>`.
The browser was on the page host's route, so the request passed through the
fronting service.

The resolved request origin for traffic on the public route is therefore
exactly `https://<dedicated host>`. The scheme is `https`. Safari's two
`403`s match probe A.

The probe also showed a Basic Auth challenge on the public route before
probe B completed. Saved credentials satisfied it. Whether the fronting
service or a Trusted Server `[[handlers]]` entry issued it was not captured.

## Cause (confirmed by the origin probe)

```mermaid
flowchart TB
  B["Browser on https://www.publisher.example<br/>POST /_ts/consent, Origin = page origin"] --> FD["Fastly service that owns the page host"]
  FD -->|"Host overridden to a Compute domain"| C["Trusted Server Compute service"]
  C --> RI["RequestInfo: no forwarder configured,<br/>runtime ingress origin = Compute domain"]
  RI --> CMP{"Origin == https://edge.publisher.example?"}
  CMP -->|no| F["Empty 403, no Set-Cookie"]
```

Fastly selects a service by the `Host` header. The page host resolves to
Fastly but is not a domain on the Compute service, so a different Fastly
service owns it and forwards Trusted Server traffic. Fastly's
[service chaining guide](https://www.fastly.com/documentation/guides/getting-started/services/service-chaining/)
requires the first service to override `Host`. Without the override, the
first service handles the request again. Compute therefore receives one of
its own domains as `Host`, never the page host. With no forwarder configured,
`RequestInfo` returns that Compute domain, and the guard rejects the page
origin.

The origin probe confirmed this chain. Its `400` for the dedicated host's
origin can only happen when the resolved origin equals that origin exactly.

## Unresolved evidence

- The fronting service's exact configuration, including whether it already
  sends any `X-Forwarded-*` headers. The probe shows its effect, not its
  settings.
- Whether a successful withdrawal would also persist the tombstone. A later
  document request carried no edge cookie, but nothing linked its removal to
  a specific response.
- The source of the Basic Auth challenge on the public route.

The local fixtures and the rollout checks close the second item. Reading the
fronting service's configuration closes the first and third.

## Out of scope

- The Sourcepoint readiness delay. The bridge holds the previous cookie while
  GPP is not ready, so the browser sends nothing during that window. That
  changes when the POST happens, not how the server judges its origin.
- Null-snapshot handling. `prepare_consent_update` already accepts a null
  snapshot and never treats it as an opt-out or grant. The null snapshot's
  `403` came from the same guard, before its body was read.

Neither has a direct dependency on the origin check. This change leaves both
alone.

The Basic Auth challenge is also out of scope. If a Trusted Server
`[[handlers]]` entry covers `/_ts/consent`, readers without credentials would
get `401` there once the tester gate is removed. That needs its own check
before general rollout.

## Options evaluated

### Preserve the page host to Compute

Not available. Fastly needs a `Host` override to chain services, and the
fronting service already serves the page host. Moving the page host onto the
Compute service would send all page traffic through Compute. That is a site
cutover, not a fix for this endpoint.

### Configure the authenticated forwarder (chosen)

The fronting service sends the page's authority and scheme in
`X-Forwarded-Host` and `X-Forwarded-Proto`, plus a shared credential.
Trusted Server enables `[trusted_forwarder]`. The deployed `v1.0.0` binary
already supports this section, and `publisher.domain` already equals the
page host, so the publisher-domain bound accepts it. No code change is
needed for the correction itself.

### Code changes rejected

- **Match `Origin` against `publisher.domain`.** This would accept an origin
  that the request did not arrive on, which is the cross-origin case the
  guard exists to stop. The guard should keep comparing against the
  request's trusted origin.
- **Trust raw `X-Forwarded-Host`.** Any client can send it.
- **Use `publisher.public_origin`.** It names the browser-facing Trusted
  Server origin for creative URLs, which can differ from the page origin. It
  is unset here.
- **Remove or relax the guard on Fastly.** It would split the cross-origin
  contract by adapter.

## Chosen fix boundary

- Operational: fronting-service stamping plus `[trusted_forwarder]` in the
  Trusted Server config, both owned by the deployment.
- Code: one diagnostic log line on same-origin rejection. A source tag on
  origin resolution feeds it, with no change to `RequestInfo` precedence or
  to which origins pass. The origin probe already confirmed this incident,
  so the operational fix does not wait for this build. The log line makes
  the next misconfiguration visible, such as a duplicated forwarded header
  or a wrong credential, which the probe can't explain. A forwarder outcome
  tag, recorded when the forwarding decision is captured, names why the
  forwarder declined.
- Tests: Fastly router tests and a Viceroy scenario for the
  fronted-transport shape, with and without the forwarder.
- Docs: a Fastly front-door section for public-origin forwarding, and a
  corrected example-config comment that currently calls the forwarder a
  development-proxy feature.

## Front-door contract

The fronting service must do the following:

1. On the first visit (`fastly.ff.visits_this_service == 0` and
   `req.restarts == 0`), remove
   client-supplied copies of its private carrier headers and the forwarder
   credential. Then remember the reader's `Host` and scheme
   (`fastly_info.edge.is_tls`). A shield sees the edge as its client, so only
   the first visit describes the reader. A restart re-enters `vcl_recv` with
   any `Host` rewrite other VCL made, so it keeps the remembered values.
2. In `vcl_miss` and `vcl_pass`, only when `req.backend.is_shield` is false
   and the backend is the Trusted Server Compute backend, set
   `bereq.http.X-Forwarded-Host`, `bereq.http.X-Forwarded-Proto` and the
   credential from a write-only edge dictionary. On every final hop, remove
   the private carrier headers.
3. Send exactly one value for each field. Fastly VCL services add or append
   `X-Forwarded-Host` for TLS requests at the edge and at a TLS shield, so a
   value set in `vcl_recv` arrives as a list. Trusted Server then ignores the
   forwarding and falls back to the transport origin. Setting `bereq` on the
   final hop replaces the list, as Fastly's `X-Forwarded-Host` reference
   recommends.

Tying the stamp to the backend rather than the hostname keeps the credential
off other backends when the same hostname routes some paths or readers
elsewhere.

The credential header name must differ from the `[trusted_client_ip]` header
names. Settings validation rejects a collision at startup.

## Effects of enabling the forwarder

Once a request authenticates, every `RequestInfo` consumer sees the page
origin instead of the Compute domain:

- publisher HTML and Flight rewriting (`publisher.rs`, request host and
  scheme);
- page-bids and navigation auction request origin;
- the `/first-party/sign` response scheme;
- DataDome reported host and protocol;
- trace-action origin checks;
- the two same-origin consent routes.

EC cookies use `publisher.domain` and do not change. Creative URLs already
use `https://{publisher.domain}` through `effective_public_origin`. The
rollout compares a tester navigation before and after the change and checks
that the fronting service routes every Trusted Server path the page now
references on the page host.

## Diagnostic design

Add a crate-private source tag to origin resolution in `http_util.rs`:

```rust
#[derive(Clone, Copy, Debug, Eq, PartialEq, derive_more::Display)]
pub(crate) enum RequestOriginSource {
    #[display("forwarder")]
    AuthenticatedForwarder,
    #[display("ingress")]
    Ingress,
    #[display("runtime")]
    AdapterRuntime,
    #[display("host")]
    HostOrUri,
}
```

`RequestInfo::from_request_with_source` returns `(RequestInfo,
RequestOriginSource)`. `from_request` delegates to it, so the logic that
selects an origin stays in one place.

`same_origin` keeps its signature and return value. On rejection it emits one
line:

```text
same-origin check rejects request path=/_ts/consent reason=authority_mismatch source=ingress expected=https://edge.publisher.example scheme_match=true authority_match=false forwarder=no_credential
```

- `target`: `trusted_server::same_origin`; level `info`, which the Fastly
  build emits.
- `reason`: `missing_origin`, `invalid_origin`, `non_origin_url`,
  `unresolved_request_origin`, `scheme_mismatch` or `authority_mismatch`.
  When both differ, the reason is `scheme_mismatch` and the two booleans
  carry the detail.
- `forwarder`: why `[trusted_forwarder]` accepted or declined the
  forwarding, as recorded by `ForwarderPreparation::capture`: `accepted`,
  `no_credential`, `bad_credential`, `missing_field`, `repeated_field`,
  `invalid_field` or `outside_publisher_domain`, and `-` without the
  section. Every failure otherwise logs the same `source=ingress` line as a
  front door that sends nothing.
- `expected` comes from validated server-side sources only. The line never
  includes the received `Origin`, unauthenticated forwarded values, cookies,
  body, forwarder
  credential or client IP.
- `path` comes from the matched fixed route, either `/_ts/consent` or
  `/_ts/api/v1/ec`.

A cross-site caller can make the service log one line per rejected POST.
This spec adds no rate limit, because nothing shows that volume is a
problem.

## Fixtures

All values are synthetic: `www.publisher.example` for the page,
`edge.publisher.example` for the Compute domain,
`fictional-forwarder-secret-0123456789` for the credential, and synthetic EC
IDs and GPP strings.

### Fastly router fixture (in process)

Add tests to `crates/trusted-server-adapter-fastly/src/app.rs`. They follow
`proxy_policy_named_route_preserves_withdrawal_and_terminal_privacy`: they
seed a live row, call `router.oneshot`, then call `crate::finalize_response`.
Each request carries a `RequestIngress` with an `OriginSource::RuntimeUri`
origin, the same shape EdgeZero's Fastly capture builds. Each test sends a
held synthetic `ts-ec` and the synthetic US opt-out snapshot that
`consent_update.rs` tests already use (`DBABRg~BVVVVVVVVWA.AA`, section 9),
from a US privacy-state geo. Settings use `publisher.domain =
"www.publisher.example"`.

| Case                        | Ingress origin                   | `Origin`                         | Forwarder              | Expected |
| --------------------------- | -------------------------------- | -------------------------------- | ---------------------- | -------- |
| Direct control              | `https://www.publisher.example`  | page                             | none                   | `204`    |
| Fronted, no forwarder       | `https://edge.publisher.example` | page                             | none                   | `403`    |
| Fronted, forwarder          | `https://edge.publisher.example` | page                             | valid                  | `204`    |
| Raw forwarded headers       | `https://edge.publisher.example` | page                             | headers, no credential | `403`    |
| Cross origin                | `https://edge.publisher.example` | `https://cross-site.example`     | valid                  | `403`    |
| Transport origin, forwarder | `https://edge.publisher.example` | `https://edge.publisher.example` | valid                  | `403`    |

The forwarder cases build the decision with `compat::capture_fastly_forwarder`
on a native `fastly::Request`, then run `sanitize_fastly_forwarded_headers`,
then insert the frozen `ForwarderPreparation`. That runs the real Fastly
capture order.

Each `204` case checks expiry and persistence as separate assertions:

- Expiry: the response carries `Set-Cookie: ts-ec=...; Max-Age=0`.
- Persistence: the graph row exists with `consent.ok == false`.

Each `403` case asserts an empty body, no `Set-Cookie` and an unchanged
live row.

### Viceroy fixture (real Fastly ingress capture)

Viceroy serves `http://127.0.0.1:<port>`. The integration config already sets
`publisher.domain = "localhost"`. `127.0.0.1` plays the Compute domain and
`localhost:<port>` plays the page origin, so no `Host` override is needed.
The EC lifecycle run enables `[trusted_forwarder]` through a per-run config
transform that also stores its synthetic secret. The shared integration
config, which the Axum, Cloudflare and Spin runtimes also load, stays
unchanged. The Viceroy template gains two seeded live rows.

| Case                        | `Origin`                    | Forwarder headers | Expected                 |
| --------------------------- | --------------------------- | ----------------- | ------------------------ |
| Direct control              | `http://127.0.0.1:<port>`   | none              | `204`, expiry, tombstone |
| Fronted, no forwarder       | `http://localhost:<port>`   | none              | `403`, no `Set-Cookie`   |
| Fronted, forwarder          | `http://localhost:<port>`   | valid             | `204`, expiry, tombstone |
| Raw forwarded headers       | `http://localhost:<port>`   | no credential     | `403`                    |
| Cross origin                | `http://cross-site.example` | valid             | `403`                    |
| Transport origin, forwarder | `http://127.0.0.1:<port>`   | valid             | `403`                    |

Persistence is read back through the authenticated `/_ts/admin/ec/{id}`
route.

### Core unit fixture

`consent_update.rs` tests cover each rejection reason and source, and check
that the formatted line omits the received `Origin`. `http_util.rs` tests
cover each source branch and confirm the existing precedence tests pass
unchanged.

## Validation

```bash
cargo test -p trusted-server-core --lib consent_update
cargo test -p trusted-server-core --lib http_util
cargo test -p trusted-server-core --lib forwarder
cargo test -p trusted-server-core --lib ec::app
cargo test -p trusted-server-adapter-fastly --target wasm32-wasip1 consent_update
cargo test-axum
cargo test-cloudflare consent_update
cargo test-spin consent_update
./scripts/integration-tests.sh test_ec_lifecycle_fastly
cargo clippy-fastly
cargo clippy-axum
cargo fmt --all -- --check
cd docs && npm run format
```

### Origin probe procedure

The probe needs no deploy and changes no state. Run it in a browser with the
tester cookie and without an edge cookie. Use the DevTools console. Send
`POST /_ts/consent` with body `{}` from a page on each origin, and read the
status and `X-TS-Version` in the Network panel. Cross-origin responses are
hidden from scripts by CORS. A `400` means the sending page's origin equals
the resolved origin. A `403` means it does not. A response without
`X-TS-Version` is inconclusive. Another service may have answered, the
fronting service may remove the header, or the build may not know its
version.

### Deployment verification (requires approval)

1. Add the forwarder secret to the secret store, then push the config with
   `[trusted_forwarder]`. Without stamped headers this changes nothing.
   Rerun the origin probe: the results should still match the baseline.
2. Enable the fronting-service stamping.
3. Rerun the origin probe. Probe A should now return `400`, and probe B
   `403`, because the resolved origin is now the page origin.
4. Repeat a real withdrawal from the page host. Expect `204` with a `ts-ec`
   expiry. Then check persistence on its own with `ts ec show` against the
   admin route, and keep the EC ID in private notes only.
5. If the diagnostic build is deployed, a cross-origin POST logs
   `source=forwarder`.

### Rollback

Remove the fronting-service stamping first, then the config section. The
binary keeps the diagnostic, which is inert until a rejection.

## Review log

- Round 1, independent read-only correctness review of the implementation
  against this spec. It confirmed unchanged `RequestInfo` precedence,
  identical accepted origins, a log line free of received values, and
  separate expiry and tombstone assertions. It found four issues:
  - Blocking: the first front-door example set `X-Forwarded-Host` in
    `vcl_recv`, which Fastly's own TLS append turns into a list that Trusted
    Server rejects. The guide now remembers the reader's values on the first
    visit and writes `bereq` on the final hop in `vcl_miss` and `vcl_pass`.
  - Should-fix: stamping by hostname could send the credential to another
    backend serving the same host. The stamp is now tied to the Trusted
    Server backend.
  - Should-fix: no authenticated negative used the transport origin. Both
    test layers now require `403` for it.
  - Nit: a missing `X-TS-Version` is inconclusive, not proof that another
    service answered. The guide and the probe procedure now say so.
- Round 2, same reviewer: no findings on the four fixes. It noted that
  Fastly's documentation does not say how `req.backend.is_origin` treats a
  chained Fastly service. The example now uses `!req.backend.is_shield`,
  which states the intended shield exclusion directly. No live VCL was run.
- Round 3, four independent read-only reviewers (correctness, architecture,
  code smells, style) on the draft pull request. Accepted and fixed:
  - Correctness: a restart re-enters `vcl_recv` with any `Host` rewrite, so
    the capture could record a rewritten host. The capture now also requires
    `req.restarts == 0`; the backend check still runs on every pass.
  - Architecture: the guide now asks operators to confirm that pages load
    and their Trusted Server paths still reach Trusted Server, because
    rewritten URLs switch to the page host.
  - Style: the log line uses a present-tense verb
    (`same-origin check rejects request`). The error reference describes
    every rejection reason and the default-port rule. New fallible helpers
    document their errors. The plan links to the shipped recipe.
  - Code smells: the integration fixtures share one envelope rebuild and one
    Viceroy blob rewrite. `post_json` delegates to `post_json_with_headers`.
    The `RequestInfo` precedence test asserts the source, and the second
    test keeps only the Host and URI fallback.
  - Declined: reusing the new fixture helpers in an existing, unrelated
    Fastly test. That refactor is outside this change.
- Round 4, pull request review. Accepted and fixed:
  - A missing, wrong or repeated credential, a missing, repeated or
    malformed field, and a host outside `publisher.domain` all logged the
    same `source=ingress` line as a front door that sends nothing. The
    forwarding decision now records a `forwarder` outcome tag, and the
    rejection line logs it.
  - A host-only authority comparison passed every test. A non-default port
    case now pins the port half.
  - An independent review of that fix: the Fastly native capture now hands
    header values to `capture` unchanged, so an unreadable credential or
    field gets the same outcome as on other adapters. Tests pin that the
    credential is checked before the forwarded fields, the empty and
    non-UTF-8 inputs, and every outcome's log tag.
