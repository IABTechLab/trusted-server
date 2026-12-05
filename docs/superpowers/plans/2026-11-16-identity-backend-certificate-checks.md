# Identity backend certificate checks implementation plan

**Goal:** Close #1556 for current Fastly identity traffic with a regression
showing that `proxy.certificate_check` does not affect pull sync, and accurate
operator wording about adapter/platform verification policy.

**Architecture:** Keep production transport behavior unchanged. Fastly
post-delivery orchestration dispatches the pull-sync provider through the shared
identity app and lookup transport. A differential test supplies one captured
app and scripted client per run, comparing request behavior and persisted IDs.

**Tech stack:** Fastly WASI tests, `ScriptedHttpClient`, `TestClock`, the named
Fastly test store, and the shared `IdentityApp`/after-response coordinator.

**Specification:**
[identity backend certificate checks](../specs/2026-11-16-identity-backend-certificate-checks-design.md).

## Current base and historical context

Current base: #1613 (`feat/1586-identity-conformance`). It carries the EdgeZero
cutover, the pull-sync provider stack and the shared identity application.
The original plan selected #1506 at `cc811fc7a` and a core `ec/pull_sync.rs`
regression. That module and its proposed test no longer exist on this stack.
The cutover observations in the spec remain historical; current commands and
implementation paths are listed here.

## File map

| Path                                                                                     | Responsibility                                                                  |
| ---------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------- |
| `crates/trusted-server-adapter-fastly/src/post_delivery.rs`                              | Differential after-response regression, shared-app helpers and sibling fixtures |
| `crates/trusted-server-core/src/config.rs`                                               | Deployment rejection/runtime warning and their diagnostic regressions           |
| `crates/trusted-server-core/src/settings.rs`                                             | Compatibility-field documentation                                               |
| `crates/trusted-server-core/src/ec/coordinator/transport.rs`                             | Lookup-client verification boundary documentation                               |
| `docs/guide/configuration.md`                                                            | Canonical setting behavior and Cloudflare platform caveat                       |
| `docs/guide/error-reference.md`, `docs/guide/edgezero.md`, `trusted-server.example.toml` | Consistent operator summaries                                                   |

## Task 1: Differential after-response regression

Implemented in `after_response_pull_sync_ignores_relaxed_certificate_check`.

- Each `pull_once` builds one `IdentityApp` from its settings and seeds a private
  live EC row in the named Fastly fixture store. The row is distinct from the
  fixture row used by sibling tests and is removed after readback.
- Pass that same app through returning-reader snapshot loading, response
  finalization, after-response coordinator selection, provider dispatch and
  persisted readback. Assert that finalization retains the seeded app.
- Script the same JSON partner response for default `true` and legacy `false`
  runs, using `json!` serialization. The default assertion checks the boolean;
  it does not claim that a handshake occurred.
- Drive `post_delivery_work` on the scripted client's clock. Require exactly one
  request, equal method/URI/headers/body, and a persisted partner UID for each
  run. Do not print credential-bearing headers on failure.
- Assert the current transport contract: `identity_after_response_budget_ms`,
  buffered `MAX_PROVIDER_RESPONSE_BYTES`, `ResponseDecoding::Decode`, and
  `OutboundCachePolicy::Bypass`.

Run the actual test and its sibling lifecycle cases:

```bash
cargo test-fastly -- after_response_pull_sync_ignores_relaxed_certificate_check
cargo test-fastly -- post_delivery::tests
```

The test executes post-delivery orchestration and the pull-sync provider. It
injects the client, bypassing `run_post_delivery` and production
`post_delivery_client` construction; no TLS handshake is tested. A
setting-dependent change to a recorded field must fail the differential
assertions. An app-replacement control must fail the captured-app assertion.
Source mutations used to demonstrate either control belong in an isolated
copy, with the baseline and restored result verified separately.

## Task 2: Operator wording and compatibility

- Deployment continues rejecting `proxy.certificate_check = false`. Runtime
  loading of an older config continues warning and ignoring the setting.
- Both diagnostics name the adapter and platform as verification authority,
  including partner and identity traffic, and avoid a universal TLS promise.
- The public setting doc comment, lookup-transport doc, guide summaries and
  example configuration use the same scope. The canonical configuration guide
  explains Cloudflare same-zone SSL rules and Full mode's lack of origin
  certificate validation using official documentation.
- Preserve the explicitly Fastly-only provider guidance, plain-HTTP local
  origins, config defaults and schema. Keep dated changelog/source observations
  historical rather than claiming new verification.

```bash
cargo test -p trusted-server-core --lib certificate_check
cargo test-fastly -- config::
```

## Task 3: Verification obligations

Run current target-matched gates in `AGENTS.md`, including:

- Normal and reusable Fastly suites, adapter/native/WASM lints, all adapter
  suites, parity, native build-digest tests and lint, CLI/codegen lint.
- JS build/tests/format, docs format, outer Markdown format and current-source
  changed-line domain lint against `origin/feat/1586-identity-conformance`.
- Clock/executor/Node guards, documentation-proposal/release/response-diff
  scripts, Fastly deadline fixtures and both worker deadline runtime fixtures.

Use the repository-pinned tools. The focused commands supplement these gates;
this plan is not an execution receipt. Record failures, unexecuted paths and
actual revisions separately. No production publisher/HTML finalization change
is included, so the conditional EOF gates are not triggered by this correction.

## Task 4: Stack and handoff scope

The PR targets #1613. Direct child #1617 and its descendants need their own
combined-tree verification when integrating the correction. Sibling #1622 also
changes `post_delivery.rs`; no automatic merge, rebase or SDK change is part of
this delivery.

The regression exercises the pull-sync provider already present below #1613;
there is no remaining handoff to port a deleted core test to #1487/#1489.
#1556 closure is limited to current Fastly identity traffic. Distinguish
request-setting independence from production-client/TLS-handshake evidence
and from other platforms' TLS policies.

## Out of scope

- Removing `proxy.certificate_check` from the configuration schema.
- Adding a per-request certificate toggle or changing platform SSL policy.
- Live TLS probes, deployment or production cache qualification.
- Changes to the identity conformance suite or another PR's branch.
