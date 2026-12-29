//! Identity app shared by every adapter.
//!
//! [`IdentityApp`] holds the identity state that every adapter needs: the
//! settings, the partner registry, the identity-provider coordinators, the EC
//! record store, the rate limiter and where Prebid keeps the `SharedID`. An adapter builds it once per process
//! or isolate from the platform services it supplies through
//! [`IdentityPlatform`], so no identity route rebuilds that state per request.
//!
//! [`IdentityApp::mount`] registers the identity routes the core app owns on
//! the adapter's router. The shared app owns identity request preparation,
//! partner dispatch, record persistence and response finalization; adapters
//! supply platform services and response-delivery scheduling.

mod lookups;

pub use lookups::{
    AfterResponseLookups, IdentityLookups, PageIdentityDispatch, joined_cookie_header,
};
mod lifecycle;
mod route;
#[cfg(test)]
mod route_tests;
#[cfg(test)]
mod sliding_tests;
pub use lifecycle::IdentityRequest;
pub use route::{EC_PATH, EC_ROUTE_METHODS};

use std::sync::Arc;

use edgezero_core::context::RequestContext;
use edgezero_core::error::EdgeError;
use edgezero_core::http::{Method, Request, Response};
use edgezero_core::router::RouterBuilder;
use error_stack::Report;

use crate::error::{TrustedServerError, http_error};
use crate::integrations::gpt_diagnostics::prepare_request;
use crate::integrations::prebid::{PrebidConsentHashFormat, PrebidIntegrationConfig};
use crate::settings::Settings;

use super::admin::{
    ADMIN_EC_PATH, ADMIN_EIDS_PATH, handle_admin_ec_lookup, handle_admin_eids_lookup,
};
use super::coordinator::ProviderCoordinator;
use super::kv::KvIdentityGraph;
use super::kv_backend::EcKvStore;
use super::rate_limiter::{NoRateLimit, RateLimiter};
use super::registry::PartnerRegistry;
use super::sharedid::SharedIdStorage;

/// Platform services an adapter supplies to the [`IdentityApp`].
///
/// An adapter without an EC record store leaves `record_store` and
/// `rate_limiter` `None`, and the app answers locally. An adapter that
/// supplies a record store here must also supply a rate limiter, so
/// [`IdentityApp::build`] never makes store-backed sync endpoints unlimited by
/// omission. A store bound later with [`IdentityApp::bind_record_store`] keeps
/// the limiter the app was built with: the no-op limiter when none was
/// supplied, which is how Axum runs by default.
///
/// The app holds the record store and the rate limiter across requests, in
/// state every request handler shares, so both must be `Send` and `Sync`.
/// [`EcKvStore`] and [`RateLimiter`] themselves carry no such bound: a store
/// used within one request may be local.
#[derive(Default)]
pub struct IdentityPlatform {
    /// EC record store backing the identity graph, when the adapter has one.
    pub record_store: Option<Arc<dyn EcKvStore + Send + Sync>>,
    /// Rate limiter for sync endpoints and provider lookups. `None` applies
    /// no limit and is only accepted when `record_store` is also `None`.
    pub rate_limiter: Option<Arc<dyn RateLimiter + Send + Sync>>,
    /// Identity providers, when the adapter has provider implementations.
    ///
    /// `None` builds the partner registry from `[ec]` without provider
    /// ownership ([`PartnerRegistry::from_ec`]) and runs no provider.
    pub providers: Option<IdentityProviders>,
}

/// Identity providers an adapter runs, with the partner registry their
/// coordinators were built against.
pub struct IdentityProviders {
    /// Partner registry that marks the sources enabled providers own.
    pub partners: Arc<PartnerRegistry>,
    /// Coordinator for providers collected before the response, if any.
    pub page: Option<Arc<ProviderCoordinator>>,
    /// Coordinator for providers collected after the response, pull-sync
    /// partners included, if any.
    pub after_response: Option<Arc<ProviderCoordinator>>,
}

