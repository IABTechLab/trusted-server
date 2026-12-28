use core::future::Future;
use core::pin::Pin;
use std::sync::{Arc, OnceLock};

use edgezero_core::app::{App, Hooks, StoreMetadata, StoresMetadata};
use edgezero_core::context::RequestContext;
use edgezero_core::error::EdgeError;
use edgezero_core::http::{
    HeaderValue, Method, Request, RequestParts, Response, StatusCode, header,
};
use edgezero_core::key_value_store::{KvError, KvHandle};
use edgezero_core::outbound::ResponseDecoding;
use edgezero_core::router::{RouterBuilder, RouterService};
use error_stack::Report;
use trusted_server_core::auction::{
    AuctionOrchestrator, build_orchestrator_with_plan, compile_auction_plan,
};
use trusted_server_core::cache_policy::EdgeCacheHeader;
#[cfg(any(test, target_arch = "wasm32"))]
use trusted_server_core::config_payload::CONFIG_BLOB_KEY;
#[cfg(target_arch = "wasm32")]
use trusted_server_core::config_payload::{DEFAULT_SECRET_STORE_ID, settings_from_config_blob};
use trusted_server_core::ec::admin::deny_admin_diagnostic_fallback;
use trusted_server_core::ec::app::{
    BufferedDispatch, EC_PATH, EC_ROUTE_METHODS, EcRoute, IdentityApp, IdentityPlatform,
};
use trusted_server_core::ec::kv_backend::EcKvStore;
use trusted_server_core::ec::rate_limiter::NoRateLimit;
use trusted_server_core::ec::record_backend::{EcRecordLayout, LazyRecordEcKvStore};
use trusted_server_core::ec::storage::{EcRuntime, EcStorageSelection};
use trusted_server_core::edge_app::{install_edge_policies, synthesized_response_headers};
use trusted_server_core::error::{TrustedServerError, http_error};
use trusted_server_core::health::{ProbePreDispatchHook, StartupState, startup_unavailable_router};
use trusted_server_core::integrations::IntegrationRegistry;
#[cfg(target_arch = "wasm32")]
use trusted_server_core::platform::StoreName;
use trusted_server_core::platform::{ClientInfo, GeoInfo, HttpClient, RuntimeServices};
use trusted_server_core::publisher::{
    PAGE_BIDS_LEGACY_PATH, PAGE_BIDS_PATH, PublisherOriginOptions, page_bids_preflight_denied,
    publisher_input_cap,
};
use trusted_server_core::settings::Settings;
use trusted_server_core::trace::{TraceMetadata, TracePreDispatchHook};

use crate::middleware::{AuthMiddleware, FinalizeResponseMiddleware, SanitizeRequestMiddleware};
use crate::platform::{build_runtime_services, cloudflare_country};

// ---------------------------------------------------------------------------
// AppState
// ---------------------------------------------------------------------------

const EC_STORE: &str = "trusted_server_kv";

/// One fetch owns both the router and the slot filled during dispatch.
/// Core mounts capture the identity app before `EdgeZero` prepares the registry.
#[derive(Clone, Default)]
struct RecordBinding(Arc<OnceLock<KvHandle>>);

impl RecordBinding {
    fn store(&self) -> LazyRecordEcKvStore {
        let slot = Arc::clone(&self.0);
        LazyRecordEcKvStore::new(
            EC_STORE.to_owned(),
            Box::new(move |_| slot.get().cloned().ok_or(KvError::Unavailable)),
        )
    }
}

#[async_trait::async_trait(?Send)]
impl edgezero_core::middleware::Middleware for RecordBinding {
    async fn handle(
        &self,
        ctx: RequestContext,
        next: edgezero_core::middleware::Next<'_>,
    ) -> Result<Response, EdgeError> {
        let handle = ctx.kv_store(EC_STORE).ok_or(KvError::Unavailable)?;
        self.0
            .set(handle)
            .map_err(|_| EdgeError::validation("Cloudflare EC binding reused across fetches"))?;
        next.run(ctx).await
    }
}

/// Application state for one Cloudflare fetch.
pub struct AppState {
    settings: Arc<Settings>,
    orchestrator: Arc<AuctionOrchestrator>,
    registry: Arc<IntegrationRegistry>,
    binding: Option<RecordBinding>,
    identity: Arc<IdentityApp>,
    services: Option<RuntimeServices>,
}

/// Older Cloudflare bindings used this JSON property before config stores adopted
/// the manifest-derived default.
///
/// Remove this fallback only when support for those bindings is deliberately retired.
#[cfg(any(test, target_arch = "wasm32"))]
const LEGACY_CONFIG_BLOB_KEY: &str = "app_config";

#[cfg(any(test, target_arch = "wasm32"))]
#[derive(Debug, Eq, PartialEq, derive_more::Display)]
enum CloudflareConfigEnvelopeError {
    #[display(
        "Cloudflare TRUSTED_SERVER_CONFIG has no `{primary_key}` or legacy `{legacy_key}` property"
    )]
    Missing {
        primary_key: &'static str,
        legacy_key: &'static str,
    },
    #[display("Cloudflare TRUSTED_SERVER_CONFIG value at `{key}` must be a string")]
    NonString { key: &'static str },
}

#[cfg(any(test, target_arch = "wasm32"))]
impl core::error::Error for CloudflareConfigEnvelopeError {}

#[cfg(target_arch = "wasm32")]
fn settings_from_cloudflare_config_json(
    env: &worker::Env,
) -> Result<Settings, Report<TrustedServerError>> {
    let raw_config = env.var("TRUSTED_SERVER_CONFIG").map_err(|_| {
        Report::new(TrustedServerError::Configuration {
            message: "Cloudflare TRUSTED_SERVER_CONFIG is required".to_string(),
        })
        .attach(format!(
            "set TRUSTED_SERVER_CONFIG to JSON containing the `{CONFIG_BLOB_KEY}` blob envelope"
        ))
    })?;
    let value: serde_json::Value =
        serde_json::from_str(&raw_config.to_string()).map_err(|error| {
            Report::new(TrustedServerError::Configuration {
                message: "invalid Cloudflare TRUSTED_SERVER_CONFIG JSON".to_string(),
            })
            .attach(format!("failed to parse TRUSTED_SERVER_CONFIG: {error}"))
        })?;
    let envelope = cloudflare_config_envelope(&value).map_err(|error| {
        Report::new(TrustedServerError::Configuration {
            message: error.to_string(),
        })
    })?;
    let secret_store = crate::platform::CloudflareSecretStoreAdapter { env: env.clone() };
    let default_secret_store = StoreName::from(DEFAULT_SECRET_STORE_ID);
    settings_from_config_blob(envelope, &secret_store, &default_secret_store)
}

