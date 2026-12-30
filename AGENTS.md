# AGENTS.md

> Single source of truth for all AI coding agents (Claude Code, Codex, Cursor,
> etc.). `CLAUDE.md` is a symlink to this file, kept for tools that look it up
> by name.

## Project Overview

Rust-based edge computing application targeting **Fastly Compute**. Handles
Edge Cookie (EC) ID generation, ad serving with consent signal extraction
and enforcement, real-time bidding integration, and publisher-side
JavaScript injection.

## Workspace Layout

```
crates/
  trusted-server-core/                  # Core library — shared logic, integrations, HTML processing
  trusted-server-adapter-fastly/        # Fastly Compute entry point (wasm32-wasip1 binary)
  trusted-server-adapter-axum/          # Axum dev server entry point (native binary)
  trusted-server-adapter-cloudflare/    # Cloudflare Workers entry point (wasm32-unknown-unknown binary)
  trusted-server-adapter-spin/          # Fermyon Spin entry point (wasm32-wasip1 component)
  trusted-server-cli/                   # Host-target `ts` operator CLI
  trusted-server-release/               # Host-target release producer and package inspection
  trusted-server-identity-providers/    # Server-side identity provider kinds (used by the Fastly adapter and the CLI)
  trusted-server-js/                    # TypeScript/JS build — per-integration IIFE bundles
    lib/         # TS source, Vitest tests, esbuild pipeline
```

Supporting files: `edgezero.toml`,
`crates/trusted-server-adapter-fastly/fastly.toml`,
`trusted-server.example.toml`, `.env.dev`, `rust-toolchain.toml`,
`CONTRIBUTING.md`. Operator-owned `trusted-server.toml` files are gitignored.

## Toolchain

| Tool        | Version / Target                          |
| ----------- | ----------------------------------------- |
| Rust        | 1.100.1 (pinned in `rust-toolchain.toml`) |
| WASM target | `wasm32-wasip1`                           |
| Node        | 26.15.0 (from `.tool-versions`)           |
| Fastly CLI  | 17.3.0 (from `.tool-versions`)            |
| Viceroy     | 0.23.0 (from `.tool-versions`)            |
| Wasmtime    | 51.0.1 (from `.tool-versions`)            |
| Spin        | 4.3.1 (from `.tool-versions`)             |
| Wrangler    | 4.172.1 (from `.tool-versions`)           |
| AWS CLI     | 2.36.45 (from `.tool-versions`)           |
| Terraform   | 1.16.2 (from `.tool-versions`)            |

---

## Build & Test Commands

### Rust

```bash
# Build (per-target aliases — bare `cargo build` fails at the workspace root)
cargo build-fastly && cargo build-axum && cargo build-cloudflare

# Production build for Fastly
cargo build --package trusted-server-adapter-fastly --release --target wasm32-wasip1

# Run locally with Fastly simulator
fastly compute serve -C crates/trusted-server-adapter-fastly

# Deploy to Fastly (managed path; links logical stores to the version)
EDGEZERO_MANIFEST="<release-root>/edgezero.toml" \
  ts deploy --adapter fastly --service-id <service-id> --application-release "<release-root>"

# Run Axum dev server (native — no Viceroy)
# Prepare config and secrets first: docs/guide/getting-started.md, Option B.
cargo run -p trusted-server-adapter-axum

# Test Axum adapter only
cargo test-axum

# Check Cloudflare adapter (native)
cargo check -p trusted-server-adapter-cloudflare

# Check Cloudflare adapter (WASM target — alias for the full command)
cargo check-cloudflare

# Test Cloudflare adapter (native host)
cargo test-cloudflare

# Check Spin adapter (native)
cargo check -p trusted-server-adapter-spin

# Check Spin adapter (WASM target)
cargo check-spin

# Test Spin adapter (native host)
cargo test-spin

# Production-style Spin WASM artifact used by crates/trusted-server-adapter-spin/spin.toml
cargo build --package trusted-server-adapter-spin --target wasm32-wasip1 --features spin --release

# Optional local Spin runtime smoke, if the Spin CLI is installed
spin up --from crates/trusted-server-adapter-spin
```

