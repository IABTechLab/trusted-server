//! Cross-adapter parity tests: Axum vs Cloudflare vs Spin on host.
//!
//! Most cases assemble each adapter's app from shared test settings under its
//! own platform metadata, with its production `configure` policies, and serve
//! it on `EdgeZero`'s Axum test server over loopback TCP, so their requests
//! pass the same ingress, admission, and egress as production Axum. A
//! scripted client that fails every request sits in router state, so no real
//! `EdgeZero` transport starts. Provider request contexts are absent, as the
//! test server documents.
//!
//! Cases that inject runtime services, such as the trace cases and the
//! asynchronous HTML and Next.js output cases, instead dispatch on each
//! adapter's router with `RouterService::oneshot`. Router middleware still
//! runs for them, but ingress admission and the policies `configure` adds do
//! not, such as the response-write deadline and the synthesized headers on
//! responses `EdgeZero` generates itself.
//!
//! The suite sends identical requests to all host-runnable adapters and asserts that:
//! - Response status codes match
//! - Critical headers (X-Geo-Info-Available, WWW-Authenticate on 401) match
//!
//! Fastly parity is verified via cargo test-fastly + Viceroy in CI.

// Test crates may buffer bodies with `Body::into_bytes`.
#![allow(clippy::disallowed_methods)]

// All three adapters define `TrustedServerApp`, so alias each to avoid name collisions.
// reqwest and axum::http re-export the `http` crate, so HeaderMap types are identical.
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use trusted_server_core::platform::HttpClient;

use axum::body::Body as AxumBody;
use axum::http::Request as AxumRequest;
use base64::Engine as _;
use edgezero_adapter_axum::AXUM_PLATFORM;
use edgezero_adapter_axum::dev_server::{AxumDevServer, AxumDevServerConfig};
use edgezero_adapter_axum::outbound_executor::AxumOutboundExecutor;
use edgezero_adapter_axum::request::into_core_request;
use edgezero_adapter_axum::test_utils::AxumTestServer;
use edgezero_adapter_cloudflare::CLOUDFLARE_PLATFORM;
use edgezero_adapter_spin::SPIN_PLATFORM;
use edgezero_core::app::App;
use edgezero_core::error::EdgeError;
use edgezero_core::http::request_builder;
use edgezero_core::router::RouterService;
use http::HeaderMap;
use trusted_server_adapter_axum::app::TrustedServerApp as AxumApp;
use trusted_server_adapter_cloudflare::app::TrustedServerApp as CloudflareApp;
use trusted_server_adapter_spin::app::TrustedServerApp as SpinApp;
use trusted_server_core::constants::{HEADER_X_TS_VERSION, TS_GIT_VERSION};
use trusted_server_core::http_util::ENDPOINT_TURNED_OFF_BODY;
use trusted_server_core::settings::Settings;
use trusted_server_core::test_support::nextjs_auction;
use trusted_server_core::test_support::scripted_client::{
    ScriptedHttpClient, ScriptedReply, TestClock,
};

/// Shared test settings for all adapters.
///
/// The settings baked into the binaries contain placeholder secrets that
/// `get_settings()` rejects by design, so every app and router here is built
/// from this known-good config through an adapter testing seam:
/// `routes_with_settings_and_outbound_client` for served apps,
/// `routes_with_settings` for route-table checks and the one served app that
/// uses `EdgeZero`'s own Axum client, and
/// `routes_with_settings_and_services` for fixed-service fixtures.
/// The handler regex is the production-shaped `^/_ts/admin`, matching
/// `Settings::ADMIN_ENDPOINTS` and the default config, so the canonical
/// `/_ts/admin/keys/*` routes are auth-gated exactly as in production.
fn test_settings() -> Settings {
    test_settings_with("")
}

fn test_settings_with(extra: &str) -> Settings {
    Settings::from_toml(&format!(
        r#"
            [[handlers]]
            path = "^/_ts/admin"
            username = "admin"
            password = "admin-pass"

            [publisher]
            domain = "test-publisher.example.com"
            cookie_domain = ".test-publisher.example.com"
            origin_url = "https://origin.test-publisher.example.com"
            proxy_secret = "parity-test-proxy-secret"

            [ec]
            passphrase = "test-secret-key-32-bytes-minimum"

            [auction]
            enabled = true
            {extra}
        "#,
    ))
    .expect("should parse parity test settings")
}

/// Shared test settings with the auction and creative rewriting off.
fn turned_off_settings() -> Settings {
    let mut settings = test_settings();
    settings.auction.enabled = false;
    settings.auction.rewrite_creatives = false;
    settings
}

/// Build the Cloudflare adapter router from the shared test settings.
fn cf_router() -> RouterService {
    CloudflareApp::routes_with_settings(test_settings())
        .expect("should build Cloudflare router from parity test settings")
}

/// Build the Spin adapter router from the shared test settings.
fn spin_router() -> RouterService {
    SpinApp::routes_with_settings(test_settings())
        .expect("should build Spin router from parity test settings")
}

/// A host-runnable adapter whose app the parity suite serves.
#[derive(Clone, Copy)]
enum Adapter {
    Axum,
    Cloudflare,
    Spin,
}

impl Adapter {
    /// Assembles this adapter's app from `settings` under its own platform
    /// metadata, with `client` in router state.
    fn app(self, settings: Settings, client: HttpClient) -> App {
        match self {
            Self::Axum => App::from_router::<AxumApp>(
                AxumApp::routes_with_settings_and_outbound_client(settings, client)
                    .expect("should build the Axum router from parity test settings"),
                AXUM_PLATFORM,
            ),
            Self::Cloudflare => App::from_router::<CloudflareApp>(
                CloudflareApp::routes_with_settings_and_outbound_client(settings, client)
                    .expect("should build the Cloudflare router from parity test settings"),
                CLOUDFLARE_PLATFORM,
            ),
            Self::Spin => App::from_router::<SpinApp>(
                SpinApp::routes_with_settings_and_outbound_client(settings, client)
                    .expect("should build the Spin router from parity test settings"),
                SPIN_PLATFORM,
            ),
        }
        .expect("should assemble the app with its production policies")
    }
}

/// Serves `app` on `EdgeZero`'s Axum test server at a free loopback port.
///
/// The app reads no `EdgeZero` store: its settings are injected, so no store
/// is attached.
async fn serve(app: App) -> AxumTestServer {
    let config = AxumDevServerConfig {
        addr: SocketAddr::from(([127, 0, 0, 1], 0)),
        enable_ctrl_c: false,
        ..AxumDevServerConfig::default()
    };
    AxumTestServer::start(AxumDevServer::with_config(app, config))
        .await
        .expect("should start the Axum test server")
}

