use std::sync::Arc;

use async_trait::async_trait;
use edgezero_core::context::RequestContext;
use edgezero_core::error::EdgeError;
use edgezero_core::http::{HeaderValue, Response, StatusCode};
use edgezero_core::middleware::{Middleware, Next};
use trusted_server_core::auth::enforce_basic_auth;
use trusted_server_core::constants::{
    HEADER_X_GEO_CITY, HEADER_X_GEO_CONTINENT, HEADER_X_GEO_COORDINATES, HEADER_X_GEO_COUNTRY,
    HEADER_X_GEO_INFO_AVAILABLE, HEADER_X_GEO_METRO_CODE, HEADER_X_GEO_REGION,
};
use trusted_server_core::error::{handler_error_response, http_error};
use trusted_server_core::http_util::sanitize_trusted_client_ip_headers;
use trusted_server_core::platform::GeoInfo;
use trusted_server_core::request_timing::{RequestTimings, append_server_timing_if_private};
use trusted_server_core::settings::Settings;

use crate::platform::geo_from_outcome;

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
/// Geo headers reflect the same immutable managed outcome used by handlers,
/// without resolving the provider during finalization. Missing detail is omitted.
/// 401 responses carry no Geo (see [`resolve_geo_for_response`]).
/// `X-TS-Version` carries the compiled-in git version. The
/// Fastly-specific headers (`X-TS-Fastly-Version`, `X-TS-ENV`) are skipped
/// because the corresponding env vars are not set in a local dev context.
///
/// Registered directly inside [`SanitizeRequestMiddleware`] and ahead of
/// [`AuthMiddleware`] so that every outgoing response — including auth-rejected
/// ones — carries a consistent set of headers.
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
        let geo = geo_from_outcome(ctx.geo());
        let mut response = match next.run(ctx).await {
            Ok(response) => response,
            Err(error) => handler_error_response(error)?,
        };
        creative_error_privacy.apply(&mut response);
        let geo = resolve_geo_for_response(&response, geo.as_ref());
        apply_finalize_headers(&self.settings, geo, &mut response);
        Ok(response)
    }
}

/// The geo a response's headers report: none for a 401, the request's `geo` otherwise.
///
/// Authentication rejections (401) carry no geo, so geo data never reaches an
/// unauthenticated caller. The rule applies by status, so origin-forwarded and
/// handler-produced 401s are covered as well as [`AuthMiddleware`] challenges.
/// This matches the Fastly adapter's rule of the same name.
pub(crate) fn resolve_geo_for_response<'geo>(
    response: &Response,
    geo: Option<&'geo GeoInfo>,
) -> Option<&'geo GeoInfo> {
    if response.status() == StatusCode::UNAUTHORIZED {
        None
    } else {
        geo
    }
}

// ---------------------------------------------------------------------------
// ServerTimingMiddleware
// ---------------------------------------------------------------------------

/// The request-timing boundary: installs the request's collector and freezes
/// it on the response.
///
/// Registered directly inside [`SanitizeRequestMiddleware`] and outside
/// [`FinalizeResponseMiddleware`], so T0 is this middleware's entry and the
/// freeze sees the final cache policy. Reuses a collector already in the
/// request extensions, which keeps its origin. On the way back it stamps
/// headers-ready and appends `Server-Timing` to a conclusively private
/// response when enabled. `/health` gets no collector.
///
/// `EdgeZero` answers an unmatched route without running middleware, so such
/// a response carries no timing. Trusted Server's catch-all fallback matches
/// every path on the publisher methods.
pub struct ServerTimingMiddleware {
    settings: Arc<Settings>,
}

impl ServerTimingMiddleware {
    /// Creates a new [`ServerTimingMiddleware`] with the given settings.
    #[must_use]
    pub fn new(settings: Arc<Settings>) -> Self {
        Self { settings }
    }
}

/// The path that never gets a request-timing collector.
const UNTIMED_PATH: &str = "/health";

