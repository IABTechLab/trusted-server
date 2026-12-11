# Sourcepoint reader location and cache bypass implementation plan

**Goal:** Dynamic Sourcepoint requests reach `cdn.privacy-mgmt.com` with the
reader's `geoOverride=CC-RR`, skip the platform cache, and return
`Cache-Control: no-store, private`. Static assets behave as before.

**Spec:** [`specs/2026-12-11-1755-sourcepoint-reader-geo-design.md`](../specs/2026-12-11-1755-sourcepoint-reader-geo-design.md)

**Architecture:** One path classifier in `SourcepointIntegration` picks the
request class. The handler uses the class to decide three things: whether the
upstream query gets `geoOverride`, which `OutboundCachePolicy` the send uses,
and how the response's `Cache-Control` is finished. Geo normalization is a
small pure function next to the classifier.

**Technology:** Rust 1.98.1, `trusted-server-core`, EdgeZero `v1.0.0`
`OutboundCachePolicy`, the core `ScriptedHttpClient` test support.

All paths below are relative to the worktree root
`~/worktrees/fix-1755-sourcepoint-geo-cache` unless stated.

## Setup

```sh
cd ~/worktrees/fix-1755-sourcepoint-geo-cache
cargo test -p trusted-server-core --target wasm32-wasip1 --lib integrations::sourcepoint
```

Baseline on `165a5c7f4` (2026-12-11): 70 passed, 0 failed.

## Tasks

- [x] **Classifier, tests first.** In the `sourcepoint.rs` test module, add a
      table test over a new `SourcepointIntegration::path_class(path) ->
PathClass` (`PathClass::Static`, `PathClass::Dynamic`). Static:
      `/unified/4.40.1/gdpr-tcf.bundle.js`, `/unified/bundle`,
      `/wrapperMessagingWithoutDetection.js`, `/module/sourcepoint.mjs`,
      `/x.CSS`, `/a.png`, `/a.jpg`, `/a.jpeg`, `/a.gif`, `/a.svg`, `/a.webp`,
      `/favicon.ico`, `/f.woff`, `/f.woff2`, `/f.ttf`. Dynamic:
      `/wrapper/v2/meta-data`, `/wrapper/v2/messages`, `/wrapper/v2/script`,
      `/wrapper/tcfv2/v1/gdpr/consent`, `/consent/tcfv2`,
      `/mms/v2/get_site_data`, `/index.html`, `/us_pm/index.html`, `/`,
      `/unknown`. See it fail, then add the enum and function. Replace
      `is_static_javascript_path` with `path_class(path) == PathClass::Static`
      at its call sites. Keep `is_likely_javascript_path` for the
      `Accept-Encoding` choice. Its static part now calls `path_class`, and it
      keeps the `SOURCEPOINT_SITE_DATA_PATH` check. Update
      `identifies_likely_javascript_paths` only if its expectations change.
- [x] **Geo normalization, tests first.** Add a table test over
      `sourcepoint_geo_override(geo: &GeoInfo) -> Result<String,
&'static str>` with the cases from the spec's "Geo normalization table".
      The error strings are `missing_country` and `invalid_country`. See it
      fail, then implement it as a free function near `parse_sourcepoint_url`.
      Don't share code with Didomi's `normalize_didomi_geo`. The two have
      different failure rules, and refactoring Didomi is out of scope.
- [x] **Query builder, tests first.** Add a table test over
      `upstream_query(query: Option<&str>, geo_override: Option<&str>) ->
Option<Cow<'_, str>>`. Cases:
  - `None`, `Some("DE-BE")` → `Some("geoOverride=DE-BE")`.
  - `Some("")`, `Some("DE-BE")` → `Some("geoOverride=DE-BE")`.
  - `Some("a=1&b=%7B%7D")`, `Some("DE-BE")` → `Some("a=1&b=%7B%7D&geoOverride=DE-BE")`,
    with the original bytes kept.
  - `Some("geoOverride=RS-XX&a=1")`, `Some("DE-BE")` → unchanged.
  - `Some("a=1&geoOverride=")`, `Some("DE-BE")` → unchanged, because the name
    is present.
  - `Some("GeoOverride=RS-XX")`, `Some("DE-BE")` → appended, because the
    match is case-sensitive.
  - `Some("a=1")`, `None` → `Some("a=1")`. `None`, `None` → `None`.

  Detect the existing pair with `url::form_urlencoded::parse`, comparing the
  decoded name to `geoOverride`. Implement after seeing the test fail.