### Testing & Quality

```bash
# Run all Rust tests — use workspace aliases (bare `cargo test` fails at the
# workspace root: it compiles the Fastly adapter for the host target).
# See .cargo/config.toml; default-members = [fastly] so Viceroy can locate
# the binary via `cargo run --bin`.
cargo test-fastly      # Fastly adapter + core (wasm32-wasip1 via Viceroy)
cargo test-fastly-reuse # Fastly adapter with the reusable-sandbox feature on
cargo test-axum        # Axum dev server adapter (native)
cargo test-cloudflare  # Cloudflare Workers adapter (native host)
cargo test-spin        # Spin adapter route tests (native host)

# Core build-digest filesystem and AWS example config tests are native-only.
cargo test -p trusted-server-core --test template_build_digest --test aws_example_config

# Run host-target CLI tests (workspace default target is wasm32-wasip1)
# Use your host triple, for example x86_64-unknown-linux-gnu on CI/Linux
# or aarch64-apple-darwin on Apple Silicon macOS.
# Use the local helper (recommended):
# ./scripts/test-cli.sh
cargo test --package trusted-server-cli --target <host-triple>

# Format
cargo fmt --all -- --check

# Lint by adapter target — target-matched clippy is the blocking gate because
# the workspace has multiple wasm runtimes and runtime-specific SDKs. A plain
# `cargo clippy --workspace --all-features` would trip the cloudflare
# feature's non-wasm32 compile_error! guard.
cargo clippy-fastly
cargo clippy-axum
cargo clippy-cloudflare
cargo clippy-cloudflare-wasm
cargo clippy-spin-native
cargo clippy-spin-wasm

# The CLI and the OpenRTB codegen crate are host-target members that no adapter
# alias covers. CI lints both with the Linux triple pinned; these aliases omit
# `--target` so they reproduce it on any host.
cargo clippy-cli
cargo clippy-codegen

# The native-only core build-digest and AWS example tests are outside the adapter lint aliases.
cargo clippy -p trusted-server-core --test template_build_digest --test aws_example_config -- -D warnings

# Check compilation (per-target aliases — bare `cargo check` fails at the workspace root)
cargo check-fastly && cargo check-axum && cargo check-cloudflare

# JS tests
cd crates/trusted-server-js/lib && npx vitest run

# JS format
cd crates/trusted-server-js/lib && npm run format

# Docs format
cd docs && npm run format

# JS build
cd crates/trusted-server-js/lib && node build-all.mjs
```

### Install prerequisites

```bash
cargo install viceroy --version 0.23.0 --locked --force
```

---

## Coding Conventions

### Rust Style

- Use the **2024 edition** of Rust.
- Prefer `derive_more` over manual trait implementations.
- Use `#[allow(lint)]` to suppress lints when necessary.
- Use `rustfmt` to format code.
- Invoke clippy with `--all-targets --all-features -- -D warnings`.
- Use `cargo doc --no-deps --all-features` for checking documentation.

### Type System

- Create strong types with **newtype patterns** for domain entities.
- Consider visibility carefully — avoid unnecessary `pub`.

```rust
#[derive(Debug, Copy, Clone, Eq, Hash, PartialEq, derive_more::Display)]
pub struct UserId(Uuid);
```

### Function Arguments

- Functions should **never** take more than 7 arguments — use a struct instead.
- Take references for immutable access, mutable references for modification. Only take ownership when the function consumes the value.
- Prefer `&[T]` instead of `&Vec<T>`.
- Never use `impl Into<Option<_>>` — it hides that `None` can be passed.

### `From` / `Into`

- Prefer `From` implementations over `Into` — the compiler derives `Into` automatically.
- Prefer `Type::from(value)` over `value.into()` for clarity.
- For wrapper types (`Cow`, `Arc`, `Rc`, `Box`), use explicit constructors.

### Allocations

- Minimize allocations — reuse buffers, prefer borrowed data.
- Balance performance and readability.

### Naming Conventions

- Avoid abbreviations unless widely recognized (e.g., `Http`, `Json` — not `Ctx`).
- Do not suffix names with their types (`users` not `usersList`).

