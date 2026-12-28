# Isolate documents served through /first-party/proxy

Addresses #1851.

## Problem

`/first-party/proxy` serves upstream responses from the publisher's own origin.
A proxied HTML or SVG document that is opened directly, or embedded by an
unsandboxed frame, runs scripts with the publisher origin's privileges. It can
read first-party cookies that are not `HttpOnly`, use storage, and make
same-origin fetches. The proxy also forwards upstream `Content-Type` without
`X-Content-Type-Options: nosniff`, so the browser may sniff a type other than
the one served.

Creative frames that the TS runtime renders are already sandboxed without
`allow-same-origin` (`CREATIVE_SANDBOX_TOKENS` in
`crates/trusted-server-js/lib/src/core/render.ts`), and a sandbox inherits into
nested frames. The gap is the set of paths that do not go through those
frames.

## Design

### Where

In `finalize_proxy_chain_response` (`proxy.rs`), inside the existing
`if creative { … }` block, after the passthrough header strip. That block runs
for every `ProxyMode::Creative` response: upstream success or error, and the
terminal response after redirects. Adapters route only `GET /first-party/proxy`
to the handler, which always buffers. The `HEAD` and streaming branches of
`finalize_response` are covered as well, but no live route reaches them today.
The block does not run for integration proxies (`ProxyMode::Integration`, for
example Google Tag Manager), which serve publisher-approved scripts and are out
of scope.

### Surviving operator response headers

Every adapter's finalize middleware later applies `[response_headers]`
through `apply_operator_response_headers` (`response_privacy.rs`), which
`insert`s each header. An operator who sets a site-wide
`Content-Security-Policy` or `X-Content-Type-Options` would silently replace
both proxy headers and reopen the hole. The design reuses the
`TerminalPrivateResponse` pattern:

- `finalize_proxy_chain_response` applies both headers and inserts a
  response extension marker, `CreativeDocumentIsolation`, defined in
  `response_privacy.rs`.
- `enforce_creative_document_isolation(response)` in `response_privacy.rs`
  **returns immediately unless the marker is present**. With the marker, it
  ensures that one `Content-Security-Policy` value equals the sandbox
  constant, appending it if absent, and it sets
  `X-Content-Type-Options: nosniff`.
- `apply_operator_response_headers` calls it at its end, where it already
  re-enforces `TerminalPrivateResponse`. Fastly's
  `apply_terminal_response_effects` (`adapter-fastly/src/main.rs`) calls it
  as well. The worker checks every other late header path that runs after the
  handler, such as request-filter effects, on all four adapters, and calls the
  function after each one.

An operator CSP may still replace an upstream CSP. That is existing behavior.
It cannot remove the sandbox.

Responses that Trusted Server generates itself, such as validation errors and
the turned-off `404`, are not proxied documents and are not changed.

### Headers

1. `X-Content-Type-Options: nosniff`. It is inserted on every proxied
   response, replacing any upstream value.
2. `Content-Security-Policy: sandbox allow-forms allow-popups allow-popups-to-escape-sandbox allow-scripts allow-top-navigation-by-user-activation`.
   It is **appended** to every proxied response and never replaces an
   upstream CSP.
   - The browser enforces each CSP header independently, so an upstream
     policy can only tighten the result.
   - CSP `sandbox` applies to documents and to dedicated and shared workers.
     Subresource loads (`<img>`, `<script src>`, stylesheets, fonts) ignore
     it, so applying it to every response type costs nothing for them. It also
     covers document types other than `text/html` and `image/svg+xml`:
     `application/xhtml+xml`, XML with XSLT, a missing Content-Type, PDF and
     plugin views, and any type the browser would render. A proxied worker
     script now runs in an opaque origin, which is the intended isolation.
   - The token set excludes `allow-same-origin`. It matches
     `CREATIVE_SANDBOX_TOKENS` exactly, including
     `allow-top-navigation-by-user-activation`, so creative clicks that target
     `_top` after a user click keep working.

The tokens become a Rust constant, `CREATIVE_DOCUMENT_SANDBOX`, in
`response_privacy.rs`. Its doc comment names `render.ts`'s
`CREATIVE_SANDBOX_TOKENS` as the matching browser-side list, and `render.ts`
gets a one-line comment pointing back. The precedent is APS, which already
serves `sandbox …` with `nosniff` from Rust (`integrations/aps.rs`,
`APS_RENDERER_CSP`).

