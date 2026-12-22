//! Sliding EC lifetime behavior through shared request and response processing.

use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use edgezero_core::body::Body;
use edgezero_core::http::{Method, Request, Response, StatusCode, header};
use edgezero_core::ingress::{InboundOrigin, OriginSource};
use error_stack::Report;
use serde_json::json;

use super::{IdentityApp, IdentityPlatform};
use crate::cookies::template_cache_policy::{validate_cookie_names, validate_sharedid_key_cookie};
use crate::ec::coordinator::results::{
    DropCounts, LookupResults, LookupStatus, OptOutMemory, ProviderLookup,
};
use crate::ec::eid_types::{AgentType, EidFields, Expiry, ProviderId, SourceDomain, UidValue};
use crate::ec::kv_backend::test_support::{FailingEcKv, InMemoryEcKv, WriteFailingEcKv};
use crate::ec::kv_backend::{EcKvLookup, EcKvStore, EcKvWrite, EcKvWriteOutcome};
use crate::ec::kv_types::{KvEid, KvEntry, KvMetadata, KvUid};
use crate::ec::rate_limiter::NoRateLimit;
use crate::ec::{EcContext, EcKvSnapshot, current_timestamp};
use crate::error::TrustedServerError;
use crate::http_util::RuntimeRequestOrigin;
use crate::platform::test_support::{NoopConfigStore, NoopSecretStore, noop_services};
use crate::platform::{ClientInfo, GeoInfo, PlatformError, PlatformGeo, RuntimeServices};
use crate::request_timing::RequestTimings;
use crate::response_privacy::apply_response_headers_with_cache_privacy;
use crate::settings::ProxyAssetRoute;
use crate::test_support::tests::create_test_settings;

const EC: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.ABC123";
const CUSTOM_MAX_AGE: &str = "Max-Age=2592000";

struct ObservedStore {
    inner: Arc<dyn EcKvStore + Send + Sync>,
    reads: AtomicUsize,
    writes: AtomicUsize,
}

#[async_trait::async_trait(?Send)]
impl EcKvStore for ObservedStore {
    fn store_name(&self) -> &str {
        self.inner.store_name()
    }
    async fn lookup(&self, key: &str) -> Result<Option<EcKvLookup>, Report<TrustedServerError>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.lookup(key).await
    }
    async fn key_exists(&self, key: &str) -> Result<bool, Report<TrustedServerError>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.key_exists(key).await
    }
    async fn insert(
        &self,
        key: &str,
        write: EcKvWrite<'_>,
    ) -> Result<EcKvWriteOutcome, Report<TrustedServerError>> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        self.inner.insert(key, write).await
    }
    async fn list_keys_with_prefix(
        &self,
        prefix: &str,
        limit: u32,
    ) -> Result<Vec<String>, Report<TrustedServerError>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.list_keys_with_prefix(prefix, limit).await
    }
    async fn delete(&self, key: &str) -> Result<(), Report<TrustedServerError>> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        self.inner.delete(key).await
    }
}

struct FixtureGeo;
impl PlatformGeo for FixtureGeo {
    fn lookup(&self, _ip: Option<IpAddr>) -> Result<Option<GeoInfo>, Report<PlatformError>> {
        Ok(Some(GeoInfo::country_region("US", Some("TN".to_owned()))))
    }
}

struct Fixture {
    app: Arc<IdentityApp>,
    services: RuntimeServices,
    store: Option<Arc<ObservedStore>>,
}

impl Fixture {
    fn new(enabled: bool, store_available: bool) -> Self {
        Self::with_store(
            enabled,
            store_available.then(|| {
                Arc::new(InMemoryEcKv::new("sliding-fixture")) as Arc<dyn EcKvStore + Send + Sync>
            }),
        )
    }

    fn with_store(enabled: bool, inner: Option<Arc<dyn EcKvStore + Send + Sync>>) -> Self {
        Self::with_options(enabled, Some(30), inner)
    }

