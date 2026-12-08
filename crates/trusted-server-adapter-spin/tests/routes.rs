//! Route tests for the Spin adapter.
//!
//! Runs on the host target (no Spin runtime), so Spin runtime bindings are not
//! exercised. Every outbound call goes through a scripted client, so nothing
//! reaches the network. Tests with business logic that depends on external
//! stores assert routing only; deterministic auth and method gates assert exact
//! status codes.

// Test crates may buffer bodies with `Body::into_bytes`.
#![allow(clippy::disallowed_methods)]

use edgezero_adapter_spin::SPIN_PLATFORM;
use edgezero_core::app::App;
use edgezero_core::body::Body;
use edgezero_core::http::{
    HeaderValue, Method, Request, Response, StatusCode, header, request_builder,
};
use edgezero_core::ingress::{IngressDispatchOutcome, IngressFraming, IngressHeadAccounting};
use edgezero_core::outbound::ResponseDecoding;
use edgezero_core::response_egress_framing::ResponseEgressFramingMode;
use edgezero_core::router::RouterService;
use trusted_server_adapter_spin::app::TrustedServerApp;
use trusted_server_core::constants::TS_GIT_VERSION;
use trusted_server_core::http_util::ENDPOINT_TURNED_OFF_BODY;
use trusted_server_core::platform::HttpClient;
use trusted_server_core::settings::Settings;
use trusted_server_core::test_support::insert_outbound_client;
use trusted_server_core::test_support::logging::LogCapture;
use trusted_server_core::test_support::publisher_input_cap::{self, Served};
use trusted_server_core::test_support::scripted_client::{
    RecordedRequest, ScriptedHttpClient, ScriptedReply, TestClock,
};

/// Build the full application router from explicit test settings.
///
/// The settings baked into the binary contain placeholder secrets that
/// `get_settings()` rejects by design, which would turn every route into a
/// startup error page (and its route table into the fallback-only set).
/// The handler regex is the production-shaped `^/_ts/admin`, matching
/// `Settings::ADMIN_ENDPOINTS` and the default config, so the canonical
/// `/_ts/admin/keys/*` routes are auth-gated exactly as in production.
fn test_router() -> RouterService {
    TrustedServerApp::routes_with_settings(test_settings())
        .expect("should build router from test settings")
}

/// The settings [`test_router`] builds its router from.
fn test_settings() -> Settings {
    Settings::from_toml(
        r#"
            [[handlers]]
            path = "^/_ts/admin"
            username = "admin"
            password = "admin-pass"

            [publisher]
            domain = "test-publisher.example.com"
            cookie_domain = ".test-publisher.example.com"
            origin_url = "https://origin.test-publisher.example.com"
            proxy_secret = "route-test-proxy-secret"

            [ec]
            passphrase = "test-secret-key-32-bytes-minimum"

            [auction]
            enabled = true
        "#,
    )
    .expect("should parse route test settings")
}

async fn route(router: RouterService, mut req: Request) -> Response {
    // `oneshot` skips `EdgeZero`'s request conversion, which installs the
    // adapter's default client, so install one that fails every request.
    insert_outbound_client(
        &mut req,
        HttpClient::with_client(ScriptedHttpClient::forbidding()),
    );
    router.oneshot(req).await.expect("should route request")
}

// ---------------------------------------------------------------------------
// Synthesized headers on EdgeZero's canonical responses
// ---------------------------------------------------------------------------

/// Dispatches one request through the app `run_app` assembles, so the
/// policies `TrustedServerApp::configure` installs apply, and returns the
/// response head as egress would write it.
async fn dispatch_through_app(method: Method, target: &str) -> Response {
    let app = App::from_router::<TrustedServerApp>(test_router(), SPIN_PLATFORM)
        .expect("should assemble the app with its edge policies");
    let request = request_builder()
        .method(method)
        .uri(target)
        .body(Body::empty())
        .expect("should build request");
    let outcome = app
        .dispatch_ingress(
            request,
            app.monotonic_now(),
            IngressHeadAccounting::HostManaged,
            IngressFraming::HostManaged,
        )
        .await
        .expect("should admit the request");
    let envelope = match outcome {
        IngressDispatchOutcome::Response(envelope) => Some(envelope),
        _ => None,
    }
    .expect("should answer with a response");
    let (prepared, _policy, mut attempt, clock) = envelope
        .begin(ResponseEgressFramingMode::ExplicitBufferedLength)
        .map_err(|_failure| "response egress failed before conversion")
        .expect("should begin response egress");
    assert!(attempt.begin_writing(), "should start writing the response");
    assert!(
        attempt.complete(clock.now()),
        "should complete the response"
    );
    prepared.into_response()
}

/// Returns the git version compiled into this build.
///
/// # Panics
///
/// Panics when the build has none, so a version assertion cannot pass on an
/// absent header.
fn compiled_git_version() -> &'static str {
    TS_GIT_VERSION.expect("should compile a git version into the test build")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn canonical_not_found_carries_x_ts_version() {
    // The publisher fallback claims every origin-form path, so only an
    // asterisk-form target has no route and gets EdgeZero's canonical 404.
    let response = dispatch_through_app(Method::OPTIONS, "*").await;

    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "should answer an unrouted target with the canonical 404"
    );
    assert_eq!(
        response
            .headers()
            .get("x-ts-version")
            .and_then(|value| value.to_str().ok()),
        Some(compiled_git_version()),
        "should add the compiled-in git version to the canonical 404"
    );
}

