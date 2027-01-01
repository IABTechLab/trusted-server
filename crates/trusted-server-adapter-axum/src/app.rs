use core::future::Future;
use std::sync::Arc;

use edgezero_core::app::{App, Hooks, StoreMetadata, StoresMetadata};
use edgezero_core::context::RequestContext;
use edgezero_core::error::EdgeError;
use edgezero_core::http::{
    HandlerFuture, HeaderValue, Method, Request, RequestParts, Response, StatusCode, header,
};
use edgezero_core::outbound::ResponseDecoding;
use edgezero_core::router::{RouterBuilder, RouterService};
use error_stack::Report;
use trusted_server_core::auction::endpoints::{AuctionIdentity, handle_auction};
use trusted_server_core::auction::{
    AuctionOrchestrator, build_orchestrator_with_plan, compile_auction_plan,
};
use trusted_server_core::cache_policy::EdgeCacheHeader;
use trusted_server_core::config_payload::{DEFAULT_CONFIG_STORE_ID, DEFAULT_SECRET_STORE_ID};
use trusted_server_core::ec::admin::deny_admin_diagnostic_fallback;
use trusted_server_core::ec::app::{EC_PATH, EC_ROUTE_METHODS, IdentityApp, IdentityPlatform};
use trusted_server_core::ec::kv_backend::EcKvStore;
use trusted_server_core::ec::page_load::NavigationPermit;
use trusted_server_core::edge_app::{install_edge_policies, synthesized_response_headers};
use trusted_server_core::error::{TrustedServerError, http_error};
use trusted_server_core::health::{ProbePreDispatchHook, StartupState, startup_unavailable_router};
use trusted_server_core::integrations::{
    IntegrationRegistry, ProxyDispatchInput, RequestFilterRegistryInput,
    RequestFilterRegistryOutcome,
};
use trusted_server_core::proxy::{
    handle_first_party_click, handle_first_party_proxy, handle_first_party_proxy_rebuild,
    handle_first_party_proxy_sign,
};
use trusted_server_core::publisher::{
    AuctionDispatch, PAGE_BIDS_LEGACY_PATH, PAGE_BIDS_PATH, PublisherOriginOptions,
    buffer_publisher_response_async, handle_page_bids, handle_publisher_request,
    handle_tsjs_dynamic, page_bids_preflight_denied, publisher_input_cap, publisher_owner_error,
    reaches_trusted_server_namespace,
};
use trusted_server_core::request_signing::{
    handle_trusted_server_discovery, handle_verify_signature,
};
use trusted_server_core::settings::Settings;

use trusted_server_core::platform::{ClientInfo, HttpClient, RuntimeServices};
use trusted_server_core::trace::{TraceMetadata, TracePreDispatchHook};

use crate::middleware::{AuthMiddleware, FinalizeResponseMiddleware, SanitizeRequestMiddleware};
use crate::platform::{build_runtime_services, client_ip};
use crate::startup::NativeStoreSnapshot;

// ---------------------------------------------------------------------------
// AppState
// ---------------------------------------------------------------------------

/// Application state built once at startup and shared across all requests.
pub struct AppState {
    pub(crate) settings: Arc<Settings>,
    orchestrator: Arc<AuctionOrchestrator>,
    registry: Arc<IntegrationRegistry>,
    /// Shared identity application bound to the prepared record service.
    /// The deployer limits traffic at the load balancer.
    identity: Arc<IdentityApp>,
    services: Option<RuntimeServices>,
}

/// Build the application state from explicit settings.
///
/// # Errors
///
/// Returns an error when the auction orchestrator or the integration
/// registry fail to initialise.
pub(crate) fn build_state_with_settings(
    settings: Settings,
) -> Result<Arc<AppState>, Report<TrustedServerError>> {
    build_state_with_services(settings, None)
}

fn build_state_with_services(
    mut settings: Settings,
    services: Option<RuntimeServices>,
) -> Result<Arc<AppState>, Report<TrustedServerError>> {
    settings
        .ec
        .resolve_storage(trusted_server_core::ec::storage::EcRuntime::Native)?;
    settings.publisher.prepare_runtime();
    settings.proxy.prepare_runtime()?;
    settings.warn_unsupported_auction_events("axum");
    let plan = Arc::new(compile_auction_plan(&settings)?);
    trusted_server_core::auction::plan::reject_auction_mtls(&plan, "Axum")?;
    let orchestrator = build_orchestrator_with_plan(Arc::clone(&plan), &settings)?;
    let registry = IntegrationRegistry::with_plan(&settings, plan)?;

    let settings = Arc::new(settings);
    let providers = trusted_server_identity_providers::identity_providers(&settings)?;
    let identity = IdentityApp::build(
        Arc::clone(&settings),
        IdentityPlatform {
            providers: Some(providers),
            ..IdentityPlatform::default()
        },
    )?;

    Ok(Arc::new(AppState {
        settings,
        orchestrator: Arc::new(orchestrator),
        registry: Arc::new(registry),
        identity,
        services,
    }))
}

impl AppState {
    pub(crate) fn set_ec_store<S>(&mut self, store: S)
    where
        S: EcKvStore + Clone + Send + Sync + 'static,
    {
        Arc::get_mut(&mut self.identity)
            .expect("should uniquely own the initializing identity app")
            .bind_record_store(Arc::new(store));
        // Native persistence arrives after the registry is built; advertise it
        // so the browser consent writer, Sourcepoint or the EC route, turns on.
        self.registry = Arc::new(
            IntegrationRegistry::clone(&self.registry)
                .with_identity_graph_available(self.identity.identity_graph().is_some()),
        );
    }

    fn services_for_request(&self, ctx: &RequestContext) -> Result<RuntimeServices, EdgeError> {
        self.services
            .clone()
            .map_or_else(|| build_runtime_services(ctx), Ok)
    }
}

