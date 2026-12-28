# Bind first-party signed URLs to their endpoint

Addresses #1853. Stacks on #1852 (`fix/1852-signed-url-layout`), which moves
signing and validation into `crates/trusted-server-core/src/signed_url.rs`
and defines the only accepted layout:

```text
tsurl, signed pairs…, tstoken
```

This change adds endpoint binding to that module and gates click EC
disclosure on the proxy's identity-endpoint grants.

## Problem

1. **Cross-endpoint replay.** `/first-party/proxy` and `/first-party/click`
   validate the same token over the same signed text. A URL signed for one
   endpoint therefore works on the other: change the path and the signature
   still holds. `/first-party/sign` mints a proxy URL for any allowed asset,
   and swapping that URL to `/first-party/click` produces a first-party 302 to
   the same target. `creative-sandbox.spec.ts` relies on this today (see its
   comment "the same query is valid under either path").
2. **Click EC disclosure ignores grants.** `/first-party/proxy` discloses the
   EC only to targets matching `[[proxy.identity_endpoints]]`
   (`CompiledProxyPolicy::matching_endpoint`) and only with consent.
   `/first-party/click` appends `ts-ec` to any signed target whenever consent
   allows it. It also reads the EC through `edge_cookie::get_ec_id`, which
   trusts an `x-ts-ec` request header, while the proxy reads only the
   canonical cookie through `ProxyDisclosureContext::from_ec_context`.

## Design

### Endpoint in the signed text

`signed_url.rs` gains a closed enum:

```rust
pub enum FirstPartyEndpoint { Proxy, Click }
```

Each variant has a fixed ASCII label, `"proxy"` or `"click"`, and its route
path. The signed text becomes:

```text
{label}\n{target}
```

`target` is the same canonical text as in #1852 (`tsurl`, plus `?` and the
form-encoded signed pairs when there are any). Because the label comes from a
closed set, contains no `\n`, and a canonical `tsurl` always starts with a
scheme, texts for different endpoints can never collide.

Both `sign` and `verify` take a `FirstPartyEndpoint`. The endpoint is not
inferred from the request path. `sign` becomes
`sign(settings, endpoint, base_origin, tsurl, pairs)` and derives the route
from `endpoint.path()` through `first_party_url`, so a URL's path can never
disagree with its signed label. Each handler passes the endpoint it serves,
which makes the binding explicit at every call site:

| Caller                                                  | Endpoint |
| ------------------------------------------------------- | -------- |
| `build_proxy_url`, `build_proxy_url_with_extras`        | `Proxy`  |
| `/first-party/sign` (via `build_proxy_url_with_extras`) | `Proxy`  |
| `build_click_url`                                       | `Click`  |
| `/first-party/proxy` handler                            | `Proxy`  |
| `/first-party/click` handler                            | `Click`  |
| `/first-party/proxy-rebuild`, validating `tsclick`      | `Click`  |
| `/first-party/proxy-rebuild`, re-signing                | `Click`  |

The rebuild endpoint keeps its existing check that `tsclick`'s path is
`/first-party/click`. That check rejects bad input early, and the binding
stops a forged path from validating.

This is a hard cutover: there is no fallback that accepts unbound tokens.
Any fallback would keep the replay open for as long as it existed.

### Click EC disclosure

`handle_first_party_click` builds `ProxyDisclosureContext::from_ec_context(ec)`.
That gives the canonical cookie EC, validated by `is_valid_ec_id`, and only
when `allows_proxy_ec_disclosure(consent)` holds. The handler then parses the
validated target and appends `ts-ec` only when **both** of these hold:

- the disclosure context has an identity, and
- `settings.proxy.identity_policy().matching_endpoint(&target)` is `Some`.

When both hold, the handler calls `rewrite_ec_query` with `Some(identity)` to
replace any existing `ts-ec`. Otherwise it leaves the target byte-for-byte
unchanged, including any `ts-ec` the signed target already carries. This
keeps the behavior that `click_consent_refusal_preserves_existing_signed_query`
pins.

The handler uses `matching_endpoint` and not `evaluate`, so
`proxy.allowed_domains` still does not constrain click redirects. The comment
in `handle_first_party_proxy_rebuild` explains why. `edge_cookie::get_ec_id`
is no longer used by the click handler, so the `x-ts-ec` header no longer
reaches click targets.

