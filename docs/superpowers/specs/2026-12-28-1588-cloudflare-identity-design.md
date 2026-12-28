# Server-side identity on Cloudflare Workers

[Trusted Server #1588](https://github.com/IABTechLab/trusted-server/issues/1588) ·
[Implementation plan](../plans/2026-12-28-1588-cloudflare-identity.md)

## Outcome

A Cloudflare Worker can run Trusted Server's shared identity lifecycle, including
the provider, SharedID, mirror and EC route work from [#1596](https://github.com/IABTechLab/trusted-server/issues/1596).
A browser must never receive a newly issued `ts-ec` without a confirmed backing
record. A withdrawal must not be acknowledged as persisted when it wasn't.
Identity decisions belong to core, not a second implementation in the Worker.

At Trusted Server `1b263de46`, Cloudflare builds `IdentityApp` without storage,
rejects enabled providers and handles consent updates outside EC finalization.
The CLI also rejects providers. [EdgeZero #615](https://github.com/IABTechLab/edgezero/pull/615)
supplies the missing Cloudflare storage capability, not the application wiring.
It merged after the pinned EdgeZero `v1.1.0`. Development can use the merged
revision; merge Trusted Server against a release tag containing #615.

## Configuration and ownership

Opt in with the existing portable configuration:

```toml
[ec.storage]
provider = "records"
store = "trusted_server_kv"
```

- With no storage selected, serve without a persistent identity graph. Do not
  require a Durable Object binding to serve this configuration. Preserve the
  existing no-store responses, never issue or renew an EC, and do not
  advertise browser identity sync.
- With explicit records, accept the EC store declared by the application
  (`trusted_server_kv` in `edgezero.toml`) and require `EcRecordLayout`.
  Invalid settings, providers or an undeclared ID use Trusted Server's
  startup-failure router: liveness stays up, readiness and ordinary routes
  return 503.
- A missing shard binding or incompatible record capability is different.
  EdgeZero opens and validates the registry during dispatch, before routing.
  Its error response can preempt even the probe handlers. Never retry the
  request without storage or use Workers KV as a substitute. A failed write
  on a valid store follows core's operation-specific failure path.
- Keep the providerless Fastly shorthand inactive on Cloudflare. Do not
  reinterpret legacy Fastly-only settings. Accept supported identity providers
  in Cloudflare CLI validation and serving code; do not enable auction mTLS or
  change Spin validation.

EdgeZero owns the SQLite Durable Objects, placement, conditional writes, expiry,
provisioning, Worker bindings, request dispatch and after-response scheduling.
Trusted Server supplies the logical store declaration, EC layout, application
settings, providers, routing and identity policy. Use the shared
`RecordEcKvStore`; do not implement another record backend. If a platform
capability is genuinely missing, demonstrate the failing case in EdgeZero
before proposing changes there. No new EdgeZero feature work is assumed.

## One invocation, one identity app

```mermaid
flowchart TD
    A[Read this fetch's configuration and secrets] --> B{EC storage selected?}
    B -->|No| C[Build and dispatch without a graph]
    B -->|Yes| D[Build identity app with lazy record access]
    D --> E[Declare EC layout before dispatch]
    E --> F[EdgeZero prepares and validates the request registry]
    F --> G[Supply the handle before any identity operation]
    G --> H[Run route and finalize required writes and cookies]
    H --> I[Return response]
    I --> J[EdgeZero runs permitted follow-up work]
```

Keep the current per-fetch build model. Read the current
`TRUSTED_SERVER_CONFIG` envelope and resolve its secret references from the
same invocation. Do not capture the first `Env`, settings or record handle
in isolate-wide state. Two overlapping fetches must not exchange bindings.
Continue to use the existing configuration handoff; direct startup from
the pushed config store belongs to [#1140](https://github.com/IABTechLab/trusted-server/issues/1140).

The ordering matters: EdgeZero seals record declarations during app construction
but exposes the prepared `KvHandle` on `RequestContext` during dispatch.
Declare the layout first, then supply that handle to the invocation's shared
identity app before any identity handler runs. All routes, including the admin
and EC routes mounted by core, must see the same store. Don't open a second
store from `Env` or put a request-specific graph in global state.

Use the existing `NoRateLimit` deployment model as on Axum. This does **not**
enforce partner batch, pull-sync or provider lookup limits. Document the gap
and external enforcement responsibility. Do not bypass core's browser,
consent, opt-out or provider eligibility checks. Missing trusted JA4 alone
does not bar a browser under the default lenient gate; the strict gate
requires trusted browser evidence and rejects missing JA4.

The existing Cloudflare platform bridge reads `CF-IPCountry`. Enable identity
only on direct Cloudflare ingress where Cloudflare controls this header.
Do not expose the Worker to untrusted callers through service bindings or
proxies that can supply their own country. Exercise an unknown country in
the Worker smoke: it must not authorize a new identity.

## Observable behavior

| Path                                         | Required result                                                                                                                                                                                                                                                                                                           |
| -------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Eligible document navigation                 | Create the record before releasing the cookie. Use shared provider deadlines and write-back rules for SharedID and mirror cookies. A returning reader keeps the existing EC when geo becomes unknown.                                                                                                                     |
| `/_ts/api/v1/ec`                             | Use the shared EC route, including origin and method checks, snapshot validation, permitted response IDs and cookie handling. No duplicate finalization. Filter challenges and errors must remain private and non-storable even with operator cache overrides.                                                            |
| `/_ts/consent`                               | Prepare the original snapshot before cookie rewriting. Run accepted updates through shared finalization. A successful withdrawal expires applicable cookies and makes the old identity unavailable; delayed writes cannot restore it. A failed authoritative withdrawal returns 503 and still expires the browser cookie. |
| `/auction`, page bids and publisher auctions | Pass the graph and partner registry to shared auction code. Persist eligible auction-body EIDs; do not expose disallowed IDs.                                                                                                                                                                                             |
| Identify, batch sync and admin lookup        | Serve locally against the same record. Without a store, keep the existing unsupported responses for store-dependent operations. Never forward credentials, snapshots or partner bodies to the publisher. Preserve read-only admin diagnostics.                                                                            |
| Other responses                              | No positive identity write-back on assets, redirects or unrelated APIs. Preserve core-generated expiries, cache privacy, independent `Set-Cookie` headers and withdrawal handling on finalized error paths.                                                                                                               |

Use the existing core provider coordinators for page work and eligible
after-response work, including pull sync. Only schedule follow-ups permitted
by finalization, via EdgeZero's after-response handle. A background write must
respect intervening withdrawal. Do not delay cookie-critical writes until
`waitUntil`, assume delivery of a background task, or block an async executor.
For ID-5, observe the completed follow-up in the record before replaying the
next test navigation. Scheduling does not order an immediately racing fetch
after that write; the reader may still see the earlier record.

## Proof and exclusions

Reuse the shared identity conformance scenarios and extend the existing
local Wrangler smoke with real SQLite Durable Objects. Check browser-visible
results **and** stored state, including a later request and withdrawal.
A hosted deployment, load testing and performance benchmarks are not required.

[Follow-up #1942](https://github.com/IABTechLab/trusted-server/issues/1942)
covers per-isolate application retention (SH-1). This work deliberately does not satisfy the build-once
criterion of #1588. Do not introduce caching or a second identity architecture
for it. No EC data migration, new consent policy, general CLI validation
rewrite ([#1828](https://github.com/IABTechLab/trusted-server/issues/1828)) or
unrelated adapter cleanup is included.

## Deployment order

Runtime opt-in and provisioning are separate. The checked-in Wrangler
manifests include the shard binding and migration. Both local and cloud
provisioning derive them from `[stores.kv]` in `edgezero.toml`, not from
`[ec.storage]`. Deploying those entries crosses the migration boundary even
if no request uses records.

- For a config-only Worker that has never applied the migration, keep the
  config KV namespace, omit the `EDGEZERO_RECORD_SHARDS` binding and
  `edgezero-records-v1` migration from the deployment manifest, and leave
  EC storage unset. Do not deploy the provisioned manifest unchanged.
- When enabling records, provision and deploy the binding, exported class
  and SQLite migration before activating the record configuration.
- Cloudflare cannot [roll back across this migration](https://github.com/IABTechLab/edgezero/blob/bb28b1a4d73680384faa2d32a6c850a5f4280fe6/docs/guide/adapters/cloudflare.md#upgrading-from-workers-kv).
  To back out, disable EC storage and fix forward while keeping the binding,
  class and migration history, or route traffic to a separate prior Worker.

## Review log

- Round 1 (Gemini 4 Neon): clarified binding order, initialization failures,
  invocation isolation and the sequence for observing background writes.
- Round 2 (GPT-6.2 Sol): specified the trusted ingress requirement and unknown
  country test, strict JA4 behavior, ID-5 ordering and the distinction between
  a SQLite class migration and migrating EC data.
- Round 3 (GPT-6.2 Sol): distinguished runtime opt-in from provisioning;
  documented config-only deployment and backout after a class migration.
- Round 4 (GPT-6.2 Sol): verified the updated deployment order and backout
  instructions against both Wrangler manifests. No blocking findings.