/// Builds the local `404 Not Found` returned for legacy `/admin/keys/*`
/// aliases on the Axum dev server.
///
/// These non-`/_ts` aliases are not matched by the `^/_ts/admin` basic-auth
/// handler, so they fail closed locally rather than fall through to the
/// publisher fallback — which would forward the caller's `Authorization` header
/// and key-management payload to the origin, leaking admin credentials.
fn legacy_admin_alias_denied() -> Response {
    let mut response = Response::new(edgezero_core::body::Body::from("Not found\n"));
    *response.status_mut() = StatusCode::NOT_FOUND;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

// ---------------------------------------------------------------------------
// Shared handler executor
// ---------------------------------------------------------------------------

async fn execute_handler<F, Fut>(
    state: Arc<AppState>,
    ctx: RequestContext,
    handler: F,
) -> Result<Response, EdgeError>
where
    F: FnOnce(Arc<AppState>, RuntimeServices, Request) -> Fut,
    Fut: Future<Output = Result<Response, Report<TrustedServerError>>>,
{
    let services = state.services_for_request(&ctx)?;
    let mut req = ctx.into_request()?;
    if req.uri().path() == trusted_server_core::ec::consent_update::CONSENT_UPDATE_PATH {
        req = match IdentityApp::prepare_consent_update(&services, req).await {
            Ok(request) => request,
            Err(response) => return Ok(*response),
        };
    }
    if let Err(error) = trusted_server_core::integrations::gpt_diagnostics::prepare_request(
        &state.settings,
        &mut req,
    ) {
        return Ok(http_error(&error));
    }
    Ok(handler(state, services, req)
        .await
        .unwrap_or_else(|e| http_error(&e)))
}

// ---------------------------------------------------------------------------
// EC context
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum EcRoute {
    Publisher,
    Auction,
    PageBids,
    ConsentUpdate,
    /// Routes with no identity work of their own that still take part in the
    /// identity lifecycle, as on Fastly, so a withdrawal they carry is applied.
    FirstPartyProxy,
    FirstPartyClick,
    FirstPartySign,
    FirstPartyProxyRebuild,
    TrustedServerDiscovery,
    VerifySignature,
    Tsjs,
}

// ---------------------------------------------------------------------------
// Fallback dispatcher (tsjs / integration proxy / publisher)
// ---------------------------------------------------------------------------

async fn dispatch_fallback(
    state: &AppState,
    services: &RuntimeServices,
    mut req: Request,
) -> Result<Response, Report<TrustedServerError>> {
    if let Some(response) = deny_admin_diagnostic_fallback(&req) {
        return Ok(response);
    }

    trusted_server_core::integrations::gpt_diagnostics::prepare_request(&state.settings, &mut req)?;
    let path = req.uri().path().to_string();
    let method = req.method().clone();

    if method == Method::GET && path.starts_with("/static/tsjs=") {
        return dispatch_ec_route(state, services, req, EcRoute::Tsjs).await;
    }

    dispatch_ec_route(state, services, req, EcRoute::Publisher).await
}

/// Serves the EC route after the integration request filters, as every other
/// identity route runs them.
async fn ec_route_with_filters(
    state: &AppState,
    services: &RuntimeServices,
    mut req: Request,
) -> Response {
    let geo_info = services
        .geo()
        .lookup(services.client_info().client_ip)
        .unwrap_or_else(|error| {
            log::warn!("EC route geo lookup fails: {error}");
            None
        });
    let effects = match state
        .registry
        .filter_request(RequestFilterRegistryInput {
            settings: &state.settings,
            services,
            req: &mut req,
            geo_info: geo_info.as_ref(),
        })
        .await
    {
        Ok(RequestFilterRegistryOutcome::Continue(effects)) => effects,
        Ok(RequestFilterRegistryOutcome::Respond { response, effects }) => {
            let mut response = *response;
            effects.apply_to_response(&mut response);
            return response;
        }
        Err(error) => return http_error(&error),
    };
    let mut response = state.identity.ec_route(services, req).await;
    effects.apply_to_response(&mut response);
    response
}

async fn dispatch_ec_route(
    state: &AppState,
    services: &RuntimeServices,
    mut req: Request,
    route: EcRoute,
) -> Result<Response, Report<TrustedServerError>> {
    if matches!(route, EcRoute::FirstPartyProxy)
        && state.settings.auction.rewrite_creatives
        && let Some(response) =
            trusted_server_core::response_privacy::refuse_service_worker(req.headers())
    {
        return Ok(response);
    }
    let scheduler = req
        .extensions()
        .get::<edgezero_core::after_response::AfterResponseHandle>()
        .cloned();
    let mut ec = state.identity.read_request(services, &req)?;
    state.identity.apply_cookie_opt_outs(&req, &mut ec.context);
    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    let effects = match state
        .registry
        .filter_request(RequestFilterRegistryInput {
            settings: &state.settings,
            services,
            req: &mut req,
            geo_info: ec.context.geo_info(),
        })
        .await
    {
        Ok(RequestFilterRegistryOutcome::Continue(effects)) => effects,
        Ok(RequestFilterRegistryOutcome::Respond { response, effects }) => {
            let mut response = *response;
            effects.apply_to_response(&mut response);
            let response = ec.finalize(&state.identity, response).await;
            return Ok(response);
        }
        Err(error) => return Ok(ec.finalize(&state.identity, http_error(&error)).await),
    };
    // Borrows of the graph and context remain local to this request. Neither
    // the non-Send graph nor a response snapshot enters shared App extensions.
    // A client refused creation keeps the graph so bidders receive only an EC
    // with a consented row; its writes are gated separately below.
    let graph = ec.graph.as_ref();
    let use_store = ec.store_writes_allowed();
    let auction = AuctionDispatch {
        integration_registry: &state.registry,
        orchestrator: &state.orchestrator,
        slots: state.settings.creative_opportunity_slots(),
        registry: Some(state.identity.partners()),
    };
    let mut page_lookups = None;
    let mut after_response = None;
    let result = match route {
        EcRoute::ConsentUpdate => Ok(state.identity.consent_update(&req)),
        EcRoute::FirstPartyProxy => {
            handle_first_party_proxy(&state.settings, services, &ec.context, req).await
        }
        EcRoute::FirstPartyClick => {
            handle_first_party_click(&state.settings, services, &ec.context, req).await
        }
        EcRoute::FirstPartySign => {
            handle_first_party_proxy_sign(&state.settings, services, req).await
        }
        EcRoute::FirstPartyProxyRebuild => {
            handle_first_party_proxy_rebuild(&state.settings, services, req).await
        }
        EcRoute::TrustedServerDiscovery => {
            handle_trusted_server_discovery(&state.settings, services, req)
        }
        EcRoute::VerifySignature => handle_verify_signature(&state.settings, services, req).await,
        EcRoute::Tsjs => {
            handle_tsjs_dynamic(&req, &state.registry, EdgeCacheHeader::SMaxageFallback)
        }
        EcRoute::Auction => {
            handle_auction(
                &state.settings,
                &state.orchestrator,
                AuctionIdentity {
                    graph,
                    registry: Some(state.identity.partners()),
                    persist_body: ec.creation_allowed,
                },
                &mut ec.context,
                services,
                req,
            )
            .await
        }
        EcRoute::PageBids => {
            handle_page_bids(
                &state.settings,
                services,
                graph,
                auction,
                &mut ec.context,
                req,
            )
            .await
        }
        EcRoute::Publisher if state.registry.has_route(&method, &path) => state
            .registry
            .handle_proxy(ProxyDispatchInput {
                method: &method,
                path: &path,
                settings: &state.settings,
                services,
                req,
            })
            .await
            .unwrap_or_else(|| {
                Err(Report::new(TrustedServerError::BadRequest {
                    message: format!("Unknown integration route: {path}"),
                }))
            }),
        EcRoute::Publisher => {
            // An unrouted path in the Trusted Server namespace is answered
            // locally below and is no page load, so it gets no identity work.
            if !reaches_trusted_server_namespace(&path) {
                state
                    .identity
                    .prepare_navigation(&mut ec.context, &req, ec.creation_allowed)
                    .await;
            }
            let eligible =
                ec.context.has_navigation_permit() && ec.creation_allowed && graph.is_some();
            let page_identity = if eligible {
                state
                    .identity
                    .prepare_identity_lookups(services, &req, &mut ec.context, graph)
                    .await
            } else {
                None
            };
            if eligible {
                after_response = state.identity.prepare_after_response_lookups(
                    services,
                    &req,
                    &ec.context,
                    graph,
                    ec.creation_allowed,
                );
            }
            // Keep errors inside this route result so withdrawal still finalizes.
            let origin = async {
                let input_cap = publisher_input_cap(&state.settings, u64::MAX);
                let (publisher_response, owner) = handle_publisher_request(
                    &state.settings,
                    services,
                    graph,
                    &mut ec.context,
                    auction,
                    req,
                    PublisherOriginOptions {
                        edge_header: EdgeCacheHeader::SMaxageFallback,
                        input_cap: Some(input_cap),
                        response_decoding: ResponseDecoding::Original,
                    },
                )
                .await?;
                ec.context.set_recovery_eligible(eligible);
                let response = buffer_publisher_response_async(
                    publisher_response,
                    &method,
                    &state.settings,
                    &state.registry,
                    &state.orchestrator,
                    services,
                    Some(input_cap),
                )
                .await?;
                owner.attach(response).map_err(publisher_owner_error)
            };
            match state
                .identity
                .dispatch_with_response(services, page_identity, origin)
                .await
            {
                Ok((response, lookups)) => {
                    page_lookups = lookups;
                    Ok(response)
                }
                Err(error) => Err(error),
            }
        }
    };
    let mut response = result.unwrap_or_else(|error| http_error(&error));
    if let Some(lookups) = page_lookups
        && !NavigationPermit::is_redirect(response.status())
    {
        state
            .identity
            .collect_identity_lookups(lookups, &mut ec.context)
            .await;
    }
    effects.apply_to_response(&mut response);
    state
        .identity
        .finalize(
            &mut ec.context,
            ec.eids_cookie.as_deref(),
            &ec.sharedid,
            use_store,
            &mut response,
        )
        .await;
    // Registration failures are logged inside; the response is sent either way.
    let _registered = state.identity.schedule_after_response(
        ec.context,
        after_response,
        scheduler,
        services.outbound_client().clone(),
    );
    Ok(response)
}

fn fallback_handler(
    state: Arc<AppState>,
) -> impl Fn(RequestContext) -> HandlerFuture + Clone + Send + Sync + 'static {
    move |ctx: RequestContext| {
        let state = Arc::clone(&state);
        Box::pin(execute_handler(
            state,
            ctx,
            |state, services, req| async move { dispatch_fallback(&state, &services, req).await },
        ))
    }
}

