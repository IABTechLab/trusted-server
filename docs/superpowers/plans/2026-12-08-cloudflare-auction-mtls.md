# Cloudflare auction mTLS implementation plan

Enable the existing auction provider setting through the Cloudflare Worker and
CLI and verify client certificate presentation at the bidder.

1. Add CLI config acceptance tests for Cloudflare HTTPS and HTTP auction
   providers. Preserve rejection tests for EC identity providers and Spin.
2. Add an mTLS-only target validation type in
   `crates/trusted-server-cli/src/checked_app_config.rs` and wire it into
   both config commands in `crates/trusted-server-cli/src/run.rs`.
3. Pin the Cloudflare-capable EdgeZero revision across the workspace and
   lockfile. Expose the baked manifest in
   `crates/trusted-server-adapter-cloudflare/src/app.rs` and allow the
   compiled auction plan through startup validation.
4. Run the Worker against two TLS client identities, a plain bidder and
   isolated listeners for the missing-binding and denied-host controls.
   Verify selected certificate, bid attribution and zero anonymous attempts.
5. Extend the mTLS guide and references with binding names, provisioning,
   rollout, rotation and operator verification. Run adapter and CLI tests,
   lint, format checks and the applicable CI gates.
