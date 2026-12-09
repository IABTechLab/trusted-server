# Consent origin behind a fronting service implementation plan (#1789)

**Goal:** Make a same-origin withdrawal through a fronting Fastly service
return `204` with a `ts-ec` expiry, using the authenticated forwarder
contract. Keep the cross-origin `403`. Log the resolved scheme and authority
when the guard rejects.

**Spec:** [Same-origin consent updates behind a fronting service](../specs/2026-12-09-1789-consent-origin-behind-front-door-design.md)

**Architecture:** The guard and `RequestInfo` precedence stay as they are.
Origin resolution gains a crate-private source tag that only the diagnostic
reads. The correction itself is deployment configuration.

**Base:** `a3a48f909`, tree-identical to deployed `9553e828d`.

**Cause status:** Confirmed on 2026-12-09 by the origin probe in the spec,
with no deploy. On the public route the resolved origin is the dedicated
Trusted Server hostname over HTTPS. Results: page-host probe `403`,
dedicated-host probe through the public route `400`, direct dedicated-host
probe `400`, all from `v1.0.0`. Captures are in private notes.

## Stop points

- Implementation starts only after the user approves this plan.
- Commits, pushes, PRs, issue comments, deployments, config pushes and
  production requests each need separate explicit approval.
- Repository files use synthetic hostnames, secrets and identifiers only.
  Deployment names, service versions and captured values stay in private
  notes.

## Tasks

### 1. Record the baseline

- [x] Run the current focused tests and note the counts:

  ```bash
  cargo test -p trusted-server-core --lib consent_update
  cargo test -p trusted-server-core --lib http_util
  cargo test -p trusted-server-core --lib forwarder
  cargo test -p trusted-server-core --lib ec::app
  ```

  `consent_update` gave 13 passed on 2026-12-09.

### 2. Tag the origin source without changing precedence

File: `crates/trusted-server-core/src/http_util.rs`.

- [x] Write the tests first. Add one test per branch that asserts the
      returned source: authenticated forwarder, `RequestIngress` origin,
      `RuntimeRequestOrigin`, `Host` header, URI authority (also tagged
      `host`). Run them and watch them fail to compile.
- [x] Add `pub(crate) enum RequestOriginSource` with `derive_more::Display`
      values `forwarder`, `ingress`, `runtime` and `host`.
- [x] Move the body of `RequestInfo::from_request` into a new
      `pub(crate) fn from_request_with_source`. It returns the same
      `Result`, with `(Self, RequestOriginSource)` on success. Make
      `from_request` call it and drop the source. Keep its doc comment and
      error behavior.
- [x] Run `cargo test -p trusted-server-core --lib http_util` and
      `cargo test -p trusted-server-core --lib forwarder`. The existing
      precedence tests must pass unchanged.

### 3. Add the rejection diagnostic

File: `crates/trusted-server-core/src/ec/consent_update.rs`.

- [x] Write the tests first:
  - one case per reason: missing `Origin`, unparseable `Origin`,
    non-origin URL (path, userinfo), unresolved request origin (invalid
    `Host`), scheme mismatch, authority mismatch;
  - the source and expected origin for ingress and forwarder inputs;
  - the formatted line for an attacker-chosen `Origin` such as
    `https://cross-site.example` does not contain that value.
- [x] Split the check into a private `fn check_same_origin`, returning
      `Result<(), OriginRejection>`. `OriginRejection` holds the reason, the
      optional source, the optional expected `scheme://authority`, and the
      two match booleans. Give it a `Display` that writes the fields in the
      spec's order.
- [x] Keep `pub(super) fn same_origin(...) -> bool`. On `Err`, it logs at
      `info` with target `trusted_server::same_origin` and the request path,
      then returns `false`. Callers in `prepare_consent_update` and
      `ec/app/route.rs` stay unchanged.
- [x] Run:

  ```bash
  cargo test -p trusted-server-core --lib consent_update
  cargo test -p trusted-server-core --lib ec::app
  ```

  The existing `rejects_missing_or_foreign_origins_and_non_origin_urls` test
  must pass unchanged.

### 4. Add Fastly router tests

File: `crates/trusted-server-adapter-fastly/src/app.rs`, `#[cfg(test)]`
module, near `proxy_policy_named_route_preserves_withdrawal_and_terminal_privacy`.

- [x] Add a helper that builds `POST /_ts/consent`. It takes the ingress
      origin, the `Origin` value, an optional `ForwarderPreparation`, and a
      synthetic EC ID. The request carries `Content-Type: application/json`,
      the snapshot body from the spec, `ts-ec`, a `RequestIngress` with an
      `OriginSource::RuntimeUri` origin, `ClientInfo::default()`, and a
      `RequestGeo` for a US privacy state. Settings use
      `publisher.domain = "www.publisher.example"` and an in-memory EC
      store.
