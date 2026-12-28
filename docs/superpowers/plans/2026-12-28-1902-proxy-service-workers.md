# Proxy service worker implementation plan

**Goal** Prevent service worker installation from the signed proxy and configured asset routes in #1902.

**Architecture** Keep the request check and response policy in shared Rust code. Classify routes at dispatch, before networked filters. Retain the classification in response extensions across operator and Fastly header changes.

## 1. Protect both handlers

- [x] In `crates/trusted-server-core/src/proxy.rs`, send valid requests through both handlers with a scripted upstream. Compare ordinary script and module import delivery with the worker header, including repeated fields, HEAD and S3. Assert zero calls on refusal, a private 403 and no scope header on success.
- [x] Run `cargo test -p trusted-server-core --lib service_worker` and confirm the new assertions fail on the base.
- [x] In `crates/trusted-server-core/src/response_privacy.rs`, check comma-separated byte tokens, build the refusal and mark protected responses. Remove the scope header and append missing Vary fields unless a wildcard already applies. Call these helpers from the two handlers before target work and on output. Repeat the tests.

## 2. Preserve policy through dispatch

- [x] Exercise operator overrides, repeated Vary values, errors and publisher controls in the shared response privacy tests. Extend creative GET classification to mark all responses. Restore policy after operator headers.
- [x] In Axum and Fastly `src/app.rs`, refuse enabled creative worker requests before request filters. In Fastly fallback, select assets after excluding TSJS and integration routes and wrap all selected outcomes, including filter responses. Restore policy in Fastly `src/main.rs` after terminal effects.
- [x] Test routed and late-effect paths with `cargo test-fastly` and `cargo test-axum`. Check shared handling via `cargo test-cloudflare` and `cargo test-spin`. Confirm the disabled route and publisher fallback remain unchanged.

## 3. Verify delivery

- [x] Document cache rollout in both proxy and asset guides. Run formatting, target Clippy, adapter suites and repository checks. Review the complete diff and sign the verified changes.
- [x] With the local application, use a counting origin and a browser to load a cacheable script then request registration at that URL. Check the refusal, unchanged origin count, scope header absence and successful registration at a publisher URL.
