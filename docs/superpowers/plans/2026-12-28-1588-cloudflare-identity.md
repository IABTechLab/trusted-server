# Cloudflare identity implementation plan

[Design](../specs/2026-12-28-1588-cloudflare-identity-design.md) ·
[Trusted Server #1588](https://github.com/IABTechLab/trusted-server/issues/1588)

Start from Trusted Server `1b263de46`. Paths below are relative to the repo;
`cloudflare/` denotes `crates/trusted-server-adapter-cloudflare/`. Keep
each change testable without a Cloudflare account.

## 1. Establish the EdgeZero baseline

- [x] In `Cargo.toml` move the workspace EdgeZero dependencies together to a
      release containing [#615](https://github.com/IABTechLab/edgezero/pull/615).
      If unreleased, develop against `bb28b1a4d73680384faa2d32a6c850a5f4280fe6`
      using a temporary exact revision. Align the mirrored dependency pins
      where needed and update `Cargo.lock`. Keep one EdgeZero revision.
- [x] Run `cargo check-cloudflare` and `cargo test-cloudflare`. Verify
      the pinned `worker-build --release` produces the Worker bundle. Separate
      dependency or worker-build failures from identity failures. The dependency
      update spans the workspace: compare `cargo check-axum`, `cargo check-fastly`
      and `cargo check-spin` at this point if the update affects those targets.
- [x] Read the pinned EdgeZero Cloudflare adapter guide and records fixture.
      Check that the bundled Worker exposes `EdgeZeroRecordShard` and that
      local provision supplies `EDGEZERO_RECORD_SHARDS` and the SQLite
      migration. Keep Workers KV for configuration, not application rows.
      Do not duplicate EdgeZero's shard implementation or provisioning code.

## 2. Enable explicit storage and provider configuration

- [x] Extend `crates/trusted-server-core/tests/ec_storage_config.rs` first.
      Change `Ec::resolve_storage` in `crates/trusted-server-core/src/ec/storage.rs`
      to accept explicit records on Cloudflare. Keep omission, providerless
      shorthand, explicit Fastly and legacy cases distinct. Preserve Spin.
- [x] In `crates/trusted-server-cli/src/checked_app_config.rs`, change Cloudflare
      from `Neither` to provider support without auction mTLS. Check the
      `run.rs` dispatch and tests for validate, diff and push. Include a valid
      provider with explicit records, invalid providers and rejected auction
      mTLS. Keep providerless shorthand inactive, not a new CLI rejection.
      Do not extend this into general adapter validation.
- [x] Add `trusted-server-identity-providers` to `cloudflare/Cargo.toml`.
      Replace the runtime provider rejection with the shared provider builder;
      retain auction mTLS rejection. Update unsupported-provider expectations
      and check the Wasm target early, including provider dependencies.
- [x] Run `cargo test -p trusted-server-core --test ec_storage_config`,
      `cargo test -p trusted-server-cli --tests`, `cargo test-cloudflare` and
      `cargo check-cloudflare`.

## 3. Build and bind one app per fetch

- [x] In `cloudflare/src/lib.rs` and `cloudflare/src/app.rs`, replace the config and
      `Env` set-once thread locals with explicit invocation inputs. Keep the
      envelope parser, current secret resolution, and caught startup-failure
      router. Update `cloudflare/tests/runtime/stores.rs` too: its entry point
      calls both setters. Have its application branch use the production fetch
      path, keeping its store fixture separate. Never log secret values.
- [x] Build the router from these settings. EdgeZero's `Hooks::routes()`
      takes no `Env`; use `App::from_router` and `dispatch_app` for the
      invocation, not a retained app. Unlike `run_app`, `dispatch_app` does
      not initialize logging. Call EdgeZero's `init_logger` with the resolved
      level before assembly. Preserve platform metadata, edge policies,
      admission, egress, probe and trace behavior.
- [x] Select record-enabled or no-record assembly **before** dispatch.
      Validate the selected ID against the single declared EC store
      (`trusted_server_kv`), not the first available binding. Use the same
      logical ID for static KV metadata and `require_record_store`. Choose
      matching hooks for `from_router` and `dispatch_app`; share name,
      manifest, policies and non-EC declarations. Only the enabled hooks
      require the EC layout during `configure`, before EdgeZero seals it.
      Dispatch the no-store and caught startup-failure routers without the
      record requirement so bad settings cannot be masked by a missing
      Durable Object binding.
- [x] Close the timing gap between router construction and request binding.
      The core mounts capture an `Arc<IdentityApp>` before the request has
      a registry. Use `LazyRecordEcKvStore` over an invocation-local
      `Arc<OnceLock<KvHandle>>` shared by the opener and binding middleware.
      Keep `SanitizeRequestMiddleware` first and preserve response headers
      and auth. Populate the slot from `ctx.kv_store(id)` before filters,
      mounted handlers or any identity operation. A missing required handle
      is an error. Clone the handle, never take it. The first open caches
      even a failure, so nothing may open the store before this step.
      `RecordEcKvStore::new` checks the EC layout on open. Do not implement
      another `EcKvStore` or share the slot across fetches.
- [x] Pass providers, the selected record service and explicit `NoRateLimit`
      to `IdentityApp::build`. Keep `with_identity_graph_available` consistent
      with real storage and consent finalization. Use the current request's
      outbound client and trusted ingress signals in `cloudflare/src/platform.rs`.
      Do not capture a client before EdgeZero attaches its client policy.
      Reuse EdgeZero functionality where equivalent; don't redesign config
      delivery or unrelated platform code.

## 4. Connect the shared lifecycle

- [x] Use `crates/trusted-server-adapter-axum/src/app.rs` as the route map and
      `crates/trusted-server-core/src/ec/app/` as the implementation. Replace
      the consent-only path in `cloudflare/src/app.rs`. Read identity inputs
      once, apply opt-outs, carry request filter effects and retain the
      after-response handle before consuming the request. Preserve Cloudflare's
      publisher decoding, body limits and response ownership.
- [x] For publisher navigations use core navigation eligibility and provider
      preparation. Dispatch page lookups alongside origin work, collect
      eligible results, apply effects and finalize once before release.
      Include local filter responses and handled errors in withdrawal
      finalization. Never treat an unknown reserved route as a navigation.
- [x] Keep the shared EC and admin mounts. Route prepared consent updates
      through finalization instead of returning early. Switch identify from
      the unavailable stub to the shared handler; cover batch sync and admin
      lookup with and without storage. Preserve method handling and local
      fallback denials. Keep diagnostic reads outside the mutation lifecycle.
- [x] Replace `AuctionIdentity::default()` and missing graph/registry inputs
      for direct auctions, page bids (including the alias) and publisher
      auctions. Match core write eligibility, including the separate
      withdrawal path. Exercise persisted request-body EIDs on a later read.
- [x] Use `IdentityApp::schedule_after_response` with finalized context,
      permitted work, the request scheduler and that same request's outbound
      client. Construct outbound futures inside the scheduled task. The shared
      EC route already schedules its work. Do not double-register, add
      direct Worker scheduling or nest `block_on`.

## 5. Prove behavior through the adapter and Worker

- [x] Add a Cloudflare driver beside the adapter tests using
      `crates/trusted-server-core/src/test_support/identity_conformance.rs`.
      Follow the Axum/Fastly `identity_conformance.rs` drivers. Run every
      `Scenario::NAVIGATION_SCENARIOS` case synchronously with a fresh
      `RecordingStore`; call `Scenario::verify` outside an async executor.
      Drive the actual router, not core helpers alone.
      Check write-before-cookie ordering, write failure, unknown geo,
      missing/denied consent, subresources, returning visitors and JA4 cases.
- [x] Share native navigation, request, platform and observation fixtures in
      core, leaving ingress, binding and dispatch in each adapter. Represent
      Axum's buffered named routes directly with `EcRoute`.
- [x] Regress no-store sliding renewal with a valid EC and known country.
      Cover EC filter challenges and errors with a public cache override.
- [x] Test the actual lazy binding path separately from `RecordingStore`.
      Supply a test registry through request extensions. Check the mounted
      and publisher paths use the selected handle, and cover an undeclared
      ID, missing handle and wrong layout. Native tests don't exercise
      EdgeZero's Wasm dispatch.
- [x] Extend `cloudflare/tests/routes.rs` or the driver with a capturing
      origin and deterministic providers. Cover valid and rejected EC calls,
      consent grant and withdrawal, delayed provider completion after
      withdrawal, provider deadlines, SharedID opt-out and configured storage,
      mirror filtering, redirects, multiple cookie headers and cache privacy.
      Check reserved routes do not mint on unknown paths, admin reads require
      configured auth and do not mutate, and no partner or snapshot request
      reaches origin. Verify allowed IDs persist and disallowed IDs are not
      exposed. A failed authoritative withdrawal must return 503 and expire
      the cookie. Exercise withdrawal on a handled error and reject a stale
      follow-up after withdrawal; control completion rather than sleeping.
      Assert a permitted EC-route task is registered only once.
- [x] Extend `scripts/smoke-cloudflare.sh` using its temporary manifests,
      local config handoff and stub publisher. Use the same Wasm bundle
      with both the prebuilt CI and ordinary Wrangler manifest conventions:
      no storage without a shard binding must serve; explicit records without
      that binding must fail before routing (5xx, no cookie or origin call);
      explicit records with the provisioned SQLite binding must work.
- [x] Check unknown country denies creation, then use known geo and an eligible
      browser request. Extract `ts-ec`, read the record through authenticated
      admin lookup on a second request and replay the cookie. With a local
      provider, verify a permitted follow-up reached SQLite **after response
      handoff and before the next test navigation**. This exercises the real
      scheduler and handle lifetime. Then withdraw and check expiry and no usable old
      identity, allowing a stored tombstone. No live partners or hosted account.
- [x] In the Worker fixture exercise overlapping fetches with different
      config and secret inputs in one isolate, and a valid fetch after failed
      initialization. Assert distinct observable outcomes without printing
      secrets. Restarting Wrangler between cases does not prove isolation.
- [x] Run `cargo test-cloudflare`, `cargo check-cloudflare`,
      `cargo clippy-cloudflare`, `cargo clippy-cloudflare-wasm` and
      `./scripts/smoke-cloudflare.sh`. For shared changes run the affected
      core, Axum, Fastly and Spin tests using the repository's target aliases.
      Run `cargo fmt --all -- --check` and applicable repository checks.

## 6. Document and hand off

- [x] Update `docs/guide/cloudflare.md`, `edgezero.md`, `api-reference.md`,
      `native-ec-persistence.md` and related examples that describe Cloudflare
      as unsupported. Explain opt-in, configuration versus application storage,
      the unchanged startup handoff and unenforced rate limits. Check docs
      formatting with `cd docs && npm run format`.
- [ ] Before merge, replace any temporary revision with the release tag
      containing #615, refresh the lockfile and rerun affected checks on
      that state. Record any missing runtime evidence rather than claiming
      deployed parity. Review need not wait for a hosted deployment.
- [x] Open a separate SH-1 issue for retaining safe state across fetches
      without retaining request bindings: [#1942](https://github.com/IABTechLab/trusted-server/issues/1942),
      linked from #1588. No benchmarks or retention work in this change.
- [x] Reference #1942 in the PR description.
