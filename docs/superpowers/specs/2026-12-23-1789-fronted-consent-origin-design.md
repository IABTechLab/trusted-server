# Consent updates behind a single public origin without CDN changes

**Status:** Implemented locally; fronted deployment verification pending. Follow-up to [#1789](https://github.com/IABTechLab/trusted-server/issues/1789) and [#1791](https://github.com/IABTechLab/trusted-server/pull/1791). [Implementation plan](../plans/2026-12-23-1789-fronted-consent-origin.md).

## Decision

Let a publisher configure one pair of HTTPS origins for `POST /_ts/consent`: the origin the browser visits and the origin the runtime receives. Require the browser to report a same-origin request to the public origin and the runtime to report the configured transport origin. **Replace the normal check on this route when configured.** Do not add another origin to the set that passes today's check.

This solves a browser request problem, not CDN authentication. It requires a Trusted Server release and app-config change, not a new VCL snippet, shared secret, browser bundle or DNS change. Use `[trusted_forwarder]` instead when the server must authenticate the forwarding service, serve several page origins or recover the public origin for other routes and URL rewriting.

## What failed

The [original investigation](2026-12-09-1789-consent-origin-behind-front-door-design.md) recorded a browser sending the page `Origin` and `Sec-Fetch-Site: same-origin`. The public route returned `403` for that page origin but accepted the Compute origin far enough to reject an invalid body with `400`. [Fastly service chaining](https://www.fastly.com/documentation/guides/getting-started/services/service-chaining/) requires a `Host` override to select the second service. The browser never sees that internal hop.

```mermaid
flowchart TD
    B["Page at https://www.example.com"] -->|"POST /_ts/consent to the page origin"| F["Public CDN service"]
    F -->|"Host: ts.example.com"| T["Trusted Server: HTTPS ingress at ts.example.com"]
    T --> P{"Configured transport matches ingress?"}
    P -->|Yes| O{"Origin is https://www.example.com?"}
    O -->|Yes| S{"Sec-Fetch-Site is same-origin?"}
    P -->|No| R["403 before reading the body"]
    O -->|No| R
    S -->|No| R
    S -->|Yes| C["Existing snapshot validation and reconciliation"]
```

`ConsentSync.publish` in `crates/trusted-server-js/lib/src/integrations/sourcepoint/consent_sync.ts` already uses a relative URL, same-origin credentials and `redirect: 'error'`. `ec/consent_update.rs` checks the method and origin before reading that snapshot. Today `RequestInfo::from_request_with_source` prefers an authenticated forwarder, then runtime ingress, adapter runtime origin and finally Host or URI. Without forwarding it resolves the transport in this deployment. #1791 made the mismatch observable; it did not change which origins pass.

**Unverified:** the browser trace does not establish that the CDN delivers Fetch Metadata unchanged to Compute. Verify the header at the receiving side on an approved deployment before relying on this mode. A caller manually supplying headers to a test router cannot prove browser or CDN behavior.

## Configuration

```toml
# Excerpt; other publisher settings omitted.
[publisher]
domain = "www.example.com"

[fronted_consent_origin]
public = "https://www.example.com"
transport = "https://ts.example.com"
```

The route-specific name distinguishes this from `publisher.public_origin`, which controls creative URLs. Neither that setting nor `publisher.domain` enables this mode implicitly.

- Absent: preserve the current check, including authenticated forwarding, direct traffic and clients without Fetch Metadata. Omit the absent section from serialized settings, including config blobs.
- Present: require exactly the two fields above. Reject unknown keys, incomplete pairs and equal origins. Use canonical serialized HTTPS origins with DNS hostnames: lowercase ASCII, no IPv4/IPv6 literals, underscores, credentials, whitespace, wildcard, trailing dot, path (including `/`), query or fragment. Omit default port 443; an explicit non-default port is part of the origin. Reject zero, empty and invalid ports (including leading zeros). Validate the written value against the parsed origin serialization and DNS-hostname rules so URL normalization cannot silently discard extra syntax.
- Apply the forwarder's publisher-domain rule to the **public hostname**: equal to `publisher.domain` or a subdomain at a label boundary, case-insensitively. This bounds configuration, not request matching. The transport may be a sibling outside that subtree, as in the example. Neither field is a pattern or a list.
- Reject simultaneous `[trusted_forwarder]` and `[fronted_consent_origin]` at settings validation, including during `ts config validate` and `ts config push` where `trusted_forwarder.shared_secret` holds a secret-store key name. The authenticated forwarder can replace the transport in `RequestInfo`; silently switching to browser metadata on a failed credential would defeat the operator's choice of authentication. `[trusted_client_ip]` is independent.

Opt in only if this deployment serves this endpoint for one public origin. The mapping is exclusive even on aliases. A deployment that must also accept direct consent updates on the Compute domain cannot use this mode.

## Request contract

Keep the method check first (`405`, `Allow: POST` for other methods reaching preparation). With the section present, evaluate and require **all** of the following in order before reading the body:

1. The existing origin resolver succeeds with `RequestOriginSource::Ingress`, and its normalized scheme, host and effective port match `transport`. A missing ingress, Host/URI fallback, adapter fallback or forwarded origin cannot satisfy this rule. Ingress describes the receiving service, not the identity of its caller.
2. Exactly one `Origin` field is visible to core and its bytes equal the configured canonical `public` value. No lists, `null`, partial matches or parsing a URL down to its origin.
3. Exactly one `Sec-Fetch-Site` field is visible to core and its bytes equal `same-origin`. Missing, malformed, repeated, comma-joined, `same-site`, `none` and `cross-site` values fail. Do not substitute `Referer`, `X-Forwarded-Host`, a custom JS header or a default for legacy clients.

On failure return the existing empty private, non-cacheable `403`, without cookie changes, body polling or identity work. Never retry the normal check. Keep the existing `same_origin` rejection log line unchanged when the section is absent (and on `POST /_ts/api/v1/ec`). When the section is present, log one `info` line on target `trusted_server::same_origin` with `policy=fronted_consent_origin`, `path=/_ts/consent`, `source=<ingress|runtime|host|forwarder|->`, and a deterministic fixed `reason` matching the first failed check: `missing_ingress`, `transport_mismatch`, `public_origin_mismatch`, or `invalid_fetch_site`. Never log received header values (including `Origin`, `Sec-Fetch-Site`, or caller-supplied `Host` when `source=host`), payload, credentials or identifiers. Do not log successes per request.

### Browser examples with the mapping enabled

All examples reach `https://ts.example.com` at ingress unless noted. The first row is the only one that proceeds to body validation.

| Page               | Browser destination                           | Fetch site    | Outcome                                                          |
| ------------------ | --------------------------------------------- | ------------- | ---------------------------------------------------------------- |
| `www.example.com`  | `www.example.com`                             | `same-origin` | Proceed                                                          |
| `www.example.com`  | `ts.example.com` directly                     | `same-site`   | Reject: browser crossed origins                                  |
| `ts.example.com`   | `ts.example.com` directly                     | `same-origin` | Reject: wrong page, even though normal origin equality holds     |
| `ts.example.com`   | `www.example.com`                             | `same-site`   | Reject: wrong page; the old diagnostic probe must no longer pass |
| `news.example.com` | `news.example.com` routed to the same service | `same-origin` | Reject: unconfigured page                                        |
| `www.example.com`  | `www.example.com`                             | absent        | Reject: relationship unknown                                     |
| `www.example.com`  | `www.example.com` via a different ingress     | `same-origin` | Reject: wrong transport                                          |

[Fetch Metadata §§2.3 and 4](https://www.w3.org/TR/fetch-metadata/) define the browser's request relationship and restrict script control of `Sec-` headers. Sibling hosts are not the same origin. An exact `Origin` alone identifies the initiating page but not the browser destination. `Sec-Fetch-Site` alone does not identify the page. Together they address browser cross-origin requests **only if intermediaries preserve both**. A non-browser client can supply both values, and the server cannot distinguish that client from the CDN by this check. This is not evidence of a particular forwarding hop, user identity or a consent decision.

## Boundaries and effects

- Put policy selection in the consent preparation path in `crates/trusted-server-core/src/ec/consent_update.rs`. `IdentityApp` owns settings; its original `prepare_consent_update` was an associated function with no settings argument. Use an instance method and pass only the optional mapping into preparation. Keep the ordinary `same_origin` behavior for `ec/app/route.rs::prepare_snapshot` (`POST /_ts/api/v1/ec`). Do not select policy by inspecting a URI inside a shared helper.
- Fastly, Axum, Cloudflare and Spin call preparation in their respective `src/app.rs`. All four use the same policy. None may synthesize missing ingress or Fetch Metadata:
  - **Fastly** (`edgezero-adapter-fastly`) captures HTTPS `RequestIngress` (`OriginSource::RuntimeUri`) on client HTTPS requests and retains the full EC identity lifecycle. This is the primary production target for this mode.
  - **Cloudflare** (`edgezero-adapter-cloudflare`) captures HTTPS `RequestIngress` (`OriginSource::RuntimeUri`) from the Worker request URL and reserves `/_ts/consent` without an EC graph: an admitted `{}` returns `400`, and an admitted valid snapshot still receives `503`, not a false acknowledgement.
  - **Axum** (`edgezero-adapter-axum`) retains the native EC identity lifecycle, but its managed listener binds plain HTTP and hardcodes `http` in `RequestIngress` (`OriginSource::TransportBinding`), never `https`. A running Axum deployment behind a TLS terminator therefore rejects mapped HTTPS requests with `403` and must use `[trusted_forwarder]` instead.
  - **Spin** (`edgezero-adapter-spin`) populates `RequestIngress` only when the incoming URI carries an absolute scheme and authority; Spin's path-only WASI HTTP URI plus `spin-full-url` populates `RuntimeRequestOrigin` (`RequestOriginSource::AdapterRuntime`) instead, so those requests fail closed with `403` under this mapping. Even with an absolute HTTPS `RequestIngress`, Spin has no EC graph and returns `503` for a valid snapshot.
- Keep `RequestInfo`, ingress capture, proxy behavior, trace actions, creative and page URL generation, CORS and cookie scope unchanged. Do not turn the configured page into a trusted request origin for other consumers.
- This is an admission change for **all** snapshots, not a new interpretation of GPP or a withdrawal-only exception. An admitted `{}` still returns `400`. A valid withdrawal with a held EC and successful reconciliation must return `204`, expire `ts-ec` and leave the stored revocation in place. Preserve `503` for unavailable storage or failed reconciliation. No new identity creation, consent inference or data disclosure. An unsupported browser or stripped header can prevent a withdrawal from being recorded; that is a rollout blocker, not a reason to relax the check.

## Proof and rollout

1. Prove the three requirements independently in core and at the Fastly router. Include a request that would pass the default rule but must fail here. Verify rejected requests leave a seeded row live with no cookie mutation, and verify expiry and persisted revocation separately on success. Keep the existing direct and authenticated-forwarder tests. Exercise the unchanged EC API with the mapping enabled.
2. Use two HTTPS origins and a controlled proxy that changes only the upstream authority as the CDN does. Drive a real browser without injecting either browser header. Because local Axum and Viceroy listen on plain HTTP and do not emit HTTPS `RequestIngress`, terminate TLS in the test harness (supplying HTTPS `RequestIngress` from the TLS listener into the router) or use an approved HTTPS staging service; never substitute a plain-HTTP `Host` fallback. Verify the relative POST works, the direct transport page fails, and an omitted Fetch Metadata field fails. Do not count a CORS preflight rejection as a server-side POST result.
3. With operator approval, deploy supporting binaries and config tooling first, with the section absent. Verify the expected ingress and that the intended browsers' headers survive the actual chain using approved receiving-side observations or a mapped staging canary. Keep deployment details private. Do not enable broadly without that evidence.
4. On the canary, send `{}` to the relative path from the public page without an EC and check `X-TS-Version` on each reply (a response without `X-TS-Version` is inconclusive and may come from a fronting rule or WAF). Expect `403` before enablement and `400` after it. Confirm direct transport-page rejection and then exercise a real withdrawal with a controlled identity; verify `204`, expiry and stored revocation. Neither a `400` nor a local test closes #1789. If verification fails, restore the previous config and use authenticated forwarding where needed.
5. Remove the section and verify the previous config is active **before** rolling back binaries or tooling. Older `Settings` readers reject unknown fields. Removing the mapping alone restores the original failure on an unmodified fronted deployment.

## Review log

- Round 1 (Gemini 4 Neon): verified ingress capture against EdgeZero v1.1.0. Documented where Axum and Spin lack HTTPS ingress, kept caller headers out of mapped logs, and corrected the config validation, EC API test and canary checks.
- Round 2 (Gemini 4 Neon): no blocking findings in the spec. Corrected the Axum browser fixture in plan task 5: the test router needs an outbound client or explicit services to reach consent preparation.