#[async_trait(?Send)]
impl Middleware for ServerTimingMiddleware {
    async fn handle(&self, mut ctx: RequestContext, next: Next<'_>) -> Result<Response, EdgeError> {
        if ctx.uri().path() == UNTIMED_PATH {
            return next.run(ctx).await;
        }
        let timings = RequestTimings::from_extensions(ctx.extensions()).unwrap_or_else(|| {
            let timings = RequestTimings::new();
            ctx.extensions_mut().insert(timings.handle().clone());
            timings
        });
        let mut response = next.run(ctx).await?;
        append_server_timing_if_private(
            &mut response,
            &timings,
            self.settings.observability.server_timing_enabled,
        );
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
// apply_finalize_headers — extracted for unit testing
// ---------------------------------------------------------------------------

/// Applies standard Trusted Server response headers to the given response.
///
/// Clear stale upstream geographic headers, then emit only detail present in
/// the request snapshot. Fastly-specific headers are omitted.
/// Operator-configured `settings.response_headers` are applied last (with the
/// shared cookie cache-privacy hardening) and can override any managed header.
pub(crate) fn apply_finalize_headers(
    settings: &Settings,
    geo: Option<&GeoInfo>,
    response: &mut Response,
) {
    for name in [
        HEADER_X_GEO_CITY,
        HEADER_X_GEO_COUNTRY,
        HEADER_X_GEO_CONTINENT,
        HEADER_X_GEO_COORDINATES,
        HEADER_X_GEO_METRO_CODE,
        HEADER_X_GEO_REGION,
        HEADER_X_GEO_INFO_AVAILABLE,
    ] {
        response.headers_mut().remove(name);
    }
    if let Some(geo) = geo {
        geo.set_response_headers(response);
    } else {
        response.headers_mut().insert(
            HEADER_X_GEO_INFO_AVAILABLE,
            HeaderValue::from_static("false"),
        );
    }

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

    use std::collections::HashMap;
    use std::sync::Mutex;

    use edgezero_core::body::Body;
    use edgezero_core::context::RequestContext;
    use edgezero_core::http::{Method, request_builder, response_builder};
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

    fn empty_ctx() -> RequestContext {
        let req = request_builder()
            .method(Method::GET)
            .uri("/test")
            .header("x-reader-ip", "198.51.100.7")
            .header("x-reader-ip-auth", "fictional-shared-secret-0123456789")
            .body(Body::empty())
            .expect("should build test request");
        RequestContext::new(req, PathParams::new(HashMap::new()))
    }

    fn settings_with_response_headers(headers: Vec<(&str, &str)>) -> Settings {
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

        apply_finalize_headers(&settings, None, &mut response);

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
    fn sets_geo_unavailable_header() {
        let settings = settings_with_response_headers(vec![]);
        let mut response = empty_response();

        apply_finalize_headers(&settings, None, &mut response);

        assert_eq!(
            response
                .headers()
                .get("x-geo-info-available")
                .and_then(|v| v.to_str().ok()),
            Some("false"),
            "should set X-Geo-Info-Available: false"
        );
    }

    #[test]
    fn operator_response_headers_override_geo_header() {
        let settings =
            settings_with_response_headers(vec![("X-Geo-Info-Available", "operator-override")]);
        let mut response = empty_response();

        apply_finalize_headers(&settings, None, &mut response);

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

        apply_finalize_headers(&settings, None, &mut response);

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
    fn partial_geo_emits_no_invented_or_stale_detail() {
        let settings = settings_with_response_headers(vec![]);
        let mut response = empty_response();
        response
            .headers_mut()
            .insert("x-geo-coordinates", HeaderValue::from_static("0,0"));
        response
            .headers_mut()
            .insert("x-geo-city", HeaderValue::from_static("stale-origin-city"));
        let geo = GeoInfo::country_region("US", Some("CA".to_owned()));
        apply_finalize_headers(&settings, Some(&geo), &mut response);
        assert_eq!(response.headers()["x-geo-info-available"], "true");
        assert_eq!(response.headers()["x-geo-country"], "US");
        assert_eq!(response.headers()["x-geo-region"], "CA");
        for name in [
            "x-geo-coordinates",
            "x-geo-city",
            "x-geo-continent",
            "x-geo-metro-code",
        ] {
            assert!(
                !response.headers().contains_key(name),
                "should omit unavailable detail"
            );
        }
        apply_finalize_headers(&settings, None, &mut response);
        assert_eq!(response.headers()["x-geo-info-available"], "false");
        assert!(!response.headers().contains_key("x-geo-country"));
        assert!(!response.headers().contains_key("x-geo-region"));
    }

    #[test]
    fn withholds_geo_from_a_401_and_keeps_it_on_other_statuses() {
        let settings = settings_with_response_headers(vec![]);
        let geo = GeoInfo::country_region("US", Some("CA".to_owned()));

        let mut unauthorized = empty_response();
        *unauthorized.status_mut() = StatusCode::UNAUTHORIZED;
        let resolved = resolve_geo_for_response(&unauthorized, Some(&geo));
        assert!(
            resolved.is_none(),
            "should withhold the request geo from a 401"
        );
        apply_finalize_headers(&settings, resolved, &mut unauthorized);
        assert_eq!(
            unauthorized.headers()["x-geo-info-available"],
            "false",
            "should report geo unavailable on a 401"
        );
        for name in ["x-geo-country", "x-geo-region"] {
            assert!(
                !unauthorized.headers().contains_key(name),
                "should omit {name} from a 401"
            );
        }

        for status in [
            StatusCode::OK,
            StatusCode::FORBIDDEN,
            StatusCode::NOT_FOUND,
            StatusCode::INTERNAL_SERVER_ERROR,
        ] {
            let mut response = empty_response();
            *response.status_mut() = status;
            assert_eq!(
                resolve_geo_for_response(&response, Some(&geo)),
                Some(&geo),
                "should keep the request geo on a {status} response"
            );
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
        apply_finalize_headers(&settings_with_response_headers(vec![]), None, &mut response);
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