### Effect on the creative runtime

A proxied document now always runs in an opaque origin, which is the same
condition as a sandboxed `srcdoc` creative. The runtime already handles most
of this:

- `proxy_sign.ts` skips `/first-party/sign` and leaves dynamically inserted
  resources unsigned (#982).
- `click.ts` replaces the CORS-doomed rebuild `fetch` with a GET
  navigation, or a form-POST navigation when the URL is longer than 7000
  bytes.

### Click guard `_top` fix (JS)

The click guard in `click.ts` breaks `_top` clicks today, in sandboxed
`srcdoc` creatives as well as in proxied documents. `handleGuardedClick`
calls `preventDefault()`, and `navigate()` then sets `location.href` for
every target other than `_blank`. A `target="_top"` or `_parent` anchor
therefore navigates the creative frame instead of the top page.
When the anchor has no `target`, `submitRebuildNavigation` sets
`form.target = anchor.getAttribute('target') || '_self'`, which overrides a
`<base target>`. The issue requires `_top` clicks to work, so
this change fixes both:

- **New-tab click.** A middle click, or a primary click with Ctrl, Cmd or
  Shift held, always opens `_blank` with `noopener,noreferrer` and ignores the
  anchor and `<base>` targets, as a native link does. Today's middle click calls
  `window.open(resolved, target, 'noopener,noreferrer')`, which with
  `target="_top"` navigates the publisher's top page, because the `_top`
  keyword resolves before `noopener`. This is an existing bug, and honoring
  `<base target>` would widen it.
- **Effective target**, for any other click: the anchor's `target`, else
  `document.querySelector('base[target]')`'s target, else `_self`. Match only
  the reserved keywords `_blank`, `_self`, `_parent` and `_top` ASCII
  case-insensitively. Named targets keep their original case, because browsing
  context names are case-sensitive.
- **Navigation:**
  - `_self` or an empty target uses `location.href`.
  - `_blank` uses `window.open(resolved, '_blank', 'noopener,noreferrer')`.
  - `_top`, `_parent` and named targets use `window.open(resolved, target)`
    without `noopener`, except that a named target passes the `noopener` or
    `noreferrer` its anchor's `rel` asks for.

  Round-2 review checked the `window.open` call in headless Chromium: it
  navigates `_top` from a CSP-sandboxed and from a `srcdoc`-sandboxed frame
  after the guard's deferral. When navigation is blocked, it returns `null`
  instead of throwing. Do not use the `window.top.location` or
  `window.parent.location` setters. They throw `SecurityError` when
  blocked, which would reject `guardNavigation` and make
  `handleGuardedClick`'s `.catch` navigate a second time. `navigate` also
  wraps its navigation in `try/catch` and logs, so a failure cannot trigger
  that fallback.

- **Rebuild form.** `submitRebuildNavigation` sets `form.target` from the
  effective target, keeping the case of named targets, so a `<base target>` is
  honored. A new-tab click also uses the form when the URL is too long; before,
  a middle click opened the over-long URL, which the platform rejects.
- **User activation.** The guard defers navigation by a microtask and a
  `setTimeout(0)`, plus the rebuild in the fetch path. Chromium's transient
  activation window (about 5 s) covers that. The browser check proves it.

Vitest cases in `click.test.ts` cover:

- `_top`, `_parent`, `<base target="_top">`, and an anchor target
  overriding the base target;
- mixed-case `_TOP`, and a named target `AdFrame` whose case is kept;
- a middle click and a Ctrl, Cmd or Shift click on a `target="_top"` anchor,
  which open `_blank`;
- a `window.open` that returns `null` and does not navigate twice;
- the long-URL form target, including for new-tab clicks.

## Compatibility

**Creative-visible.** Effects of the change:

- A proxied document that is not already inside a sandboxed frame now runs in
  an opaque origin. An example is a `/first-party/proxy` iframe inside a
  third-party ad server's frame. Before, it ran same-origin with the
  publisher. That is the vulnerability, but it also means the following:
  - CORS-mode subresources that the document loads from `/first-party/proxy`
    fail, because the proxy strips upstream CORS grants. Examples are
    `@font-face` fonts, module scripts, `crossorigin` images, and
    `fetch`/XHR. This is the existing #982 limitation for `srcdoc`
    creatives.
  - Dynamically inserted resources load unsigned and directly.
  - `window.parent` and `window.top` DOM access is denied.
  - In a nested frame (publisher, then an intermediate frame, then the
    proxied frame), `_parent` navigation to the cross-origin non-top parent
    is blocked by the sandbox. Only `_top` is granted, through
    `allow-top-navigation-by-user-activation`.
  - Requests from the opaque origin are cross-site, so Chromium and Firefox
    leave `SameSite=Lax` cookies, `ts-ec` included, off the resources the
    document loads and off clicks that stay in its frame. Identity endpoints
    and those click redirects then get no EC, as already happens in `srcdoc`
    creatives. `_top` and new-tab clicks still send the cookie.
- Under `nosniff`, the browser refuses a proxied script or stylesheet with a
  wrong or missing `Content-Type`, for example JavaScript served as
  `text/plain`.
- `nosniff` also affects images in any opaque frame, `srcdoc` creatives
  included, because their loads are cross-origin and opaque response blocking
  applies. Chromium refuses an image served as `text/plain` or
  `application/json`, and Firefox one served as `application/json`. An image
  with no `Content-Type` still loads.
- `_top` and `_parent` creative clicks now navigate the intended context
  instead of the creative frame, and a middle click on a `_top` link opens a
  new tab instead of replacing the publisher page. Both are fixes. A click
  with Ctrl, Cmd or Shift held used to navigate the creative frame unless the
  target was `_blank`; it now opens a new tab.
- A copy stored before the upgrade, in a browser or a shared cache in front of
  Trusted Server, has neither header until it expires. Operators should purge
  shared caches after upgrading.

The CHANGELOG gets a `- **Breaking (creative-visible):** …` entry under
`## [Unreleased]` / `### Changed`, in the style of the existing entries. In
`docs/guide/first-party-proxy.md`:

- add a short "Response isolation" section;
- update the creative response header summary near line 686;
- near line 839, where it recommends operator CSP, note that operator
  headers cannot remove the sandbox.

## Verification

Rust unit tests in `proxy.rs`, using the existing scripted-client handler
tests. Assert CSP with `headers().get_all(…)`, not `get`.

- **Handler tests** (`handle_first_party_proxy`):
  - Rewritten `text/html` carries both headers. The CSP value equals the
    constant and contains no `allow-same-origin`.
  - `image/svg+xml`, `application/xhtml+xml` and a missing Content-Type
    each carry both headers.
  - An image, a CSS response and a script response each carry both headers.
  - An upstream 4xx or 5xx `text/html` response carries both headers.
  - The terminal response after a followed redirect carries both headers.
  - An upstream `Content-Security-Policy: sandbox allow-same-origin allow-scripts`
    is kept, and the constant is present as a separate value.
  - Multiple upstream `X-Content-Type-Options` values become a single
    `nosniff`.
- **Direct `finalize_proxy_chain_response` tests:** passthrough HTML with
  `streaming = true, creative = true`, and a `HEAD` response, each carry both
  headers.
- **Integration mode:** `proxy_request` does not add either header or the
  marker.
- **`response_privacy.rs`:** with the marker, an operator
  `Content-Security-Policy` and `X-Content-Type-Options` in
  `[response_headers]` cannot remove the sandbox or weaken `nosniff`.
  Without the marker, operator headers behave exactly as before.
- **Adapter tests:** one route test on each adapter drives
  `/first-party/proxy` with an operator CSP configured and asserts the final
  response still carries the sandbox.
- **Fastly late effects:** the Fastly route test, in `app.rs`, then runs
  `finalize_response` with `RequestFilterEffects` that
  `HeaderMutation::set` `content-security-policy` and
  `x-content-type-options`. They cannot strip isolation through
  `apply_terminal_response_effects`.

Browser check: add a new spec,
`crates/trusted-server-integration-tests/browser/tests/shared/proxied-document-sandbox.spec.ts`.
`creative-sandbox.spec.ts` is left untouched because #1853 edits it. Following
`configured-proxy-origin.spec.ts`, the new spec starts a loopback `node:http`
fixture server, which the runtime's `proxy.allowed_domains = ["127.0.0.1"]`
permits. It serves an HTML page with:

- an anchor with `target="_top"` to a landing URL on the fixture server, and
- a script that reports `window.origin`, for example through `postMessage` or
  a DOM marker.

The spec reuses the shared runtime through `runtimeUrl(…)` and does not
start a second Viceroy. It signs each fixture through `/first-party/sign`.
Signed URLs carry a 30-second `tsexp`, so it signs each one just before use.
Each case below is a separate test:

1. **Embedded HTML, no activation.** Load the signed `/first-party/proxy` HTML
   in an iframe on a runtime-origin page, without a sandbox attribute, so the
   CSP header alone is under test. Assert that inside the frame
   `window.origin` is `"null"`. Then, inside a `try/catch` in the frame,
   trigger a script-initiated `window.top.location = …` without user
   activation. Assert that it throws `SecurityError` (or is otherwise
   blocked) and that the top URL does not change.
2. **Embedded HTML, user click.** In a fresh page, a real Playwright
   `click()` on the `target="_top"` anchor navigates the top page to the
   landing URL. The creative pass wraps the anchor in `/first-party/click`
   and injects the click guard, so this exercises the guard `_top` fix and
   the click redirect together.
3. **Direct navigation.** First set a non-`HttpOnly` canary cookie on the
   runtime origin, for example `ts_sandbox_canary=1` through
   `context.addCookies`. Then navigate the top page straight to a signed
   `/first-party/proxy` HTML URL. Assert that `window.origin` is `"null"`
   and that reading `document.cookie` throws `SecurityError`, so the canary
   cannot be read. Without the canary, an empty cookie string would pass
   vacuously.
4. **SVG.** A signed `image/svg+xml` document carries both headers, and when
   it is navigated to directly it runs in an opaque origin.
5. **New-tab clicks.** A Ctrl click on the embedded `target="_top"` anchor
   opens the landing page in a new tab and leaves the top page alone.
6. **Headers.** Responses 1–4 carry both headers. Assert with
   `response.headersArray()`, not `headers()`, which comma-joins values.

Checks:

- Rust tests: `cargo test-fastly`, `cargo test-axum`,
  `cargo test-cloudflare` and `cargo test-spin`.
- Rust lint: `cargo clippy-fastly`, `cargo clippy-axum`,
  `cargo clippy-cloudflare`, `cargo clippy-cloudflare-wasm`,
  `cargo clippy-spin-native`, `cargo clippy-spin-wasm` and
  `cargo fmt --all -- --check`.
- Docs: `cd docs && npm run format`, plus a Prettier check on `CHANGELOG.md`.
- JS: in `crates/trusted-server-js/lib`, `npx vitest run`, `npm run lint`,
  `npm run format`, and `npm run build`.
- WASM: the WASM build, run after the JS build.
- Browser: the coordinator runs the browser suite.

## Deliberate limits

- Integration-proxy responses (`proxy_request`) get neither header.
- The asset proxy (`handle_asset_proxy_request`) is not changed. It serves
  publisher-configured origins, not signed creative targets.
- No new configuration. The token list is fixed, like
  `CREATIVE_HEADER_PROFILE`.

## Review log

### Round 1: Gemini 4 Neon, 2026-12-14

Verdict: rework. Accepted findings:

- [blocker] `[response_headers]` `insert` would overwrite both headers. The
  spec adds a terminal `CreativeDocumentIsolation` marker.
- [blocker] The click guard navigates the frame, not the top page, for
  `_top`/`_parent`, and it overrides `<base target>`. The spec adds a scoped
  `click.ts` fix.
- [major] Browser test order: the unactivated case now runs separately and
  before any click. Direct-navigation and SVG cases are added, and the shared
  runtime is reused.
- [major] Passthrough HTML is unreachable through the handler. It is now
  tested through `finalize_proxy_chain_response`, alongside error, extra
  document type, upstream `sandbox allow-same-origin` and multi-value
  `nosniff` cases.
- [minor] `HEAD` and streaming are not routed. The wording is corrected.
- [minor] CSP `sandbox` also applies to workers and PDF views. The wording
  is corrected.
- [minor] Compatibility gains CORS-mode subresources, unsigned dynamic loads,
  and the form-POST rebuild.
- [nit] CHANGELOG label style, docs lines, `cargo test-spin` and JS checks.

### Round 2: Gemini 4 Neon (Pi antigravity bridge), 2026-12-14

Verdict: approve with changes. The reviewer confirmed the round-1 fixes. It
verified the late-header paths on all four adapters and checked `_top`
navigation empirically in headless Chromium. Accepted findings:

- [major] A middle click always opens `_blank`. Today a middle click on a
  `_top` link replaces the publisher page.
- [major] Reserved keywords are matched case-insensitively, and named targets
  keep their case.
- [major] Navigation is pinned to `window.open(resolved, target)` without
  `noopener`. The `location` setters throw and would navigate twice.
  `navigate` uses `try/catch`. The nested `_parent` limit is noted.
- [minor] The isolation enforcer is gated on the marker. Added a Fastly
  `RequestFilterEffects` test.
- [minor] The browser tests use a canary cookie and catch `SecurityError`.
- [nit] Corrected the `submitRebuildNavigation` wording, the browser header
  assertions use `headersArray()`, and added the Cloudflare/Spin and docs
  format checks.

### Implementation notes, 2026-12-14

- Late header paths after the handler, checked on all four adapters:
  - Every adapter's `FinalizeResponseMiddleware` applies `[response_headers]`
    through `apply_operator_response_headers`, which now ends with
    `enforce_creative_document_isolation`.
  - Fastly applies `RequestFilterEffects` in `main.rs` `finalize_response`
    after the finalize headers, then calls `apply_terminal_response_effects`,
    which now calls the enforcer. EC finalization runs between them and only
    adds cookie and cache headers.
  - Axum applies request-filter effects and EC finalization inside
    `dispatch_ec_route`, before its `FinalizeResponseMiddleware`, so the
    operator pass covers them.
  - Cloudflare and Spin run no request filters.
  - EdgeZero's synthesized response headers fill only absent fields, and only
    on responses EdgeZero generates, so they never reach a proxied response.
- `finalize_proxy_chain_response` calls `isolate_creative_document`
  (`response_privacy.rs`, `pub(crate)`), which inserts the marker and runs the
  enforcer. The enforcer matches the constant byte for byte among the
  `Content-Security-Policy` fields. `CREATIVE_DOCUMENT_SANDBOX` is `pub` so the
  adapter tests can assert it.
- `effectiveTarget` follows the HTML rule: a present anchor `target`
  attribute wins over `<base target>`, even when it is empty, and an empty
  target navigates `_self`. A `window.open` that returns `null` for `_top`,
  `_parent` or a named target logs a warning.
- The new Vitest cases stub a fresh `document` per test, because every module
  import installs another click guard on a shared document. A throwing
  `window.open` case was added beside the `null` case: before the fix, the
  rejection's `.catch` fallback would navigate a second time.
- The browser spec's unactivated top navigation runs from the fixture
  document's own script, because Playwright evaluations carry a user gesture.
  The click test asserts that the `/first-party/click` navigation belongs to
  the main frame, which fails if the guard navigates the creative frame.
- The embedded cases use the runtime's `/health` document as the same-origin
  parent, not `/`. On the Next.js fixture, hydration replaced the
  `setContent` document and removed the iframe (React errors #418 and #423 in
  the trace). The helper asserts that the parent's `window.origin` is the
  runtime origin, so the frame's `"null"` still proves the CSP sandbox.

### Late round: Gemini 4 Neon (agy CLI, against the round-1 spec), 2026-12-14

A run started before the Pi bridge switch returned after the PR opened. Most
of its findings duplicate round 2. One was newly accepted:

- [minor] A named target now honors the anchor's `rel="noopener"` or
  `rel="noreferrer"`, as a native navigation would, so the opened page has no
  `window.opener`. `rel="noreferrer"` passes `noopener,noreferrer`;
  `rel="noopener"` passes only `noopener`, which keeps the referrer. The
  over-long rebuild form gets the same tokens in its `rel`. `_top` and
  `_parent` are unaffected. Named targets without `rel` keep
  `window.open(url, name)`, so an existing named frame can still be reused.

### PR review, 2026-12-28

- A click with Ctrl, Cmd or Shift held is a new-tab click. It took the primary
  path, so on a `_top` link it replaced the publisher page.
- A new-tab click uses the rebuild form when the URL is too long. The form
  takes its target as an argument now, so the old middle-click exclusion had
  no purpose left.
- Compatibility gains the `SameSite=Lax` cookie loss, missing `Content-Type`,
  and image blocking under `nosniff`. All were checked in a browser. It also
  gains the copies cached before the upgrade.
- Cloudflare and Spin have the same operator-header route test as Fastly and
  Axum.
- After merging `main`, the CHANGELOG entry moved to `## [Unreleased]`, because
  1.0.0 had shipped without this change.