The click handler evaluates `matching_endpoint` without conditions, not only
when an identity is present, so the log reports the grant even when consent is
withheld or there is no cookie EC. The redirect log line becomes
`redirect params_present=… rule=… disclosure=<reason> ec_id=…`, where:

- `rule` is the matched grant's ID, or `(none)` when no grant matches. Unlike
  `none`, `(none)` cannot be a grant ID.
- `disclosure` is `ProxyDisclosureContext::reason()`.
- `ec_id` is non-empty only when `ts-ec` was actually appended, and is
  redacted with `log_id`.

**Terminal privacy.** A granted click 302 carries the reader's EC in
`Location`. Replace the handler's manual `Cache-Control: no-store, private`
insert with `enforce_terminal_private_cache_privacy(&mut response)`, as
`/first-party/proxy` and `endpoint_turned_off_response` do. Operator
`[response_headers]` (`cache-control`, `surrogate-control`, `etag`,
`expires`, …) then cannot weaken the redirect's privacy. Apply it to every
click redirect, not only to those that disclose an EC.

Remove any imports that become unused (`get_ec_id` and
`allows_proxy_ec_disclosure` in `proxy.rs`) and the `get_ec_id` test
assertion that depends on them.

## Compatibility

**Breaking (creative-visible).** Two changes:

1. After deploy, signed `/first-party/proxy` and `/first-party/click` URLs
   minted by the previous binary stop validating. That includes URLs in
   creatives that are already rendered, cached HTML carrying creatives, and
   in-flight `/first-party/sign` results. Creatives are minted for each
   auction, so the impact window is roughly one page view per open tab. A
   binary rollback restores validation only for URLs minted by the old
   binary.
2. `/first-party/click` now appends `ts-ec` only to targets that match a
   `[[proxy.identity_endpoints]]` grant. The default grant list is empty, so a
   default deployment stops sending the EC on clicks. Operators who want click
   disclosure list the landing origin and path, as they already do for the
   proxy.

Further compatibility effects:

3. `/first-party/proxy-rebuild` rejects pre-deploy `data-tsclick` URLs as
   well.
4. During a rolling or canary deploy, old and new binaries reject each
   other's URLs in **both** directions. Avoid mixing the two in one traffic
   pool for longer than the rollout itself.
5. `/first-party/click` no longer discloses an EC from the `x-ts-ec` request
   header or a `ts-ec` cookie that is not canonical, even when a grant
   matches.
6. Grants follow the `[[proxy.identity_endpoints]]` grammar: HTTPS only, an
   exact DNS host (no IP literals or wildcards), and no percent-escaped paths.
   Click targets outside that grammar can no longer receive the EC.
7. One grant covers both proxy fetches and click redirects. On a click, the
   EC in the 302 `Location` URL may appear in browser history or in `Referer`
   depending on referrer policy. The landing host can copy it into a redirect.
8. `ts config proxy explain <url>` evaluates with `proxy.allowed_domains`.
   For a click-only grant on a host outside `allowed_domains`, it therefore
   reports no rule, even though `/first-party/click` discloses the EC there.
   Changing the CLI is out of scope; document the caveat.

The CHANGELOG `### Changed` entry under `## [Unreleased]` must say both, using the
`- **Breaking (creative-visible):**` label that #1693 uses, and must link
`docs/guide/first-party-proxy.md`.

## Browser test repair

`crates/trusted-server-integration-tests/browser/tests/shared/creative-sandbox.spec.ts`
currently mints a click URL by signing through `/first-party/sign` and then
rewriting the path to `/first-party/click`. That is exactly the replay this
change blocks. The test will instead obtain a real click URL from the
production click-wrapping path:

- Start a loopback `node:http` fixture server, following the pattern in
  `configured-proxy-origin.spec.ts`. It serves an HTML page with an anchor to
  the landing URL the test already uses (`runtimeUrl("/health")`). The browser
  runtime is started with `proxy.allowed_domains = ["127.0.0.1"]`
  (`global-setup.ts`), so the proxy may fetch it.
- Sign the fixture page through `/first-party/sign`, fetch the signed
  `/first-party/proxy` URL with `page.request`, and read the rewritten anchor's
  `/first-party/click` URL from the response, from the `href` or
  `data-tsclick` attribute, whichever the creative HTML processor writes.
