//! Buffered publisher and API dispatch shared by Axum and Cloudflare.
//!
//! Both adapters can complete the origin body before handing off a response.
//! Keep the navigation, provider and withdrawal ordering identical; the caller
//! supplies the origin limits, decoding mode and shared-cache header family.

use std::sync::Arc;

use edgezero_core::http::{Request, Response};
use error_stack::Report;

use crate::auction::AuctionOrchestrator;
use crate::auction::endpoints::{AuctionIdentity, handle_auction};
use crate::ec::app::IdentityApp;
use crate::ec::page_load::NavigationPermit;
use crate::error::{TrustedServerError, http_error};
use crate::integrations::{
    IntegrationRegistry, ProxyDispatchInput, RequestFilterRegistryInput,
    RequestFilterRegistryOutcome,
};
use crate::platform::RuntimeServices;
use crate::proxy::{
    handle_first_party_click, handle_first_party_proxy, handle_first_party_proxy_rebuild,
    handle_first_party_proxy_sign,
};
use crate::publisher::{
    AuctionDispatch, PublisherOriginOptions, buffer_publisher_response_async, handle_page_bids,
    handle_publisher_request, handle_tsjs_dynamic, publisher_owner_error,
    reaches_trusted_server_namespace,
};
use crate::request_signing::{handle_trusted_server_discovery, handle_verify_signature};
use crate::response_privacy::enforce_terminal_private_cache_privacy;

/// Routes that apply the shared EC lifecycle, including withdrawal on
/// non-navigation requests. Admin reads and explicit EC calls run separately.
#[derive(Clone, Copy)]
pub enum EcRoute {
    /// Publisher fallback, including integration proxy routes.
    Publisher,
    /// Browser auction.
    Auction,
    /// Single-page re-auction.
    PageBids,
    /// Prepared consent snapshot.
    ConsentUpdate,
    /// Proxied resource.
    FirstPartyProxy,
    /// Creative click.
    FirstPartyClick,
    /// Signed URL generation.
    FirstPartySign,
    /// Creative proxy reconstruction.
    FirstPartyProxyRebuild,
    /// Public discovery document.
    TrustedServerDiscovery,
    /// Signature verification.
    VerifySignature,
    /// Dynamic page script.
    Tsjs,
}

/// Application dependencies for a single buffered dispatch.
pub struct BufferedDispatch<'a> {
    /// Shared identity configuration and record service.
    pub identity: &'a Arc<IdentityApp>,
    /// Integration routes and filters.
    pub registry: &'a IntegrationRegistry,
    /// Auction execution for API and publisher requests.
    pub orchestrator: &'a AuctionOrchestrator,
    /// Adapter-specific publisher response handling.
    pub origin: PublisherOriginOptions,
}