// ---------------------------------------------------------------------------
// Named route table
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum NamedRouteHandler {
    TrustedServerDiscovery,
    VerifySignature,
    AdminNotSupported,
    CachePurgeNotSupported,
    /// Legacy `/admin/keys/*` aliases — denied locally with 404 so they never
    /// reach the publisher fallback (which would leak admin credentials).
    LegacyAdminDenied,
    Identify,
    BatchSync,
    Auction,
    PageBids,
    ConsentUpdate,
    FirstPartyProxy,
    FirstPartyClick,
    FirstPartySign,
    FirstPartyProxyRebuild,
}

struct NamedRoute {
    path: &'static str,
    primary_methods: &'static [Method],
    handler: NamedRouteHandler,
}

const LEGACY_ADMIN_DENY_METHODS: &[Method] = &[
    Method::GET,
    Method::POST,
    Method::HEAD,
    Method::OPTIONS,
    Method::PUT,
    Method::PATCH,
    Method::DELETE,
];

fn named_routes() -> [NamedRoute; 17] {
    [
        NamedRoute {
            path: trusted_server_core::ec::consent_update::CONSENT_UPDATE_PATH,
            // Claim every method so non-POST requests reach
            // `prepare_consent_update` and get a local 405 with `Allow: POST`
            // instead of falling through to the publisher proxy.
            primary_methods: &[
                Method::GET,
                Method::POST,
                Method::HEAD,
                Method::OPTIONS,
                Method::PUT,
                Method::PATCH,
                Method::DELETE,
                Method::TRACE,
                Method::CONNECT,
            ],
            handler: NamedRouteHandler::ConsentUpdate,
        },
        NamedRoute {
            path: "/.well-known/trusted-server.json",
            primary_methods: &[Method::GET],
            handler: NamedRouteHandler::TrustedServerDiscovery,
        },
        NamedRoute {
            path: "/verify-signature",
            primary_methods: &[Method::POST],
            handler: NamedRouteHandler::VerifySignature,
        },
        // Canonical admin key routes. These match `Settings::ADMIN_ENDPOINTS`
        // and the production basic-auth handler regex (`^/_ts/admin`), so they
        // are auth-gated under a production-shaped config.
        NamedRoute {
            path: "/_ts/admin/keys/rotate",
            primary_methods: &[Method::POST],
            handler: NamedRouteHandler::AdminNotSupported,
        },
        NamedRoute {
            path: "/_ts/admin/keys/deactivate",
            primary_methods: &[Method::POST],
            handler: NamedRouteHandler::AdminNotSupported,
        },
        // Every method, for the same reason as the Fastly adapter: a method this route
        // does not claim falls through to the publisher with the caller's `Authorization`
        // header still attached.
        NamedRoute {
            path: "/_ts/admin/cache/purge",
            primary_methods: LEGACY_ADMIN_DENY_METHODS,
            handler: NamedRouteHandler::CachePurgeNotSupported,
        },
        // The legacy non-`/_ts` aliases (`/admin/keys/*`) are denied locally with
        // a 404, matching the Fastly and Cloudflare adapters: the production
        // basic-auth handler regex `^/_ts/admin` does not match them, and letting
        // any publisher-fallback method fall through would forward the caller's
        // `Authorization` header and key-management payload to the origin,
        // leaking admin credentials.
        NamedRoute {
            path: "/admin/keys/rotate",
            primary_methods: LEGACY_ADMIN_DENY_METHODS,
            handler: NamedRouteHandler::LegacyAdminDenied,
        },
        NamedRoute {
            path: "/admin/keys/deactivate",
            primary_methods: LEGACY_ADMIN_DENY_METHODS,
            handler: NamedRouteHandler::LegacyAdminDenied,
        },
        // Partner APIs are answered locally so a partner's Bearer token and
        // mapping body never reach the publisher origin. Every method is
        // claimed: identify and batch sync use the shared record store when
        // configured, otherwise answer 501. Other methods answer 405.
        NamedRoute {
            path: "/_ts/api/v1/identify",
            primary_methods: LEGACY_ADMIN_DENY_METHODS,
            handler: NamedRouteHandler::Identify,
        },
        NamedRoute {
            path: "/_ts/api/v1/batch-sync",
            primary_methods: LEGACY_ADMIN_DENY_METHODS,
            handler: NamedRouteHandler::BatchSync,
        },
        NamedRoute {
            path: "/auction",
            primary_methods: &[Method::POST],
            handler: NamedRouteHandler::Auction,
        },
        // GET runs the SPA re-auction; OPTIONS is denied in-handler as a CORS
        // preflight guard for this side-effecting endpoint.
        NamedRoute {
            path: PAGE_BIDS_PATH,
            primary_methods: &[Method::GET, Method::OPTIONS],
            handler: NamedRouteHandler::PageBids,
        },
        // Deprecated double-underscore alias, kept so tsjs bundles served before
        // the `/_ts/page-bids` rename keep getting ads on SPA navigations until
        // they age out of browser caches. See `PAGE_BIDS_LEGACY_PATH`.
        NamedRoute {
            path: PAGE_BIDS_LEGACY_PATH,
            primary_methods: &[Method::GET, Method::OPTIONS],
            handler: NamedRouteHandler::PageBids,
        },
        NamedRoute {
            path: "/first-party/proxy",
            primary_methods: &[Method::GET],
            handler: NamedRouteHandler::FirstPartyProxy,
        },
        NamedRoute {
            path: "/first-party/click",
            primary_methods: &[Method::GET],
            handler: NamedRouteHandler::FirstPartyClick,
        },
        NamedRoute {
            path: "/first-party/sign",
            primary_methods: &[Method::GET, Method::POST],
            handler: NamedRouteHandler::FirstPartySign,
        },
        NamedRoute {
            path: "/first-party/proxy-rebuild",
            // GET serves the click guard's navigation fallback: the creative
            // iframe is an opaque origin (sandbox without `allow-same-origin`),
            // so its JSON POST is blocked by CORS and the guard navigates here
            // for a 302 instead.
            primary_methods: &[Method::GET, Method::POST],
            handler: NamedRouteHandler::FirstPartyProxyRebuild,
        },
    ]
}

