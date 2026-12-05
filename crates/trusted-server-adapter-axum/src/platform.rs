use std::net::IpAddr;
use std::sync::{Arc, OnceLock};

use edgezero_adapter_axum::context::AxumRequestContext;
use edgezero_adapter_axum::diagnostics::NativeIngressMetadata;
use edgezero_core::context::RequestContext;
use edgezero_core::error::EdgeError;
use edgezero_core::http::{HeaderValue, Request, Uri, header};
use error_stack::Report;
use trusted_server_core::http_util::RequestInfo;
use trusted_server_core::outbound::request_outbound_client;
use trusted_server_core::platform::{
    ClientInfo, GeoInfo, PlatformError, PlatformGeo, PlatformKvStore, RuntimeServices,
    UnavailableKvStore,
};

/// Reader geography is unavailable on native, regardless of deployment region.
pub struct AxumPlatformGeo;

impl PlatformGeo for AxumPlatformGeo {
    fn lookup(&self, _client_ip: Option<IpAddr>) -> Result<Option<GeoInfo>, Report<PlatformError>> {
        Ok(None)
    }
}

/// Install checked public URL facts without consuming or replacing the request body.
///
/// Raw forwarding headers are never consulted. Managed ingress validates proxy
/// trust and syntax before creating this metadata. Requests outside the native
/// runner remain unchanged, for explicit-services router tests and other adapters.
///
/// # Errors
///
/// Returns a bad-request error when checked public URI/Host facts cannot be represented.
pub(crate) fn apply_native_ingress(request: &mut Request) -> Result<(), EdgeError> {
    let Some(metadata) = request.extensions().get::<NativeIngressMetadata>() else {
        return Ok(());
    };
    let info = RequestInfo {
        host: metadata
            .effective_host()
            .authority()
            .unwrap_or_default()
            .to_owned(),
        scheme: metadata.effective_scheme().as_str().to_owned(),
    };
    // Some core consumers read URI/Host directly rather than RequestInfo.
    // Normalize all three representations from the same checked facts so an
    // absolute request target cannot override the selected public scheme.
    let uri = Uri::builder()
        .scheme(info.scheme.as_str())
        .authority(info.host.as_str())
        .path_and_query(
            request
                .uri()
                .path_and_query()
                .map_or("/", |path| path.as_str()),
        )
        .build()
        .map_err(|_| {
            EdgeError::bad_request("native request has no representable checked public URI")
        })?;
    let host = HeaderValue::from_str(&info.host).map_err(|_| {
        EdgeError::bad_request("native request has no representable checked public host")
    })?;
    *request.uri_mut() = uri;
    request.headers_mut().insert(header::HOST, host);
    request.extensions_mut().insert(info);
    Ok(())
}

/// Construct request-local runtime services from initialized immutable stores.
///
/// The `EdgeZero` outbound client (with the proxy marker turned off) and
/// monotonic clock come from the incoming request. Only dependency handles are
/// shared; checked visitor metadata is read afresh.
///
/// # Errors
///
/// Returns an [`EdgeError`] when startup has not installed the immutable store
/// snapshot or the request carries no outbound client. There is no environment
/// fallback.
pub fn build_runtime_services(ctx: &RequestContext) -> Result<RuntimeServices, EdgeError> {
    let snapshot = ctx
        .extensions()
        .get::<Arc<crate::startup::NativeStoreSnapshot>>()
        .ok_or_else(|| {
            EdgeError::service_unavailable(
                "native prepared-store snapshot is missing; initialize the application before serving",
            )
        })?;
    let outbound_client = request_outbound_client(ctx)?;
    let client_ip = ctx
        .extensions()
        .get::<NativeIngressMetadata>()
        .and_then(NativeIngressMetadata::effective_client)
        .or_else(|| {
            ctx.extensions()
                .get::<AxumRequestContext>()
                .and_then(|c| c.remote_addr)
                .map(|addr| addr.ip())
        });

    static KV: OnceLock<Arc<dyn PlatformKvStore>> = OnceLock::new();
    static GEO: OnceLock<Arc<dyn PlatformGeo>> = OnceLock::new();

    Ok(RuntimeServices::builder()
        .timer(native_timer())
        .config_store(Arc::clone(&snapshot.config_store))
        .secret_store(Arc::clone(&snapshot.secret_store))
        .kv_store(Arc::clone(KV.get_or_init(|| Arc::new(UnavailableKvStore))))
        .outbound_client(outbound_client)
        .clock(ctx.monotonic_clock())
        .geo(Arc::clone(GEO.get_or_init(|| Arc::new(AxumPlatformGeo))))
        .client_info(ClientInfo {
            client_ip,
            ..ClientInfo::default()
        })
        .build())
}