- Update the comment that explains how the click is minted.
- Close the fixture server in `test.afterAll`.
- Update the comment in `global-setup.ts` (about line 47) that says the
  creative-sandbox tests sign clicks.
- Leave the rest of the test unchanged.

If the creative pass does not wrap anchors to a loopback landing URL, for
example because `rewrite.exclude_domains` or a host rule applies, the worker
reports this before choosing another fixture shape. The worker must not add a
signing endpoint for tests or reimplement the token in TypeScript.

Add replay cases that pin the property at the HTTP boundary. Each uses
`page.request.get(url, { maxRedirects: 0 })` and asserts status `403`
exactly, so a `404` or `502` cannot pass:

- the `/first-party/sign` output replayed under `/first-party/click`;
- the real click URL from the fixture replayed under `/first-party/proxy`.

The integration config leaves `[rewrite]` and the auction creative switches
at their defaults. Round-1 review confirmed that the creative pass wraps a
loopback anchor in both `href` and `data-tsclick`.

## Verification

Rust unit tests:

- `signed_url.rs`: for each endpoint, a URL signed for it validates against it
  and fails against the other. The bypass and layout tests from #1852 still
  pass for both endpoints.
- `proxy.rs` handlers. Every cross-endpoint replay must return exactly
  `TrustedServerError::Forbidden` (403), and a click URL replayed on
  `/first-party/proxy` must make zero outbound requests:
  - A `/first-party/sign` href replayed as `/first-party/click` is rejected.
  - A click URL replayed as `/first-party/proxy` is rejected.
  - A rebuild with a proxy-signed `tsclick` whose path was rewritten to
    `/first-party/click` is rejected.
  - A URL rebuilt by `/first-party/proxy-rebuild` validates on
    `/first-party/click` and returns 403 on `/first-party/proxy`.
- Click EC:
  - With consent, a valid cookie EC and a matching grant, `ts-ec` is appended
    or replaced.
  - With consent and a valid EC but no matching grant, the target is
    unchanged.
  - With a grant but consent withheld, the target is unchanged.
  - An `x-ts-ec` header without a cookie is not disclosed.
  - A non-https target that matches a grant's host is unchanged, because
    `matching_endpoint` requires https.
  - A percent-escaped path on a granted origin, such as
    `/events/%69mpression.gif` under `path_prefix = "/events/"`, leaves the
    target unchanged.
  - A path mismatch on a granted origin leaves the target unchanged.
  - With consent allowed, a non-granted target that already carries a signed
    `ts-ec` stays byte-for-byte unchanged.
  - A malformed cookie EC that fails `is_valid_ec_id`, on a granted target,
    leaves the target unchanged.
  - A signed click target with userinfo on a granted HTTPS origin leaves the
    target unchanged, because `matching_endpoint` refuses userinfo. #1852's
    validator lets userinfo through.
  - Tests that set `settings.proxy.identity_endpoints` must call
    `settings.proxy.prepare_runtime()`. Otherwise `identity_policy()` stays
    empty.
  - A grant whose host is **not** in `proxy.allowed_domains` still discloses
    on click, which proves `matching_endpoint` is used and not `evaluate`.
  - A `path_prefix` match, a prefix boundary mismatch (`/events/` against
    `/events-other`) and a port mismatch.
  - Operator `[response_headers]` cannot weaken a click redirect's privacy:
    the response keeps `no-store, private` and gets no
    `etag`/`surrogate-control`.
  - The log line has the specified fields (`RecordCapture`).
  - The existing click consent tests keep their intent. Where they now need a
    grant and a valid-format cookie EC (`is_valid_ec_id`, for example
    `format!("{}.Pd1234", "9".repeat(64))`), update their fixtures.
    `click_appends_ec_id_when_present` is rewritten for cookie plus grant.

Every test that builds a token by hand goes through `signed_url::sign` (or its
`test_support::sign_first_party_url` re-export outside the core crate) with the
right endpoint, in `proxy.rs`, `creative.rs`,
`trusted-server-adapter-fastly/src/app.rs` and
`trusted-server-integration-tests/tests/parity.rs`. The hard-coded
`tstoken=` digests in `MATRIX_DEFAULT_AUCTION_OUTPUT` and
`MATRIX_DEFAULT_INLINE_OUTPUT` (`creative.rs` around line 2048) are
regenerated: four are proxy tokens and two are click tokens. The raw-token
assertion near `creative.rs:4552` currently expects the same unbound digest
for both `src` (proxy) and `href` (click). It is changed to expect the
endpoint-bound token for each attribute and endpoint pair.

