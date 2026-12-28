# trusted-server-adapter-spin

Experimental Fermyon Spin adapter for Trusted Server. The component targets
`wasm32-wasip1` with the `spin` feature; native builds exercise route and
platform tests.

The crate maps Spin HTTP, variables, and the `default` key-value store into the
shared runtime. Its `/health`, `/ready`, and startup-failure responses follow the
shared [operational probe contract](../../docs/guide/api-reference.md#operational-probe-contract).
Multi-provider auctions fan out as one EdgeZero request batch.
Request-time config and legacy signing metadata read the `default` label.
[Operator-managed signing](../../docs/guide/key-rotation.md) instead uses a single secret variable. Generic runtime KV is unavailable.
EdgeZero's Spin client cannot override the outbound `Host`, so the adapter
ignores `publisher.origin_host_header_override` and logs a warning. EdgeZero's
Spin `run_app` installs the log backend, which writes to the component's stderr
at `EDGEZERO__LOGGING__LEVEL` (default `info`); the adapter installs none of
its own. The entry point uses `anyhow::Result` only because the EdgeZero Spin
FFI requires that type.

Build and test from the repository root:

```bash
cargo build --package trusted-server-adapter-spin --target wasm32-wasip1 --features spin --release
cargo test-spin
```

Run `./scripts/smoke-spin.sh` for the isolated config, encoded-secret, failure,
and publisher-response checks. See the
[Spin deployment guide](../../docs/guide/spin.md) for the exact local-store
mapping and operational limitations.