- [x] Add a helper that builds the forwarder decision with
      `compat::capture_fastly_forwarder` on a native `fastly::Request`,
      followed by `compat::sanitize_fastly_forwarded_headers`. It follows
      `fastly_forwarder_survives_native_sanitation_without_credentials`.
- [x] Add the five cases from the spec table. Each one seeds its own live
      row, routes with `router.oneshot`, and runs `crate::finalize_response`.
  - `204` cases assert expiry (`ts-ec=` with `Max-Age=0`) and persistence
    (`graph.get` returns `consent.ok == false`) as separate assertions with
    separate messages.
  - `403` cases assert an empty body, no `Set-Cookie`, and
    `consent.ok == true` on the row.
- [x] Run:

  ```bash
  cargo test -p trusted-server-adapter-fastly --target wasm32-wasip1 consent_update
  ```

- [x] Check the cases against the code. Temporarily remove the forwarder
      decision from the fronted-forwarder case and confirm it fails with
      `403`. Restore it.

### 5. Add the Viceroy scenario

Files:

- `crates/trusted-server-integration-tests/fixtures/configs/viceroy-template.toml`
- `crates/trusted-server-integration-tests/tests/common/config.rs`
- `crates/trusted-server-integration-tests/tests/common/ec.rs`
- `crates/trusted-server-integration-tests/tests/environments/fastly.rs`
- `crates/trusted-server-integration-tests/tests/frameworks/scenarios.rs`
- `crates/trusted-server-integration-tests/tests/integration.rs`

Steps:

- [x] Leave the shared integration config unchanged, because the Axum,
      Cloudflare and Spin runtimes also load it and would need the secret.
      Add `viceroy_config_with_trusted_forwarder` to `common/config.rs`. It
      enables `[trusted_forwarder]` in the generated app-config blob and
      stores the synthetic secret `integration_forwarder_secret` in the
      local `trusted_server_secrets` store.
- [x] Add `FastlyViceroy::spawn_with_config`, which applies a transform to
      the generated runtime config. `test_ec_lifecycle_fastly` uses it.
      Requests without the credential behave as before, so the other
      scenarios keep their meaning.
- [x] Add seeded live rows `ffff...f.test06` and `1111...1.test07` (64 hex
      characters each) for the two positive cases. Each tombstone stays on
      its own row.
- [x] Read persistence back through `/_ts/admin/ec/{id}` as
      `entry.consent.ok`, using the integration config's admin credentials.
- [x] Add `EcScenario::ConsentUpdateOrigin` to `EcScenario::all()`, with the
      five cases from the spec's Viceroy table. `127.0.0.1:<port>` is the
      transport origin and `http://localhost:<port>` the page origin.
- [x] Run the EC lifecycle test without the Docker framework images it does
      not use:

  ```bash
  cargo build --package trusted-server-adapter-fastly --release --target wasm32-wasip1
  INTEGRATION_ORIGIN_PORT=8888 ./scripts/generate-integration-viceroy-configs.sh
  WASM_BINARY_PATH="$PWD/target/wasm32-wasip1/release/trusted-server-adapter-fastly.wasm" \
  INTEGRATION_ORIGIN_PORT=8888 \
  VICEROY_CONFIG_PATH="$PWD/target/integration-test-artifacts/configs/viceroy.toml" \
    cargo test --manifest-path crates/trusted-server-integration-tests/Cargo.toml \
      --target "$(rustc -vV | sed -n 's/^host: //p')" --test integration \
      -- --include-ignored --test-threads=1 test_ec_lifecycle_fastly
  ```

  `./scripts/integration-tests.sh test_ec_lifecycle_fastly` runs the same
  test after also building the framework images.

### 6. Update documentation

- [x] `docs/guide/fastly.md`: add "CDN-fronted public origin" after the
      client IP section. Include:
  - why `Host` differs under service chaining;
  - the `[trusted_forwarder]` config;
  - a VCL sketch with synthetic hostnames, a write-only dictionary key
    `trusted_forwarder_secret`, the `fastly.ff.visits_this_service == 0`
    guard, unset before set, and `if(req.is_ssl, "https", "http")`;
  - capturing the public `Host` before any override;
  - one value per field;
  - the header-name collision rule;
  - a note that the diagnostic line shows `source=forwarder` once the setup
    works.
- [x] `trusted-server.example.toml`: change the `[trusted_forwarder]`
      comment from development proxy only to "a trusted fronting service or
      development proxy". Link the Fastly section.
- [x] `docs/guide/configuration.md`, `[trusted_forwarder]`: link the new
      Fastly section.
- [x] `docs/guide/error-reference.md`, or the consent docs if that fits
      better: name the `trusted_server::same_origin` log line and its fields.