`parity.rs` gains two tests that run on Axum, Cloudflare and Spin:

- a URL signed for one endpoint is rejected by the other;
- click EC disclosure requires a grant.

Checks:

- `cargo test-fastly`, `cargo test-axum`, `cargo test-cloudflare` and
  `cargo test-spin`.
- `cargo test --manifest-path crates/trusted-server-integration-tests/Cargo.toml --test parity --test adapter_identity_guard`.
- `cargo clippy-fastly`, `cargo clippy-axum`, `cargo clippy-cloudflare`,
  `cargo clippy-cloudflare-wasm`, `cargo clippy-spin-native` and
  `cargo clippy-spin-wasm`.
- `scripts/lint-wasm-clock.sh`, `cargo fmt --all -- --check` and the WASM
  build.
- `cd docs && npm run format`, plus a Prettier check on `CHANGELOG.md`.
- The coordinator runs the browser suite.

Docs:

- `docs/guide/proxy-signing.md`: the signed text now includes the endpoint
  label.
- `docs/guide/first-party-proxy.md`: update the click section and
  `### Click ID forwarding`. Its line "Endpoint grants affect creative
  fetches only" becomes false. Cover grant-gated, cookie-only EC disclosure
  and the cross-endpoint rejection.
- `docs/guide/api-reference.md`: in `/first-party/proxy`,
  `/first-party/click` and `/first-party/proxy-rebuild`, cover endpoint
  binding, the click EC gate and the new log fields.
- `docs/guide/configuration.md`: in the `identity_endpoints` table row near
  line 2084 and in `### [[proxy.identity_endpoints]]`, note that grants now
  also cover click redirects.
- `docs/guide/first-party-proxy.md`: also correct line 516 ("Creative fetches
  follow the endpoint grants above instead"). In the `ts config proxy explain`
  section near line 758, add the click-only grant caveat from Compatibility
  item 8.
- `docs/guide/configuration.md` `### [[proxy.identity_endpoints]]`: warn that
  one grant covers both fetches and clicks, and that a click puts the EC in the
  `Location` URL.
- `trusted-server.example.toml`: update the `[[proxy.identity_endpoints]]`
  comments to match.
- Rustdoc: update `handle_first_party_click` and `ProxyIdentityEndpoint`.

## Deliberate limits

- There is no grace period for old tokens (see Compatibility).
- No `allowed_domains` check on click redirects. This behavior is unchanged.
- `ts-ec` is not stripped from non-granted click targets. The issue asks only
  for the grant check.

## Review log

### Round 1: Gemini 4 Neon (Pi antigravity bridge), 2026-12-14

Verdict: approve with changes. The reviewer confirmed that binding is
injective and covers every signer and verifier, that the click gate matches
the proxy, and that the browser repair works with default rewrite settings.
Accepted findings:

- [major] The log semantics are now defined: `rule` is evaluated without
  conditions, `ec_id` reports only the disclosed EC, `disclosure` reason is
  added, and unused imports are removed.
- [major] Added the contradicting docs (Click ID forwarding, api-reference,
  config table row, example toml, rustdoc) and the hard-coded golden tokens in
  `creative.rs`.
- [minor] Added click EC cases for percent-escaped paths, path mismatch,
  ungranted pre-existing `ts-ec` and malformed EC, plus the
  `prepare_runtime()` note, parity tests and checks for all adapters.
- [minor] The browser replays use `maxRedirects: 0` and assert `403` in both
  directions.
- [minor] `sign` derives its path from `FirstPartyEndpoint`.
- [nit] The CHANGELOG label precedent is corrected to #1693.

### Round 2: Gemini 4 Neon (Pi antigravity bridge), 2026-12-14

Verdict: approve. The round-1 fixes and the cross-spec consistency with the
revised #1852 were confirmed. Minor items applied:

- the `creative.rs:4552` raw-token assertion becomes endpoint-bound;
- the helper is referred to as `signed_url::sign`;
- added a click EC test for userinfo on a granted origin;
- the checks match #1852 (wasm clippy, clock lint, docs and CHANGELOG
  format).