fn named_route_handler(
    state: Arc<AppState>,
    handler: NamedRouteHandler,
) -> impl Fn(RequestContext) -> HandlerFuture + Clone + Send + Sync + 'static {
    move |ctx: RequestContext| {
        let state = Arc::clone(&state);
        Box::pin(execute_handler(
            state,
            ctx,
            move |state, services, req| async move {
                match handler {
                    NamedRouteHandler::TrustedServerDiscovery => {
                        dispatch_ec_route(&state, &services, req, EcRoute::TrustedServerDiscovery)
                            .await
                    }
                    NamedRouteHandler::VerifySignature => {
                        dispatch_ec_route(&state, &services, req, EcRoute::VerifySignature).await
                    }
                    NamedRouteHandler::CachePurgeNotSupported => {
                        // The Axum adapter has no template cache to purge. 501 rather
                        // than a fallthrough 404, so a CMS webhook can tell "not supported
                        // here" from "endpoint does not exist".
                        let body = edgezero_core::body::Body::from(
                            "Template cache purge is not supported on the Axum adapter.\n\
                             Use the Fastly adapter (via Viceroy or deployed) to purge.\n",
                        );
                        let mut resp = Response::new(body);
                        *resp.status_mut() = StatusCode::NOT_IMPLEMENTED;
                        resp.headers_mut().insert(
                            header::CONTENT_TYPE,
                            HeaderValue::from_static("text/plain; charset=utf-8"),
                        );
                        Ok(resp)
                    }
                    NamedRouteHandler::AdminNotSupported => {
                        // Axum serves config and secrets from read-only snapshots taken at
                        // startup. Returning 501 is clearer than failing on the first store
                        // write.
                        let body = edgezero_core::body::Body::from(
                            "Admin key management is not supported on the Axum adapter.\n\
                             Use the Fastly adapter (via Viceroy or deployed) to rotate or deactivate keys.\n",
                        );
                        let mut resp = Response::new(body);
                        *resp.status_mut() = StatusCode::NOT_IMPLEMENTED;
                        resp.headers_mut().insert(
                            header::CONTENT_TYPE,
                            HeaderValue::from_static("text/plain; charset=utf-8"),
                        );
                        Ok(resp)
                    }
                    NamedRouteHandler::LegacyAdminDenied => Ok(legacy_admin_alias_denied()),
                    NamedRouteHandler::ConsentUpdate => {
                        dispatch_ec_route(&state, &services, req, EcRoute::ConsentUpdate).await
                    }
                    NamedRouteHandler::BatchSync => Ok(state.identity.batch_sync(req).await),
                    NamedRouteHandler::Identify => state.identity.identify(&services, &req).await,
                    NamedRouteHandler::Auction => {
                        dispatch_ec_route(&state, &services, req, EcRoute::Auction).await
                    }
                    NamedRouteHandler::PageBids => {
                        // SPA re-auction endpoint. `OPTIONS` is a CORS preflight
                        // for this side-effecting GET and is always denied so the
                        // GET handler's `X-TSJS-Page-Bids` gate stays trustworthy.
                        if req.method() == Method::OPTIONS {
                            Ok(page_bids_preflight_denied())
                        } else {
                            dispatch_ec_route(&state, &services, req, EcRoute::PageBids).await
                        }
                    }
                    // The shared identity read supplies the consented EC
                    // that proxy disclosure policy may forward, and these
                    // routes finalize identity, as on Fastly.
                    NamedRouteHandler::FirstPartyProxy => {
                        dispatch_ec_route(&state, &services, req, EcRoute::FirstPartyProxy).await
                    }
                    NamedRouteHandler::FirstPartyClick => {
                        dispatch_ec_route(&state, &services, req, EcRoute::FirstPartyClick).await
                    }
                    NamedRouteHandler::FirstPartySign => {
                        dispatch_ec_route(&state, &services, req, EcRoute::FirstPartySign).await
                    }
                    NamedRouteHandler::FirstPartyProxyRebuild => {
                        dispatch_ec_route(&state, &services, req, EcRoute::FirstPartyProxyRebuild)
                            .await
                    }
                }
            },
        ))
    }
}