### Import Style

- No local imports within functions or blocks.
- `use super::*` is acceptable in `#[cfg(test)]` modules only.
- Never use a prelude `use crate::prelude::*`.
- Use `use Trait as _` when you only need trait methods, not the trait name.

### Comments and Assertions

- Place comments on separate lines **above** the code, never inline.
- All `expect()` messages should follow the format `"should ..."`.
- Use descriptive assertion messages: `assert_eq!(result, expected, "should match expected output")`.

### Crate Preferences

- `log` for instrumentation. EdgeZero installs the backend on every adapter.

---

## Error Handling

- Use `error-stack` (`Report<MyError>`) — not anyhow or eyre.
  - **Exception**: `crates/trusted-server-adapter-spin/src/lib.rs` entry point returns `anyhow::Result` because `edgezero_adapter_spin::run_app` forces this type at the WASM FFI boundary. Do not use `anyhow` anywhere else.
- Use `Box<dyn Error>` only in tests or prototyping.
- Use concrete error types with `Report<E>`.
- Use `ensure!()` / `bail!()` macros for early returns.
- Import `Error` from `core::error::` instead of `std::error::`.
- Use `change_context()` to map error types, `attach()` for debug info.
- Define errors with `derive_more::Display` (not thiserror):

```rust
#[derive(Debug, derive_more::Display)]
pub enum MyError {
    #[display("Resource `{id}` not found")]
    NotFound { id: String },
    #[display("Operation timed out after {seconds}s")]
    Timeout { seconds: u64 },
}

impl core::error::Error for MyError {}
```

---

## Testing Strategy

- Unit tests live alongside source files under `#[cfg(test)]` modules.
- Uses **Viceroy** for local Fastly Compute simulation.
- GitHub Actions CI runs format and test workflows.
- Structure tests with **Arrange-Act-Assert** pattern.
- Test both happy paths and error conditions.
- Use `expect()` / `expect_err()` with `"should ..."` messages instead of `unwrap()`.
- Use `json!` macro instead of raw JSON strings.
- Follow the same code quality standards in test code as production code.
- For JS tests: use `vi.hoisted()` for mock definitions referenced in `vi.mock()` factories.

---

## Documentation Standards

- Each public item must have a doc comment.
- Begin with a single-line summary, blank line, then details.
- Always use intra-doc links (`[`Item`]`) for referenced types.
- Document errors with `# Errors` section for all fallible functions.
- Document panics with `# Panics` section.
- Add `# Examples` sections for public API functions.
- Add `# Performance` sections for performance-critical functions.
- Skip documentation for standard trait implementations unless behavior is unique.
- Use `cargo doc --no-deps --all-features` to verify.

---

## Logging Practices

- Use `log` crate level-specific macros: `log::info!`, `log::debug!`, `log::trace!`, `log::warn!`, `log::error!`.
- Provide context in log messages with format strings.
- Format messages with present-tense verbs.
- Never install a logger in Trusted Server. EdgeZero installs the backend on
  every adapter, and its managed setup fails when another logger is installed.

## Other guidelines

- Use only example or fictional information in comments, tests, docs, examples,
  and similar non-runtime materials. (e.g. use example.com for URLs by default)
- Do not write or commit real domains, customer names, credentials,
  configuration values, or other potentially sensitive real-world information in
  comments, tests, docs, or examples.
