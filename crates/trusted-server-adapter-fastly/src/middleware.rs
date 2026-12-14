//! Middleware implementations for the `EdgeZero` entry point.
//!
//! Provides two middleware types used by the `EdgeZero` entry point:
//!
//! - [`FinalizeResponseMiddleware`]: standard TS header injection, with the request's geo
//! - [`AuthMiddleware`] — basic-auth enforcement via [`enforce_basic_auth`]
//!
//! Registration order in [`crate::app`]: `FinalizeResponseMiddleware` outermost,
//! then `AuthMiddleware`. This ensures auth-rejected responses also receive the
//! standard TS headers before being returned to the client.

use std::sync::Arc;

use async_trait::async_trait;
use edgezero_core::body::Body;
use edgezero_core::context::RequestContext;
use edgezero_core::error::EdgeError;
use edgezero_core::http::{HeaderMap, HeaderName, HeaderValue, Response, StatusCode};
use edgezero_core::middleware::{Middleware, Next};
use edgezero_core::response_headers::{
    SynthesizedResponseHeaders, SynthesizedResponseHeadersError,
};
use trusted_server_core::auth::enforce_basic_auth;
use trusted_server_core::constants::{
    ENV_FASTLY_IS_STAGING, ENV_FASTLY_SERVICE_VERSION, HEADER_X_GEO_INFO_AVAILABLE,
    HEADER_X_TS_ENV, HEADER_X_TS_FASTLY_VERSION,
};
use trusted_server_core::edge_app::synthesized_response_headers;
use trusted_server_core::error::{handler_error_response, http_error};
use trusted_server_core::geo::{GeoInfo, remove_geo_detail_headers};
use trusted_server_core::response_privacy::{
    apply_response_headers_with_cache_privacy, warn_skipped_operator_response_headers,
};
use trusted_server_core::settings::Settings;
use trusted_server_core::version_header::apply_git_version_header;

use crate::platform::RequestGeo;

pub(crate) const HEADER_X_TS_FINALIZED: &str = "x-ts-finalized";

// ---------------------------------------------------------------------------
// FinalizeResponseMiddleware
// ---------------------------------------------------------------------------

/// Outermost middleware: injects all standard TS response headers.
///
/// Registered first in the middleware chain so that it wraps all inner middleware
/// (including [`AuthMiddleware`]) and the handler. This guarantees every registered-route
/// response, including auth-rejected ones, carries a consistent set of headers.
///
/// Geo comes from the request's [`RequestGeo`], the lookup the entry point ran
/// once for the resolved client IP. A request without one carries
/// `X-Geo-Info-Available: false`.
///
/// Router-level 405/404 responses for unregistered HTTP methods (e.g. TRACE) bypass the
/// middleware chain. Those are covered by a second call to [`apply_finalize_headers`] at
/// the `main.rs` entry point. Middleware-finalized responses carry
/// [`HEADER_X_TS_FINALIZED`] so the entry point can skip duplicate finalization.
///
/// # Header precedence
///
/// Headers are written in this order (last write wins):
/// 1. Geo headers (or `X-Geo-Info-Available: false` when geo is unavailable)
/// 2. `X-TS-Version` from the compiled-in git version
///    (`TRUSTED_SERVER__GIT_VERSION`), and `X-TS-Fastly-Version` from the
///    `FASTLY_SERVICE_VERSION` env var
/// 3. `X-TS-ENV: staging` when `FASTLY_IS_STAGING == "1"`
/// 4. Operator-configured `settings.response_headers` (can override any managed header)
pub struct FinalizeResponseMiddleware {
    settings: Arc<Settings>,
}

impl FinalizeResponseMiddleware {
    /// Creates a new [`FinalizeResponseMiddleware`] with the given settings.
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
        let request_geo = ctx.extensions().get::<RequestGeo>().cloned();

        let mut response = match next.run(ctx).await {
            Ok(response) => response,
            Err(error) => handler_error_response(error)?,
        };