/// Sends one request over TCP to `adapter`'s app and returns (status, headers, body bytes).
///
/// Each call serves a fresh app built from the shared test settings, with a
/// script that fails every outbound request in router state.
async fn send(
    adapter: Adapter,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> (u16, HeaderMap, bytes::Bytes) {
    send_with(adapter, test_settings(), method, uri, headers, body).await
}

/// Same as [`send`], with the app built from `settings`.
async fn send_with(
    adapter: Adapter,
    settings: Settings,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> (u16, HeaderMap, bytes::Bytes) {
    let server = serve(adapter.app(
        settings,
        HttpClient::with_client(ScriptedHttpClient::forbidding()),
    ))
    .await;
    // No proxy and no redirect following: the tests assert on exactly what
    // the listener sends.
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("should build the test HTTP client");
    let method =
        reqwest::Method::from_bytes(method.as_bytes()).expect("should parse the test method");
    let mut request = client.request(method, format!("http://{}{uri}", server.address()));
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    if let Some(body) = body {
        request = request.body(body.to_owned());
    }
    let response = tokio::time::timeout(Duration::from_secs(10), request.send())
        .await
        .expect("should answer promptly")
        .expect("should respond");
    let status = response.status().as_u16();
    let response_headers = response.headers().clone();
    let response_body = response
        .bytes()
        .await
        .expect("should read the response body");
    server
        .shutdown()
        .await
        .expect("should stop the Axum test server");
    (status, response_headers, response_body)
}

/// Header that marks a request body as JSON.
const JSON_CONTENT_TYPE: (&str, &str) = ("content-type", "application/json");

/// Header carrying the shared test settings' admin credentials.
const ADMIN_AUTHORIZATION: (&str, &str) = ("authorization", "Basic YWRtaW46YWRtaW4tcGFzcw==");

/// Send a GET request to the Axum adapter and return (status, headers).
async fn axum_get(uri: &str) -> (u16, HeaderMap) {
    let (s, h, _) = send(Adapter::Axum, "GET", uri, &[], None).await;
    (s, h)
}

/// Send a GET request to the Axum adapter and return (status, headers, body bytes).
async fn axum_get_body(uri: &str) -> (u16, HeaderMap, bytes::Bytes) {
    send(Adapter::Axum, "GET", uri, &[], None).await
}

/// Send a POST request to the Axum adapter and return (status, headers, body bytes).
async fn axum_post(uri: &str, body: &str) -> (u16, HeaderMap, bytes::Bytes) {
    send(Adapter::Axum, "POST", uri, &[JSON_CONTENT_TYPE], Some(body)).await
}

/// Convenience wrapper for tests that don't need body.
async fn axum_post_headers(uri: &str, body: &str) -> (u16, HeaderMap) {
    let (s, h, _) = axum_post(uri, body).await;
    (s, h)
}

/// Send a GET request to the Cloudflare adapter and return (status, headers).
async fn cf_get(uri: &str) -> (u16, HeaderMap) {
    let (s, h, _) = cf_get_body(uri).await;
    (s, h)
}

/// Send a GET request to the Cloudflare adapter and return (status, headers, body bytes).
async fn cf_get_body(uri: &str) -> (u16, HeaderMap, bytes::Bytes) {
    send(Adapter::Cloudflare, "GET", uri, &[], None).await
}

/// Send a POST request to the Cloudflare adapter and return (status, headers, body bytes).
async fn cf_post(uri: &str, body: &str) -> (u16, HeaderMap, bytes::Bytes) {
    send(
        Adapter::Cloudflare,
        "POST",
        uri,
        &[JSON_CONTENT_TYPE],
        Some(body),
    )
    .await
}

/// Convenience wrapper for tests that don't need body.
async fn cf_post_headers(uri: &str, body: &str) -> (u16, HeaderMap) {
    let (s, h, _) = cf_post(uri, body).await;
    (s, h)
}

/// Send a GET request to the Spin adapter and return (status, headers, body bytes).
async fn spin_get_body(uri: &str) -> (u16, HeaderMap, bytes::Bytes) {
    send(Adapter::Spin, "GET", uri, &[], None).await
}

/// Send a GET request to the Spin adapter and return (status, headers).
async fn spin_get(uri: &str) -> (u16, HeaderMap) {
    let (s, h, _) = spin_get_body(uri).await;
    (s, h)
}

/// Send a POST request to the Spin adapter and return (status, headers, body bytes).
async fn spin_post(uri: &str, body: &str) -> (u16, HeaderMap, bytes::Bytes) {
    send(Adapter::Spin, "POST", uri, &[JSON_CONTENT_TYPE], Some(body)).await
}

/// Convenience wrapper for tests that don't need body.
async fn spin_post_headers(uri: &str, body: &str) -> (u16, HeaderMap) {
    let (s, h, _) = spin_post(uri, body).await;
    (s, h)
}

/// Send a POST request to the Spin adapter with additional request headers.
async fn spin_post_with_headers(
    uri: &str,
    body: &str,
    extra_headers: &[(&str, &str)],
) -> (u16, HeaderMap) {
    let headers: Vec<(&str, &str)> = std::iter::once(JSON_CONTENT_TYPE)
        .chain(extra_headers.iter().copied())
        .collect();
    let (s, h, _) = send(Adapter::Spin, "POST", uri, &headers, Some(body)).await;
    (s, h)
}

/// Send an authorized JSON request to `adapter` and return (status, headers).
async fn authorized_json(
    adapter: Adapter,
    method: &str,
    uri: &str,
    body: &str,
) -> (u16, HeaderMap) {
    let (s, h, _) = send(
        adapter,
        method,
        uri,
        &[ADMIN_AUTHORIZATION, JSON_CONTENT_TYPE],
        Some(body),
    )
    .await;
    (s, h)
}

/// Send an authorized JSON request to the Axum adapter and return (status, headers).
async fn axum_authorized_json(method: &str, uri: &str, body: &str) -> (u16, HeaderMap) {
    authorized_json(Adapter::Axum, method, uri, body).await
}

/// Send an authorized JSON request to the Cloudflare adapter and return (status, headers).
async fn cf_authorized_json(method: &str, uri: &str, body: &str) -> (u16, HeaderMap) {
    authorized_json(Adapter::Cloudflare, method, uri, body).await
}

/// Send an authorized JSON request to the Spin adapter and return (status, headers).
async fn spin_authorized_json(method: &str, uri: &str, body: &str) -> (u16, HeaderMap) {
    authorized_json(Adapter::Spin, method, uri, body).await
}

/// Send an OPTIONS request to the Axum adapter and return (status, headers).
async fn axum_options(uri: &str) -> (u16, HeaderMap) {
    let (s, h, _) = send(Adapter::Axum, "OPTIONS", uri, &[], None).await;
    (s, h)
}

/// Send an OPTIONS request to the Cloudflare adapter and return (status, headers).
async fn cf_options(uri: &str) -> (u16, HeaderMap) {
    let (s, h, _) = send(Adapter::Cloudflare, "OPTIONS", uri, &[], None).await;
    (s, h)
}

/// Send an OPTIONS request to the Spin adapter and return (status, headers).
async fn spin_options(uri: &str) -> (u16, HeaderMap) {
    let (s, h, _) = send(Adapter::Spin, "OPTIONS", uri, &[], None).await;
    (s, h)
}

// ---------------------------------------------------------------------------
// Route parity: same route → same status on all adapters
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovery_route_status_parity() {
    let (axum_status, _) = axum_get("/.well-known/trusted-server.json").await;
    let (cf_status, _) = cf_get("/.well-known/trusted-server.json").await;
    let (spin_status, _) = spin_get("/.well-known/trusted-server.json").await;
    assert_eq!(
        axum_status, cf_status,
        "/.well-known/trusted-server.json must return same status: axum={axum_status} cf={cf_status}"
    );
    assert_eq!(
        cf_status, spin_status,
        "/.well-known/trusted-server.json must return same status: cf={cf_status} spin={spin_status}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovery_route_body_is_json_parity() {
    // known divergence: without real signing-key configuration both adapters may
    // return an error body. Assert that whichever body type each returns (JSON or
    // not) is consistent: if the Cloudflare adapter returns valid JSON then the
    // Axum adapter must also return valid JSON for the same route.
    use serde_json::Value;

    let (axum_status, _, axum_body_bytes) = axum_get_body("/.well-known/trusted-server.json").await;
    let (cf_status, _, cf_body_bytes) = cf_get_body("/.well-known/trusted-server.json").await;
    let (spin_status, _, spin_body_bytes) = spin_get_body("/.well-known/trusted-server.json").await;

    // This endpoint serves a static config document, so the bodies must be
    // identical across adapters — not merely both parsable (or both unparsable)
    // as JSON. Parse first so JSON key ordering / whitespace differences do not
    // cause false failures, but never treat `None == None` as body parity.
    let axum_json: Option<Value> = serde_json::from_slice(&axum_body_bytes).ok();
    let cf_json: Option<Value> = serde_json::from_slice(&cf_body_bytes).ok();
    let spin_json: Option<Value> = serde_json::from_slice(&spin_body_bytes).ok();

    // All adapters must agree on whether the body is JSON. A regression where
    // one returns the discovery JSON and another returns a non-JSON error body
    // is a definitive parity break.
    assert_eq!(
        axum_json.is_some(),
        cf_json.is_some(),
        "/.well-known/trusted-server.json body type (JSON vs non-JSON) must match \
         across adapters (axum_status={axum_status} cf_status={cf_status})"
    );
    assert_eq!(
        cf_json.is_some(),
        spin_json.is_some(),
        "/.well-known/trusted-server.json body type (JSON vs non-JSON) must match \
         across adapters (cf_status={cf_status} spin_status={spin_status})"
    );

    match (axum_json, cf_json, spin_json) {
        // All adapters serve JSON: compare parsed values so serialization
        // differences (key ordering, whitespace) do not cause false failures.
        (Some(axum_value), Some(cf_value), Some(spin_value)) => {
            assert_eq!(
                axum_value, cf_value,
                "/.well-known/trusted-server.json JSON body must match across adapters \
                 (axum_status={axum_status} cf_status={cf_status})"
            );
            assert_eq!(
                cf_value, spin_value,
                "/.well-known/trusted-server.json JSON body must match across adapters \
                 (cf_status={cf_status} spin_status={spin_status})"
            );
        }
        // Without seeded signing/JWKS data the adapters take the same error path
        // and return a non-JSON error body. Compare raw bytes so diverging error
        // payloads are caught instead of all parsing to `None`.
        _ => {
            assert_eq!(
                axum_body_bytes, cf_body_bytes,
                "/.well-known/trusted-server.json non-JSON body must match across adapters \
                 (axum_status={axum_status} cf_status={cf_status})"
            );
            assert_eq!(
                cf_body_bytes, spin_body_bytes,
                "/.well-known/trusted-server.json non-JSON body must match across adapters \
                 (cf_status={cf_status} spin_status={spin_status})"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_rebuild_get_route_parity() {
    let (axum_status, _) = axum_get("/first-party/proxy-rebuild").await;
    let (cf_status, _) = cf_get("/first-party/proxy-rebuild").await;
    let (spin_status, _) = spin_get("/first-party/proxy-rebuild").await;

    for (adapter, status) in [
        ("Axum", axum_status),
        ("Cloudflare", cf_status),
        ("Spin", spin_status),
    ] {
        assert_ne!(
            status, 404,
            "{adapter} GET /first-party/proxy-rebuild must be routed"
        );
    }
    assert_eq!(
        axum_status, cf_status,
        "GET rebuild status must match: axum={axum_status} cf={cf_status}"
    );
    assert_eq!(
        cf_status, spin_status,
        "GET rebuild status must match: cf={cf_status} spin={spin_status}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verify_signature_route_parity() {
    // known divergence: without real signing-key configuration the handler may
    // return 5xx. The parity assertion is that both adapters agree on the status
    // (routing and middleware are wired identically).
    let (axum_status, _) = axum_post_headers("/verify-signature", "{}").await;
    let (cf_status, _) = cf_post_headers("/verify-signature", "{}").await;
    let (spin_status, _) = spin_post_headers("/verify-signature", "{}").await;

    assert_ne!(axum_status, 404, "Axum /verify-signature must be routed");
    assert_ne!(
        cf_status, 404,
        "Cloudflare /verify-signature must be routed"
    );
    assert_ne!(spin_status, 404, "Spin /verify-signature must be routed");
    assert_eq!(
        axum_status, cf_status,
        "/verify-signature must return same status: axum={axum_status} cf={cf_status}"
    );
    assert_eq!(
        cf_status, spin_status,
        "/verify-signature must return same status: cf={cf_status} spin={spin_status}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_rotate_unauthenticated_parity() {
    // Both adapters must return 401 for unauthenticated admin requests on the
    // canonical `/_ts/admin/keys/*` path that production config auth-gates.
    // The authenticated-path divergence (Axum→501 no-KV, CF→4xx no-KV)
    // is separate and not covered here.
    let (axum_status, axum_headers) = axum_post_headers("/_ts/admin/keys/rotate", "{}").await;
    let (cf_status, cf_headers) = cf_post_headers("/_ts/admin/keys/rotate", "{}").await;
    let (spin_status, spin_headers) = spin_post_headers("/_ts/admin/keys/rotate", "{}").await;

    assert_eq!(
        axum_status, 401,
        "Axum must return 401 for unauthenticated admin route"
    );
    assert_eq!(
        cf_status, 401,
        "Cloudflare must return 401 for unauthenticated admin route"
    );
    assert_eq!(
        spin_status, 401,
        "Spin must return 401 for unauthenticated admin route"
    );
    assert_eq!(
        axum_status, cf_status,
        "Axum and Cloudflare must return the same status for unauthenticated admin route"
    );
    assert_eq!(
        cf_status, spin_status,
        "Cloudflare and Spin must return the same status for unauthenticated admin route"
    );

    let axum_www_auth = axum_headers
        .get("www-authenticate")
        .expect("Axum 401 must include WWW-Authenticate")
        .to_str()
        .expect("should be valid UTF-8");
    let cf_www_auth = cf_headers
        .get("www-authenticate")
        .expect("Cloudflare 401 must include WWW-Authenticate")
        .to_str()
        .expect("should be valid UTF-8");
    assert_eq!(
        axum_www_auth, cf_www_auth,
        "WWW-Authenticate header value must match across adapters for /admin/keys/rotate"
    );
    assert!(
        axum_www_auth.starts_with("Basic"),
        "WWW-Authenticate must use Basic scheme: {axum_www_auth:?}"
    );
    let spin_www_auth = spin_headers
        .get("www-authenticate")
        .expect("Spin 401 must include WWW-Authenticate")
        .to_str()
        .expect("should be valid UTF-8");
    assert_eq!(
        cf_www_auth, spin_www_auth,
        "WWW-Authenticate value must match: cf={cf_www_auth:?} spin={spin_www_auth:?}"
    );
    assert!(
        spin_www_auth.starts_with("Basic"),
        "Spin WWW-Authenticate must use Basic scheme: {spin_www_auth:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_deactivate_unauthenticated_parity() {
    // Mirror of admin_rotate_unauthenticated_parity for the deactivate endpoint.
    let (axum_status, axum_headers) = axum_post_headers("/_ts/admin/keys/deactivate", "{}").await;
    let (cf_status, cf_headers) = cf_post_headers("/_ts/admin/keys/deactivate", "{}").await;
    let (spin_status, spin_headers) = spin_post_headers("/_ts/admin/keys/deactivate", "{}").await;

    assert_eq!(
        axum_status, 401,
        "Axum must return 401 for unauthenticated admin/keys/deactivate"
    );
    assert_eq!(
        cf_status, 401,
        "Cloudflare must return 401 for unauthenticated admin/keys/deactivate"
    );
    assert_eq!(
        spin_status, 401,
        "Spin must return 401 for unauthenticated admin/keys/deactivate"
    );
    assert_eq!(
        axum_status, cf_status,
        "Axum and Cloudflare must return the same status for unauthenticated admin/keys/deactivate"
    );
    assert_eq!(
        cf_status, spin_status,
        "Cloudflare and Spin must return the same status for unauthenticated admin/keys/deactivate"
    );

    let axum_www_auth = axum_headers
        .get("www-authenticate")
        .expect("Axum 401 on admin/keys/deactivate must include WWW-Authenticate")
        .to_str()
        .expect("should be valid UTF-8");
    let cf_www_auth = cf_headers
        .get("www-authenticate")
        .expect("Cloudflare 401 on admin/keys/deactivate must include WWW-Authenticate")
        .to_str()
        .expect("should be valid UTF-8");
    assert_eq!(
        axum_www_auth, cf_www_auth,
        "WWW-Authenticate header value must match across adapters for /admin/keys/deactivate"
    );
    assert!(
        axum_www_auth.starts_with("Basic"),
        "WWW-Authenticate must use Basic scheme: {axum_www_auth:?}"
    );
    let spin_www_auth = spin_headers
        .get("www-authenticate")
        .expect("Spin 401 on admin/keys/deactivate must include WWW-Authenticate")
        .to_str()
        .expect("should be valid UTF-8");
    assert_eq!(
        cf_www_auth, spin_www_auth,
        "WWW-Authenticate value must match: cf={cf_www_auth:?} spin={spin_www_auth:?}"
    );
    assert!(
        spin_www_auth.starts_with("Basic"),
        "Spin WWW-Authenticate must use Basic scheme: {spin_www_auth:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spin_legacy_admin_aliases_are_denied_locally_not_proxied() {
    // The production handler regex `^/_ts/admin` only matches the canonical
    // `/_ts/admin/keys/*` paths. Legacy aliases must therefore fail closed with a
    // local 404 instead of reaching either the admin handlers or the publisher
    // fallback.
    for alias in ["/admin/keys/rotate", "/admin/keys/deactivate"] {
        let (canonical_status, _) = spin_post_headers(&format!("/_ts{alias}"), "{}").await;
        assert_eq!(
            canonical_status, 401,
            "canonical /_ts{alias} must challenge unauthenticated callers"
        );

        for method in ["POST", "GET"] {
            let (alias_status, alias_headers) =
                spin_authorized_json(method, alias, r#"{"key_id":"leak-me"}"#).await;
            assert_eq!(
                alias_status, 404,
                "Spin legacy {method} {alias} must be denied locally with 404"
            );
            assert!(
                !alias_headers.contains_key("www-authenticate"),
                "Spin legacy {method} {alias} must not issue an admin auth challenge"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn geo_header_parity_on_all_responses() {
    let routes_to_check: &[(&str, &str, &str)] = &[
        ("GET", "/.well-known/trusted-server.json", ""),
        ("POST", "/auction", r#"{"adUnits":[]}"#),
        ("POST", "/verify-signature", "{}"),
    ];

    for (method, path, body) in routes_to_check {
        let (axum_status, axum_headers) = if *method == "GET" {
            axum_get(path).await
        } else {
            axum_post_headers(path, body).await
        };
        let (cf_status, cf_headers) = if *method == "GET" {
            cf_get(path).await
        } else {
            cf_post_headers(path, body).await
        };
        let (spin_status, spin_headers) = if *method == "GET" {
            spin_get(path).await
        } else {
            spin_post_headers(path, body).await
        };

        assert!(
            axum_headers.contains_key("x-geo-info-available"),
            "Axum: {method} {path} (status={axum_status}) must have X-Geo-Info-Available"
        );
        assert!(
            cf_headers.contains_key("x-geo-info-available"),
            "Cloudflare: {method} {path} (status={cf_status}) must have X-Geo-Info-Available"
        );
        let axum_geo = axum_headers
            .get("x-geo-info-available")
            .expect("should have x-geo-info-available after assert")
            .to_str()
            .expect("should be valid UTF-8");
        let cf_geo = cf_headers
            .get("x-geo-info-available")
            .expect("should have x-geo-info-available after assert")
            .to_str()
            .expect("should be valid UTF-8");
        assert_eq!(
            axum_geo, cf_geo,
            "{method} {path}: X-Geo-Info-Available value must match across adapters \
             (axum={axum_geo:?} cf={cf_geo:?})"
        );
        // Spin hardcodes X-Geo-Info-Available: false (no geo headers available in the
        // Spin runtime). Value comparison against axum/cf would lock in a known asymmetry,
        // so presence is the gate here.
        assert!(
            spin_headers.contains_key("x-geo-info-available"),
            "Spin: {method} {path} (status={spin_status}) must have X-Geo-Info-Available"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auction_not_challenged_by_auth_parity() {
    let (axum_status, _) = axum_post_headers("/auction", r#"{"adUnits":[]}"#).await;
    let (cf_status, _) = cf_post_headers("/auction", r#"{"adUnits":[]}"#).await;
    let (spin_status, _) = spin_post_headers("/auction", r#"{"adUnits":[]}"#).await;

    assert_ne!(axum_status, 401, "Axum /auction must not 401");
    assert_ne!(cf_status, 401, "Cloudflare /auction must not 401");
    assert_ne!(spin_status, 401, "Spin /auction must not 401");
    assert_ne!(axum_status, 404, "Axum /auction must be routed (not 404)");
    assert_ne!(
        cf_status, 404,
        "Cloudflare /auction must be routed (not 404)"
    );
    assert_ne!(spin_status, 404, "Spin /auction must be routed (not 404)");
    assert_eq!(
        axum_status, cf_status,
        "/auction must return the same status across adapters: \
         axum={axum_status} cf={cf_status}"
    );
    assert_eq!(
        cf_status, spin_status,
        "/auction must return the same status across adapters: \
         cf={cf_status} spin={spin_status}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn page_bids_options_preflight_denied_parity() {
    // OPTIONS /_ts/page-bids is a CORS preflight to a side-effecting endpoint.
    // Every adapter must refuse it with 403 rather than proxy it to the origin:
    // a permissive origin preflight would let a cross-site page defeat the GET
    // handler's `X-TSJS-Page-Bids` gate and trigger real auctions in a visitor's
    // browser. The denial is unconditional (independent of creative-opportunity
    // configuration), so all adapters must agree on 403.
    //
    // The deprecated `/__ts/page-bids` alias routes to the same handler, so it
    // must deny the preflight identically — an alias that fell through to the
    // origin would reopen the hole the canonical path closes.
    for path in ["/_ts/page-bids", "/__ts/page-bids"] {
        let (axum_status, _) = axum_options(path).await;
        let (cf_status, _) = cf_options(path).await;
        let (spin_status, _) = spin_options(path).await;

        assert_eq!(
            axum_status, 403,
            "Axum OPTIONS {path} must be denied with 403, got {axum_status}"
        );
        assert_eq!(
            cf_status, 403,
            "Cloudflare OPTIONS {path} must be denied with 403, got {cf_status}"
        );
        assert_eq!(
            spin_status, 403,
            "Spin OPTIONS {path} must be denied with 403, got {spin_status}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spin_auction_ignores_spoofed_forwarded_headers() {
    // POST /auction feeds prebid request signing via `RequestInfo::from_request`,
    // which trusts `Forwarded` / `X-Forwarded-*` when the adapter has not stripped
    // them. On Spin, normalization must strip those spoofable headers before the
    // handler runs, so a spoofed request cannot influence routing or the trusted
    // authority used in signed metadata: it must behave exactly like a clean one.
    let body = r#"{"adUnits":[]}"#;
    let (clean_status, _) = spin_post_headers("/auction", body).await;
    let (spoofed_status, _) = spin_post_with_headers(
        "/auction",
        body,
        &[
            ("x-forwarded-host", "evil.example"),
            ("x-forwarded-proto", "http"),
            ("forwarded", "host=evil.example;proto=http"),
        ],
    )
    .await;

    assert_ne!(spoofed_status, 401, "Spin /auction must not 401");
    assert_ne!(
        spoofed_status, 404,
        "Spin /auction must be routed (not 404)"
    );
    assert_eq!(
        clean_status, spoofed_status,
        "spoofed forwarded headers must not change Spin /auction behaviour: \
         clean={clean_status} spoofed={spoofed_status}"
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turned_off_endpoints_parity() {
    for (method, path) in TURNED_OFF_REQUESTS {
        let label = format!("{method} {path}");
        let (axum_status, axum_headers, axum_body) = send_with(
            Adapter::Axum,
            turned_off_settings(),
            method,
            path,
            &[],
            None,
        )
        .await;
        let (cf_status, cf_headers, cf_body) = send_with(
            Adapter::Cloudflare,
            turned_off_settings(),
            method,
            path,
            &[],
            None,
        )
        .await;
        let (spin_status, spin_headers, spin_body) = send_with(
            Adapter::Spin,
            turned_off_settings(),
            method,
            path,
            &[],
            None,
        )
        .await;

        for (adapter, status, headers, body) in [
            ("Axum", axum_status, &axum_headers, &axum_body),
            ("Cloudflare", cf_status, &cf_headers, &cf_body),
            ("Spin", spin_status, &spin_headers, &spin_body),
        ] {
            assert_eq!(
                status, 404,
                "{adapter} {label}: should answer 404 while turned off"
            );
            assert_eq!(
                headers
                    .get("cache-control")
                    .and_then(|value| value.to_str().ok()),
                Some("no-store, private"),
                "{adapter} {label}: should keep the turned-off answer out of every cache"
            );
            assert_eq!(
                headers
                    .get("content-type")
                    .and_then(|value| value.to_str().ok()),
                Some("text/plain; charset=utf-8"),
                "{adapter} {label}: should answer the turned-off body as plain text"
            );
            assert_eq!(
                body.as_ref(),
                ENDPOINT_TURNED_OFF_BODY.as_bytes(),
                "{adapter} {label}: should answer the turned-off body"
            );
        }
        assert_eq!(
            axum_status, cf_status,
            "{label}: status must match across adapters: axum={axum_status} cf={cf_status}"
        );
        assert_eq!(
            cf_status, spin_status,
            "{label}: status must match across adapters: cf={cf_status} spin={spin_status}"
        );
        assert_eq!(
            axum_body, cf_body,
            "{label}: body must match across adapters (axum vs cf)"
        );
        assert_eq!(
            cf_body, spin_body,
            "{label}: body must match across adapters (cf vs spin)"
        );
    }
}

/// Shared test settings with the given auction, creative-rewriting and click switches.
fn switch_settings(
    auction_enabled: bool,
    rewrite_creatives: bool,
    rewrite_clicks: Option<bool>,
) -> Settings {
    let mut settings = test_settings();
    settings.auction.enabled = auction_enabled;
    settings.auction.rewrite_creatives = rewrite_creatives;
    settings.auction.rewrite_clicks = rewrite_clicks;
    settings
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_switch_turns_off_only_its_own_endpoints_parity() {
    // The first case is the default auction config: the auction off and the
    // creative switches at their defaults. The last two set click
    // wrapping apart from `rewrite_creatives`.
    for (auction_enabled, rewrite_creatives, rewrite_clicks) in [
        (false, true, None),
        (true, false, None),
        (true, false, Some(true)),
        (true, true, Some(false)),
    ] {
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
            let settings = || switch_settings(auction_enabled, rewrite_creatives, rewrite_clicks);
            let (axum_status, _, axum_body) =
                send_with(Adapter::Axum, settings(), method, path, &[], None).await;
            let (cf_status, _, cf_body) =
                send_with(Adapter::Cloudflare, settings(), method, path, &[], None).await;
            let (spin_status, _, spin_body) =
                send_with(Adapter::Spin, settings(), method, path, &[], None).await;

            for (adapter, status, body) in [
                ("Axum", axum_status, &axum_body),
                ("Cloudflare", cf_status, &cf_body),
                ("Spin", spin_status, &spin_body),
            ] {
                let turned_off =
                    status == 404 && body.as_ref() == ENDPOINT_TURNED_OFF_BODY.as_bytes();
                assert_eq!(
                    turned_off, expected_off,
                    "{adapter} {label}: should follow only its own switch"
                );
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn publisher_proxy_fallback_parity() {
    // Every adapter's scripted client fails the publisher origin request, so
    // all three answer the fallback with an error. The parity assertion is that
    // the status and the Set-Cookie presence match exactly across adapters.
    let (axum_status, axum_headers) = axum_get("/").await;
    let (cf_status, cf_headers) = cf_get("/").await;
    let (spin_status, spin_headers) = spin_get("/").await;

    assert_eq!(
        axum_status, cf_status,
        "publisher fallback status must match exactly: axum={axum_status} cf={cf_status}"
    );
    assert_eq!(
        cf_status, spin_status,
        "publisher fallback status must match exactly: cf={cf_status} spin={spin_status}"
    );

    let axum_has_cookie = axum_headers.contains_key("set-cookie");
    let cf_has_cookie = cf_headers.contains_key("set-cookie");
    let spin_has_cookie = spin_headers.contains_key("set-cookie");
    assert_eq!(
        axum_has_cookie, cf_has_cookie,
        "Set-Cookie presence must match: axum={axum_has_cookie} cf={cf_has_cookie}"
    );
    assert_eq!(
        cf_has_cookie, spin_has_cookie,
        "Set-Cookie presence must match: cf={cf_has_cookie} spin={spin_has_cookie}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_route_returns_same_status_parity() {
    let (axum_status, _) = axum_get("/this-route-does-not-exist-abc123").await;
    let (cf_status, _) = cf_get("/this-route-does-not-exist-abc123").await;
    let (spin_status, _) = spin_get("/this-route-does-not-exist-abc123").await;

    assert_eq!(
        axum_status, cf_status,
        "unknown routes must return same status: axum={axum_status} cf={cf_status}"
    );
    assert_eq!(
        cf_status, spin_status,
        "unknown routes must return same status: cf={cf_status} spin={spin_status}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_admin_aliases_are_denied_locally_not_proxied() {
    // The production handler regex `^/_ts/admin` only matches the canonical
    // `/_ts/admin/keys/*` paths, so the legacy `/admin/keys/*` aliases are not
    // auth-gated. They must be denied locally with 404 — never routed to the key
    // handlers (which would execute admin operations), and never left unrouted to
    // fall through to the publisher fallback, which forwards the request
    // (including any `Authorization` header and key-management body) to the origin
    // and leaks admin credentials.
    //
    // Primary guard: assert the route tables directly. The legacy aliases must
    // be registered (to the local deny) so they can never reach the publisher
    // fallback as an unrouted path.
    let cf_registered: Vec<(String, String)> = cf_router()
        .routes()
        .iter()
        .map(|route| (route.method().to_string(), route.path().to_string()))
        .collect();
    let spin_registered: Vec<(String, String)> = spin_router()
        .routes()
        .iter()
        .map(|route| (route.method().to_string(), route.path().to_string()))
        .collect();
    let cf_is_registered =
        |method: &str, path: &str| cf_registered.iter().any(|(m, p)| m == method && p == path);
    let spin_is_registered = |method: &str, path: &str| {
        spin_registered
            .iter()
            .any(|(m, p)| m == method && p == path)
    };

    for path in ["/_ts/admin/keys/rotate", "/_ts/admin/keys/deactivate"] {
        assert!(
            cf_is_registered("POST", path),
            "Cloudflare POST {path} must be a registered route"
        );
        assert!(
            spin_is_registered("POST", path),
            "Spin POST {path} must be a registered route"
        );
    }
    for path in ["/admin/keys/rotate", "/admin/keys/deactivate"] {
        for method in ["GET", "POST", "HEAD", "OPTIONS", "PUT", "PATCH", "DELETE"] {
            assert!(
                cf_is_registered(method, path),
                "Cloudflare {method} {path} must be a registered route"
            );
            assert!(
                spin_is_registered(method, path),
                "Spin {method} {path} must be a registered route"
            );
        }
    }

    // Secondary guard: confirm runtime behavior. Canonical paths challenge
    // unauthenticated callers (401). Legacy aliases are denied locally with 404
    // and carry no auth challenge — a reintroduced key handler at these ungated
    // paths would not return 404, and the publisher fallback would not either, so
    // 404 proves the local deny ran.
    for alias in ["/admin/keys/rotate", "/admin/keys/deactivate"] {
        let (canonical_status, _) = cf_post_headers(&format!("/_ts{alias}"), "{}").await;
        assert_eq!(
            canonical_status, 401,
            "Cloudflare canonical /_ts{alias} must challenge unauthenticated callers"
        );
        let (spin_canonical_status, _) = spin_post_headers(&format!("/_ts{alias}"), "{}").await;
        assert_eq!(
            spin_canonical_status, 401,
            "Spin canonical /_ts{alias} must challenge unauthenticated callers"
        );

        for method in ["POST", "GET"] {
            let (axum_status, axum_headers) =
                axum_authorized_json(method, alias, r#"{"key_id":"leak-me"}"#).await;
            let (cf_status, cf_headers) =
                cf_authorized_json(method, alias, r#"{"key_id":"leak-me"}"#).await;
            let (spin_status, spin_headers) =
                spin_authorized_json(method, alias, r#"{"key_id":"leak-me"}"#).await;
            assert_eq!(
                axum_status, 404,
                "Axum legacy {method} {alias} must be denied locally with 404"
            );
            assert_eq!(
                cf_status, 404,
                "Cloudflare legacy {method} {alias} must be denied locally with 404"
            );
            assert_eq!(
                axum_status, cf_status,
                "legacy {method} {alias} status must match across adapters"
            );
            assert_eq!(
                cf_status, spin_status,
                "legacy {method} {alias} status must match across adapters"
            );
            assert!(
                !axum_headers.contains_key("www-authenticate"),
                "Axum legacy {method} {alias} must not issue an admin auth challenge"
            );
            assert!(
                !cf_headers.contains_key("www-authenticate"),
                "Cloudflare legacy {method} {alias} must not issue an admin auth challenge"
            );
            assert!(
                !spin_headers.contains_key("www-authenticate"),
                "Spin legacy {method} {alias} must not issue an admin auth challenge"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_cache_purge_not_implemented_parity() {
    // The template cache is Fastly-backed, so the other three adapters answer 501 rather
    // than letting the path fall through to the publisher origin and 404 — a CMS purge
    // webhook needs to tell "not supported here" from "no such endpoint".
    let body = r#"{"scope":"all"}"#;

    let (axum_status, _) = axum_authorized_json("POST", "/_ts/admin/cache/purge", body).await;
    let (cf_status, _) = cf_authorized_json("POST", "/_ts/admin/cache/purge", body).await;
    let (spin_status, _) = spin_authorized_json("POST", "/_ts/admin/cache/purge", body).await;

    assert_eq!(axum_status, 501, "Axum must answer cache purge with 501");
    assert_eq!(
        cf_status, 501,
        "Cloudflare must answer cache purge with 501"
    );
    assert_eq!(spin_status, 501, "Spin must answer cache purge with 501");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_cache_purge_unauthenticated_parity() {
    // Guards the test above from passing for the wrong reason. Without credentials the
    // path must 401, which proves the 501s were reached through auth rather than being
    // the 401s of a probe that never arrived at a handler.
    let body = r#"{"scope":"all"}"#;

    let (axum_status, _) = axum_post_headers("/_ts/admin/cache/purge", body).await;
    let (cf_status, _) = cf_post_headers("/_ts/admin/cache/purge", body).await;
    let (spin_status, _) = spin_post_headers("/_ts/admin/cache/purge", body).await;

    for (adapter, status) in [
        ("Axum", axum_status),
        ("Cloudflare", cf_status),
        ("Spin", spin_status),
    ] {
        assert_eq!(
            status, 401,
            "{adapter} must require auth on the cache purge path"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_cache_purge_rejects_credential_forwarding_methods() {
    // The guard the Fastly route exists for, asserted cross-adapter: a method the route
    // does not claim falls through to the publisher with the Authorization header still
    // attached. Every method must be answered locally, never forwarded.
    for method in ["GET", "PUT", "PATCH", "DELETE", "OPTIONS", "HEAD"] {
        let (axum_status, _) = axum_authorized_json(method, "/_ts/admin/cache/purge", "").await;
        let (cf_status, _) = cf_authorized_json(method, "/_ts/admin/cache/purge", "").await;
        let (spin_status, _) = spin_authorized_json(method, "/_ts/admin/cache/purge", "").await;

        for (adapter, status) in [
            ("Axum", axum_status),
            ("Cloudflare", cf_status),
            ("Spin", spin_status),
        ] {
            assert_eq!(
                status, 501,
                "{adapter} must answer {method} locally; a fallthrough would ship the \
                 admin credential to the origin"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Production ingress on the Axum test server (EZ-23 criterion 13)
// ---------------------------------------------------------------------------

/// Environment variables that route reqwest's outbound requests through a proxy.
const PROXY_VARIABLES: [&str; 6] = [
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn axum_test_server_parity_rejects_9000_byte_target_with_414() {
    // Trusted Server keeps EdgeZero's default 8192-byte request-target limit,
    // so a 9000-byte target fails admission on every app before any route runs.
    let target = format!("/{}", "a".repeat(8999));
    assert_eq!(
        target.len(),
        9000,
        "should build a 9000-byte request target"
    );
    // Without a compiled-in version there is no synthesized `x-ts-version`,
    // and a bare router dispatch would pass the header check below.
    assert!(
        TS_GIT_VERSION.is_some(),
        "should build with a git version, so the 414 can prove the app policies ran"
    );

    let (axum_status, axum_headers) = axum_get(&target).await;
    let (cf_status, cf_headers) = cf_get(&target).await;
    let (spin_status, spin_headers) = spin_get(&target).await;

    for (adapter, status, headers) in [
        ("Axum", axum_status, axum_headers),
        ("Cloudflare", cf_status, cf_headers),
        ("Spin", spin_status, spin_headers),
    ] {
        assert_eq!(
            status, 414,
            "{adapter} should reject a 9000-byte request target with 414"
        );
        // The assembled app renders the rejection under its production
        // policies, so it carries Trusted Server's synthesized headers. A
        // bare router dispatch would answer 414 without them.
        assert_eq!(
            headers
                .get(HEADER_X_TS_VERSION)
                .and_then(|value| value.to_str().ok()),
            TS_GIT_VERSION,
            "{adapter} should add the synthesized x-ts-version to its 414"
        );
    }
}

#[test]
fn bodiless_get_with_unread_stream_reaches_origin_without_body() {
    // EdgeZero's Axum client honors the proxy variables, and so does the Axum
    // app's publisher client. Unset them for this test only, through the
    // harness's process-wide environment lock.
    temp_env::with_vars_unset(PROXY_VARIABLES, || {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("should build the test runtime")
            .block_on(assert_bodiless_get_reaches_origin_without_body());
    });
}

/// Forwards a bodiless GET whose inbound body is an unread stream and checks
/// that the origin received no body.
async fn assert_bodiless_get_reaches_origin_without_body() {
    let origin = RecordingOrigin::start().await;
    let mut settings = test_settings();
    settings.publisher.origin_url = format!("http://{}", origin.address);
    // No client goes in router state, so the publisher forward runs through
    // the outbound client EdgeZero's Axum listener builds for the request.
    let app = App::from_router::<AxumApp>(
        AxumApp::routes_with_settings(settings)
            .expect("should build the Axum router from parity test settings"),
        AXUM_PLATFORM,
    )
    .expect("should assemble the app with its production policies");
    let server = serve(app).await;

    // A chunked body that holds only its terminating chunk is bodiless, but
    // the listener learns that only by reading it, so the app receives the
    // body as an unread stream.
    let response = send_raw(
        server.address(),
        "GET / HTTP/1.1\r\nHost: test-publisher.example.com\r\n\
         Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n0\r\n\r\n",
    )
    .await;
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "should relay the origin's 200, got: {response}"
    );

    let records = origin.records();
    assert_eq!(records.len(), 1, "should reach the origin exactly once");
    let record = &records[0];
    assert_eq!(record.method, http::Method::GET, "should forward a GET");
    assert!(
        record.body.is_empty(),
        "should forward no request body, got {} bytes",
        record.body.len()
    );
    assert!(
        !record.headers.contains_key(http::header::TRANSFER_ENCODING),
        "should forward no Transfer-Encoding, got {:?}",
        record.headers.get(http::header::TRANSFER_ENCODING)
    );
    // EZ-1 allows a bodiless forward to carry `Content-Length: 0`, though it
    // should not, so the header must be absent or zero.
    let content_length = record.headers.get(http::header::CONTENT_LENGTH);
    assert!(
        content_length.is_none_or(|value| value == "0"),
        "should forward no Content-Length or `Content-Length: 0`, got {content_length:?}"
    );
    server
        .shutdown()
        .await
        .expect("should stop the Axum test server");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bodiless_get_with_a_forbidding_router_client_never_reaches_the_origin() {
    let origin = RecordingOrigin::start().await;
    let mut settings = test_settings();
    settings.publisher.origin_url = format!("http://{}", origin.address);
    let server = serve(Adapter::Axum.app(
        settings,
        HttpClient::with_client(ScriptedHttpClient::forbidding()),
    ))
    .await;

    // The forbidding script fails the forward wherever it ends, so the request
    // leaves only through the router-state client and never succeeds.

    let response = send_raw(
        server.address(),
        "GET / HTTP/1.1\r\nHost: test-publisher.example.com\r\n\
         Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n0\r\n\r\n",
    )
    .await;

    let status = response
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .expect("should answer with an HTTP status line");
    assert!(
        !(200..300).contains(&status),
        "should fail the forward inside the router-state client, got: {response}"
    );
    assert!(
        origin.records().is_empty(),
        "should never reach the loopback origin through another client"
    );
    server
        .shutdown()
        .await
        .expect("should stop the Axum test server");
}

/// What the loopback origin received for one request.
#[derive(Clone)]
struct OriginRecord {
    method: http::Method,
    headers: HeaderMap,
    body: bytes::Bytes,
}

/// A loopback origin that answers every request with 200 and records what it received.
struct RecordingOrigin {
    address: SocketAddr,
    records: Arc<Mutex<Vec<OriginRecord>>>,
    task: tokio::task::JoinHandle<()>,
}

impl RecordingOrigin {
    /// Binds `127.0.0.1:0` and starts serving.
    async fn start() -> Self {
        let records = Arc::new(Mutex::new(Vec::new()));
        let recorder = Arc::clone(&records);
        let app = axum::Router::new().fallback(move |request: axum::extract::Request| {
            let recorder = Arc::clone(&recorder);
            async move {
                let (parts, body) = request.into_parts();
                let body = axum::body::to_bytes(body, 1024 * 1024)
                    .await
                    .expect("should read the origin request body");
                recorder
                    .lock()
                    .expect("should lock the origin records")
                    .push(OriginRecord {
                        method: parts.method,
                        headers: parts.headers,
                        body,
                    });
                (
                    [(http::header::CONTENT_TYPE, "text/plain")],
                    "example origin",
                )
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("should bind the loopback origin");
        let address = listener
            .local_addr()
            .expect("should read the loopback origin address");
        let task = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("should serve the loopback origin");
        });
        Self {
            address,
            records,
            task,
        }
    }

    /// Returns every request received so far, in arrival order.
    fn records(&self) -> Vec<OriginRecord> {
        self.records
            .lock()
            .expect("should lock the origin records")
            .clone()
    }
}

impl Drop for RecordingOrigin {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Writes `request` to a fresh connection to `address` and returns everything the server sends
/// before it closes the connection.
async fn send_raw(address: SocketAddr, request: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("should connect to the Axum test server");
    stream
        .write_all(request.as_bytes())
        .await
        .expect("should write the raw request");
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut response))
        .await
        .expect("should close the connection promptly")
        .expect("should read the raw response");
    String::from_utf8_lossy(&response).into_owned()
}

fn routers_with_services(
    settings: Settings,
    services: trusted_server_core::platform::RuntimeServices,
) -> Vec<(&'static str, RouterService)> {
    vec![
        (
            "Axum",
            AxumApp::routes_with_settings_and_services(settings.clone(), services.clone())
                .expect("should build Axum routes"),
        ),
        (
            "Cloudflare",
            CloudflareApp::routes_with_settings_and_services(settings.clone(), services.clone())
                .expect("should build Cloudflare routes"),
        ),
        (
            "Spin",
            SpinApp::routes_with_settings_and_services(settings, services)
                .expect("should build Spin routes"),
        ),
    ]
}

mod asset_routes {
    use super::*;
    use edgezero_core::body::Body;
    use edgezero_core::outbound::OutboundCachePolicy;
    use http::{Method, StatusCode};
    use trusted_server_core::test_support::s3_sigv4_authorization;

    const ROUTES: &str = r#"
        [integrations.js_asset_proxy]
        enabled = true
        [[integrations.js_asset_proxy.assets]]
        path = "/assets/vendor.js"
        origin_url = "https://vendor.example.com/script.js"

        [[proxy.asset_routes]]
        prefix = "/"
        origin_url = "https://assets.example.com"
        [proxy.asset_routes.image_optimizer]
        enabled = false
        region = "us_east"
        profile_set = "unused"

        [[proxy.asset_routes]]
        prefix = "/private/"
        origin_url = "https://bucket.example.com:8443"
        path_pattern = "^/private/(.*)$"
        target_path = "/objects/$1"

        [proxy.asset_routes.auth]
        type = "s3_sigv4"
        region = "us-east-1"
        access_key_id = "example-id"
        secret_access_key = "example-secret"
        origin_query = "strip"

        [[cache.asset_rules]]
        id = "scripts"
        enabled = true
        path_globs = ["/assets/**/*.js"]
        fingerprint_style = "hex"
        visibility = "public"
        browser_ttl_seconds = 300
        edge_ttl_seconds = 600
        immutable = true
    "#;

    fn routers(
        client: &ScriptedHttpClient,
        clock: &TestClock,
    ) -> Vec<(&'static str, RouterService)> {
        routers_with_services(
            test_settings_with(ROUTES),
            nextjs_auction::services_with_outbound_client(client, clock),
        )
    }

    async fn send(
        router: &RouterService,
        method: Method,
        path: &str,
    ) -> edgezero_core::http::Response {
        let req = request_builder()
            .method(method)
            .uri(format!("https://test-publisher.example.com{path}"))
            .header("host", "test-publisher.example.com")
            .header("accept-encoding", "br, gzip")
            .body(Body::empty())
            .expect("should build asset request");
        router
            .clone()
            .oneshot(req)
            .await
            .expect("should dispatch request")
    }

    #[tokio::test]
    async fn streams_plain_assets_and_finalizes_cache_headers() {
        let clock = TestClock::new();
        let client = ScriptedHttpClient::new(&clock);
        for (adapter, router) in routers(&client, &clock) {
            let polls = Arc::new(AtomicUsize::new(0));
            client.respond_to(
                Method::GET,
                "https://assets.example.com/assets/app.0123abcd.js?v=1",
                ScriptedReply::status(StatusCode::OK)
                    .header("set-cookie", "origin=1")
                    .header("clear-site-data", "\"*\"")
                    .header("strict-transport-security", "max-age=1")
                    .header("cache-control", "no-store")
                    .chunks(vec!["first".into(), "second".into()])
                    .counting_body_polls(&polls),
            );
            let response = send(&router, Method::GET, "/assets/app.0123abcd.js?v=1").await;
            assert_eq!(response.status(), 200, "{adapter} should proxy the asset");
            assert!(
                response.body().is_stream(),
                "{adapter} should retain the stream"
            );
            assert_eq!(
                polls.load(Ordering::SeqCst),
                0,
                "{adapter} should not read ahead"
            );
            let sent = client.requests();
            let origin = sent.last().expect("should send an asset request");
            assert_eq!(
                origin.headers.contains_key("accept-encoding"),
                adapter != "Cloudflare",
                "{adapter} should forward only the client's encoding preference"
            );
            let headers = response.headers();
            for name in ["set-cookie", "clear-site-data", "strict-transport-security"] {
                assert!(!headers.contains_key(name), "{adapter} should strip {name}");
            }
            if adapter == "Cloudflare" {
                assert_eq!(headers["cloudflare-cdn-cache-control"], "max-age=600");
                assert_eq!(headers["cache-control"], "public, max-age=300, immutable");
            } else {
                assert_eq!(
                    headers["cache-control"],
                    "public, max-age=300, s-maxage=600, immutable"
                );
            }
            let bytes = response
                .into_body()
                .into_bytes_bounded(32)
                .await
                .expect("should read stream");
            assert_eq!(
                bytes, "firstsecond",
                "{adapter} should preserve both chunks"
            );
        }
    }

    #[tokio::test]
    async fn signs_the_final_origin_request_and_bypasses_cache_for_head() {
        let clock = TestClock::new();
        let client = ScriptedHttpClient::new(&clock);
        for (adapter, router) in routers(&client, &clock) {
            for method in [Method::GET, Method::HEAD] {
                let before = client.requests().len();
                client.respond_to(
                    method.clone(),
                    "https://bucket.example.com:8443/objects/a%20b.jpg",
                    ScriptedReply::status(StatusCode::OK)
                        .header("content-length", "3")
                        .header("cache-control", "private")
                        .body("raw"),
                );
                let response = send(&router, method.clone(), "/private/a%20b.jpg?drop=1").await;
                assert_eq!(
                    response.status(),
                    200,
                    "{adapter} should use the longer prefix"
                );
                assert_eq!(response.headers()["content-length"], "3");
                assert_eq!(response.headers()["cache-control"], "private");
                let requests = client.requests();
                assert_eq!(requests.len(), before + 1, "{adapter} should not preflight");
                let req = &requests[before];
                assert_eq!(req.method, method);
                assert_eq!(req.host_authority, "bucket.example.com:8443");
                assert_eq!(
                    req.uri
                        .path_and_query()
                        .expect("should have a path")
                        .as_str(),
                    "/objects/a%20b.jpg"
                );
                let expected = s3_sigv4_authorization(
                    &method,
                    &req.host_authority,
                    req.uri.path(),
                    req.headers["x-amz-date"]
                        .to_str()
                        .expect("should have a signing date"),
                    "us-east-1",
                    "example-id",
                    "example-secret",
                )
                .expect("should recompute the signature");
                assert_eq!(
                    req.headers["authorization"], expected,
                    "{adapter} should sign the sent request"
                );
                let bytes = response
                    .into_body()
                    .into_bytes_bounded(3)
                    .await
                    .expect("should read body");
                if method == Method::HEAD {
                    assert_eq!(req.cache_policy, OutboundCachePolicy::Bypass);
                    assert!(bytes.is_empty(), "{adapter} HEAD should have no body");
                } else {
                    assert_eq!(req.cache_policy, OutboundCachePolicy::PlatformDefault);
                    assert_eq!(bytes, "raw");
                }
            }
        }
    }

    #[tokio::test]
    async fn catch_all_respects_local_routes_and_non_asset_methods() {
        let clock = TestClock::new();
        let client = ScriptedHttpClient::new(&clock);
        for (adapter, router) in routers(&client, &clock) {
            let before = client.requests().len();
            let js = send(&router, Method::GET, "/static/tsjs=tsjs-unified.js").await;
            assert_eq!(js.status(), 200, "{adapter} should serve local JS");
            assert_eq!(
                client.requests().len(),
                before,
                "{adapter} should not proxy local JS"
            );
            client.respond_to(
                Method::GET,
                "https://vendor.example.com/script.js",
                ScriptedReply::status(StatusCode::OK).body("vendor"),
            );
            let vendor = send(&router, Method::GET, "/assets/vendor.js").await;
            assert_eq!(
                vendor.status(),
                200,
                "{adapter} should prefer the integration route"
            );
            client.respond_to(
                Method::POST,
                "https://origin.test-publisher.example.com/assets/upload",
                ScriptedReply::status(StatusCode::NO_CONTENT),
            );
            let post = send(&router, Method::POST, "/assets/upload").await;
            assert_eq!(
                post.status(),
                204,
                "{adapter} should send POST to the publisher"
            );
            client.respond_to(
                Method::GET,
                "https://assets.example.com/assets/unavailable",
                ScriptedReply::error(EdgeError::bad_gateway("example transport failure")),
            );
            let failure = send(&router, Method::GET, "/assets/unavailable").await;
            assert_eq!(
                failure.status(),
                502,
                "{adapter} should handle asset errors locally"
            );
            assert_eq!(failure.headers()["cache-control"], "no-store, private");
        }
    }

    #[test]
    fn startup_rejects_enabled_image_optimizer_by_prefix() {
        let settings = test_settings_with(
            r#"
            [[proxy.asset_routes]]
            prefix = "/photos/"
            origin_url = "https://assets.example.com"
            [proxy.asset_routes.image_optimizer]
            region = "us_east"
            profile_set = "photos"
            [image_optimizer.profile_sets.photos]
            default_profile = "default"
            [image_optimizer.profile_sets.photos.profiles]
            default = "width=640"
        "#,
        );
        for (adapter, result) in [
            ("Axum", AxumApp::routes_with_settings(settings.clone())),
            (
                "Cloudflare",
                CloudflareApp::routes_with_settings(settings.clone()),
            ),
            ("Spin", SpinApp::routes_with_settings(settings)),
        ] {
            let error = result
                .err()
                .expect("should reject Image Optimizer")
                .current_context()
                .to_string();
            assert!(
                error.contains("/photos/") && error.contains("image_optimizer"),
                "{adapter} should identify the unsupported route: {error}"
            );
        }
    }
}

/// A known non-regulated location permits the fixture's server-side auction.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adapter_buffers_nextjs_auction_output() {
    let client = nextjs_auction::NextJsAuctionOrigin::default();
    let settings = nextjs_auction::settings();
    let services = nextjs_auction::services(&client);
    let routers = [
        (
            "Axum",
            AxumApp::routes_with_settings_and_services(settings.clone(), services.clone()),
        ),
        (
            "Cloudflare",
            CloudflareApp::routes_with_settings_and_services(settings.clone(), services.clone()),
        ),
        (
            "Spin",
            SpinApp::routes_with_settings_and_services(settings, services),
        ),
    ];
    let mut expected_html = None;
    for (adapter, router) in routers {
        // Reset per adapter so each count is independently meaningful rather
        // than a running total that a positional assertion cannot distinguish.
        client.reset_auction_requests();
        let request = request_builder()
            .method("GET")
            .uri("https://test-publisher.example.com/article")
            .header("host", "test-publisher.example.com")
            .header("accept", "text/html")
            .body(edgezero_core::body::Body::empty())
            .expect("should build publisher navigation");
        let response = router
            .expect("should build router with fixed services")
            .oneshot(request)
            .await
            .expect("should serve publisher navigation");
        assert_eq!(
            response.status(),
            200,
            "{adapter} should serve fixture HTML"
        );
        let body = response
            .into_body()
            .into_bytes()
            .expect("should buffer adapter output");
        let html = String::from_utf8(body.to_vec()).expect("should emit UTF-8 HTML");
        assert_eq!(
            client.auction_requests(),
            1,
            "{adapter} should dispatch exactly one auction"
        );
        let document = scraper::Html::parse_document(&html);
        let scripts = scraper::Selector::parse("script").expect("should parse script selector");
        let payload: String = document
            .select(&scripts)
            .filter_map(|script| {
                let text: String = script.text().collect();
                let array = text
                    .strip_prefix("self.__next_f.push(")?
                    .strip_suffix(')')?;
                let push: serde_json::Value =
                    serde_json::from_str(array).expect("should retain valid Flight push JSON");
                Some(
                    push[1]
                        .as_str()
                        .expect("should retain Flight string payload")
                        .to_owned(),
                )
            })
            .collect();
        assert_eq!(
            payload,
            nextjs_auction::expected_rewritten_flight_payload(),
            "{adapter} should rewrite the URL and T length while preserving complete payload bytes"
        );
        assert!(
            !html.contains("origin.test-publisher.example.com/app"),
            "{adapter} should remove the origin URL"
        );
        let first = html
            .find("self.__next_f.push")
            .expect("should retain first RSC script");
        let between = html
            .find("window.between=true")
            .expect("should retain intervening script");
        let last = html
            .rfind("self.__next_f.push")
            .expect("should retain last RSC script");
        assert!(
            first < between && between < last,
            "{adapter} should preserve script order"
        );
        let bids = html
            .find("var b=JSON.parse(")
            .expect("should inject auction bids");
        let suffix = html.find("<p>suffix</p>").expect("should retain suffix");
        let close = html
            .rfind("</body>")
            .expect("should retain structural close");
        assert!(
            suffix < bids && bids < close,
            "{adapter} should inject bids at the structural body close"
        );
        assert!(
            html.contains("fixture-creative"),
            "{adapter} should include deterministic auction creative"
        );
        assert!(
            html[bids..].ends_with("</script></body></html>"),
            "{adapter} should place bid markup immediately before the body close"
        );
        assert!(
            !html.contains("__ts_rsc_") && !html.contains("<!--ts-inline-body-close-"),
            "{adapter} should not leak placeholders: {html}"
        );
        // Cross-adapter agreement only. The bytes that matter — the reconstructed
        // Flight payload with its recomputed T length, script order, and the
        // body-close tail — are pinned absolutely above, so a shared-core
        // regression is caught there rather than here.
        if let Some(expected) = &expected_html {
            assert_eq!(
                &html, expected,
                "{adapter} should match the complete buffered Axum HTML"
            );
        } else {
            expected_html = Some(html);
        }
    }
}

/// Scripted publisher origin and EOF lookup for the HTML finalization parity case.
///
/// Every request queues its own answer as the script records it: the lookup
/// approves or fails, and every other request gets the example document.
struct TerminalFixtureOrigin {
    clock: TestClock,
    client: ScriptedHttpClient,
    lookup_calls: Arc<AtomicUsize>,
    saw_range: Arc<AtomicUsize>,
}

impl TerminalFixtureOrigin {
    fn new(fail_lookup: bool) -> Self {
        let clock = TestClock::new();
        let script = ScriptedHttpClient::new(&clock);
        let rearm = script.clone();
        let lookup_calls = Arc::new(AtomicUsize::new(0));
        let saw_range = Arc::new(AtomicUsize::new(0));
        let (lookups, ranges) = (Arc::clone(&lookup_calls), Arc::clone(&saw_range));
        let client = script.with_request_observer(move |request| {
            let uri = request.uri.to_string();
            if request.uri.host() == Some("lookup.example.com") {
                let payload: serde_json::Value = serde_json::from_slice(&request.body)
                    .expect("should encode completed-document metadata");
                assert_eq!(
                    payload["complete"], true,
                    "should observe the EOF sentinel before I/O"
                );
                assert_eq!(
                    payload["sha256"]
                        .as_str()
                        .expect("should hash transformed HTML")
                        .len(),
                    64,
                    "should send a complete digest"
                );
                lookups.fetch_add(1, Ordering::SeqCst);
                let reply = if fail_lookup {
                    ScriptedReply::error(EdgeError::bad_gateway("example lookup failure"))
                } else {
                    ScriptedReply::status(http::StatusCode::OK)
                        .header("content-type", "text/plain")
                        .header("cache-control", "public, max-age=60")
                        .body("EXAMPLE_APPROVED")
                };
                rearm.respond_to(request.method.clone(), &uri, reply);
            } else {
                if request.headers.contains_key(http::header::RANGE) {
                    ranges.fetch_add(1, Ordering::SeqCst);
                }
                rearm.respond_to(
                    request.method.clone(),
                    &uri,
                    ScriptedReply::status(http::StatusCode::OK)
                        .header("content-type", "text/html")
                        .header("cache-control", "public, max-age=60")
                        .body("<!doctype html><html><head></head><body><p>EXAMPLE_UNSIGNED</p></body></html><!--example-document-eof-->"),
                );
            }
        });
        Self {
            clock,
            client,
            lookup_calls,
            saw_range,
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asynchronous_html_finalization_and_privacy_match_host_adapters() {
    let mut disabled_output = None;
    for case in ["disabled", "failed", "success"] {
        let enabled = case != "disabled";
        let mut settings = test_settings();
        settings.publisher.allow_async_html_finish = enabled;
        settings.integrations.insert_config("html_finalization_fixture", &serde_json::json!({
        "enabled": enabled, "lookup_url": format!("https://lookup.example.com/{case}"), "transport_timeout_ms": 1000,
    })).expect("should enable the fictional terminal consumer");
        let client = TerminalFixtureOrigin::new(case == "failed");
        let services = nextjs_auction::services_with_outbound_client(&client.client, &client.clock);
        let routers = [
            (
                "Axum",
                AxumApp::routes_with_settings_and_services(settings.clone(), services.clone()),
            ),
            (
                "Cloudflare",
                CloudflareApp::routes_with_settings_and_services(
                    settings.clone(),
                    services.clone(),
                ),
            ),
            (
                "Spin",
                SpinApp::routes_with_settings_and_services(settings, services),
            ),
        ];
        let mut expected = None;
        for (adapter, router) in routers {
            client.lookup_calls.store(0, Ordering::SeqCst);
            client.saw_range.store(0, Ordering::SeqCst);
            let request = request_builder()
                .method("GET")
                .uri("https://test-publisher.example.com/article")
                .header("host", "test-publisher.example.com")
                .header("accept", "text/html");
            let request = if enabled {
                request.header(http::header::RANGE, "bytes=0-10")
            } else {
                request
            }
            .body(edgezero_core::body::Body::empty())
            .expect("should build an example navigation");
            let response = router
                .expect("should build fixture routes")
                .oneshot(request)
                .await
                .expect("should serve finalized HTML");
            assert_eq!(
                response.status(),
                200,
                "{adapter} should preserve the origin status"
            );
            if enabled {
                assert_eq!(
                    client.saw_range.load(Ordering::SeqCst),
                    0,
                    "{adapter} should strip Range before origin when async EOF is enabled"
                );
                assert_eq!(
                    response
                        .headers()
                        .get("cache-control")
                        .expect("should set terminal privacy"),
                    "no-store, private",
                    "{adapter} should prevent downstream caching"
                );
            } else {
                assert_ne!(
                    response
                        .headers()
                        .get("cache-control")
                        .expect("should preserve the ordinary cache policy"),
                    "no-store, private",
                    "{adapter} should not apply EOF privacy to the inactive fixture"
                );
            }
            let body = response
                .into_body()
                .into_bytes_bounded(1024 * 1024)
                .await
                .expect("should drain finalized HTML");
            assert!(
                String::from_utf8_lossy(&body).contains(if case == "success" {
                    "EXAMPLE_FINALIZED"
                } else {
                    "EXAMPLE_UNSIGNED"
                }),
                "{adapter} should select the correct EOF result for {case}"
            );
            if case != "success" {
                assert!(
                    !String::from_utf8_lossy(&body).contains("EXAMPLE_FINALIZED"),
                    "{adapter} should not emit a finalized marker for {case}"
                );
            }
            if case == "failed" {
                assert_eq!(
                    &body,
                    disabled_output
                        .as_ref()
                        .expect("should have the disabled baseline"),
                    "{adapter} should preserve the exact baseline after failed EOF I/O"
                );
            }
            assert_eq!(
                client.lookup_calls.load(Ordering::SeqCst),
                usize::from(enabled),
                "{adapter} should call EOF lookup only for enabled work in {case}"
            );
            if let Some(expected) = &expected {
                assert_eq!(
                    &body, expected,
                    "{adapter} should produce identical terminal HTML"
                );
            } else {
                expected = Some(body);
            }
        }
        if case == "disabled" {
            disabled_output = expected;
        }
    }
}

/// A TCF v2 `euconsent-v2` cookie that grants Purpose 1.
///
/// The test server has no geo source, so the jurisdiction is unknown and the
/// server-side auction needs Purpose 1. The construction matches the
/// integration suite's consent cookie, which lives in another test binary.
fn tcf_purpose_one_cookie() -> String {
    let mut bits = [0_u8; 29];
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("should have a current fixture clock")
        .as_millis()
        / 100;
    for (offset, width, value) in [
        (0, 6, 2),
        (6, 36, now),
        (42, 36, now),
        (108, 6, 4),
        (114, 6, 13),
        (152, 1, 1),
    ] {
        for index in 0..width {
            if value & (1 << (width - index - 1)) != 0 {
                bits[(offset + index) / 8] |= 1 << (7 - (offset + index) % 8);
            }
        }
    }
    format!(
        "euconsent-v2={}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bits)
    )
}

/// Only Fastly sends Tinybird telemetry: the other adapters keep the no-op
/// sink, so an auction with Tinybird enabled makes no Events API request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn axum_cloudflare_and_spin_send_no_telemetry() {
    let mut settings = nextjs_auction::settings();
    settings.tinybird.enabled = true;
    settings.tinybird.api_host = "api.tinybird.example.com".to_owned();
    settings.tinybird.auction_token_secret = Some(trusted_server_core::redacted::Redacted::new(
        "example-append-token".to_owned(),
    ));

    for (name, adapter) in [
        ("Axum", Adapter::Axum),
        ("Cloudflare", Adapter::Cloudflare),
        ("Spin", Adapter::Spin),
    ] {
        let scripted = ScriptedHttpClient::new(&TestClock::new());
        let server = serve(adapter.app(settings.clone(), scripted.http_client())).await;

        let response = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("should build the test HTTP client")
            .post(format!("http://{}/auction", server.address()))
            .header("cookie", tcf_purpose_one_cookie())
            .header("content-type", "application/json")
            .body(
                serde_json::json!({
                    "adUnits": [{
                        "code": "fixture-slot",
                        "mediaTypes": { "banner": { "sizes": [[300, 250]] } }
                    }]
                })
                .to_string(),
            )
            .send()
            .await
            .expect("should answer the auction");
        let status = response.status().as_u16();
        let body: serde_json::Value = response
            .json()
            .await
            .expect("should answer with the auction's JSON");
        server
            .shutdown()
            .await
            .expect("should stop the Axum test server");

        assert_eq!(status, 200, "{name} should complete the auction");
        assert_eq!(
            body["ext"]["orchestrator"]["providers"], 1,
            "{name} should run the auction, which emits its telemetry rows: {body}"
        );
        let requested: Vec<String> = scripted
            .requests()
            .iter()
            .map(|request| request.uri.to_string())
            .collect();
        assert!(
            !requested.iter().any(|uri| uri.contains("tinybird")),
            "{name} should send no Tinybird request: {requested:?}"
        );
    }
}

#[allow(clippy::panic)]
#[cfg(test)]
mod trace_parity {
    use std::net::IpAddr;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use async_trait::async_trait;
    use bytes::Bytes;
    use edgezero_core::ingress::{
        CapturedTarget, HeaderFidelity, InboundOrigin, OriginSource, Preservation, RequestIngress,
        TargetUnavailable,
    };
    use edgezero_core::key_value_store::{KvError, KvPage};
    use error_stack::Report;
    use http::{Method, StatusCode, header};
    use trusted_server_core::auction::telemetry::{AuctionEventBatch, AuctionTelemetrySink};
    use trusted_server_core::error::TrustedServerError;
    use trusted_server_core::platform::{
        ClientInfo, GeoInfo, HttpClient, PlatformConfigStore, PlatformError, PlatformGeo,
        PlatformKvStore, PlatformSecretStore, RuntimeServices, StoreId, StoreName,
        UnavailableKvStore,
    };
    use trusted_server_core::redacted::Redacted;
    use trusted_server_core::settings::TrustedForwarderConfig;
    use trusted_server_core::trace::TraceTerminalResponse;

    use super::*;

    /// Platform services that fail the test when a trace or forwarder request reaches them.
    ///
    /// Its outbound client is a forbid-mode script, which fails each request instead of
    /// panicking. Each test checks [`ForbiddenLifecycle::script`] at its end, so the test
    /// fails if any outbound request was sent.
    struct ForbiddenLifecycle {
        outbound: ScriptedHttpClient,
    }

    impl ForbiddenLifecycle {
        fn new() -> Self {
            Self {
                outbound: ScriptedHttpClient::forbidding(),
            }
        }

        fn outbound_client(&self) -> HttpClient {
            self.outbound.http_client()
        }

        /// Returns a handle on the script that records every outbound request.
        fn script(&self) -> ScriptedHttpClient {
            self.outbound.clone()
        }
    }

    #[async_trait(?Send)]
    impl PlatformConfigStore for ForbiddenLifecycle {
        fn get(&self, _store: &StoreName, _key: &str) -> Result<String, Report<PlatformError>> {
            panic!("should not read trace config per request");
        }
        async fn put(
            &self,
            _store: &StoreId,
            _key: &str,
            _value: &str,
        ) -> Result<(), Report<PlatformError>> {
            panic!("should not write trace config");
        }
        async fn delete(&self, _store: &StoreId, _key: &str) -> Result<(), Report<PlatformError>> {
            panic!("should not delete trace config");
        }
    }
    #[async_trait(?Send)]
    impl PlatformSecretStore for ForbiddenLifecycle {
        fn get_bytes(
            &self,
            _store: &StoreName,
            _key: &str,
        ) -> Result<Vec<u8>, Report<PlatformError>> {
            panic!("should not read trace secrets");
        }
        async fn create(
            &self,
            _store: &StoreId,
            _key: &str,
            _value: &str,
        ) -> Result<(), Report<PlatformError>> {
            panic!("should not write trace secrets");
        }
        async fn delete(&self, _store: &StoreId, _key: &str) -> Result<(), Report<PlatformError>> {
            panic!("should not delete trace secrets");
        }
    }
    #[async_trait(?Send)]
    impl PlatformKvStore for ForbiddenLifecycle {
        async fn get_bytes(&self, _key: &str) -> Result<Option<Bytes>, KvError> {
            panic!("should not read trace identity");
        }
        async fn put_bytes(&self, _key: &str, _value: Bytes) -> Result<(), KvError> {
            panic!("should not write trace identity");
        }
        async fn put_bytes_with_ttl(
            &self,
            _key: &str,
            _value: Bytes,
            _ttl: Duration,
        ) -> Result<(), KvError> {
            panic!("should not refresh trace identity");
        }
        async fn delete(&self, _key: &str) -> Result<(), KvError> {
            panic!("should not delete trace identity");
        }
        async fn list_keys_page(
            &self,
            _prefix: &str,
            _cursor: Option<&str>,
            _limit: usize,
        ) -> Result<KvPage, KvError> {
            panic!("should not enumerate trace identity");
        }
    }
    #[async_trait(?Send)]
    impl AuctionTelemetrySink for ForbiddenLifecycle {
        fn is_enabled(&self) -> bool {
            panic!("should not inspect trace auction telemetry");
        }
        async fn emit_auction_events(
            &self,
            _services: &RuntimeServices,
            _batch: AuctionEventBatch,
        ) -> Result<(), Report<TrustedServerError>> {
            panic!("should not emit trace auction telemetry");
        }
    }
    struct CountingGeo(Arc<AtomicUsize>);
    impl PlatformGeo for CountingGeo {
        fn lookup(&self, ip: Option<IpAddr>) -> Result<Option<GeoInfo>, Report<PlatformError>> {
            assert_eq!(
                ip,
                Some(
                    "192.0.2.99"
                        .parse()
                        .expect("should parse injected example IP")
                ),
                "should use injected trusted client metadata"
            );
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(Some(GeoInfo {
                city: None,
                country: "GB".to_owned(),
                continent: None,
                coordinates: None,
                metro_code: None,
                region: Some("EX".to_owned()),
                asn: Some(64512),
            }))
        }
    }

    /// Trace routers for each adapter over shared forbidden-lifecycle services, with the
    /// script that records their outbound requests.
    type ForbiddenRouters = (Vec<(&'static str, RouterService)>, ScriptedHttpClient);

    fn routers(
        enabled: bool,
        auth_pattern: Option<&str>,
        calls: Arc<AtomicUsize>,
    ) -> ForbiddenRouters {
        routers_with_client(
            enabled,
            auth_pattern,
            calls,
            Some(
                "192.0.2.99"
                    .parse()
                    .expect("should parse injected client IP"),
            ),
        )
    }

    fn routers_with_client(
        enabled: bool,
        auth_pattern: Option<&str>,
        calls: Arc<AtomicUsize>,
        client_ip: Option<IpAddr>,
    ) -> ForbiddenRouters {
        let mut settings = test_settings();
        settings
            .integrations
            .insert_config(
                "gpt_diagnostics",
                &serde_json::json!({"enabled":true,"trace_page_enabled":enabled}),
            )
            .expect("should insert trace settings");
        if let Some(pattern) = auth_pattern {
            settings.handlers.insert(0,serde_json::from_value(serde_json::json!({"path":pattern,"username":"example-user","password":"example-password"})).expect("should insert trace auth rule"));
        }
        let forbidden = Arc::new(ForbiddenLifecycle::new());
        let script = forbidden.script();
        let services = RuntimeServices::builder()
            .config_store(forbidden.clone())
            .secret_store(forbidden.clone())
            .kv_store(forbidden.clone())
            .outbound_client(forbidden.outbound_client())
            .clock(TestClock::new().monotonic_clock())
            .auction_telemetry_sink(forbidden)
            .geo(Arc::new(CountingGeo(calls)))
            .client_info(ClientInfo {
                client_ip,
                ..ClientInfo::default()
            })
            .build();
        (routers_with_services(settings, services), script)
    }

    #[tokio::test]
    async fn operational_probes_do_not_poll_runtime_services() {
        let calls = Arc::new(AtomicUsize::new(0));
        let (adapters, outbound) = routers(true, None, Arc::clone(&calls));
        for (adapter, router) in adapters {
            let before = calls.load(Ordering::SeqCst);
            for method in ["GET", "HEAD"] {
                for path in ["/health", "/ready"] {
                    let response = RouterService::oneshot(
                        &router,
                        request_builder()
                            .method(method)
                            .uri(path)
                            .body(edgezero_core::body::Body::empty())
                            .expect("should build operational request"),
                    )
                    .await
                    .expect("should serve operational request");
                    assert_eq!(
                        response.status(),
                        StatusCode::OK,
                        "{adapter} should stay ready with unusable request-time services"
                    );
                }
            }
            assert_eq!(
                calls.load(Ordering::SeqCst),
                before,
                "{adapter} probes should skip geo and other forbidden services"
            );
            outbound.assert_no_requests();
            let response = RouterService::oneshot(
                &router,
                request_builder()
                    .uri("/_ts/trace")
                    .body(edgezero_core::body::Body::empty())
                    .expect("should build service control"),
            )
            .await
            .expect("should serve trace control");
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "should serve the positive wiring control"
            );
            assert_eq!(
                calls.load(Ordering::SeqCst),
                before + 1,
                "should prove injected services reached the adapter"
            );
        }
    }

    #[tokio::test]
    async fn trace_dispatch_parity_missing_client_ip_skips_geo() {
        let calls = Arc::new(AtomicUsize::new(0));
        let (adapters, outbound) = routers_with_client(true, None, Arc::clone(&calls), None);
        for (adapter, router) in adapters {
            let response = RouterService::oneshot(
                &router,
                request_builder()
                    .uri("/_ts/trace")
                    .body(edgezero_core::body::Body::empty())
                    .expect("should build missing-IP setup"),
            )
            .await
            .expect("should render setup without optional facts");
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "{adapter} should render missing optional facts"
            );
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "should not synthesize a geo lookup without trusted client IP"
        );
        outbound.assert_no_requests();
    }

    #[tokio::test]
    async fn trace_dispatch_parity_auth_precedes_flags_aliases_and_methods_without_services() {
        let calls = Arc::new(AtomicUsize::new(0));
        for enabled in [false, true] {
            for (pattern, path, expected) in [
                (Some("^/"), "/%5Fts/trace", StatusCode::UNAUTHORIZED),
                (
                    Some("^/_ts"),
                    "/%5Fts/trace",
                    if enabled {
                        StatusCode::BAD_REQUEST
                    } else {
                        StatusCode::NOT_FOUND
                    },
                ),
                (Some("^/_ts"), "/_ts/trace/extra", StatusCode::UNAUTHORIZED),
                (
                    None,
                    "/_ts/trace",
                    if enabled {
                        StatusCode::METHOD_NOT_ALLOWED
                    } else {
                        StatusCode::NOT_FOUND
                    },
                ),
            ] {
                let (adapters, outbound) = routers(enabled, pattern, Arc::clone(&calls));
                for (adapter, router) in adapters {
                    let request = request_builder()
                        .method("EXAMPLE-METHOD")
                        .uri(path)
                        .body(edgezero_core::body::Body::empty())
                        .expect("should build extension method");
                    let response = router
                        .oneshot(request)
                        .await
                        .expect("should reject locally");
                    assert_eq!(
                        response.status(),
                        expected,
                        "{adapter} should apply auth then flag/path/method"
                    );
                    assert!(
                        response
                            .extensions()
                            .get::<TraceTerminalResponse>()
                            .is_some(),
                        "{adapter} should retain terminal marker"
                    );
                    assert_eq!(
                        response.headers()[header::CACHE_CONTROL],
                        "no-store, private",
                        "{adapter} should keep trace errors private"
                    );
                    assert!(
                        !response.headers().contains_key(header::SET_COOKIE),
                        "{adapter} should not write rejected cookies"
                    );
                }
                outbound.assert_no_requests();
            }
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "should never lookup denied metadata"
        );
    }

    #[tokio::test]
    async fn trace_dispatch_parity_read_only_setup_and_verified_assets() {
        let calls = Arc::new(AtomicUsize::new(0));
        let (adapters, outbound) = routers(true, None, Arc::clone(&calls));
        for (adapter, router) in adapters {
            for (method, path, expected_calls) in [
                (Method::HEAD, "/_ts/trace", 0),
                (Method::GET, "/_ts/trace/state", 0),
                (Method::GET, "/_ts/trace/assets/v1.js", 0),
                (Method::GET, "/_ts/trace/assets/v1.css", 0),
                (Method::GET, "/_ts/trace", 1),
            ] {
                calls.store(0, Ordering::SeqCst);
                let head = method == Method::HEAD;
                let request = request_builder()
                    .method(method)
                    .uri(path)
                    .header("cookie", "__Host-ts-console=1")
                    .header("cf-connecting-ip", "203.0.113.22")
                    .header("spin-client-addr", "203.0.113.33:1234")
                    .body(edgezero_core::body::Body::empty())
                    .expect("should build local read");
                let response = RouterService::oneshot(&router, request)
                    .await
                    .expect("should serve local read");
                assert_eq!(
                    response.status(),
                    StatusCode::OK,
                    "{adapter} should serve local route"
                );
                assert_eq!(
                    calls.load(Ordering::SeqCst),
                    expected_calls,
                    "{adapter} should fetch metadata only for GET setup"
                );
                assert!(
                    !response.headers().contains_key(header::SET_COOKIE),
                    "{adapter} should not refresh cookies"
                );
                let headers = response.headers().clone();
                let bytes = response
                    .into_body()
                    .into_bytes()
                    .expect("should buffer trace response");
                if head {
                    assert!(bytes.is_empty(), "{adapter} should remove HEAD body");
                } else if path == "/_ts/trace" {
                    let html = String::from_utf8(bytes.to_vec()).expect("should render UTF8 setup");
                    assert!(
                        html.contains("192.0.2.0/24"),
                        "{adapter} should prefer injected client metadata"
                    );
                    assert!(
                        !html.contains("192.0.2.99"),
                        "{adapter} should redact full client IP"
                    );
                    assert!(
                        html.contains("64512"),
                        "{adapter} should project populated ASN"
                    );
                } else if path.contains("/assets/") {
                    assert_eq!(
                        headers[header::CACHE_CONTROL],
                        "public, max-age=31536000, immutable",
                        "{adapter} should cache unprotected fixed bytes"
                    );
                    assert_eq!(
                        bytes.as_ref(),
                        trusted_server_js_asset(path),
                        "{adapter} should serve actual verified build bytes"
                    );
                } else {
                    assert_eq!(
                        bytes.as_ref(),
                        br#"{"observed_active":true}"#,
                        "{adapter} should return boolean state only"
                    );
                }
            }
        }
        outbound.assert_no_requests();
    }

    fn trusted_server_js_asset(path: &str) -> &'static [u8] {
        trusted_server_js::trace_assets::trace_asset(path)
            .expect("should locate verified fixed asset")
            .bytes
    }

    #[tokio::test]
    async fn trace_dispatch_parity_stream_actions_preserve_cookie_policy_and_separate_state() {
        let calls = Arc::new(AtomicUsize::new(0));
        let (adapters, outbound) = routers(true, None, Arc::clone(&calls));
        for (adapter, router) in adapters {
            for action in ["enable", "end"] {
                let mut request = request_builder()
                    .method("POST")
                    .uri(format!("https://publisher.example.com/_ts/trace/{action}"))
                    .header("host", "publisher.example.com")
                    .header("origin", "https://publisher.example.com")
                    .header("sec-fetch-site", "same-origin")
                    .header("x-ts-trace-action", action)
                    .header("cookie", "__Host-ts-console=1, unrelated=value")
                    .body(edgezero_core::body::Body::from_external_stream(
                        futures_trace_empty_stream(),
                    ))
                    .expect("should build no-content-type streamed action");
                request.extensions_mut().insert(RequestIngress::new(
                    CapturedTarget::Unavailable(TargetUnavailable::NotExposed),
                    Some(
                        InboundOrigin::parse(
                            "https",
                            "publisher.example.com",
                            OriginSource::RuntimeUri,
                        )
                        .expect("should freeze trusted origin"),
                    ),
                    HeaderFidelity::default(),
                ));
                let response = RouterService::oneshot(&router, request)
                    .await
                    .expect("should request local mutation");
                assert_eq!(
                    response.status(),
                    StatusCode::OK,
                    "{adapter} should accept explicit empty streamed action independently of cookie ambiguity"
                );
                let cookies: Vec<_> = response
                    .headers()
                    .get_all(header::SET_COOKIE)
                    .iter()
                    .collect();
                assert_eq!(
                    cookies.len(),
                    1,
                    "{adapter} should emit exactly one action cookie"
                );
                let expected = if action == "enable" {
                    "__Host-ts-console=1; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=1800"
                } else {
                    "__Host-ts-console=; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=0"
                };
                assert_eq!(
                    cookies[0], expected,
                    "{adapter} should reuse the shared cookie policy"
                );
                assert_eq!(
                    response
                        .into_body()
                        .into_bytes()
                        .expect("should buffer mutation response")
                        .as_ref(),
                    br#"{"mutation_requested":true}"#,
                    "{adapter} should report requested mutation only"
                );
                let state = RouterService::oneshot(
                    &router,
                    request_builder()
                        .uri("/_ts/trace/state")
                        .header("cookie", "__Host-ts-console=1, unrelated=value")
                        .body(edgezero_core::body::Body::empty())
                        .expect("should build separate state observation"),
                )
                .await
                .expect("should observe separate state");
                assert_eq!(
                    state
                        .into_body()
                        .into_bytes()
                        .expect("should buffer state")
                        .as_ref(),
                    br#"{"observed_active":false}"#,
                    "{adapter} should not infer accepted browser cookie mutation"
                );
            }
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "should not lookup metadata for actions or state"
        );
        outbound.assert_no_requests();
    }

    const FORWARDER_HEADER: &str = "x-example-forwarder-key";
    const FORWARDER_SECRET: &str = "fictional-forwarder-secret-0123456789";
    const PUBLIC_ORIGIN: &str = "https://test-publisher.example.com:8443";
    const TRANSPORT_AUTHORITY: &str = "upstream.example.com:8080";

    fn forwarder_settings() -> Settings {
        let mut settings = test_settings();
        settings.trusted_forwarder = Some(TrustedForwarderConfig {
            auth_header: FORWARDER_HEADER.to_owned(),
            shared_secret: Redacted::new(FORWARDER_SECRET.to_owned()),
        });
        settings
            .integrations
            .insert_config(
                "gpt_diagnostics",
                &serde_json::json!({"enabled":true,"trace_page_enabled":true}),
            )
            .expect("should enable forwarded trace routes");
        settings
    }

    fn forwarded_request(path: &str) -> http::Request<edgezero_core::body::Body> {
        let mut request = request_builder()
            .method(Method::POST)
            .uri(format!("http://{TRANSPORT_AUTHORITY}{path}"))
            .header(header::HOST, TRANSPORT_AUTHORITY)
            .header(header::ORIGIN, PUBLIC_ORIGIN)
            .header(FORWARDER_HEADER, FORWARDER_SECRET)
            .header("x-ts-forwarder-auth", "fictional-default-header-canary")
            .header("x-forwarded-host", "test-publisher.example.com:8443")
            .header("x-forwarded-proto", "https")
            .header("sec-fetch-site", "same-origin")
            .header("x-ts-trace-action", "enable")
            .body(edgezero_core::body::Body::empty())
            .expect("should build an authenticated forwarded request");
        request.extensions_mut().insert(RequestIngress::new(
            CapturedTarget::Unavailable(TargetUnavailable::NotExposed),
            Some(
                InboundOrigin::parse("http", TRANSPORT_AUTHORITY, OriginSource::RuntimeUri)
                    .expect("should freeze internal transport origin"),
            ),
            HeaderFidelity::default(),
        ));
        request
    }

    fn forwarder_trace_routers(settings: Settings) -> ForbiddenRouters {
        let forbidden = Arc::new(ForbiddenLifecycle::new());
        let script = forbidden.script();
        let services = RuntimeServices::builder()
            .config_store(forbidden.clone())
            .secret_store(forbidden.clone())
            .kv_store(forbidden.clone())
            .outbound_client(forbidden.outbound_client())
            .clock(TestClock::new().monotonic_clock())
            .auction_telemetry_sink(forbidden)
            .geo(Arc::new(CountingGeo(Arc::new(AtomicUsize::new(0)))))
            .client_info(ClientInfo::default())
            .build();
        (routers_with_services(settings, services), script)
    }

    #[tokio::test]
    async fn trusted_forwarder_parity_trace_actions_use_public_origin() {
        let (adapters, outbound) = forwarder_trace_routers(forwarder_settings());
        for (adapter, router) in adapters {
            for action in ["enable", "end"] {
                let mut request = forwarded_request(&format!("/_ts/trace/{action}"));
                request.headers_mut().insert(
                    "x-ts-trace-action",
                    http::HeaderValue::from_str(action).expect("should set action control"),
                );
                let response = RouterService::oneshot(&router, request)
                    .await
                    .expect("should dispatch public-origin action");
                assert_eq!(
                    response.status(),
                    StatusCode::OK,
                    "{adapter} should accept {action} over internal HTTP transport"
                );
                let cookies: Vec<_> = response
                    .headers()
                    .get_all(header::SET_COOKIE)
                    .iter()
                    .collect();
                let expected = if action == "enable" {
                    "__Host-ts-console=1; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=1800"
                } else {
                    "__Host-ts-console=; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=0"
                };
                assert_eq!(cookies.len(), 1, "{adapter} should issue one action cookie");
                assert_eq!(
                    cookies[0], expected,
                    "{adapter} should preserve the secure host-only policy"
                );
                assert_eq!(
                    response.headers()[header::CACHE_CONTROL],
                    "no-store, private",
                    "{adapter} should keep mutations private"
                );
                assert_eq!(
                    response
                        .into_body()
                        .into_bytes()
                        .expect("should collect action response")
                        .as_ref(),
                    br#"{"mutation_requested":true}"#,
                    "{adapter} should confirm requested mutation"
                );
            }
        }
        outbound.assert_no_requests();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn trusted_forwarder_axum_boundary_requires_transport_binding() {
        let outbound = ScriptedHttpClient::forbidding();
        let router = AxumApp::routes_with_settings_and_outbound_client(
            forwarder_settings(),
            HttpClient::with_client(outbound.clone()),
        )
        .expect("should build native Axum forwarded routes");
        let executor = AxumOutboundExecutor::new();
        for duplicate in [false, true] {
            let request = forwarded_request("/_ts/trace/enable");
            let (mut parts, _) = request.into_parts();
            // Without the private binding from a real HTTP listener, the SDK
            // must leave transport origin unavailable even for an absolute URI.
            // Every request on the Axum test server carries that binding, so
            // this case converts through the SDK's public request converter.
            parts.extensions.remove::<RequestIngress>();
            if duplicate {
                parts.headers.append(
                    FORWARDER_HEADER,
                    http::HeaderValue::from_static(FORWARDER_SECRET),
                );
            }
            let request = into_core_request(
                AxumRequest::from_parts(parts, AxumBody::empty()),
                executor.handle(),
            )
            .await
            .expect("should convert the native Axum request");
            let response = RouterService::oneshot(&router, request)
                .await
                .expect("should dispatch forwarded action");
            assert_eq!(
                response.status(),
                StatusCode::FORBIDDEN,
                "should not infer trusted transport from forwarding metadata or URI"
            );
            assert!(
                !response.headers().contains_key(header::SET_COOKIE),
                "should not mutate cookies without transport binding"
            );
        }
        outbound.assert_no_requests();
    }

    #[tokio::test]
    async fn trusted_forwarder_parity_rejects_untrusted_and_ambiguous_actions() {
        let (adapters, outbound) = forwarder_trace_routers(forwarder_settings());
        for (adapter, router) in adapters {
            for case in [
                "missing-auth",
                "wrong-auth",
                "duplicate-auth",
                "foreign-host",
                "duplicate-host",
                "foreign-origin",
                "missing-origin",
                "duplicate-origin",
                "query",
                "transport-host-mismatch",
            ] {
                let mut request = forwarded_request(if case == "query" {
                    "/_ts/trace/enable?example=1"
                } else {
                    "/_ts/trace/enable"
                });
                let headers = request.headers_mut();
                match case {
                    "missing-auth" => {
                        headers.remove(FORWARDER_HEADER);
                    }
                    "wrong-auth" => {
                        headers.insert(
                            FORWARDER_HEADER,
                            http::HeaderValue::from_static("fictional-wrong-forwarder-secret"),
                        );
                    }
                    "duplicate-auth" => {
                        headers.append(
                            FORWARDER_HEADER,
                            http::HeaderValue::from_static(FORWARDER_SECRET),
                        );
                    }
                    "foreign-host" => {
                        headers.insert(
                            "x-forwarded-host",
                            http::HeaderValue::from_static("foreign.example.com:8443"),
                        );
                    }
                    "duplicate-host" => {
                        headers.append(
                            "x-forwarded-host",
                            http::HeaderValue::from_static("test-publisher.example.com:8443"),
                        );
                    }
                    "foreign-origin" => {
                        headers.insert(
                            header::ORIGIN,
                            http::HeaderValue::from_static("https://foreign.example.com:8443"),
                        );
                    }
                    "missing-origin" => {
                        headers.remove(header::ORIGIN);
                    }
                    "duplicate-origin" => {
                        headers.append(
                            header::ORIGIN,
                            http::HeaderValue::from_static(PUBLIC_ORIGIN),
                        );
                    }
                    "transport-host-mismatch" => {
                        headers.insert(
                            header::HOST,
                            http::HeaderValue::from_static("other-upstream.example.com:8080"),
                        );
                    }
                    _ => {}
                }
                let response = RouterService::oneshot(&router, request)
                    .await
                    .expect("should reject action locally");
                assert_eq!(
                    response.status(),
                    StatusCode::FORBIDDEN,
                    "{adapter} should reject {case}"
                );
                assert!(
                    !response.headers().contains_key(header::SET_COOKIE),
                    "{adapter} should not mutate rejected action cookies for {case}"
                );
                assert!(
                    response
                        .extensions()
                        .get::<TraceTerminalResponse>()
                        .is_some(),
                    "{adapter} should terminate {case} before ordinary services"
                );
            }
        }
        outbound.assert_no_requests();
    }

    #[tokio::test]
    async fn trusted_forwarder_parity_default_config_keeps_transport_authority() {
        let mut settings = forwarder_settings();
        settings.trusted_forwarder = None;
        let (adapters, outbound) = forwarder_trace_routers(settings);
        for (adapter, router) in adapters {
            for origin in [PUBLIC_ORIGIN, "http://upstream.example.com:8080"] {
                let mut request = forwarded_request("/_ts/trace/enable");
                request.headers_mut().insert(
                    header::ORIGIN,
                    http::HeaderValue::from_str(origin).expect("should supply browser origin"),
                );
                let response = RouterService::oneshot(&router, request)
                    .await
                    .expect("should dispatch with default trust policy");
                assert_eq!(
                    response.status(),
                    if origin == PUBLIC_ORIGIN {
                        StatusCode::FORBIDDEN
                    } else {
                        StatusCode::OK
                    },
                    "{adapter} should authorize only immutable transport without configured trust"
                );
            }
        }
        outbound.assert_no_requests();
    }

    #[tokio::test]
    async fn trusted_forwarder_parity_preserves_cookie_fidelity() {
        let (adapters, outbound) = forwarder_trace_routers(forwarder_settings());
        for (adapter, router) in adapters {
            for (preservation, expected) in [
                (Preservation::Unknown, false),
                (Preservation::Preserved, true),
            ] {
                let mut request = forwarded_request("/_ts/trace/state");
                *request.method_mut() = Method::GET;
                request.headers_mut().insert(
                    header::COOKIE,
                    http::HeaderValue::from_str("__Host-ts-console=1; unrelated=\u{fffd}")
                        .expect("should supply runtime-visible cookie marker"),
                );
                request.extensions_mut().insert(RequestIngress::new(
                    CapturedTarget::Unavailable(TargetUnavailable::NotExposed),
                    Some(
                        InboundOrigin::parse("http", TRANSPORT_AUTHORITY, OriginSource::RuntimeUri)
                            .expect("should retain transport origin"),
                    ),
                    HeaderFidelity::new(
                        preservation,
                        preservation,
                        Preservation::Unknown,
                        Preservation::Unavailable,
                    ),
                ));
                let response = RouterService::oneshot(&router, request)
                    .await
                    .expect("should observe forwarded cookie state");
                assert_eq!(
                    response.status(),
                    StatusCode::OK,
                    "{adapter} should serve read-only state"
                );
                assert!(
                    !response.headers().contains_key(header::SET_COOKIE),
                    "{adapter} should not refresh observed cookies"
                );
                let state: serde_json::Value = serde_json::from_slice(
                    &response
                        .into_body()
                        .into_bytes()
                        .expect("should buffer state"),
                )
                .expect("should parse state");
                assert_eq!(
                    state,
                    serde_json::json!({"observed_active":expected}),
                    "{adapter} should preserve {preservation:?} cookie octets evidence"
                );
            }
        }
        outbound.assert_no_requests();
    }

    /// Geo lookup that knows no location.
    struct NoGeo;

    impl PlatformGeo for NoGeo {
        fn lookup(&self, _ip: Option<IpAddr>) -> Result<Option<GeoInfo>, Report<PlatformError>> {
            Ok(None)
        }
    }

    #[tokio::test]
    async fn trusted_forwarder_parity_proxy_strips_credentials_and_retains_backend_targets() {
        let forbidden = Arc::new(ForbiddenLifecycle::new());
        // The publisher origin and the Lockr leg both reach this script. Every
        // origin request queues the Next.js page for itself as it is recorded,
        // and the vendor answers once per adapter.
        let clock = TestClock::new();
        let script = ScriptedHttpClient::new(&clock);
        let rearm = script.clone();
        let upstream = script.with_request_observer(move |request| {
            if request.uri.host() == Some(nextjs_auction::ORIGIN_HOST) {
                rearm.respond_to(
                    request.method.clone(),
                    &request.uri.to_string(),
                    ScriptedReply::status(StatusCode::OK)
                        .header("content-type", "text/html")
                        .body(nextjs_auction::origin_html()),
                );
            }
        });
        for _ in 0..3 {
            upstream.respond_to(
                Method::GET,
                "https://vendor.example.com/example",
                ScriptedReply::status(StatusCode::OK)
                    .header("content-type", "application/json")
                    .body(serde_json::json!({"example":true}).to_string()),
            );
        }
        let origin_requests = || {
            upstream
                .requests()
                .into_iter()
                .filter(|request| request.uri.host() == Some(nextjs_auction::ORIGIN_HOST))
                .collect::<Vec<_>>()
        };
        let vendor_requests = || {
            upstream
                .requests()
                .into_iter()
                .filter(|request| request.uri.host() == Some("vendor.example.com"))
                .collect::<Vec<_>>()
        };
        let services = RuntimeServices::builder()
            .config_store(forbidden.clone())
            .secret_store(forbidden)
            .kv_store(Arc::new(UnavailableKvStore))
            .outbound_client(upstream.http_client())
            .clock(clock.monotonic_clock())
            .geo(Arc::new(NoGeo))
            .client_info(ClientInfo::default())
            .build();
        let mut settings = forwarder_settings();
        settings
            .integrations
            .insert_config(
                "nextjs",
                &serde_json::json!({"enabled":true,"rewrite_attributes":["href","link","url"]}),
            )
            .expect("should enable public URL rewriting");
        settings.integrations.insert_config("lockr", &serde_json::json!({"enabled":true,"app_id":"fictional-app","api_endpoint":"https://vendor.example.com","sdk_url":"https://vendor.example.com/sdk.js"})).expect("should configure fictional integration upstream");
        for (adapter, router) in routers_with_services(settings, services) {
            let origin_sent = origin_requests().len();
            let vendor_sent = vendor_requests().len();
            for (method, path, target) in [
                (
                    Method::GET,
                    "/article",
                    "https://origin.test-publisher.example.com/article",
                ),
                (
                    Method::PATCH,
                    "/article",
                    "https://origin.test-publisher.example.com/article",
                ),
                (
                    Method::GET,
                    "/integrations/lockr/api/example",
                    "https://vendor.example.com/example",
                ),
            ] {
                let mut request = forwarded_request(path);
                *request.method_mut() = method.clone();
                request
                    .headers_mut()
                    .insert(header::ACCEPT, http::HeaderValue::from_static("text/html"));
                let response = RouterService::oneshot(&router, request)
                    .await
                    .expect("should serve forwarded proxy request");
                assert_eq!(
                    response.status(),
                    StatusCode::OK,
                    "{adapter} should serve {method} {path}"
                );
                let body = response
                    .into_body()
                    .into_bytes()
                    .expect("should buffer proxied response");
                if path == "/article" && method == Method::GET {
                    let html = String::from_utf8(body.to_vec()).expect("should serve HTML");
                    let document = scraper::Html::parse_document(&html);
                    let scripts =
                        scraper::Selector::parse("script").expect("should select Flight scripts");
                    let payload: String = document
                        .select(&scripts)
                        .filter_map(|script| {
                            let text: String = script.text().collect();
                            let array = text
                                .strip_prefix("self.__next_f.push(")?
                                .strip_suffix(')')?;
                            let value: serde_json::Value =
                                serde_json::from_str(array).expect("should preserve Flight JSON");
                            Some(
                                value[1]
                                    .as_str()
                                    .expect("should retain Flight data")
                                    .to_owned(),
                            )
                        })
                        .collect();
                    assert!(
                        payload.contains("https://test-publisher.example.com:8443/app"),
                        "{adapter} should generate public HTTPS URLs retaining :8443: {payload}"
                    );
                    assert!(
                        !payload.contains(TRANSPORT_AUTHORITY),
                        "{adapter} should not generate internal transport URLs"
                    );
                }
                let (actual_target, headers) = if path.starts_with("/integrations/") {
                    let request = vendor_requests()
                        .pop()
                        .expect("should reach the integration upstream");
                    (request.uri.to_string(), request.headers)
                } else {
                    let request = origin_requests()
                        .pop()
                        .expect("should reach configured upstream");
                    (request.uri.to_string(), request.headers)
                };
                assert_eq!(
                    actual_target, target,
                    "{adapter} should keep configured backend target for {method} {path}"
                );
                for name in [FORWARDER_HEADER, "x-ts-forwarder-auth"] {
                    assert!(
                        !headers.contains_key(name),
                        "{adapter} should strip {name} on {method} {path}"
                    );
                }
                assert!(
                    !headers.values().any(|value| value
                        .as_bytes()
                        .windows(FORWARDER_SECRET.len())
                        .any(|part| part == FORWARDER_SECRET.as_bytes())),
                    "{adapter} should never forward the credential under another header"
                );
            }
            assert_eq!(
                (
                    origin_requests().len() - origin_sent,
                    vendor_requests().len() - vendor_sent
                ),
                (2, 1),
                "{adapter} should dispatch exactly the two publisher and one integration requests"
            );
            for method in [Method::GET, Method::PUT, Method::DELETE, Method::OPTIONS] {
                let mut request = forwarded_request("/_ts/trace/enable");
                *request.method_mut() = method.clone();
                let response = RouterService::oneshot(&router, request)
                    .await
                    .expect("should reject unsupported action verb");
                assert_eq!(
                    response.status(),
                    StatusCode::METHOD_NOT_ALLOWED,
                    "{adapter} should terminate {method} trace action locally"
                );
                assert!(
                    !response.headers().contains_key(header::SET_COOKIE),
                    "{adapter} should not mutate rejected cookies"
                );
            }
            assert_eq!(
                (
                    origin_requests().len() - origin_sent,
                    vendor_requests().len() - vendor_sent
                ),
                (2, 1),
                "{adapter} should keep forwarding credentials away from all upstreams on trace early returns"
            );
        }
    }

    fn futures_trace_empty_stream() -> impl futures::Stream<Item = Result<Bytes, std::io::Error>> {
        futures::stream::iter([Ok(Bytes::new()), Ok(Bytes::new())])
    }
}

#[tokio::test]
async fn operational_probes_bypass_auth_and_response_overrides() {
    let mut value = serde_json::to_value(test_settings()).expect("should serialize settings");
    value["handlers"][0]["path"] = serde_json::json!("^/");
    let mut settings =
        Settings::from_json_value(value).expect("should build catch-all auth settings");
    for (name, value) in [
        ("Cache-Control", "public, max-age=3600"),
        ("Content-Type", "application/json"),
        ("Set-Cookie", "fictional=value"),
        ("WWW-Authenticate", "Basic realm=fictional"),
    ] {
        settings
            .response_headers
            .insert(name.to_string(), value.to_string());
    }
    for router in [
        AxumApp::routes_with_settings(settings.clone()).expect("should build Axum router"),
        CloudflareApp::routes_with_settings(settings.clone()).expect("should build Worker router"),
        SpinApp::routes_with_settings(settings.clone()).expect("should build Spin router"),
    ] {
        for method in ["GET", "HEAD"] {
            for (path, expected) in [("/health?probe=1", "ok"), ("/ready?probe=1", "ready")] {
                let response = router
                    .clone()
                    .oneshot(
                        request_builder()
                            .method(method)
                            .uri(path)
                            .body(edgezero_core::body::Body::empty())
                            .expect("should build probe request"),
                    )
                    .await
                    .expect("should serve probe");
                assert_eq!(
                    response.status().as_u16(),
                    200,
                    "should serve anonymous {method} {path}"
                );
                assert_eq!(
                    response.headers()["cache-control"],
                    "no-store",
                    "should prevent probe caching"
                );
                assert_eq!(
                    response.headers()["content-type"],
                    "text/plain",
                    "should preserve probe content type"
                );
                for header in ["set-cookie", "www-authenticate"] {
                    assert!(
                        !response.headers().contains_key(header),
                        "should omit {header}"
                    );
                }
                let body = response
                    .into_body()
                    .into_bytes()
                    .expect("should read probe body");
                assert_eq!(
                    body.as_ref(),
                    if method == "HEAD" {
                        b""
                    } else {
                        expected.as_bytes()
                    },
                    "should serve exact probe bytes"
                );
            }
        }
        for path in ["/protected", "/health/", "/ready/", "/health/nested"] {
            let response = router
                .clone()
                .oneshot(
                    request_builder()
                        .uri(path)
                        .body(edgezero_core::body::Body::empty())
                        .expect("should build protected request"),
                )
                .await
                .expect("should serve protected route");
            assert_eq!(
                response.status().as_u16(),
                401,
                "should preserve ordinary authentication on {path}"
            );
        }
    }
}

#[cfg(test)]
mod proxy_disclosure_parity {
    use edgezero_core::outbound::OutboundCachePolicy;
    use http::{StatusCode, header};
    use trusted_server_core::http_util::compute_encrypted_sha256_token;
    use trusted_server_core::proxy_policy::ProxyIdentityEndpoint;
    use trusted_server_core::test_support::scripted_client::RecordedRequest;

    use super::*;

    /// The creative origin's answer for each path, as a dynamic origin would give it.
    fn policy_reply(path: &str) -> ScriptedReply {
        if path == "/transport-error" {
            return ScriptedReply::error(EdgeError::bad_gateway("example transport failure"));
        }
        let reply = |status| {
            ScriptedReply::status(status)
                .header("cache-control", "public, max-age=300")
                .header("etag", "origin-validator")
                .header("set-cookie", "origin_state=forbidden")
                .header("access-control-allow-origin", "*")
        };
        let found = |location: &str| reply(StatusCode::FOUND).header("location", location);
        match path {
            "/events/error-chain" => found("https://cdn.example.com/transport-error"),
            "/events/malformed" => reply(StatusCode::OK)
                .header("content-type", "text/html")
                .header("content-encoding", "gzip"),
            "/events/first" => found("https://measurement.example.com/events/second?ts-ec=old"),
            "/ambiguous" => {
                found("https://measurement.example.com/%2e/events/impression.gif?ts-ec=old")
            }
            "/start" => found("https://measurement.example.com/events/impression.gif"),
            "/loop" => found("https://cdn.example.com/loop?ts-ec=echoed"),
            _ => reply(StatusCode::OK),
        }
        .body("origin-body")
    }

    /// A scripted creative origin that answers every request by its path.
    ///
    /// Each request queues its own reply as the script records it, so the
    /// record holds every hop's URI, cache policy, and headers.
    fn policy_origin() -> (ScriptedHttpClient, TestClock) {
        let clock = TestClock::new();
        let script = ScriptedHttpClient::new(&clock);
        let rearm = script.clone();
        let origin = script.with_request_observer(move |request| {
            rearm.respond_to(
                request.method.clone(),
                &request.uri.to_string(),
                policy_reply(request.uri.path()),
            );
        });
        (origin, clock)
    }

    fn last_hop(origin: &ScriptedHttpClient) -> RecordedRequest {
        origin
            .requests()
            .pop()
            .expect("should reach actual origin transport")
    }

    fn settings() -> Settings {
        let mut settings = test_settings();
        settings.proxy.identity_endpoints = vec![ProxyIdentityEndpoint {
            id: "impression".to_owned(),
            origin: "https://measurement.example.com".to_owned(),
            path_exact: Some("/events/impression.gif".to_owned()),
            path_prefix: None,
        }];
        settings
            .proxy
            .identity_endpoints
            .push(ProxyIdentityEndpoint {
                id: "event-family".to_owned(),
                origin: "https://measurement.example.com".to_owned(),
                path_exact: None,
                path_prefix: Some("/events/".to_owned()),
            });
        settings
            .response_headers
            .insert("cache-control".to_owned(), "public, max-age=600".to_owned());
        settings
            .response_headers
            .insert("etag".to_owned(), "late-validator".to_owned());
        settings
    }

    fn signed(settings: &Settings, target: &str) -> String {
        let token = compute_encrypted_sha256_token(settings, target);
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("tsurl", target)
            .append_pair("tstoken", &token)
            .finish();
        format!("https://test-publisher.example.com/first-party/proxy?{query}")
    }

    fn routers(
        settings: &Settings,
        (origin, clock): &(ScriptedHttpClient, TestClock),
    ) -> Vec<(&'static str, RouterService)> {
        let services = nextjs_auction::services_with_outbound_client(origin, clock);
        vec![
            (
                "Axum",
                AxumApp::routes_with_settings_and_services(settings.clone(), services.clone())
                    .expect("should build Axum policy routes"),
            ),
            (
                "Cloudflare",
                CloudflareApp::routes_with_settings_and_services(
                    settings.clone(),
                    services.clone(),
                )
                .expect("should build Cloudflare policy routes"),
            ),
            (
                "Spin",
                SpinApp::routes_with_settings_and_services(settings.clone(), services)
                    .expect("should build Spin policy routes"),
            ),
        ]
    }

    #[tokio::test]
    async fn proxy_policy_routes_deliver_authorized_identity_and_reassert_terminal_privacy() {
        let settings = settings();
        let origin = policy_origin();
        let endpoint = "https://measurement.example.com/events/impression.gif";
        for (adapter, router) in routers(&settings, &origin) {
            for (prefix, gpc) in [("a", false), ("b", false), ("c", true)] {
                let identity = format!("{}.Ab1234", prefix.repeat(64));
                assert!(
                    trusted_server_core::ec::is_valid_ec_id(&identity),
                    "should use a canonical reader cookie"
                );
                let mut request = request_builder()
                    .method("GET")
                    .uri(signed(&settings, endpoint))
                    .header(header::COOKIE, format!("ts-ec={identity}; us_privacy=1YNN"))
                    .header(header::USER_AGENT, "ExampleBrowser/1.0")
                    .header(header::REFERER, "https://publisher.example.com/private")
                    .header("sec-gpc", if gpc { "1" } else { "0" })
                    .body(edgezero_core::body::Body::empty())
                    .expect("should build actual policy request");
                request.headers_mut().insert(
                    "x-ts-ec",
                    http::HeaderValue::from_static("untrusted-header"),
                );
                let response = RouterService::oneshot(&router, request)
                    .await
                    .expect("should execute real named proxy route");
                assert_eq!(
                    response.status(),
                    StatusCode::OK,
                    "{adapter} should deliver event even without authorized EC"
                );
                assert_eq!(
                    response
                        .headers()
                        .get(header::CACHE_CONTROL)
                        .expect("should set private cache policy"),
                    "no-store, private",
                    "{adapter} should retain privacy after operator headers"
                );
                for name in [header::ETAG, header::ACCESS_CONTROL_ALLOW_ORIGIN] {
                    assert!(
                        !response.headers().contains_key(&name),
                        "{adapter} should strip {name} from the creative response"
                    );
                }
                let cookies: Vec<_> = response
                    .headers()
                    .get_all(header::SET_COOKIE)
                    .iter()
                    .map(|value| value.to_str().expect("should return an ASCII cookie"))
                    .collect();
                // Axum finalizes EC withdrawal on this named route.
                // The Cloudflare and Spin proxy handlers only filter origin headers.
                if gpc && adapter == "Axum" {
                    assert_eq!(
                        cookies,
                        [
                            "ts-ec=; Domain=.test-publisher.example.com; Path=/; Secure; SameSite=Lax; Max-Age=0; HttpOnly"
                        ],
                        "{adapter} should only expire the reader's first-party EC on withdrawal"
                    );
                } else {
                    assert!(
                        cookies.is_empty(),
                        "{adapter} should strip the origin cookie"
                    );
                }
                let hop = last_hop(&origin.0);
                let expected = if gpc {
                    endpoint.to_owned()
                } else {
                    format!("{endpoint}?ts-ec={identity}")
                };
                assert_eq!(
                    hop.uri.to_string(),
                    expected,
                    "{adapter} should use canonical request-specific disclosure"
                );
                assert_eq!(
                    hop.cache_policy,
                    OutboundCachePolicy::Bypass,
                    "{adapter} should bypass cache even without EC"
                );
                assert!(
                    !hop.headers.contains_key(header::REFERER),
                    "{adapter} should withhold page context"
                );
                assert_eq!(
                    hop.headers
                        .get(header::USER_AGENT)
                        .expect("should set fixed UA"),
                    "TrustedServer/1.0"
                );
            }
        }
    }

    #[tokio::test]
    async fn proxy_policy_routes_apply_later_hop_policy_and_private_errors() {
        let settings = settings();
        let origin = policy_origin();
        for (adapter, router) in routers(&settings, &origin) {
            let identity = format!("{}.Ab1234", "a".repeat(64));
            let request = request_builder()
                .uri(signed(&settings, "https://cdn.example.com/start"))
                .header(header::COOKIE, format!("ts-ec={identity}; us_privacy=1YNN"))
                .body(edgezero_core::body::Body::empty())
                .expect("should build redirect request");
            let response = RouterService::oneshot(&router, request)
                .await
                .expect("should route redirected event");
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "{adapter} should follow authorized redirect"
            );
            {
                let last = last_hop(&origin.0);
                assert_eq!(
                    last.uri.to_string(),
                    format!(
                        "https://measurement.example.com/events/impression.gif?ts-ec={identity}"
                    ),
                    "{adapter} should classify the later hop"
                );
            }
            for href in [signed(&settings, "https://cdn.example.com/loop"), "https://test-publisher.example.com/first-party/proxy?tsurl=https%3A%2F%2Fcdn.example.com&token=invalid".to_owned()] {
                let request = request_builder().uri(href).body(edgezero_core::body::Body::empty()).expect("should build terminal request");
                let response = RouterService::oneshot(&router, request).await.expect("should finalize proxy error");
                assert_eq!(response.status(), StatusCode::BAD_GATEWAY, "{adapter} should reject terminal redirects and bad signatures");
                assert!(!response.headers().contains_key(header::LOCATION), "{adapter} should not expose terminal Location");
                assert_eq!(response.headers().get(header::CACHE_CONTROL).expect("should mark error private"), "no-store, private", "{adapter} should protect error after middleware");
                assert!(!response.headers().contains_key(header::ETAG), "{adapter} should not restore error validators");
            }
        }
    }
    fn reader_request(
        settings: &Settings,
        target: &str,
    ) -> http::Request<edgezero_core::body::Body> {
        request_builder()
            .uri(signed(settings, target))
            .header(
                header::COOKIE,
                format!("ts-ec={}.Ab1234; us_privacy=1YNN", "a".repeat(64)),
            )
            .body(edgezero_core::body::Body::empty())
            .expect("should build canonical reader request")
    }

    #[tokio::test]
    async fn proxy_policy_event_failures_remain_private_through_adapter_finalization() {
        let settings = settings();
        let origin = policy_origin();
        for (adapter, router) in routers(&settings, &origin) {
            for path in ["error-chain", "malformed"] {
                let response = RouterService::oneshot(
                    &router,
                    reader_request(
                        &settings,
                        &format!("https://measurement.example.com/events/{path}"),
                    ),
                )
                .await
                .expect("should convert event failure at the real adapter boundary");
                assert_eq!(
                    response.status(),
                    StatusCode::BAD_GATEWAY,
                    "{adapter} should preserve event failure status for {path}"
                );
                assert_eq!(
                    response
                        .headers()
                        .get(header::CACHE_CONTROL)
                        .expect("should retain event error privacy"),
                    "no-store, private"
                );
                assert!(
                    !response.headers().contains_key(header::ETAG),
                    "{adapter} should remove late error validators"
                );
            }
        }
    }

    #[tokio::test]
    async fn proxy_policy_event_redirects_and_ambiguous_paths_keep_cache_safety() {
        let settings = settings();
        let origin = policy_origin();
        for (adapter, router) in routers(&settings, &origin) {
            for target in [
                "https://measurement.example.com/events/first",
                "https://cdn.example.com/ambiguous",
            ] {
                let response = RouterService::oneshot(&router, reader_request(&settings, target))
                    .await
                    .expect("should dispatch redirect chain");
                assert_eq!(
                    response.status(),
                    StatusCode::OK,
                    "{adapter} should deliver the resolved event"
                );
                let last = last_hop(&origin.0);
                if target.contains("ambiguous") {
                    assert_eq!(
                        last.uri.to_string(),
                        "https://measurement.example.com/events/impression.gif",
                        "{adapter} should withhold identity from ambiguous raw Location"
                    );
                } else {
                    assert_eq!(
                        last.uri.to_string(),
                        format!(
                            "https://measurement.example.com/events/second?ts-ec={}.Ab1234",
                            "a".repeat(64)
                        ),
                        "{adapter} should replace echoed identity for the next allowed event"
                    );
                }
                assert_eq!(
                    last.cache_policy,
                    OutboundCachePolicy::Bypass,
                    "{adapter} should keep known event dispatch uncached even when identity is withheld"
                );
                assert_eq!(
                    response
                        .headers()
                        .get(header::CACHE_CONTROL)
                        .expect("should retain event privacy"),
                    "no-store, private"
                );
            }
        }
    }

    #[tokio::test]
    async fn proxy_policy_old_signed_url_obeys_removed_identity_rule() {
        let mut settings = settings();
        settings
            .proxy
            .prepare_runtime()
            .expect("should compile the original live grant");
        let target = "https://measurement.example.com/events/impression.gif";
        let href = signed(&settings, target);
        let mut revoked = settings.clone();
        revoked.proxy.identity_endpoints.clear();
        let origin = policy_origin();
        for (adapter, router) in routers(&revoked, &origin) {
            let request = request_builder()
                .uri(&href)
                .header(
                    header::COOKIE,
                    format!("ts-ec={}.Ab1234; us_privacy=1YNN", "a".repeat(64)),
                )
                .body(edgezero_core::body::Body::empty())
                .expect("should reuse the already signed URL");
            let response = RouterService::oneshot(&router, request)
                .await
                .expect("should evaluate current policy for an old token");
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                last_hop(&origin.0).uri.to_string(),
                target,
                "{adapter} should not retain a stale compiled grant"
            );
        }
    }
}