// ---------------------------------------------------------------------------
// Publisher fallback methods
// ---------------------------------------------------------------------------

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
///
/// The native initializer logs the cause before installing this error-independent
/// policy with the adapter's existing publisher method set.
pub(crate) fn startup_error_router() -> RouterService {
    startup_unavailable_router(&publisher_fallback_methods())
}

// ---------------------------------------------------------------------------
// TrustedServerApp
// ---------------------------------------------------------------------------

/// `EdgeZero` [`Hooks`] implementation for the Trusted Server application.
pub struct TrustedServerApp;

impl Hooks for TrustedServerApp {
    fn configure(app: &mut App) -> Result<(), EdgeError> {
        install_edge_policies(app, synthesized_response_headers())?;
        crate::record_ec::configure(app)
    }

    fn name() -> &'static str {
        "TrustedServer"
    }

    fn routes() -> Result<RouterService, EdgeError> {
        // The prepared-store initializer installs the complete router, or the
        // failure router when initialization fails, before listening.
        Ok(RouterService::builder().build())
    }

    fn stores() -> StoresMetadata {
        StoresMetadata {
            config: Some(StoreMetadata {
                default: DEFAULT_CONFIG_STORE_ID,
                ids: &[DEFAULT_CONFIG_STORE_ID],
            }),
            secrets: Some(StoreMetadata {
                default: DEFAULT_SECRET_STORE_ID,
                ids: &[DEFAULT_SECRET_STORE_ID],
            }),
            kv: kv_store_metadata(),
        }
    }
}

/// Declares the EC record store and the optional Geo KV store.
///
/// The EC record store is the default; `EdgeZero` selects its prepared provider.
fn kv_store_metadata() -> Option<StoreMetadata> {
    Some(if crate::native_geo::kv_selected() {
        StoreMetadata {
            default: crate::record_ec::STORE_ID,
            ids: &[crate::record_ec::STORE_ID, crate::native_geo::GEO_STORE_ID],
        }
    } else {
        crate::record_ec::metadata()
    })
}

impl TrustedServerApp {
    /// Build the full application router from explicit settings.
    ///
    /// Testing seam: integration tests use this to drive the router with
    /// known-good settings instead of the baked `get_settings()` result,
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

