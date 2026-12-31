# Cloudflare Workers deployment

The Cloudflare adapter runs the shared Trusted Server router in a Worker. The
current runtime requires an explicit local or deployment-time bridge from the
config that `ts config push` writes into KV to the nested
`TRUSTED_SERVER_CONFIG` variable consumed at startup.

## Support status

See the [adapter-support matrix](./api-reference#adapter-and-startup-support)
for release status, provider fan-out, and request handling, and the
[operational response contract](./api-reference#operational-probe-contract)
for liveness, readiness, and startup-failure responses.

Cloudflare supports multiple auction providers. GET/HEAD `/health` and `/ready` are local probes after Worker and SDK
application dispatch begins. Caught initialization failures preserve liveness
and make readiness and ordinary routes unavailable. See the
[operational response contract](./api-reference#operational-probe-contract).

The Worker initializes EdgeZero's log backend before building the router for
that fetch. Trusted Server installs no logger of its own. Logs go to the Workers
console, which `wrangler dev` prints and `wrangler tail` streams from a deployed
Worker. The `EDGEZERO__LOGGING__LEVEL` Worker variable defaults to `info`, so
the startup report and every warning are logged. EdgeZero's own startup
warnings, under the `edgezero::boot` target, stay at `warn` whatever the level. Caught Trusted Server initialization errors use that boot
target too, so they remain visible with ordinary logging Off.

## Verify the complete local handoff

Install the Wrangler version pinned in `.tool-versions` and make sure
`openssl` is available for the local HTTPS partner fixture. Then run:

```bash
./scripts/smoke-cloudflare.sh
```

The smoke refuses an absent pin or a different Wrangler executable. It creates
an isolated Worker manifest, copies the tool version declarations into its
temporary workspace so Node and Wrangler shims retain their selected versions,
maps the EdgeZero config store to `TRUSTED_SERVER_KV`, and runs
`ts config push --adapter cloudflare --local`.
It reads `trusted_server_config` back with `wrangler kv key get` using both the
explicit binding and local mode. The returned envelope becomes the string
value of `app_config` in a JSON object; that outer JSON is assigned to the
`TRUSTED_SERVER_CONFIG` Worker variable. This double encoding is required by
the current startup reader.

The generated local Wrangler files define `handler_password`,
`publisher_proxy_secret`, and `ec_passphrase` separately. The smoke launches
`wrangler dev` once without the config binding and once for each omitted
secret. Each case requires a 503 response and verifies the exact missing
binding against Wrangler's runtime binding inventory. The positive publisher
request must return 200, include the stub-origin sentinel, rewrite its origin
URL to the Worker listener, and omit the original URL.

The exit trap stops Wrangler, the stub origin and the local partner, then
removes the isolated stores, temporary certificate, generated manifests,
response captures and logs. It does not modify the checked-in manifests.

The smoke also checks malformed envelopes and invalid settings in a valid
config envelope, fixed GET/HEAD probe responses, anonymous probes under a
catch-all auth rule, and an ordinary protected-route challenge. Positive starts
wait for `/ready`; negative starts wait for liveness or transport. Probe calls
must leave origin counters unchanged; the final publisher control must reach
the origin. See the [operational response contract](./api-reference#operational-probe-contract)
for the shared assertions.

The identity cases distinguish storage being off from an explicitly selected
store whose shard binding is missing. With SQLite Durable Objects configured,
the smoke checks that an unknown country prevents issuance, then reads
an eligible visitor's new EC back by authenticated admin lookup. A local
HTTPS pull-sync partner withholds its UID until the browser has received
the replay response. The smoke verifies that the UID reaches the record
before the next test navigation, then withdraws consent and checks that
replay cannot revive the old identity.
These are local Worker checks, not hosted qualification.

## Configure a deployed Worker

Local `[vars]` are only for the isolated smoke. For a deployed Worker, obtain
the validated envelope from the target KV namespace, construct the same nested
`TRUSTED_SERVER_CONFIG` JSON, and configure it in the deployment environment.
Store the three credential values with `wrangler secret put
handler_password`, `wrangler secret put publisher_proxy_secret`, and `wrangler
secret put ec_passphrase`; do not commit them to a Wrangler manifest. If you
opt into identity, also prepare the Durable Object binding below.

A successful `ts config push` alone does not configure this runtime: startup
reads only the `TRUSTED_SERVER_CONFIG` variable, never a KV namespace. The
local smoke's isolated namespace is removed when it exits.

### Deploy without records

Omitting `[ec.storage]` disables identity persistence at runtime. It does
**not** remove the Durable Object migration from the checked-in Wrangler
manifests. Both local and cloud `ts provision` use the portable `[stores.kv]`
declaration in `edgezero.toml`, not the application setting.

For a config-only Worker that has never applied the migration, keep the
configuration KV namespace. Omit the `EDGEZERO_RECORD_SHARDS` binding and
`edgezero-records-v1` migration from your deployment manifest. Check the
manifest again after provisioning: deploying those entries applies the
migration even when EC storage is off.

## Opt into identity persistence

Add an explicit record selection to the application config before validating
and publishing it:

```toml
[ec.storage]
provider = "records"
store = "trusted_server_kv"
```

`trusted_server_kv` is the logical EC store declared in `edgezero.toml`.
EdgeZero provisions a SQLite Durable Object namespace for application records,
separate from the Workers KV namespace that stages configuration. The latter
may be named `TRUSTED_SERVER_KV` in the Wrangler manifest; it is **not** the
EC record backend. Continue to hand off the published envelope through
`TRUSTED_SERVER_CONFIG` and resolve secret references from Worker secrets.

For local development, preview the changes with
`ts provision --adapter cloudflare --local --dry-run`, then omit `--dry-run`
to write them. For a deployed Worker, verify its Wrangler configuration includes the
`EDGEZERO_RECORD_SHARDS` Durable Object binding to `EdgeZeroRecordShard` and
EdgeZero's `edgezero-records-v1` SQLite class migration. The Worker bundle
must export that class. Deploy the binding and migration before activating
the records configuration. Cloudflare cannot roll back across this migration;
see [EdgeZero's rollout guidance](https://github.com/IABTechLab/edgezero/blob/bb28b1a4d73680384faa2d32a6c850a5f4280fe6/docs/guide/adapters/cloudflare.md#upgrading-from-workers-kv).
Provisioning does not move data from Workers KV. To disable identity after
migration, omit `[ec.storage]` and deploy a new version that retains the
binding, class export and migration history. Alternatively, switch traffic
back to a separate prior Worker.

Enable identity only on direct Cloudflare ingress where Cloudflare sets
`CF-IPCountry`. The adapter uses that header for consent decisions. Do not
accept traffic from untrusted service bindings or proxies that can choose
the country. Missing or unknown country prevents new EC issuance. The
strict browser gate also rejects requests without trusted JA4 evidence.
The supplied Worker does not enable EdgeZero's direct-ingress JA4 capture,
so strict mode prevents new EC issuance with this setup.

Omit `[ec.storage]` to serve without an identity graph or shard binding. The
Worker does not advertise browser consent sync in this mode. The starter's
`[ec.storage]` with only `store` is Fastly shorthand: Cloudflare logs a warning
and still runs without EC storage. Explicit `provider = "fastly"` and legacy
`ec.ec_store` are rejected. An undeclared store
ID or invalid provider configuration fails application initialization. If a
selected record store cannot be prepared (for example, the Durable Object
binding is missing), EdgeZero rejects dispatch before routing. Even probes
can fail in that case. The Worker never falls back to KV or serves the request
without the selected store.

With records configured, eligible requests use the shared EC lifecycle,
including configured identity providers and consent withdrawal. Cloudflare
accepts the settings for partner batch, pull-sync and provider lookup rate
limits but does not enforce them. Apply those limits at the deployment edge.

## Runtime stores

- **Generic runtime KV is unavailable.** `RuntimeServices::kv_store()` answers
  `KvError::Unavailable`; the EC lifecycle accesses only its selected record
  store. Workers KV remains the config publication target, not application
  record storage.
- **Request-time config is unsupported.** Request signing therefore cannot
  read its metadata: `/.well-known/trusted-server.json` answers the shared
  `500`, `/verify-signature` answers `200` with `verified: false`, and a Worker
  started with `request_signing.enabled = true` cannot sign outbound auction
  requests. DataDome IP CIDR bypass lists from a config store are unavailable
  too.
- **EC lookup requires the configured record store.** Admin lookup is
  read-only and requires configured authentication. The `/_ts/admin/eids`
  diagnostic needs no store.
- **Signing-key rotation is unsupported.** It requires Fastly's
  key-management stores.

See the [store inventory](./edgezero#store-inventory) for every store each
adapter reads.
Forwarded client-IP headers are sanitized, but `[trusted_client_ip]` is not
resolved. See the [API reference](./api-reference) for route-level behavior.

Compare the [Fastly](./fastly), [Spin](./spin), and [Axum](./axum-dev)
adapter journeys.