struct AxumTimer;

impl trusted_server_core::platform::PlatformTimer for AxumTimer {
    fn delay(&self, duration: std::time::Duration) -> futures::future::LocalBoxFuture<'static, ()> {
        Box::pin(async move { tokio::time::sleep(duration).await })
    }
}

fn native_timer() -> Arc<dyn trusted_server_core::platform::PlatformTimer> {
    static TIMER: OnceLock<Arc<dyn trusted_server_core::platform::PlatformTimer>> = OnceLock::new();
    Arc::clone(TIMER.get_or_init(|| Arc::new(AxumTimer)))
}

#[cfg(test)]
mod tests {
    use edgezero_core::body::Body;
    use edgezero_core::http::request_builder;
    use trusted_server_core::platform::HttpClient;
    use trusted_server_core::test_support::scripted_client::ScriptedHttpClient;

    use super::*;

    fn context_with_snapshot_and_client(
        snapshot: Option<Arc<crate::startup::NativeStoreSnapshot>>,
        client: Option<HttpClient>,
    ) -> RequestContext {
        let mut request = request_builder()
            .body(Body::empty())
            .expect("should build a request");
        if let Some(snapshot) = snapshot {
            request.extensions_mut().insert(snapshot);
        }
        if let Some(client) = client {
            request.extensions_mut().insert(client);
        }
        RequestContext::new(request, edgezero_core::params::PathParams::default())
    }

    #[test]
    fn runtime_services_carry_the_context_client_with_the_proxy_marker_off() {
        let client = HttpClient::with_client(ScriptedHttpClient::forbidding());
        assert!(
            client.proxy_marker_enabled(),
            "should start from a client whose marker is on"
        );
        let context = context_with_snapshot_and_client(
            Some(Arc::new(crate::startup::NativeStoreSnapshot::empty())),
            Some(client),
        );

        let services = build_runtime_services(&context).expect("should build runtime services");

        assert!(
            !services.outbound_client().proxy_marker_enabled(),
            "should turn the proxy marker off on the context client"
        );
    }

    #[test]
    fn runtime_services_reject_a_request_without_an_outbound_client() {
        let context = context_with_snapshot_and_client(
            Some(Arc::new(crate::startup::NativeStoreSnapshot::empty())),
            None,
        );

        let error = build_runtime_services(&context)
            .expect_err("should reject a request with no outbound client");

        assert_eq!(
            error.status(),
            edgezero_core::http::StatusCode::INTERNAL_SERVER_ERROR,
            "should answer a missing client with an internal error"
        );
        assert_eq!(
            error.to_string(),
            "internal error: request has no outbound client",
            "should name the missing client"
        );
    }

    #[test]
    fn html_finalization_timer_is_shared_without_an_executor() {
        let first = native_timer();
        let second = native_timer();
        assert!(
            std::ptr::eq(first.as_ref(), second.as_ref()),
            "should share the stateless timer without requiring an executor"
        );
    }

    #[test]
    fn reader_geography_remains_unavailable() {
        assert!(
            AxumPlatformGeo
                .lookup(None)
                .expect("should look up geography")
                .is_none()
        );
        assert!(
            AxumPlatformGeo
                .lookup(Some("192.0.2.1".parse().expect("should parse client IP")))
                .expect("should look up geography")
                .is_none()
        );
    }

    #[test]
    fn missing_prepared_snapshot_fails_without_environment_fallback() {
        let context = context_with_snapshot_and_client(
            None,
            Some(HttpClient::with_client(ScriptedHttpClient::forbidding())),
        );
        assert!(
            build_runtime_services(&context).is_err(),
            "should require prepared stores"
        );
    }

    #[test]
    fn unmanaged_test_request_is_not_rewritten_from_raw_forwarding_headers() {
        let mut request = request_builder()
            .header("forwarded", "host=spoof.example.com;proto=https")
            .body(Body::from("body"))
            .expect("should build request");
        apply_native_ingress(&mut request).expect("should retain unmanaged test request");
        assert!(request.extensions().get::<RequestInfo>().is_none());
        assert_eq!(request.body().as_bytes(), Some(b"body".as_slice()));
    }
}