    /// Builds a router with an explicit live conditional EC store.
    ///
    /// This seam uses the same request-local graph and lifecycle as production.
    /// It never reads provider selection from the environment.
    ///
    /// # Errors
    /// Returns an error when settings or runtime plans cannot initialize.
    ///
    /// # Panics
    /// Panics if a newly built application state unexpectedly has another owner.
    pub fn routes_with_settings_services_and_ec_store<S>(
        settings: Settings,
        services: RuntimeServices,
        store: S,
    ) -> Result<RouterService, Report<TrustedServerError>>
    where
        S: EcKvStore + Clone + Send + Sync + 'static,
    {
        let client = services.outbound_client().clone();
        let mut state = build_state_with_services(settings, Some(services))?;
        Arc::get_mut(&mut state)
            .expect("should uniquely own new app state")
            .set_ec_store(store);
        Ok(router_builder(&state).with_state(client).build())
    }
}

/// Registers every route, middleware, and hook for `state` on a router builder.
pub(crate) fn router_builder(state: &Arc<AppState>) -> RouterBuilder {
    let fallback = fallback_handler(Arc::clone(state));
    let trace_state = Arc::clone(state);
    let forwarder_settings = Arc::clone(&state.settings);

    let mut router = RouterService::builder()
        .with_state(Arc::new(NativeStoreSnapshot::empty()))
        .received_head_preparer(move |headers, extensions| {
            if extensions
                .get::<trusted_server_core::forwarder::ForwarderPreparation>()
                .is_none()
            {
                extensions.insert(
                    trusted_server_core::forwarder::ForwarderPreparation::capture(
                        headers,
                        &forwarder_settings,
                    ),
                );
            }
        })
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

    // The core identity app registers `GET` on the admin EC and EIDs lookups;
    // without a record store, admin EC lookup answers 501. Their other methods
    // reach the catch-all fallback, which denies admin diagnostics locally.
    router = state.identity.mount(router);
    router = trusted_server_core::ja4_debug::mount(router, &state.settings.debug);
    for method in EC_ROUTE_METHODS {
        let ec_state = Arc::clone(state);
        router = router.route(EC_PATH, method, move |context: RequestContext| {
            let state = Arc::clone(&ec_state);
            let services = state.services_for_request(&context);
            async move {
                let services = services?;
                let request = context.into_request()?;
                Ok::<_, EdgeError>(ec_route_with_filters(&state, &services, request).await)
            }
        });
    }

    for route in named_routes() {
        for method in route.primary_methods {
            router = router.route(
                route.path,
                method.clone(),
                named_route_handler(Arc::clone(state), route.handler),
            );
        }
        for method in publisher_fallback_methods() {
            if !route.primary_methods.contains(&method) {
                router = router.route(route.path, method, fallback.clone());
            }
        }
    }

    for method in publisher_fallback_methods() {
        router = router.route("/", method.clone(), fallback.clone());
        router = router.route("/{*rest}", method, fallback.clone());
    }

    router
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
    TraceMetadata {
        // The same checked client every handler uses, not the gateway peer.
        client_info: ClientInfo {
            client_ip: client_ip(&request.extensions),
            ..ClientInfo::default()
        },
        // EdgeZero hands the managed geo outcome to the request context, which
        // this pre-dispatch hook cannot see, so the trace page shows no geo.
        geo: None,
    }
}

#[cfg(test)]
mod trace_dispatch_tests {
    use super::*;

    use edgezero_adapter_axum::context::AxumRequestContext;
    use edgezero_core::ingress::{
        CapturedTarget, HeaderFidelity, InboundOrigin, OriginSource, RequestIngress,
        TargetUnavailable,
    };
    use trusted_server_core::forwarder::{
        FORWARDER_AUTH_HEADER, ForwarderPreparation, prepare_trusted_forwarder,
    };
    use trusted_server_core::http_util::RequestInfo;
    use trusted_server_core::redacted::Redacted;
    use trusted_server_core::settings::{TrustedClientIpConfig, TrustedForwarderConfig};
    use trusted_server_core::test_support::logging::LogCapture;
    use trusted_server_core::trace::TraceTerminalResponse;

