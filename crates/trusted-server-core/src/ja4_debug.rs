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
use crate::response_privacy::enforce_terminal_private_cache_privacy;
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
            .and_then(|value| value.to_str().ok())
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
    enforce_terminal_private_cache_privacy(&mut response);
    response
}