/// Identity state built once and shared by every identity route.
pub struct IdentityApp {
    settings: Arc<Settings>,
    partners: Arc<PartnerRegistry>,
    page_identity: Option<Arc<ProviderCoordinator>>,
    after_response_identity: Option<Arc<ProviderCoordinator>>,
    record_store: Option<Arc<dyn EcKvStore + Send + Sync>>,
    rate_limiter: Arc<dyn RateLimiter + Send + Sync>,
    sharedid_storage: SharedIdStorage,
    consent_hash_format: PrebidConsentHashFormat,
}

impl IdentityApp {
    /// Builds the identity app from settings and adapter platform services.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// let app = IdentityApp::build(settings, IdentityPlatform::default())?;
    /// assert!(app.identity_graph().is_none());
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`TrustedServerError::Configuration`] when the partner
    /// configuration cannot build a [`PartnerRegistry`], or when the platform
    /// supplies a record store without a rate limiter, or Prebid configuration
    /// cannot be parsed or validated.
    pub fn build(
        settings: Arc<Settings>,
        platform: IdentityPlatform,
    ) -> Result<Arc<Self>, Report<TrustedServerError>> {
        let rate_limiter = match (&platform.record_store, platform.rate_limiter) {
            (Some(_), None) => {
                return Err(Report::new(TrustedServerError::Configuration {
                    message:
                        "identity app needs a rate limiter when an EC record store is supplied"
                            .to_string(),
                }));
            }
            (_, Some(rate_limiter)) => rate_limiter,
            (None, None) => Arc::new(NoRateLimit) as Arc<dyn RateLimiter + Send + Sync>,
        };
        let (partners, page_identity, after_response_identity) = match platform.providers {
            Some(IdentityProviders {
                partners,
                page,
                after_response,
            }) => (partners, page, after_response),
            None => (
                Arc::new(PartnerRegistry::from_ec(&settings.ec)?),
                None,
                None,
            ),
        };
        let prebid = settings.integration_config::<PrebidIntegrationConfig>("prebid")?;
        let sharedid_storage = SharedIdStorage::from_managed_user_ids(
            prebid
                .as_ref()
                .map_or(&[][..], |config| config.managed_user_ids.as_slice()),
        );
        let consent_hash_format = prebid
            .as_ref()
            .map_or(PrebidConsentHashFormat::default(), |config| {
                config.consent_hash_format
            });
        Ok(Arc::new(Self {
            settings,
            partners,
            page_identity,
            after_response_identity,
            record_store: platform.record_store,
            rate_limiter,
            sharedid_storage,
            consent_hash_format,
        }))
    }

    /// Returns the settings the app was built from.
    #[must_use]
    pub fn settings(&self) -> &Arc<Settings> {
        &self.settings
    }

    /// Returns the partner registry built once at startup.
    #[must_use]
    pub fn partners(&self) -> &Arc<PartnerRegistry> {
        &self.partners
    }

    /// Returns the coordinator for providers collected before the response,
    /// when any is enabled.
    #[must_use]
    pub fn page_identity(&self) -> Option<&Arc<ProviderCoordinator>> {
        self.page_identity.as_ref()
    }

    /// Returns the coordinator for providers collected after the response,
    /// pull-sync partners included, when any is enabled.
    #[must_use]
    pub fn after_response_identity(&self) -> Option<&Arc<ProviderCoordinator>> {
        self.after_response_identity.as_ref()
    }

    /// Returns the EC identity graph over the app's record store, when the
    /// adapter supplied one.
    ///
    /// Every graph this returns shares the one store built with the app and
    /// applies the provider policy of the app's partner registry.
    #[must_use]
    pub fn identity_graph(&self) -> Option<KvIdentityGraph> {
        self.record_store.as_ref().map(|store| {
            KvIdentityGraph::from_shared(Arc::clone(store) as Arc<dyn EcKvStore>)
                .with_registry(Arc::clone(&self.partners))
        })
    }

    /// Returns the rate limiter for sync endpoints and provider lookups.
    #[must_use]
    pub fn rate_limiter(&self) -> &dyn RateLimiter {
        self.rate_limiter.as_ref()
    }

    /// Returns where Prebid keeps the `SharedID`, resolved once at startup.
    #[must_use]
    pub fn sharedid_storage(&self) -> &SharedIdStorage {
        &self.sharedid_storage
    }

    /// Registers the identity routes the core app owns on `router`.
    ///
    /// Registers `GET` on `/_ts/admin/ec`, `/_ts/admin/ec/{id}` and
    /// `/_ts/admin/eids`. Admin EC lookup answers from the record store, or
    /// with `501 Not Implemented` when the adapter supplied none. Every route
    /// first runs GPT diagnostics request preparation, which strips the
    /// reserved console query and cookie and answers with an error response
    /// when preparation fails. The routes run no EC lifecycle, so a read-only
    /// diagnostic never ingests the operator's cookies. Other methods on these
    /// paths reach the adapter's fallback, which denies admin diagnostics.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// let router = app.mount(RouterService::builder()).build();
    /// ```
    #[must_use]
    pub fn mount(self: &Arc<Self>, router: RouterBuilder) -> RouterBuilder {
        let ec_lookup = Arc::clone(self);
        let ec_lookup_by_id = Arc::clone(self);
        let eids_lookup = Arc::clone(self);
        router
            .route(ADMIN_EC_PATH, Method::GET, move |ctx: RequestContext| {
                let app = Arc::clone(&ec_lookup);
                async move { Ok::<_, EdgeError>(app.admin_ec_lookup(ctx.into_request()?).await) }
            })
            .route(
                ADMIN_EC_BY_ID_PATH,
                Method::GET,
                move |ctx: RequestContext| {
                    let app = Arc::clone(&ec_lookup_by_id);
                    async move {
                        Ok::<_, EdgeError>(app.admin_ec_lookup(ctx.into_request()?).await)
                    }
                },
            )
            .route(ADMIN_EIDS_PATH, Method::GET, move |ctx: RequestContext| {
                let app = Arc::clone(&eids_lookup);
                async move { Ok::<_, EdgeError>(app.admin_eids_lookup(ctx.into_request()?)) }
            })
    }

    async fn admin_ec_lookup(&self, request: Request) -> Response {
        let request = match self.prepare(request) {
            Ok(request) => request,
            Err(report) => return http_error(&report),
        };
        let graph = self.identity_graph();
        handle_admin_ec_lookup(graph.as_ref(), &self.partners, &request)
            .await
            .unwrap_or_else(|report| http_error(&report))
    }

    fn admin_eids_lookup(&self, request: Request) -> Response {
        self.prepare(request)
            .and_then(|request| {
                handle_admin_eids_lookup(
                    &self.partners,
                    self.sharedid_storage.cookie_name(),
                    &request,
                )
            })
            .unwrap_or_else(|report| http_error(&report))
    }

    /// Runs GPT diagnostics request preparation, as every adapter route does
    /// before its handler, so the reserved console query and cookie never
    /// reach an identity handler.
    fn prepare(&self, mut request: Request) -> Result<Request, Report<TrustedServerError>> {
        prepare_request(&self.settings, &mut request)?;
        Ok(request)
    }
}

