//! Opt-in diagnostic for the network signals captured on this request.

use edgezero_core::body::Body;
use edgezero_core::client_info::ViewerTlsValue;
use edgezero_core::context::RequestContext;
use edgezero_core::error::EdgeError;
use edgezero_core::http::{HeaderValue, Response, header};
use edgezero_core::ja4::CapturedJa4;
use edgezero_core::router::RouterBuilder;

use crate::http_util::endpoint_turned_off_response;
use crate::platform::ClientInfo;
use crate::response_privacy::{FixedRepresentationHeaders, enforce_terminal_private_cache_privacy};
use crate::settings::DebugConfig;

const PATH: &str = "/_ts/debug/ja4";
const UNAVAILABLE: &str = "unavailable";

/// Reserve the diagnostic GET behind the adapter's normal authentication.
///
/// # Examples
///
/// ```
/// use edgezero_core::router::RouterService;
/// use trusted_server_core::{ja4_debug, settings::DebugConfig};
/// let router = ja4_debug::mount(RouterService::builder(), &DebugConfig::default()).build();
/// ```
#[must_use]
pub fn mount(router: RouterBuilder, debug: &DebugConfig) -> RouterBuilder {
    let enabled = debug.ja4_endpoint_enabled;
    router.get(PATH, move |ctx: RequestContext| async move {
        Ok::<_, EdgeError>(if enabled {
            diagnostic(&ctx)
        } else {
            endpoint_turned_off_response(PATH, "debug.ja4_endpoint_enabled")
        })
    })
}

fn diagnostic(ctx: &RequestContext) -> Response {
    let ja4 = match ctx.ja4() {
        Some(CapturedJa4::Captured { fingerprint, .. }) => fingerprint.as_str(),
        Some(CapturedJa4::Unavailable(_)) | None => UNAVAILABLE,
    };
    let client = ctx.client_info();
    let cipher = client
        .and_then(|info| info.tls_cipher().captured())
        .map_or(UNAVAILABLE, ViewerTlsValue::as_str);
    let tls_version = client
        .and_then(|info| info.tls_version().captured())
        .map_or(UNAVAILABLE, ViewerTlsValue::as_str);

    // Only Fastly supplies H2, in Trusted Server's own request extension.
    let h2 = ctx
        .extensions()
        .get::<ClientInfo>()
        .and_then(|info| info.h2_fingerprint.as_deref())
        .filter(|value| !value.is_empty())
        .unwrap_or(UNAVAILABLE);
    let header = |name: &str| {
        ctx.headers()
            .get(name)
            .and_then(|value| std::str::from_utf8(value.as_bytes()).ok())
    };
    let ua = header("user-agent").unwrap_or("none");
    let mobile = header("sec-ch-ua-mobile").unwrap_or("not sent");
    let platform = header("sec-ch-ua-platform").unwrap_or("not sent");

    let body = format!(
        "ja4:         {ja4}\n\
         h2_fp:       {h2}\n\
         cipher:      {cipher}\n\
         tls_version: {tls_version}\n\
         user-agent:  {ua}\n\
         ch-mobile:   {mobile}\n\
         ch-platform: {platform}\n"
    );
    let mut response = Response::new(Body::from(body));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response.headers_mut().insert(
        header::VARY,
        HeaderValue::from_static("User-Agent, Sec-CH-UA-Mobile, Sec-CH-UA-Platform"),
    );
    response.extensions_mut().insert(FixedRepresentationHeaders);
    enforce_terminal_private_cache_privacy(&mut response);
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use edgezero_core::http::request_builder;
    use edgezero_core::router::RouterService;

    use crate::response_privacy::{
        apply_identity_response_headers_with_cache_privacy,
        apply_response_headers_with_cache_privacy,
    };
    use crate::test_support::tests::create_test_settings;

    fn router(enabled: bool) -> RouterService {
        let debug = DebugConfig {
            ja4_endpoint_enabled: enabled,
            ..DebugConfig::default()
        };
        mount(RouterService::builder(), &debug).build()
    }

    #[tokio::test]
    async fn debug_route_contract() {
        crate::test_support::ja4::assert_debug_route(router).await;
    }

    #[tokio::test]
    async fn only_enabled_diagnostics_keep_their_headers_across_both_passes() {
        let mut settings = create_test_settings();
        settings.response_headers = [
            ("Content-Type".to_owned(), "application/json".to_owned()),
            ("Vary".to_owned(), "Accept-Encoding".to_owned()),
        ]
        .into();
        for enabled in [true, false] {
            let request = request_builder()
                .uri(PATH)
                .body(Body::empty())
                .expect("should build request");
            let mut response = router(enabled)
                .oneshot(request)
                .await
                .expect("should route GET");

            apply_identity_response_headers_with_cache_privacy(&settings, &mut response);
            apply_response_headers_with_cache_privacy(&settings, &mut response);

            let (content_type, vary) = if enabled {
                (
                    "text/plain; charset=utf-8",
                    "User-Agent, Sec-CH-UA-Mobile, Sec-CH-UA-Platform",
                )
            } else {
                ("application/json", "Accept-Encoding")
            };
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                content_type,
                "should protect only the diagnostic media type"
            );
            assert_eq!(
                response.headers()[header::VARY],
                vary,
                "should protect only the diagnostic vary fields"
            );
        }
    }

    #[tokio::test]
    async fn reflects_utf8_and_falls_back_only_for_unreadable_values() {
        let request = request_builder()
            .uri(PATH)
            .header(header::USER_AGENT, "Fixture/café".as_bytes())
            .header("sec-ch-ua-mobile", &b"\xff"[..])
            .header("sec-ch-ua-platform", "\"Exämple\"".as_bytes())
            .body(Body::empty())
            .expect("should build request with opaque header bytes");

        let response = router(true)
            .oneshot(request)
            .await
            .expect("should serve diagnostic");
        let body = response
            .body()
            .as_bytes()
            .expect("should buffer diagnostic");
        assert!(
            body.ends_with(
                "user-agent:  Fixture/café\nch-mobile:   not sent\nch-platform: \"Exämple\"\n"
                    .as_bytes()
            ),
            "should preserve valid UTF-8 independently of a malformed hint"
        );
    }
}