impl BufferedDispatch<'_> {
    /// Serves the EC route after the integration request filters, as every other
    /// identity route runs them.
    pub async fn ec_route(&self, services: &RuntimeServices, mut req: Request) -> Response {
        let geo_info = services
            .geo()
            .lookup(services.client_info().client_ip)
            .unwrap_or_else(|error| {
                log::warn!("EC route geo lookup fails: {error}");
                None
            });
        let mut response = match self
            .registry
            .filter_request(RequestFilterRegistryInput {
                settings: self.identity.settings(),
                services,
                req: &mut req,
                geo_info: geo_info.as_ref(),
            })
            .await
        {
            Ok(RequestFilterRegistryOutcome::Continue(effects)) => {
                let mut response = self.identity.ec_route(services, req).await;
                effects.apply_to_response(&mut response);
                response
            }
            Ok(RequestFilterRegistryOutcome::Respond { response, effects }) => {
                let mut response = *response;
                effects.apply_to_response(&mut response);
                response
            }
            Err(error) => http_error(&error),
        };
        // Challenges and filter errors are EC responses too. Protect the
        // final result from cache directives added by operator middleware.
        enforce_terminal_private_cache_privacy(&mut response);
        response
    }

    /// Apply the request filters, run the route and finalize all response effects.
    ///
    /// # Errors
    ///
    /// Returns a request identity error before the route can run.
    pub async fn dispatch(
        &self,
        services: &RuntimeServices,
        mut req: Request,
        route: EcRoute,
    ) -> Result<Response, Report<TrustedServerError>> {
        let scheduler = req
            .extensions()
            .get::<edgezero_core::after_response::AfterResponseHandle>()
            .cloned();
        let mut ec = self.identity.read_request(services, &req)?;
        self.identity.apply_cookie_opt_outs(&req, &mut ec.context);
        let method = req.method().clone();
        let path = req.uri().path().to_owned();
        let effects = match self
            .registry
            .filter_request(RequestFilterRegistryInput {
                settings: self.identity.settings(),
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
                let response = ec.finalize(self.identity, response).await;
                return Ok(response);
            }
            Err(error) => return Ok(ec.finalize(self.identity, http_error(&error)).await),
        };
        // Borrows of the graph and context remain local to this request. Neither
        // the non-Send graph nor a response snapshot enters shared App extensions.
        // A client refused creation keeps the graph so bidders receive only an EC
        // with a consented row; its writes are gated separately below.
        let graph = ec.graph.as_ref();
        let use_store = ec.store_writes_allowed();
        let auction = AuctionDispatch {
            integration_registry: self.registry,
            orchestrator: self.orchestrator,
            slots: self.identity.settings().creative_opportunity_slots(),
            registry: Some(self.identity.partners()),
        };
        let mut page_lookups = None;
        let mut after_response = None;
        let result = match route {
            EcRoute::ConsentUpdate => Ok(self.identity.consent_update(&req)),
            EcRoute::FirstPartyProxy => {
                handle_first_party_proxy(self.identity.settings(), services, &ec.context, req).await
            }
            EcRoute::FirstPartyClick => {
                handle_first_party_click(self.identity.settings(), services, &ec.context, req).await
            }
            EcRoute::FirstPartySign => {
                handle_first_party_proxy_sign(self.identity.settings(), services, req).await
            }
            EcRoute::FirstPartyProxyRebuild => {
                handle_first_party_proxy_rebuild(self.identity.settings(), services, req).await
            }
            EcRoute::TrustedServerDiscovery => {
                handle_trusted_server_discovery(self.identity.settings(), services, req)
            }
            EcRoute::VerifySignature => {
                handle_verify_signature(self.identity.settings(), services, req).await
            }
            EcRoute::Tsjs => handle_tsjs_dynamic(&req, self.registry, self.origin.edge_header),
            EcRoute::Auction => {
                handle_auction(
                    self.identity.settings(),
                    self.orchestrator,
                    AuctionIdentity {
                        graph,
                        registry: Some(self.identity.partners()),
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
                    self.identity.settings(),
                    services,
                    graph,
                    auction,
                    &mut ec.context,
                    req,
                )
                .await
            }
            EcRoute::Publisher if self.registry.has_route(&method, &path) => self
                .registry
                .handle_proxy(ProxyDispatchInput {
                    method: &method,
                    path: &path,
                    settings: self.identity.settings(),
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
                    self.identity
                        .prepare_navigation(&mut ec.context, &req, ec.creation_allowed)
                        .await;
                }
                let eligible =
                    ec.context.has_navigation_permit() && ec.creation_allowed && graph.is_some();
                let page_identity = if eligible {
                    self.identity
                        .prepare_identity_lookups(services, &req, &mut ec.context, graph)
                        .await
                } else {
                    None
                };
                if eligible {
                    after_response = self.identity.prepare_after_response_lookups(
                        services,
                        &req,
                        &ec.context,
                        graph,
                        ec.creation_allowed,
                    );
                }
                // Keep errors inside this route result so withdrawal still finalizes.
                let origin = async {
                    let (publisher_response, owner) = handle_publisher_request(
                        self.identity.settings(),
                        services,
                        graph,
                        &mut ec.context,
                        auction,
                        req,
                        self.origin,
                    )
                    .await?;
                    ec.context.set_recovery_eligible(eligible);
                    let response = buffer_publisher_response_async(
                        publisher_response,
                        &method,
                        self.identity.settings(),
                        self.registry,
                        self.orchestrator,
                        services,
                        self.origin.input_cap,
                    )
                    .await?;
                    owner.attach(response).map_err(publisher_owner_error)
                };
                match self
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
            self.identity
                .collect_identity_lookups(lookups, &mut ec.context)
                .await;
        }
        effects.apply_to_response(&mut response);
        self.identity
            .finalize(
                &mut ec.context,
                ec.eids_cookie.as_deref(),
                &ec.sharedid,
                use_store,
                &mut response,
            )
            .await;
        // Registration failures are logged inside; the response is sent either way.
        let _registered = self.identity.schedule_after_response(
            ec.context,
            after_response,
            scheduler,
            services.outbound_client().clone(),
        );
        Ok(response)
    }
}