#[cfg(any(test, target_arch = "wasm32"))]
fn cloudflare_config_envelope(
    value: &serde_json::Value,
) -> Result<&str, CloudflareConfigEnvelopeError> {
    match value.get(CONFIG_BLOB_KEY).filter(|envelope| {
        // Treat a blank placeholder as absent so a populated legacy property
        // remains usable during migration.
        envelope.as_str() != Some("")
    }) {
        Some(envelope) => envelope
            .as_str()
            .ok_or(CloudflareConfigEnvelopeError::NonString {
                key: CONFIG_BLOB_KEY,
            }),
        None => match value.get(LEGACY_CONFIG_BLOB_KEY) {
            Some(envelope) => envelope
                .as_str()
                .ok_or(CloudflareConfigEnvelopeError::NonString {
                    key: LEGACY_CONFIG_BLOB_KEY,
                }),
            None => Err(CloudflareConfigEnvelopeError::Missing {
                primary_key: CONFIG_BLOB_KEY,
                legacy_key: LEGACY_CONFIG_BLOB_KEY,
            }),
        },
    }
}

/// Build the application state from explicit settings.
///
/// # Errors
///
/// Returns an error when the auction orchestrator or the integration
/// registry fail to initialise.
fn build_state_with_settings(
    settings: Settings,
) -> Result<Arc<AppState>, Report<TrustedServerError>> {
    build_state_with_services(settings, None)
}

fn build_state_with_services(
    mut settings: Settings,
    services: Option<RuntimeServices>,
) -> Result<Arc<AppState>, Report<TrustedServerError>> {
    let binding = match settings.ec.resolve_storage(EcRuntime::Cloudflare)? {
        None => {
            // Core can renew an unread EC without store I/O. On Cloudflare,
            // omitting record storage opts out of renewal as well as issuance.
            settings.ec.sliding_refresh = false;
            None
        }
        Some(EcStorageSelection::Records(EC_STORE)) => Some(RecordBinding::default()),
        Some(_) => {
            return Err(Report::new(TrustedServerError::Configuration {
                message: format!(
                    "Cloudflare ec.storage.store must name the declared {EC_STORE} record store"
                ),
            }));
        }
    };
    settings.proxy.prepare_runtime()?;
    settings.warn_unsupported_auction_events("cloudflare");
    let plan = Arc::new(compile_auction_plan(&settings)?);
    trusted_server_core::auction::plan::reject_auction_mtls(&plan, "Cloudflare")?;
    let orchestrator = build_orchestrator_with_plan(Arc::clone(&plan), &settings)?;
    let registry = IntegrationRegistry::with_plan(&settings, plan)?;

    let settings = Arc::new(settings);
    let providers = trusted_server_identity_providers::identity_providers(&settings)?;
    let identity = IdentityApp::build(
        Arc::clone(&settings),
        IdentityPlatform {
            providers: Some(providers),
            record_store: binding
                .as_ref()
                .map(|binding| Arc::new(binding.store()) as Arc<dyn EcKvStore + Send + Sync>),
            // As on Axum, the deployment edge owns throttling.
            rate_limiter: Some(Arc::new(NoRateLimit)),
        },
    )?;
    let registry = registry.with_identity_graph_available(identity.identity_graph().is_some());

    Ok(Arc::new(AppState {
        settings,
        orchestrator: Arc::new(orchestrator),
        registry: Arc::new(registry),
        binding,
        identity,
        services,
    }))
}

impl AppState {
    fn buffered(&self) -> BufferedDispatch<'_> {
        BufferedDispatch {
            identity: &self.identity,
            registry: &self.registry,
            orchestrator: &self.orchestrator,
            origin: PublisherOriginOptions {
                edge_header: EdgeCacheHeader::CloudflareCdnCacheControl,
                input_cap: Some(publisher_input_cap(
                    &self.settings,
                    PUBLISHER_ORIGIN_INPUT_BYTES,
                )),
                // Workers changes Accept-Encoding, so the origin's encoding
                // need not be one the browser accepted.
                response_decoding: ResponseDecoding::Decode,
            },
        }
    }

    fn services_for_request(&self, ctx: &RequestContext) -> Result<RuntimeServices, EdgeError> {
        self.services
            .clone()
            .map_or_else(|| build_runtime_services(ctx), Ok)
    }
}

// ---------------------------------------------------------------------------
// Handler factory
// ---------------------------------------------------------------------------

/// Wraps a core handler function in the standard request-scoped boilerplate:
/// build `RuntimeServices`, extract the `Request`, invoke the handler, and
/// convert any error into an HTTP error response.
///
/// Accepts both sync (`|s, svc, req| { ... }`) and async
/// (`|s, svc, req| async move { ... }`) closures.
type BoxedHandlerFuture = Pin<Box<dyn Future<Output = Result<Response, EdgeError>>>>;

fn make_handler<F, Fut>(
    state: Arc<AppState>,
    f: F,
) -> impl Fn(RequestContext) -> BoxedHandlerFuture + Clone + 'static
where
    F: Fn(Arc<AppState>, RuntimeServices, Request) -> Fut + Clone + 'static,
    Fut: Future<Output = Result<Response, Report<TrustedServerError>>> + 'static,
{
    move |ctx: RequestContext| {
        let s = Arc::clone(&state);
        let f = f.clone();
        Box::pin(async move {
            let services = s.services_for_request(&ctx)?;
            let mut req = ctx.into_request()?;
            if req.uri().path() == trusted_server_core::ec::consent_update::CONSENT_UPDATE_PATH {
                req = match IdentityApp::prepare_consent_update(&services, req).await {
                    Ok(request) => request,
                    Err(response) => return Ok(*response),
                };
            }
            if let Err(error) = trusted_server_core::integrations::gpt_diagnostics::prepare_request(
                &s.settings,
                &mut req,
            ) {
                return Ok(http_error(&error));
            }
            Ok(f(s, services, req).await.unwrap_or_else(|e| http_error(&e)))
        })
    }
}

// ---------------------------------------------------------------------------
// Publisher origin input cap
// ---------------------------------------------------------------------------

/// Largest publisher origin body the Cloudflare adapter collects before egress.
///
/// It keeps the 10 MiB limit the adapter's own client applied before the
/// publisher origin moved to `EdgeZero`'s client.
const PUBLISHER_ORIGIN_INPUT_BYTES: u64 = 10 * 1024 * 1024;

