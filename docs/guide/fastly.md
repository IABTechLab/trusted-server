# Fastly Setup

This guide covers setting up your Fastly account and Compute service for Trusted Server.

## Support status

See the [adapter-support matrix](./api-reference#adapter-and-startup-support)
for release status, provider fan-out, and request handling, and the
[operational response contract](./api-reference#operational-probe-contract)
for liveness, readiness, and startup-failure responses.

A healthy
response does not prove that configuration loaded: Fastly serves GET/HEAD
`/health` before it constructs the application. GET/HEAD `/ready` follows the
ordinary initialization path, including required configuration-store access.
If EdgeZero's managed logger fails to install, EdgeZero answers every route
with its JSON `500`, `/health` and `/ready` included (see
[When the logger fails to install](#when-the-logger-fails-to-install)). See the
[operational response contract](./api-reference#operational-probe-contract).

## Create a Fastly Account

1. Go to [manage.fastly.com](https://manage.fastly.com) and create an account if you don't have one

## Create an API Token

1. Log in to the Fastly control panel
2. Go to **Account > API tokens > Personal tokens**
3. Click **Create token**
4. Configure the token:
   - Name the token (e.g., "Trusted Server Deploy")
   - Choose **User Token**
   - Choose **Global API Access**
   - Choose what makes sense for your organization in terms of Service Access
5. Click **Create Token**
6. Copy the key to a secure location - you will not be able to see it again

## Create a Compute Service

1. Click **Compute** in the navigation
2. Click **Create Service**
3. Click **Create Empty Service** (below the main options)
4. Configure the service:
   - Add your domain of the website you'll be testing or using
   - Click **Update**

## Origins

Trusted Server needs no static origins on the Compute service. For every
upstream it calls, such as the publisher origin, an auction provider, or an
integration, EdgeZero registers a dynamic backend at request time from the
request URL. Each backend is named `ez_b31v2_` followed by a hash of its
configuration, so dashboards that group by backend name see those names. TLS
to an HTTPS upstream is always verified.

## Configure Fastly CLI Profile

After installing the Fastly CLI, create a profile with your API token:

```bash
fastly profile create
```

Follow the interactive prompts to paste your API token.

## Domain Configuration

::: tip
With a dev account, Fastly gives you a test domain by default (e.g., `xxx.edgecompute.app`). You can use this for testing before configuring your own domain.
:::

### Using Your Own Domain

When you're ready to use your own domain:

1. In the Fastly control panel, add your domain to the service
2. Create a CNAME record at your DNS provider pointing to your Fastly domain
3. Fastly provides 2 free TLS certificates (non-wildcard) per account

### TLS Requirements

- Fastly Compute **only accepts client traffic via TLS** (HTTPS)
- Origins and backends can be non-TLS if needed

## CDN-fronted Client IP

When another CDN or Fastly service fronts Trusted Server, the Fastly Compute
client address identifies the immediate edge node rather than the original
reader. Geolocation, EC identity derivation, and consent jurisdiction all read
that single value, so all three describe the fronting POP instead of the reader.
Nothing errors: pages render and ads serve while the derived values are wrong.

Trusted Server can instead consume a reader-IP header, but only when the same
request carries a shared secret that only the front door knows. Trusting the
header on its own would be worse than the problem it solves, because any caller
could then choose the address used for geolocation, EC identity derivation, and
bot protection.

This is opt-in. With no `[trusted_client_ip]` section, Trusted Server keeps
using the immediate peer address.

### Choose dedicated header names

Prefer header names that nothing else in the fronting service uses:

```toml
[trusted_client_ip]
ip_header = "x-ts-client-ip"
auth_header = "x-ts-client-ip-auth"
shared_secret = "trusted_client_ip_shared_secret"
```

`ip_header` may also be
[`fastly-client-ip`](https://www.fastly.com/documentation/reference/http/http-headers/Fastly-Client-IP/),
which suits a VCL service dedicated to Trusted Server. On a service that also
carries other traffic, a dedicated `x-` name is safer: the front-door VCL then
never modifies `Fastly-Client-IP`, so security rules, rate limiters, logging
formats, and vendor snippets that read it keep working unchanged.

Both names are validated at startup. `ip_header` must be `fastly-client-ip` or
begin with `x-`, `auth_header` must begin with `x-`, the two must differ, and
neither may reuse a Trusted Server internal header name such as
`x-forwarded-for` or `x-ts-ec`. Use lowercase in the TOML.

### Configure the front door

Two steps are needed. Remember the reader's address on the first visit to the
fronting service. Then add the secret on the final hop to Trusted Server,
reading it from a private (write-only) edge dictionary rather than from VCL
source.

Add a `recv` snippet:

```vcl
# recv snippet
if (fastly.ff.visits_this_service == 0) {
  # Client-supplied copies never survive, on any route.
  unset req.http.X-TS-Client-IP;
  unset req.http.X-TS-Client-IP-Auth;

  # The reader's address, before shielding replaces client.ip.
  set req.http.X-TS-Client-IP = client.ip;
}
```

Add the same body as both a `miss` snippet and a `pass` snippet:

```vcl
# miss and pass snippets
if (!req.backend.is_shield) {
  if (req.backend == F_Trusted_Server) {
    set bereq.http.X-TS-Client-IP-Auth =
      table.lookup(ts_private_config, "trusted_client_ip_secret");
  } else {
    unset bereq.http.X-TS-Client-IP;
  }
}
```

Replace `F_Trusted_Server` with the VCL name of the backend that reaches the
Trusted Server Compute service. Most backends created in the web interface, the
API or the CLI get an `F_` prefix. If the name is another backend's, no error
appears: Trusted Server receives no secret and falls back to the peer address.
If requests reach Trusted Server through a director, check which name
`req.backend` holds in `vcl_miss` and `vcl_pass` before relying on the
comparison; the same silent fallback follows a mismatch.

This check must run after the final backend choice. A backend chosen anywhere in
`vcl_recv` is already final when these snippets run. But other VCL
[can also set `req.backend` in `vcl_miss` or `vcl_pass`](https://www.fastly.com/documentation/guides/integrations/non-fastly-services/developer-guide-backends/#creating-backends),
and snippets run where the `#FASTLY miss` and `#FASTLY pass` macros are. If the
backend changes after that point, the check has tested the wrong one, and the
secret can go to another backend. In that case, leave out the two snippets and
put their body in your custom `vcl_miss` and `vcl_pass`, after the last
statement that sets `req.backend` and before any `return`.

If the service passes WebSockets through, also remove the address right before
each [`return(upgrade)`](https://www.fastly.com/documentation/guides/real-time-communication/websockets/working-with-websockets-passthrough/)
in `vcl_recv`:

```vcl
# vcl_recv, wherever the service upgrades
if (req.http.Upgrade) {
  unset req.http.X-TS-Client-IP;
  return(upgrade);
}
```

Keep your own condition for the upgrade. An upgrade ends VCL there, so the
`miss` and `pass` snippets never run, and the backend receives the headers as
they stand in `req.http`. This is safe on every upgrade route, including one to
Trusted Server, which ignores the address when the secret is missing.

Attach an edge dictionary named `ts_private_config` to the fronting service and
store the secret under the key `trusted_client_ip_secret`. Create the dictionary
as write-only so the value cannot be read back through the API or the web
interface. Store the identical value in the physical store mapped from
`trusted_server_secrets`, under the key named by
`trusted_client_ip.shared_secret` (`trusted_client_ip_shared_secret` above). If
either key is absent, authentication cannot succeed and Trusted Server falls
back to the peer address.

Four details in that example carry weight:

- **`fastly.ff.visits_this_service == 0`** restricts the capture to the
  first entry into this service. A [shielded](https://www.fastly.com/documentation/guides/concepts/shielding/)
  request enters the same service twice, and on the second entry
  [`client.ip`](https://www.fastly.com/documentation/reference/vcl/variables/client-connection/client-ip/)
  is the first POP rather than the reader. Keeping the `unset` lines inside this
  guard also lets the address remembered on the first entry survive the second.
- **`unset` before `set`** removes every copy of each header, including one a
  client sent. Trusted Server ignores a forwarded address whenever either
  header carries more than one value, so without the `unset` a reader could
  send its own copy, force the fallback, and keep its real address out of
  geolocation and bot protection.
- **The final hop decides.** The secret is added in `vcl_miss` and
  `vcl_pass`, after the backend is chosen, and only for the Trusted Server
  backend. A hostname often routes some paths or readers elsewhere, such as to
  the publisher origin; requests that reach those backends through `vcl_miss`
  or `vcl_pass` carry neither the secret nor the reader address. A request
  that leaves VCL without either, such as a WebSocket `upgrade`, never receives
  the secret, but keeps the address remembered in `vcl_recv` unless you remove
  it first, as shown above.
  [`req.backend.is_shield`](https://www.fastly.com/documentation/reference/vcl/variables/backend-connection/req-backend-is-shield/)
  is `true` on the hop from the edge to a shield, so the secret is added once,
  where the request leaves for Compute, and the remembered address travels to
  the shield with the request.
- **There is no `req.restarts` guard.** A restart can change which backend a
  request reaches. `vcl_miss` or `vcl_pass` runs again for the new backend, so
  the secret follows the backend the request finally uses. Capturing again on a
  restart records the same `client.ip`.

Earlier versions of this guide added the secret in `vcl_recv` when the host
matched. On a hostname that also routes to other backends, that sends the
secret to them as well. Replace that block with the snippets above, repeat the
checks in [Verify before trusting it](#verify-before-trusting-it), and rotate
the secret in both stores if another backend could have received or logged it.

Configure the identical header names and the secret-store key name in Trusted
Server. Use a cryptographically random value of at least 32 ASCII graphic bytes,
encoded as hex or base64url with no whitespace, for the two store entries. The
app-config blob contains only `trusted_client_ip_shared_secret`, not that value.

### What Trusted Server does with the result

Trusted Server accepts the forwarded address only when the request carries
exactly one authentication value matching the resolved shared secret byte for
byte and exactly one IP value that parses directly as IPv4 or IPv6. Values are
not trimmed. Both headers are removed before routing.

| Request state                                                     | Address used     |
| ----------------------------------------------------------------- | ---------------- |
| One matching auth value and one bare IP value                     | Forwarded reader |
| Auth value missing, empty, wrong, duplicated, or not UTF-8        | Immediate peer   |
| IP value missing, duplicated, not UTF-8, or not a bare IP address | Immediate peer   |
| Request bypassed the front door                                   | Immediate peer   |
| No `[trusted_client_ip]` section configured                       | Immediate peer   |

No combination rejects the request. A misconfigured front door, a rotated
secret, or a renamed header degrades to the current behavior rather than
causing an outage.

### Confirm the topology first

The VCL example assumes the reader connects directly to the fronting Fastly
service.

| Topology                                            | `client.ip` at the front door | Result                                    |
| --------------------------------------------------- | ----------------------------- | ----------------------------------------- |
| Reader to fronting Fastly service to Trusted Server | The reader                    | Correct reader address                    |
| Reader to another CDN to Fastly to Trusted Server   | That CDN's node               | Wrong address, and authenticated as valid |
| Reader directly to Trusted Server                   | Not applicable                | Falls back to the immediate peer          |
| Fastly no-code request routing                      | No injection point            | Mechanism unavailable                     |

The second row is the one topology that fails with a wrong value instead of
falling back. If another CDN precedes Fastly, restrict direct access to the
Fastly front door and derive `ip_header` from that CDN's protected reader-IP
value instead of from `client.ip`.

::: warning No-code request routing limitation
Fastly no-code request routing does not provide a point to inject these headers.
If that routing path does not preserve the original reader IP, Trusted Server
cannot recover it with this mechanism. Use a fronting service that can set both
headers before forwarding the request.
:::

### Verify before trusting it

Geolocation response headers are the observable signal. From a client whose
real location differs from the fronting POP, compare a request through the
front door against one sent directly to the Compute service, and confirm
`x-geo-city` and `x-geo-coordinates` agree.

Then confirm the anti-evasion path holds by sending duplicate and junk trust
headers through the front door:

```bash
curl -sD - -o /dev/null 'https://www.example.com/' \
  -H 'X-TS-Client-IP: 198.51.100.7' \
  -H 'X-TS-Client-IP: 203.0.113.10' \
  -H 'X-TS-Client-IP-Auth: not-the-secret'
```

The geolocation headers should still describe the reader. If they describe the
fronting POP, something upstream is leaving a client-supplied copy in place.
IPv6 readers are worth testing separately, because Trusted Server requires a
bare address and rejects bracketed, ported, or zone-suffixed forms.

### Effect on origin requests

Trusted Server treats `fastly-client-ip` as client-spoofable and strips it at
request entry whether or not `[trusted_client_ip]` is configured, so it does not
forward an inbound `Fastly-Client-IP` to the publisher origin. An origin whose
WAF rules, logging, rate limits, or geolocation read that header otherwise
receives no reader address on requests that pass through Trusted Server.

To send the resolved address to the origin, set
[`publisher.origin_client_ip_header`](./configuration.md#origin-client-ip-header):

```toml
[publisher]
origin_client_ip_header = "fastly-client-ip"
```

Trusted Server then writes the address it resolved into that header on every
publisher-origin request, replacing any client-supplied copy. With
`[trusted_client_ip]` configured and authenticated, that is the reader; without
it, the value is the immediate peer, which behind a front door is the fronting
POP. Behind a front door, enable `origin_client_ip_header` only after the
verification steps above pass; otherwise the origin receives one POP address for
every reader, which can trip origin rate limits. If the request to `origin_url`
passes back through a Fastly VCL service that overwrites `Fastly-Client-IP` with
`client.ip`, that service replaces the value with Trusted Server's egress
address, so point `origin_url` at the origin directly or exempt that route from
the overwrite.

## CDN-fronted public origin

A fronting Fastly service must override `Host` to reach the Trusted Server
Compute service, because Fastly picks a service by `Host`. Compute then sees
one of its own domains, not the page the reader is on. Without more
information, Trusted Server treats that Compute domain as the request origin.

The browser-facing origin matters wherever Trusted Server compares or builds
URLs. By default, the check on `POST /_ts/consent` and `POST /_ts/api/v1/ec`
rejects a page whose `Origin` differs from the request origin, so consent
updates from the page fail with an empty `403`. Publisher HTML rewriting,
navigation auctions and the first-party sign endpoint also use the request
origin.

### Consent updates only, without VCL changes

If a single public HTTPS origin already routes `/_ts/consent` to Compute,
configure [`[fronted_consent_origin]`](./configuration.md#fronted-consent-origin)
with the page origin as `public` and the Compute origin as `transport`.
No VCL snippets or shared secret are needed. Compute must receive the browser's
`Origin` and `Sec-Fetch-Site: same-origin` unchanged. This does not authenticate
the fronting service or change any other route or generated URL.
[Verify the request origin](#verify-the-request-origin) on a canary first.

Only the Sourcepoint integration posts to `/_ts/consent`. In Prebid identity
mode without Sourcepoint, the page
[reports consent to `POST /_ts/api/v1/ec`](./integrations/prebid.md#consent-reporting-to-the-ec-route)
instead. This mapping does not cover that route: a fronted page still gets
`403` there, withdrawals included, until you configure authenticated forwarding.

### Authenticated forwarding for all routes

For multiple page origins, `POST /_ts/api/v1/ec`, authenticated forwarding or
general URL rewriting, omit the consent-only mapping. Send the page origin with
the authenticated [`[trusted_forwarder]`](./configuration.md#trusted-forwarder)
contract.
Unauthenticated `X-Forwarded-Host` and `X-Forwarded-Proto` never change the
request origin.

```toml
[trusted_forwarder]
auth_header = "x-ts-forwarder-auth"
shared_secret = "trusted_forwarder_shared_secret"
```

The forwarded hostname must equal `publisher.domain` or be one of its
subdomains. Store the credential in the physical store mapped from
`trusted_server_secrets`, under the key that `shared_secret` names. Use a
cryptographically random value of at least 32 ASCII graphic bytes.

### Stamp the public origin at the front door

Two steps are needed. Remember the reader's authority and scheme on the first
visit to the fronting service. Then write the forwarding fields on the final
hop to Trusted Server. For a TLS request, Fastly VCL services
[add or append `X-Forwarded-Host`](https://www.fastly.com/documentation/reference/http/http-headers/X-Forwarded-Host/)
at the edge, and again at a shield when the origin uses TLS. A value set in
`vcl_recv` therefore reaches Compute as a list, which Trusted Server rejects.
Setting `bereq` in `vcl_miss` and `vcl_pass` replaces the list with one value.

Add a `recv` snippet. Keep the credential in a write-only edge dictionary:

```vcl
# recv snippet
if (fastly.ff.visits_this_service == 0 && req.restarts == 0) {
  # Client-supplied copies never survive, on any route.
  unset req.http.X-TS-Public-Host;
  unset req.http.X-TS-Public-Proto;
  unset req.http.X-TS-Forwarder-Auth;

  # The reader's authority and scheme, before any Host override.
  set req.http.X-TS-Public-Host = req.http.host;
  set req.http.X-TS-Public-Proto = if(fastly_info.edge.is_tls, "https", "http");
}
```

Add the same body as both a `miss` snippet and a `pass` snippet. Consent
updates are `POST` requests, so they reach Compute through `vcl_pass`:

```vcl
# miss and pass snippets
if (!req.backend.is_shield) {
  if (req.backend == F_Trusted_Server) {
    set bereq.http.X-Forwarded-Host = req.http.X-TS-Public-Host;
    set bereq.http.X-Forwarded-Proto = req.http.X-TS-Public-Proto;
    set bereq.http.X-TS-Forwarder-Auth =
      table.lookup(ts_private_config, "trusted_forwarder_secret");
  }
  unset bereq.http.X-TS-Public-Host;
  unset bereq.http.X-TS-Public-Proto;
}
```

Replace `F_Trusted_Server` with the VCL name of the backend that reaches the
Trusted Server Compute service. Backends created in the web interface get an
`F_` prefix. Store the credential in a dictionary named `ts_private_config`
under the key `trusted_forwarder_secret`.

- **The first visit keeps the reader's values.** `fastly.ff.visits_this_service`
  is `0` only at the edge. A shield sees the edge as its client, so its
  `req.http.host` and `fastly_info.edge.is_tls` no longer describe the reader.
  The remembered values travel with the request to the shield.
- **A restart keeps them too.** Unlike the client-IP block, this capture
  has a `req.restarts == 0` guard. A restart re-enters `vcl_recv` with any
  changes other VCL made to `req.http.host`, so capturing again could record
  a rewritten host. The capture does not depend on the route, and the
  backend check in `vcl_miss` and `vcl_pass` runs again after a restart.
  Prefer the backend's override host to rewriting `req.http.host`.
- **The final hop decides.** `req.backend.is_shield` is `true` on the hop
  from the edge to a shield, so the fields are written once, where the
  request leaves for Compute. The credential goes only to the Trusted Server
  backend, even when the same hostname routes other paths or readers to a
  different backend. The remembered values never leave the fronting service.
- **Send one value per field.** Trusted Server ignores the forwarding when
  any of the three headers appears more than once or carries a list. It then
  falls back to the Compute domain, and the consent check rejects the page
  origin again.

The credential header must differ from the `[trusted_client_ip]` header names.
Startup validation rejects a collision.

### Verify the request origin

Use an invalid snapshot to test admission without changing stored state.
A body of `{}` gets `403` if the origin check fails or `400` if it passes
and reaches snapshot validation. Both answers come before any EC work.
From the browser console on a page served through the front door, run:

```js
fetch('/_ts/consent', { method: 'POST', body: '{}' }).then((response) =>
  console.log(response.status, response.headers.get('x-ts-version'))
)
```

Before the handoff is configured, a fronted page gets `403`. Afterwards it
gets `400`. Treat a response without `X-TS-Version` as inconclusive. Another
service may have answered, the fronting service may remove the header, or the
build may not know its version.

With the **consent-only mapping**, repeat the relative probe on the Compute
domain itself: it must get `403`. Check that supported browsers' requests
retain their Fetch Metadata through the actual front door. A missing or
changed field blocks the update; see [mapped rejection reasons](./error-reference.md#same-origin-consent-update-rejected).
On a controlled identity, confirm that a real withdrawal returns `204`,
expires `ts-ec` and persists the revocation. The `400` probe alone cannot
prove this. The remaining forwarding checks do not apply to this mode.

**Authenticated forwarding** also changes the host Trusted Server writes into pages. URLs it
rewrites in HTML now use the page host instead of the Compute domain, so
those requests come back through the front door. Load an ordinary
page before and after, and confirm that its Trusted Server paths, such as
`/_ts/` and integration routes, still reach the Trusted Server backend.

Each rejection also logs one `info` line with target
`trusted_server::same_origin`:

```text
same-origin check rejects request path=/_ts/consent reason=authority_mismatch source=ingress expected=https://ts.example.com scheme_match=true authority_match=false forwarder=no_credential
```

`source=ingress` with the Compute domain as `expected` means the handoff is
missing or was ignored. `forwarder` says which:

| `forwarder`                | What to check                                                                                                                                                                                          |
| -------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `-`                        | `[trusted_forwarder]` is not in the active config                                                                                                                                                      |
| `no_credential`            | No credential arrived: check that the `miss` and `pass` snippets name the Trusted Server backend and set the header `auth_header` names, and that `ts_private_config` holds `trusted_forwarder_secret` |
| `bad_credential`           | The credential was wrong, empty or sent twice: compare the dictionary entry with the secret store entry                                                                                                |
| `missing_field`            | `X-Forwarded-Host` or `X-Forwarded-Proto` was not sent                                                                                                                                                 |
| `repeated_field`           | A forwarding header arrived more than once                                                                                                                                                             |
| `invalid_field`            | A forwarding header carried a list or a malformed scheme or host                                                                                                                                       |
| `outside_publisher_domain` | The page host is neither `publisher.domain` nor one of its subdomains                                                                                                                                  |

After the handoff works, a rejected cross-site request logs
`source=forwarder` and `forwarder=accepted` with the page origin as
`expected`. The line never includes the received `Origin`, unauthenticated
forwarded values,
cookies, the body or the credential.

## Create Config and Secret Stores

For features like request signing, you'll need to create Fastly stores:

### Config Store

Used for storing public configuration (e.g., public keys, key metadata):

```bash
fastly config-store create --name jwks_store
```

Trusted Server's app config lives under logical store ID
`trusted_server_config`. Select its physical store in each deployment
environment, the same way as the secret store below. Production and staging
isolate their app config by selecting different physical stores, because the
config entry key is the logical ID on every target:

```bash
export EDGEZERO__STORES__CONFIG__TRUSTED_SERVER_CONFIG__NAME=<physical-config-store>
```

### Secret Stores

Trusted Server keeps static app-config credentials under logical store ID
`trusted_server_secrets`. The physical Fastly store can use another name, such
as `ts_secrets`. Request-signing private keys remain in their separate,
runtime-managed store.

Create or select the service before provisioning a non-default mapping. Set its
ID in `fastly.toml` or `FASTLY_SERVICE_ID`; if both are set, they must agree.
Provisioning rejects non-default mappings without a service ID. Set the physical
mapping in the selected deployment environment before provisioning and
deploying, alongside any config-store or KV-store overrides:

```bash
export EDGEZERO__STORES__SECRETS__TRUSTED_SERVER_SECRETS__NAME=ts_secrets
ts provision --adapter fastly
```

Provisioning creates or reuses the physical store. A managed deployment reads
the selector from its deployment environment and links the selected physical
store to the target service version under the logical ID
`trusted_server_secrets`. The runtime opens the store by that logical ID; no
selector is stored in a Config Store and no service ID appears in the variable
name.

Each GitHub Environment or deploy process uses the same canonical names and may
select different physical resources. Production and staging can therefore run
identical package bytes against different stores. A staged deploy links the
staging environment's selected stores into only the staged version. Selected
resources must already exist before deployment.

The custom streaming entry point opens `trusted_server_secrets` before loading
app config, so every startup and reload resolves static credentials from the
physical store linked under that ID while the portable manifest continues to
declare `trusted_server_secrets`. Local Viceroy configuration exposes the store
under the logical ID directly; see `[local_server.secret_stores]` in
`fastly.toml`.

The app-config store is selected the same way, through
`EDGEZERO__STORES__CONFIG__TRUSTED_SERVER_CONFIG__NAME` in the deployment
environment. No runtime mapping is stored in a Config Store.

Create the separate request-signing store when that feature is enabled:

```bash
fastly secret-store create --name signing_keys
```

The deployment creates the `trusted_server_secrets` link itself from the
selected physical store. Do not create that link by hand.

### Upgrading from EdgeZero v0.0.8

Services deployed before this change link the physical store directly, such as
`ts_secrets`, together with an `edgezero_runtime_env` Config Store. This binary
opens `trusted_server_secrets` instead, and only a managed deployment creates
that link. A plain `fastly compute publish` clones the active version's links,
so it activates a version whose link is missing: app config fails to load and
every publisher route returns 503 while `/health` keeps answering 200 and
`/ready` returns 503.

When upgrading an existing service:

- Deploy only through the managed path, so the `trusted_server_secrets` link
  exists before activation: run
  `ts deploy --adapter fastly --application-release <release-root>` with
  `EDGEZERO_MANIFEST` set to the release's `edgezero.toml`, or use EdgeZero's
  `deploy-fastly` action.
- Move each physical-name selector into the deploy environment before the
  first managed deploy. Copy every service-scoped
  `EDGEZERO__SERVICES__<SERVICE_ID>__STORES__<KIND>__<ID>__NAME` entry from
  `edgezero_runtime_env` to the unscoped
  `EDGEZERO__STORES__<KIND>__<ID>__NAME` variable. An unset selector falls
  back to the logical ID, so the deploy links whichever account-level store
  carries that name, which can belong to another service.
- Select a KV store for logical ID `trusted_server_kv`. The managed deploy
  links every declared store, and this one is usually absent on Fastly. Set
  `EDGEZERO__STORES__KV__TRUSTED_SERVER_KV__NAME` to an existing KV store or
  run `ts provision --adapter fastly`; otherwise the deploy stops with
  "selected Fastly KV store `trusted_server_kv` does not exist".
- Re-push staging app config under the logical key into the staging Config
  Store, with `EDGEZERO__STORES__CONFIG__TRUSTED_SERVER_CONFIG__NAME` set to
  that store. Entries previously pushed under `<logical-store-id>_staging` are
  ignored. Do not rerun an existing `ts config push --adapter fastly --staging`
  runbook unchanged: `--staging` no longer selects a separate key, so without
  the `__NAME` selector it writes the production entry in the logical-ID store,
  and production instances load it on their next start.
- Remove any `EDGEZERO__STORES__CONFIG__<ID>__KEY` selectors. On Fastly the
  CLI rejects any config key other than the logical store ID, so a leftover
  selector makes `ts config push` and `ts deploy` fail until it is removed.
- Delete the stale `edgezero_runtime_env` link and any `*_staging` config
  entries only after no active, staged, or rollback version depends on them.
  A version-linked selector on an older staged version still reads
  `<logical-store-id>_staging`, so removing the entry while that version is
  deployed makes its publisher routes return 500. This release no longer
  reads that store. If you set the optional `TS__SANDBOX__*` reuse bounds
  there, move them into the app-config store under the logical ID
  `trusted_server_config`, without the `EDGEZERO__SERVICES__<SERVICE_ID>__`
  prefix.

## Create EC KV Store

Edge Cookie flows require one KV store:

- Identity graph store (`[ec.storage]`) - EC identity graph, source-domain keyed partner UIDs, minimal consent metadata, and withdrawal tombstones

Partners are configured statically in `[[ec.partners]]` and loaded into an in-memory registry at startup. There is no separate consent KV store. Consent is interpreted from live request cookies, headers, geolocation, and policy defaults.

EC records live under logical KV store ID `trusted_server_kv`. Create the
physical store, or reuse an existing one, and select it in the deployment
environment the same way as the config and secret stores:

```bash
fastly kv-store create --name ec_identity_store
export EDGEZERO__STORES__KV__TRUSTED_SERVER_KV__NAME=ec_identity_store
```

A managed deployment links the selected physical store to the service version
under the logical ID `trusted_server_kv`. Do not create that link by hand.

Select the store and configure the secret-store key name in
`trusted-server.toml`:

```toml
[ec]
passphrase = "ec_passphrase"

[ec.storage]
store = "trusted_server_kv"
```

Store the high-entropy passphrase under that key in the physical store
selected for `trusted_server_secrets`. The resolved
value, rather than the key name, must contain at least 32 characters. Pipe the
value over standard input so it never appears in the process argument list:

```bash
openssl rand -hex 32 | tr -d '\n' | fastly secret-store-entry create \
  --store-id=<ts-secrets-store-id> \
  --name=ec_passphrase \
  --stdin
```

Verify stores exist:

```bash
fastly kv-store list
```

Verify stores are linked to your active service version:

```bash
fastly resource-link list --service-id <service-id> --version <active-version>
```

If EC sync returns `kv_unavailable` or identify returns `503` because its KV read failed, first check that the identity store is present and linked to the active version as `trusted_server_kv`.

Before upgrading a deployment that used the legacy consent store, remove `[consent].consent_store` from TOML or JSON/app-config; strict configuration loading rejects the removed field. Remove its local Viceroy fixture and active Fastly resource link as well. The old records are not read or migrated into the EC record store and must not be copied there. You may retain the old store unchanged for a defined rollback window, then delete the store and its records. Withdrawals processed after the upgrade do not actively delete retained legacy records; they remain until their original TTL expires or an operator deletes them. If a rollback uses an older release that reads the legacy store, account for those stale records and keep the rollback window short.

## Logging

EdgeZero's Fastly lifecycle installs its managed logger before Trusted
Server's request callback runs, and Trusted Server installs no logger of its
own. The settings come from
`[adapters.fastly.logging]` in `edgezero.toml`:

```toml
[adapters.fastly.logging]
endpoint = "tslog"
level = "info"
echo_stdout = true
```

Records go to the Fastly log endpoint named `tslog` and are echoed to stdout,
which `fastly compute serve` prints. Each line reads
`<timestamp> <level> <target> <message>`. EdgeZero keeps its `edgezero::boot`
startup warnings at `warn` whatever the level. Caught Trusted Server initialization errors use that boot
target too, so they remain visible with ordinary logging Off.

### Raising the level at runtime

A Config Store linked as `edgezero_logging` with the key
`EDGEZERO__LOGGING__LEVEL` overrides the manifest level without a rebuild. The
value is one of `off`, `error`, `warn`, `info`, `debug`, or `trace`, in any
case; an invalid value selects `info`. Without the store or the key, the
manifest level applies. EdgeZero reads the override once per instance, so a
change reaches new instances only. It changes neither the endpoint nor the
stdout echo.

To log at `debug` locally with the same production wasm, add this to the local
Fastly configuration that `fastly compute serve` or Viceroy reads, then restart
it:

```toml
[local_server.config_stores.edgezero_logging]
format = "inline-toml"

[local_server.config_stores.edgezero_logging.contents]
EDGEZERO__LOGGING__LEVEL = "debug"
```

On a deployed service, leave `edgezero_logging` unlinked to keep the manifest
level, or link a Config Store with that key to change it.

### When the logger fails to install

If EdgeZero cannot install its logger, no Trusted Server route answers,
`/health` included: EdgeZero's lifecycle stops before Trusted Server's
callback runs. EdgeZero answers the request itself with its redacted JSON
`500`, whose body is
`{"error":{"kind":"internal","message":"internal server error","status":500}}`,
and sends no body to a `HEAD`. The response carries none of Trusted Server's
headers, such as `x-ts-version`, because no Trusted Server code runs. The
guest then prints `managed logger installation failed: <reason>` on stderr.
Earlier releases answered `/health` before installing the logger, and served
every request after printing the failure.

The usual cause is an `edgezero_logging` Config Store that is linked but
cannot be opened or read. EdgeZero checks the `endpoint` name in
`[adapters.fastly.logging]` when the build reads the manifest, so a name that
is empty, contains `:` or a line feed, or is `stdout` or `stderr` fails the
build instead. Whether the endpoint exists is checked only when the logger
installs. The failure lasts for the instance.

## Verify the complete local handoff

Run the repository smoke from a clean shell:

```bash
./scripts/smoke-fastly.sh
```

The script creates an isolated application config, applies its publisher-origin
overrides, and runs strict validation. It then executes `ts config push
--adapter fastly --local`, adds all three required entries to
`[local_server.secret_stores.trusted_server_secrets]`, and starts
`fastly compute serve`
through Viceroy. The required keys are `handler_password`,
`publisher_proxy_secret`, and `ec_passphrase`.

The check deliberately proves both halves of startup. With no config entry, it
requires `/health` to return 200 while `/ready` and the publisher route return
503 with the fixed unavailable body. Logs must identify the missing
`trusted_server_config` input. It then removes each required
secret independently and requires the corresponding setting path to fail.
Finally, the publisher request must return 200, retain the stub-origin
sentinel, rewrite an origin URL to the Fastly listener, and omit the original
URL. A green health response cannot satisfy that final assertion.

The script copies `edgezero.toml` and `fastly.toml` into a per-run temporary
project before pushing local configuration or adding synthetic secrets. The
tracked manifests remain untouched, including when smoke runs overlap. Its trap
stops Viceroy and the stub origin and removes the temporary project. For a
deployed service, provision and link the stores described above and write the
three secrets through Fastly's secret-store interface.

The smoke also checks malformed envelopes and invalid settings in a valid
config envelope, fixed GET/HEAD probe responses, anonymous probes under a
catch-all auth rule, and an ordinary protected-route challenge. Positive starts
wait for `/ready`; negative starts wait for liveness or transport. Probe calls
must leave origin counters unchanged; the final publisher control must reach
the origin. See the [operational response contract](./api-reference#operational-probe-contract)
for the shared assertions.

## Next Steps

- Return to [Getting Started](/guide/getting-started) to continue setup
- See [Configuration](/guide/configuration) for detailed configuration options
- See [EC Setup Guide](/guide/ec-setup-guide) for end-to-end EC verification
- See [Request Signing](/guide/request-signing) for setting up cryptographic signing
- Compare the [Cloudflare](./cloudflare), [Spin](./spin), and [Axum](./axum-dev)
  adapter journeys