    #[test]
    fn unsupported_providers_fail_startup() {
        for (case, use_mtls, diagnostic) in [
            (
                "mTLS auction provider",
                true,
                &[
                    "example-mtls",
                    "Axum adapter cannot present client certificates",
                ][..],
            ),
            ("identity provider", false, &["example-kind"]),
        ] {
            let mut settings = trace_settings(false);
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

    fn forwarder_settings() -> Settings {
        let mut settings = trace_settings(true);
        settings.trusted_forwarder = Some(TrustedForwarderConfig {
            auth_header: FORWARDER_AUTH_HEADER.to_owned(),
            shared_secret: Redacted::new("fictional-forwarder-secret-0123456789".to_owned()),
        });
        settings
    }

    #[test]
    fn received_head_preparation_preserves_authenticated_origin_after_sanitation() {
        let settings = forwarder_settings();
        let app = App::new(
            TrustedServerApp::routes_with_settings(settings.clone())
                .expect("should build the actual application router"),
        );
        for (credential, duplicate, authority, accepted) in [
            (
                Some("fictional-forwarder-secret-0123456789"),
                None,
                "publisher.example.com:8443",
                true,
            ),
            (None, None, "publisher.example.com:8443", false),
            (
                Some("fictional-wrong-secret"),
                None,
                "publisher.example.com:8443",
                false,
            ),
            (
                Some("fictional-forwarder-secret-0123456789"),
                Some(FORWARDER_AUTH_HEADER),
                "publisher.example.com:8443",
                false,
            ),
            (
                Some("fictional-forwarder-secret-0123456789"),
                Some("x-forwarded-host"),
                "publisher.example.com:8443",
                false,
            ),
            (
                Some("fictional-forwarder-secret-0123456789"),
                Some("x-forwarded-proto"),
                "publisher.example.com:8443",
                false,
            ),
            (
                Some("fictional-forwarder-secret-0123456789"),
                None,
                "other.example.com:8443",
                false,
            ),
        ] {
            let mut request = edgezero_core::http::request_builder()
                .uri("http://upstream.example.com/path?example=1")
                .header(header::HOST, "upstream.example.com")
                .header(header::ORIGIN, "https://browser.example.com")
                .header("x-forwarded-host", authority)
                .header("x-forwarded-proto", "https")
                .body(edgezero_core::body::Body::empty())
                .expect("should build a fictional forwarded request");
            if let Some(credential) = credential {
                request
                    .headers_mut()
                    .insert(FORWARDER_AUTH_HEADER, HeaderValue::from_static(credential));
            }
            if let Some(name) = duplicate {
                let value = request.headers()[name].clone();
                request.headers_mut().append(name, value);
            }
            request.extensions_mut().insert(RequestIngress::new(
                CapturedTarget::Unavailable(TargetUnavailable::NotExposed),
                Some(
                    InboundOrigin::parse("http", "upstream.example.com", OriginSource::RuntimeUri)
                        .expect("should construct independent transport evidence"),
                ),
                HeaderFidelity::default(),
            ));
            let (mut parts, body) = request.into_parts();
            let original_headers = parts.headers.clone();
            app.prepare_received_head(&parts.headers, &mut parts.extensions);
            assert!(
                parts.extensions.get::<ForwarderPreparation>().is_some(),
                "should freeze an accepted or rejected decision before native sanitation"
            );
            assert!(
                parts.headers == original_headers,
                "should not mutate received headers"
            );
            for name in [
                FORWARDER_AUTH_HEADER,
                "x-forwarded-host",
                "x-forwarded-proto",
            ] {
                parts.headers.remove(name);
            }
            prepare_trusted_forwarder(&mut parts, &settings);
            let request = Request::from_parts(parts, body);
            let info = RequestInfo::from_request(&request, &ClientInfo::default())
                .expect("should resolve prepared public metadata");
            assert_eq!(
                info.host,
                if accepted {
                    "publisher.example.com:8443"
                } else {
                    "upstream.example.com"
                }
            );
            assert_eq!(info.scheme, if accepted { "https" } else { "http" });
            assert_eq!(request.uri(), "http://upstream.example.com/path?example=1");
            assert_eq!(request.headers()[header::HOST], "upstream.example.com");
            assert_eq!(
                request.headers()[header::ORIGIN],
                "https://browser.example.com"
            );
            let ingress = request
                .extensions()
                .get::<RequestIngress>()
                .expect("should retain transport evidence");
            assert_eq!(
                ingress
                    .origin()
                    .expect("should retain transport origin")
                    .authority(),
                "upstream.example.com"
            );
            assert_eq!(
                ingress.header_fidelity(&header::COOKIE),
                HeaderFidelity::default()
            );
        }
    }

    #[test]
    fn received_head_preparation_does_not_upgrade_an_existing_rejection() {
        let settings = forwarder_settings();
        let app = App::new(
            TrustedServerApp::routes_with_settings(settings.clone())
                .expect("should build the actual application router"),
        );
        let request = edgezero_core::http::request_builder()
            .uri("http://upstream.example.com/path")
            .header(
                FORWARDER_AUTH_HEADER,
                "fictional-forwarder-secret-0123456789",
            )
            .header("x-forwarded-host", "publisher.example.com:8443")
            .header("x-forwarded-proto", "https")
            .body(edgezero_core::body::Body::empty())
            .expect("should build a fictional forwarded request");
        let (mut parts, body) = request.into_parts();
        parts.extensions.insert(ForwarderPreparation::default());
        app.prepare_received_head(&parts.headers, &mut parts.extensions);
        app.prepare_received_head(&parts.headers, &mut parts.extensions);
        prepare_trusted_forwarder(&mut parts, &settings);
        let request = Request::from_parts(parts, body);
        let info = RequestInfo::from_request(&request, &ClientInfo::default())
            .expect("should retain the original rejected decision");
        assert_eq!(info.host, "upstream.example.com");
        assert_eq!(info.scheme, "http");
        assert!(!request.headers().contains_key(FORWARDER_AUTH_HEADER));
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
                "axum does not support event writers; telemetry.auction.destinations will not emit on this adapter"
            ],
            "should warn once at startup, naming the adapter"
        );
    }

    fn router(enabled: bool) -> RouterService {
        TrustedServerApp::routes_with_settings(trace_settings(enabled))
            .expect("should build adapter routes")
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
                AxumRequestContext::insert(
                    &mut request,
                    AxumRequestContext {
                        remote_addr: Some(
                            "192.0.2.99:4321"
                                .parse()
                                .expect("should parse peer address"),
                        ),
                    },
                );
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
                assert!(
                    !html.contains("fictional-client-secret"),
                    "should omit credentials from setup"
                );
            }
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
    use async_trait::async_trait;
    use edgezero_core::http::request_builder;
    use std::net::IpAddr;
    use trusted_server_core::consent::jurisdiction::Jurisdiction;
    use trusted_server_core::platform::{
        GeoInfo, PlatformConfigStore, PlatformError, PlatformGeo, PlatformSecretStore, StoreId,
        StoreName, UnavailableKvStore,
    };
    use trusted_server_core::test_support::scripted_client::{ScriptedHttpClient, TestClock};

    struct CountryOnlyUsGeo;

    impl PlatformGeo for CountryOnlyUsGeo {
        fn lookup(
            &self,
            _client_ip: Option<IpAddr>,
        ) -> Result<Option<GeoInfo>, Report<PlatformError>> {
            Ok(Some(GeoInfo::country_region("US", None)))
        }
    }

    struct UnusedStores;