    fn defaults(store_available: bool) -> Self {
        Self::with_options(
            false,
            None,
            store_available.then(|| {
                Arc::new(InMemoryEcKv::new("default-fixture")) as Arc<dyn EcKvStore + Send + Sync>
            }),
        )
    }

    fn with_options(
        enabled: bool,
        lifetime: Option<u16>,
        inner: Option<Arc<dyn EcKvStore + Send + Sync>>,
    ) -> Self {
        let mut settings = create_test_settings();
        settings.ec.partners.clear();
        settings.publisher.domain = "publisher.example.com".to_owned();
        let mut ec = serde_json::to_value(&settings.ec).expect("should encode EC settings");
        if let Some(days) = lifetime {
            ec["max_age_days"] = json!(days);
        }
        if enabled {
            ec["sliding_refresh"] = json!(true);
        }
        settings.ec = serde_json::from_value(ec).expect("should configure EC lifetime");
        settings.proxy.asset_routes.push(ProxyAssetRoute::new(
            "/assets/",
            "https://assets.example.com",
        ));
        let store = inner.map(|inner| {
            Arc::new(ObservedStore {
                inner,
                reads: AtomicUsize::new(0),
                writes: AtomicUsize::new(0),
            })
        });
        let app = IdentityApp::build(
            Arc::new(settings),
            IdentityPlatform {
                record_store: store
                    .as_ref()
                    .map(|store| Arc::clone(store) as Arc<dyn EcKvStore + Send + Sync>),
                rate_limiter: Some(Arc::new(NoRateLimit)),
                providers: None,
            },
        )
        .expect("should build identity app");
        let base = noop_services();
        let services = RuntimeServices::builder()
            .config_store(Arc::new(NoopConfigStore))
            .secret_store(Arc::new(NoopSecretStore))
            .kv_store(Arc::new(edgezero_core::key_value_store::NoopKvStore))
            .outbound_client(base.outbound_client().clone())
            .clock(base.clock().clone())
            .geo(Arc::new(FixtureGeo))
            .client_info(ClientInfo {
                client_ip: Some("192.0.2.7".parse().expect("should parse example IP")),
                ..ClientInfo::default()
            })
            .build();
        Self {
            app,
            services,
            store,
        }
    }

    fn assert_no_store_io(&self) {
        self.assert_no_store_io_for("fixture");
    }

    fn assert_no_store_io_for(&self, case: &str) {
        if let Some(store) = &self.store {
            assert_eq!(
                store.reads.load(Ordering::SeqCst),
                0,
                "{case}: should add no identity record reads"
            );
            assert_eq!(
                store.writes.load(Ordering::SeqCst),
                0,
                "{case}: should add no identity record writes"
            );
        }
    }

    async fn visit(&self, case: Case, update: fn(&mut EcContext)) -> (Response, EcKvSnapshot) {
        let request = case.request();
        let mut identity = self
            .app
            .read_request(&self.services, &request)
            .expect("should read identity request");
        identity.creation_allowed = case.allow_creation;
        self.app
            .prepare_navigation(&mut identity.context, &request, identity.creation_allowed)
            .await;
        update(&mut identity.context);
        let use_store = identity.store_writes_allowed();
        let mut response = http::Response::builder()
            .status(case.status)
            .header(header::CONTENT_TYPE, case.content_type)
            .header(header::CACHE_CONTROL, "public, max-age=120")
            .header("surrogate-control", "max-age=120")
            .body(Body::from("example-response"))
            .expect("should build origin response");
        self.app
            .finalize(
                &mut identity.context,
                identity.eids_cookie.as_deref(),
                &identity.sharedid,
                use_store,
                &mut response,
            )
            .await;
        apply_response_headers_with_cache_privacy(self.app.settings(), &mut response);
        (response, identity.context.kv_snapshot().clone())
    }
}

