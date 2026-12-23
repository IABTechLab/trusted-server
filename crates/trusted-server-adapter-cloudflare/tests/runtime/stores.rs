//! Exercise actual Worker request services without adding production routes.
//!
//! These modules compile the same source as the production Worker without
//! linking its separate fetch export.

#[cfg(target_arch = "wasm32")]
#[path = "../../src/app.rs"]
/// Production application source used by the local fixture.
pub mod app;
#[cfg(target_arch = "wasm32")]
#[path = "../../src/middleware.rs"]
/// Production middleware source used by the local fixture.
pub mod middleware;
#[cfg(target_arch = "wasm32")]
#[path = "../../src/platform.rs"]
/// Production request-service source used by the local fixture.
pub mod platform;

#[cfg(target_arch = "wasm32")]
mod fixture {
    use bytes::Bytes;
    use edgezero_core::Body;
    use edgezero_core::app::{Hooks, StoresMetadata};
    use edgezero_core::context::RequestContext;
    use edgezero_core::error::EdgeError;
    use edgezero_core::http::{Method, Response};
    use edgezero_core::manifest::BakedManifest;
    use edgezero_core::router::RouterService;
    use trusted_server_core::platform::{KvError, StoreName};

    use crate::app::TrustedServerApp;
    use crate::platform::build_runtime_services;

    const KEY: &str = "current-kid";

    pub(crate) struct StoreFixture;

    impl Hooks for StoreFixture {
        fn manifest() -> BakedManifest {
            TrustedServerApp::manifest()
        }

        fn stores() -> StoresMetadata {
            TrustedServerApp::stores()
        }

        fn routes() -> Result<RouterService, EdgeError> {
            assert!(
                matches!(Self::manifest(), BakedManifest::Present(manifest)
                    if manifest.stores.kv.as_ref().is_some_and(|store|
                        store.ids.iter().any(|id| id == "trusted_server_kv"))),
                "should exercise the production KV declaration"
            );
            Ok(RouterService::builder()
                .route("/__runtime-kv/{operation}", Method::GET, exercise)
                .build())
        }
    }

    fn store_error(error: KvError) -> String {
        match error {
            KvError::Unavailable => "unavailable".to_owned(),
            error => format!("unexpected-store-error:{error:?}"),
        }
    }

    async fn exercise(ctx: RequestContext) -> Result<Response, EdgeError> {
        let services = build_runtime_services(&ctx)?;
        let operation = ctx.uri().path().rsplit('/').next().unwrap_or_default();
        let result = match operation {
            "put" => services
                .kv_store()
                .put_bytes(KEY, Bytes::from_static(b"runtime-sentinel"))
                .await
                .map(|()| "written".to_owned())
                .unwrap_or_else(store_error),
            "get" => services
                .kv_store()
                .get_bytes(KEY)
                .await
                .map(|value| {
                    value.map_or_else(
                        || "missing".to_owned(),
                        |value| format!("value:{}", String::from_utf8_lossy(&value)),
                    )
                })
                .unwrap_or_else(store_error),
            "delete" => services
                .kv_store()
                .delete(KEY)
                .await
                .map(|()| "deleted".to_owned())
                .unwrap_or_else(store_error),
            "config" | "config-missing" => services
                .config_store()
                .get(&StoreName::from("fixture-config"), KEY)
                .map(|_| "unexpected-config-value".to_owned())
                .unwrap_or_else(|_| "config-error".to_owned()),
            "secret" | "secret-missing" => services
                .secret_store()
                .get_bytes(&StoreName::from("fixture-secrets"), operation)
                .map(|value| format!("secret-bytes:{}", value.len()))
                .unwrap_or_else(|_| "secret-error".to_owned()),
            _ => "unknown-operation".to_owned(),
        };
        Ok(Response::new(Body::from(result)))
    }
}

#[cfg(target_arch = "wasm32")]
#[worker::event(fetch)]
async fn main(
    request: worker::Request,
    env: worker::Env,
    ctx: worker::Context,
) -> worker::Result<worker::Response> {
    let response = if request.path().starts_with("/__runtime-kv/") {
        edgezero_adapter_cloudflare::run_app::<fixture::StoreFixture>(request, env, ctx).await
    } else {
        app::set_cloudflare_env(env.clone());
        edgezero_adapter_cloudflare::run_app::<app::TrustedServerApp>(request, env, ctx).await
    };
    response.map_err(|error| worker::Error::RustError(format!("{error:?}")))
}