    #[async_trait(?Send)]
    impl PlatformConfigStore for UnusedStores {
        fn get(&self, _: &StoreName, _: &str) -> Result<String, Report<PlatformError>> {
            Err(Report::new(PlatformError::ConfigStore))
        }
        async fn put(&self, _: &StoreId, _: &str, _: &str) -> Result<(), Report<PlatformError>> {
            Err(Report::new(PlatformError::ConfigStore))
        }
        async fn delete(&self, _: &StoreId, _: &str) -> Result<(), Report<PlatformError>> {
            Err(Report::new(PlatformError::ConfigStore))
        }
    }

    #[async_trait(?Send)]
    impl PlatformSecretStore for UnusedStores {
        fn get_bytes(&self, _: &StoreName, _: &str) -> Result<Vec<u8>, Report<PlatformError>> {
            Err(Report::new(PlatformError::SecretStore))
        }
        async fn create(&self, _: &StoreId, _: &str, _: &str) -> Result<(), Report<PlatformError>> {
            Err(Report::new(PlatformError::SecretStore))
        }
        async fn delete(&self, _: &StoreId, _: &str) -> Result<(), Report<PlatformError>> {
            Err(Report::new(PlatformError::SecretStore))
        }
    }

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
        let state = build_state_with_settings(settings.clone()).expect("should build Axum state");
        for (cookie, allowed) in [("", false), ("__gpp=DBABLA~BVQqAAAAAgA.QA", true)] {
            let req = request_builder()
                .uri("https://publisher.example.com/article")
                .header("cookie", cookie)
                .body(edgezero_core::body::Body::empty())
                .expect("should build country-only US request");
            let clock = TestClock::new();
            let services = RuntimeServices::builder()
                .config_store(Arc::new(UnusedStores))
                .secret_store(Arc::new(UnusedStores))
                .kv_store(Arc::new(UnavailableKvStore))
                .outbound_client(ScriptedHttpClient::forbidding().http_client())
                .clock(clock.monotonic_clock())
                .geo(Arc::new(CountryOnlyUsGeo))
                .client_info(ClientInfo {
                    client_ip: Some("203.0.113.7".parse().expect("should parse fixture IP")),
                    ..ClientInfo::default()
                })
                .build();
            let mut ec = state
                .identity
                .read_request(&services, &req)
                .expect("should read the country-only US request")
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

#[cfg(test)]
mod tests {
    use super::*;
    use trusted_server_core::integrations::{
        HeaderMutation, IntegrationRequestFilter, RequestFilterDecision, RequestFilterEffects,
        RequestFilterInput,
    };
    use trusted_server_core::test_support::nextjs_auction::{self, NextJsAuctionOrigin};

    /// Short-circuits routing with a 403, as a bot-protection challenge does.
    struct ChallengeRequestFilter;

    #[async_trait::async_trait(?Send)]
    impl IntegrationRequestFilter for ChallengeRequestFilter {
        fn integration_id(&self) -> &'static str {
            "challenge"
        }

        async fn filter_request(
            &self,
            _input: RequestFilterInput<'_>,
        ) -> Result<RequestFilterDecision, Report<TrustedServerError>> {
            let mut response = Response::new(edgezero_core::body::Body::from("blocked"));
            *response.status_mut() = StatusCode::FORBIDDEN;
            Ok(RequestFilterDecision::Respond {
                response: Box::new(response),
                effects: RequestFilterEffects {
                    request_headers: Vec::new(),
                    response_headers: vec![HeaderMutation::set("x-challenge", "1")],
                },
            })
        }
    }

    #[tokio::test]
    async fn ec_route_runs_request_filters() {
        let origin = NextJsAuctionOrigin::default();
        let services = nextjs_auction::services(&origin);
        let client = services.outbound_client().clone();
        let mut state = build_state_with_services(nextjs_auction::settings(), Some(services))
            .expect("should build app state");
        Arc::get_mut(&mut state)
            .expect("should uniquely own new app state")
            .registry = Arc::new(IntegrationRegistry::from_request_filters(vec![Arc::new(
            ChallengeRequestFilter,
        )]));
        let router = router_builder(&state).with_state(client).build();
        let request = axum::http::Request::builder()
            .method(Method::POST)
            .uri("https://test-publisher.example.com/_ts/api/v1/ec")
            .body(edgezero_core::body::Body::empty())
            .expect("should build EC route request");

        let response = router
            .oneshot(request)
            .await
            .expect("should route EC request");

        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "should let a request filter answer the EC route"
        );
        assert_eq!(
            response.headers().get("x-challenge"),
            Some(&HeaderValue::from_static("1")),
            "should apply the filter's response-header effect"
        );
    }

    #[tokio::test]
    async fn service_worker_refusal_precedes_request_filters() {
        let origin = NextJsAuctionOrigin::default();
        let services = nextjs_auction::services(&origin);
        let client = services.outbound_client().clone();
        let mut settings = nextjs_auction::settings();
        settings.auction.rewrite_creatives = true;
        let mut state =
            build_state_with_services(settings, Some(services)).expect("should build app state");
        Arc::get_mut(&mut state)
            .expect("should uniquely own new app state")
            .registry = Arc::new(IntegrationRegistry::from_request_filters(vec![Arc::new(
            ChallengeRequestFilter,
        )]));
        let router = router_builder(&state).with_state(client).build();

        // The ordinary request shows that the filter covers this route.
        for (worker, challenged) in [(false, true), (true, false)] {
            let mut request = axum::http::Request::builder()
                .method(Method::GET)
                .uri("https://test-publisher.example.com/first-party/proxy");
            if worker {
                request = request.header("service-worker", "script");
            }
            let request = request
                .body(edgezero_core::body::Body::empty())
                .expect("should build proxy request");

            let response = router
                .clone()
                .oneshot(request)
                .await
                .expect("should route proxy request");

            assert_eq!(
                response.status(),
                StatusCode::FORBIDDEN,
                "should refuse or challenge the request with worker={worker}"
            );
            assert_eq!(
                response.headers().contains_key("x-challenge"),
                challenged,
                "should run the request filter only for ordinary scripts, worker={worker}"
            );
        }
    }
}
