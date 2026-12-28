# Signed first-party URL layout and expiry enforcement

Addresses #1852. Planned against `main` at `5bd6e64`. #1853 stacks on this
change and adds endpoint binding to the same module.

## Problem

`build_signed_url_for` (`creative.rs`) emits one layout:

```text
{endpoint}?tsurl={T}&{p1}={v1}&…&{pn}={vn}&tstoken={S}
```

Here `T` is the target with its query and fragment removed, serialized by
`url::Url`. `p1…pn` are the target's own query pairs in order, followed by any
signer extras such as `tsexp`. `S` is
`compute_encrypted_sha256_token(T + "?" + form_urlencode(p1…pn))`, and when
there are no pairs it is computed over `T` alone.

`reconstruct_and_validate_signed_target` (`proxy.rs`) accepts a superset of
that layout. It concatenates `tsurl` with whatever other pairs appear, in any
position, and checks the signature against the result. It enforces `tsexp`
only when `tsexp` arrives as a top-level pair. So an attacker can move the
expiry into `tsurl` and the signature still matches:

```text
signed:  tsurl=https://example.com/a&tsexp=T&tstoken=S          signed text: https://example.com/a?tsexp=T
replay:  tsurl=https%3A%2F%2Fexample.com%2Fa%3Ftsexp%3DT&tstoken=S   signed text: https://example.com/a?tsexp=T
```

The replay validates, and because no top-level `tsexp` remains, the expiry is
never checked. Any URL minted by `/first-party/sign` can therefore be reused
indefinitely.

The current validator has two smaller defects of the same kind:

- When `tsurl` or `tstoken` appears more than once, the last occurrence wins
  and the others are silently dropped. As a result, a target whose own query
  contains a `tsurl` or `tstoken` parameter never validates, even though the
  signer emits it faithfully.
- `/first-party/proxy-rebuild` re-implements the signer inline
  (`proxy.rs` around lines 2160–2190), so the layout is defined in three
  places.

## Design

### One module owns the layout

Add `crates/trusted-server-core/src/signed_url.rs`. It owns the following:

- **Signing:** `pub fn sign(settings, endpoint_url: &str, tsurl: &str, pairs: &[(String, String)]) -> String`.
  `tsurl` is the signer's own serialization: `Url` with the query and
  fragment cleared, then `to_string()`. `pairs` is the ordered list of
  signed pairs, extras included. `sign` does not validate. Both
  `build_signed_url_for` (creative.rs) and the rebuild endpoint call it.
  `build_signed_url_for` keeps its current target-splitting behavior and
  delegates the encoding. The module is private. With `test-utils`, Fastly and
  parity tests use the same encoder via `test_support::sign_first_party_url`.
  Core tests can use `sign_str_pairs` for borrowed literals. #1853 can then
  change the signed text in one place.
  - Some tests do not fit the helper. The raw-token assertion near
    `creative.rs:4552` and the hard-coded `tstoken=` digests in
    `MATRIX_DEFAULT_*_OUTPUT` (`creative.rs:2048`) stay direct.
  - Tests that sign deliberately invalid targets, such as
    `proxy_rejects_unsupported_scheme` (`ftp://`) and
    `proxy_invalid_target_url_errors` (`https://`), are now rejected by the
    layout check before the fetch. Update them to assert the new rejection,
    and keep a separate test that the fetch path refuses an unsupported
    scheme.
- **Validation:** `verify(settings, parsed: &Url) -> Result<SignedTarget, …>`
  replaces `reconstruct_and_validate_signed_target`. `SignedTarget` exposes:
  - `tsurl`, the canonical base with no query;
  - `pairs`, the ordered signed pairs;
  - `target_url`, the reconstructed clear target, which is the signed text;
  - `had_params`, true when any pair key is not `tsexp` (the current
    definition).

  With these, the click and rebuild endpoints stop re-parsing the query.

- **Clock:** expiry uses `web_time::{SystemTime, UNIX_EPOCH}`, as
  `proxy.rs` does today. `std::time::SystemTime::now()` panics on Cloudflare
  Workers and fails `scripts/lint-wasm-clock.sh`.