struct Case {
    method: Method,
    path: &'static str,
    status: StatusCode,
    content_type: &'static str,
    document: bool,
    consent: Option<bool>,
    ec: Option<&'static str>,
    allow_creation: bool,
    conflicting_header: bool,
}
impl Default for Case {
    fn default() -> Self {
        Self {
            method: Method::GET,
            path: "/article",
            status: StatusCode::OK,
            content_type: "text/html",
            document: true,
            consent: Some(true),
            ec: Some(EC),
            allow_creation: true,
            conflicting_header: false,
        }
    }
}
impl Case {
    fn request(&self) -> Request {
        let mut cookie = self
            .ec
            .map(|ec| format!("ts-ec={ec}; "))
            .unwrap_or_default();
        if let Some(consent) = self.consent {
            cookie.push_str(if consent {
                "us_privacy=1YNN"
            } else {
                "us_privacy=1YYN"
            });
        }
        let mut request = http::Request::builder()
            .method(self.method.clone())
            .uri(self.path)
            .header(header::COOKIE, cookie)
            .header(
                "sec-fetch-dest",
                if self.document { "document" } else { "empty" },
            )
            .body(Body::empty())
            .expect("should build publisher request");
        if self.conflicting_header {
            request.headers_mut().insert(
                "x-ts-ec",
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb.XYZ789"
                    .parse()
                    .expect("should encode ignored header"),
            );
        }
        request
    }
}

fn cookies(response: &Response) -> Vec<&str> {
    response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|value| value.to_str().expect("should decode response cookie"))
        .collect()
}
fn assert_same_ec_renewed(response: &Response, case: &str) {
    let set = cookies(response);
    assert_eq!(
        set.len(),
        1,
        "{case}: should renew only the EC cookie: {set:?}"
    );
    assert!(
        set[0].starts_with(&format!("ts-ec={EC};")),
        "{case}: should preserve the complete EC value"
    );
    assert!(
        set[0].contains(CUSTOM_MAX_AGE),
        "{case}: should apply the full configured thirty-day lifetime: {set:?}"
    );
    assert!(
        !response.headers().contains_key("x-ts-ec"),
        "{case}: should not expose a generated identity header"
    );
    assert_eq!(
        response
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("private, max-age=0"),
        "{case}: should guard renewed identity against public caching"
    );
    assert!(
        !response.headers().contains_key("surrogate-control"),
        "{case}: should remove edge caching on renewed identity"
    );
}
fn present(live: bool) -> EcKvSnapshot {
    let mut entry = KvEntry::tombstone(current_timestamp());
    entry.consent.ok = live;
    EcKvSnapshot::Present {
        ec_id: EC.to_owned(),
        entry: Box::new(entry),
        generation: Some(1),
    }
}
fn known_missing(context: &mut EcContext) {
    context.set_kv_snapshot(EcKvSnapshot::Missing {
        ec_id: EC.to_owned(),
    });
}
fn known_revoked(context: &mut EcContext) {
    context.set_kv_snapshot(present(false));
}
fn known_failed(context: &mut EcContext) {
    context.set_kv_snapshot(EcKvSnapshot::Failed {
        ec_id: EC.to_owned(),
    });
}
fn known_live(context: &mut EcContext) {
    context.set_kv_snapshot(present(true));
}

#[tokio::test(flavor = "current_thread")]
async fn renewal_uses_known_snapshot_without_record_io() {
    for (case, fixture, update, renew, live_snapshot) in [
        (
            "unread with failing store",
            Fixture::with_store(true, Some(Arc::new(FailingEcKv::new("unread-store")))),
            (|_: &mut EcContext| {}) as fn(&mut EcContext),
            true,
            false,
        ),
        (
            "unread without store",
            Fixture::new(true, false),
            |_| {},
            true,
            false,
        ),
        (
            "known absent",
            Fixture::new(true, true),
            known_missing,
            false,
            false,
        ),
        (
            "known withdrawn",
            Fixture::new(true, true),
            known_revoked,
            false,
            false,
        ),
        (
            "known failed",
            Fixture::new(true, true),
            known_failed,
            false,
            false,
        ),
        (
            "known live",
            Fixture::new(true, true),
            known_live,
            true,
            true,
        ),
    ] {
        let (response, snapshot) = fixture.visit(Case::default(), update).await;

        if renew {
            assert_same_ec_renewed(&response, case);
            if live_snapshot {
                assert!(
                    snapshot.entry_for(EC).is_some_and(|entry| entry.consent.ok),
                    "{case}: should preserve live snapshot"
                );
            } else {
                assert_eq!(
                    snapshot,
                    EcKvSnapshot::NotRead,
                    "{case}: should preserve unread snapshot"
                );
            }
        } else {
            assert!(
                cookies(&response).is_empty(),
                "{case}: should not renew held EC"
            );
        }
        fixture.assert_no_store_io_for(case);
    }
}