const ADMIN_EC_BY_ID_PATH: &str = "/_ts/admin/ec/{id}";

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use edgezero_core::body::Body;
    use edgezero_core::http::{StatusCode, header};
    use edgezero_core::router::RouterService;
    use serde_json::json;

    use super::*;
    use crate::ec::kv_backend::test_support::InMemoryEcKv;
    use crate::ec::kv_types::{KvEid, KvEntry};
    use crate::integrations::gpt_diagnostics::{
        GPT_DIAGNOSTICS_COOKIE, GPT_DIAGNOSTICS_INTEGRATION_ID, GPT_DIAGNOSTICS_QUERY,
    };
    use crate::test_support::tests::create_test_settings;

    const MISSING_EC_ID: &str =
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.abc123";
    const SEEDED_EC_ID: &str =
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb.abc123";

    fn store_platform() -> IdentityPlatform {
        IdentityPlatform {
            record_store: Some(Arc::new(InMemoryEcKv::new("ec_store"))),
            rate_limiter: Some(Arc::new(NoRateLimit)),
            providers: None,
        }
    }

    fn router_for(platform: IdentityPlatform) -> RouterService {
        let app = IdentityApp::build(Arc::new(create_test_settings()), platform)
            .expect("should build the identity app");
        app.mount(RouterService::builder()).build()
    }

    async fn get(router: &RouterService, path: &str) -> Response {
        let request = http::Request::builder()
            .method(Method::GET)
            .uri(path)
            .body(Body::empty())
            .expect("should build request");
        router
            .oneshot(request)
            .await
            .expect("should dispatch request")
    }

    #[tokio::test]
    async fn mounted_admin_ec_lookup_checks_the_supplied_store() {
        let path = format!("/_ts/admin/ec/{MISSING_EC_ID}");
        for (case, platform, path, expected) in [
            (
                "missing row with store",
                store_platform(),
                path.as_str(),
                StatusCode::NOT_FOUND,
            ),
            (
                "bare path without store",
                IdentityPlatform::default(),
                "/_ts/admin/ec",
                StatusCode::NOT_IMPLEMENTED,
            ),
            (
                "ID path without store",
                IdentityPlatform::default(),
                path.as_str(),
                StatusCode::NOT_IMPLEMENTED,
            ),
        ] {
            let router = router_for(platform);
            let response = get(&router, path).await;
            assert_eq!(
                response.status(),
                expected,
                "{case}: should report the lookup outcome"
            );
        }
    }

    #[test]
    fn prepare_strips_the_reserved_console_query_and_cookie() {
        let app = IdentityApp::build(
            Arc::new(create_test_settings()),
            IdentityPlatform::default(),
        )
        .expect("should build the identity app");
        let request = http::Request::builder()
            .method(Method::GET)
            .uri(format!(
                "/_ts/admin/eids?{GPT_DIAGNOSTICS_QUERY}=true&keep=1"
            ))
            .header(
                header::COOKIE,
                format!("{GPT_DIAGNOSTICS_COOKIE}=1; other=2"),
            )
            .body(Body::empty())
            .expect("should build request");

        let prepared = app.prepare(request).expect("should prepare the request");

        assert_eq!(
            prepared.uri().query(),
            Some("keep=1"),
            "should strip the reserved console query"
        );
        let cookies = prepared
            .headers()
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .collect::<Vec<_>>()
            .join("; ");
        assert!(
            !cookies.contains(GPT_DIAGNOSTICS_COOKIE),
            "should strip the reserved console cookie"
        );
    }

    #[tokio::test]
    async fn mounted_admin_routes_fail_closed_when_diagnostics_preparation_fails() {
        let mut settings = create_test_settings();
        settings
            .integrations
            .insert_config(
                GPT_DIAGNOSTICS_INTEGRATION_ID,
                &json!({ "enabled": true, "unknown_field": true }),
            )
            .expect("should insert an invalid diagnostics configuration");
        let app = IdentityApp::build(Arc::new(settings), store_platform())
            .expect("should build the identity app");
        let router = app.mount(RouterService::builder()).build();

        for path in [
            "/_ts/admin/eids".to_owned(),
            "/_ts/admin/ec".to_owned(),
            format!("/_ts/admin/ec/{MISSING_EC_ID}"),
        ] {
            let response = get(&router, &path).await;

            assert_eq!(
                response.status(),
                StatusCode::INTERNAL_SERVER_ERROR,
                "should answer {path} with the preparation error instead of the handler"
            );
        }
    }

    #[tokio::test]
    async fn mounted_admin_eids_lookup_answers_locally() {
        let router = router_for(IdentityPlatform::default());

        let response = get(&router, "/_ts/admin/eids").await;

        assert_eq!(
            response.status(),
            StatusCode::OK,
            "should answer the EIDs echo without a record store"
        );
    }

    #[test]
    fn build_validates_consent_hash_format_and_uses_it_only_for_enabled_prebid() {
        for (case, enabled, format, expected) in [
            (
                "enabled",
                true,
                "with-addtl-consent",
                Some(PrebidConsentHashFormat::WithAddtlConsent),
            ),
            (
                "disabled",
                false,
                "with-addtl-consent",
                Some(PrebidConsentHashFormat::Legacy),
            ),
            ("unknown format", true, "unknown", None),
        ] {
            let mut settings = create_test_settings();
            settings
                .integrations
                .insert_config(
                    "prebid",
                    &json!({
                        "enabled": enabled,
                        "consent_hash_format": format,
                    }),
                )
                .expect("should configure consent hash format");

            let result = IdentityApp::build(Arc::new(settings), IdentityPlatform::default());
            if let Some(expected) = expected {
                let app = result.expect("should build the identity app");
                assert_eq!(
                    app.consent_hash_format, expected,
                    "{case}: should use the expected hash format"
                );
            } else {
                assert!(
                    result.is_err(),
                    "{case}: should fail startup rather than fall back to legacy hashing"
                );
            }
        }
    }

    #[test]
    fn build_resolves_the_sharedid_storage_from_prebid() {
        let mut settings = create_test_settings();
        settings
            .integrations
            .insert_config(
                "prebid",
                &json!({
                    "enabled": true,
                    "external_bundle_url": "https://assets.example.com/prebid/trusted-prebid.js",
                    "external_bundle_sha256": "a".repeat(64),
                    "external_bundle_sri": format!("sha384-{}", "A".repeat(64)),
                    "managed_user_ids": [
                        { "name": "sharedId", "storage": { "type": "cookie", "name": "_pubcid" } }
                    ],
                }),
            )
            .expect("should configure Prebid");

        let app = IdentityApp::build(Arc::new(settings), IdentityPlatform::default())
            .expect("should build the identity app");

        assert_eq!(
            app.sharedid_storage(),
            &SharedIdStorage::Cookie {
                name: "_pubcid".to_owned(),
                expires_days: None,
            },
            "should resolve the SharedID cookie named by Prebid's storage.name"
        );
    }

    #[test]
    fn build_requires_a_limiter_when_a_record_store_is_supplied() {
        let settings = Arc::new(create_test_settings());
        let store_without_limiter = IdentityPlatform {
            rate_limiter: None,
            ..store_platform()
        };

        for (case, platform, expected_store, allowed) in [
            (
                "no platform services",
                IdentityPlatform::default(),
                None,
                true,
            ),
            (
                "record store and limiter",
                store_platform(),
                Some("ec_store"),
                true,
            ),
            (
                "record store without limiter",
                store_without_limiter,
                None,
                false,
            ),
        ] {
            let result = IdentityApp::build(Arc::clone(&settings), platform);
            if allowed {
                let app = result.expect("should build the identity app");
                assert_eq!(
                    app.identity_graph()
                        .as_ref()
                        .map(KvIdentityGraph::store_name),
                    expected_store,
                    "{case}: should keep only the supplied store"
                );
                assert!(
                    !app.rate_limiter()
                        .exceeded("partner", 1)
                        .expect("should check the rate limit"),
                    "{case}: should use the no-limit policy"
                );
            } else {
                let Err(report) = result else {
                    panic!("{case}: should not start without limiter");
                };
                assert!(
                    matches!(
                        report.current_context(),
                        TrustedServerError::Configuration { .. }
                    ),
                    "{case}: should report a configuration error"
                );
            }
        }
    }

    #[tokio::test]
    async fn mounted_routes_share_the_supplied_store_across_requests() {
        let store: Arc<dyn EcKvStore + Send + Sync> = Arc::new(InMemoryEcKv::new("ec_store"));
        let graph = KvIdentityGraph::from_shared(Arc::clone(&store) as Arc<dyn EcKvStore>);
        let router = router_for(IdentityPlatform {
            record_store: Some(store),
            rate_limiter: Some(Arc::new(NoRateLimit)),
            providers: None,
        });
        graph
            .create(
                SEEDED_EC_ID,
                &KvEntry::minimal("partner.example", "uid-1", 1_741_824_000),
            )
            .await
            .expect("should seed the supplied record store");

        let mut statuses = Vec::new();
        for _ in 0..2 {
            statuses.push(
                get(&router, &format!("/_ts/admin/ec/{SEEDED_EC_ID}"))
                    .await
                    .status(),
            );
        }

        assert_eq!(
            statuses,
            vec![StatusCode::OK, StatusCode::OK],
            "should read the record written after mounting on every request, so no request builds its own store"
        );
    }

    #[tokio::test]
    async fn identity_graph_applies_the_owner_policy_of_the_supplied_registry() {
        // Arrange: the settings configure no provider; only the supplied
        // registry knows `example-provider`.
        let store: Arc<dyn EcKvStore + Send + Sync> = Arc::new(InMemoryEcKv::new("ec_store"));
        let mut row = KvEntry::minimal("ids.example.com", "kept-uid", 1_741_824_000);
        row.ids.insert(
            "ids.example.com".to_owned(),
            serde_json::from_value(json!({
                "uid": "kept-uid",
                "eids": [{"uids": [
                    {"id": "kept-uid", "atype": 1, "owner": "example-provider"},
                    {"id": "orphan-uid", "atype": 1, "owner": "removed-provider"}
                ]}]
            }))
            .expect("should build a mixed-owner record"),
        );
        KvIdentityGraph::from_shared(Arc::clone(&store) as Arc<dyn EcKvStore>)
            .create(SEEDED_EC_ID, &row)
            .await
            .expect("should seed the row");
        let partners = Arc::new(PartnerRegistry::empty().with_stored_owner(
            "example-provider",
            &["ids.example.com"],
            None,
        ));
        let app = IdentityApp::build(
            Arc::new(create_test_settings()),
            IdentityPlatform {
                record_store: Some(store),
                rate_limiter: Some(Arc::new(NoRateLimit)),
                providers: Some(IdentityProviders {
                    partners,
                    page: None,
                    after_response: None,
                }),
            },
        )
        .expect("should build the identity app");

        // Act
        let (entry, _) = app
            .identity_graph()
            .expect("should open the identity graph")
            .get(SEEDED_EC_ID)
            .await
            .expect("should read the row")
            .expect("should hold the row");

        // Assert
        let ids: Vec<&str> = entry.ids["ids.example.com"]
            .eids()
            .iter()
            .flat_map(KvEid::uids)
            .map(|uid| uid.id().as_str())
            .collect();
        assert_eq!(
            ids,
            vec!["kept-uid"],
            "should keep the UID of the registry's owner and drop the removed owner's"
        );
    }

    #[test]
    fn build_keeps_the_supplied_partner_registry_and_coordinators() {
        let partners = Arc::new(PartnerRegistry::empty());
        let page: Arc<ProviderCoordinator> = Arc::new(
            ProviderCoordinator::new(
                Vec::new(),
                Arc::clone(&partners),
                Duration::from_millis(100),
            )
            .expect("should build the page coordinator"),
        );
        let after_response: Arc<ProviderCoordinator> = Arc::new(
            ProviderCoordinator::new(
                Vec::new(),
                Arc::clone(&partners),
                Duration::from_millis(100),
            )
            .expect("should build the after-response coordinator"),
        );

        let app = IdentityApp::build(
            Arc::new(create_test_settings()),
            IdentityPlatform {
                providers: Some(IdentityProviders {
                    partners: Arc::clone(&partners),
                    page: Some(Arc::clone(&page)),
                    after_response: Some(Arc::clone(&after_response)),
                }),
                ..IdentityPlatform::default()
            },
        )
        .expect("should build the identity app");

        assert!(
            Arc::ptr_eq(app.partners(), &partners),
            "should keep the registry the providers were built against"
        );
        assert!(
            app.page_identity()
                .is_some_and(|coordinator| Arc::ptr_eq(coordinator, &page)),
            "should keep the page coordinator"
        );
        assert!(
            app.after_response_identity()
                .is_some_and(|coordinator| Arc::ptr_eq(coordinator, &after_response)),
            "should keep the after-response coordinator"
        );
    }

    #[test]
    fn build_without_providers_runs_none() {
        let app = IdentityApp::build(
            Arc::new(create_test_settings()),
            IdentityPlatform::default(),
        )
        .expect("should build the identity app");

        assert!(
            app.page_identity().is_none() && app.after_response_identity().is_none(),
            "should run no provider without provider implementations"
        );
    }
}