fn admin_key_management_not_supported() -> Response {
    let body = edgezero_core::body::Body::from(
        "Admin key management is not supported on Cloudflare Workers.\n\
         Use the Fastly adapter (via Viceroy or deployed) to rotate or deactivate keys.\n",
    );
    let mut response = Response::new(body);
    *response.status_mut() = StatusCode::NOT_IMPLEMENTED;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

fn cache_purge_not_supported() -> Response {
    let body = edgezero_core::body::Body::from(
        "Template cache purge is not supported on Cloudflare Workers.\n\
         Use the Fastly adapter (via Viceroy or deployed) to purge.\n",
    );
    let mut response = Response::new(body);
    *response.status_mut() = StatusCode::NOT_IMPLEMENTED;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

/// Builds the local `404 Not Found` returned for legacy `/admin/keys/*`
/// aliases on the Cloudflare adapter.
///
/// These non-`/_ts` aliases are not matched by the `^/_ts/admin` basic-auth
/// handler, so they fail closed locally rather than fall through to the
/// publisher fallback — which would forward the caller's `Authorization` header
/// and key-management payload to the origin, leaking admin credentials.
fn legacy_admin_alias_denied() -> Response {
    let mut response = Response::new(edgezero_core::body::Body::from("Not found\n"));
    *response.status_mut() = edgezero_core::http::StatusCode::NOT_FOUND;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

// ---------------------------------------------------------------------------
// Publisher fallback methods
// ---------------------------------------------------------------------------

/// HTTP methods the publisher fallback proxies, mirroring the Axum/Fastly
/// adapters so a transparent edge proxy handles HEAD, CORS preflights, and
/// non-GET/POST API calls rather than rejecting them.
fn publisher_fallback_methods() -> [Method; 7] {
    [
        Method::GET,
        Method::POST,
        Method::HEAD,
        Method::OPTIONS,
        Method::PUT,
        Method::PATCH,
        Method::DELETE,
    ]
}

/// Returns a [`RouterService`] that preserves probes and returns generic 503s on ordinary routes.
fn startup_error_router() -> RouterService {
    startup_unavailable_router(&publisher_fallback_methods())
}

// ---------------------------------------------------------------------------
// TrustedServerApp
// ---------------------------------------------------------------------------

/// Cloudflare hooks without an EC requirement (also used for startup errors).
pub type TrustedServerApp = WorkerApp<false>;

/// Record requirements and store metadata must agree before dispatch.
pub struct WorkerApp<const RECORDS: bool>;

impl<const RECORDS: bool> Hooks for WorkerApp<RECORDS> {
    fn configure(app: &mut App) -> Result<(), EdgeError> {
        if RECORDS {
            app.require_record_store(EC_STORE, EcRecordLayout)
                .map_err(|_| EdgeError::validation("invalid Cloudflare EC record declaration"))?;
        }
        install_edge_policies(app, synthesized_response_headers())
    }

    fn stores() -> StoresMetadata {
        StoresMetadata {
            kv: RECORDS.then_some(StoreMetadata {
                default: EC_STORE,
                ids: &[EC_STORE],
            }),
            ..StoresMetadata::default()
        }
    }

    fn name() -> &'static str {
        "TrustedServer"
    }

    fn routes() -> Result<RouterService, EdgeError> {
        // The hook has no Worker environment. Only fetch can construct a
        // configured router; keep direct calls on the unavailable router.
        Ok(startup_error_router())
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) async fn fetch(
    req: worker::Request,
    env: worker::Env,
    ctx: worker::Context,
) -> worker::Result<worker::Response> {
    use edgezero_core::env_config::EnvConfig;

    let key = "EDGEZERO__LOGGING__LEVEL";
    let level = EnvConfig::from_vars(env.var(key).ok().map(|value| (key, value.to_string())));
    edgezero_adapter_cloudflare::init_logger(edgezero_core::resolve_logging_level(&level))
        .map_err(|_| worker::Error::RustError("managed logger initialization failed".into()))?;
    let result = settings_from_cloudflare_config_json(&env).and_then(build_state_with_settings);
    let router = match result {
        Ok(state) => {
            let router = router_builder(&state).build();
            if state.binding.is_some() {
                return dispatch::<true>(router, req, env, ctx).await;
            }
            router
        }
        Err(report) => {
            log::error!(target: edgezero_core::BOOT_LOG_TARGET, "{report:?}");
            startup_error_router()
        }
    };
    dispatch::<false>(router, req, env, ctx).await
}

#[cfg(target_arch = "wasm32")]
async fn dispatch<const RECORDS: bool>(
    router: RouterService,
    req: worker::Request,
    env: worker::Env,
    ctx: worker::Context,
) -> worker::Result<worker::Response> {
    let app = App::from_router::<WorkerApp<RECORDS>>(
        router,
        edgezero_adapter_cloudflare::CLOUDFLARE_PLATFORM,
    )
    .map_err(|_| worker::Error::RustError("Cloudflare application configuration failed".into()))?;
    edgezero_adapter_cloudflare::dispatch_app::<WorkerApp<RECORDS>>(&app, req, env, ctx).await
}

impl TrustedServerApp {
    /// Build the full application router from explicit settings.
    ///
    /// Testing seam: cross-adapter parity tests use this to drive the router
    /// with known-good settings instead of the baked `get_settings()` result,
    /// whose embedded placeholder secrets fail validation by design.
    ///
    /// # Errors
    ///
    /// Returns an error when the auction orchestrator or the integration
    /// registry fail to initialise.
    pub fn routes_with_settings(
        settings: Settings,
    ) -> Result<RouterService, Report<TrustedServerError>> {
        let state = build_state_with_settings(settings)?;
        Ok(router_builder(&state).build())
    }

    /// Build the full application router from explicit settings, with `client`
    /// in router state.
    ///
    /// Testing seam: `EdgeZero` hands a client in router state to every
    /// request in place of the adapter's own, so an app served from this
    /// router on `EdgeZero`'s Axum test server starts no real transport.
    /// Production installs no client in router state.
    ///
    /// # Errors
    ///
    /// Returns an error when the auction orchestrator or the integration
    /// registry fail to initialise.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// let client = HttpClient::with_client(ScriptedHttpClient::forbidding());
    /// let router = TrustedServerApp::routes_with_settings_and_outbound_client(settings, client)?;
    /// ```
    pub fn routes_with_settings_and_outbound_client(
        settings: Settings,
        client: HttpClient,
    ) -> Result<RouterService, Report<TrustedServerError>> {
        let state = build_state_with_settings(settings)?;
        Ok(router_builder(&state).with_state(client).build())
    }

    /// Build the full router with explicit settings and runtime services.
    ///
    /// Each request receives a clone of the supplied services, allowing callers
    /// to exercise production routes with deterministic platform dependencies.
    /// The supplied client metadata applies to every request to this router.
    /// The services' outbound client also goes into router state, so an app
    /// served from this router starts no real `EdgeZero` transport.
    ///
    /// # Errors
    ///
    /// Returns an error when the auction orchestrator or integration registry
    /// cannot be initialized.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// let router = TrustedServerApp::routes_with_settings_and_services(settings, services)?;
    /// ```
    pub fn routes_with_settings_and_services(
        settings: Settings,
        services: RuntimeServices,
    ) -> Result<RouterService, Report<TrustedServerError>> {
        let client = services.outbound_client().clone();
        let state = build_state_with_services(settings, Some(services))?;
        Ok(router_builder(&state).with_state(client).build())
    }
}

/// Registers every route, middleware, and hook for `state` on a router builder.
fn router_builder(state: &Arc<AppState>) -> RouterBuilder {
    {
        let state = Arc::clone(state);
        let fallback = make_handler(Arc::clone(&state), |s, services, req| async move {
            if let Some(response) = deny_admin_diagnostic_fallback(&req) {
                return Ok(response);
            }
            let route = match req.uri().path() {
                trusted_server_core::ec::consent_update::CONSENT_UPDATE_PATH => {
                    EcRoute::ConsentUpdate
                }
                path if req.method() == Method::GET && path.starts_with("/static/tsjs=") => {
                    EcRoute::Tsjs
                }
                _ => EcRoute::Publisher,
            };
            s.buffered().dispatch(&services, req, route).await
        });

        let trace_state = Arc::clone(&state);
        let mut router = RouterService::builder()
            .pre_dispatch_hook(ProbePreDispatchHook::new(
                StartupState::Ready,
                Some(Arc::new(TracePreDispatchHook::new(
                    Arc::clone(&state.settings),
                    Arc::new(move |request| trace_metadata(&trace_state, request)),
                ))),
            ))
            // Outermost middleware: strips the configured trusted-client-IP
            // headers before anything else sees the request. Must stay first —
            // any middleware registered ahead of it would observe the
            // shared-secret authentication header.
            .middleware(SanitizeRequestMiddleware::new(Arc::clone(&state.settings)))
            .middleware(FinalizeResponseMiddleware::new(Arc::clone(&state.settings)))
            .middleware(AuthMiddleware::new(Arc::clone(&state.settings)));
        if let Some(binding) = &state.binding {
            router = router.middleware(binding.clone());
        }
        router = state.identity.mount(router);
        router = trusted_server_core::ja4_debug::mount(router, &state.settings.debug);
        for method in EC_ROUTE_METHODS {
            let ec_state = Arc::clone(&state);
            router = router.route(EC_PATH, method, move |ctx: RequestContext| {
                let state = Arc::clone(&ec_state);
                async move {
                    let services = state.services_for_request(&ctx)?;
                    Ok::<_, EdgeError>(
                        state
                            .buffered()
                            .ec_route(&services, ctx.into_request()?)
                            .await,
                    )
                }
            });
        }

        let handler = |route| {
            make_handler(Arc::clone(&state), move |s, services, req| async move {
                s.buffered().dispatch(&services, req, route).await
            })
        };
        router = router
            .get(
                "/.well-known/trusted-server.json",
                handler(EcRoute::TrustedServerDiscovery),
            )
            .post("/verify-signature", handler(EcRoute::VerifySignature))
            // Canonical admin key routes. These match `Settings::ADMIN_ENDPOINTS`
            // and the production basic-auth handler regex (`^/_ts/admin`), so they
            // are auth-gated under a production-shaped config.
            //
            // The legacy non-`/_ts` aliases (`/admin/keys/*`) are registered
            // below to a local 404 for every publisher-fallback method: the
            // production handler regex `^/_ts/admin` does not match them, and
            // letting them fall through would forward the caller's
            // `Authorization` header and key-management payload to the origin,
            // leaking admin credentials.
            .post("/_ts/admin/keys/rotate", |_ctx: RequestContext| async {
                Ok::<Response, EdgeError>(admin_key_management_not_supported())
            })
            .post("/_ts/admin/keys/deactivate", |_ctx: RequestContext| async {
                Ok::<Response, EdgeError>(admin_key_management_not_supported())
            })
            .post("/auction", handler(EcRoute::Auction))
            .get("/first-party/proxy", handler(EcRoute::FirstPartyProxy))
            .get("/first-party/click", handler(EcRoute::FirstPartyClick))
            .get("/first-party/sign", handler(EcRoute::FirstPartySign))
            .post("/first-party/sign", handler(EcRoute::FirstPartySign))
            // The click guard navigates here when an opaque origin blocks CORS.
            .get(
                "/first-party/proxy-rebuild",
                handler(EcRoute::FirstPartyProxyRebuild),
            )
            .post(
                "/first-party/proxy-rebuild",
                handler(EcRoute::FirstPartyProxyRebuild),
            );

        // SPA re-auction endpoint, registered on the canonical path and on the
        // deprecated `PAGE_BIDS_LEGACY_PATH` double-underscore alias. The alias
        // keeps tsjs bundles served before the `/_ts/page-bids` rename getting
        // ads on SPA navigations until they age out of browser caches.
        //
        // The OPTIONS preflight is denied on both so the GET handler's
        // `X-TSJS-Page-Bids` gate stays trustworthy — an alias that let the
        // preflight fall through to a permissive origin would reopen exactly
        // the cross-site hole the canonical path closes.
        let page_bids = handler(EcRoute::PageBids);
        let page_bids_preflight =
            make_handler(Arc::clone(&state), |_s, _services, _req| async move {
                Ok(page_bids_preflight_denied())
            });
        for path in [PAGE_BIDS_PATH, PAGE_BIDS_LEGACY_PATH] {
            router = router.route(path, Method::GET, page_bids.clone());
            router = router.route(path, Method::OPTIONS, page_bids_preflight.clone());
        }

        let cache_purge_unsupported =
            make_handler(Arc::clone(&state), |_s, _services, _req| async move {
                Ok(cache_purge_not_supported())
            });
        for method in publisher_fallback_methods() {
            router = router.route(
                "/_ts/admin/cache/purge",
                method,
                cache_purge_unsupported.clone(),
            );
        }

        // Bearer tokens and mapping bodies must never reach the origin.
        let identify = make_handler(Arc::clone(&state), |s, services, req| async move {
            s.identity.identify(&services, &req).await
        });
        let batch_sync = make_handler(Arc::clone(&state), |s, _services, req| async move {
            Ok(s.identity.batch_sync(req).await)
        });
        for method in publisher_fallback_methods() {
            router = router.route("/_ts/api/v1/identify", method.clone(), identify.clone());
            router = router.route("/_ts/api/v1/batch-sync", method, batch_sync.clone());
        }

        let legacy_admin_deny =
            make_handler(Arc::clone(&state), |_s, _services, _req| async move {
                Ok(legacy_admin_alias_denied())
            });
        for method in publisher_fallback_methods() {
            router = router.route(
                "/admin/keys/rotate",
                method.clone(),
                legacy_admin_deny.clone(),
            );
            router = router.route("/admin/keys/deactivate", method, legacy_admin_deny.clone());
        }

        for method in publisher_fallback_methods() {
            router = router.route("/", method.clone(), fallback.clone());
            router = router.route("/{*rest}", method, fallback.clone());
        }

        router
    }
}

fn trace_metadata(state: &AppState, request: &RequestParts) -> TraceMetadata {
    if let Some(services) = &state.services {
        let client_info = services.client_info().clone();
        let geo = client_info.client_ip.and_then(|client_ip| {
            services.geo().lookup(Some(client_ip)).unwrap_or_else(|_| {
                log::warn!("trace_geo_unavailable");
                None
            })
        });
        return TraceMetadata { client_info, geo };
    }
    let client_ip = request
        .headers
        .get("cf-connecting-ip")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok());
    let geo =
        cloudflare_country(&request.headers).map(|country| GeoInfo::country_region(country, None));
    TraceMetadata {
        client_info: ClientInfo {
            client_ip,
            ..ClientInfo::default()
        },
        geo,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_ec_storage_fails_before_route_or_provider_work() {
        for (provider, expected) in [
            ("fastly", "ec.storage.provider is unsupported"),
            ("records", "must name the declared trusted_server_kv"),
        ] {
            let mut settings = Settings::default();
            settings.ec.storage = Some(
                serde_json::from_value(serde_json::json!({
                    "provider": provider, "store": "undeclared"
                }))
                .expect("should parse pure provider settings"),
            );
            let error = build_state_with_settings(settings)
                .err()
                .expect("should reject unsupported EC storage before route work");
            assert!(
                format!("{error:?}").contains(expected),
                "should report {expected}"
            );
        }
        let mut settings = Settings::default();
        settings.ec.ec_store = Some("legacy-unsupported-binding".to_owned());
        assert!(
            build_state_with_settings(settings).is_err(),
            "should reject unsupported legacy selection before route or provider work"
        );
    }

    #[test]
    fn only_the_storage_enabled_worker_requires_the_ec_layout() {
        use edgezero_adapter_cloudflare::CLOUDFLARE_PLATFORM;
        use edgezero_core::record_store::RecordLayout;

        let plain =
            App::from_router::<TrustedServerApp>(startup_error_router(), CLOUDFLARE_PLATFORM)
                .expect("should build without EC storage");
        assert!(
            plain.record_store_requirements().is_empty(),
            "should not require records for startup failures"
        );
        assert!(
            TrustedServerApp::stores().kv.is_none(),
            "should not require an application binding"
        );
        let mut settings = aps_profile_settings();
        settings.ec.storage = Some(
            serde_json::from_value(serde_json::json!({
                "provider": "records", "store": EC_STORE
            }))
            .expect("should parse the selected EC store"),
        );
        let state = build_state_with_settings(settings).expect("should support explicit records");
        assert!(
            state.binding.is_some() && state.identity.identity_graph().is_some(),
            "should attach a graph to the selected binding"
        );
        let app = App::from_router::<WorkerApp<true>>(
            router_builder(&state).build(),
            CLOUDFLARE_PLATFORM,
        )
        .expect("should declare EC storage before dispatch");
        let metadata = WorkerApp::<true>::stores()
            .kv
            .expect("should declare the record store");
        assert_eq!(
            metadata.ids,
            &[EC_STORE],
            "should use the manifest EC store"
        );
        assert_eq!(
            app.record_store_requirements().get(metadata.default),
            Some(&RecordLayout::new(EcRecordLayout).expect("should have a valid layout")),
            "should require EC placement on the declared store"
        );
    }

    #[test]
    fn selected_handle_must_match_the_declared_layout() {
        use edgezero_core::record_store::{RecordKeyLayout, RecordLayout};
        use edgezero_core::store_registry::KvRegistry;
        use trusted_server_core::test_support::identity_conformance::RecordingStore;

        struct DifferentVersion;
        impl RecordKeyLayout for DifferentVersion {
            fn id(&self) -> &str {
                EcRecordLayout.id()
            }
            fn version(&self) -> u32 {
                EcRecordLayout.version() + 1
            }
            fn partition_prefix<'key>(&self, key: &'key str) -> Result<&'key str, KvError> {
                EcRecordLayout.partition_prefix(key)
            }
            fn validate(&self) -> Result<(), KvError> {
                EcRecordLayout.validate()
            }
            fn validate_partition(&self, prefix: &str) -> Result<(), KvError> {
                EcRecordLayout.validate_partition(prefix)
            }
        }

        let app = App::from_router::<WorkerApp<true>>(
            startup_error_router(),
            edgezero_adapter_cloudflare::CLOUDFLARE_PLATFORM,
        )
        .expect("should assemble EC requirements");
        let handle = RecordingStore::new(false).record_handle(
            RecordLayout::new(DifferentVersion).expect("should validate fixture layout"),
        );
        let registry = KvRegistry::single_id(EC_STORE.to_owned(), handle.clone());
        assert!(
            registry
                .validate_record_requirements(app.record_store_requirements())
                .is_err(),
            "Worker assembly must reject an incompatible handle before routing"
        );
        let binding = RecordBinding::default();
        assert!(
            binding.0.set(handle).is_ok(),
            "should supply the mismatched handle"
        );
        assert!(
            binding.store().store().is_err(),
            "the lazy opener must not consume a different layout"
        );
    }

    #[tokio::test]
    async fn request_binding_never_falls_back_to_a_different_default_or_ordinary_kv() {
        use edgezero_core::key_value_store::NoopKvStore;
        use edgezero_core::store_registry::KvRegistry;

        for id in ["other", EC_STORE] {
            let binding = RecordBinding::default();
            let store = binding.store();
            let router = RouterService::builder()
                .middleware(binding)
                .get("/", move |_ctx: RequestContext| async {
                    Ok::<_, EdgeError>(Response::new(edgezero_core::Body::empty()))
                })
                .build();
            let mut request = Request::new(edgezero_core::Body::empty());
            request.extensions_mut().insert(KvRegistry::single_id(
                id.to_owned(),
                KvHandle::new(Arc::new(NoopKvStore)),
            ));
            let response = router
                .oneshot(request)
                .await
                .expect("should dispatch binding probe");
            assert_eq!(
                response.status().is_success(),
                id == EC_STORE,
                "only the selected ID should reach the route"
            );
            assert!(
                store.store().is_err(),
                "ordinary KV must not be usable as a record store"
            );
        }
    }

    #[test]
    fn unsupported_providers_fail_startup() {
        for (case, use_mtls, diagnostic) in [
            (
                "mTLS auction provider",
                true,
                &[
                    "example-mtls",
                    "Cloudflare adapter cannot present client certificates",
                ][..],
            ),
            ("identity provider", false, &["example-kind"]),
        ] {
            let mut settings = aps_profile_settings();
            if use_mtls {
                let (id, provider) =
                    trusted_server_core::test_support::fixtures::mtls_auction_provider();
                settings.auction.providers.insert(id, provider);
            } else {
                settings.ec.identity_providers =
                    vec![trusted_server_core::test_support::fixtures::enabled_identity_provider()];
            }

            let Err(error) = build_state_with_settings(settings) else {
                panic!("{case}: should reject unsupported provider at startup");
            };

            let message = format!("{error:?}");
            for expected in diagnostic {
                assert!(
                    message.contains(expected),
                    "{case}: should report {expected}: {message}"
                );
            }
        }
    }

    fn aps_profile_settings() -> Settings {
        let mut settings = Settings::from_toml(
            r#"
                [[handlers]]
                path = "^/_ts/admin"
                username = "admin"
                password = "admin-password"

                [publisher]
                domain = "publisher.example"
                cookie_domain = ".publisher.example"
                origin_url = "https://origin.publisher.example"
                proxy_secret = "fictional-proxy-secret"

                [ec]
                passphrase = "fictional-secret-key-32-bytes-minimum"
            "#,
        )
        .expect("should parse startup test settings");
        settings.auction.providers.insert(
            "aps-main".parse().expect("should parse APS provider ID"),
            trusted_server_core::auction::ProviderConfig {
                allow_insecure_http: false,
                mtls: false,
                protocol: "openrtb-2.6".to_string(),
                profile: "aps".to_string(),
                endpoint: "https://aps.example/e/pb/bid".to_string(),
                timeout_ms: None,
                routing: trusted_server_core::auction::RoutingMode::AllEligible,
                notifications: trusted_server_core::auction::NotificationConfig::default(),
                profile_config: serde_json::json!({"account_id":"example-account"}),
            },
        );
        settings
    }

    #[test]
    fn startup_registers_aps_renderer_route() {
        let state = build_state_with_settings(aps_profile_settings())
            .expect("Cloudflare startup should register APS renderer");
        assert!(
            state.registry.has_route(
                &edgezero_core::http::Method::GET,
                "/integrations/aps/renderer"
            ),
            "Cloudflare startup registry should expose the APS renderer"
        );
    }

    #[test]
    fn cloudflare_config_selects_the_envelope_by_key_precedence() {
        for (case, value, expected) in [
            (
                "both keys",
                serde_json::json!({
                    LEGACY_CONFIG_BLOB_KEY: "legacy-envelope",
                    CONFIG_BLOB_KEY: "manifest-envelope",
                }),
                "manifest-envelope",
            ),
            (
                "legacy only",
                serde_json::json!({ LEGACY_CONFIG_BLOB_KEY: "legacy-envelope" }),
                "legacy-envelope",
            ),
            (
                "blank primary",
                serde_json::json!({
                    CONFIG_BLOB_KEY: "",
                    LEGACY_CONFIG_BLOB_KEY: "legacy-envelope",
                }),
                "legacy-envelope",
            ),
        ] {
            assert_eq!(
                cloudflare_config_envelope(&value),
                Ok(expected),
                "{case}: should load the expected envelope"
            );
        }

        for (case, value, expected, diagnostic) in [
            (
                "missing keys",
                serde_json::json!({}),
                CloudflareConfigEnvelopeError::Missing {
                    primary_key: CONFIG_BLOB_KEY,
                    legacy_key: LEGACY_CONFIG_BLOB_KEY,
                },
                Some(format!(
                    "Cloudflare TRUSTED_SERVER_CONFIG has no `{CONFIG_BLOB_KEY}` or legacy `{LEGACY_CONFIG_BLOB_KEY}` property"
                )),
            ),
            (
                "malformed primary beside valid legacy",
                serde_json::json!({
                    LEGACY_CONFIG_BLOB_KEY: "legacy-envelope",
                    CONFIG_BLOB_KEY: true,
                }),
                CloudflareConfigEnvelopeError::NonString {
                    key: CONFIG_BLOB_KEY,
                },
                None,
            ),
            (
                "malformed legacy",
                serde_json::json!({ LEGACY_CONFIG_BLOB_KEY: false }),
                CloudflareConfigEnvelopeError::NonString {
                    key: LEGACY_CONFIG_BLOB_KEY,
                },
                Some(
                    "Cloudflare TRUSTED_SERVER_CONFIG value at `app_config` must be a string"
                        .to_owned(),
                ),
            ),
        ] {
            let Err(error) = cloudflare_config_envelope(&value) else {
                panic!("{case}: should reject malformed configuration");
            };
            assert_eq!(
                error, expected,
                "{case}: should report the matching configuration error"
            );
            if let Some(diagnostic) = diagnostic {
                assert_eq!(
                    error.to_string(),
                    diagnostic,
                    "{case}: should report the affected keys"
                );
            }
        }
    }

    #[test]
    fn startup_loads_multi_provider_plan() {
        let mut settings = Settings::from_toml(
            r#"
                [[handlers]]
                path = "^/_ts/admin"
                username = "admin"
                password = "admin-password"

                [publisher]
                domain = "publisher.example"
                cookie_domain = ".publisher.example"
                origin_url = "https://origin.publisher.example"
                proxy_secret = "fictional-proxy-secret"

                [ec]
                passphrase = "fictional-secret-key-32-bytes-minimum"
            "#,
        )
        .expect("should parse startup test settings");
        settings.auction.enabled = true;
        settings.auction.providers =
            std::iter::IntoIterator::into_iter(["provider-a", "provider-b"])
                .map(|id| {
                    (
                        id.parse().expect("should parse provider ID"),
                        trusted_server_core::auction::ProviderConfig {
                            allow_insecure_http: false,
                            mtls: false,
                            protocol: "openrtb-2.6".to_string(),
                            profile: "standard".to_string(),
                            endpoint: format!("https://{id}.example/openrtb"),
                            timeout_ms: None,
                            routing: trusted_server_core::auction::RoutingMode::AllEligible,
                            notifications:
                                trusted_server_core::auction::NotificationConfig::default(),
                            profile_config: serde_json::json!({}),
                        },
                    )
                })
                .collect();

        let state = build_state_with_settings(settings)
            .expect("should load a multi-provider auction plan on Cloudflare");

        assert_eq!(
            state.orchestrator.provider_count(),
            2,
            "should register both configured providers"
        );
    }
}
#[cfg(test)]
mod trace_dispatch_tests {
    use super::*;
    use trusted_server_core::redacted::Redacted;
    use trusted_server_core::settings::TrustedClientIpConfig;
    use trusted_server_core::test_support::logging::LogCapture;
    use trusted_server_core::trace::TraceTerminalResponse;

    fn trace_settings(enabled: bool) -> Settings {
        Settings::from_toml(&format!(
            r#"
            [[handlers]]
            path = "^/_ts/admin"
            username = "example-user"
            password = "example-password"
            [publisher]
            domain = "publisher.example.com"
            cookie_domain = ".publisher.example.com"
            origin_url = "https://origin.example.com"
            proxy_secret = "fictional-proxy-secret"
            [ec]
            passphrase = "fictional-passphrase-at-least-32-bytes"
            [request_signing]
            enabled = false
            config_store_id = "fictional-config"
            secret_store_id = "fictional-secrets"
            [integrations.gpt_diagnostics]
            enabled = true
            trace_page_enabled = {enabled}
        "#
        ))
        .expect("should parse trace settings")
    }

    fn router(enabled: bool) -> RouterService {
        TrustedServerApp::routes_with_settings(trace_settings(enabled))
            .expect("should build adapter routes")
    }

    #[test]
    fn unsupported_event_delivery_warns_once_and_does_not_block_startup() {
        let mut settings = trace_settings(false);
        settings.events = serde_json::from_value(serde_json::json!({
            "destinations": {"warehouse": {"fastly": {"endpoint": "auction_events"}}}
        }))
        .expect("should parse event binding");
        let capture = LogCapture::start();
        let writer_warnings = || {
            capture
                .take_warnings()
                .into_iter()
                .map(|warning| warning.message)
                .filter(|message| message.contains("event writers"))
                .collect::<Vec<_>>()
        };

        TrustedServerApp::routes_with_settings(settings.clone())
            .expect("should serve with an unused event binding");
        let unused = writer_warnings();
        settings
            .telemetry
            .auction
            .destinations
            .push("warehouse".into());
        TrustedServerApp::routes_with_settings(settings)
            .expect("should serve without a platform event writer");

        assert!(
            unused.is_empty(),
            "should not warn when no destination is selected: {unused:?}"
        );
        assert_eq!(
            writer_warnings(),
            [
                "cloudflare does not support event writers; telemetry.auction.destinations will not emit on this adapter"
            ],
            "should warn once per state build, naming the adapter"
        );
    }

    #[tokio::test]
    async fn trace_dispatch_reserves_all_methods_before_ordinary_lifecycle() {
        let router = router(true);
        for (method, path, status) in [
            (Method::GET, "/_ts/trace/state", StatusCode::OK),
            (Method::HEAD, "/_ts/trace", StatusCode::OK),
            (Method::GET, "/_ts/trace/assets/v1.js", StatusCode::OK),
            (Method::POST, "/_ts/trace/enable", StatusCode::FORBIDDEN),
            (
                Method::PATCH,
                "/_ts/trace/state",
                StatusCode::METHOD_NOT_ALLOWED,
            ),
            (
                Method::from_bytes(b"EXAMPLE-METHOD").expect("should parse extension method"),
                "/_ts/trace",
                StatusCode::METHOD_NOT_ALLOWED,
            ),
            (Method::GET, "/_ts/trace/extra", StatusCode::NOT_FOUND),
            (Method::GET, "/%5Fts/trace", StatusCode::BAD_REQUEST),
        ] {
            let head = method == Method::HEAD;
            let request = edgezero_core::http::request_builder()
                .method(method)
                .uri(format!("https://publisher.example.com{path}"))
                .body(edgezero_core::body::Body::empty())
                .expect("should build trace request");
            let response = router
                .oneshot(request)
                .await
                .expect("should return local trace policy");
            assert_eq!(response.status(), status, "should bypass ordinary dispatch");
            assert!(
                response
                    .extensions()
                    .get::<TraceTerminalResponse>()
                    .is_some(),
                "should mark terminal trace responses"
            );
            assert!(
                !response.headers().contains_key(header::SET_COOKIE),
                "should never manufacture a mutation"
            );
            if head {
                assert_eq!(
                    response
                        .into_body()
                        .into_bytes()
                        .expect("should buffer HEAD")
                        .len(),
                    0,
                    "should remove HEAD bodies"
                );
            }
        }
        let response = self::router(false)
            .oneshot(
                edgezero_core::http::request_builder()
                    .uri("/_ts/trace/state")
                    .body(edgezero_core::body::Body::empty())
                    .expect("should build disabled request"),
            )
            .await
            .expect("should reserve disabled namespace");
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "should hide disabled feature"
        );
        assert!(
            response
                .extensions()
                .get::<TraceTerminalResponse>()
                .is_some(),
            "should harden disabled feature"
        );
    }

    #[tokio::test]
    async fn trace_setup_honors_authenticated_client_ip_and_preserves_runtime_fallback() {
        for (ip_header, auth_header) in [
            ("x-example-client-ip", "x-example-client-auth"),
            ("fastly-client-ip", "x-example-client-auth"),
            ("x-example-client-ip", "x-ts-forwarder-auth"),
            ("x-forwarded-host", "x-example-client-auth"),
        ] {
            for (forwarded_ip, auth, duplicate, configured, expected) in [
                (
                    "198.51.100.7",
                    Some("fictional-client-secret-0123456789"),
                    None,
                    true,
                    "198.51.100.0/24",
                ),
                (
                    "2001:db8:abcd::7",
                    Some("fictional-client-secret-0123456789"),
                    None,
                    true,
                    "2001:db8:abcd::/48",
                ),
                ("198.51.100.7", None, None, true, "192.0.2.0/24"),
                (
                    "198.51.100.7",
                    Some("fictional-wrong-secret"),
                    None,
                    true,
                    "192.0.2.0/24",
                ),
                (
                    "198.51.100.7",
                    Some("fictional-client-secret-0123456789"),
                    Some(auth_header),
                    true,
                    "192.0.2.0/24",
                ),
                (
                    "198.51.100.7",
                    Some("fictional-client-secret-0123456789"),
                    Some(ip_header),
                    true,
                    "192.0.2.0/24",
                ),
                (
                    "198.51.100.7, 203.0.113.7",
                    Some("fictional-client-secret-0123456789"),
                    None,
                    true,
                    "192.0.2.0/24",
                ),
                (
                    "198.51.100.7",
                    Some("fictional-client-secret-0123456789"),
                    None,
                    false,
                    "192.0.2.0/24",
                ),
            ] {
                let mut settings = trace_settings(true);
                if configured {
                    settings.trusted_client_ip = Some(TrustedClientIpConfig {
                        ip_header: ip_header.to_owned(),
                        auth_header: auth_header.to_owned(),
                        shared_secret: Redacted::new(
                            "fictional-client-secret-0123456789".to_owned(),
                        ),
                    });
                }
                let router = TrustedServerApp::routes_with_settings(settings)
                    .expect("should build configured trace routes");
                let mut request = edgezero_core::http::request_builder()
                    .uri("https://publisher.example.com/_ts/trace")
                    .header(ip_header, forwarded_ip)
                    .body(edgezero_core::body::Body::empty())
                    .expect("should build trace setup request");
                if let Some(auth) = auth {
                    request
                        .headers_mut()
                        .insert(auth_header, HeaderValue::from_static(auth));
                }
                if let Some(name) = duplicate {
                    let value = request
                        .headers()
                        .get(name)
                        .expect("should have original header")
                        .clone();
                    request.headers_mut().append(name, value);
                }
                request
                    .headers_mut()
                    .insert("cf-connecting-ip", HeaderValue::from_static("192.0.2.99"));
                request
                    .headers_mut()
                    .insert("cf-ipcountry", HeaderValue::from_static("JP"));
                let response = router
                    .oneshot(request)
                    .await
                    .expect("should render trace setup");
                assert_eq!(
                    response.status(),
                    StatusCode::OK,
                    "should accept setup request"
                );
                let bytes = response
                    .into_body()
                    .into_bytes()
                    .expect("should buffer setup");
                let html = String::from_utf8(bytes.to_vec()).expect("should render UTF8 setup");
                assert!(
                    html.contains(expected),
                    "should mask resolved client IP for {ip_header} with {forwarded_ip} and duplicate {duplicate:?}"
                );
                assert_eq!(
                    html.contains("&quot;country&quot;:&quot;JP&quot;"),
                    expected == "192.0.2.0/24",
                    "should omit runtime country when the authenticated reader differs"
                );
                assert!(
                    !html.contains("fictional-client-secret"),
                    "should omit credentials from setup"
                );
            }
        }
    }

    #[test]
    fn trace_metadata_fallback_records_only_assigned_countries() {
        let state =
            build_state_with_settings(trace_settings(true)).expect("should build trace state");
        for (case, country, expected) in [
            ("assigned", "JP", Some(GeoInfo::country_region("JP", None))),
            ("Tor", "T1", None),
            ("user-assigned", "XK", None),
            ("unknown", "XX", None),
        ] {
            let (request, _) = edgezero_core::http::request_builder()
                .uri("https://publisher.example.com/_ts/trace")
                .header("cf-ipcountry", country)
                .body(edgezero_core::body::Body::empty())
                .expect("should build trace request")
                .into_parts();

            assert_eq!(
                trace_metadata(&state, &request).geo,
                expected,
                "{case}: should record only a country the geo lookup accepts"
            );
        }
    }
}

