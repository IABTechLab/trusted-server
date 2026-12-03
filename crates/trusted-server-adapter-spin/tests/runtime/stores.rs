//! Exercise the actual request services and synchronous bridges under Spin.
//!
//! The source modules are shared with the production component without linking
//! its separate entry export. Only this example exposes fixture routes.

#[cfg(all(feature = "spin", target_arch = "wasm32"))]
#[path = "../../src/app.rs"]
/// Production application source used by the local fixture.
pub mod app;
#[cfg(all(feature = "spin", target_arch = "wasm32"))]
#[path = "../../src/middleware.rs"]
/// Production middleware source used by the local fixture.
pub mod middleware;
#[cfg(all(feature = "spin", target_arch = "wasm32"))]
#[path = "../../src/platform.rs"]
/// Production request-service source used by the local fixture.
pub mod platform;

#[cfg(all(feature = "spin", target_arch = "wasm32"))]
mod fixture {
    use std::sync::Arc;
    use std::time::Duration;

    use bytes::Bytes;
    use edgezero_adapter_spin::config_store::SpinConfigStore;
    use edgezero_core::app::{Hooks, StoresMetadata};
    use edgezero_core::config_store::{
        BoundedStoreRead, ConfigStore, ConfigStoreError, ConfigStoreHandle,
    };
    use edgezero_core::context::RequestContext;
    use edgezero_core::error::EdgeError;
    use edgezero_core::http::{Method, Response};
    use edgezero_core::router::RouterService;
    use edgezero_core::time::{Deadline, MonotonicClock};
    use edgezero_core::{Body, ConfigValue};
    use trusted_server_core::platform::{KvError, PlatformConfigStore, StoreName};

    use crate::app::TrustedServerApp;
    use crate::platform::{ConfigStoreHandleAdapter, build_runtime_services};

    const KEY: &str = "current-kid";

    struct DelayedConfigStore(SpinConfigStore);

    #[async_trait::async_trait(?Send)]
    impl ConfigStore for DelayedConfigStore {
        async fn get(&self, key: &str) -> Result<Option<ConfigValue>, ConfigStoreError> {
            log::warn!("store fixture: begins suspended config read for {key}");
            spin_sdk::time::sleep(Duration::from_millis(100)).await;
            let result = self.0.get(key).await;
            log::warn!("store fixture: completes suspended config read for {key}");
            result
        }

        async fn get_bounded(
            &self,
            key: &str,
            clock: &MonotonicClock,
            deadline: Deadline,
            max_backend_bytes: u64,
            max_value_bytes: u64,
        ) -> Result<BoundedStoreRead<ConfigValue>, ConfigStoreError> {
            self.0
                .get_bounded(key, clock, deadline, max_backend_bytes, max_value_bytes)
                .await
        }
    }

    pub(crate) struct StoreFixture;

    impl Hooks for StoreFixture {
        fn stores() -> StoresMetadata {
            TrustedServerApp::stores()
        }

        fn routes() -> Result<RouterService, EdgeError> {
            Ok(RouterService::builder()
                .route("/__runtime-kv/{operation}", Method::GET, exercise)
                .build())
        }
    }

    fn store_error(error: KvError) -> String {
        match error {
            KvError::Unavailable => "unavailable".to_owned(),
            KvError::OpenFailed { reason } => format!("open-failed:{reason:?}"),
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
            "config" => services
                .config_store()
                .get(&StoreName::from("fixture-config"), KEY)
                .map(|value| format!("config:{value}"))
                .unwrap_or_else(|_| "config-error".to_owned()),
            "config-missing" => services
                .config_store()
                .get(&StoreName::from("fixture-config"), "missing-fixture-key")
                .map(|_| "unexpected-config-value".to_owned())
                .unwrap_or_else(|_| "config-error".to_owned()),
            "secret" | "secret-missing" => services
                .secret_store()
                .get_bytes(&StoreName::from("fixture-secrets"), operation)
                .map(|value| format!("secret-bytes:{}", value.len()))
                .unwrap_or_else(|_| "secret-error".to_owned()),
            "direct-config" | "delayed-config" => {
                let store = DelayedConfigStore(SpinConfigStore::for_label("default".to_owned()));
                if operation == "direct-config" {
                    store
                        .get(KEY)
                        .await
                        .expect("should complete the direct suspended host operation")
                        .expect("should read the seeded default-label key")
                        .as_str()
                        .to_owned()
                } else {
                    ConfigStoreHandleAdapter(ConfigStoreHandle::new(Arc::new(store)))
                        .get(&StoreName::from("fixture-config"), KEY)
                        .expect("should complete the actual synchronous config bridge")
                }
            }
            _ => "unknown-operation".to_owned(),
        };
        Ok(Response::new(Body::from(result)))
    }
}

#[cfg(all(feature = "spin", target_arch = "wasm32"))]
#[spin_sdk::http_service]
async fn handle(request: spin_sdk::http::Request) -> edgezero_adapter_spin::SpinResponse {
    if request.uri().path().starts_with("/__runtime-kv/") {
        edgezero_adapter_spin::run_app::<fixture::StoreFixture>(request)
            .await
            .expect("should dispatch the local store fixture")
    } else {
        edgezero_adapter_spin::run_app::<app::TrustedServerApp>(request)
            .await
            .expect("should dispatch the ordinary production routes")
    }
}