- The one exception is hosts. A real host may appear when the URL-host
  allowlist in `crates/trusted-server-cli/src/commands/dev/lint/domains.rs`
  covers it or the line carries an `allow-domain: <host>` suppression comment.
  Use the file's comment syntax: `//`, `#`, `<!-- -->`, or `*` followed by
  whitespace. New allowlist entries need a justification comment and review
  under the [allowlist maintenance policy](docs/superpowers/specs/2026-05-18-check-domains-design.md#allowlist-maintenance-policy).
  Per-line suppressions also need review.

---

## Git Commit Conventions

- Be descriptive and concise.
- Use sentence case (capitalize first word).
- Imperative, present-tense style.
- No semantic prefixes (`fix:`, `feat:`, `chore:`).
- No bracketed tags (`[Docs]`, `[Fix]`).
- Follow the detailed guidelines in `CONTRIBUTING.md`.

Good: `"Add feature flags to Real type tests that require serde"`
Bad: `"fix: added feature flags"`

---

## Integration System

Integrations register in Rust via:

```rust
IntegrationRegistration::builder(ID)
    .with_proxy()
    .with_attribute_rewriter()
    .with_head_injector()
    .build()
```

- Integration IDs match JS directories. Prebid uses `.without_js()`: `ts prebid client` packages its installer with the publisher's Prebid script.
- `creative` is JS-only (no Rust registration); `nextjs`, `aps`, `adserver_mock` are Rust-only.
- Integrations opt into deferred loading via `.with_deferred_js()` on the registration builder. Deferred modules are served as separate `<script defer>` tags instead of being concatenated into the main bundle.
- `IntegrationRegistry::js_module_ids_immediate()` returns modules for the main bundle; `js_module_ids_deferred()` returns modules loaded with `defer`.

## JS Build Pipeline

- `build-all.mjs` discovers `src/integrations/*/index.ts` and builds each as a separate IIFE.
- Output: `dist/tsjs-core.js`, `dist/tsjs-{integration}.js` from `npm run build`. `build.rs` passes `--out-dir` to build the same files into a private `OUT_DIR/tsjs-dist`, validates the set, and never reads `dist/`.
- `build.rs` auto-generates `tsjs_modules.rs` with `include_str!()` for each discovered file.
- `bundle.rs` provides `concatenate_modules(ids)` and `concatenated_hash(ids)` APIs.
- Runtime: Rust server concatenates core + enabled integration JS files at request time.

---

## Configuration Files

| File                                               | Purpose                                                                                           |
| -------------------------------------------------- | ------------------------------------------------------------------------------------------------- |
| `edgezero.toml`                                    | EdgeZero app/platform manifest and logical stores                                                 |
| `crates/trusted-server-adapter-fastly/fastly.toml` | Fastly service configuration and build settings                                                   |
| `trusted-server.example.toml`                      | Source-controlled Trusted Server app-config template                                              |
| `trusted-server.toml`                              | Operator-owned app config; gitignored; `ts config push` publishes it as an EdgeZero blob envelope |
| `rust-toolchain.toml`                              | Pins Rust version to 1.100.1                                                                      |
| `.env.dev`                                         | Local development environment variables                                                           |

---

## CI Gates

Superseded PR runs are cancelled: each workflow's `concurrency` group is the PR
number for a run's first attempt. Re-runs, pushes to `main` and manual runs get
a group per run, so none of them is cancelled, and re-running an older push
cannot cancel the current head's checks. `integration-tests.yml`, `health-startup-contract.yml`,
`worker-auction-deadlines.yml` and `stock-celld-records.yml` skip
documentation-only PRs through a `pull_request` `paths` filter (`docs/**` and
root-level `*.md` are ignored). Documentation that Rust embeds with
`include_str!` must be re-included in each filter, currently
`docs/guide/integration-guide.md`; `scripts/tests/ci-doc-paths.test.mjs`
fails when one is missing. `test.yml` and `format.yml` hold required checks and
are never path-filtered. In `test.yml`, the Linux leg of the `ts CLI, native`
job runs the plain CLI tests, then `./scripts/test-cli.sh --browser-only` (the
ignored browser fixtures, with their zero-match guard) on the same build; the
later Linux checks run under `!cancelled()`, so a Chrome-only failure cannot
skip them. The core benchmark smoke test runs as
`cargo test -p trusted-server-core --bench html_processor_bench --bench consent_decode`.
Never use `cache: npm` on `actions/setup-node`: it saves a per-PR copy on every
miss and evicts main's caches; the `cargo fmt` job fails on it. Restore with
`.github/actions/npm-cache` and save with `actions/cache/save` only on pushes
to `main`. Rust cache keys are grouped
by target directory, profile and mode, with one saver per key; some restore-only
jobs only partly match their saver's compiled units. `setup-rust` passes
`cache-on-failure: false`. Keys and their savers: `rust-native` (`test-axum`),
`rust-cli` (`test-cli`), `rust-wasip1` (`test-rust`), `rust-release-wasip1`
(health-startup Fastly), `rust-wasm-unknown` (`test-cloudflare`),
`rust-release-wasm-unknown` (health-startup Cloudflare), `cargo-spin` and
`cargo-clippy`. Each saver passes `save-cache: "true"`; `setup-rust` restores
only by default. Reuse a key instead of
adding a per-job one, and check total cache size before adding any.

Every PR must pass:

1. `cargo fmt --all -- --check`
2. `cargo clippy-fastly && cargo clippy-axum && cargo clippy-cloudflare && cargo clippy-cloudflare-wasm && cargo clippy-spin-native && cargo clippy-spin-wasm && cargo clippy-cli && cargo clippy-codegen`
3. `cargo test-fastly && cargo test-fastly-reuse && cargo test-axum && cargo test-cloudflare && cargo test-spin`, then the Axum Geo feature suites `cargo test --locked -p trusted-server-adapter-axum --features geo-cloudfront` and `cargo test --locked -p trusted-server-adapter-axum --features geo-kv`
4. `cargo test --manifest-path crates/trusted-server-integration-tests/Cargo.toml --test parity --test adapter_identity_guard`
5. JS build and test (`cd crates/trusted-server-js/lib && npx vitest run`)
6. JS format (`cd crates/trusted-server-js/lib && npm run format`)
7. Docs format (`cd docs && npm run format`)
8. Markdown format outside `docs/` (requires `cd docs && npm ci` first): `docs/node_modules/.bin/prettier --config docs/.prettierrc --check "*.md" ".claude/**/*.md" ".github/**/*.md" "crates/**/*.md" "scripts/**/*.md" "tinybird/**/*.md"`; fix with `--write` in place of `--check`
9. Native core build-digest and AWS example config tests and lint (`cargo test -p trusted-server-core --test template_build_digest --test aws_example_config` and `cargo clippy -p trusted-server-core --test template_build_digest --test aws_example_config -- -D warnings`)
10. Wasm clock lint: `scripts/lint-wasm-clock.sh` (crates built into the Cloudflare Worker must use `web_time`, not the `std::time::{Instant,SystemTime}` `now`/`elapsed` methods, which panic there)
11. Documentation proposal scripts: `shellcheck scripts/docs-proposal/*.sh && node --test scripts/docs-proposal/hunks.test.mjs && scripts/docs-proposal/test.sh`
12. URL-host linter on lines the PR adds (`lint-domains` job, PRs only); run it locally with `cargo run --manifest-path crates/trusted-server-cli/Cargo.toml --target <host-triple> --bin ts -- dev lint domains --changed-vs origin/main`, using the PR's base branch in place of `main` when it targets another branch
13. CI Node pin guard (`format.yml` job `repository scripts`, as are items 11, 16, 17, 19 and 24, plus the CLAUDE.md symlink guard): `node --test scripts/check-ci-node-pin.test.mjs && node scripts/check-ci-node-pin.mjs` with the `.tool-versions` Node (every CI job that compiles Rust sets up the `.tool-versions` Node before its first cargo step)
14. Fastly absolute-deadline network fixtures under Viceroy (the harness builds the adapter test binary itself): `node crates/trusted-server-adapter-fastly/tests/deadline-origin.mjs "$(command -v viceroy)"`; the creative-proxy identity policy fixture, `node --test crates/trusted-server-adapter-fastly/tests/proxy-policy-origin.test.mjs && node crates/trusted-server-adapter-fastly/tests/proxy-policy-origin.mjs "$(command -v viceroy)"`; and the identity conformance launcher, `node --test scripts/test-identity-conformance.test.mjs && node scripts/test-identity-conformance.mjs fastly` with `cargo test -p trusted-server-core --lib identity_conformance`
15. Worker auction-deadline runtime fixtures (`worker-auction-deadlines.yml`): build and lint the runtime fixture, then run it under the local runtime. For Cloudflare, `cargo build --locked -p trusted-server-adapter-cloudflare --example deadline-runtime --target wasm32-unknown-unknown --features cloudflare` and `node scripts/test-worker-auction-deadlines.mjs cloudflare --runtime "$(command -v wrangler)"` (requires wrangler and the `Cargo.lock` wasm-bindgen CLI). For Spin, `cargo build --locked -p trusted-server-adapter-spin --example deadline-runtime --target wasm32-wasip1 --features spin` and `node scripts/test-worker-auction-deadlines.mjs spin --runtime "$(command -v spin)"`. The request-store fixture follows the same steps with `--example store-runtime` in place of `--example deadline-runtime`: check its harness with `node --test scripts/test-runtime-stores.test.mjs`, build it, then run `node scripts/test-runtime-stores.mjs cloudflare --runtime "$(command -v wrangler)"` or `node scripts/test-runtime-stores.mjs spin --runtime "$(command -v spin)"`. CI lints each fixture with the same `cargo clippy` arguments plus `-- -D warnings`
16. Release workflow and producer checks: `shellcheck scripts/release/*.sh` and run each `scripts/release/test-*.sh` with Bash. The release shell tests include the GitHub Packages mirror. The Rust release producer has separate host tests below.
17. Fastly response diff script: `node --test scripts/fastly-response-diff.test.mjs` with the `.tool-versions` Node
18. Core executor lint: `scripts/lint-core-block-on.sh` (core production code must await, never call `futures::executor::block_on`; adapters bridge at their entry points)
19. Native provider acceptance script helpers: `node --test 'scripts/tests/*.test.mjs'` with the `.tool-versions` Node. CI runs only these helper tests and never starts Axum against the AppConfig Agent or Secrets Manager, so run the full Docker acceptance, `node scripts/test-native-providers.mjs <absolute binary path>` against a build with `aws-appconfig-agent,aws-secrets-manager`, locally before changing provider-selected startup
20. Production health/startup contract (`health-startup-contract.yml`): `./scripts/smoke-fastly.sh`, `./scripts/smoke-axum.sh`, `./scripts/smoke-cloudflare.sh`, and `./scripts/smoke-spin.sh`, using the pinned runtimes and Node from `.tool-versions`; `node --test scripts/smoke-fixtures.test.mjs` checks their Node fixtures. These build production artifacts without `test-utils`; any explicit artifact override must point to a fresh build of the tested revision. See `scripts/README.md` for prerequisites and retained diagnostics.
21. Serving runtime process-environment guard: `scripts/test-runtime-env.sh && scripts/lint-runtime-env.sh`. Production code must use `trusted_server_core::runtime_env!` with a compile-time `TRUSTED_SERVER__` name or a justified Fastly metadata exception. Build scripts, compile-time inputs, tests, operator tools, platform bindings and EdgeZero internals are outside this gate.
22. Native Axum feature suites: `cargo test --locked -p trusted-server-adapter-axum --features geo-cloudfront`, `--features geo-kv` and `--features aws-dynamodb-ec`, each run on its own
23. Native AWS example (`native-aws-workload.yml`), with the `.tool-versions` Terraform and Node: `node --test deploy/examples/native-aws-workload/test-workflow.mjs deploy/examples/native-aws-workload/test-operator-guide.mjs`, then `terraform fmt -check -recursive`, `terraform init -backend=false -input=false -lockfile=readonly` and `terraform validate` in `deploy/examples/native-aws-workload`, its `retained` root and its `bootstrap` root
24. Native AWS runtime wrapper (`format.yml` job `repository scripts`): `shellcheck deploy/runtime/native-aws/entrypoint.sh && node --test deploy/runtime/native-aws/test-entrypoint.mjs`
25. Native container and record image (`native-container.yml`, Docker): `docker build -t ts-rc-local:test .` and `node scripts/test-native-container.mjs ts-rc-local:test`, then the DynamoDB Local record image run, `node scripts/test-native-ec-image.mjs` (see the workflow for its arguments)
26. Stock celld records (`stock-celld-records.yml`): the ignored `real_celld` Axum tests against EdgeZero's stock celld service; the workflow sets up the service and its sentinels
27. Geo consent conformance: `node --test --test-timeout=60000 scripts/test-geo-consent.test.mjs && node scripts/test-geo-consent.mjs "$(command -v viceroy)"` (the real Fastly geo lookup under Viceroy), and the native identity and geo conformance rejection controls: `cargo test -p trusted-server-core --lib identity_conformance && cargo test -p trusted-server-core --lib geo_consent`
28. Native release producer tests and lint: `cargo test --package trusted-server-release --target <host-triple> --locked` and `cargo clippy --package trusted-server-release --target <host-triple> --all-targets --all-features --locked -- -D warnings`. The Axum PR job also builds and packs the production Fastly Wasm, and CI exercises the release process tests on macOS.
29. Ordinary JS release fixtures: `cargo test --package trusted-server-js --target <host-triple> --locked --test release_prebuilt` and `cargo clippy --package trusted-server-js --target <host-triple> --all-targets --all-features --locked -- -D warnings`.
30. CI concurrency policy guard: `node --test scripts/check-ci-concurrency.test.mjs && scripts/check-ci-concurrency.sh` (requires yq v4); every PR-triggered workflow must use `test.yml`'s first-attempt per-PR cancellation block, and every job that does not call a reusable workflow must set `timeout-minutes`
31. Publisher attestation fixtures (requires `cd docs && npm ci` for Ajv, ESLint and Prettier): `node scripts/publisher-attestation/generate.mjs --check && node --test scripts/publisher-attestation/*.test.mjs`; lint with `docs/node_modules/.bin/eslint --config scripts/publisher-attestation/eslint.config.mjs "scripts/publisher-attestation/*.mjs"` and format with `docs/node_modules/.bin/prettier --config docs/.prettierrc --check "scripts/publisher-attestation/*.mjs"`

CI also runs these HTML EOF checks. Run them locally only when changing EOF
finalization, publisher or HTML-processor code:

- Native Rust HTML EOF harness configuration, timing and cleanup: `cargo test --manifest-path crates/trusted-server-integration-tests/Cargo.toml --features html-eof-runtime --test html_eof_runtime` and `cargo clippy --manifest-path crates/trusted-server-integration-tests/Cargo.toml --features html-eof-runtime --test html_eof_runtime -- -D warnings`
- Actual Axum EOF/auction controls: `./scripts/async-html-finalization-local-test.sh axum --auction`
- Actual Fastly EOF/auction controls with repository-pinned Viceroy (the fixture requires 0.19+): `./scripts/async-html-finalization-local-test.sh fastly --release --auction`. The auction control checks empty-bid assembly with a deliberately unreachable bidder. See `scripts/README.md` for retained diagnostics and other runtimes.

---

## Standard Workflow

1. **Read & plan** — understand the request, explore relevant code.
2. **Get approval** — for non-trivial changes, present a plan first.
3. **Implement incrementally** — small, testable changes. Every change should
   impact as little code as possible.
4. **Test after every change** — run the target-matched adapter test for the
   code you changed; before PR handoff, run the full CI gate list above.
5. **Explain as you go** — describe what you changed and why.
6. **If blocked** — explain what's blocking and why.

## Verification & Quality

- **Verify, don't assume**: after implementing a change, prove it works. Run
  tests, check clippy, and compare behavior against `main` when relevant.
  Don't say "it works" without evidence.
- **Plan review**: for complex tasks, review your own plan as a staff engineer
  would before implementing. Ask: is this the simplest approach? Does it touch
  too many files? Are there edge cases?
- **Escape hatch**: if an implementation is going sideways after multiple
  iterations, step back and reconsider. Scrap the approach and implement the
  simpler solution rather than patching a flawed design.
- **Minimal changes**: every change should impact as little code as possible.
  Avoid unnecessary refactoring, docstrings on untouched code, or premature
  abstractions.

---

## Subagents

For complex tasks, use specialized subagents (`.claude/agents/`):

| Agent             | When to use                                                          |
| ----------------- | -------------------------------------------------------------------- |
| `build-validator` | Validate build across native + wasm32-wasip1 targets                 |
| `code-architect`  | Analyze architecture, suggest improvements                           |
| `code-simplifier` | Find and simplify overly complex code                                |
| `verify-app`      | Full verification pipeline (build + test + lint)                     |
| `pr-creator`      | Create well-structured pull requests                                 |
| `pr-reviewer`     | Staff-engineer PR review with inline GitHub comments (user approves) |
| `issue-creator`   | Create GitHub issues with proper types via GraphQL                   |
| `repo-explorer`   | Explore and answer questions about the codebase                      |

### Multi-Phase Workflow (for complex tasks)

1. **Phase 1 — Investigation** (read-only): launch subagents with
   non-overlapping scopes. Each must return concrete findings with file paths.
2. **Phase 2 — Solution proposals** (no edits): propose minimal fix strategies.
   Compare tradeoffs before coding.
3. **Phase 3 — Implementation**: pick one plan (smallest safe change) and
   implement centrally.
4. **Phase 4 — Verification**: run `verify-app` or `build-validator`.
5. **Phase 5 — Ship**: use `pr-creator` to create the PR.

**Default trigger**: use this workflow when work touches 2+ crates or includes
both runtime behavior and build/tooling changes.

### Selection Matrix

| Situation            | Use first         | Optional follow-up                  | Expected output                    |
| -------------------- | ----------------- | ----------------------------------- | ---------------------------------- |
| Unfamiliar code area | `repo-explorer`   | `code-architect`                    | File map and risk hotspots         |
| Multi-crate change   | `repo-explorer`   | `code-architect`, `build-validator` | Change plan and validation scope   |
| CI/build failures    | `build-validator` | `repo-explorer`                     | Failing combos and fault area      |
| Design/API proposal  | `code-architect`  | `repo-explorer`                     | Architecture concerns and options  |
| Cleanup/refactor     | `code-simplifier` | `build-validator`                   | Simplification summary and checks  |
| Pre-PR readiness     | `build-validator` | `verify-app`, `pr-creator`          | Pass/fail report and PR draft      |
| PR review            | `pr-reviewer`     | `code-architect`, `repo-explorer`   | Inline GitHub review with findings |

---

## Slash Commands

| Command           | Purpose                                   |
| ----------------- | ----------------------------------------- |
| `/test-all`       | Run full test suite (Rust + JS)           |
| `/check-ci`       | Run all CI checks locally                 |
| `/verify`         | Full verification: build, test, lint      |
| `/review-changes` | Review staged/unstaged changes for issues |
| `/test-crate`     | Test a specific crate by name             |

---

## Key Files

| File                                                      | Purpose                                              |
| --------------------------------------------------------- | ---------------------------------------------------- |
| `crates/trusted-server-core/src/integrations/registry.rs` | IntegrationRegistry, `js_module_ids()`               |
| `crates/trusted-server-core/src/tsjs.rs`                  | Script tag generation with module IDs                |
| `crates/trusted-server-core/src/html_processor.rs`        | Injects `<script>` at `<head>` start                 |
| `crates/trusted-server-core/src/publisher.rs`             | `/static/tsjs=` handler, concatenates modules        |
| `crates/trusted-server-core/src/ec/`                      | EC identity subsystem (generation, consent, cookies) |
| `crates/trusted-server-core/src/cookies.rs`               | Cookie handling                                      |
| `crates/trusted-server-core/src/consent/mod.rs`           | GDPR and broader consent management                  |
| `crates/trusted-server-core/src/http_util.rs`             | HTTP abstractions and request utilities              |
| `crates/trusted-server-js/build.rs`                       | Builds into `OUT_DIR`, generates `tsjs_modules.rs`   |
| `crates/trusted-server-js/src/bundle.rs`                  | Module map, concatenation, hashing                   |

---

## What NOT to Do

- Do not add unnecessary dependencies without justification.
- Do not use `println!` / `eprintln!` — use `log` macros.
- Do not use `unwrap()` in production code — use `expect("should ...")`.
- Do not use thiserror — use `derive_more::Display` + `impl Error`.
- Do not use wildcard imports (except `use super::*` in test modules).
- Do not commit `.env` files, secrets, or potentially sensitive real-world
  information in comments, tests, docs, examples, or configuration files.
- Do not make large refactors without approval.
- Always run tests and linting before committing.
