//! Integration tests for the Axum dev server.
//!
//! Uses `EdgeZeroAxumService` directly (no live TCP server) so tests remain fast
//! and self-contained. Each test builds the full `TrustedServerApp` router and
//! drives it through the Tower `Service` interface.

use axum::body::Body as AxumBody;
use axum::http::Request;
use edgezero_adapter_axum::service::EdgeZeroAxumService;
use std::sync::Arc;
use tower::{Service as _, ServiceExt as _};
use trusted_server_adapter_axum::app::TrustedServerApp;
use trusted_server_core::http_util::ENDPOINT_TURNED_OFF_BODY;
use trusted_server_core::test_support::nextjs_auction;

const LEGACY_ADMIN_DENY_METHODS: &[&str] =
    &["GET", "POST", "HEAD", "OPTIONS", "PUT", "PATCH", "DELETE"];

/// Build the full application router from explicit test settings.
///
/// The settings baked into the binary contain placeholder secrets that
/// `get_settings()` rejects by design, which would turn every route into a
/// startup error page (and its route table into the fallback-only set).
fn test_settings() -> trusted_server_core::settings::Settings {
    trusted_server_core::settings::Settings::from_toml(
        r#"
            [[handlers]]
            path = "^/_ts/admin"
            username = "admin"
            password = "admin-pass"

            [publisher]
            domain = "test-publisher.example.com"
            cookie_domain = ".test-publisher.example.com"
            origin_url = "https://origin.test-publisher.example.com"
            proxy_secret = "integration-test-proxy-secret"

            [ec]
            passphrase = "test-secret-key-32-bytes-minimum"

            [auction]
            enabled = true
        "#,
    )
    .expect("should parse route test settings")
}

fn test_router() -> edgezero_core::router::RouterService {
    TrustedServerApp::routes_with_settings(test_settings())
        .expect("should build router from test settings")
}

fn make_service() -> EdgeZeroAxumService {
    EdgeZeroAxumService::new(test_router())
}

fn registered_routes() -> Vec<(String, String)> {
    test_router()
        .routes()
        .into_iter()
        .map(|r| (r.method().to_string(), r.path().to_string()))
        .collect()
}

