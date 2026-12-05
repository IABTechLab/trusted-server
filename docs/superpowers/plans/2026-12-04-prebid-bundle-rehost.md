# Rehost publisher Prebid bundles implementation plan

- Spec: [Rehost publisher Prebid bundles](../specs/2026-12-04-prebid-bundle-rehost-design.md)
- Branch: `feat/prebid-bundle-rehost` from `origin/main` at `3a41515cc`

**Goal:** Replace the module-selecting generator with one command that packages a local, already-built Prebid file. Preserve its bytes. Install TS from the publisher's queue and remove the separate managed-mode shim.

Deliver this as one cutover. The order below gives small checks during development; none of the partial states are deployable. Use the clean branch, not the experiment's build-time queue switch, Rust environment overrides, capture paths or unpublished publisher assets. Use fictional inputs in tracked tests.

## 1. Package bytes in the CLI

**Files:** In `crates/trusted-server-cli`, `src/run.rs`, `src/prebid_bundle.rs`, `src/commands/pbs/inspect.rs` and `Cargo.toml`. Also `crates/trusted-server-js/src/lib.rs` and `Cargo.lock`.

- [ ] Lead with CLI tests for required `--from-bundle`, default `--out`, rejection of `--config`, a missing or invalid input, and a failed write. Assert the input and unrelated output files remain untouched. Keep tests that cover the `prebid server` command split. Remove only the old browser module-list fields from `prebid server inspect` and its tests; keep the local PBS and client-side bidder report.
- [ ] Replace the npm subprocess, typed module selection, registry checks and TOML writer in `prebid_bundle.rs` with a packager. Read the input as bytes. Use the embedded `prebid` TSJS asset and one protocol version constant shared by the server and CLI. Generate a fixed statement-terminated prelude that inlines the installer in the first queue callback, not as an evaluated string. Check for `libLoaded` or an unusable queue before enqueuing and report there. Put the exact publisher bytes after it.
- [ ] Hash the publisher bytes, shim and combined bytes. Include the CLI build's `TS_GIT_VERSION` in the prelude and v2 manifest. Write the content-addressed JS, then the manifest. Reuse the repository's atomic write conventions. Verify the suffix byte-for-byte, recompute SHA-256 and SRI from the file, and prove identical inputs produce identical artifacts. Check a built CLI can run from a temporary directory with no source tree or npm in its invocation environment.

**Check:** `cargo test --locked -p trusted-server-cli prebid_bundle`, plus the `prebid client` parsing tests in `src/run.rs`. Re-run the CLI tests after the installer changes in step 2.

## 2. Make the embedded shim install-only

**Files:** In `crates/trusted-server-js/lib`, `src/integrations/prebid/index.ts` and `user_id_modules.ts` in the same directory. Tests: `test/integrations/prebid/index.test.ts`, `test/prebid-artifact-integration.test.mjs`, and `test/prebid-consent-enforcement.test.mjs`.

- [ ] Add a test-only publisher-style bundle with real Prebid, an owned bidder, a native bidder and a fictional analytics registration. It must call its own `processQueue()` and queue a first auction before loading. Use the lockfile's Prebid for the CI fixture; do not ship this fixture builder as a product command. Assert that the first callback sees the installed shim in both normal and synchronous queue modes.
- [ ] Keep one emitted `tsjs-prebid.js` asset. When invoked by the prepended callback, use the live `window.pbjs`. Validate the injected protocol and required APIs before making changes; coordinate with step 3 for the matching HTML. Leave `processQueue()` to Prebid. Preserve initial/refresh hooks and keep installation idempotent, with readiness set after adapter registration and wrapping. Forward the existing `requestBids` hook methods without importing private Prebid runtime code. Verify a publisher hook added after install runs once. Drop the experiment's compile switch and do not build a second shim variant.
- [ ] Replace `__tsjs_prebid_bundle` reads with `installedModules` for known User ID diagnostics and managed entry checks. Keep existing alias handling and CMP readiness. Gate managed entries before TS alters consent config; test that omitting `tcfControl` or a provider keeps that entry out. Remove the post-load `installUserIdModules()` sync preset. Assert the publisher's sync filters and auction delays survive `load`. Remove the old native bidder and analytics inventory projection rather than guessing codes from stems.
- [ ] In the browser or artifact fixture, simulate an initial and repeat auction. Verify owned params reach `/auction`, that bidder makes no native request, the unowned bidder does, and TS bids feed back into Prebid. Verify custom analytics still sees events. Test a second bundle when another Prebid loaded first, plus missing and mismatched protocol. In each case expect a diagnostic, no TS adapter install and no stall in the publisher auction.

**Check:** From `crates/trusted-server-js/lib`, run `npm ci`, then `npm test -- test/prebid-artifact-integration.test.mjs test/prebid-consent-enforcement.test.mjs test/integrations/prebid/index.test.ts`. Reuse the existing legacy behavior cases that still apply to the installer; replace generated-inventory cases with publisher-fixture cases.

## 3. Switch the serving path and remove the generator