- [x] `CHANGELOG.md` under `[Unreleased]`: under Added, the diagnostic line
      (#1789); under Changed or Fixed, the documentation of fronted Fastly
      public-origin forwarding. Behavior for accepted and rejected origins
      does not change.
- [x] Run `cd docs && npm run format`.

### 7. Verify the whole change

- [x] Run:

  ```bash
  cargo test -p trusted-server-core --lib consent_update
  cargo test -p trusted-server-core --lib http_util
  cargo test -p trusted-server-core --lib forwarder
  cargo test -p trusted-server-core --lib ec::app
  cargo test -p trusted-server-adapter-fastly --target wasm32-wasip1 consent_update
  cargo test-axum
  cargo test-cloudflare consent_update
  cargo test-spin consent_update
  cargo clippy-fastly
  cargo clippy-axum
  cargo fmt --all -- --check
  ```

- [x] Search changed files for deployment names, service IDs, version
      numbers and real identifiers:

  ```bash
  git diff --name-only | xargs rg -n -i '<private terms list kept outside the repo>'
  ```

- [x] Request an independent review of the diff against the spec. Focus
      areas: unchanged precedence, nothing received logged, and both `204`
      checks present.
- [x] Report changes, check results, and anything not run.

### 8. Deployment verification (each step needs approval)

- [ ] Optional, and independent of the operational fix: deploy the
      diagnostic build. A page-host probe should log
      `reason=authority_mismatch source=ingress` with the dedicated host as
      `expected`.
- [ ] Read the fronting service's configuration, read-only. Record whether
      it already sends `X-Forwarded-*` headers, how the Trusted Server
      backend is selected, and where the Basic Auth challenge on the public
      route comes from. Check whether any Trusted Server `[[handlers]]`
      entry covers `/_ts/consent`.
- [ ] Store the forwarder secret in the Compute secret store and the
      fronting service's write-only dictionary. Confirm that its header name
      does not collide with any `[trusted_client_ip]` names in the active
      config.
- [ ] Push the config with `[trusted_forwarder]`. Confirm startup and an
      ordinary page load. Rerun the origin probe and expect the baseline
      results.
- [ ] Enable stamping on the fronting service.
- [ ] Rerun the origin probe. Expect the page-host probe to return `400`
      and the dedicated-host probe through the public route `403`.
- [ ] Repeat a real withdrawal. Expect `204` and a `ts-ec` expiry. Check
      persistence on its own with `ts ec show`, keeping the EC ID private.
- [ ] With the diagnostic build deployed, a cross-origin POST also logs
      `source=forwarder`.
- [ ] Compare a tester navigation before and after for request-host-derived
      URLs. Confirm the fronting service routes every Trusted Server path the
      page references on the page host.
- [ ] Roll back in reverse order if any step fails: stamping first, then
      config.

## Risks

- **Viceroy and `Host`.** The Viceroy fixture avoids overriding `Host`. If
  Viceroy does not report `127.0.0.1:<port>` as the runtime origin, the
  direct control case will show it. Keep the fronted shape in the in-process
  tests and record the gap.
- **Log volume.** Cross-site POSTs each produce one line. Nothing is added
  to limit this without evidence that it is needed.
- **Rewritten URLs move to the page host.** Covered by the rollout
  comparison in task 8.

## Verification results

Recorded 2026-12-09 on Linux with Rust 1.98.1 and Viceroy 0.22.0.

- Core: `consent_update` 17 passed (baseline 13). `http_util` 50 and
  `forwarder` 24 passed. `ec::` 851 passed.
- Fastly adapter router tests: four `consent_update` tests passed, including
  the two new ones with six origin cases. Removing the forwarder decision from
  the fronted `204` case made it fail on the status assertion.
- `cargo test-fastly`: adapter 280, core 4123, identity providers 148, and the
  smaller crates passed.
- `cargo test-axum` passed. `cargo test-cloudflare consent_update` and
  `cargo test-spin consent_update` passed.
- Integration crate: 43 non-ignored integration tests and 42 parity tests
  passed. Viceroy `test_ec_lifecycle_fastly` passed all eight scenarios,
  including `ConsentUpdateOrigin`.
- A manual Viceroy request logged
  `reason=authority_mismatch source=ingress` to the `tslog` endpoint. A
  matching origin returned `400` and logged nothing.
- `cargo clippy-fastly`, `cargo clippy-axum` and integration-crate clippy
  passed. `cargo fmt --all -- --check` and Prettier on the changed docs
  passed.
- The privacy search over changed files found no deployment names or values.
- Not run: the full `./scripts/integration-tests.sh` with the framework
  containers, the Cloudflare and Spin full suites, JS tests (no JS changed),
  and any live VCL.