- [x] **Stub geo for handler tests.** In the test module, add `StubGeo`
      (same shape as Didomi's: `Value(Option<GeoInfo>)` or `Failure`) and
      `Cdn::services_with_geo(GeoResult)`. It returns
      `RuntimeServices { geo: Arc::new(StubGeo(..)), ..self.services() }`.
      Add a `geo(country, region)` helper that builds a `GeoInfo`.
- [x] **Handler request tests, written before the handler change.** See them
      fail.
  - Dynamic GET `/wrapper/v2/meta-data?hasCsp=true&accountId=1` with geo
    DE/BE records
    `https://cdn.privacy-mgmt.com/wrapper/v2/meta-data?hasCsp=true&accountId=1&geoOverride=DE-BE`
    and `cache_policy: OutboundCachePolicy::Bypass` through
    `assert_transport`.
  - Dynamic POST `/wrapper/v2/messages?env=prod` with geo US/CA records
    `...&geoOverride=US-CA`, `Bypass`, and the body unchanged.
  - Dynamic GET with no query records `?geoOverride=DE-BE`.
  - Dynamic GET carrying `geoOverride=RS-XX` is forwarded unchanged.
  - Dynamic GET with geo `Ok(None)` and with `Failure` records the original
    URL and `Bypass`, and returns the upstream `200`.
  - Static GET `/wrapper.js?v=1` with geo DE/BE records the unchanged URL and
    `PlatformDefault`.
  - Update `sourcepoint_request_readback`. Its GET `/wrapper.js?v=1` stays
    `PlatformDefault`. Its POST `/consent/tcfv2` now expects `Bypass`. With
    noop geo there is no `geoOverride`, so its URL expectation doesn't change.
    Split the shared `for request in [get, post]` transport assertion.
- [x] **Handler request change.** In `handle`:
  1. After `strip_cdn_prefix`, compute `let class = Self::path_class(target_path);`.
  2. For `PathClass::Dynamic`, resolve the override. If the incoming query
     already has `geoOverride`, use nothing. Otherwise call
     `services.geo().lookup(services.client_info.client_ip)`. Map
     `Ok(Some(geo))` through `sourcepoint_geo_override`. Map `Ok(None)` to
     reason `geo_unavailable` and `Err(_)` to `lookup_failed`. On any error,
     log the spec's `warn` line with the reason and continue without an
     override.
  3. Pass `upstream_query(req.uri().query(), override.as_deref())` to
     `build_target_url`. The `log::info!` proxy line prints the final
     `target_url`.
  4. Send with `streamed(proxy_req, STREAMED_TIMEOUT).cache_policy(policy)`,
     where `policy` is `Bypass` for dynamic and `PlatformDefault` for static.

  Run the request tests until they pass.

- [x] **Response cache tests, written before the response change.** See them
      fail.
  - Passthrough dynamic JSON (`/wrapper/v2/meta-data`, `content-type:
application/json`). For each upstream variant, `cache-control: public,
max-age=3600, s-maxage=3600` with `etag` and `age`, none, `private,
max-age=60`, and `Set-Cookie`, the response has `cache-control: no-store,
private` and no `etag` or `age`.
  - Dynamic redirect (`302` to `https://cdn.privacy-mgmt.com/wrapper/v2/x`)
    keeps the rewritten `Location` and gets `no-store, private`.
  - Dynamic error (`500`) gets `no-store, private`.
  - Rewritten dynamic HTML (`/us_pm/index.html`) gets `no-store, private`.
    Update the existing HTML test that expects upstream or default policy.
  - Update `handle_javascript_cache_policy_follows_static_path_classification`.
    Dynamic paths now expect `no-store, private` in every row. Static rows
    don't change.
  - Update `handle_site_data_requests_identity_and_preserves_dynamic_cache_policy`
    to expect `no-store, private`. Rename it to
    `handle_site_data_requests_identity_and_private_dynamic_cache_policy`.
  - Static passthrough (`/a.png`, upstream `public, max-age=86400`) keeps its
    upstream value.
- [x] **Response change.** Thread `class` into the three finishing points:
      the non-UTF-8 fallback, `rewrite_javascript_response` /
      `rewrite_html_response`, and the passthrough tail. For dynamic, call
      `crate::response_privacy::enforce_terminal_private_cache_privacy(&mut
response)` as the last header change. For static, keep today's
      `apply_cache_headers` and the forced public TTL for rewritten static
      JavaScript. The simplest form is one private method
      `finish_cache_headers(&self, response, class, forwarded_cookies,
rewritten_static_js: bool)` used at all three points, so the rule lives
      in one place. Remove branches that are now unreachable. Fix the comments
      above `rewrite_javascript_response`, `rewrite_html_response` and the
      passthrough tail to describe the new rule.
- [x] **Docs.** Update `docs/guide/integrations/sourcepoint.md` as the spec's
      "Documentation" section says. Also update the module doc comment at the
      top of `sourcepoint.rs` with one line on reader location and cache
      bypass for dynamic paths. Add a `Fixed` entry to `CHANGELOG.md` under
      `## [1.0.0]` → `### Fixed` that names #1755, the `geoOverride`
      parameter, the bypass, and the `no-store, private` response policy on
      dynamic paths.
- [ ] **Vault link.** Add the PR link under "Related" in
      `~/Documents/MyObsidianVault/Projects/Trusted Server/plans/Verify Sourcepoint GDPR Answer by Fastly POP.md`
      once the PR exists.

## Deviations from the plan

- Post-review simplification replaced the `PathClass` design:
  - `handle` classifies with `is_dynamic_path`, builds the URL, and calls a
    new `forward` that holds the rest of the old handler. It then applies
    `enforce_terminal_private_cache_privacy` once to dynamic responses.
    `finish_cache_headers` is gone, and `is_static_javascript_path`,
    `is_likely_javascript_path`, `rewrite_javascript_response`,
    `rewrite_html_response` and their tests are unchanged from `main`.
  - `build_target_url` appends `geoOverride` with `Url::query_pairs_mut`, so
    `upstream_query` and its test are gone.
  - Country and region normalization moved to `GeoInfo::normalized_country`
    and `GeoInfo::normalized_region`, shared with Didomi, reversing the
    "don't share code with Didomi" step above. `StubGeo` and `GeoResult` moved
    to `platform::test_support`.
  - Handler tests drop rows that no longer change the outcome.
- Review follow-up: a US reader without a usable region gets no `geoOverride`
  instead of `US-XX`, because `US-XX` turns off Sourcepoint's US rules. That
  case logs at `debug`. The Cloudflare adapter now reads `cf-region-code`
  into `GeoInfo.region`, so Cloudflare readers get a region when the zone's
  visitor-location managed transform is on. The
  guide and spec now limit the `no-store, private` promise to responses
  relayed from Sourcepoint, and say TS never _adds_ `geoOverride` to static
  requests. The new test fixtures build JSON with `json!`.
- Added `handle_keeps_static_pass_through_cache_policy`, so a static
  pass-through keeps its upstream `Cache-Control` and `ETag`.
- A panic aborts the whole wasm test binary under Viceroy, so red runs used a
  per-test loop to list every failing test.

## Focused checks

Run during iteration:

```sh
cargo test -p trusted-server-core --target wasm32-wasip1 --lib integrations::sourcepoint
cargo clippy-fastly
```

## Gates before handoff

```sh
cargo fmt --all -- --check
cargo clippy-fastly
cargo clippy-axum
cargo clippy-cloudflare
cargo clippy-cloudflare-wasm
cargo clippy-spin-native
cargo clippy-spin-wasm
cargo test-fastly
cargo test-axum
cargo test-cloudflare
cargo test-spin
```

`sourcepoint.rs` is core code shared by all adapters, so every adapter's clippy
and tests run. Docs formatting follows the repo's docs checks, if any are
configured for `docs/`.

## Live verification (after merge to a staging deploy)

1. Deploy the branch to staging.
2. Rerun the L001 `sp.sh` matrix with cache misses only (`&_cb=<random>`), from
   DE, RS, NL and US exits, with a new connection per request.
3. Pass criteria, from the spec: DE `true` at BER and FRA, RS `false` at FRA,
   NL `true`, US state-level `usnat`, no Fastly HIT on dynamic paths, and no
   rising `Age`.
4. Run one unbusted pair from two exits on the same POP and confirm each gets
   its own answer.
5. Record results in the vault plan note.

## Out of scope

- Confirming with Sourcepoint that `geoOverride` is supported for proxied
  production traffic. This is tracked separately and doesn't block the PR.
- Removing `X-Forwarded-For`.
- Switching the Cloudflare adapter to EdgeZero's `ctx.geo()`. It needs the
  baked manifest and a `direct_ingress = true` declaration.
