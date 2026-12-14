use std::sync::Arc;

use async_trait::async_trait;
use edgezero_core::context::RequestContext;
use edgezero_core::error::EdgeError;
use edgezero_core::http::{HeaderValue, Response};
use edgezero_core::middleware::{Middleware, Next};
use trusted_server_core::auth::enforce_basic_auth;
use trusted_server_core::constants::HEADER_X_GEO_INFO_AVAILABLE;
use trusted_server_core::error::{handler_error_response, http_error};
use trusted_server_core::geo::remove_geo_detail_headers;
use trusted_server_core::http_util::sanitize_trusted_client_ip_headers;
use trusted_server_core::settings::Settings;

// ---------------------------------------------------------------------------
// SanitizeRequestMiddleware
// ---------------------------------------------------------------------------

/// Outermost middleware: strips the configured client-IP trust headers from the
/// request before any inner middleware or handler observes them.
///
/// Must stay the first middleware registered in [`crate::app`]. Registering
/// another middleware ahead of it would re-expose the shared-secret
/// authentication header to request handling. Trace metadata consumes these
/// headers in the pre-dispatch hook; ordinary request handling removes them so
/// a shared configuration cannot leak the secret into publisher or integration
/// request handling.
pub struct SanitizeRequestMiddleware {
    settings: Arc<Settings>,
}

impl SanitizeRequestMiddleware {
    /// Creates a new [`SanitizeRequestMiddleware`] with the given settings.
    #[must_use]
    pub fn new(settings: Arc<Settings>) -> Self {
        Self { settings }
    }
}

#[async_trait(?Send)]
impl Middleware for SanitizeRequestMiddleware {
    async fn handle(&self, mut ctx: RequestContext, next: Next<'_>) -> Result<Response, EdgeError> {
        sanitize_trusted_client_ip_headers(
            ctx.parts_mut(),
            self.settings.trusted_client_ip.as_ref(),
        );
        next.run(ctx).await
    }
}

// ---------------------------------------------------------------------------
// FinalizeResponseMiddleware
// ---------------------------------------------------------------------------

/// Response-finalization middleware: injects all standard TS response headers.
///
/// Spin does not expose geo headers to the application, so
/// `X-Geo-Info-Available: false` is emitted for every response.
///
/// Registered inside [`RequestTimingMiddleware`](trusted_server_core::request_timing::RequestTimingMiddleware) and ahead of [`AuthMiddleware`]
/// so that every outgoing response — including auth-rejected ones — carries a
/// consistent set of headers.
pub struct FinalizeResponseMiddleware {
    settings: Arc<Settings>,
}

impl FinalizeResponseMiddleware {
    /// Creates a new [`FinalizeResponseMiddleware`] with the given settings.
    #[must_use]
    pub fn new(settings: Arc<Settings>) -> Self {
        Self { settings }
    }
}

#[async_trait(?Send)]
impl Middleware for FinalizeResponseMiddleware {
    async fn handle(&self, ctx: RequestContext, next: Next<'_>) -> Result<Response, EdgeError> {
        let creative_error_privacy =
            trusted_server_core::response_privacy::CreativeProxyErrorPrivacy::for_request(
                ctx.method(),
                ctx.uri(),
            );
        let geo_available = false;

        let mut response = match next.run(ctx).await {
            Ok(response) => response,
            Err(error) => handler_error_response(error)?,
        };
        creative_error_privacy.apply(&mut response);
        apply_finalize_headers(&self.settings, geo_available, &mut response);
        Ok(response)
    }
}

// ---------------------------------------------------------------------------
// AuthMiddleware
// ---------------------------------------------------------------------------

/// Inner middleware: enforces basic-auth before the handler runs.
///
/// - `Ok(Some(response))` from [`enforce_basic_auth`] → auth failed; return the
///   challenge response (bubbles through [`FinalizeResponseMiddleware`] for header injection).
/// - `Ok(None)` → no auth required or credentials accepted; continue the chain.
/// - `Err(report)` → internal error; [`http_error`] logs it once and answers 500.
pub struct AuthMiddleware {
    settings: Arc<Settings>,
}

impl AuthMiddleware {
    /// Creates a new [`AuthMiddleware`] with the given settings.
    #[must_use]
    pub fn new(settings: Arc<Settings>) -> Self {
        Self { settings }
    }
}

#[async_trait(?Send)]
impl Middleware for AuthMiddleware {
    async fn handle(&self, mut ctx: RequestContext, next: Next<'_>) -> Result<Response, EdgeError> {
        match enforce_basic_auth(&self.settings, ctx.parts_mut()) {
            Ok(Some(response)) => return Ok(response),
            Ok(None) => {}
            Err(report) => return Ok(http_error(&report)),
        }

        next.run(ctx).await
    }
}

