# trusted-server-adapter-cloudflare

Cloudflare Workers adapter for Trusted Server. Production code targets
`wasm32-unknown-unknown` with the `cloudflare` feature; native builds exist for
adapter tests and deliberately exclude the Workers entry point.

The crate translates Worker requests and responses, registers the shared
router, and implements Cloudflare-specific secret access. The current
runtime does not open the KV config value written by `ts config push`; startup
instead consumes the nested `TRUSTED_SERVER_CONFIG` variable bridge. It also
has no request-time config store, and generic runtime KV is unavailable.
Selecting `provider = "records"` and `store = "trusted_server_kv"` in
`[ec.storage]` connects the shared identity app to EdgeZero's SQLite Durable
Objects. Without that selection the Worker runs without an identity graph.
Multi-provider auctions fan out as one EdgeZero request batch. Workers rewrites
the inbound `Accept-Encoding`, so the publisher origin request decodes the
origin body and serves identity bytes.
Its `/health`, `/ready`, and startup-failure responses follow the shared
[operational probe contract](../../docs/guide/api-reference.md#operational-probe-contract).

Build and test from the repository root:

```bash
cargo build-cloudflare
cargo test-cloudflare
```

Run `./scripts/smoke-cloudflare.sh` for local Wrangler checks of the config
handoff, identity persistence, after-response writes and withdrawal.
The [Cloudflare deployment guide](../../docs/guide/cloudflare.md) documents the
required double encoding, secret bindings, failure cases, and cleanup. Keep
portable request behavior in
[`trusted-server-core`](../trusted-server-core/README.md).