        creative_error_privacy.apply(&mut response);
        let geo =
            resolve_geo_for_response(&response, request_geo.as_ref().and_then(RequestGeo::geo));
        apply_finalize_headers(&self.settings, geo, &mut response);
        response
            .headers_mut()
            .insert(HEADER_X_TS_FINALIZED, HeaderValue::from_static("1"));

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
/// - `Err(report)` → internal error; [`http_error`] logs it once and converts it
///   to an HTTP response with the error's documented status code.
///
/// # Errors
///
/// When [`enforce_basic_auth`] returns an error report, converts it to an HTTP
/// response via [`http_error`] (preserving the error's status code)
/// so that [`FinalizeResponseMiddleware`] can still inject standard TS headers
/// before the response reaches the client.
pub struct AuthMiddleware {
    settings: Arc<Settings>,
}

impl AuthMiddleware {
    /// Creates a new [`AuthMiddleware`] with the given settings.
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
// Shared geo resolution helper
// ---------------------------------------------------------------------------

/// The geo a response's headers report: none for a 401, the request's `geo` otherwise.
///
/// Authentication rejections (401) carry no geo, so geo data never reaches an
/// unauthenticated caller.
///
/// Used by both [`FinalizeResponseMiddleware`] and the entry point's `finalize`
/// step in `main.rs` so the 401 rule is defined in one place.
///
/// # Parity note
///
/// Before legacy cleanup, the Fastly-native path skipped geo only for this
/// server's own auth challenges; origin-forwarded 401s still received geo
/// headers there. The `EdgeZero` path skips geo for **all** 401s by status. This
/// is intentionally more conservative: geo data is not sent to any
/// unauthenticated caller regardless of whether the 401 originated from this
/// server or the upstream origin.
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
// apply_finalize_headers — extracted for unit testing
// ---------------------------------------------------------------------------

/// Applies all standard Trusted Server response headers to the given response.
///
/// Operates on [`Response`] from `edgezero_core::http`.
///
/// Header write order (last write wins):
/// 1. Geo headers (`x-geo-*`) — or `X-Geo-Info-Available: false` when absent
/// 2. `X-TS-Version` from the compiled-in git version
///    (`TRUSTED_SERVER__GIT_VERSION`), and `X-TS-Fastly-Version` from the
///    `FASTLY_SERVICE_VERSION` env var
/// 3. `X-TS-ENV: staging` when `FASTLY_IS_STAGING == "1"`
/// 4. Set-Cookie cache privacy — strip surrogate cache headers and downgrade
///    `Cache-Control` to `private, max-age=0` on cookie-bearing responses
/// 5. `settings.response_headers` — operator-configured overrides, except the
///    cache-controlling headers are skipped on uncacheable (`private`/`no-store`)
///    responses so operators cannot re-enable shared caching for per-user payloads
///
/// Operator entries that are never sent are skipped without a log here.
/// [`per_request_synthesized_headers`] warns about them once per request.
pub(crate) fn apply_finalize_headers(
    settings: &Settings,
    geo_info: Option<&GeoInfo>,
    response: &mut Response,
) {
    if let Some(geo) = geo_info {
        geo.set_response_headers(response);
    } else {
        remove_geo_detail_headers(response.headers_mut());
        response.headers_mut().insert(
            HEADER_X_GEO_INFO_AVAILABLE,
            HeaderValue::from_static("false"),
        );
    }

    apply_git_version_header(response);

    apply_fastly_version_header(
        trusted_server_core::runtime_env!(ENV_FASTLY_SERVICE_VERSION)
            .ok()
            .as_deref(),
        response,
    );

    if trusted_server_core::runtime_env!(ENV_FASTLY_IS_STAGING).as_deref() == Ok("1") {
        response
            .headers_mut()
            .insert(HEADER_X_TS_ENV, HeaderValue::from_static("staging"));
    }

    // Any response that sets a per-user cookie (notably the EC identity cookie)
    // must never be shared-cached, and per-user responses (assembled HTML,
    // page-bids, cookie-bearing navigations) must not have their uncacheable
    // Cache-Control re-enabled by operator headers. This shared helper runs
    // byte-identically on every adapter so the privacy guarantee can't drift.
    trusted_server_core::response_privacy::apply_response_headers_with_cache_privacy(
        settings, response,
    );
}

/// Forces cookie-bearing responses to stay private to shared caches.
///
/// Re-exported from [`trusted_server_core::response_privacy`] so the `EdgeZero`
/// entry point (`main.rs`) can re-apply it after
/// [`ec_finalize_response`](trusted_server_core::ec::finalize::ec_finalize_response)
/// writes the EC identity `Set-Cookie`, using the single shared implementation.
pub(crate) use trusted_server_core::response_privacy::{
    enforce_set_cookie_cache_privacy, enforce_uncacheable_cache_privacy,
};

// ---------------------------------------------------------------------------
// Synthesized response headers
// ---------------------------------------------------------------------------

/// The app-level synthesized set: `x-ts-version` and the service version.
///
/// `x-ts-fastly-version` is added only when `service_version` is a portable
/// synthesized value. A value `EdgeZero` would reject, such as one with a
/// leading or trailing space, is left out with a warning, so the base set
/// still installs.
pub(crate) fn version_synthesized_headers(service_version: Option<&str>) -> HeaderMap {
    let mut fields = synthesized_response_headers();
    if let Some(value) = fastly_version_header_value(service_version) {
        match synthesized_field_error(&HEADER_X_TS_FASTLY_VERSION, &value) {
            None => {
                fields.insert(HEADER_X_TS_FASTLY_VERSION, value);
            }
            Some(error) => log::warn!(
                "Leaving `{HEADER_X_TS_FASTLY_VERSION}` out of the synthesized response headers: {error}"
            ),
        }
    }
    fields
}

/// This request's synthesized set: the finalize headers that do not depend on the response.
///
/// `EdgeZero` adds it, where a field is absent, to the responses it generates
/// for the request, such as head-limit errors, framing rejections, and
/// fallbacks. It holds what [`apply_finalize_headers`] sets on a response
/// without headers: `x-ts-version`, `x-ts-fastly-version`, `x-ts-env` on
/// staging, the geo headers or `x-geo-info-available: false`, and the
/// operator's `response_headers`. A field `EdgeZero` forbids, or whose value is
/// not portable, such as a geo city with accents, is left out at debug: the
/// routed response still carries it, and
/// [`warn_unsynthesizable_operator_response_headers`] warns about an operator
/// entry once, when the sandbox loads its settings. When the rest still exceeds
/// the set's bounds, only [`version_synthesized_headers`] remain, and the bound
/// is logged.
///
/// The entry point builds this set once for every request, so it also warns
/// about each operator entry the finalize headers skip. [`apply_finalize_headers`]
/// skips them silently, so a routed response does not warn a second time.
pub(crate) fn per_request_synthesized_headers(
    settings: &Settings,
    geo: Option<&GeoInfo>,
) -> SynthesizedResponseHeaders {
    warn_skipped_operator_response_headers(settings);
    let mut finalized = Response::new(Body::empty());
    apply_finalize_headers(settings, geo, &mut finalized);
    let mut fields = HeaderMap::new();
    for (name, value) in finalized.headers() {
        match synthesized_field_error(name, value) {
            None => {
                fields.append(name.clone(), value.clone());
            }
            Some(error) => log::debug!(
                "Leaving `{name}` out of this request's synthesized response headers: {error}"
            ),
        }
    }

    SynthesizedResponseHeaders::new(fields).unwrap_or_else(|error| {
        log::warn!("Keeping only the version headers in the synthesized response headers: {error}");
        let service_version = trusted_server_core::runtime_env!(ENV_FASTLY_SERVICE_VERSION).ok();
        SynthesizedResponseHeaders::new(version_synthesized_headers(service_version.as_deref()))
            .unwrap_or_else(|error| {
                log::warn!("Synthesizing no response headers: {error}");
                SynthesizedResponseHeaders::default()
            })
    })
}

/// Logs one warning for each operator response header the synthesized set leaves out.
///
/// The finalize headers still set such an entry on routed responses; only the
/// responses `EdgeZero` generates for the request lack it.
/// [`per_request_synthesized_headers`] leaves it out of every request's set at
/// debug, so the sandbox calls this once, when it loads its settings.
pub(crate) fn warn_unsynthesizable_operator_response_headers(settings: &Settings) {
    let mut operator = Response::new(Body::empty());
    apply_response_headers_with_cache_privacy(settings, &mut operator);
    for (name, value) in operator.headers() {
        if let Some(error) = synthesized_field_error(name, value) {
            log::warn!(
                "Leaving configured response header `{name}` out of the synthesized response headers: {error}"
            );
        }
    }
}

/// Why `name: value` may not join a synthesized set, or `None` when it may.
///
/// A single field never exceeds the set's field count, and its byte bound is
/// checked with the whole set, so only a forbidden name or an unportable value
/// leaves it out here.
fn synthesized_field_error(
    name: &HeaderName,
    value: &HeaderValue,
) -> Option<SynthesizedResponseHeadersError> {
    let mut field = HeaderMap::new();
    field.insert(name.clone(), value.clone());
    match SynthesizedResponseHeaders::new(field) {
        Ok(_) | Err(SynthesizedResponseHeadersError::TooManyBytes) => None,
        Err(error) => Some(error),
    }
}

/// Converts `service_version` to the `X-TS-Fastly-Version` value.
///
/// `None` when the version is unset, or when it is not a valid header value,
/// which is logged.
fn fastly_version_header_value(service_version: Option<&str>) -> Option<HeaderValue> {
    match HeaderValue::from_str(service_version?) {
        Ok(value) => Some(value),
        Err(_) => {
            log::warn!("Skipping invalid FASTLY_SERVICE_VERSION response header value");
            None
        }
    }
}

/// Sets `X-TS-Fastly-Version` to `service_version`, or removes an inherited
/// value when the version is unset or invalid, so it is never reported as ours.
fn apply_fastly_version_header(service_version: Option<&str>, response: &mut Response) {
    if let Some(value) = fastly_version_header_value(service_version) {
        response
            .headers_mut()
            .insert(HEADER_X_TS_FASTLY_VERSION, value);
    } else {
        response.headers_mut().remove(HEADER_X_TS_FASTLY_VERSION);
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::HashMap;
    use std::net::IpAddr;
    use std::sync::Arc;

    use edgezero_core::body::Body;
    use edgezero_core::context::RequestContext;
    use edgezero_core::error::EdgeError;
    use edgezero_core::http::{HeaderName, Method, StatusCode, request_builder, response_builder};
    use edgezero_core::middleware::Next;
    use edgezero_core::params::PathParams;
    use futures::executor::block_on;
    use trusted_server_core::response_privacy::apply_inactive_ad_stack_browser_cache_policy;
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
            .body(Body::empty())
            .expect("should build test request");
        RequestContext::new(req, PathParams::new(HashMap::new()))
    }

    fn test_settings() -> Settings {
        Settings::from_toml(
            r#"
            [[handlers]]
            path = "^/_ts/admin"
            username = "admin"
            password = "admin-pass"

            [publisher]
            domain = "test-publisher.com"
            cookie_domain = ".test-publisher.com"
            origin_url = "https://origin.test-publisher.com"
            proxy_secret = "unit-test-proxy-secret"

            [ec]
            passphrase = "test-secret-key-32-bytes-minimum"

            [request_signing]
            enabled = false
            config_store_id = "test-config-store-id"
            secret_store_id = "test-secret-store-id"
            "#,
        )
        .expect("should parse test settings")
    }

    fn settings_with_response_headers(headers: Vec<(&str, &str)>) -> Settings {
        let mut s = test_settings();
        s.response_headers = headers
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        s
    }

    #[test]
    fn operator_response_headers_override_earlier_headers() {
        let settings =
            settings_with_response_headers(vec![("X-Geo-Info-Available", "operator-override")]);
        let mut response = empty_response();

        // No geo_info → would set "false"; operator header should win instead.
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
    fn sets_geo_unavailable_header_when_no_geo_info() {
        let settings = settings_with_response_headers(vec![]);
        let mut response = empty_response();

        apply_finalize_headers(&settings, None, &mut response);

        assert_eq!(
            response
                .headers()
                .get("x-geo-info-available")
                .and_then(|v| v.to_str().ok()),
            Some("false"),
            "should set X-Geo-Info-Available: false when no geo info is available"
        );
    }

    #[test]
    fn strips_origin_geo_detail_when_no_geo_info() {
        let settings = settings_with_response_headers(vec![]);
        let mut response =
            response_with_headers(&[("x-geo-country", "FR"), ("x-geo-city", "Example City")]);

        apply_finalize_headers(&settings, None, &mut response);

        assert!(
            response.headers().get("x-geo-country").is_none()
                && response.headers().get("x-geo-city").is_none(),
            "should not keep the origin's location when the request has no geo"
        );
    }

    fn response_with_headers(pairs: &[(&'static str, &'static str)]) -> Response {
        let mut response = empty_response();
        for (key, value) in pairs {
            response.headers_mut().insert(
                HeaderName::from_static(key),
                HeaderValue::from_static(value),
            );
        }
        response
    }

    #[test]
    fn apply_finalize_headers_downgrades_public_set_cookie_response() {
        // A per-user cookie response that arrives shared-cacheable (origin-public
        // plus a surrogate directive) must be downgraded so a shared cache cannot
        // store and replay one visitor's Set-Cookie.
        let settings = settings_with_response_headers(vec![]);
        let mut response = response_with_headers(&[
            ("set-cookie", "ts-ec=abc; Path=/"),
            ("cache-control", "public, max-age=600"),
            ("surrogate-control", "max-age=600"),
        ]);

        apply_finalize_headers(&settings, None, &mut response);

        assert_eq!(
            response
                .headers()
                .get("cache-control")
                .and_then(|v| v.to_str().ok()),
            Some("private, max-age=0"),
            "should downgrade a public cookie response to private"
        );
        assert!(
            response.headers().get("surrogate-control").is_none(),
            "should strip surrogate-control from a cookie-bearing response"
        );
    }

    #[test]
    fn apply_finalize_headers_blocks_operator_surrogate_on_private_response() {
        // Operator response_headers must not re-enable shared caching for an
        // uncacheable (private) per-user response — neither by replacing
        // Cache-Control nor by reintroducing surrogate cache headers.
        let settings = settings_with_response_headers(vec![
            ("cache-control", "public, max-age=3600"),
            ("surrogate-control", "max-age=3600"),
            ("x-operator", "kept"),
        ]);
        let mut response = response_with_headers(&[("cache-control", "private, max-age=0")]);

        apply_finalize_headers(&settings, None, &mut response);

        assert_eq!(
            response
                .headers()
                .get("cache-control")
                .and_then(|v| v.to_str().ok()),
            Some("private, max-age=0"),
            "operator cache-control must not weaken a private response"
        );
        assert!(
            response.headers().get("surrogate-control").is_none(),
            "operator surrogate-control must not be applied to a private response"
        );
        assert_eq!(
            response
                .headers()
                .get("x-operator")
                .and_then(|v| v.to_str().ok()),
            Some("kept"),
            "non-cache operator headers must still apply"
        );
    }

    #[test]
    fn enforce_set_cookie_cache_privacy_downgrades_late_cookie_policies() {
        // Mirrors the EdgeZero post-ec_finalize guard: a Set-Cookie added after
        // finalize headers ran must override both origin-public and inactive
        // template cache policies.
        for (cache_control, generated_inactive_policy) in [
            ("public, max-age=600", false),
            ("private, max-age=60", true),
        ] {
            let mut response = response_with_headers(&[
                ("set-cookie", "ts-ec=abc; Path=/"),
                ("cache-control", cache_control),
                ("surrogate-control", "max-age=600"),
            ]);
            if generated_inactive_policy {
                apply_inactive_ad_stack_browser_cache_policy(&mut response);
            }

            enforce_set_cookie_cache_privacy(&mut response);

            assert_eq!(
                response
                    .headers()
                    .get("cache-control")
                    .and_then(|v| v.to_str().ok()),
                Some("private, max-age=0"),
                "should downgrade {cache_control} on a cookie response"
            );
            assert!(
                response.headers().get("surrogate-control").is_none(),
                "should strip surrogate-control from a {cache_control} cookie response"
            );
        }
    }

    #[test]
    fn enforce_set_cookie_cache_privacy_keeps_stricter_no_store() {
        // Idempotent: a stricter no-store directive is preserved, but surrogate
        // headers still come off.
        let mut response = response_with_headers(&[
            ("set-cookie", "ts-ec=abc; Path=/"),
            ("cache-control", "no-store"),
            ("surrogate-control", "max-age=600"),
        ]);

        enforce_set_cookie_cache_privacy(&mut response);

        assert_eq!(
            response
                .headers()
                .get("cache-control")
                .and_then(|v| v.to_str().ok()),
            Some("no-store"),
            "should keep the stricter no-store directive"
        );
        assert!(
            response.headers().get("surrogate-control").is_none(),
            "should strip surrogate-control even when keeping no-store"
        );
    }

    #[test]
    fn enforce_set_cookie_cache_privacy_ignores_cookieless_response() {
        let mut response = response_with_headers(&[("cache-control", "public, max-age=600")]);

        enforce_set_cookie_cache_privacy(&mut response);

        assert_eq!(
            response
                .headers()
                .get("cache-control")
                .and_then(|v| v.to_str().ok()),
            Some("public, max-age=600"),
            "should leave a cookieless response untouched"
        );
    }

    #[test]
    fn enforce_uncacheable_cache_privacy_handles_late_filter_headers() {
        let mut response = response_with_headers(&[
            ("cache-control", "private, max-age=0"),
            ("surrogate-control", "max-age=600"),
        ]);

        enforce_uncacheable_cache_privacy(&mut response);

        assert_eq!(
            response
                .headers()
                .get("cache-control")
                .and_then(|value| value.to_str().ok()),
            Some("private, max-age=0"),
            "should preserve the late private directive"
        );
        assert!(
            response.headers().get("surrogate-control").is_none(),
            "should strip the normalized edge header after late filter effects"
        );
    }

    // ---------------------------------------------------------------------------
    // FinalizeResponseMiddleware::handle tests
    // ---------------------------------------------------------------------------

    #[test]
    fn finalize_handle_reports_the_request_geo() {
        let reader_ip = IpAddr::V4(std::net::Ipv4Addr::new(198, 51, 100, 7));
        let settings = settings_with_response_headers(vec![]);
        let middleware = FinalizeResponseMiddleware::new(Arc::new(settings));
        let mut ctx = empty_ctx();
        ctx.extensions_mut().insert(RequestGeo::new(
            Some(reader_ip),
            Some(sample_geo("Springfield")),
        ));
        let handler =
            Arc::new(
                |_ctx: RequestContext| async move { Ok::<Response, EdgeError>(empty_response()) },
            );

        let response =
            block_on(middleware.handle(ctx, Next::new(&[], &*handler))).expect("should succeed");

        for (name, value) in [
            ("x-geo-city", "Springfield"),
            ("x-geo-info-available", "true"),
        ] {
            assert_eq!(
                response
                    .headers()
                    .get(name)
                    .and_then(|value| value.to_str().ok()),
                Some(value),
                "should report {name} from the entry point's geo"
            );
        }
    }

    #[test]
    fn finalize_handle_injects_geo_unavailable_on_ok_response() {
        let settings = settings_with_response_headers(vec![]);
        let middleware = FinalizeResponseMiddleware::new(Arc::new(settings));
        let handler =
            Arc::new(
                |_ctx: RequestContext| async move { Ok::<Response, EdgeError>(empty_response()) },
            );

        let response = block_on(middleware.handle(empty_ctx(), Next::new(&[], &*handler)))
            .expect("should succeed");

        assert_eq!(
            response
                .headers()
                .get("x-geo-info-available")
                .and_then(|v| v.to_str().ok()),
            Some("false"),
            "should set X-Geo-Info-Available: false when geo returns None"
        );
    }

    #[test]
    fn finalize_handle_marks_response_as_finalized() {
        let settings = settings_with_response_headers(vec![]);
        let middleware = FinalizeResponseMiddleware::new(Arc::new(settings));
        let handler =
            Arc::new(
                |_ctx: RequestContext| async move { Ok::<Response, EdgeError>(empty_response()) },
            );

        let response = block_on(middleware.handle(empty_ctx(), Next::new(&[], &*handler)))
            .expect("should succeed");

        assert_eq!(
            response
                .headers()
                .get("x-ts-finalized")
                .and_then(|v| v.to_str().ok()),
            Some("1"),
            "middleware-finalized responses should carry the entry-point sentinel"
        );
    }

    #[test]
    fn finalize_handle_absorbs_handler_error_and_injects_headers() {
        let settings = settings_with_response_headers(vec![]);
        let middleware = FinalizeResponseMiddleware::new(Arc::new(settings));
        let handler = Arc::new(|_ctx: RequestContext| async move {
            Err::<Response, EdgeError>(EdgeError::service_unavailable("test error"))
        });

        let response = block_on(middleware.handle(empty_ctx(), Next::new(&[], &*handler)))
            .expect("should absorb handler error into a response");

        assert!(
            response.status().is_server_error(),
            "should produce a server-error status for absorbed handler error"
        );
        assert!(
            response.headers().get("x-geo-info-available").is_some(),
            "absorbed error response should still carry geo header"
        );
    }

    #[test]
    fn finalize_handle_withholds_geo_for_401() {
        let settings = settings_with_response_headers(vec![]);
        let middleware = FinalizeResponseMiddleware::new(Arc::new(settings));
        let mut ctx = empty_ctx();
        ctx.extensions_mut().insert(RequestGeo::new(
            Some(IpAddr::V4(std::net::Ipv4Addr::new(198, 51, 100, 7))),
            Some(sample_geo("Springfield")),
        ));
        let handler = Arc::new(|_ctx: RequestContext| async move {
            let mut resp = empty_response();
            *resp.status_mut() = StatusCode::UNAUTHORIZED;
            Ok::<Response, EdgeError>(resp)
        });

        let response =
            block_on(middleware.handle(ctx, Next::new(&[], &*handler))).expect("should succeed");

        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "should preserve 401 status"
        );
        assert_eq!(
            response
                .headers()
                .get("x-geo-info-available")
                .and_then(|v| v.to_str().ok()),
            Some("false"),
            "should withhold the request geo from a 401"
        );
        assert!(
            response.headers().get("x-geo-city").is_none(),
            "should leave out the geo city on a 401"
        );
    }

    // ---------------------------------------------------------------------------
    // AuthMiddleware::handle tests
    // ---------------------------------------------------------------------------

    #[test]
    fn finalize_handle_preserves_duplicate_set_cookie_headers() {
        // Regression guard: FinalizeResponseMiddleware must not drop duplicate
        // Set-Cookie headers. The old dispatch_with_config_handle path silently
        // collapsed them because fastly::Response uses set_header (last-wins).
        // This test verifies the EdgeZero middleware chain is header-transparent.
        let settings = settings_with_response_headers(vec![]);
        let middleware = FinalizeResponseMiddleware::new(Arc::new(settings));
        let handler = Arc::new(|_ctx: RequestContext| async move {
            let resp = response_builder()
                .header("set-cookie", "session=abc; Path=/; HttpOnly")
                .header("set-cookie", "tracker=xyz; Path=/; SameSite=Lax")
                .body(Body::empty())
                .expect("should build response with two Set-Cookie headers");
            Ok::<Response, EdgeError>(resp)
        });

        let response = block_on(middleware.handle(empty_ctx(), Next::new(&[], &*handler)))
            .expect("should succeed");

        let cookie_count = response.headers().get_all("set-cookie").iter().count();
        assert_eq!(
            cookie_count, 2,
            "FinalizeResponseMiddleware must not drop duplicate Set-Cookie headers"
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
    fn auth_handle_passes_through_when_auth_not_configured() {
        let settings = test_settings();
        let middleware = AuthMiddleware::new(Arc::new(settings));
        let handler =
            Arc::new(
                |_ctx: RequestContext| async move { Ok::<Response, EdgeError>(empty_response()) },
            );

        let response = block_on(middleware.handle(empty_ctx(), Next::new(&[], &*handler)))
            .expect("should pass through when auth is not configured");

        assert_eq!(
            response.status(),
            StatusCode::OK,
            "should reach the handler when auth is not required"
        );
    }

    #[test]
    fn version_headers_split_git_and_fastly_versions() {
        let settings = settings_with_response_headers(vec![]);
        let mut response = empty_response();
        response.headers_mut().insert(
            HEADER_X_TS_FASTLY_VERSION,
            HeaderValue::from_static("origin-value"),
        );

        apply_finalize_headers(&settings, None, &mut response);

        let header = |name: &str| response.headers().get(name).and_then(|v| v.to_str().ok());
        assert_eq!(
            header("x-ts-version"),
            Some(
                trusted_server_core::constants::TS_GIT_VERSION
                    .expect("should compile a git version into the test build")
            ),
            "should report the compiled-in git version as x-ts-version"
        );
        assert_eq!(
            header("x-ts-fastly-version"),
            std::env::var(ENV_FASTLY_SERVICE_VERSION).ok().as_deref(),
            "should report FASTLY_SERVICE_VERSION as x-ts-fastly-version"
        );
    }

    #[test]
    fn fastly_version_header_removes_inherited_value_when_unknown() {
        for service_version in [None, Some("bad\nvalue")] {
            let mut response = empty_response();
            response.headers_mut().insert(
                HEADER_X_TS_FASTLY_VERSION,
                HeaderValue::from_static("origin-value"),
            );

            apply_fastly_version_header(service_version, &mut response);

            assert!(
                response.headers().get(HEADER_X_TS_FASTLY_VERSION).is_none(),
                "should remove an inherited x-ts-fastly-version for {service_version:?}"
            );
        }
    }

    // ---------------------------------------------------------------------------
    // Synthesized response header tests
    // ---------------------------------------------------------------------------

    /// The fields `set` adds to a response without headers.
    fn synthesized_fields(set: &SynthesizedResponseHeaders) -> HeaderMap {
        let mut fields = HeaderMap::new();
        set.apply(&mut fields);
        fields
    }

    fn sample_geo(city: &str) -> GeoInfo {
        GeoInfo {
            city: Some(city.to_owned()),
            country: "US".to_owned(),
            continent: Some("NorthAmerica".to_owned()),
            coordinates: Some(trusted_server_core::platform::GeoCoordinates {
                latitude: 37.7749,
                longitude: -122.4194,
            }),
            metro_code: Some(807),
            region: Some("CA".to_owned()),
            asn: None,
        }
    }

    #[test]
    fn version_synthesized_headers_skip_a_service_version_with_surrounding_space() {
        for service_version in [" 42", "42 ", "\t42"] {
            let fields = version_synthesized_headers(Some(service_version));

            assert!(
                fields.get(HEADER_X_TS_FASTLY_VERSION).is_none(),
                "should leave out the unportable service version {service_version:?}"
            );
            assert_eq!(
                fields.get(trusted_server_core::constants::HEADER_X_TS_VERSION),
                synthesized_response_headers()
                    .get(trusted_server_core::constants::HEADER_X_TS_VERSION),
                "should keep the base set for {service_version:?}"
            );
            SynthesizedResponseHeaders::new(fields).expect("should keep a set EdgeZero installs");
        }
    }

    #[test]
    fn version_synthesized_headers_add_a_portable_service_version() {
        let fields = version_synthesized_headers(Some("42"));

        assert_eq!(
            fields
                .get(HEADER_X_TS_FASTLY_VERSION)
                .and_then(|value| value.to_str().ok()),
            Some("42"),
            "should add the service version to the base set"
        );
        assert!(
            version_synthesized_headers(None)
                .get(HEADER_X_TS_FASTLY_VERSION)
                .is_none(),
            "should add nothing when the service version is unset"
        );
    }

    #[test]
    fn per_request_synthesized_headers_carry_geo_version_and_operator_headers() {
        let settings = settings_with_response_headers(vec![("x-operator", "kept")]);

        let fields = synthesized_fields(&per_request_synthesized_headers(
            &settings,
            Some(&sample_geo("San Francisco")),
        ));

        for (name, value) in [
            ("x-geo-city", "San Francisco"),
            ("x-geo-country", "US"),
            ("x-geo-info-available", "true"),
            ("x-operator", "kept"),
        ] {
            assert_eq!(
                fields.get(name).and_then(|value| value.to_str().ok()),
                Some(value),
                "should synthesize {name}"
            );
        }
        assert_eq!(
            fields.get(trusted_server_core::constants::HEADER_X_TS_VERSION),
            synthesized_response_headers().get(trusted_server_core::constants::HEADER_X_TS_VERSION),
            "should synthesize the git version"
        );
    }

    #[test]
    fn per_request_synthesized_headers_report_unavailable_geo() {
        let fields = synthesized_fields(&per_request_synthesized_headers(
            &settings_with_response_headers(vec![]),
            None,
        ));

        assert_eq!(
            fields
                .get(HEADER_X_GEO_INFO_AVAILABLE)
                .and_then(|value| value.to_str().ok()),
            Some("false"),
            "should synthesize x-geo-info-available: false without geo"
        );
    }

    #[test]
    fn per_request_synthesized_headers_leave_out_unportable_and_forbidden_values() {
        let settings = settings_with_response_headers(vec![
            ("content-type", "text/plain"),
            ("x-operator", " padded"),
            ("x-kept", "kept"),
        ]);

        let fields = synthesized_fields(&per_request_synthesized_headers(
            &settings,
            Some(&sample_geo("Zürich")),
        ));

        assert!(
            fields.get("x-geo-city").is_none(),
            "should leave out a geo city with accents"
        );
        assert_eq!(
            fields
                .get("x-geo-country")
                .and_then(|value| value.to_str().ok()),
            Some("US"),
            "should keep the other geo headers"
        );
        assert!(
            fields.get("content-type").is_none(),
            "should leave out an operator field EdgeZero forbids"
        );
        assert!(
            fields.get("x-operator").is_none(),
            "should leave out an operator value with a leading space"
        );
        assert_eq!(
            fields.get("x-kept").and_then(|value| value.to_str().ok()),
            Some("kept"),
            "should keep the portable operator fields"
        );
    }

    #[test]
    fn per_request_synthesized_headers_leave_out_a_non_ascii_geo_city_without_warning() {
        let settings = settings_with_response_headers(vec![]);
        let geo = sample_geo("Zürich");

        for request in 1..=2 {
            let capture = LogCapture::start();
            let fields =
                synthesized_fields(&per_request_synthesized_headers(&settings, Some(&geo)));
            let records = capture.take_all();
            drop(capture);

            assert!(
                records.is_empty(),
                "should not warn about the geo city on request {request}"
            );
            assert!(
                fields.get("x-geo-city").is_none(),
                "should leave the unportable city out of the set on request {request}"
            );
        }

        let mut routed = empty_response();
        apply_finalize_headers(&settings, Some(&geo), &mut routed);
        assert_eq!(
            routed
                .headers()
                .get("x-geo-city")
                .map(HeaderValue::as_bytes),
            Some("Zürich".as_bytes()),
            "should keep the city on the routed response"
        );
    }

    #[test]
    fn unsynthesizable_operator_entries_warn_once_at_settings_load_not_per_request() {
        let settings = settings_with_response_headers(vec![
            ("content-type", "text/plain"),
            ("x-operator", " padded"),
            ("x-kept", "kept"),
        ]);

        let capture = LogCapture::start();
        warn_unsynthesizable_operator_response_headers(&settings);
        let at_load = capture.take_all();
        for _ in 0..2 {
            let _set = per_request_synthesized_headers(&settings, None);
        }
        let per_request = capture.take_all();
        drop(capture);

        let mut warned: Vec<&str> = at_load
            .iter()
            .filter(|record| record.level == log::Level::Warn)
            .filter_map(|record| {
                ["content-type", "x-operator", "x-kept"]
                    .into_iter()
                    .find(|name| record.message.contains(&format!("`{name}`")))
            })
            .collect();
        warned.sort_unstable();
        assert_eq!(
            (at_load.len(), warned),
            (2, vec!["content-type", "x-operator"]),
            "should warn once for each operator entry the set leaves out"
        );
        assert!(
            per_request.is_empty(),
            "should not warn again for each request"
        );
    }

    #[test]
    fn per_request_synthesized_headers_fall_back_to_version_headers_over_bounds() {
        let operator: Vec<(String, String)> = (0..40)
            .map(|index| (format!("x-operator-{index}"), "value".to_owned()))
            .collect();
        let settings = settings_with_response_headers(
            operator
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str()))
                .collect(),
        );

        let fields = synthesized_fields(&per_request_synthesized_headers(&settings, None));

        let service_version = std::env::var(ENV_FASTLY_SERVICE_VERSION).ok();
        assert_eq!(
            fields,
            version_synthesized_headers(service_version.as_deref()),
            "should keep only the version headers when the set exceeds 32 fields"
        );
    }
}