fn assert_route_registered(method: &str, path: &str) {
    let routes = registered_routes();
    assert!(
        routes.iter().any(|(m, p)| m == method && p == path),
        "{method} {path} must be explicitly registered; registered routes: {routes:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn aps_profile_serves_renderer_through_adapter_fallback() {
    let mut settings = test_settings();
    settings.auction.providers.insert(
        "aps-main".parse().expect("should parse APS provider ID"),
        trusted_server_core::auction::ProviderConfig {
            protocol: "openrtb-2.6".to_string(),
            profile: "aps".to_string(),
            endpoint: "https://aps.example/e/pb/bid".to_string(),
            timeout_ms: None,
            routing: trusted_server_core::auction::RoutingMode::AllEligible,
            notifications: trusted_server_core::auction::NotificationConfig::default(),
            profile_config: "{\"account_id\":\"example-account\"}"
                .parse()
                .expect("should parse APS profile config"),
        },
    );
    let router = TrustedServerApp::routes_with_settings(settings)
        .expect("should build router with APS profile");
    let mut service = EdgeZeroAxumService::new(router);
    let request = Request::builder()
        .method("GET")
        .uri("/integrations/aps/renderer")
        .body(AxumBody::empty())
        .expect("should build APS renderer request");

    let response = service
        .ready()
        .await
        .expect("should be ready")
        .call(request)
        .await
        .expect("should serve APS renderer");
    assert_eq!(response.status().as_u16(), 200);
}

/// Verify that every expected explicit route is registered in the route table.
///
/// Uses [`RouterService::routes()`] for introspection rather than checking
/// response status codes — wildcards (`/{*rest}`) can return non-404 even when
/// an explicit registration is missing, making status-based checks false positives.
#[test]
fn all_explicit_routes_are_registered() {
    let expected: &[(&str, &str)] = &[
        ("GET", "/.well-known/trusted-server.json"),
        ("POST", "/verify-signature"),
        ("POST", "/_ts/admin/keys/rotate"),
        ("POST", "/_ts/admin/keys/deactivate"),
        ("GET", "/_ts/admin/ec"),
        ("GET", "/_ts/admin/ec/{id}"),
        ("GET", "/_ts/admin/eids"),
        ("POST", "/admin/keys/rotate"),
        ("POST", "/admin/keys/deactivate"),
        ("POST", "/auction"),
        // SPA re-auction endpoint, plus its deprecated `/__ts/` alias. Both
        // paths are spelled out as literals rather than referencing
        // `PAGE_BIDS_PATH` / `PAGE_BIDS_LEGACY_PATH` so this test pins the
        // actual URL the tsjs client fetches — asserting a const against itself
        // would still pass if the const's value changed out from under the
        // client.
        ("GET", "/_ts/page-bids"),
        ("OPTIONS", "/_ts/page-bids"),
        ("GET", "/__ts/page-bids"),
        ("OPTIONS", "/__ts/page-bids"),
        ("GET", "/first-party/proxy"),
        ("GET", "/first-party/click"),
        ("GET", "/first-party/sign"),
        ("POST", "/first-party/sign"),
        ("GET", "/first-party/proxy-rebuild"),
        ("POST", "/first-party/proxy-rebuild"),
    ];

    for (method, path) in expected {
        assert_route_registered(method, path);
    }
}

/// Verify the legacy non-`/_ts` admin aliases ARE registered — to the local
/// deny handler — matching the Fastly and Cloudflare adapters.
///
/// The production basic-auth handler regex (`^/_ts/admin`) does not match
/// `/admin/keys/*`, so these aliases are not auth-gated. Leaving them unrouted
/// would let them fall through to the publisher fallback, which forwards the
/// request (including `Authorization` and key body) to the origin, leaking admin
/// credentials. Registering them to a local 404 deny fails closed instead. This
/// guard pins the cross-adapter agreement so the divergence cannot silently
/// reappear.
#[test]
fn legacy_admin_aliases_are_registered_to_local_deny() {
    let routes = registered_routes();
    for path in ["/admin/keys/rotate", "/admin/keys/deactivate"] {
        for method in LEGACY_ADMIN_DENY_METHODS {
            assert!(
                routes.iter().any(|(m, p)| m == method && p == path),
                "legacy {method} {path} must be registered (to the local deny) so it never reaches the publisher fallback; registered routes: {routes:?}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Route smoke tests — verify routing (not business logic correctness)
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovery_endpoint_is_routed() {
    // Verifies the route exists — 5xx from missing signing keys is acceptable;
    // 404 is not (that would mean the route was not registered).
    let mut svc = make_service();

    let req = Request::builder()
        .method("GET")
        .uri("/.well-known/trusted-server.json")
        .body(AxumBody::empty())
        .expect("should build request");

    let resp = svc
        .ready()
        .await
        .expect("should be ready")
        .call(req)
        .await
        .expect("should respond");

    assert_ne!(
        resp.status().as_u16(),
        404,
        "discovery endpoint must be routed"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verify_signature_endpoint_is_routed() {
    let mut svc = make_service();

    let req = Request::builder()
        .method("POST")
        .uri("/verify-signature")
        .header("content-type", "application/json")
        .body(AxumBody::from("{}"))
        .expect("should build request");

    let resp = svc
        .ready()
        .await
        .expect("should be ready")
        .call(req)
        .await
        .expect("should respond");

    assert_ne!(
        resp.status().as_u16(),
        404,
        "verify-signature must be routed"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tsjs_route_prefix_is_handled_not_5xx() {
    let mut svc = make_service();

    // /static/tsjs= is a GET /{*rest} catch-all path. The handler returns 404
    // for an unknown hash, which is correct application behaviour (not a routing 404).
    // This test verifies the handler is reached (no 5xx/panic) and that routing works.
    let req = Request::builder()
        .method("GET")
        .uri("/static/tsjs=0000000000000000")
        .body(AxumBody::empty())
        .expect("should build request");

    let resp = svc
        .ready()
        .await
        .expect("should be ready")
        .call(req)
        .await
        .expect("should respond");
    let status = resp.status().as_u16();

    assert!(
        status < 500,
        "tsjs catch-all handler must not return 5xx: got {status}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tsjs_route_matching_hash_uses_s_maxage_fallback() {
    let mut svc = make_service();
    let src = trusted_server_core::tsjs::tsjs_script_src(&["creative"]);
    let req = Request::builder()
        .method("GET")
        .uri(src)
        .body(AxumBody::empty())
        .expect("should build request");

    let resp = svc
        .ready()
        .await
        .expect("should be ready")
        .call(req)
        .await
        .expect("should respond");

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
        "Axum adapter should render the portable s-maxage fallback"
    );
    assert!(
        resp.headers().get("surrogate-control").is_none(),
        "s-maxage fallback must not emit Fastly Surrogate-Control"
    );
}

// ---------------------------------------------------------------------------
// Middleware tests
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn finalize_middleware_sets_geo_unavailable_header() {
    let mut svc = make_service();

    let req = Request::builder()
        .method("POST")
        .uri("/verify-signature")
        .header("content-type", "application/json")
        .body(AxumBody::from("{}"))
        .expect("should build request");

    let resp = svc
        .ready()
        .await
        .expect("should be ready")
        .call(req)
        .await
        .expect("should respond");

    assert_eq!(
        resp.headers()
            .get("x-geo-info-available")
            .and_then(|v| v.to_str().ok()),
        Some("false"),
        "finalize middleware should set X-Geo-Info-Available: false on every response"
    );
}

// ---------------------------------------------------------------------------
// Basic-auth parity tests
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_route_without_credentials_returns_401() {
    let mut svc = make_service();
    let req = Request::builder()
        .method("POST")
        .uri("/_ts/admin/keys/rotate")
        .header("content-type", "application/json")
        .body(AxumBody::from("{}"))
        .expect("should build request");
    let resp = svc
        .ready()
        .await
        .expect("should be ready")
        .call(req)
        .await
        .expect("should respond");
    assert_eq!(
        resp.status().as_u16(),
        401,
        "admin route must return 401 without credentials"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authenticated_admin_ec_routes_return_501() {
    // The EC identity graph is Fastly KV backed, so the Axum dev server
    // answers the admin EC lookup routes locally with 501 instead of letting
    // them fall through to the publisher fallback.
    let sample_ec_id = format!("{}.abc123", "a".repeat(64));
    for path in [
        "/_ts/admin/ec".to_owned(),
        format!("/_ts/admin/ec/{sample_ec_id}"),
    ] {
        let mut svc = make_service();
        let req = Request::builder()
            .method("GET")
            .uri(&path)
            .header("authorization", "Basic YWRtaW46YWRtaW4tcGFzcw==")
            .body(AxumBody::empty())
            .expect("should build request");
        let resp = svc
            .ready()
            .await
            .expect("should be ready")
            .call(req)
            .await
            .expect("should respond");
        assert_eq!(
            resp.status().as_u16(),
            501,
            "{path} should report that Axum EC lookup is unsupported"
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
    let mut svc = make_service();
    let req = Request::builder()
        .method("GET")
        .uri("/_ts/admin/ec")
        .body(AxumBody::empty())
        .expect("should build unauthenticated admin EC request");
    let resp = svc
        .ready()
        .await
        .expect("should be ready")
        .call(req)
        .await
        .expect("should respond");

    assert_eq!(resp.status().as_u16(), 401);
    assert!(
        resp.headers().contains_key("www-authenticate"),
        "admin EC 401 should include the Basic authentication challenge"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authenticated_admin_eids_route_returns_200() {
    // The EIDs echo is pure request inspection (no KV), so the dev server
    // serves the real handler.
    let mut svc = make_service();
    let req = Request::builder()
        .method("GET")
        .uri("/_ts/admin/eids")
        .header("authorization", "Basic YWRtaW46YWRtaW4tcGFzcw==")
        .body(AxumBody::empty())
        .expect("should build request");
    let resp = svc
        .ready()
        .await
        .expect("should be ready")
        .call(req)
        .await
        .expect("should respond");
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
            let request = Request::builder()
                .method(method)
                .uri(&path)
                .header("authorization", "Basic YWRtaW46YWRtaW4tcGFzcw==")
                .body(AxumBody::from("sensitive-admin-body"))
                .expect("should build authenticated admin request");
            let response = make_service()
                .ready()
                .await
                .expect("should be ready")
                .call(request)
                .await
                .expect("should respond");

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
            let request = Request::builder()
                .method(method)
                .uri(&path)
                .header("authorization", "Basic YWRtaW46YWRtaW4tcGFzcw==")
                .body(AxumBody::from("sensitive-admin-body"))
                .expect("should build malformed admin request");
            let response = make_service()
                .ready()
                .await
                .expect("should be ready")
                .call(request)
                .await
                .expect("should respond");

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
async fn legacy_admin_aliases_denied_locally_not_proxied_to_publisher() {
    // Regression for the credential-leak finding: the production basic-auth regex
    // `^/_ts/admin` does not match `/admin/keys/*`, so those aliases are not
    // auth-gated. Any publisher-fallback method carrying an `Authorization`
    // header must be denied locally with 404, never proxied to the publisher
    // origin (which would leak the admin credentials and key body). A
    // publisher-fallback proxy without a backend would surface as a 5xx, so 404
    // proves the local deny ran.
    for path in ["/admin/keys/rotate", "/admin/keys/deactivate"] {
        for method in LEGACY_ADMIN_DENY_METHODS {
            let mut svc = make_service();
            let req = Request::builder()
                .method(*method)
                .uri(path)
                .header("authorization", "Basic YWRtaW46YWRtaW4tcGFzcw==")
                .header("content-type", "application/json")
                .body(AxumBody::from("{\"key_id\":\"leak-me\"}"))
                .expect("should build authorized legacy-alias request");
            let resp = svc
                .ready()
                .await
                .expect("should be ready")
                .call(req)
                .await
                .expect("should respond");
            assert_eq!(
                resp.status().as_u16(),
                404,
                "legacy {method} {path} with Authorization must be denied locally (404), not proxied to publisher"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_route_without_credentials_includes_www_authenticate_header() {
    let mut svc = make_service();
    let req = Request::builder()
        .method("POST")
        .uri("/_ts/admin/keys/rotate")
        .header("content-type", "application/json")
        .body(AxumBody::from("{}"))
        .expect("should build request");
    let resp = svc
        .ready()
        .await
        .expect("should be ready")
        .call(req)
        .await
        .expect("should respond");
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
    let mut svc = make_service();
    let req = Request::builder()
        .method("POST")
        .uri("/_ts/admin/keys/rotate")
        .header("content-type", "application/json")
        .header("authorization", format!("Basic {creds}"))
        .body(AxumBody::from("{}"))
        .expect("should build request");
    let resp = svc
        .ready()
        .await
        .expect("should be ready")
        .call(req)
        .await
        .expect("should respond");
    assert_eq!(
        resp.status().as_u16(),
        401,
        "admin route must reject wrong credentials with 401"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovery_endpoint_does_not_require_auth() {
    let mut svc = make_service();
    let req = Request::builder()
        .method("GET")
        .uri("/.well-known/trusted-server.json")
        .body(AxumBody::empty())
        .expect("should build request");
    let resp = svc
        .ready()
        .await
        .expect("should be ready")
        .call(req)
        .await
        .expect("should respond");
    assert_ne!(
        resp.status().as_u16(),
        401,
        "/.well-known/trusted-server.json must not require auth"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auction_endpoint_does_not_require_auth() {
    let mut svc = make_service();
    let req = Request::builder()
        .method("POST")
        .uri("/auction")
        .header("content-type", "application/json")
        .body(AxumBody::from(r#"{"adUnits":[]}"#))
        .expect("should build request");
    let resp = svc
        .ready()
        .await
        .expect("should be ready")
        .call(req)
        .await
        .expect("should respond");
    assert_ne!(
        resp.status().as_u16(),
        401,
        "/auction must not apply admin basic-auth gate"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_route_returns_non_404_non_5xx() {
    let mut svc = make_service();

    let req = Request::builder()
        .method("POST")
        .uri("/_ts/admin/keys/rotate")
        .header("content-type", "application/json")
        .body(AxumBody::from("{}"))
        .expect("should build request");

    let resp = svc
        .ready()
        .await
        .expect("should be ready")
        .call(req)
        .await
        .expect("should respond");
    let status = resp.status().as_u16();

    assert_ne!(status, 404, "admin route must be routed");
    // The auth gate short-circuits with 401 before the handler; only an
    // unhandled 500 indicates a panic or missing handler.
    assert_ne!(status, 500, "admin route must not panic: got {status}");
}

// ---------------------------------------------------------------------------
// Admin key route full path coverage
// ---------------------------------------------------------------------------

// Exercises the auth-fail path with a realistic key body (complements the
// generic `admin_route_without_credentials_returns_401` above).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_rotate_key_auth_fail_returns_401() {
    let mut svc = make_service();
    let req = Request::builder()
        .method("POST")
        .uri("/_ts/admin/keys/rotate")
        .header("content-type", "application/json")
        .body(AxumBody::from(r#"{"keyId":"test-key"}"#))
        .expect("should build request");
    let resp = svc
        .ready()
        .await
        .expect("should be ready")
        .call(req)
        .await
        .expect("should respond");
    assert_eq!(
        resp.status().as_u16(),
        401,
        "admin/keys/rotate without credentials must return 401"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_deactivate_key_auth_fail_returns_401() {
    let mut svc = make_service();
    let req = Request::builder()
        .method("POST")
        .uri("/_ts/admin/keys/deactivate")
        .header("content-type", "application/json")
        .body(AxumBody::from(r#"{"keyId":"test-key"}"#))
        .expect("should build request");
    let resp = svc
        .ready()
        .await
        .expect("should be ready")
        .call(req)
        .await
        .expect("should respond");
    assert_eq!(
        resp.status().as_u16(),
        401,
        "admin/keys/deactivate without credentials must return 401"
    );
}

// ---------------------------------------------------------------------------
// First-party route smoke tests
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_party_proxy_is_routed() {
    let mut svc = make_service();
    let req = Request::builder()
        .method("GET")
        .uri("/first-party/proxy")
        .body(AxumBody::empty())
        .expect("should build request");
    let resp = svc
        .ready()
        .await
        .expect("should be ready")
        .call(req)
        .await
        .expect("should respond");
    assert_ne!(
        resp.status().as_u16(),
        404,
        "/first-party/proxy must be routed"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_party_click_is_routed() {
    let mut svc = make_service();
    let req = Request::builder()
        .method("GET")
        .uri("/first-party/click")
        .body(AxumBody::empty())
        .expect("should build request");
    let resp = svc
        .ready()
        .await
        .expect("should be ready")
        .call(req)
        .await
        .expect("should respond");
    assert_ne!(
        resp.status().as_u16(),
        404,
        "/first-party/click must be routed"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_party_sign_get_is_routed() {
    let mut svc = make_service();
    let req = Request::builder()
        .method("GET")
        .uri("/first-party/sign")
        .body(AxumBody::empty())
        .expect("should build request");
    let resp = svc
        .ready()
        .await
        .expect("should be ready")
        .call(req)
        .await
        .expect("should respond");
    assert_ne!(
        resp.status().as_u16(),
        404,
        "GET /first-party/sign must be routed"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_party_sign_post_is_routed() {
    let mut svc = make_service();
    let req = Request::builder()
        .method("POST")
        .uri("/first-party/sign")
        .header("content-type", "application/json")
        .body(AxumBody::from("{}"))
        .expect("should build request");
    let resp = svc
        .ready()
        .await
        .expect("should be ready")
        .call(req)
        .await
        .expect("should respond");
    assert_ne!(
        resp.status().as_u16(),
        404,
        "POST /first-party/sign must be routed"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_party_proxy_rebuild_is_routed() {
    let mut svc = make_service();
    let req = Request::builder()
        .method("POST")
        .uri("/first-party/proxy-rebuild")
        .header("content-type", "application/json")
        .body(AxumBody::from("{}"))
        .expect("should build request");
    let resp = svc
        .ready()
        .await
        .expect("should be ready")
        .call(req)
        .await
        .expect("should respond");
    assert_ne!(
        resp.status().as_u16(),
        404,
        "/first-party/proxy-rebuild must be routed"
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

/// Build the shared route test settings with the auction and creative
/// rewriting off.
fn turned_off_settings() -> trusted_server_core::settings::Settings {
    let mut settings = test_settings();
    settings.auction.enabled = false;
    settings.auction.rewrite_creatives = false;
    settings
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turned_off_endpoints_answer_404_locally() {
    let router = TrustedServerApp::routes_with_settings(turned_off_settings())
        .expect("should build router with the endpoints turned off");
    let mut svc = EdgeZeroAxumService::new(router);

    for (method, path) in TURNED_OFF_REQUESTS {
        let label = format!("{method} {path}");
        let req = Request::builder()
            .method(*method)
            .uri(*path)
            .body(AxumBody::empty())
            .expect("should build turned-off request");

        let resp = svc
            .ready()
            .await
            .expect("should be ready")
            .call(req)
            .await
            .expect("should respond");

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
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("should read the turned-off body");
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
        let mut svc = EdgeZeroAxumService::new(router);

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
            let req = Request::builder()
                .method(*method)
                .uri(*path)
                .body(AxumBody::empty())
                .expect("should build switch request");

            let resp = svc
                .ready()
                .await
                .expect("should be ready")
                .call(req)
                .await
                .expect("should respond");

            let status = resp.status().as_u16();
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .expect("should read the response body");
            let turned_off = status == 404 && body.as_ref() == ENDPOINT_TURNED_OFF_BODY.as_bytes();
            assert_eq!(
                turned_off, expected_off,
                "{label}: should follow only its own switch"
            );
        }
    }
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
    let client = Arc::new(nextjs_auction::NextJsAuctionOrigin::default());
    let router = TrustedServerApp::routes_with_settings_and_services(
        nextjs_auction::settings(),
        nextjs_auction::services(Arc::clone(&client)),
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nextjs_gtm_rejects_malformed_request_hosts() {
    // A hostile `Host` is rejected. Unauthenticated forwarded fields are
    // stripped before routing, so their hostile values never reach rewriting.
    for header in ["host", "x-forwarded-host", "forwarded"] {
        let origin = Arc::new(nextjs_auction::NextJsAuctionOrigin::with_html_response(
            &nextjs_auction::script_composition_html(),
            false,
            true,
        ));
        let router = TrustedServerApp::routes_with_settings_and_services(
            nextjs_auction::script_composition_settings(),
            nextjs_auction::services(origin),
        )
        .expect("should build script composition router");
        let mut service = EdgeZeroAxumService::new(router);
        let hostile_host = "example.com</script><script>alert(1)</script>";
        let value = if header == "forwarded" {
            format!("host=\"{hostile_host}\"")
        } else {
            hostile_host.to_owned()
        };
        let mut request = Request::builder()
            .uri("/script-composition")
            .header("host", nextjs_auction::PUBLISHER_HOST)
            .body(AxumBody::empty())
            .expect("should build hostile host request");
        request.headers_mut().insert(
            header,
            value.parse().expect("should encode hostile host header"),
        );
        let response = service
            .ready()
            .await
            .expect("should be ready")
            .call(request)
            .await
            .expect("should respond to hostile host request");
        let expected_status = if header == "host" { 400 } else { 200 };
        assert_eq!(
            response.status().as_u16(),
            expected_status,
            "should reject malformed Host and ignore unauthenticated {header}"
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("should consume hostile host response");
        assert!(
            !String::from_utf8_lossy(&body).contains(hostile_host),
            "should not emit hostile {header} bytes in the response"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nextjs_gtm_accepts_local_request_hosts_and_ports() {
    for host in [
        "localhost:3000",
        "example.com:8443",
        "[::1]:3000",
        "my_service:8080",
        "_service_.example.com:8443",
    ] {
        let origin = Arc::new(nextjs_auction::NextJsAuctionOrigin::with_html_response(
            &nextjs_auction::script_composition_html(),
            false,
            true,
        ));
        let router = TrustedServerApp::routes_with_settings_and_services(
            nextjs_auction::script_composition_settings(),
            nextjs_auction::services(origin),
        )
        .expect("should build script composition router");
        let mut service = EdgeZeroAxumService::new(router);
        let request = Request::builder()
            .uri("/script-composition")
            .header("host", host)
            .body(AxumBody::empty())
            .expect("should build local host request");
        let response = service
            .ready()
            .await
            .expect("should be ready")
            .call(request)
            .await
            .expect("should serve local host request");
        assert_eq!(
            response.status().as_u16(),
            200,
            "should accept host: {host}"
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("should consume local host response");
        let html = String::from_utf8(body.to_vec()).expect("should emit UTF-8 HTML");
        assert!(
            html.contains(&format!("http://{host}/app")),
            "should preserve host and port in rewritten Flight URL: {host}"
        );
        assert!(
            !html.contains("__ts_rsc_"),
            "should resolve every local host payload"
        );
        assert!(
            html.ends_with("</body></html>"),
            "should complete local response"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nextjs_gtm_html_response_is_complete() {
    for gzip in [false, true] {
        let origin = Arc::new(nextjs_auction::NextJsAuctionOrigin::with_html_response(
            &nextjs_auction::script_composition_html(),
            gzip,
            false,
        ));
        let router = TrustedServerApp::routes_with_settings_and_services(
            nextjs_auction::script_composition_settings(),
            nextjs_auction::services(origin),
        )
        .expect("should build mixed integration router");
        let mut service = EdgeZeroAxumService::new(router);
        let request = Request::builder()
            .method("GET")
            .uri("/article")
            .header("host", nextjs_auction::PUBLISHER_HOST)
            .header("accept", "text/html")
            .body(AxumBody::empty())
            .expect("should build navigation");
        let response = service
            .ready()
            .await
            .expect("should be ready")
            .call(request)
            .await
            .expect("should serve HTML");
        assert_eq!(
            response.status().as_u16(),
            200,
            "should return a successful composed publisher response"
        );
        assert_eq!(
            response
                .headers()
                .get("content-encoding")
                .map(|value| value.to_str().expect("should have ASCII coding")),
            gzip.then_some("gzip"),
            "should retain the requested response compression"
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("should consume entire adapter body");
        nextjs_auction::assert_script_composition_response(&body, gzip);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn health_reports_git_version() {
    let mut service = make_service();
    let request = Request::builder()
        .method("GET")
        .uri("/health")
        .body(AxumBody::empty())
        .expect("should build health request");

    let response = service
        .ready()
        .await
        .expect("should be ready")
        .call(request)
        .await
        .expect("should serve health");

    assert_eq!(
        response.status().as_u16(),
        200,
        "should return 200 on /health"
    );
    assert_eq!(
        response
            .headers()
            .get("x-ts-version")
            .and_then(|v| v.to_str().ok()),
        trusted_server_core::constants::TS_GIT_VERSION,
        "should report the compiled-in git version on /health"
    );
}