/// A handler `Err` still passes through the finalize middleware.
///
/// `dispatch_ingress` installs no outbound client, so the auction handler
/// fails before it runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handler_error_carries_x_ts_version() {
    let response = dispatch_through_app(Method::POST, "/auction").await;

    assert_eq!(
        response.status(),
        StatusCode::INTERNAL_SERVER_ERROR,
        "should answer the failed Spin handler with 500"
    );
    assert_eq!(
        response
            .headers()
            .get("x-ts-version")
            .and_then(|value| value.to_str().ok()),
        Some(compiled_git_version()),
        "should add the compiled-in git version to the handler error response"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn canonical_method_not_allowed_carries_allow_and_x_ts_version() {
    let response = dispatch_through_app(Method::TRACE, "/auction").await;

    assert_eq!(
        response.status(),
        StatusCode::METHOD_NOT_ALLOWED,
        "should answer an unrouted method on a known path with the canonical 405"
    );
    assert_eq!(
        response
            .headers()
            .get(header::ALLOW)
            .and_then(|value| value.to_str().ok()),
        Some("DELETE, GET, HEAD, OPTIONS, PATCH, POST, PUT"),
        "should list the path's methods in sorted order"
    );
    assert_eq!(
        response
            .headers()
            .get("x-ts-version")
            .and_then(|value| value.to_str().ok()),
        Some(compiled_git_version()),
        "should add the compiled-in git version to the canonical 405"
    );
}

#[test]
fn edgezero_manifest_loads_and_resolves_spin_stores() {
    let loader = edgezero_core::manifest::ManifestLoader::load_from_str(include_str!(
        "../../../edgezero.toml"
    ));
    let manifest = loader.manifest();

    assert!(
        manifest.stores.config.is_some(),
        "edgezero.toml should declare the config store that `ts config push` targets"
    );
    assert_eq!(
        manifest
            .stores
            .kv
            .as_ref()
            .expect("should declare a KV store")
            .default_id(),
        "trusted_server_kv",
        "edgezero.toml should declare the `trusted_server_kv` store"
    );
    assert!(
        manifest.secret_store_enabled(edgezero_core::app::SPIN_ADAPTER),
        "edgezero.toml should enable the secret store for Spin"
    );
}

// ---------------------------------------------------------------------------
// Middleware regression tests — verify FinalizeResponseMiddleware and
// AuthMiddleware are wired so they cannot be removed silently.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authenticated_admin_routes_return_501() {
    for (path, body) in [
        ("/_ts/admin/keys/rotate", "{}"),
        (
            "/_ts/admin/keys/deactivate",
            r#"{"kid":"test-key","delete":false}"#,
        ),
    ] {
        let req = request_builder()
            .method("POST")
            .uri(path)
            .header("authorization", "Basic YWRtaW46YWRtaW4tcGFzcw==")
            .header("content-type", "application/json")
            .body(edgezero_core::body::Body::from(body))
            .expect("should build request");
        let resp = route(test_router(), req).await;

        assert_eq!(
            resp.status().as_u16(),
            501,
            "{path} should report that Spin key management is unsupported"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authenticated_admin_ec_routes_return_501() {
    // The EC identity graph is Fastly KV backed, so Spin answers the admin
    // EC lookup routes locally with 501 instead of letting them fall through
    // to the publisher fallback.
    let sample_ec_id = format!("{}.abc123", "a".repeat(64));
    for path in [
        "/_ts/admin/ec".to_owned(),
        format!("/_ts/admin/ec/{sample_ec_id}"),
    ] {
        let req = request_builder()
            .method("GET")
            .uri(&path)
            .header("authorization", "Basic YWRtaW46YWRtaW4tcGFzcw==")
            .body(edgezero_core::body::Body::empty())
            .expect("should build request");
        let resp = route(test_router(), req).await;

        assert_eq!(
            resp.status().as_u16(),
            501,
            "{path} should report that Spin EC lookup is unsupported"
        );
        assert_eq!(
            resp.headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("application/json")
        );
        assert_eq!(
            resp.headers()
                .get("cache-control")
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_ec_route_without_credentials_returns_401() {
    let req = request_builder()
        .method("GET")
        .uri("/_ts/admin/ec")
        .body(edgezero_core::body::Body::empty())
        .expect("should build unauthenticated admin EC request");
    let resp = route(test_router(), req).await;

    assert_eq!(resp.status().as_u16(), 401);
    assert!(
        resp.headers().contains_key("www-authenticate"),
        "admin EC 401 should include the Basic authentication challenge"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authenticated_admin_eids_route_returns_200() {
    // The EIDs echo is pure request inspection (no KV), so this adapter
    // serves the real handler.
    let req = request_builder()
        .method("GET")
        .uri("/_ts/admin/eids")
        .header("authorization", "Basic YWRtaW46YWRtaW4tcGFzcw==")
        .body(edgezero_core::body::Body::empty())
        .expect("should build request");
    let resp = route(test_router(), req).await;

    assert_eq!(
        resp.status().as_u16(),
        200,
        "/_ts/admin/eids should serve the real EIDs echo handler"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authenticated_admin_diagnostic_fallback_is_denied_locally() {
    let ec_id = format!("{}.abc123", "a".repeat(64));
    let valid_paths = [
        "/_ts/admin/ec".to_owned(),
        format!("/_ts/admin/ec/{ec_id}"),
        "/_ts/admin/eids".to_owned(),
    ];

    for path in valid_paths {
        for method in ["POST", "HEAD", "OPTIONS", "PUT", "PATCH", "DELETE"] {
            let request = request_builder()
                .method(method)
                .uri(&path)
                .header("authorization", "Basic YWRtaW46YWRtaW4tcGFzcw==")
                .body(edgezero_core::body::Body::from("sensitive-admin-body"))
                .expect("should build authenticated admin request");
            let response = route(test_router(), request).await;

            assert_eq!(response.status().as_u16(), 405);
            assert_eq!(
                response
                    .headers()
                    .get("allow")
                    .and_then(|v| v.to_str().ok()),
                Some("GET")
            );
            assert_eq!(
                response
                    .headers()
                    .get("cache-control")
                    .and_then(|v| v.to_str().ok()),
                Some("no-store")
            );
        }
    }

    for path in [
        "/_ts/admin/ec/".to_owned(),
        format!("/_ts/admin/ec/{ec_id}/extra"),
        "/_ts/admin/eids/".to_owned(),
        "/_ts/admin/eids/extra".to_owned(),
        "/_ts/admin/eids.json".to_owned(),
        "/_ts/admin/ec;foo".to_owned(),
        format!("/_ts/admin/ec%2F{ec_id}"),
        // Percent-encoded separators match the `^/_ts/admin` basic-auth
        // handler but not a literal-slash namespace check, so they must be
        // reserved before publisher fallback forwards credentials upstream.
        "/_ts/admin%2Fec".to_owned(),
        "/_ts/admin%2fec".to_owned(),
        // Retired non-`/_ts` alias namespace: only the two exact paths are
        // routed to a local deny, so descendants and encoded separators must
        // be reserved at the shared fallback boundary.
        "/admin/keys".to_owned(),
        "/admin/keys/rotate/extra".to_owned(),
        "/admin/keys%2Frotate".to_owned(),
        "/admin%2fkeys/rotate".to_owned(),
        // Multi-encoded separators survive a single decode, so the reservation
        // decodes to a fixed point before the publisher fallback runs.
        "/admin%252Fkeys/rotate".to_owned(),
        "/_ts%252Fadmin/ec".to_owned(),
    ] {
        for method in ["GET", "POST"] {
            let request = request_builder()
                .method(method)
                .uri(&path)
                .header("authorization", "Basic YWRtaW46YWRtaW4tcGFzcw==")
                .body(edgezero_core::body::Body::from("sensitive-admin-body"))
                .expect("should build malformed admin request");
            let response = route(test_router(), request).await;

            assert_eq!(response.status().as_u16(), 404);
            assert_eq!(
                response
                    .headers()
                    .get("cache-control")
                    .and_then(|v| v.to_str().ok()),
                Some("no-store")
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn health_route_returns_ok() {
    // Parity with the Fastly/Axum adapters: GET /health is a cheap liveness probe
    // answering 200 "ok", not routed through publisher handling.
    let router = test_router();

    let req = request_builder()
        .method("GET")
        .uri("/health")
        .body(edgezero_core::body::Body::empty())
        .expect("should build request");

    let resp = route(router, req).await;

    assert_eq!(
        resp.status().as_u16(),
        200,
        "health probe should return 200"
    );

    let body = resp.into_body().into_bytes().unwrap_or_default();
    assert_eq!(&body[..], b"ok", "health probe should return the body `ok`");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn finalize_middleware_injects_geo_header() {
    // The X-Geo-Info-Available header is injected by FinalizeResponseMiddleware.
    // Its absence on any response means the middleware was not wired.
    let router = test_router();

    let req = request_builder()
        .method("GET")
        .uri("/.well-known/trusted-server.json")
        .body(edgezero_core::body::Body::empty())
        .expect("should build request");

    let resp = route(router, req).await;

    assert!(
        resp.headers().contains_key("x-geo-info-available"),
        "FinalizeResponseMiddleware must inject X-Geo-Info-Available on every response"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auth_middleware_runs_in_chain_for_protected_routes() {
    // Verifies that AuthMiddleware is wired into the middleware chain for auction
    // requests. Without it, FinalizeResponseMiddleware would still run but auth
    // challenges would be skipped silently.
    //
    // CI settings may not have basic_auth configured, so this test does not
    // assert 401 — it asserts that both middleware layers ran (X-Geo-Info-Available
    // present) and that the route is actually reached (status != 404).
    let router = test_router();

    let req = request_builder()
        .method("POST")
        .uri("/auction")
        .header("content-type", "application/json")
        .body(edgezero_core::body::Body::from("{}"))
        .expect("should build request");

    let resp = route(router, req).await;

    assert!(
        resp.headers().contains_key("x-geo-info-available"),
        "middleware chain must inject X-Geo-Info-Available even on auth-rejected responses"
    );
    assert_ne!(
        resp.status().as_u16(),
        404,
        "auction endpoint must be routed"
    );
}

// ---------------------------------------------------------------------------
// Route smoke tests — verify all adapter routes are registered. Some handlers
// depend on platform stores or outbound proxy settings, so those tests assert
// "not the 404 route miss" rather than a full business result.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tsjs_route_is_routed_not_5xx() {
    let router = test_router();
    let req = request_builder()
        .method("GET")
        .uri("/static/tsjs=0000000000000000")
        .body(edgezero_core::body::Body::empty())
        .expect("should build request");
    let resp = route(router, req).await;
    let status = resp.status().as_u16();
    // The tsjs route is matched by the /{*rest} catch-all. The handler returns
    // 404 for an unknown hash; that is application behaviour, not a route miss.
    assert!(status < 500, "tsjs route must not 5xx: got {status}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tsjs_route_matching_hash_uses_s_maxage_fallback() {
    let router = test_router();
    let src = trusted_server_core::tsjs::tsjs_script_src(&["creative"]);
    let req = request_builder()
        .method("GET")
        .uri(src)
        .body(edgezero_core::body::Body::empty())
        .expect("should build request");

    let resp = route(router, req).await;

    assert_eq!(
        resp.status().as_u16(),
        200,
        "matching TSJS hash should serve OK"
    );
    assert_eq!(
        resp.headers()
            .get("cache-control")
            .and_then(|value| value.to_str().ok()),
        Some("public, max-age=31536000, s-maxage=31536000, immutable"),
        "Spin adapter should render the portable s-maxage fallback"
    );
    assert!(
        resp.headers().get("surrogate-control").is_none(),
        "s-maxage fallback must not emit Fastly Surrogate-Control"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verify_signature_is_routed() {
    let router = test_router();
    let req = request_builder()
        .method("POST")
        .uri("/verify-signature")
        .header("content-type", "application/json")
        .body(edgezero_core::body::Body::from("{}"))
        .expect("should build request");
    let resp = route(router, req).await;
    assert_ne!(
        resp.status().as_u16(),
        404,
        "/verify-signature must be routed"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verify_signature_put_falls_through_to_publisher_fallback() {
    // PUT is one of the publisher-fallback methods, and /verify-signature only
    // handles POST directly. Mirroring Fastly/Axum, a non-primary method on a
    // named path must fall through to the publisher/integration fallback (which
    // 502s here without a live origin) rather than returning a router-level 405.
    let router = test_router();
    let req = request_builder()
        .method("PUT")
        .uri("/verify-signature")
        .body(edgezero_core::body::Body::empty())
        .expect("should build request");
    let resp = route(router, req).await;

    let status = resp.status().as_u16();
    assert_ne!(
        status, 405,
        "PUT /verify-signature must fall through to publisher fallback, not 405"
    );
    assert_ne!(
        status, 404,
        "PUT /verify-signature must be routed to the fallback, not a route miss"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_rotate_key_is_routed() {
    let router = test_router();
    let req = request_builder()
        .method("POST")
        .uri("/_ts/admin/keys/rotate")
        .header("content-type", "application/json")
        .body(edgezero_core::body::Body::from("{}"))
        .expect("should build request");
    let resp = route(router, req).await;
    assert_ne!(
        resp.status().as_u16(),
        404,
        "/admin/keys/rotate must be routed"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_deactivate_key_is_routed() {
    let router = test_router();
    let req = request_builder()
        .method("POST")
        .uri("/_ts/admin/keys/deactivate")
        .header("content-type", "application/json")
        .body(edgezero_core::body::Body::from("{}"))
        .expect("should build request");
    let resp = route(router, req).await;
    assert_ne!(
        resp.status().as_u16(),
        404,
        "/admin/keys/deactivate must be routed"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_admin_aliases_denied_locally_not_proxied_to_publisher() {
    // The production basic-auth regex `^/_ts/admin` does not match
    // `/admin/keys/*`, so those aliases are not auth-gated. Any
    // publisher-fallback method carrying an `Authorization` header must be
    // denied locally with 404, never proxied to the publisher origin.
    for path in ["/admin/keys/rotate", "/admin/keys/deactivate"] {
        for method in ["GET", "POST", "HEAD", "OPTIONS", "PUT", "PATCH", "DELETE"] {
            let router = test_router();
            let req = request_builder()
                .method(method)
                .uri(path)
                .header("authorization", "Basic YWRtaW46YWRtaW4tcGFzcw==")
                .header("content-type", "application/json")
                .body(edgezero_core::body::Body::from("{\"key_id\":\"leak-me\"}"))
                .expect("should build authorized legacy-alias request");

            let resp = route(router, req).await;

            assert_eq!(
                resp.status().as_u16(),
                404,
                "legacy {method} {path} with Authorization must be denied locally (404), not proxied to publisher"
            );
            assert!(
                !resp.headers().contains_key("www-authenticate"),
                "legacy {method} {path} must not issue an admin auth challenge"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auction_is_routed() {
    let router = test_router();
    let req = request_builder()
        .method("POST")
        .uri("/auction")
        .header("content-type", "application/json")
        .body(edgezero_core::body::Body::from(r#"{"adUnits":[]}"#))
        .expect("should build request");
    let resp = route(router, req).await;
    assert_ne!(resp.status().as_u16(), 404, "/auction must be routed");
}

/// `GET` on the SPA re-auction endpoint must reach the page-bids handler on
/// both the canonical path and its deprecated `/__ts/` alias.
///
/// The alias is what pre-rename tsjs bundles still request, and on a SPA that
/// path is what delivers ads for in-session navigations — so a dropped or
/// misspelled registration silently costs revenue rather than erroring loudly.
/// Spin registers `GET` and `OPTIONS` separately, so the preflight-denial parity
/// test does not imply the `GET` side is wired.
///
/// Paths are literals rather than `PAGE_BIDS_PATH` / `PAGE_BIDS_LEGACY_PATH`:
/// this pins the actual URL the client fetches, which asserting a const against
/// itself would not.
///
/// These test settings configure no creative opportunities, so the handler's own
/// deterministic answer is a 404 `Creative opportunities not configured`. That
/// body is the anchor: an unregistered path would instead fall through to the
/// publisher fallback and attempt an outbound fetch to the (nonexistent) test
/// origin, which cannot produce this message. A bare `!= 404` check would be
/// wrong here — the handler legitimately returns 404 under this config.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn page_bids_get_is_routed_on_canonical_path_and_alias() {
    let mut responses = Vec::new();

    for path in ["/_ts/page-bids", "/__ts/page-bids"] {
        let req = request_builder()
            .method("GET")
            .uri(path)
            .header("sec-fetch-site", "same-origin")
            .body(edgezero_core::body::Body::empty())
            .expect("should build request");
        let resp = route(test_router(), req).await;
        let status = resp.status().as_u16();
        let body = String::from_utf8_lossy(&resp.into_body().into_bytes().unwrap_or_default())
            .into_owned();

        assert!(
            body.contains("Creative opportunities not configured"),
            "GET {path} must reach the page-bids handler, \
             got status {status} body {body:?}"
        );

        responses.push((status, body));
    }

    assert_eq!(
        responses[0], responses[1],
        "the deprecated alias must answer identically to the canonical path"
    );
}

// ---------------------------------------------------------------------------
// Publisher fallback method parity — non-GET/POST methods must reach the
// publisher origin fallback (not a router-level 405), matching Fastly/Axum.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn head_root_reaches_publisher_fallback() {
    let router = test_router();
    let req = request_builder()
        .method("HEAD")
        .uri("/")
        .body(edgezero_core::body::Body::empty())
        .expect("should build request");
    let resp = route(router, req).await;
    assert_ne!(
        resp.status().as_u16(),
        405,
        "HEAD / must reach the publisher fallback, not return 405"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn options_page_reaches_publisher_fallback() {
    let router = test_router();
    let req = request_builder()
        .method("OPTIONS")
        .uri("/some/page")
        .body(edgezero_core::body::Body::empty())
        .expect("should build request");
    let resp = route(router, req).await;
    assert_ne!(
        resp.status().as_u16(),
        405,
        "OPTIONS /some/page (CORS preflight) must reach the publisher fallback, not 405"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn head_named_get_route_reaches_publisher_fallback() {
    // /first-party/proxy handles GET directly; HEAD is non-primary and must fall
    // through to the publisher fallback rather than returning a router-level 405.
    let router = test_router();
    let req = request_builder()
        .method("HEAD")
        .uri("/first-party/proxy")
        .body(edgezero_core::body::Body::empty())
        .expect("should build request");
    let resp = route(router, req).await;
    assert_ne!(
        resp.status().as_u16(),
        405,
        "HEAD /first-party/proxy must reach the publisher fallback, not 405"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_party_proxy_is_routed() {
    let router = test_router();
    let req = request_builder()
        .method("GET")
        .uri("/first-party/proxy")
        .body(edgezero_core::body::Body::empty())
        .expect("should build request");
    let resp = route(router, req).await;
    assert_ne!(
        resp.status().as_u16(),
        404,
        "/first-party/proxy must be routed"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_party_click_is_routed() {
    let router = test_router();
    let req = request_builder()
        .method("GET")
        .uri("/first-party/click")
        .body(edgezero_core::body::Body::empty())
        .expect("should build request");
    let resp = route(router, req).await;
    assert_ne!(
        resp.status().as_u16(),
        404,
        "/first-party/click must be routed"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_party_sign_get_is_routed() {
    let router = test_router();
    let req = request_builder()
        .method("GET")
        .uri("/first-party/sign")
        .body(edgezero_core::body::Body::empty())
        .expect("should build request");
    let resp = route(router, req).await;
    assert_ne!(
        resp.status().as_u16(),
        404,
        "GET /first-party/sign must be routed"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_party_sign_post_is_routed() {
    let router = test_router();
    let req = request_builder()
        .method("POST")
        .uri("/first-party/sign")
        .header("content-type", "application/json")
        .body(edgezero_core::body::Body::from("{}"))
        .expect("should build request");
    let resp = route(router, req).await;
    assert_ne!(
        resp.status().as_u16(),
        404,
        "POST /first-party/sign must be routed"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_party_proxy_rebuild_is_routed() {
    let router = test_router();
    let req = request_builder()
        .method("POST")
        .uri("/first-party/proxy-rebuild")
        .header("content-type", "application/json")
        .body(edgezero_core::body::Body::from("{}"))
        .expect("should build request");
    let resp = route(router, req).await;
    assert_ne!(
        resp.status().as_u16(),
        404,
        "/first-party/proxy-rebuild must be routed"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_party_proxy_rebuild_get_is_routed() {
    // The opaque-origin creative click guard recovers via GET navigation, so the
    // route must be registered for GET and must not fall through to the
    // publisher origin. This asserts routing only; the 302 and its rebuilt
    // Location are covered by `proxy_rebuild_get_with_origin_form_uri_redirects`
    // in the core crate, which can sign a real `tsclick`.
    let router = test_router();
    let req = request_builder()
        .method("GET")
        .uri("/first-party/proxy-rebuild?tsclick=%2Ffirst-party%2Fclick%3Ftsurl%3Dhttps%253A%252F%252Fexample.com")
        .body(edgezero_core::body::Body::empty())
        .expect("should build request");
    let resp = route(router, req).await;
    assert_ne!(
        resp.status().as_u16(),
        404,
        "GET /first-party/proxy-rebuild must be routed"
    );
}

const TURNED_OFF_REQUESTS: &[(&str, &str)] = &[
    ("GET", "/first-party/proxy"),
    ("GET", "/first-party/sign"),
    ("POST", "/first-party/sign"),
    ("GET", "/first-party/click"),
    ("GET", "/first-party/proxy-rebuild"),
    ("POST", "/first-party/proxy-rebuild"),
    ("POST", "/auction"),
];

/// Build a router from [`test_settings`] with the auction and creative
/// rewriting off.
fn turned_off_router() -> RouterService {
    let mut settings = test_settings();
    settings.auction.enabled = false;
    settings.auction.rewrite_creatives = false;

    TrustedServerApp::routes_with_settings(settings)
        .expect("should build router with the endpoints turned off")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turned_off_endpoints_answer_404_locally() {
    let router = turned_off_router();

    for (method, path) in TURNED_OFF_REQUESTS {
        let label = format!("{method} {path}");
        let req = request_builder()
            .method(*method)
            .uri(*path)
            .body(edgezero_core::body::Body::empty())
            .expect("should build turned-off request");

        let resp = route(router.clone(), req).await;

        assert_eq!(
            resp.status().as_u16(),
            404,
            "{label}: should answer 404 while turned off"
        );
        assert_eq!(
            resp.headers()
                .get("cache-control")
                .and_then(|value| value.to_str().ok()),
            Some("no-store, private"),
            "{label}: should keep the turned-off answer out of every cache"
        );
        assert_eq!(
            resp.headers()
                .get("content-type")
                .and_then(|value| value.to_str().ok()),
            Some("text/plain; charset=utf-8"),
            "{label}: should answer the turned-off body as plain text"
        );
        let body = resp
            .into_body()
            .into_bytes()
            .unwrap_or_else(|| panic!("{label}: should buffer the turned-off body"));
        assert_eq!(
            body.as_ref(),
            ENDPOINT_TURNED_OFF_BODY.as_bytes(),
            "{label}: should answer the turned-off body"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_switch_turns_off_only_its_own_endpoints() {
    // The first case is the default auction config: the auction off and the
    // creative switches at their defaults. The last two set click
    // wrapping apart from `rewrite_creatives`.
    for (auction_enabled, rewrite_creatives, rewrite_clicks) in [
        (false, true, None),
        (true, false, None),
        (true, false, Some(true)),
        (true, true, Some(false)),
    ] {
        let mut settings = test_settings();
        settings.auction.enabled = auction_enabled;
        settings.auction.rewrite_creatives = rewrite_creatives;
        settings.auction.rewrite_clicks = rewrite_clicks;
        let router = TrustedServerApp::routes_with_settings(settings)
            .expect("should build router for the switches");

        for (method, path) in TURNED_OFF_REQUESTS {
            let label = format!(
                "{method} {path} with auction.enabled = {auction_enabled}, \
                 rewrite_creatives = {rewrite_creatives}, rewrite_clicks = {rewrite_clicks:?}"
            );
            let expected_off = match *path {
                "/auction" => !auction_enabled,
                "/first-party/click" | "/first-party/proxy-rebuild" => {
                    !rewrite_clicks.unwrap_or(rewrite_creatives)
                }
                _ => !rewrite_creatives,
            };
            let req = request_builder()
                .method(*method)
                .uri(*path)
                .body(edgezero_core::body::Body::empty())
                .expect("should build switch request");

            let resp = route(router.clone(), req).await;

            let turned_off = resp.status().as_u16() == 404
                && resp
                    .into_body()
                    .into_bytes()
                    .is_some_and(|body| body.as_ref() == ENDPOINT_TURNED_OFF_BODY.as_bytes());
            assert_eq!(
                turned_off, expected_off,
                "{label}: should follow only its own switch"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// First-party absolute-URI regression — Spin delivers a path-only request URI
// (built from IncomingRequest::path_with_query), so the shared proxy/click/sign
// handlers, which parse `req.uri()` with `url::Url::parse`, would fail with
// "Invalid URL" unless the adapter rebuilds an absolute URI from spin-full-url.
// ---------------------------------------------------------------------------

/// Extract a top-level JSON string field value. The sign response only contains
/// url-encoded values (no quotes or backslash escapes), so a substring scan is
/// sufficient and avoids pulling in a JSON dependency for the test crate.
fn json_string_field(body: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let start = body.find(&needle)? + needle.len();
    let rest = &body[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_party_sign_get_with_path_only_uri_signs_target() {
    // The router sees a path-only URI (as Spin produces); spin-full-url carries
    // the trusted absolute URL the adapter uses to reconstruct req.uri(). Without
    // the reconstruction, the GET sign handler cannot parse its own ?url= query
    // and returns a 400 "Invalid URL" instead of a signed href.
    let router = test_router();
    let req = request_builder()
        .method("GET")
        .uri("/first-party/sign?url=https://cdn.example/a.png")
        .header(
            "spin-full-url",
            "https://www.publisher.example/first-party/sign?url=https://cdn.example/a.png",
        )
        .body(edgezero_core::body::Body::empty())
        .expect("should build request");
    let resp = route(router, req).await;
    assert_eq!(
        resp.status().as_u16(),
        200,
        "GET /first-party/sign must parse its query from the reconstructed absolute URI"
    );
    let body = String::from_utf8(resp.into_body().into_bytes().unwrap_or_default().to_vec())
        .expect("sign response body should be UTF-8");
    assert!(
        body.contains("\"href\""),
        "sign response must contain a signed href, got: {body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_party_proxy_round_trip_through_spin_router() {
    // Sign a target, then route the emitted /first-party/proxy?... href back
    // through the Spin router. With a path-only URI the proxy handler would fail
    // signed-target reconstruction with a 400 "Invalid URL"; with the absolute
    // URI it validates the token and proceeds to the (native-unavailable)
    // outbound fetch, so the status is anything but the 400/404 it would be if
    // the request never passed validation/routing.
    let router = test_router();

    let sign_req = request_builder()
        .method("GET")
        .uri("/first-party/sign?url=https://cdn.example/a.png")
        .header(
            "spin-full-url",
            "https://www.publisher.example/first-party/sign?url=https://cdn.example/a.png",
        )
        .body(edgezero_core::body::Body::empty())
        .expect("should build request");
    let sign_resp = route(router, sign_req).await;
    assert_eq!(
        sign_resp.status().as_u16(),
        200,
        "sign step must succeed before the proxy round-trip"
    );
    let sign_body = String::from_utf8(
        sign_resp
            .into_body()
            .into_bytes()
            .unwrap_or_default()
            .to_vec(),
    )
    .expect("sign response body should be UTF-8");
    let href =
        json_string_field(&sign_body, "href").expect("sign response must include a signed href");
    let (_, authority_and_path) = href
        .split_once("://")
        .expect("should return an absolute signed href");
    let (_, path_and_query) = authority_and_path
        .split_once('/')
        .expect("should include a path in the signed href");
    let href_path_and_query = format!("/{path_and_query}");
    assert!(
        href_path_and_query.starts_with("/first-party/proxy?"),
        "signed href must target the proxy path"
    );

    let router = test_router();
    let proxy_req = request_builder()
        .method("GET")
        .uri(href_path_and_query)
        .header("spin-full-url", href)
        .body(edgezero_core::body::Body::empty())
        .expect("should build proxy request");
    let proxy_resp = route(router, proxy_req).await;
    let status = proxy_resp.status().as_u16();
    assert_ne!(
        status, 400,
        "proxy must pass signed-target validation, not fail URL parsing (400)"
    );
    assert_ne!(status, 404, "proxy path must be routed, not a route miss");
}

// ---------------------------------------------------------------------------
// Basic-auth parity tests
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_route_without_credentials_returns_401() {
    let router = test_router();
    let req = request_builder()
        .method("POST")
        .uri("/_ts/admin/keys/rotate")
        .header("content-type", "application/json")
        .body(edgezero_core::body::Body::from("{}"))
        .expect("should build request");
    let resp = route(router, req).await;
    assert_eq!(
        resp.status().as_u16(),
        401,
        "admin route must return 401 without credentials"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_route_without_credentials_includes_www_authenticate_header() {
    let router = test_router();
    let req = request_builder()
        .method("POST")
        .uri("/_ts/admin/keys/rotate")
        .header("content-type", "application/json")
        .body(edgezero_core::body::Body::from("{}"))
        .expect("should build request");
    let resp = route(router, req).await;
    assert_eq!(
        resp.status().as_u16(),
        401,
        "should be 401 before checking header"
    );
    assert!(
        resp.headers().contains_key("www-authenticate"),
        "401 response must include WWW-Authenticate header"
    );
    let www_auth = resp
        .headers()
        .get("www-authenticate")
        .expect("should have www-authenticate header")
        .to_str()
        .expect("should be valid UTF-8");
    assert!(
        www_auth.starts_with("Basic realm="),
        "WWW-Authenticate must be Basic scheme, got: {www_auth}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_route_with_wrong_credentials_returns_401() {
    use base64::Engine as _;
    let creds = base64::engine::general_purpose::STANDARD.encode("admin:wrong-password");
    let router = test_router();
    let req = request_builder()
        .method("POST")
        .uri("/_ts/admin/keys/rotate")
        .header("content-type", "application/json")
        .header("authorization", format!("Basic {creds}"))
        .body(edgezero_core::body::Body::from("{}"))
        .expect("should build request");
    let resp = route(router, req).await;
    assert_eq!(
        resp.status().as_u16(),
        401,
        "admin route must reject wrong credentials with 401"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovery_endpoint_does_not_require_auth() {
    let router = test_router();
    let req = request_builder()
        .method("GET")
        .uri("/.well-known/trusted-server.json")
        .body(edgezero_core::body::Body::empty())
        .expect("should build request");
    let resp = route(router, req).await;
    assert_ne!(
        resp.status().as_u16(),
        401,
        "/.well-known/trusted-server.json must not require auth"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auction_endpoint_does_not_require_auth() {
    let router = test_router();
    let req = request_builder()
        .method("POST")
        .uri("/auction")
        .header("content-type", "application/json")
        .body(edgezero_core::body::Body::from(r#"{"adUnits":[]}"#))
        .expect("should build request");
    let resp = route(router, req).await;
    assert_ne!(
        resp.status().as_u16(),
        401,
        "/auction must not apply admin basic-auth gate"
    );
}

// ---------------------------------------------------------------------------
// Admin key route full path coverage
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_rotate_key_auth_fail_returns_401() {
    let router = test_router();
    let req = request_builder()
        .method("POST")
        .uri("/_ts/admin/keys/rotate")
        .header("content-type", "application/json")
        .body(edgezero_core::body::Body::from(r#"{"keyId":"test-key"}"#))
        .expect("should build request");
    let resp = route(router, req).await;
    assert_eq!(
        resp.status().as_u16(),
        401,
        "admin/keys/rotate without credentials must return 401"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_deactivate_key_auth_fail_returns_401() {
    let router = test_router();
    let req = request_builder()
        .method("POST")
        .uri("/_ts/admin/keys/deactivate")
        .header("content-type", "application/json")
        .body(edgezero_core::body::Body::from(r#"{"keyId":"test-key"}"#))
        .expect("should build request");
    let resp = route(router, req).await;
    assert_eq!(
        resp.status().as_u16(),
        401,
        "admin/keys/deactivate without credentials must return 401"
    );
}

/// Regression test: a Next.js navigation with a pending auction must buffer to
/// the structural body close. The Flight payload carries a literal `</body>`, so
/// a parser-blind seam would inject bids early and split the RSC data.
///
/// This covers the buffered path only. This adapter routes navigations through
/// `buffer_publisher_response_async`, which resolves the body close without the
/// deferred inline seam marker, so the streaming seam token is exercised by the
/// Fastly adapter alone and not by this test.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nextjs_auction_output_holds_until_the_structural_body_close() {
    use trusted_server_core::test_support::nextjs_auction;

    let client = nextjs_auction::NextJsAuctionOrigin::default();
    let router = TrustedServerApp::routes_with_settings_and_services(
        nextjs_auction::settings(),
        nextjs_auction::services(&client),
    )
    .expect("should build router with fixture services");

    let request = edgezero_core::http::request_builder()
        .method("GET")
        .uri("https://test-publisher.example.com/article")
        .header("host", "test-publisher.example.com")
        .header("accept", "text/html")
        .body(edgezero_core::body::Body::empty())
        .expect("should build publisher navigation");
    let response = router
        .oneshot(request)
        .await
        .expect("should serve publisher navigation");
    assert_eq!(response.status(), 200, "should serve fixture HTML");
    let body = response
        .into_body()
        .into_bytes()
        .expect("should buffer adapter output");
    let html = String::from_utf8(body.to_vec()).expect("should emit UTF-8 HTML");

    assert_eq!(
        client.auction_requests(),
        1,
        "should dispatch exactly one auction"
    );
    let bids = html
        .find("var b=JSON.parse(")
        .unwrap_or_else(|| panic!("should inject auction bids: {html}"));
    let close = html
        .rfind("</body>")
        .unwrap_or_else(|| panic!("should retain structural close: {html}"));
    assert!(
        bids < close && html[bids..].ends_with("</script></body></html>"),
        "should inject bids immediately before the structural body close: {html}"
    );
    // The fixture splits the URL across two scripts, so the rewritten payload
    // never appears contiguously. Assert on the recomputed `T` length instead:
    // it shrinks only when the origin URL was actually replaced.
    assert!(
        html.contains(&nextjs_auction::expected_rewritten_flight_header()),
        "should recompute the Flight T length after rewriting the URL: {html}"
    );
    assert!(
        !html.contains(nextjs_auction::ORIGIN_HOST),
        "should leave no origin host in the rewritten payload: {html}"
    );
    assert!(
        !html.contains("__ts_rsc_") && !html.contains("<!--ts-inline-body-close-"),
        "should not leak generated placeholders: {html}"
    );
}

// ---------------------------------------------------------------------------
// Publisher origin through EdgeZero's client
// ---------------------------------------------------------------------------

/// Origin of [`test_settings`].
const ORIGIN: &str = "https://origin.test-publisher.example.com";

/// Spin's origin input cap with the default 16 MiB `max_buffered_body_bytes`.
const SPIN_INPUT_CAP: usize = 8 * 1024 * 1024;

/// Sends `req` through `router` with `origin` as the request's outbound client.
async fn route_to_origin(
    router: RouterService,
    mut req: Request,
    origin: &ScriptedHttpClient,
) -> Response {
    insert_outbound_client(&mut req, HttpClient::with_client(origin.clone()));
    router.oneshot(req).await.expect("should route request")
}

/// A publisher GET for `path` on the test publisher host.
fn publisher_get(path: &str) -> Request {
    request_builder()
        .method(Method::GET)
        .uri(format!("https://test-publisher.example.com{path}"))
        .header(header::HOST, "test-publisher.example.com")
        .body(Body::empty())
        .expect("should build publisher request")
}

/// Sends a publisher GET for `path` that accepts gzip through `router`, with
/// `origin` as its outbound client.
async fn fetch_publisher(router: RouterService, origin: &ScriptedHttpClient, path: &str) -> Served {
    let mut request = publisher_get(path);
    request
        .headers_mut()
        .insert(header::ACCEPT_ENCODING, HeaderValue::from_static("gzip"));
    Served::from_router_response(route_to_origin(router, request, origin).await)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn publisher_input_cap_matrix_spin() {
    let origin = ScriptedHttpClient::new(&TestClock::new());

    publisher_input_cap::assert_input_cap_matrix(
        &origin,
        SPIN_INPUT_CAP,
        ResponseDecoding::Original,
        |path| fetch_publisher(test_router(), &origin, path),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn processed_output_keeps_its_own_bound_spin() {
    let mut settings = test_settings();
    settings.publisher.max_buffered_body_bytes = publisher_input_cap::OUTPUT_BOUND_BYTES;
    let origin = ScriptedHttpClient::new(&TestClock::new());

    publisher_input_cap::assert_output_bound(&origin, |path| {
        fetch_publisher(
            TrustedServerApp::routes_with_settings(settings.clone())
                .expect("should build router from output-bound settings"),
            &origin,
            path,
        )
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spin_ignores_host_override_with_warning() {
    let mut settings = test_settings();
    settings.publisher.origin_host_header_override =
        Some("www.test-publisher.example.com".to_owned());
    let capture = LogCapture::start();
    let router = TrustedServerApp::routes_with_settings(settings)
        .expect("should keep serving a config that sets the override");
    assert!(
        capture.take_warnings().iter().any(|warning| {
            warning.message.contains("origin_host_header_override")
                && warning.message.contains("ignored on Spin")
        }),
        "should warn at settings load that Spin ignores the override"
    );
    let origin = ScriptedHttpClient::new(&TestClock::new());
    origin.respond_to(
        Method::GET,
        &format!("{ORIGIN}/page"),
        ScriptedReply::status(StatusCode::OK).header("content-type", "application/octet-stream"),
    );

    let response = route_to_origin(router, publisher_get("/page"), &origin).await;

    assert_eq!(
        response.status(),
        StatusCode::OK,
        "should serve from the origin"
    );
    let requests = origin.requests();
    assert_eq!(requests.len(), 1, "should send one origin request");
    assert_eq!(
        (
            requests[0].host_authority.as_str(),
            requests[0].has_host_authority_override
        ),
        ("origin.test-publisher.example.com", false),
        "should send the URI authority with no override"
    );
}

/// A partner API request carrying a Bearer token and a mapping body.
fn partner_api_request(method: Method, path: &str) -> Request {
    request_builder()
        .method(method)
        .uri(format!("https://test-publisher.example.com{path}"))
        .header("host", "test-publisher.example.com")
        .header("authorization", "Bearer fictional-partner-token-0123456789")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"mappings":[]}"#))
        .expect("should build partner API request")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scripted_origin_receives_publisher_fallback_requests() {
    let origin = ScriptedHttpClient::new(&TestClock::new());
    origin.respond_to(
        Method::GET,
        &format!("{ORIGIN}/article"),
        ScriptedReply::status(StatusCode::OK)
            .header("content-type", "text/plain")
            .body("served by origin"),
    );

    let response = route_to_origin(test_router(), publisher_get("/article"), &origin).await;

    assert_eq!(
        response.status(),
        StatusCode::OK,
        "should proxy the publisher page to the origin"
    );
    assert_eq!(
        origin
            .requests()
            .iter()
            .map(RecordedRequest::method_and_path)
            .collect::<Vec<_>>(),
        vec!["GET /article".to_owned()],
        "should record the proxied publisher request"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn identify_and_batch_sync_answer_501_locally_without_record_store() {
    let origin = ScriptedHttpClient::forbidding();

    let identify = route_to_origin(
        test_router(),
        partner_api_request(Method::GET, "/_ts/api/v1/identify"),
        &origin,
    )
    .await;
    let preflight = route_to_origin(
        test_router(),
        partner_api_request(Method::OPTIONS, "/_ts/api/v1/identify"),
        &origin,
    )
    .await;
    let batch_sync = route_to_origin(
        test_router(),
        partner_api_request(Method::POST, "/_ts/api/v1/batch-sync"),
        &origin,
    )
    .await;

    assert_eq!(
        identify.status(),
        StatusCode::NOT_IMPLEMENTED,
        "identify should answer 501 locally"
    );
    assert_eq!(
        preflight.status(),
        StatusCode::OK,
        "identify preflight should answer locally"
    );
    assert_eq!(
        batch_sync.status(),
        StatusCode::NOT_IMPLEMENTED,
        "batch sync should answer 501 locally"
    );
    origin.assert_no_requests();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn identify_and_batch_sync_answer_other_methods_405_locally() {
    let origin = ScriptedHttpClient::forbidding();
    let cases = [
        (Method::HEAD, "/_ts/api/v1/identify"),
        (Method::POST, "/_ts/api/v1/identify"),
        (Method::PUT, "/_ts/api/v1/identify"),
        (Method::PATCH, "/_ts/api/v1/identify"),
        (Method::DELETE, "/_ts/api/v1/identify"),
        (Method::GET, "/_ts/api/v1/batch-sync"),
        (Method::HEAD, "/_ts/api/v1/batch-sync"),
        (Method::OPTIONS, "/_ts/api/v1/batch-sync"),
        (Method::PUT, "/_ts/api/v1/batch-sync"),
        (Method::PATCH, "/_ts/api/v1/batch-sync"),
        (Method::DELETE, "/_ts/api/v1/batch-sync"),
    ];

    let mut statuses = Vec::new();
    for (method, path) in cases.clone() {
        let response =
            route_to_origin(test_router(), partner_api_request(method, path), &origin).await;
        statuses.push(response.status());
    }

    assert_eq!(
        statuses,
        vec![StatusCode::METHOD_NOT_ALLOWED; cases.len()],
        "should answer every other method on the partner API paths with 405: {cases:?}"
    );
    origin.assert_no_requests();
}

#[test]
fn named_sign_route_buffers_guarded_streamed_json_under_its_existing_cap() {
    let settings = trusted_server_core::test_support::named_route_inputs::sign_settings();
    let router = TrustedServerApp::routes_with_settings(settings)
        .expect("should build streamed-input routes");
    futures::executor::block_on(
        trusted_server_core::test_support::named_route_inputs::assert_sign_inputs(&router),
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sliding_ec_configuration_preserves_unsupported_platform_responses() {
    let mut baseline = Vec::new();
    for configuration in [None, Some(false), Some(true)] {
        let mut configured =
            serde_json::to_value(test_settings()).expect("should serialize route settings");
        if let Some(sliding) = configuration {
            configured["ec"]["sliding_refresh"] = serde_json::json!(sliding);
            configured["ec"]["max_age_days"] = serde_json::json!(30);
        }
        let settings: Settings =
            serde_json::from_value(configured).expect("should configure EC sliding refresh");
        let cases = [
            (Method::GET, "/article", StatusCode::OK),
            (Method::HEAD, "/article", StatusCode::OK),
            (Method::GET, "/asset.css", StatusCode::OK),
            (Method::GET, "/_ts/api/v1/ec", StatusCode::NOT_IMPLEMENTED),
            (Method::POST, "/_ts/api/v1/ec", StatusCode::NOT_IMPLEMENTED),
            (
                Method::GET,
                "/_ts/api/v1/identify",
                StatusCode::NOT_IMPLEMENTED,
            ),
            (
                Method::POST,
                "/_ts/api/v1/batch-sync",
                StatusCode::NOT_IMPLEMENTED,
            ),
            (
                Method::POST,
                "/_ts/api/v1/identify",
                StatusCode::METHOD_NOT_ALLOWED,
            ),
        ];
        for (index, (method, path, status)) in cases.into_iter().enumerate() {
            let origin = ScriptedHttpClient::new(&TestClock::new());
            if !path.starts_with("/_ts/") {
                origin.respond_to(
                    method.clone(),
                    &format!("{ORIGIN}{path}"),
                    ScriptedReply::status(StatusCode::OK)
                        .header(
                            "content-type",
                            if path.ends_with(".css") {
                                "text/css"
                            } else {
                                "text/html"
                            },
                        )
                        .header("cache-control", "public, max-age=60")
                        .body("<html><head></head><body>Example article</body></html>"),
                );
            }
            let request = request_builder()
                .method(method)
                .uri(format!("https://test-publisher.example.com{path}"))
                .header(header::HOST, "test-publisher.example.com")
                .header("sec-fetch-dest", "document")
                .header("sec-fetch-mode", "navigate")
                .header(header::USER_AGENT, "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/146.0.0.0 Safari/537.36")
                .header(header::ACCEPT, "text/html")
                .header(
                    header::COOKIE,
                    format!("us_privacy=1YNN; ts-ec={}.test01", "a".repeat(64)),
                )
                .body(Body::empty())
                .expect("should build returning reader request");
            let router = TrustedServerApp::routes_with_settings(settings.clone())
                .expect("should build configured platform router");
            let response = route_to_origin(router, request, &origin).await;
            assert_eq!(
                response.status(),
                status,
                "should preserve routed status for {path}"
            );
            assert!(
                !response.headers().contains_key(header::SET_COOKIE),
                "should not issue identity cookies on this platform for {path}"
            );
            let head = (response.status(), response.headers().clone());
            let body = response
                .into_body()
                .into_bytes()
                .expect("should collect routed response");
            if configuration.is_some() {
                assert_eq!(
                    (head, body),
                    baseline[index],
                    "should preserve complete HTTP response for {path}"
                );
            } else {
                baseline.push((head, body));
            }
            if path.starts_with("/_ts/") {
                origin.assert_no_requests();
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unrouted_trusted_server_path_answers_404_locally() {
    let origin = ScriptedHttpClient::new(&TestClock::new());
    origin.respond_to(
        Method::POST,
        &format!("{ORIGIN}/_ts/api/v1/unknown"),
        ScriptedReply::status(StatusCode::OK)
            .header("content-type", "text/plain")
            .body("served by origin"),
    );

    let response = route_to_origin(
        test_router(),
        partner_api_request(Method::POST, "/_ts/api/v1/unknown"),
        &origin,
    )
    .await;

    let (parts, body) = response.into_parts();
    assert_eq!(
        (
            parts.status,
            parts.headers.get(header::CONTENT_TYPE).cloned(),
            parts.headers.get(header::CACHE_CONTROL).cloned(),
            body.into_bytes().as_deref(),
        ),
        (
            StatusCode::NOT_FOUND,
            Some(HeaderValue::from_static("application/json")),
            Some(HeaderValue::from_static("no-store, private")),
            Some(br#"{"error":"not found"}"#.as_slice()),
        ),
        "should answer the unrouted /_ts/ path with a local JSON 404"
    );
    origin.assert_no_requests();
}

/// Public origin of the test publisher, as Spin's runtime URL carries it.
const PUBLISHER_ORIGIN: &str = "https://test-publisher.example.com";

/// A `/_ts/consent` request with `method`, sent by a page on `page_origin`.
///
/// Like a Spin request, it has a path-only URI and the runtime's
/// `spin-full-url`, which the adapter turns into the trusted request origin
/// the same-origin check compares `page_origin` with.
fn consent_update_request(method: Method, page_origin: &str) -> Request {
    request_builder()
        .method(method)
        .uri("/_ts/consent")
        .header("spin-full-url", format!("{PUBLISHER_ORIGIN}/_ts/consent"))
        .header(header::ORIGIN, page_origin)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"gppString":null,"applicableSections":[]}"#))
        .expect("should build consent update request")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn consent_update_answers_locally_without_record_store() {
    let origin = ScriptedHttpClient::forbidding();

    let same_origin = route_to_origin(
        test_router(),
        consent_update_request(Method::POST, PUBLISHER_ORIGIN),
        &origin,
    )
    .await;
    let cross_origin = route_to_origin(
        test_router(),
        consent_update_request(Method::POST, "https://foreign.example.com"),
        &origin,
    )
    .await;

    assert_eq!(
        same_origin.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "should not acknowledge a consent snapshot it cannot persist"
    );
    assert!(
        same_origin.headers().get(header::SET_COOKIE).is_none(),
        "should not set cookies for an unpersisted consent snapshot"
    );
    assert_eq!(
        cross_origin.status(),
        StatusCode::FORBIDDEN,
        "should reject a consent snapshot from another origin"
    );
    for method in [
        Method::GET,
        Method::HEAD,
        Method::OPTIONS,
        Method::PUT,
        Method::PATCH,
        Method::DELETE,
    ] {
        let response = route_to_origin(
            test_router(),
            consent_update_request(method.clone(), PUBLISHER_ORIGIN),
            &origin,
        )
        .await;
        assert_eq!(
            (response.status(), response.headers().get(header::ALLOW)),
            (
                StatusCode::METHOD_NOT_ALLOWED,
                Some(&HeaderValue::from_static("POST"))
            ),
            "should answer {method} with a local 405 that allows only POST"
        );
    }
    origin.assert_no_requests();
}