#[cfg(test)]
mod startup_contract_tests {
    use super::*;

    #[tokio::test]
    async fn startup_failure_matrix_preserves_liveness_without_disclosure() {
        let router = startup_error_router();
        for method in ["GET", "POST", "HEAD", "OPTIONS", "PUT", "PATCH", "DELETE"] {
            for path in ["/", "/nested/path", "/health?probe=1", "/ready?probe=1"] {
                let response = router
                    .clone()
                    .oneshot(
                        edgezero_core::http::request_builder()
                            .method(method)
                            .uri(path)
                            .body(edgezero_core::body::Body::empty())
                            .expect("should construct startup request"),
                    )
                    .await
                    .expect("should serve startup response");
                let live = matches!(method, "GET" | "HEAD") && path.starts_with("/health?");
                assert_eq!(
                    response.status().as_u16(),
                    if live { 200 } else { 503 },
                    "should classify {method} {path}"
                );
                assert_eq!(
                    response.headers()["cache-control"],
                    "no-store",
                    "should prevent startup caching"
                );
                assert_eq!(
                    response.headers()["content-type"],
                    if live {
                        "text/plain"
                    } else {
                        "text/plain; charset=utf-8"
                    },
                    "should preserve startup content type"
                );
                for name in ["set-cookie", "www-authenticate", "retry-after"] {
                    assert!(!response.headers().contains_key(name), "should omit {name}");
                }
                let body = response
                    .into_body()
                    .into_bytes()
                    .expect("should read startup body");
                let expected: &[u8] = if method == "HEAD" {
                    b""
                } else if live {
                    b"ok"
                } else {
                    b"Service Unavailable\n"
                };
                assert_eq!(
                    body.as_ref(),
                    expected,
                    "should emit exact safe body for {method} {path}"
                );
            }
        }
    }
}