**Files:** In `crates/trusted-server-core`, `src/integrations/prebid.rs`, `src/integrations/registry.rs`, `src/config.rs`, `src/tsjs.rs`, `src/publisher.rs` and `src/test_support.rs`. In `crates/trusted-server-js`, `build.rs`, `lib/build-all.mjs` and `lib/package*.json`. Also `trusted-server.example.toml`.

- [ ] Test that enabled Prebid requires the combined artifact URL, hash and SRI, and that a config with `[integrations.prebid.bundle]` fails validation. Remove the old build-only schema types and example data. Leave provider plan and runtime managed identity settings in place.
- [ ] Announce the shared protocol and server `TS_GIT_VERSION` in the injected browser config. Test a release mismatch as a diagnostic and a protocol mismatch as a refused install. Replace `.with_deferred_js()` with `.without_js()` in the Prebid registrations; dropping the former alone adds Prebid to the synchronous bundle. Assert that the registry lists neither immediate nor deferred Prebid JS, the standalone asset returns 404, and core TSJS runs before the single deferred script. Check the version and SRI in that tag and removal of the matched publisher tag. Assert that a direct GET to the matched path still gets no-op JS and a stale bundle digest gets a 404. Check the unaffected core and deferred asset paths. The separate GPT `slim_prebid_url` setting isn't a fallback for managed Prebid; don't change its external URL behavior in this cutover.
- [ ] Remove `build-prebid-external.mjs`, its package script, old generated-file and metadata tests, LiveIntent build aliases and build-script references. Keep the npm dependency where TypeScript types or test publisher fixtures still use it. Keep the public TSJS module set and prebuilt asset checks working. Replace remaining uses of the old CLI flags, manifest or bundle schema in active callers; historical specs stay as written.
- [ ] Switch `scripts/integration-tests-browser.sh`, `.github/workflows/integration-tests.yml`, and the real-Prebid APS, initial-render and `tests/nextjs/mobile-trace-live.spec.ts` fixtures to use the packaged output. Build test publisher bytes and package with the actual CLI. Don't load a standalone shim in tests. Update stale config fixtures in `crates/trusted-server-adapter-fastly/src/app.rs`, `crates/trusted-server-cli/tests/pbs_cli.rs` and `scripts/template-cache-local-test.sh`.

**Check:** `cargo test --locked -p trusted-server-core integrations::prebid`, `cargo test --locked -p trusted-server-core config::tests`, and `cargo test --locked -p trusted-server-integration-tests --test parity`. Run `cargo test --locked -p trusted-server-core integrations::registry` for the JS selection regression. At the cutover checkpoint run `cargo test-fastly` and `./scripts/test-cli.sh`. Run `npm run build` in the JS library and exercise the `TSJS_PREBUILT_DIR` Cargo path used by CI. `rg` for the removed generator, module schema and browser manifest outside historical docs and intentional rejection tests.

## 4. Prove the full local path and document the cutover

**Files:** `crates/trusted-server-integration-tests/browser/tests/shared/aps-renderer.spec.ts`, browser test runner files, `docs/guide/integrations/prebid.md`, `docs/guide/configuration.md`, `docs/guide/cli.md` and `crates/trusted-server-cli/README.md`.

- [ ] Run the fixture in Chromium against local Axum through `ts dev proxy` at a configured test hostname. Serve the packaged asset from a loopback HTTPS fixture and route server demand to a local provider. Use a temporary CA and no system proxy changes. Test both consent outcomes: granted reaches the provider, denied does not. Check the actual response bytes and browser SRI failure after altering the artifact, not only the markup.
- [ ] Exercise the APS renderer and GPT refresh coverage. Qualify a publisher's actual script loading order and first auction plus refresh against a publisher-approved origin or a replay with CMP and ad dependencies accounted for. Record any gaps. A capture that only loaded the shim is not a passing publisher auction. Do not check in a publisher's script, cookies or credentials.
- [ ] Document the CLI, queue contract, and paired deploy and rollback. Warn that a shared config store cannot switch with the binary atomically, and loading the old table on the new binary can take down the site. Rehearse the config-without-Prebid bridge in both directions, including native script restoration and cached HTML expiry. Update the outdated delivery notes in `AGENTS.md` and `docs/guide/creative-processing.md`. Repackaging preserves publisher modules but doesn't fix floors, EIDs or RTD forwarding.

## Local validation checkpoint

The packager, install-only shim and server switch pass the CLI, core, adapter parity, TSJS and packaged Chromium tests. The initial render and APS browser checks pass with the new artifact. Fastly test code compiles for Wasm; Axum compiles with `TSJS_PREBUILT_DIR`. A local test also packaged the supplied publisher bytes without Node on `PATH` and verified routing and its private analytics with intercepted traffic.

Still to verify: a full dev-proxy run using this branch's server, the pinned Fastly runtime suite, and the publisher's first auction and refresh with its actual CMP. Rehearse the shared-store cutover and rollback before production. Keep release, config and artifact pairing explicit in the handoff.