fn add_lookup(context: &mut EcContext) {
    known_live(context);
    let uid = KvUid::new(
        UidValue::try_from("example-provider-uid").expect("should build UID"),
        AgentType::try_from(1).expect("should build agent type"),
        None,
        Some(ProviderId::new("example-provider")),
        Expiry::Never,
    );
    context.set_lookup_results(LookupResults::new(
        EC,
        vec![ProviderLookup {
            provider: ProviderId::new("example-provider"),
            status: LookupStatus::Found {
                kept: 1,
                dropped: DropCounts::default(),
            },
            entries: vec![(
                SourceDomain::try_from("provider.example.com").expect("should build source"),
                vec![KvEid::new(EidFields::default(), vec![uid])],
            )],
            cleared: Vec::new(),
            opt_out: OptOutMemory::Unchanged,
        }],
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn request_graph_times_geo_and_finalization_without_response_extensions() {
    let fixture = Fixture::new(false, true);
    let mut request = Case {
        ec: None,
        ..Case::default()
    }
    .request();
    let timings = RequestTimings::new();
    request.extensions_mut().insert(timings.handle().clone());
    let mut identity = fixture
        .app
        .read_request(&fixture.services, &request)
        .expect("should read the navigation");
    assert!(
        timings.snapshot().geo_ms.is_some(),
        "should time the request geo lookup"
    );

    identity.creation_allowed = true;
    fixture
        .app
        .prepare_navigation(&mut identity.context, &request, true)
        .await;
    let ec = identity
        .context
        .ec_value()
        .expect("should generate an EC")
        .to_owned();
    assert_eq!(
        timings.snapshot().kv_ms,
        None,
        "should isolate the finalization write"
    );
    let response = http::Response::builder()
        .header(header::CONTENT_TYPE, "text/html")
        .body(Body::empty())
        .expect("should build an ordinary handler response");
    let _response = identity.finalize(&fixture.app, response).await;
    assert!(
        timings.snapshot().kv_ms.is_some(),
        "should time the finalization write"
    );
    let stored = fixture
        .app
        .identity_graph()
        .expect("should have a record store")
        .get(&ec)
        .await
        .expect("should read the committed EC");
    assert!(stored.is_some(), "should persist before releasing headers");
}

#[tokio::test(flavor = "current_thread")]
async fn failed_page_load_write_suppresses_renewal() {
    let failing = Arc::new(WriteFailingEcKv::new());
    let mut entry = KvEntry::tombstone(current_timestamp());
    entry.consent.ok = true;
    failing
        .seed(
            EC,
            &serde_json::to_string(&entry).expect("should encode row"),
            &serde_json::to_string(&KvMetadata::from_entry(&entry))
                .expect("should encode metadata"),
        )
        .await;
    let fixture = Fixture::with_store(true, Some(failing));
    let (response, _) = fixture.visit(Case::default(), add_lookup).await;
    assert!(
        cookies(&response).is_empty(),
        "should suppress renewal after planned write failure"
    );
    assert!(
        fixture
            .store
            .as_ref()
            .expect("should have observed store")
            .writes
            .load(Ordering::SeqCst)
            > 0,
        "should actually attempt the failing page-load write"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn renewal_obeys_existing_document_status_method_and_asset_gates() {
    for (method, path, status, content_type, document, conflicting_header, expected) in [
        (
            Method::GET,
            "/article",
            StatusCode::OK,
            "text/html",
            true,
            false,
            true,
        ),
        (
            Method::POST,
            "/article",
            StatusCode::OK,
            "application/xhtml+xml",
            true,
            false,
            true,
        ),
        (
            Method::HEAD,
            "/article",
            StatusCode::OK,
            "text/html; charset=utf-8",
            true,
            false,
            true,
        ),
        (
            Method::PATCH,
            "/article",
            StatusCode::INTERNAL_SERVER_ERROR,
            "text/html",
            true,
            false,
            true,
        ),
        (
            Method::GET,
            "/article",
            StatusCode::NOT_MODIFIED,
            "application/json",
            true,
            false,
            true,
        ),
        (
            Method::GET,
            "/article",
            StatusCode::FOUND,
            "text/html",
            true,
            false,
            false,
        ),
        (
            Method::GET,
            "/article",
            StatusCode::TEMPORARY_REDIRECT,
            "text/html",
            true,
            false,
            false,
        ),
        (
            Method::GET,
            "/article",
            StatusCode::OK,
            "application/json",
            true,
            false,
            false,
        ),
        (
            Method::GET,
            "/article",
            StatusCode::OK,
            "text/html",
            false,
            false,
            false,
        ),
        (
            Method::GET,
            "/assets/image",
            StatusCode::OK,
            "text/html",
            true,
            false,
            false,
        ),
        (
            Method::HEAD,
            "/assets/image",
            StatusCode::OK,
            "text/html",
            true,
            false,
            false,
        ),
        (
            Method::POST,
            "/assets/image",
            StatusCode::OK,
            "text/html",
            true,
            false,
            true,
        ),
        (
            Method::GET,
            "/article",
            StatusCode::OK,
            "text/html",
            true,
            true,
            true,
        ),
    ] {
        let case = format!(
            "{method} {path} {status} {content_type} document={document} conflicting_header={conflicting_header}"
        );
        let fixture = Fixture::new(true, true);
        let (response, _) = fixture
            .visit(
                Case {
                    method,
                    path,
                    status,
                    content_type,
                    document,
                    conflicting_header,
                    ..Case::default()
                },
                |_| {},
            )
            .await;
        if expected {
            assert_same_ec_renewed(&response, &case);
        } else {
            assert!(
                cookies(&response).is_empty(),
                "{case}: should keep ineligible response unchanged"
            );
        }
        fixture.assert_no_store_io_for(&case);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn unknown_consent_and_invalid_cookie_never_renew() {
    // Without a bound store an admitted document visit cannot mint, so an
    // invalid incoming cookie reaches the renewal gate itself.
    for (case, store_available) in [
        (
            Case {
                consent: None,
                ..Case::default()
            },
            true,
        ),
        (
            Case {
                ec: Some("invalid"),
                ..Case::default()
            },
            false,
        ),
    ] {
        let fixture = Fixture::new(true, store_available);
        let (response, _) = fixture.visit(case, |_| {}).await;
        assert!(
            cookies(&response).is_empty(),
            "should require a valid incoming EC and positive consent: {:?}",
            cookies(&response)
        );
        fixture.assert_no_store_io();
    }
}

fn ec_post(ec: Option<&str>) -> Request {
    let mut request = http::Request::builder()
        .method(Method::POST)
        .uri("https://publisher.example.com/_ts/api/v1/ec")
        .header(header::ORIGIN, "https://publisher.example.com")
        .header("sec-fetch-dest", "document")
        .header(
            header::COOKIE,
            format!(
                "{}us_privacy=1YNN",
                ec.map(|value| format!("ts-ec={value}; "))
                    .unwrap_or_default()
            ),
        )
        .body(Body::from(json!({}).to_string()))
        .expect("should build EC POST");
    request.extensions_mut().insert(RuntimeRequestOrigin::new(
        InboundOrigin::parse("https", "publisher.example.com", OriginSource::RuntimeUri)
            .expect("should provide publisher ingress"),
    ));
    request
}

#[tokio::test(flavor = "current_thread")]
async fn returning_ec_post_never_renews_even_with_document_headers() {
    let fixture = Fixture::new(true, true);
    let response = fixture
        .app
        .ec_route(&fixture.services, ec_post(Some(EC)))
        .await;
    assert_eq!(response.status(), StatusCode::OK, "should admit EC POST");
    assert!(
        cookies(&response).is_empty(),
        "should exclude API responses from sliding renewal"
    );
    fixture.assert_no_store_io();
}

#[tokio::test(flavor = "current_thread")]
async fn disabled_sliding_retains_existing_response_matrix() {
    for store_available in [true, false] {
        for (method, path, status, content_type, document) in [
            (Method::GET, "/article", StatusCode::OK, "text/html", true),
            (
                Method::POST,
                "/article",
                StatusCode::OK,
                "application/xhtml+xml",
                true,
            ),
            (
                Method::HEAD,
                "/article",
                StatusCode::NOT_MODIFIED,
                "application/json",
                true,
            ),
            (
                Method::GET,
                "/article",
                StatusCode::FOUND,
                "text/html",
                true,
            ),
            (
                Method::GET,
                "/article",
                StatusCode::OK,
                "application/json",
                true,
            ),
            (Method::GET, "/article", StatusCode::OK, "text/html", false),
            (
                Method::GET,
                "/assets/image",
                StatusCode::OK,
                "text/html",
                true,
            ),
        ] {
            let fixture = Fixture::defaults(store_available);
            let (response, snapshot) = fixture
                .visit(
                    Case {
                        method,
                        path,
                        status,
                        content_type,
                        document,
                        ..Case::default()
                    },
                    |_| {},
                )
                .await;
            let expected = http::Response::builder()
                .header(header::CONTENT_TYPE, content_type)
                .header(header::CACHE_CONTROL, "public, max-age=120")
                .header("surrogate-control", "max-age=120")
                .body(Body::empty())
                .expect("should build baseline header fixture");
            assert_eq!(
                response.headers(),
                expected.headers(),
                "should retain every baseline response header"
            );
            assert!(
                cookies(&response).is_empty(),
                "should preserve disabled response cookies"
            );
            assert_eq!(response.status(), status, "should preserve status");
            assert_eq!(
                response.headers()[header::CACHE_CONTROL],
                "public, max-age=120",
                "should preserve cache policy"
            );
            assert_eq!(
                response.headers()["surrogate-control"],
                "max-age=120",
                "should preserve edge policy"
            );
            assert_eq!(
                response
                    .into_body()
                    .into_bytes()
                    .expect("should keep buffered body"),
                b"example-response".as_slice(),
                "should preserve origin body"
            );
            assert_eq!(
                snapshot,
                EcKvSnapshot::NotRead,
                "should preserve disabled unread behavior"
            );
            fixture.assert_no_store_io();
        }
        let fixture = Fixture::defaults(store_available);
        let response = fixture
            .app
            .ec_route(&fixture.services, ec_post(Some(EC)))
            .await;
        assert_eq!(
            response.status(),
            if store_available {
                StatusCode::OK
            } else {
                StatusCode::NOT_IMPLEMENTED
            },
            "should preserve existing API status"
        );
        assert!(
            cookies(&response).is_empty(),
            "should preserve disabled API cookies"
        );
        fixture.assert_no_store_io();
    }
}

#[tokio::test(flavor = "current_thread")]
async fn withdrawal_preserves_zero_lifetime_with_sliding_on_or_off() {
    for enabled in [false, true] {
        let fixture = Fixture::new(enabled, false);
        let (response, _) = fixture
            .visit(
                Case {
                    consent: Some(false),
                    ..Case::default()
                },
                |_| {},
            )
            .await;
        let set = cookies(&response);
        assert_eq!(set.len(), 1, "should expire only held EC");
        assert!(
            set[0].starts_with("ts-ec=;") && set[0].contains("Max-Age=0"),
            "should preserve withdrawal deletion"
        );
    }
}

fn assert_new_ec_lifetime(response: &Response) {
    let set = cookies(response);
    let issued: Vec<_> = set
        .iter()
        .filter(|value| value.starts_with("ts-ec="))
        .collect();
    assert_eq!(
        issued.len(),
        1,
        "should issue exactly one EC cookie without a second renewal: {set:?}"
    );
    let ec = issued[0];
    assert!(
        !ec.starts_with(&format!("ts-ec={EC};")),
        "should issue a fresh identity"
    );
    assert!(
        ec.contains(CUSTOM_MAX_AGE),
        "should apply configured lifetime to new identity"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn publisher_creation_and_ec_post_creation_use_configured_lifetime() {
    for enabled in [false, true] {
        let fixture = Fixture::new(enabled, true);
        let (response, _) = fixture
            .visit(
                Case {
                    ec: None,
                    allow_creation: true,
                    ..Case::default()
                },
                |_| {},
            )
            .await;
        assert_new_ec_lifetime(&response);
        let fixture = Fixture::new(enabled, true);
        let response = fixture.app.ec_route(&fixture.services, ec_post(None)).await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "should admit creation POST"
        );
        assert_new_ec_lifetime(&response);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn refused_client_gets_no_renewal_or_record_io() {
    let fixture = Fixture::new(true, true);
    let (response, _) = fixture
        .visit(
            Case {
                allow_creation: false,
                ..Case::default()
            },
            |_| {},
        )
        .await;
    assert!(
        cookies(&response).is_empty(),
        "should not renew a client refused identity creation"
    );
    fixture.assert_no_store_io();
}

fn orphan(context: &mut EcContext) {
    known_missing(context);
    context.set_recovery_eligible(true);
}

#[tokio::test(flavor = "current_thread")]
async fn proven_orphan_rotation_uses_configured_lifetime() {
    let fixture = Fixture::new(true, true);
    let (response, _) = fixture.visit(Case::default(), orphan).await;
    assert_new_ec_lifetime(&response);
}

#[test]
fn identity_and_configured_sharedid_cookies_remain_forbidden_template_keys() {
    assert!(
        validate_cookie_names(&["ts-ec".to_owned()], &[]).is_err(),
        "should reject EC as shared template key"
    );
    assert!(
        validate_sharedid_key_cookie(&["publisherIdentity".to_owned()], Some("publisherIdentity"))
            .is_err(),
        "should reject the configured SharedID name as shared template key"
    );
}

#[tokio::test]
async fn renewal_authorization_cannot_be_reused_by_low_level_finalization() {
    let fixture = Fixture::new(true, false);
    let request = Case::default().request();
    let mut identity = fixture
        .app
        .read_request(&fixture.services, &request)
        .expect("should read returning browser");
    fixture
        .app
        .prepare_navigation(&mut identity.context, &request, identity.creation_allowed)
        .await;
    let mut first = http::Response::builder()
        .header(header::CONTENT_TYPE, "text/html")
        .body(Body::empty())
        .expect("should build initial document");
    fixture
        .app
        .finalize(
            &mut identity.context,
            None,
            &identity.sharedid,
            false,
            &mut first,
        )
        .await;
    assert!(
        first
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .any(|value| value.as_bytes().starts_with(b"ts-ec=")),
        "should establish positive renewal through the actual document caller"
    );
    let mut cloned = identity.context.clone();
    for context in [&mut identity.context, &mut cloned] {
        let mut second = Response::new(Body::empty());
        crate::ec::finalize::ec_finalize_response(
            fixture.app.settings(),
            context,
            None,
            &fixture.app.partners,
            &crate::ec::finalize::FinalizeRequest {
                eids_cookie: None,
                sharedid: &identity.sharedid,
                now: None,
            },
            &mut second,
        )
        .await;
        assert!(
            !second
                .headers()
                .get_all(header::SET_COOKIE)
                .iter()
                .any(|value| value.as_bytes().starts_with(b"ts-ec=")),
            "should not reuse consumed or cloned document authorization"
        );
    }
}