// ---------------------------------------------------------------------------
// NormalizeMiddleware
// ---------------------------------------------------------------------------

/// Request-normalization chokepoint.
///
/// Runs [`crate::app::normalize_spin_request`] on every routed request before
/// the handler executes, so the de-spoofing invariant — strip client-spoofable
/// `Forwarded` / `X-Forwarded-*` headers, derive the trusted Host, scheme, and
/// client IP from Spin's synthetic runtime headers — holds for *every* route
/// structurally rather than by per-handler convention. A future route, or a
/// signing handler that begins deriving an issuer/audience from `RequestInfo`,
/// cannot silently trust spoofable input by forgetting to opt in.
///
/// Registered after [`AuthMiddleware`] (innermost) so the basic-auth gate still
/// evaluates the original request, preserving prior behaviour.
#[derive(Default)]
pub struct NormalizeMiddleware;

impl NormalizeMiddleware {
    /// Creates a new [`NormalizeMiddleware`].
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

#[async_trait(?Send)]
impl Middleware for NormalizeMiddleware {
    async fn handle(&self, mut ctx: RequestContext, next: Next<'_>) -> Result<Response, EdgeError> {
        crate::app::normalize_spin_request(ctx.parts_mut());
        next.run(ctx).await
    }
}

// ---------------------------------------------------------------------------
// apply_finalize_headers — extracted for unit testing
// ---------------------------------------------------------------------------

/// Applies standard Trusted Server response headers to the given response.
///
/// `geo_available` controls `X-Geo-Info-Available`. Spin passes `false`
/// because it has no geo headers. Operator-configured
/// `settings.response_headers` are applied last (with the shared cookie
/// cache-privacy hardening) and can override any managed header.
pub(crate) fn apply_finalize_headers(
    settings: &Settings,
    geo_available: bool,
    response: &mut Response,
) {
    // This adapter supplies no geo detail, so none from the origin may remain.
    remove_geo_detail_headers(response.headers_mut());
    response.headers_mut().insert(
        HEADER_X_GEO_INFO_AVAILABLE,
        HeaderValue::from_static(if geo_available { "true" } else { "false" }),
    );

    trusted_server_core::version_header::apply_git_version_header(response);

    // The finalize middleware runs once per request, so each skipped operator
    // entry warns once.
    trusted_server_core::response_privacy::warn_skipped_operator_response_headers(settings);

    // Cookie-bearing responses stay private to shared caches and operator
    // headers cannot re-enable caching for uncacheable per-user payloads.
    trusted_server_core::response_privacy::apply_response_headers_with_cache_privacy(
        settings, response,
    );
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use edgezero_core::router::RouterService;
    use trusted_server_core::request_timing::{RequestTimingMiddleware, RequestTimings};

    use std::collections::HashMap;
    use std::sync::Mutex;

    use edgezero_core::body::Body;
    use edgezero_core::context::RequestContext;
    use edgezero_core::http::{Method, StatusCode, request_builder, response_builder};
    use edgezero_core::middleware::Next;
    use edgezero_core::params::PathParams;
    use futures::executor::block_on;
    use trusted_server_core::redacted::Redacted;
    use trusted_server_core::settings::TrustedClientIpConfig;
    use trusted_server_core::test_support::logging::LogCapture;

    fn empty_response() -> Response {
        response_builder()
            .body(Body::empty())
            .expect("should build empty test response")
    }

    fn ctx_for_path(path: &str) -> RequestContext {
        let req = request_builder()
            .method(Method::GET)
            .uri(path)
            .header("x-reader-ip", "198.51.100.7")
            .header("x-reader-ip-auth", "fictional-shared-secret-0123456789")
            .body(Body::empty())
            .expect("should build test request");
        RequestContext::new(req, PathParams::new(HashMap::new()))
    }

    fn empty_ctx() -> RequestContext {
        ctx_for_path("/test")
    }

    fn settings_with_response_headers(headers: Vec<(&str, &str)>) -> Settings {
        // Build from explicit test settings: the settings baked into the
        // binary contain placeholder secrets that `get_settings()` rejects
        // by design.
        let mut s = Settings::from_toml(
            r#"
                [[handlers]]
                path = "^/_ts/admin"
                username = "admin"
                password = "admin-pass"

                [publisher]
                domain = "test-publisher.example.com"
                cookie_domain = ".test-publisher.example.com"
                origin_url = "https://origin.test-publisher.example.com"
                proxy_secret = "unit-test-proxy-secret"

                [ec]
                passphrase = "test-secret-key-32-bytes-minimum"
            "#,
        )
        .expect("should load test settings");
        s.response_headers = headers
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        s
    }

    #[test]
    fn warns_once_about_a_skipped_operator_entry() {
        let settings = settings_with_response_headers(vec![("connection", "keep-alive")]);
        let mut response = empty_response();
        let capture = LogCapture::start();

        apply_finalize_headers(&settings, false, &mut response);

        let skipped = capture
            .take_warnings()
            .into_iter()
            .filter(|warning| warning.message.contains("`connection`"))
            .count();
        assert_eq!(
            skipped, 1,
            "should warn once about the skipped operator entry"
        );
        assert!(
            !response.headers().contains_key("connection"),
            "should skip the operator entry"
        );
    }

    #[test]
    fn strips_origin_geo_detail_headers() {
        let settings = settings_with_response_headers(vec![]);
        for geo_available in [false, true] {
            let mut response = empty_response();
            response
                .headers_mut()
                .insert("x-geo-country", HeaderValue::from_static("FR"));
            response
                .headers_mut()
                .insert("x-geo-city", HeaderValue::from_static("Example City"));

            apply_finalize_headers(&settings, geo_available, &mut response);

            assert!(
                response.headers().get("x-geo-country").is_none()
                    && response.headers().get("x-geo-city").is_none(),
                "should not keep the origin's location, which this adapter never supplies"
            );
        }
    }

    #[test]
    fn sets_geo_available_false_when_spin_has_no_geo() {
        let settings = settings_with_response_headers(vec![]);
        let mut response = empty_response();

        apply_finalize_headers(&settings, false, &mut response);

        assert_eq!(
            response
                .headers()
                .get("x-geo-info-available")
                .and_then(|v| v.to_str().ok()),
            Some("false"),
            "should set X-Geo-Info-Available: false when geo is unavailable"
        );
    }

    #[test]
    fn sets_geo_available_true_when_requested_by_helper() {
        let settings = settings_with_response_headers(vec![]);
        let mut response = empty_response();

        apply_finalize_headers(&settings, true, &mut response);

        assert_eq!(
            response
                .headers()
                .get("x-geo-info-available")
                .and_then(|v| v.to_str().ok()),
            Some("true"),
            "should set X-Geo-Info-Available: true when requested"
        );
    }

    #[test]
    fn operator_response_headers_override_geo_header() {
        let settings =
            settings_with_response_headers(vec![("X-Geo-Info-Available", "operator-override")]);
        let mut response = empty_response();

        apply_finalize_headers(&settings, false, &mut response);

        assert_eq!(
            response
                .headers()
                .get("x-geo-info-available")
                .and_then(|v| v.to_str().ok()),
            Some("operator-override"),
            "should override the managed geo header with the operator-configured value"
        );
    }

    #[test]
    fn applies_custom_operator_headers() {
        let settings = settings_with_response_headers(vec![("X-Custom-Header", "custom-value")]);
        let mut response = empty_response();

        apply_finalize_headers(&settings, false, &mut response);

        assert_eq!(
            response
                .headers()
                .get("x-custom-header")
                .and_then(|v| v.to_str().ok()),
            Some("custom-value"),
            "should apply operator-configured response headers"
        );
    }

    #[test]
    fn request_timing_middleware_preserves_shared_handle_and_health_policy() {
        for method in [Method::GET, Method::POST] {
            for path in ["/test", "/health", "/health?probe=1", "/health/child"] {
                for preinstalled in [false, true] {
                    let route_path = path.split('?').next().expect("should have path");
                    let expected = preinstalled || route_path != "/health";
                    let timings = RequestTimings::new();
                    timings.record(
                        trusted_server_core::request_timing::Phase::Filter,
                        std::time::Duration::from_millis(7),
                    );
                    std::thread::sleep(std::time::Duration::from_millis(2));
                    let router = RouterService::builder()
                        .middleware(
                            RequestTimingMiddleware::default().with_excluded_paths(&["/health"]),
                        )
                        .middleware(
                            RequestTimingMiddleware::default().with_excluded_paths(&["/health"]),
                        )
                        .route(route_path, method.clone(), move |ctx: RequestContext| async move {
                            let installed = RequestTimings::from_extensions(ctx.extensions());
                            assert_eq!(installed.is_some(), expected, "should preserve exact health policy");
                            if let Some(installed) = installed {
                                if preinstalled {
                                    assert_eq!(installed.snapshot().filter_ms, Some(7), "should retain upstream facts");
                                    installed.mark_auction_dispatched();
                                    assert!(installed.snapshot().auction_dispatched_ms.expect("should mark dispatch") >= 2,
                                        "should retain upstream origin");
                                } else {
                                    assert_eq!(installed.snapshot(), trusted_server_core::request_timing::TimingSnapshot::default(),
                                        "should install independent empty facts");
                                }
                                installed.record_auction_wait(
                                    trusted_server_core::request_timing::AuctionWaitPlacement::PreHeader,
                                    std::time::Duration::from_millis(3));
                            }
                            Ok::<Response, EdgeError>(empty_response())
                        })
                        .build();
                    let mut request = request_builder()
                        .method(method.clone())
                        .uri(path)
                        .body(Body::empty())
                        .expect("should build request");
                    if preinstalled {
                        request.extensions_mut().insert(timings.handle().clone());
                    }
                    let response =
                        block_on(router.oneshot(request)).expect("should dispatch request");
                    assert!(
                        response.headers().get("server-timing").is_none(),
                        "attachment should not expose timing"
                    );
                    if preinstalled {
                        assert_eq!(
                            timings.snapshot().auction_wait_ms,
                            Some(3),
                            "should share handler updates"
                        );
                        assert_eq!(
                            timings.snapshot().request_elapsed_ms,
                            None,
                            "should not fabricate completion"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn sanitize_middleware_strips_configured_trust_headers_before_routing() {
        let mut settings = settings_with_response_headers(vec![]);
        settings.trusted_client_ip = Some(TrustedClientIpConfig {
            ip_header: "x-reader-ip".to_owned(),
            auth_header: "x-reader-ip-auth".to_owned(),
            shared_secret: Redacted::new("fictional-shared-secret-0123456789".to_owned()),
        });
        let middleware = SanitizeRequestMiddleware::new(Arc::new(settings));
        let observed = Arc::new(Mutex::new(None));
        let handler_observed = Arc::clone(&observed);
        let handler = Arc::new(move |ctx: RequestContext| {
            let handler_observed = Arc::clone(&handler_observed);
            async move {
                *handler_observed.lock().expect("should lock observation") = Some((
                    ctx.headers().contains_key("x-reader-ip"),
                    ctx.headers().contains_key("x-reader-ip-auth"),
                ));
                Ok::<Response, EdgeError>(empty_response())
            }
        });

        block_on(middleware.handle(empty_ctx(), Next::new(&[], &*handler)))
            .expect("should run middleware");

        assert_eq!(
            *observed.lock().expect("should lock observation"),
            Some((false, false)),
            "should remove both configured trust headers before the handler"
        );
    }

    #[test]
    fn auth_handle_logs_a_configuration_error_once() {
        let mut settings = settings_with_response_headers(vec![]);
        settings.handlers.clear();
        let middleware = AuthMiddleware::new(Arc::new(settings));
        let handler =
            Arc::new(
                |_ctx: RequestContext| async move { Ok::<Response, EdgeError>(empty_response()) },
            );
        let request = request_builder()
            .method(Method::GET)
            .uri("/_ts/admin/keys/rotate")
            .body(Body::empty())
            .expect("should build an admin request");
        let ctx = RequestContext::new(request, PathParams::new(HashMap::new()));
        let capture = LogCapture::start();

        let response = block_on(middleware.handle(ctx, Next::new(&[], &*handler)))
            .expect("should answer the configuration error");

        assert_eq!(
            response.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "should answer an admin path no handler covers with 500"
        );
        let levels: Vec<log::Level> = capture
            .take_all()
            .iter()
            .map(|record| record.level)
            .collect();
        assert_eq!(
            levels,
            [log::Level::Error],
            "should log the configuration error once, at error"
        );
    }

    #[test]
    fn finalize_handle_adds_version_header_to_a_handler_error() {
        let version = trusted_server_core::constants::TS_GIT_VERSION
            .expect("should compile a git version into the test build");
        let middleware =
            FinalizeResponseMiddleware::new(Arc::new(settings_with_response_headers(vec![])));
        let handler = Arc::new(|_ctx: RequestContext| async move {
            Err::<Response, EdgeError>(EdgeError::internal(std::io::Error::other(
                "example handler failure",
            )))
        });
        let capture = LogCapture::start();

        let response = block_on(middleware.handle(empty_ctx(), Next::new(&[], &*handler)))
            .expect("should render the handler error as a response");

        assert_eq!(
            response.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "should answer the handler error with its status"
        );
        assert_eq!(
            response
                .headers()
                .get("x-ts-version")
                .and_then(|value| value.to_str().ok()),
            Some(version),
            "should add x-ts-version to the handler error response"
        );
        let records = capture.take_all();
        assert!(
            matches!(
                records.as_slice(),
                [record] if record.level == log::Level::Error
                    && !record.message.contains("example handler failure")
            ),
            "should log the handler error once, without its message"
        );
    }

    #[test]
    fn emits_git_version_header() {
        let mut response = empty_response();
        apply_finalize_headers(
            &settings_with_response_headers(vec![]),
            false,
            &mut response,
        );
        assert_eq!(
            response
                .headers()
                .get("x-ts-version")
                .and_then(|v| v.to_str().ok()),
            Some(
                trusted_server_core::constants::TS_GIT_VERSION
                    .expect("should compile a git version into the test build")
            ),
            "should report the compiled-in git version as x-ts-version"
        );
    }
}