### Late round: Gemini 4 Neon (agy CLI, against the round-0 spec), 2026-12-14

An agy run started before the Pi bridge switch returned late. Most of its
findings duplicate round 1. These are newly accepted:

- [major] Click redirects use `enforce_terminal_private_cache_privacy`
  because `Location` can carry the EC.
- [major] Compatibility items 3–8: rebuild cutover, rolling deploys, the
  `x-ts-ec` and non-canonical cookie cutoff, grant grammar, `Location`
  exposure, and the `ts config proxy explain` caveat, plus the matching docs.
- [major] Added tests: exact 403 and zero outbound on replay, a rebuilt URL
  that validates only on click, a grant outside `allowed_domains`,
  prefix/port mismatches, operator headers on the click redirect, the log
  line, and `--test adapter_identity_guard`.
- [minor] Close the fixture server in `afterAll`, fix the stale
  `global-setup.ts` comment, and annotate the caller table.

### Implementation notes

- `SignedTarget.target_url` stays the clear target that the click redirects to
  and the proxy fetches. A private `endpoint_token` adds the `{label}\n` prefix
  when signing and verifying. `FirstPartyEndpoint::label()` and `path()` are
  `pub const fn`.
- `sign(settings, endpoint, base_origin, tsurl, pairs)` builds a root-relative
  URL when `base_origin` is empty. `signed_url` is private to the core crate, so
  tests in other crates call `test_support::sign_first_party_url` with a
  `test_support::FirstPartyEndpoint`, and pass `""` or the publisher origin.
  `build_signed_url_for` now takes `(endpoint, base_origin)` in place of an
  endpoint URL string.
- `verify(settings, endpoint, parsed)` takes a parsed `url::Url`. The proxy and
  click handlers call `proxy::verify_signed_target(settings, endpoint, …)`,
  which also accepts origin-form request targets.
- The `disclosure` log field uses `{:?}` of `ProxyDisclosureReason`
  (`Eligible`, `ConsentWithheld`, `NoCanonicalCookie`), the same as the
  proxy's existing `creative proxy … disclosure={:?}` line.
- The `signed_url.rs` bypass, layout, fragment and expiry tests loop over both
  endpoints. Separate tests pin the signed text as `"click\n{target}"` and
  confirm that both endpoints reject tokens issued before the cutover.
- The click tests share a grant fixture on `https://example.com`: `landing`
  (`path_exact = "/landing"`) and `none` (`path_prefix = "/events/"`),
  compiled with `prepare_runtime()`. `click_with_consent` now sends a canonical
  cookie EC.
- The golden tokens were regenerated as follows (old to new):
  - proxy `xi0bmg…` → `HUQ-6o…`
  - proxy `FU5VJC…` → `ai6efM…`
  - proxy `2WEq5o…` → `uiYZhW…`
  - proxy `eV8lwV…` → `34i2_u…`
  - click `DxWOVj…` → `2Rf3Gs…`
  - click `n0VAVA…` → `WQsbdU…`

  The superseded plan `docs/superpowers/plans/2026-10-07-1234-…` still quotes
  the old tokens. It was left as a historical record.

- Terminal privacy: `click_ec_disclosure_requires_a_grant` (parity) adds an
  operator `surrogate-control` to the fixture's `cache-control` and `etag`
  overrides, then asserts `no-store, private` with no `etag` and no
  `surrogate-control`. With the old manual `Cache-Control` insert put back
  temporarily, this test failed on Axum, which leaked `etag`. A core test
  asserts the `TerminalPrivateResponse` marker on granted and ungranted
  redirects.
- Browser: `mintSignedClick` uses the browser's `DOMParser` to read the
  anchor, preferring `data-tsclick` over `href`. The browser package ships neither
  `typescript` nor `@types/node`. The spec was type-checked with `tsc` 5.9.3
  from `crates/trusted-server-js/lib/node_modules`, using
  `--typeRoots …/trusted-server-js/lib/node_modules/@types --types node`. The
  whole browser project type-checks clean that way. All five creative-sandbox
  tests passed without retries on both Next.js and WordPress.
- `global-setup.ts` already failed the docs Prettier config before this change,
  because it uses single quotes. Only its comment changed.
