# Cloudflare Workers deployment

The Cloudflare adapter runs the shared Trusted Server router in a Worker. The
current runtime requires an explicit local or deployment-time bridge from the
config that `ts config push` writes into KV to the nested
`TRUSTED_SERVER_CONFIG` variable consumed at startup.

## Support status

| Adapter      | Release status | Liveness | Startup failure | Readiness (ready/failed) | Provider fan-out | Trusted-client-IP handling | Request normalization |
| ------------ | -------------- | -------- | --------------- | ------------------------ | ---------------- | -------------------------- | --------------------- |
| `cloudflare` | development    | `200`    | `503`           | `200` / `503`            | multiple         | outermost sanitize         | none                  |

This row is the canonical status summary. Cloudflare supports multiple auction
providers. GET/HEAD `/health` and `/ready` are local probes after Worker and SDK
application dispatch begins. Caught initialization failures preserve liveness
and make readiness and ordinary routes unavailable. See the
[operational response contract](./api-reference#operational-probe-contract).

EdgeZero's Cloudflare `run_app` installs the log backend, and Trusted Server
installs none of its own. Records go to the Workers console, which `wrangler
dev` prints and `wrangler tail` streams from a deployed Worker. The level comes
from the `EDGEZERO__LOGGING__LEVEL` Worker variable and defaults to `info`, so
the startup report and every warning are logged. EdgeZero's own startup
warnings, under the `edgezero::boot` target, stay at `warn` whatever the level.

## Verify the complete local handoff

Install the Wrangler version pinned in `.tool-versions`, then run:

```bash
./scripts/smoke-cloudflare.sh
```

The smoke refuses an absent pin or a different Wrangler executable. It creates
an isolated Worker manifest, copies the tool version declarations into its
temporary workspace so Node and Wrangler shims retain their selected versions,
maps the EdgeZero config store to `TRUSTED_SERVER_RUNTIME_KV`, and runs `ts config push --adapter cloudflare --local`.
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

The exit trap stops Wrangler and the stub origin and removes the isolated KV,
generated Wrangler manifests, response captures, and logs. It does not modify
the checked-in manifests.

The smoke also checks malformed envelopes and invalid settings in a valid
config envelope, fixed GET/HEAD probe responses, anonymous probes under a
catch-all auth rule, and an ordinary protected-route challenge. Positive starts
wait for `/ready`; negative starts wait for liveness or transport. Probe calls
must leave origin counters unchanged; the final publisher control must reach
the origin. See the [operational response contract](./api-reference#operational-probe-contract)
for the shared assertions.

## Configure a deployed Worker

From the repository root, preview namespace provisioning with the selector for
the binding the Worker opens:

```bash
export EDGEZERO__STORES__KV__TRUSTED_SERVER_RUNTIME_KV__NAME=TRUSTED_SERVER_RUNTIME_KV
ts provision --adapter cloudflare --dry-run
```

After inspecting the preview, repeat the command without `--dry-run` to
provision. Keep the selector when provisioning this runtime KV store. The
unified `edgezero.toml` declares its logical ID as
`trusted_server_runtime_kv`; without the selector the CLI provisions that
lowercase binding, which the Worker does not open. The adapter's reference
`cloudflare.toml` is not the manifest that `ts provision` loads, so its
uppercase mapping does not set this CLI default.

App-config staging remains in the separate `trusted_server_config` namespace.
It is neither the runtime KV binding nor the startup variable described below.
Do not map both logical stores to `TRUSTED_SERVER_RUNTIME_KV` when provisioning
a deployed Worker.

Local `[vars]` are only for the isolated smoke. For a deployed Worker, obtain
the validated envelope from the target KV namespace, construct the same nested
`TRUSTED_SERVER_CONFIG` JSON, and configure it in the deployment environment.
Store the three credential values with `wrangler secret put
handler_password`, `wrangler secret put publisher_proxy_secret`, and `wrangler
secret put ec_passphrase`; do not commit them to a Wrangler manifest. Deploy
only after all four bindings are present.

A successful `ts config push` alone does not configure this runtime: startup
reads only the `TRUSTED_SERVER_CONFIG` variable, never a KV namespace. Push
deployment config to a namespace other than `TRUSTED_SERVER_RUNTIME_KV`, which holds
runtime KV data. The local smoke's isolated namespace is removed when it
exits.

## Runtime stores

- **Generic runtime KV.** The Worker opens the `TRUSTED_SERVER_RUNTIME_KV` namespace
  binding for each request and hands it to features through
  `RuntimeServices::kv_store()`. Without the binding, KV operations answer
  `KvError::Unavailable`, a warning is logged once per isolate, and every
  route is still served.
- **Request-time config is unsupported.** Request signing therefore cannot
  read its metadata: `/.well-known/trusted-server.json` answers the shared
  `500`, `/verify-signature` answers `200` with `verified: false`, and a Worker
  started with `request_signing.enabled = true` cannot sign outbound auction
  requests. DataDome IP CIDR bypass lists from a config store are unavailable
  too.
- **EC lookup and key rotation are unsupported.** They need the EC record
  store and the key-management stores, which this adapter does not provide.
  The read-only `/_ts/admin/eids` diagnostic remains available.

See the [store inventory](./edgezero#store-inventory) for every store each
adapter reads.
Forwarded client-IP headers are sanitized, but `[trusted_client_ip]` is not
resolved. See the [API reference](./api-reference) for route-level behavior.

Compare the [Fastly](./fastly), [Spin](./spin), and [Axum](./axum-dev)
adapter journeys.
