# Implementation plan: fronted consent updates without CDN changes

[Design and acceptance matrix](../specs/2026-12-23-1789-fronted-consent-origin-design.md) · [#1789](https://github.com/IABTechLab/trusted-server/issues/1789)

**Goal:** Allow the existing relative `POST /_ts/consent` from one configured page behind a host override. Keep direct and authenticated-forwarder deployments unchanged by default. Do not change the EC API, general origin resolution, JS, the fronting service or consent semantics.

Runtime changes and local browser checks are in place. The deployment checks below need operator approval. Paths below are relative to the repo root. `core` means `crates/trusted-server-core/src`; adapter paths are under `crates/trusted-server-adapter-<name>`.

## 1. Establish the baseline and feasibility

- [x] Read the [previous evidence](../specs/2026-12-09-1789-consent-origin-behind-front-door-design.md). Check `core/ec/consent_update.rs`, `core/ec/app/route.rs` and `core/http_util.rs` against the current branch. Confirm `ConsentSync.publish` still posts a relative URL. Inventory `prepare_consent_update` callers before changing its signature.
- [x] Run `cargo test-fastly consent_update` and keep the direct, authenticated-forwarder and rejected fronted cases as controls. Extend the existing Fastly fronted-without-forwarding fixture to carry `Sec-Fetch-Site: same-origin` with the public `Origin`. It must still return `403` with no mapping, no cookie changes and a live seeded row.
- [ ] Ask the deployment owner to confirm the route has one public HTTPS origin and no required direct or alternate consent clients. Check for existing receiving-side evidence of the two browser fields and the HTTPS ingress. If missing, schedule the staging proof in task 6; do not infer successful delivery from a browser capture. If the front door is known to discard or replace these fields, stop the rollout and use the authenticated forwarder instead.

## 2. Add a validated, opt-in settings pair

Files: `core/settings.rs` and `core/forwarder.rs` if extracting the existing domain comparison.

- [x] Add settings tests named `fronted_consent_origin_*`. Add `Settings.fronted_consent_origin: Option<FrontedConsentOrigin>` next to `trusted_forwarder` with settings-level validation, unknown-field rejection and omission when `None`. Deserialize the two required strings into a validated representation with a canonical serialization. Avoid reparsing the configured origins on every POST.
- [x] Reuse the existing origin validation where applicable. `parse_public_origin` alone admits HTTP, IPv4/IPv6 literals, underscores, uppercase, explicit `:443`, trailing dots, empty ports, leading-zero ports and URL normalization; require `Url::domain()`, DNS label rules and exact equality against `origin().ascii_serialization()` for the stricter canonical HTTPS form from the design. Validate `public` against the existing publisher hostname boundary in `forwarder.rs`, not a string suffix. Include a sibling transport outside `publisher.domain` as a **positive** case.
- [x] Enforce section incompatibility and the public-domain check in settings schema validation with `skip_on_field_errors = false`. The previous `validate_trust_header_collisions` returned early unless both forwarder and client-IP settings exist. The new checks must run without either of those settings, and mutual exclusion must still fail during `TrustedServerAppConfig::new` / `ts config validate` / `ts config push` even when `trusted_forwarder.shared_secret` is a short secret-store key name pruned by `validate_excluding_secrets`. Keep independent client-IP configuration working.
- [x] Cover missing/extra fields, equal origins, IPv4/IPv6 literals, underscores, wildcards, uppercase scheme/host, trailing dot, userinfo, paths and normalized-away paths, whitespace, trailing slash, query/fragment, HTTP, empty/zero/leading-zero/invalid ports, an explicit default port (`:443`), a valid non-default port and a misleading domain suffix. Check the absent section stays absent through JSON serialization and passes `serialized_default_config_stays_readable_by_the_base_revision_schema` (`BaseRevisionSettings`). Round-trip a valid pair through `Settings::from_json_value`, `TrustedServerAppConfig::new` and the config blob path used by `ts config push`. Separately assert that `TrustedServerAppConfig::new` rejects both sections together even with a short secret key name.

```bash
cargo test -p trusted-server-core --lib fronted_consent_origin
cargo test -p trusted-server-core --lib trusted_forwarder
```

**Done when:** malformed mappings fail config validation, existing unconfigured blobs remain compatible and the enabled mapping survives serialization.

## 3. Select the policy only during consent preparation

Files: `core/ec/consent_update.rs`, `core/ec/app/lifecycle.rs`, the four adapters' `src/app.rs` and `core/ec/app/route_tests.rs`.

- [x] Write two failing tests first. With the mapping enabled and HTTPS ingress set to transport, a public `Origin` plus `same-origin` and `{}` must reach `400` instead of `403`. A transport `Origin` plus `same-origin` and `{}` must now stop at `403` instead of `400`. The second test catches an accidental `normal || mapped` condition.
- [x] Change `IdentityApp::prepare_consent_update` to take `&self`. Call `state.identity.prepare_consent_update(&services, req)` in Fastly, Axum, Cloudflare and Spin. Pass `self.settings.fronted_consent_origin.as_ref()` to core preparation. Update its tests to supply `None` or an explicit pair. Do not add configuration to `RuntimeServices` or copy the policy into adapter code.
- [x] After method validation, dispatch once: no pair uses today's `same_origin`; a pair uses the mapped check. Reuse `resolved_request_origin` and evaluate in deterministic order: (1) `RequestOriginSource::Ingress` present, (2) normalized ingress equals `transport`, (3) exactly one `Origin` field whose bytes equal canonical `public`, (4) exactly one `Sec-Fetch-Site` field whose bytes equal `same-origin`. Use `get_all` to distinguish two identical fields from one; a joined list must also fail. Preserve the existing body, snapshot, cookie and finalization path after admission.
- [x] Keep the default `same_origin` log format unchanged when no mapping is configured. For mapped rejections, log one `info` line on `trusted_server::same_origin` with `policy=fronted_consent_origin`, `path=/_ts/consent`, `source=...` and the fixed `reason` (`missing_ingress`, `transport_mismatch`, `public_origin_mismatch`, `invalid_fetch_site`), using the existing private `403` response helper. Test each reason and assert no received header values (`Origin`, `Sec-Fetch-Site`, or caller-supplied `Host` when `source=host`) appear in diagnostics. Check malformed/missing fields, duplicate and folded values, `null`, alternate schemes/ports, wrong or absent ingress, runtime and Host fallbacks, and raw forwarded fields. Use a body that fails if polled for denied requests. Test the method check still wins.
- [x] Exercise `POST /_ts/api/v1/ec` through `IdentityApp::ec_route` (in `core/ec/app/route_tests.rs`, since `route.rs::prepare_snapshot` takes no `Settings`) with the mapping present. The mapped page must still fail on transport ingress, while the normal matching origin still passes the EC origin gate. No change to `prepare_snapshot`, `RequestInfo`, trace actions, or page-bids.

```bash
cargo test -p trusted-server-core --lib ec::consent_update
cargo test -p trusted-server-core --lib ec::app::route
cargo test-fastly consent_update
```

**Result:** Before wiring the mapping, the public-page probe returned `403` instead of `400` and the direct transport probe returned `400` instead of `403`. Both regressions passed with the new policy. The denial matrix rejected before body consumption and the separate EC API retained its default check.

## 4. Prove routing, expiry and persistence

- [x] In Fastly `src/app.rs`, extend `route_consent_update` and its settings fixture to express the pair and browser metadata. Run the design matrix through the router and finalizer. Use independent seeded rows. Assert rejection is an empty private `403`, no `Set-Cookie` and a live row. On a valid withdrawal assert `204`, `ts-ec` expiry and the stored tombstone separately. Keep the existing authenticated-forwarder fixture and no-mapping direct control.
- [x] In Axum `tests/native_ec.rs`, exercise the mapped case with an explicit fixture-supplied HTTPS `RequestIngress` (the existing `consent_update` helper injects no `RequestIngress` and falls back to plain HTTP) and the existing native row readback; no assertion may depend on accepting a Host fallback. In Axum `tests/routes.rs`, add a live `TestServer` regression confirming that a running Axum server (whose `edgezero-adapter-axum` listener hardcodes `http` in `RequestIngress`) rejects a configured HTTPS mapping with `403`. Note that existing `tests/routes.rs` tests are named `consent_route_*`, so either name the new test `consent_update_*` or run `cargo test-axum consent_`.
- [x] Extend Cloudflare and Spin `tests/routes.rs` near `consent_update_answers_locally_without_record_store`. On Cloudflare (whose existing fixture already attaches HTTPS `RequestIngress`), wrong metadata must yield `403`, and with matching ingress and valid metadata, `{}` yields `400` and a valid snapshot still yields `503` without a graph. On Spin, assert that the existing `spin-full-url` request shape (which populates `RuntimeRequestOrigin` / `AdapterRuntime`, not `RequestIngress`) rejects with `403` under the mapping without synthesizing ingress in production, and separately exercise an explicit HTTPS `RequestIngress` fixture for the shared `400`/`503` route behavior.
- [x] Keep `test_ec_lifecycle_fastly` as a regression for authenticated forwarding. Its current `ConsentUpdateOrigin` scenario in `crates/trusted-server-integration-tests/tests/frameworks/scenarios.rs` uses HTTP loopback plus a per-run `[trusted_forwarder]` transform. It does **not** prove the new HTTPS mapping. Do not weaken validation or enable both modes to reuse it.

```bash
cargo test-fastly consent_update && cargo test-fastly-reuse consent_update
cargo test-axum consent_
cargo test-cloudflare consent_update && cargo test-spin consent_update
cargo test --manifest-path crates/trusted-server-integration-tests/Cargo.toml \
  --test parity --test adapter_identity_guard
./scripts/integration-tests.sh test_ec_lifecycle_fastly
```

Check test counts, not just exit codes. Run any newly named tests excluded by a filter separately.

**Local result:** The four adapter suites, Fastly reusable sandbox, parity and adapter identity guard passed. Fastly and the native HTTPS fixture independently verified expiry and the stored tombstone. The release Wasm passed all eight `test_ec_lifecycle_fastly` scenarios under Viceroy 0.23.0. This run used the generated Viceroy config and the filtered integration test directly, without the framework containers.

## 5. Verify the browser relationship

- [x] Use two sibling HTTPS hosts with trusted test certificates. The public host proxies `/_ts/consent` to the transport, changing the upstream host but preserving `Origin` and `Sec-Fetch-Site`. Use an approved HTTPS staging service or a controlled TLS harness. The stock local Axum and Viceroy listeners use HTTP; a TLS terminator forwarding plain HTTP to them does not prove HTTPS ingress.
- [x] For a custom Axum harness, supply HTTPS `RequestIngress` from the TLS listener to a router built with `TrustedServerApp::routes_with_settings_and_services` or `routes_with_settings_and_outbound_client`. Without a client, the bare test router can return `500` before consent preparation.
- [x] From the public page run the relative probe below. Do not use browser automation to set either browser-controlled header. Confirm a server `400` with the mapping enabled, `403` without it. Repeat on the transport page against its own relative path; expect `403` with the mapping. In the controlled fixture only, drop `Sec-Fetch-Site` and confirm `403` for the public page.
- [x] For cross-origin sibling-host requests (both public-page -> transport and transport-page -> public), use a simple POST with a string body and no `Content-Type: application/json` or custom headers so CORS preflight (`OPTIONS` -> `405`) does not short-circuit the POST. Verify `same-site` and the POST's `403` at the receiving side. A browser CORS error alone proves neither. Do not enable CORS for this test.

```js
// Run on the test page without a held identity. The invalid body cannot reconcile.
const result = await fetch('/_ts/consent', {
  method: 'POST',
  credentials: 'same-origin',
  redirect: 'error',
  headers: { 'Content-Type': 'application/json' },
  body: '{}',
})
console.log(result.status)
```

**Done when:** actual browser-generated values distinguish a same-origin public POST from a sibling-host POST and the server reports the expected results. Record exact browser versions and whether the fixture or a deployed runtime supplied ingress.

**Local result (2026-12-23):** Chromium 159.0.8154.112 generated both browser headers. A temporary loopback HTTPS proxy changed the host and forwarded to a second TLS endpoint. The harness passed that listener's HTTPS authority as fixture ingress into the Axum router with an outbound client that forbids network calls. The relative public POST with `{}` changed from `403` to `400`; the transport page and the dropped-metadata case returned `403`. Both sibling requests reached the server as `same-site` and returned `403` there. The browser exposed only a CORS error for those two responses. This does not test live Fastly header preservation.

## 6. Document, verify and stage

- [x] Add a commented opt-in example in `trusted-server.example.toml`. Update `docs/guide/configuration.md`, `docs/guide/fastly.md`, `docs/guide/error-reference.md` and `CHANGELOG.md`. Show when to choose authenticated forwarding instead, per-adapter ingress requirements (including why plain-HTTP Axum and `spin-full-url` Spin reject mapped requests), unsupported clients, the route-only scope, absence of CDN authentication, rejection reasons, probe and rollback order.
- [x] Run the full adapter suites, target-matched Clippy, `cargo fmt --all -- --check`, CLI config checks and docs formatting. Fastly (including reusable sandbox), Axum, Cloudflare, Spin, adapter and CLI Clippy, config tests, template digest and AWS examples, JS tests and formatting, VitePress, Prettier and changed-line domain lint passed locally.
- [ ] Before PR handoff, run the remaining repository CI gates and link the reviewed spec. Revisit the review if implementation changes the design.
- [ ] With approval, deploy the supporting release and matching CLI before pushing the new section. Preserve the previous config. On an isolated canary verify the real browser-to-CDN-to-Compute path without a front-door change. Repeat the public and transport probes from task 5 across supported browser families, confirming `X-TS-Version` on every reply so a fronting-service or WAF `403` is not mistaken for Trusted Server's response. Confirm receiving-side ingress and metadata behavior without recording raw headers or identities in public artifacts.
- [ ] With a controlled held identity, exercise the actual CMP withdrawal. Require `204`, observed cookie expiry and persisted revocation. Keep #1789 open until these checks pass on an approved fronted deployment. Record only anonymized outcomes in the public issue.
- [ ] If the path cannot preserve the required metadata, restore and verify the previous config before rolling back code. Do not ship an exception for missing metadata. The previous config alone does not cure the original `403`; coordinate authenticated forwarding if the publisher needs that alternative.