`compute_encrypted_sha256_token` remains in `http_util.rs` as the primitive.

### The validator accepts only the signer's layout

The handlers use `parse_request_target` for both origin-form and absolute
targets. The validator decodes the parsed URL's query with `query_pairs()`.
It rejects the request unless all of the following hold:

0. The request target has no fragment (`parsed.fragment().is_none()`). The
   signer never emits one. This matters for a `tsclick` sent to the rebuild
   endpoint in a JSON body or form field.
1. There are at least two pairs. The **first** pair's key is `tsurl` and the
   **last** pair's key is `tstoken`.
2. `tsurl` is exactly what the signer would emit. With
   `u = Url::parse(tsurl)?`, all of these must hold:
   - `matches!(u.scheme(), "http" | "https")`
   - `u.host_str().is_some_and(|h| !h.is_empty())`
   - `u.query().is_none()` and `u.fragment().is_none()`. A bare trailing
     `?` or `#` round-trips through `Url` but yields `Some("")`, so use
     `is_none()`, not `is_empty()`.
   - `u.as_str() == tsurl`

   Userinfo is **not** rejected here. The signer accepts it today
   (`normalize_creative_url`, `/first-party/sign`), userinfo cannot carry a
   `?` past these checks, and `/first-party/proxy` already refuses userinfo
   at fetch time (`proxy_policy.rs` `FetchDenial::Userinfo`). Rejecting it
   would break signer output.

3. Every pair between the first and the last is a signed pair, kept in
   order. A `tsurl` or `tstoken` key in that range belongs to the target's own
   query and is signed like any other pair.
4. The signature matches the text the signer would have built from (2) and (3).
5. If any signed pair has the key `tsexp`, the **last** such pair must parse
   as `u64` and must not be in the past. `/first-party/sign` appends `tsexp`
   after the target's pairs, so the last one is always the server's own
   expiry.

Rule (2) closes the bypass. Once `tsurl` is canonical and carries no query,
form-urlencoding is injective, so a valid signature fixes the exact list of
signed pairs. No attacker-chosen split can produce the same signed text with a
different top-level `tsexp`.

Every rejection returns `TrustedServerError::Proxy` with a short static
message, as the current validator does. Signature failure keeps
`TrustedServerError::Forbidden`. Messages must not echo the target URL.

The token comparison stays constant-time (`ct_str_eq`). The layout checks run
before the signature check. They are not secret-dependent, so their order
leaks nothing.

### Rebuild

`/first-party/proxy-rebuild` validates its `tsclick` with `verify` and builds
its working map from `SignedTarget.pairs` and `tsurl`, then re-signs with
`sign`. Its parameter semantics are unchanged:

- The reserved keys `tsurl`, `tstoken` and `tsexp` cannot be added or
  deleted.
- Deletions run before additions. An addition must not overwrite a key that
  remains after deletions. The click guard replaces an ordinary parameter by
  deleting it and adding its new value in the same request.
- The output stays in `BTreeMap` order.

The output layout is still `tsurl`, then the signed pairs, then `tstoken`, so
it passes the new validator.

**Security invariant.** Pairs are inserted into the `BTreeMap` in forward
order with `insert`, so the last value wins. A target-owned `tsexp` that
comes before the signer's `tsexp` is therefore overwritten by the signer's,
and rebuild cannot extend an expiry. A code comment states this, and a test
pins it: rebuilding pairs `[("tsexp","9999999999"), ("tsexp","<now+30>")]`
keeps `<now+30>`. A first-wins refactor such as `entry().or_insert()` would
reopen the bug.

Because rebuild now consumes `SignedTarget.pairs` instead of re-parsing the
query and dropping every `tsurl` and `tstoken` key, a click target's own
`tsurl` or `tstoken` pair is kept and re-signed as a middle pair.

## Compatibility

- Every URL that `build_signed_url_for`, `/first-party/sign` or the rebuild
  endpoint emits keeps validating, with byte-identical output. A test pins
  this by validating URLs produced by every signing path.
- URLs that were hand-built with a non-canonical `tsurl` stop validating, for
  example `https://example.com` without the trailing slash, or uppercase
  hosts. Only tests and docs build those, and they must be updated to the
  canonical form. Production signers never emit them.
