# Resolved-Address Filtering for First-Party Proxy Fetches (#1855)

**Issue:** [IABTechLab/trusted-server#1855](https://github.com/IABTechLab/trusted-server/issues/1855)

**EdgeZero request:** [IABTechLab/edgezero#612](https://github.com/IABTechLab/edgezero/issues/612),
proposed implementation in [IABTechLab/edgezero#613](https://github.com/IABTechLab/edgezero/pull/613)

**Date:** 2026-12-15

**Status:** Proposed

**Consumer:** Trusted Server `main` at `fc663b833`, which pins EdgeZero `v1.0.0`
(`cfcbfd2f41934176bef8f1c48b5a91a927a42e28`)

## Decision

Yes. Where Trusted Server's outbound traffic can reach a private network, a
proxied fetch that Trusted Server refuses today for a non-public IP literal must
also be refused when its host name resolves to a non-public address.
Throughout this decision, “non-public” refers to the IPv4 and IPv6 ranges
listed below. The check does not determine global routability.

- The check runs at connection time, on the address actually dialed, for the
  initial fetch and for every redirect hop. A name with both public and
  non-public records connects only to a public address; it is refused when
  every address it resolves to is non-public.
- It applies to exactly the requests that today's IP-literal check covers, and
  only in open mode: when the host list the caller passes to the proxy is empty.
  For `/first-party/proxy` and `/first-party/sign` that list is
  `proxy.allowed_domains`; Testlight, GPT and the JS asset proxy always pass an
  empty list. A non-empty list keeps its current meaning: the operator has
  chosen to trust those names, including whoever controls their DNS.
- It belongs in EdgeZero's native outbound client, as an option Trusted Server
  sets on each request. Trusted Server cannot implement it: core never sees the
  resolved address.
- Until EdgeZero ships it, operators of Axum and self-hosted Spin deployments
  must set `proxy.allowed_domains`. That closes the gap for `/first-party/proxy`
  and `/first-party/sign` as far as the DNS of the listed names can be trusted.
  It does not cover Testlight's redirect hops, which follow the upstream's
  `Location` with an empty list; an operator who enables Testlight there relies
  on its upstream. A Spin host can also block private networks in its runtime
  configuration. `docs/guide/configuration.md` says both.

The rest of this document records the reasons, the surfaces in scope, the
platform facts behind each adapter row, and the requirement handed to EdgeZero.

## Problem

`is_proxy_host_permitted` (`crates/trusted-server-core/src/proxy.rs:1599`)
refuses only the IP literals listed below when the host list is empty.
Documentation addresses pass this check. `is_non_public_ip_literal` and
`is_non_public_ipv4` (`proxy.rs:1616-1646`) define the refused set:

- IPv4: loopback (`127.0.0.0/8`), private (`10.0.0.0/8`, `172.16.0.0/12`,
  `192.168.0.0/16`), link-local (`169.254.0.0/16`), unspecified, broadcast,
  `0.0.0.0/8` and shared address space (`100.64.0.0/10`).
- IPv6: loopback, unspecified, unique-local (`fc00::/7`), unicast link-local
  (`fe80::/10`), and any IPv4-mapped address whose IPv4 form is refused.

The check reads the URL host string. It never resolves a name. A name such as
`localhost`, a cloud metadata name, an internal service name, or a public name
whose DNS record points at `10.0.0.5` passes the check, and the adapter then
connects wherever DNS points.

On Fastly and Cloudflare that address is dialed from the provider's edge
network (see [Adapter facts](#adapter-facts)). On a native Axum deployment it is
dialed from the operator's own network, often a cloud VPC that can reach
internal services and the instance metadata endpoint. The proxy returns the
upstream body to the caller, so a reachable internal response is readable, not
just triggered.

Earlier specs scoped this out, and they stay as written:

- [First-party signing allowlist enforcement](2026-08-26-first-party-sign-allowlist-enforcement-design.md)
  lists private or reserved IP blocking and DNS rebinding protection as
  non-goals.
- [Config-first auction provider architecture](2026-08-10-config-first-auction-provider-architecture-design.md)
  defers broader outbound-network policy for private networks and DNS
  rebinding.
- [Proxy disclosure policy](2026-11-16-1233-proxy-disclosure-policy-design.md)
  §13 requires private/reserved address rejection at connection time on every
  hop, with DNS rebinding protection, for a future readable asset capability,
  and asks that EdgeZero connection control be verified first. This document
  records that verification for the pinned EdgeZero.

## How a caller reaches the proxy

The proxy fetches hosts that neither the operator nor Trusted Server chose:

1. **A creative.** The creative rewriter turns asset URLs in winning bid markup
   into signed `/first-party/proxy` URLs on the server. A bidder controls that
   markup, so a bidder can name any host. No client signing call is needed.
2. **The signing endpoint.** `GET` or `POST /first-party/sign` signs any valid
   HTTP or HTTPS target that passes `rewrite` and `proxy.allowed_domains`. In
   open mode that is any host the IP-literal check accepts.
3. **A redirect.** Any public upstream can answer with a `Location` naming
   another host. The proxy follows up to four hops, and each hop is a new
   request.

## Surfaces in scope

The resolved-address check applies to the requests that reach today's
IP-literal check, through `is_proxy_host_permitted`:

| Surface                            | Check today                                                                     | Fetch that needs the option      |
| ---------------------------------- | ------------------------------------------------------------------------------- | -------------------------------- |
| `/first-party/proxy` initial fetch | `CreativeHops::apply` → `CompiledProxyPolicy::evaluate` (`proxy_policy.rs:280`) | Initial creative-mode request    |
| `/first-party/proxy` redirect hops | `CreativeHops::apply` from the redirect policy (`proxy.rs:1209`)                | Every followed hop               |
| `/first-party/sign`                | `proxy.rs:1923`, before minting                                                 | None; signing does not fetch     |
| Integration proxies, initial fetch | `check_proxy_target` (`proxy.rs:1036`)                                          | Initial integration-mode request |
| Integration proxies, redirect hops | Redirect policy (`proxy.rs:1175`)                                               | Every followed hop (Testlight)   |

Integration-mode callers of `proxy_request` take their initial target from
operator configuration. Which of them run in open mode, and so reach the
literal check, depends on the list each passes:

| Integration        | Follows redirects | List passed                                                  | Open mode                   |
| ------------------ | ----------------- | ------------------------------------------------------------ | --------------------------- |
| Testlight          | Yes               | Empty                                                        | Initial fetch and every hop |
| GPT                | No                | Empty                                                        | Initial fetch only          |
| JS asset proxy     | No                | Empty                                                        | Initial fetch only          |
| Prebid bundle      | Yes               | `proxy.allowed_domains`, which validation requires non-empty | Never                       |
| Google Tag Manager | Yes               | Fixed Google hosts plus its upstream host; never empty       | Never                       |

Testlight's redirect targets come from the upstream, not the operator. Applying
the new check to the same set keeps one rule: a name is refused where its
address, written as a literal, would be refused.

Permutive, Lockr, DataDome, Didomi and Sourcepoint fetch without `proxy_request`.
They send to their configured upstreams through the outbound client directly,
so they fall under [Out of scope](#out-of-scope) with the other
operator-configured endpoints.

`/first-party/click` and `/first-party/proxy-rebuild` answer with redirects and
never fetch the target, so they need nothing.

### Out of scope

Fetches to endpoints the operator configured and Trusted Server does not route
through `is_proxy_host_permitted` keep connecting to private addresses. Native
deployments rely on that to reach the publisher origin, a local Prebid Server or
other auction providers, identity and partner-sync endpoints, and asset-route
origins. Filtering at the client level would break them, which is why the
EdgeZero option is per request.

DNS-rebinding protection for allowlisted hosts is also out of scope. When the
list a request passes is non-empty, every fetched host, including each redirect
hop, is a name the operator chose to trust, and so is whoever controls its DNS:
the operator for its own hosts, a vendor for a creative CDN, Google for Google
Tag Manager's fixed hosts. That holds for `/first-party/proxy`, the Prebid
bundle and Google Tag Manager. Testlight passes an empty list, so its hops stay
in open mode whatever `proxy.allowed_domains` holds, and are covered by the
EdgeZero option, not by the allowlist.

## Adapter facts

| Adapter    | Can a proxied fetch reach a private destination?                                     | Where the check must live                        |
| ---------- | ------------------------------------------------------------------------------------ | ------------------------------------------------ |
| Axum       | Yes. The client connects wherever the host's resolver points.                        | EdgeZero Axum outbound client (R1-R5)            |
| Spin       | Yes on a self-hosted Spin host, unless the operator blocks it in runtime config.     | Spin host runtime configuration; EdgeZero cannot |
| Fastly     | Unknown. Not documented by Fastly; dialed from Fastly's network, not the operator's. | Platform; EdgeZero sees no resolved address      |
| Cloudflare | Unknown for names. Not documented by Cloudflare; dialed from Cloudflare's network.   | Platform; EdgeZero sees no resolved address      |

**Axum.** `AxumOutboundClient::try_transport`
(`crates/edgezero-adapter-axum/src/outbound.rs:136-146` at `cfcbfd2`) builds a
plain `reqwest::Client` with redirects and retries off. It sets no custom
resolver, no connector and no address check. It also does not call
`no_proxy()`, so reqwest's default use of `HTTP_PROXY`, `HTTPS_PROXY` and
`ALL_PROXY` applies. reqwest's `ClientBuilder::dns_resolver` can filter resolved
addresses, but only for a whole client, so a per-request option needs a second
client or a connector-level check.

**Spin.** The app manifest
(`crates/trusted-server-adapter-spin/spin.toml`) allows `https://*:*` and
`http://*:*`, which matches host patterns, not addresses. The guest never sees
the resolved address, so the EdgeZero Spin adapter cannot filter it. The Spin
host can: the runtime-config table `[outbound_networking]` accepts
`block_networks`, a list of CIDRs or the word `private`, checked against the
resolved socket address before connecting. It was added in Spin v3.3.0 and is
present at the pinned v4.1.0 (in the Spin repository, `spinframework/spin`, at
`crates/factor-outbound-networking/src/runtime_config/spin.rs`). It is a
host-wide setting, so it also blocks configured private origins, and `private`
means "not globally routable", a wider set than Trusted Server's. Spin operators
whose configured origins are all public can set
`block_networks = ["private"]`; others set `proxy.allowed_domains`.

**Fastly.** The EdgeZero Fastly adapter registers a dynamic backend from the
URL host (`crates/edgezero-adapter-fastly/src/outbound.rs:666-680` at
`cfcbfd2`) with no address check. Fastly's
[backend documentation](https://www.fastly.com/documentation/guides/integrations/non-fastly-services/developer-guide-backends/)
does not say whether a dynamic backend may target a private or loopback
address. Either way the connection leaves Fastly's network, which does not
contain the operator's internal services. This stays unknown until Fastly confirms it.

**Cloudflare.** Cloudflare's
[Workers known issues](https://developers.cloudflare.com/workers/platform/known-issues/)
page says Workers subrequests can only be made to URLs, not to IP addresses
directly. It does not say what happens to a name that resolves to a private
address. The connection leaves Cloudflare's network, not the operator's. This stays unknown until Cloudflare confirms it.

The decision therefore asks EdgeZero only for the Axum client, documents the
Spin host setting, and records Fastly and Cloudflare as platform behavior
outside Trusted Server's and EdgeZero's control.

## Alternatives considered

**Filter in Trusted Server core by resolving first.** Core would resolve the
name, check the addresses, then let the adapter connect. Rejected. The adapter
resolves again when it connects, so a short-TTL record can answer a public
address to the check and a private one to the connection (DNS rebinding).
Wasm adapters also expose no resolver to core.

**Filter every request on the native client.** Simpler to build, but it breaks
native deployments that reach the publisher origin, Prebid Server or providers
over a private network on purpose. Rejected in favour of a per-request option.

**Filter allowlisted hosts too, with an operator opt-out.** This would also
cover an allowlisted name whose DNS later points inside. It adds a
configuration switch, breaks deployments that allowlist an internal asset host,
and guards only against the DNS of names the operator already chose to trust.
Rejected; the literal check already treats a non-empty allowlist as the
operator's decision, and the resolved-address check follows it.

**Require `proxy.allowed_domains` on native adapters.** Requiring the list
on Axum would restrict first-party signing, proxy fetches and the external
Prebid bundle. Testlight, GPT and the JS asset proxy pass empty lists, so
Testlight redirects would still be exposed. Keep this as production guidance
to preserve zero-configuration local development.

**Do nothing and document.** Leaves open-mode native deployments with a
readable SSRF to internal names and the metadata endpoint. Rejected.

## Requirement handed to EdgeZero

EdgeZero is asked for the following. API shape is EdgeZero's choice.

- **R1. Per-request destination policy.** An `OutboundRequest` option that
  refuses a connection whose remote address is in the refused set above. Off by
  default. It applies to the request it is set on and to each followed hop,
  either kept by EdgeZero's redirect replay or set again by Trusted Server.
- **R2. Checked on the dialed address.** The check runs on every address the
  client tries for that request, after resolution and before connecting, so
  happy-eyeballs fallback and multiple records cannot slip past it. A check on
  a separately resolved copy of the name does not meet this.
- **R3. No proxy bypass.** A request with the option set must not be sent
  through an `HTTP_PROXY`, `HTTPS_PROXY` or `ALL_PROXY` forward proxy, where
  resolution happens out of the client's sight. Either the option refuses such
  a request or the transport ignores those variables.
- **R4. Distinguishable refusal.** A refusal is its own error kind, separate
  from connect, DNS and timeout failures, so each route can handle it like a
  refused literal without logging the target query.
- **R5. Same address set.** IPv4-mapped IPv6 addresses are judged by their IPv4
  form. The set matches Trusted Server's, so a literal and a name pointing at it
  get the same answer.
- **R6. Other adapters.** The Fastly, Cloudflare and Spin adapters document
  that they do not honour the option because the guest never sees the resolved
  address, rather than silently accepting it.

## Trusted Server work after EdgeZero ships

- Set the option on creative-mode and integration-mode requests when the host
  list passed to the request is empty. Under edgezero#613 a prepared redirect
  replay keeps the option, and Trusted Server's creative hop rebuilds the next
  request from that prepared request, so every hop, including each Testlight
  hop, carries it.
- Map the refusal to `TrustedServerError::AllowlistViolation`. Preserve the
  existing route responses. Test that the first-party proxy returns `403`
  and Testlight returns `502` for both initial and redirect refusals.
  Testlight wraps proxy errors in `Integration` before mapping the status.
- Set the option only where the adapter supports it. Under edgezero#613 the
  Fastly, Cloudflare and Spin adapters reject a request that sets it.
- Add Axum route tests: a name resolving to loopback is refused in open mode
  and fetched when allowlisted; a public-to-loopback redirect is refused.

That work is a separate change after the repin.

## Operator guidance until then

`docs/guide/configuration.md` and `docs/guide/first-party-proxy.md` now state
that open mode refuses non-public IP literals but not names that resolve to
non-public addresses, and that Axum and self-hosted Spin deployments must set
`proxy.allowed_domains`. `docs/guide/configuration.md` also says that
integration proxies such as Testlight pass their own list, and that a Spin host
can set `block_networks`. `docs/guide/api-reference.md` describes the same
behavior for `/first-party/sign`, including the `403` for a refused literal.
Before this change these pages said open mode allowed every valid host, which
omitted the literal check.
