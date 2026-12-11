# One First-Party GPT Bootstrap URL Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans or superpowers:subagent-driven-development. Follow repository instructions for centralized implementation and independent review.

**Goal:** A preloaded `gpt.js` downloads once with Trusted Server, whether the page loads it with a static tag or inserts it at runtime.

**Architecture:** The server rewriter and the TSJS guard both map the GPT bootstrap to `/integrations/gpt/script` plus the original query. The script route forwards that query to `script_url`. Both sides are tested against rows in the shared SDK URL corpus. The rest of the GPT cascade is unchanged.

**Tech Stack:** Rust 2024, `url`, `lol_html`, TypeScript, Vitest with jsdom, Playwright, Viceroy, the Next.js test fixture.

**Design:** [One first-party URL for the GPT bootstrap](../specs/2026-12-07-1757-gpt-bootstrap-url-design.md).

**Issue:** [#1757](https://github.com/IABTechLab/trusted-server/issues/1757).

Work on branch `fix/1757-gpt-bootstrap-url`. Do not push, open a pull request or comment on GitHub without approval. The work lands as one sentence-case, imperative commit with no prefix.

## Task 1. Browser regression test (fails first)

**Files:**

- Create `crates/trusted-server-integration-tests/fixtures/configs/trusted-server.gpt.toml`.
- Create `crates/trusted-server-integration-tests/fixtures/frameworks/nextjs/app/gpt-bootstrap/[variant]/route.ts`.
- Modify `crates/trusted-server-integration-tests/browser/helpers/infra.ts`.
- Create `crates/trusted-server-integration-tests/browser/tests/nextjs/gpt-bootstrap-preload.spec.ts`.

Steps:

- [x] Write `trusted-server.gpt.toml` from the shape of `trusted-server.trace-auth.toml`. Keep the publisher, EC, request-signing and proxy tables. Drop the trace handlers and `gpt_diagnostics`. Add `[integrations.gpt]` with `enabled = true`, `rewrite_script = true` and `script_url = "https://ads.example.com/gpt.js"`. Leave the auction disabled.
- [x] Write the Next.js route handler. It returns `text/html` for `static` and `runtime` and 404 for anything else. Both pages have `<link rel="preload" href="https://securepubads.g.doubleclick.net/tag/js/gpt.js?network-code=123" as="script">`. `static` adds `<script async src>` with the same URL. `runtime` creates and appends the script on `DOMContentLoaded`. Use fictional text only.
- [x] In `infra.ts`, move the generator-path lookup out of `startViceroy` into an exported `viceroyConfigGeneratorPath()`. It keeps honouring `VICEROY_CONFIG_GENERATOR_PATH`. `startViceroy` calls it, so its behaviour does not change.
- [x] Write the spec. Skip it unless `readState().framework === "nextjs"`. In `beforeAll`:
  - make a temporary directory;
  - run the generator with `--template fixtures/configs/viceroy-template.toml --app-config fixtures/configs/trusted-server.gpt.toml --origin-url http://127.0.0.1:${INTEGRATION_ORIGIN_PORT:-8888} --output <tmp>/viceroy.toml`;
  - start Viceroy on it with `startViceroy(WASM_BINARY_PATH or the default release path, <tmp>/viceroy.toml)`.

  In `afterAll`, stop Viceroy and remove the directory.

- [x] For each variant, route `**/integrations/gpt/**` to a stub that runs `window.__gptStubRuns = (window.__gptStubRuns || 0) + 1`, and record each request URL. Route any HTTP or HTTPS request to `securepubads.g.doubleclick.net` to `abort()` and record it. Collect console messages. Load the page, wait for `load`, then wait 4 seconds.
- [x] Assert:
  - exactly one request to `/integrations/gpt/script?network-code=123`;
  - no request to `/integrations/gpt/tag/js/gpt.js`;
  - `__gptStubRuns === 1`;
  - no GPT-host request;
  - no console message containing `was preloaded using link preload but not used`.
- [x] Run `./scripts/integration-tests-browser.sh tests/nextjs/gpt-bootstrap-preload.spec.ts`. Expect `static` to fail only on the query assertion (today's rewriter drops it) and `runtime` to fail on the request count and the console warning. If `static` also shows two requests or the warning, Playwright interception is breaking preload reuse. Switch to the fallback in the spec's Browser section before continuing.

## Task 2. Shared corpus rows and Rust test helpers (fail first)

**Files:**

- Modify `crates/trusted-server-js/lib/test/fixtures/sdk-url-ownership.json`.
- Modify `crates/trusted-server-core/src/integrations/sdk_url_test_support.rs`.
- Modify the test modules in `crates/trusted-server-core/src/integrations/lockr.rs` and `permutive.rs`.
- Modify the test module in `crates/trusted-server-core/src/integrations/gpt.rs`.
- Modify `crates/trusted-server-js/lib/test/integrations/lockr/url_collision.test.ts` and `test/integrations/gpt/script_guard.test.ts`.

Steps:

- [x] Add `bootstrapRoute` to the existing GPT bootstrap rows and add the rows listed in the spec's Shared corpus table. Keep the existing order: GPT rows next to the other GPT rows, proxied rows next to "already proxied GPT".
- [x] In `sdk_url_test_support.rs`, add `bootstrap_route: Option<String>` to `SdkUrlCase`. Change `assert_sdk_url_rewrite` and `assert_sdk_html_attribute_rewrite` to take `expected: Option<&str>` in place of `sdk_path`. Add `SdkUrlCase::owned_by(id)` and `SdkUrlCase::server_html_owned_by(id)` so callers keep the current owner logic. Update the Lockr and Permutive corpus tests to pass `case.owned_by(ID).then_some(SDK_PATH)` and the HTML variant. Run `cargo test -p trusted-server-core -- integrations::lockr::tests integrations::permutive::tests`; they must still pass.
- [x] In `gpt.rs`, add `gpt_bootstrap_rewrite_matches_shared_corpus`. Assert that every row with `bootstrap_route` has owner `gpt`. Then call both helpers with `case.bootstrap_route.as_deref()`.
- [x] Add a Rust test that rewrites `<script src="https://securepubads.g.doubleclick.net/tag/js/gpt.js?a=1&amp;b=2"></script>` with the GPT rewriter through `lol_html::rewrite_str`, as `assert_sdk_html_attribute_rewrite` does, and expects `src="/integrations/gpt/script?a=1&amp;b=2"`.
- [x] Run `cargo test -p trusted-server-core -- integrations::gpt`. Record the failures: the corpus and `&amp;` tests fail on the dropped query and the new spellings.
- [x] In `url_collision.test.ts`, add `bootstrapRoute?: string` to `UrlCase`. In `expectedSrc`, return `${origin}${bootstrapRoute}` when the effective owner is `gpt` and the row has one.
- [x] In `script_guard.test.ts`, for every corpus row with `bootstrapRoute`, assert that `script.src`, `setAttribute('src')`, a dynamically appended `<link rel="preload" as="script">` and `document.write('<script src="…">')` all produce the origin plus `bootstrapRoute`. Add the seam test from the spec.
- [x] Run `cd crates/trusted-server-js/lib && npx vitest run test/integrations/gpt test/integrations/lockr/url_collision.test.ts`. Record the failures: the new GPT expectations fail, everything else passes.

## Task 3. TSJS guard maps the bootstrap to the script route

**Files:** `crates/trusted-server-js/lib/src/integrations/gpt/script_guard.ts`.

- [x] Add `BOOTSTRAP_PATH = '/tag/js/gpt.js'` and `BOOTSTRAP_ROUTE = '/integrations/gpt/script'`. In `rewriteUrl`, when `parsed.pathname.toLowerCase() === BOOTSTRAP_PATH`, return `${protocol}://${host}${BOOTSTRAP_ROUTE}${parsed.search}`. Leave every other path on the current path-preserving branch.
- [x] Update the header comment and the `rewriteUrl` doc comment to describe both mappings.
- [x] Run the Task 2 Vitest command. The GPT and collision tests pass. If the encoding row disagrees with jsdom, stop and report it rather than changing the row.
- [x] Run `npx vitest run`, `npm run lint` and `npm run format` in `crates/trusted-server-js/lib`.

## Task 4. Server rewriter and script route keep the query

**Files:** `crates/trusted-server-core/src/integrations/gpt.rs`.

- [x] Replace `is_gpt_script_url` with `bootstrap_route(url: &str) -> Option<String>`. It parses with `parse_sdk_network_url`, checks the host and the `/tag/js/gpt.js` path case-insensitively, and returns `/integrations/gpt/script` plus `?<query>` when the query is non-empty. Keep the doc comment's note that `script_url` decides the upstream. Point it at the shared corpus, as Lockr and Permutive do.
- [x] `rewrite` returns `AttributeRewriteAction::replace` with that route, or `keep`.
- [x] Add tests for `build_script_url`: no query, empty query, a query on a bare `script_url`, and a query on a `script_url` with its own query (`…/gpt.js?v=1` plus `network-code=123` gives `…/gpt.js?v=1&network-code=123`).
- [x] Add `build_script_url(script_url: &str, query: Option<&str>) -> Result<String, Report<TrustedServerError>>` next to `build_upstream_url`. Build it with `url::Url` so an existing query is joined with `&`. `handle_script_serving` calls it with `req.uri().query()` and logs the final URL.
- [x] Update the existing matcher and rewriter tests. Keep the negative cases: the query-mention loader, the path-mention asset, and a different host. Update the module docs at the top of `gpt.rs`.
- [x] Run `cargo test -p trusted-server-core -- integrations::gpt integrations::js_asset_proxy integrations::lockr integrations::permutive`.

## Task 5. Documentation

**Files:** `docs/guide/integrations/gpt.md`, `docs/guide/api-reference.md`, `CHANGELOG.md`.

- [x] In `gpt.md`, update the flow diagram, the "HTML attribute rewriting" step, the `script_url` description and the endpoint list. State that both rewriters use `/integrations/gpt/script`, that the query is kept and forwarded to `script_url`, and that `/tag/*` remains for the cascade. Keep edits out of the sections PR #1460 changes, which start at "Successful proxy responses include…", where possible.
- [x] In `api-reference.md`, update the GPT row near line 1141 to say `/script` forwards its query to `script_url`.
- [x] Add a `### Fixed` entry under `## [Unreleased]` in `CHANGELOG.md`.
- [x] Run `cd docs && npm run format`.

## Task 6. Verification

- [x] Rerun `./scripts/integration-tests-browser.sh tests/nextjs/gpt-bootstrap-preload.spec.ts`. Both variants pass.
- [x] Run the full CI gate list in `AGENTS.md`. Reuse passing results while their inputs are unchanged. Include the URL-host lint with `--changed-vs origin/main`. `securepubads.g.doubleclick.net`, `example.com` and `127.0.0.1` are already allowlisted.
- [ ] Skipped. Optional: rerun the original reproduction against real GPT in a local lab instance built from the committed HEAD. The lab tool requires EdgeZero dependencies pinned by `rev`, and `main` pins them by `tag`, so it cannot build this branch. The browser spec covers the same reproduction with a stubbed GPT body.
- [x] Get an independent review of the diff against the spec.
- [x] Report the checks and their results, anything skipped, and any merge overlap with PR #1460.

## Risks

- Playwright interception might change how Chrome reuses the preload. Task 1 shows this through the static control before any fix lands.
- The Rust `url` crate and jsdom might serialize a query differently. The encoding row catches this. Resolve it by changing code, never the expectation.
- PR #1460 touches the end of the `gpt.rs` test module and the later sections of `gpt.md`. Expect small textual conflicts only.

## Outcome

### Deviations from the plan

- The empty-query case (`gpt.js?`) is not a shared corpus row. jsdom 28 throws when an element's `src` or `href` getter reads any URL ending in a bare `?`, and the collision and preload tests read those getters. A Rust `bootstrap_route` test and a TSJS `script.src` test cover it instead.
- The `document.write` layer of the guard skipped HTML that did not contain the lowercase GPT host, so the "GPT uppercase" row failed through `document.write`. Its fast path now compares case-insensitively.
- `build_script_url` returned a `Result`, so an invalid `script_url` became a GPT integration error rather than a panic. After the second review, `GptIntegration::new` parses `script_url` once and returns that error from `build()`, and `build_script_url` takes the parsed URL and cannot fail.
- After independent review: a handler-level test now checks that `/integrations/gpt/script?network-code=123` fetches `script_url` with the query appended; the browser spec always removes its temporary directory and also traps plain-HTTP GPT-host requests; the Next.js route looks variants up in a `Map`; and documentation examples use `publisher.example.com`.
- After a second review: the server rewriter decodes numeric character references such as `&#038;` before matching, so their `#` no longer cuts the bootstrap query short; the corpus field is named `bootstrapRoute` to match `BOOTSTRAP_ROUTE`; Lockr and Permutive share one corpus assertion; the TSJS tests share one `UrlCase` type from `test/fixtures/sdk_url_cases.ts`; and the GPT markup tests reuse the `lol_html` harness from `sdk_url_test_support.rs`.

### Results

- Browser spec before the fix: the runtime page made two requests, `/integrations/gpt/script` and `/integrations/gpt/tag/js/gpt.js?network-code=123`, and the console listener captured Chrome's unused-preload warning. The static page made one request and reused the preload, failing only on the dropped query. After the fix both pages pass.
- Results below are from the branch rebased onto `main` at `6ad873ba9`, which includes the identity integration merge (#1608). The handler test moved to the `ScriptedHttpClient` outbound test client, and `trusted-server.gpt.toml` follows the new `ec_store` and `[proxy]` fixture conventions.
- Full browser suite: Next.js 59 passed and 2 skipped (WordPress-only); WordPress 36 passed and 25 skipped (Next.js-only).
- Rust: `cargo fmt`, all eight clippy aliases, `test-fastly` (4,664 passed), `test-fastly-reuse` (278), `test-axum` (168), `test-cloudflare` (81), `test-spin` (98), the Axum `geo-cloudfront` (183), `geo-kv` (169) and `aws-dynamodb-ec` (168) suites, parity and adapter identity guard (53), the native core tests and clippy (13), and the identity and geo conformance library tests all pass.
- JS: 3,769 Vitest tests pass; lint, format and build pass.
- Runtime fixtures: Fastly deadline, proxy-policy, identity conformance and geo consent fixtures under Viceroy 0.22.0, and the Cloudflare and Spin deadline and request-store fixtures, pass.
- Docs and repository Markdown format, wasm clock lint, documentation proposal scripts, CI Node pin guard, release producer checks, Fastly response diff test, core executor lint, provider helper tests, runtime environment guard, native AWS wrapper check and the URL-host lint on added lines pass.
- Left to CI, because this change does not touch their inputs: the production health/startup smoke scripts, the native AWS Terraform example, the native container image and the stock celld records tests.
- An independent review by a different model family found nothing blocking. It noted that the guard would also rewrite non-HTTP(S) spellings of the GPT host, which Rust rejects; browsers do not load scripts from those schemes, so this is left as is.