- Targets whose own query contains a `tsurl` or `tstoken` key now validate.
  They failed before. The JS click guard's `canonFromFirstPartyClick`
  (`click.ts`) still parses with last-write-wins and deletes `tsurl` and
  `tstoken`, so click-mutation recovery misreads such targets. This
  pre-existing JS limitation is out of scope and noted under Deliberate
  limits.
- A target whose own query contains `tsexp` behaves as before. A click URL
  minted by the creative rewriter, which adds no expiry, still treats the
  target's own last `tsexp` as an expiry. This existing behavior is out of
  scope and noted under Deliberate limits.

## Deliberate limits

- This change adds no endpoint binding. That is #1853, stacked on this
  change.
- It does not require byte equality with a re-serialized query. CDNs and
  browsers may re-encode `%20` as `+` and similar, and decoded-pair equality
  is sufficient. As a result, `form_urlencoded::parse` leniency is tolerated:
  empty segments (`&&`, a leading or trailing `&`) are dropped, and a
  key-only segment `foo` equals a signed `foo=`. None of these can move a
  pair across the `tsurl` boundary or hide a `tsexp`.
- The JS `canonFromFirstPartyClick` limitation for targets with their own
  `tsurl` or `tstoken` key is not addressed.
- The validator does not reject a target whose own query contains `tsexp` (see
  Compatibility).

## Verification

Unit tests in `signed_url.rs`, with `proxy.rs` handler tests where needed:

- Round trip: every signing path validates. This covers the proxy URL with and
  without target query, the `/first-party/sign` output with `tsexp`, the click
  URL, the rebuild output, a non-default port, and duplicate keys in the target
  query.
- The bypass is rejected. Build the exact replay from the Problem section,
  using an expired `tsexp`, and assert that it is rejected. The current code
  accepts it, so this test fails on `main`.
- Each non-canonical layout is rejected, with one test case per rule:
  - `tsurl` not first, `tstoken` not last, a missing `tsurl` or `tstoken`,
    and a pair after `tstoken`.
  - `tsurl` with a query, with a fragment, with an empty trailing `?`
    (`https://example.com/a?`), and with an empty trailing `#`.
  - A non-canonical `tsurl`: no trailing slash, uppercase host, default port
    written out, dot segments (`/a/../b`, `/%2e/b`), a backslash, and a
    Unicode host where punycode is canonical (`https://münchen.example/`).
  - A relative `tsurl`, a non-http(s) scheme, and an outer request-target
    fragment.
  - `tsurl` with userinfo, as the signer emits it, round-trips.
- Expiry:
  - An expired last `tsexp` is rejected and a future one is accepted.
  - A target-supplied earlier `tsexp` followed by a future signer `tsexp` is
    accepted.
  - A non-numeric `tsexp` is rejected.
  - A percent-encoded key (`%74sexp=1`) is still treated as `tsexp`.
  - Boundary: `tsexp == now` is accepted and `now - 1` is rejected.
  - A tampered `tstoken` with an expired `tsexp` returns `403`, because the
    signature is checked first.
- `+` and `%20` in signed values round-trip.
- A target with its own `tsurl` or `tstoken` query key round-trips through
  `verify` and through rebuild.
- The rebuild last-write-wins `tsexp` invariant (see Rebuild).

Checks:

- Tests: `cargo test-fastly`, `cargo test-axum`, `cargo test-cloudflare`,
  `cargo test-spin`, and
  `cargo test --manifest-path crates/trusted-server-integration-tests/Cargo.toml --test parity`.
- Clippy: `cargo clippy-fastly`, `cargo clippy-axum`,
  `cargo clippy-cloudflare`, `cargo clippy-cloudflare-wasm`,
  `cargo clippy-spin-native` and `cargo clippy-spin-wasm`.
- Lint and build: `scripts/lint-wasm-clock.sh`, `cargo fmt --all -- --check`,
  the WASM build, and `cd docs && npm run format` (plus a Prettier check on
  `CHANGELOG.md`).