#[cfg(test)]
mod country_only_us_tests {
    use super::*;
    use edgezero_core::http::request_builder;
    use edgezero_core::params::PathParams;
    use trusted_server_core::consent::jurisdiction::Jurisdiction;
    use trusted_server_core::platform::HttpClient;
    use trusted_server_core::test_support::scripted_client::ScriptedHttpClient;

    #[tokio::test]
    async fn country_only_us_ec_requires_consent() {
        let settings = Settings::from_toml(
            r#"
                [[handlers]]
                path = "^/_ts/admin"
                username = "example-user"
                password = "fictional-password"
                [publisher]
                domain = "publisher.example.com"
                cookie_domain = ".publisher.example.com"
                origin_url = "https://origin.example.com"
                proxy_secret = "fictional-proxy-secret"
                [ec]
                passphrase = "fictional-passphrase-at-least-32-bytes"
            "#,
        )
        .expect("should parse country-only US settings");
        for (cookie, allowed) in [("", false), ("__gpp=DBABLA~BVQqAAAAAgA.QA", true)] {
            let mut req = request_builder()
                .uri("https://publisher.example.com/article")
                .header("cf-ipcountry", "US")
                .header("cf-connecting-ip", "203.0.113.7")
                .header("cookie", cookie)
                .body(edgezero_core::body::Body::empty())
                .expect("should build country-only US request");
            req.extensions_mut()
                .insert(HttpClient::with_client(ScriptedHttpClient::forbidding()));
            let ctx = RequestContext::new(req, PathParams::default());
            let services = build_runtime_services(&ctx).expect("should build runtime services");
            let req = ctx.into_request().expect("should recover the request");
            let identity =
                IdentityApp::build(Arc::new(settings.clone()), IdentityPlatform::default())
                    .expect("should construct identity without storage");
            let mut ec = identity
                .read_request(&services, &req)
                .expect("should read request")
                .context;
            assert_eq!(
                ec.consent().jurisdiction,
                Jurisdiction::UsState("US".to_owned()),
                "should apply US policy without a state"
            );
            assert_eq!(
                ec.ec_allowed(),
                allowed,
                "should require a US consent signal for cookie {cookie:?}"
            );
            ec.generate_if_needed(&settings, None)
                .await
                .expect("should evaluate EC generation");
            assert_eq!(
                ec.ec_value().is_some(),
                allowed,
                "should mint EC only with the US GPP grant"
            );
            assert_eq!(
                ec.ec_generated(),
                allowed,
                "should report the generation outcome"
            );
        }
    }
}