- Browser: the coordinator runs `scripts/integration-tests-browser.sh`, which
  needs Docker, Viceroy and Playwright, to confirm `creative-sandbox.spec.ts`
  and `configured-proxy-origin.spec.ts` still pass.

Docs to correct:

- `docs/guide/proxy-signing.md`: the validation steps, and line 11, which
  says the params are "sorted". They keep their original order, and only
  rebuild sorts them.
- `docs/guide/first-party-proxy.md`: the `href` example that shows
  `tstoken` before `tsexp`, and the non-canonical `tsurl`/`base` examples
  near lines 236 and 250.
- `docs/guide/api-reference.md`: lines 715, 767 and 783 (same two problems).
- Optionally, align the mocked sign URLs in the JS tests
  (`proxy_sign`/`iframe`/`image` `.test.ts`).

Add a CHANGELOG entry to the `### Security` subsection of `## [Unreleased]`,
matching the style of the entries around it. 1.0.0 shipped without this fix.

## Review log

### Round 1: Gemini 4 Neon (Pi antigravity bridge), 2026-12-14

Verdict: approve with changes. The reviewer confirmed that the layout rules
close the bypass because form-encoding is injective once `tsurl` is
canonical. Accepted findings:

- [blocker] Signer and validator disagreed on userinfo. Chose option B: the
  validator does not ban userinfo, and the proxy fetch policy still refuses
  it.
- [major] `SignedTarget` gains `tsurl` and `had_params`.
- [major] The clock uses `web_time`, and the checks cover all adapters,
  parity, the wasm clock lint and docs formatting.
- [major] The exact rule-2 predicates are defined (`is_none()` for
  query/fragment), the outer fragment is rejected, and parse leniency is
  documented.
- [major] The rebuild last-write-wins `tsexp` invariant is documented and
  tested, and the target-owned `tsurl`/`tstoken` and `click.ts` limitation
  are noted.
- [minor] `sign` is `pub` and serves as the helper, and its preconditions and
  the direct/golden token tests are specified.
- [minor] Added encoded-key, boundary, signature-first and `+`/`%20` tests,
  plus the extra docs.
- [nit] The CHANGELOG entry goes under `### Security`.

### Implementation notes

- `parse_request_target` stays private to `proxy.rs`. Proxy and click use
  `verify_signed_target`; rebuild passes the URL it already parsed for its
  path check directly to `signed_url::verify`.
- `verify` delegates to a private `verify_at(settings, target, now)` so the
  `tsexp == now` / `now - 1` boundary test does not depend on the wall clock.
- Rejection messages: `unexpected fragment in signed url`,
  `missing tsurl parameter`, `missing tstoken parameter`,
  `tsurl must be the first parameter`, `tstoken must be the last parameter`,
  `non-canonical tsurl`, `invalid tsexp`, `expired tsexp` (all `Proxy`), and
  `invalid tstoken` (`Forbidden`).
- The regression test `signed_url::tests::rejects_tsexp_moved_into_tsurl` was
  first run as an equivalent test against `reconstruct_and_validate_signed_target`
  on `5bd6e64`; the old validator accepted the replay and returned
  `target_url: "https://cdn.example/a?tsexp=1000"`.
- `proxy_request_refuses_unsupported_scheme` keeps fetch-path coverage for an
  `ftp://` target now that `proxy_rejects_unsupported_scheme` and
  `proxy_invalid_target_url_errors` are rejected by the layout check.
- The injection example uses a canonical `tsurl`.
- The optional JS test alignment was done: the mocked sign URLs in
  `dynamic_src_guard.test.ts`, which replaced `iframe.test.ts` and
  `image.test.ts`, and in `proxy_sign.test.ts` put `tsexp` before `tstoken`.

### Round 2: implementation self-review of `99d894a50`

- Correct the example hosts, distinguish client responses from logged errors,
  and document the click guard's delete-then-add replacement semantics.
- Exercise missing and mismatched tokens separately in adapter parity tests,
  including the generic response body for these errors and expired URLs.
- Keep verification internal, parse each click URL once, and consume the
  sorted rebuild map after computing diagnostics instead of cloning its pairs.
