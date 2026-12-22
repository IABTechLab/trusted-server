//! Portable identity scenarios through the real Axum router and finalizer.

use std::cell::RefCell;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use edgezero_core::after_response::{AfterResponseHandle, AfterResponseScheduler};
use edgezero_core::body::Body;
use edgezero_core::error::EdgeError;
use edgezero_core::http::{Method, Request, StatusCode, header, request_builder};
use edgezero_core::ingress::{InboundOrigin, OriginSource};
use edgezero_core::ja4::Ja4Source;
use edgezero_core::router::RouterService;
use error_stack::Report;
use futures::executor::block_on;
use futures::future::LocalBoxFuture;
use trusted_server_core::ec::kv::KvIdentityGraph;
use trusted_server_core::ec::normalize_ec_id_for_kv;
use trusted_server_core::http_util::RuntimeRequestOrigin;
use trusted_server_core::platform::{
    ClientInfo, GeoInfo, PlatformConfigStore, PlatformError, PlatformGeo, PlatformSecretStore,
    RuntimeServices, StoreId, StoreName, UnavailableKvStore,
};
use trusted_server_core::settings::Settings;
use trusted_server_core::test_support::identity_conformance::{
    Adapter, ApiObservation, ApiRequest, Consent, Geo, ID5_LOOKUP, Navigation, Observation,
    RecordingStore, Scenario, configure_api_request, configure_http_fixture, id5_partner_fixture,
    id5_provider_fixture, tcf_consent_cookie, verify_api_identity_expiries,
    verify_ec_get_optout_expiries, verify_failed_ec_creation, verify_http_contract,
    verify_identity_gates, verify_known_non_browser_navigation,
};
use trusted_server_core::test_support::ja4::{
    CHROME_USER_AGENT, PYTHON_JA4, captured_ja4, insert_ja4,
};
use trusted_server_core::test_support::scripted_client::{
    ScriptedHttpClient, ScriptedReply, TestClock,
};

use crate::app::TrustedServerApp;

const DOCUMENT: &str = "<html><head></head><body>Example article</body></html>";
const ORIGIN: &str = "https://origin.example.com/article";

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
pub(super) fn settings() -> Settings {
    let mut settings = Settings::from_toml(
        r#"
        [[handlers]]
        path = "^/_ts/admin"
        username = "example-admin"
        password = "example-password"
        [publisher]
        domain = "publisher.example.com"
        cookie_domain = ".publisher.example.com"
        origin_url = "https://origin.example.com"
        proxy_secret = "example-proxy-secret"
        [ec]
        passphrase = "example-secret-at-least-32-bytes-long"
        [request_signing]
        enabled = false
        config_store_id = "example-config"
        secret_store_id = "example-secrets"
        "#,
    )
    .expect("should parse conformance settings");
    configure_http_fixture(&mut settings);
    settings
}

struct FixtureGeo(Geo);

impl PlatformGeo for FixtureGeo {
    fn lookup(&self, _: Option<IpAddr>) -> Result<Option<GeoInfo>, Report<PlatformError>> {
        match self.0 {
            Geo::Gdpr => Ok(Some(GeoInfo::country_region("DE", None))),
            Geo::UsCalifornia => Ok(Some(GeoInfo::country_region("US", Some("CA".to_owned())))),
            Geo::Missing => Ok(None),
            Geo::Failed => Err(Report::new(PlatformError::Geo)),
        }
    }
}

struct AxumAdapter {
    store: RecordingStore,
}

impl Adapter for AxumAdapter {
    fn navigate(&mut self, navigation: &Navigation) -> Observation {
        self.execute(navigation, None).response
    }

    fn exchange(&mut self, request: &ApiRequest) -> ApiObservation {
        self.execute(
            &Navigation {
                geo: request.geo,
                ..Navigation::default()
            },
            Some(request),
        )
    }
}

impl AxumAdapter {
    fn execute(&mut self, navigation: &Navigation, api: Option<&ApiRequest>) -> ApiObservation {
        let clock = TestClock::new();
        let origin = ScriptedHttpClient::new(&clock);
        origin.respond_to(
            api.map_or(Method::GET, |request| request.method.clone()),
            &api.map_or_else(
                || ORIGIN.to_owned(),
                |request| format!("https://origin.example.com{}", request.path),
            ),
            {
                let reply = ScriptedReply::status(
                    api.map_or(StatusCode::OK, |request| request.origin_status),
                );
                let mime = api.map_or("text/html", |request| request.origin_content_type);
                let reply = if mime.is_empty() {
                    reply
                } else {
                    reply.header("content-type", mime)
                };
                reply
                    .header("cache-control", "public, max-age=600, s-maxage=600")
                    .header("surrogate-control", "max-age=600")
                    .header("cdn-cache-control", "public, max-age=600")
                    .header("cloudflare-cdn-cache-control", "public, max-age=600")
                    .body(DOCUMENT)
            },
        );
        let services = RuntimeServices::builder()
            .config_store(Arc::new(UnusedStores))
            .secret_store(Arc::new(UnusedStores))
            .kv_store(Arc::new(UnavailableKvStore))
            .outbound_client(origin.http_client())
            .clock(clock.monotonic_clock())
            .geo(Arc::new(FixtureGeo(navigation.geo)))
            .client_info(ClientInfo {
                client_ip: Some("192.0.2.7".parse().expect("should parse fixture IP")),
                ..ClientInfo::default()
            })
            .build();
        let mut configured = settings();
        if let Some(api) = api {
            configure_api_request(&mut configured, api);
        }
        let router = if api.is_some_and(|request| !request.store_enabled) {
            TrustedServerApp::routes_with_settings_and_services(configured, services)
        } else {
            TrustedServerApp::routes_with_settings_services_and_ec_store(
                configured,
                services,
                self.store.clone(),
            )
        }
        .expect("should build the Axum conformance router");
        let mut cookies = Vec::new();
        match navigation.consent {
            Consent::Granted => cookies.push(tcf_consent_cookie(true)),
            Consent::Denied => cookies.push(tcf_consent_cookie(false)),
            Consent::Missing => {}
        }
        if let Some(identity) = &navigation.ec_cookie {
            cookies.push(format!("ts-ec={identity}"));
        }
        let document = navigation.destination == "document";
        let request: Request = request_builder()
            .method(Method::GET)
            .uri("https://publisher.example.com/article")
            .header("sec-fetch-dest", navigation.destination)
            .header(
                "sec-fetch-mode",
                if document { "navigate" } else { "no-cors" },
            )
            .header(header::ACCEPT, if document { "text/html" } else { "*/*" })
            .header(header::USER_AGENT, navigation.user_agent)
            .header(header::COOKIE, cookies.join("; "))
            .body(Body::empty())
            .expect("should build conformance navigation");
        let mut request = if let Some(api) = api {
            let mut builder = request_builder()
                .method(api.method.clone())
                .uri(format!("https://publisher.example.com{}", api.path))
                .header(header::USER_AGENT, navigation.user_agent);
            for (name, value) in &api.headers {
                builder = builder.header(name.as_str(), value.as_str());
            }
            builder
                .body(Body::from(api.body.clone()))
                .expect("should build API conformance request")
        } else {
            request
        };
        // This router seam bypasses native ingress; supply its validated
        // public origin and, where the scenario has one, the JA4 a trusted
        // proxy header gives `ctx.ja4()`.
        request.extensions_mut().insert(RuntimeRequestOrigin::new(
            InboundOrigin::parse("https", "publisher.example.com", OriginSource::RuntimeUri)
                .expect("should validate fixture public origin"),
        ));
        // A known non-browser API client sends a browser User-Agent over a
        // non-browser TLS stack, whose trusted JA4 the shared gate refuses.
        let ja4 = if api.is_some_and(|request| request.known_non_browser) {
            Some(PYTHON_JA4)
        } else {
            navigation.ja4
        };
        if let Some(ja4) = ja4 {
            insert_ja4(
                request.extensions_mut(),
                captured_ja4(ja4, Ja4Source::TrustedProxyHeader),
            );
        }
        // Contract fixtures expose a synchronous adapter API.
        let response = block_on(router.oneshot(request)).expect("should dispatch the real router");
        let cache_control = response
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let edge_cache_headers_present = [
            "surrogate-control",
            "cdn-cache-control",
            "cloudflare-cdn-cache-control",
        ]
        .iter()
        .any(|name| response.headers().contains_key(*name));
        self.store.response_released();
        let status = response.status();
        let cookies = response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|value| {
                value
                    .to_str()
                    .expect("should decode response cookie")
                    .to_owned()
            })
            .collect();
        let body = block_on(response.into_body().into_bytes_bounded(1024 * 1024))
            .expect("should consume the complete publisher response")
            .to_vec();
        ApiObservation {
            response: Observation {
                status,
                cookies,
                body,
            },
            outbound: origin.requests(),
            cache_control,
            edge_cache_headers_present,
        }
    }
}

#[test]
fn identity_conformance_axum() {
    for scenario in Scenario::NAVIGATION_SCENARIOS {
        let store = RecordingStore::new(scenario == Scenario::WriteFailure);
        let mut adapter = AxumAdapter {
            store: store.clone(),
        };
        log::info!("Running Axum identity scenario {scenario:?}");
        scenario.verify(&mut adapter, &store);
    }
    let store = RecordingStore::new(false);
    let mut adapter = AxumAdapter {
        store: store.clone(),
    };
    verify_http_contract(&mut adapter, &store);
    let store = RecordingStore::new(true);
    let mut adapter = AxumAdapter {
        store: store.clone(),
    };
    verify_failed_ec_creation(&mut adapter, &store);
}

#[test]
fn identity_gates_axum() {
    let store = RecordingStore::new(false);
    verify_identity_gates(
        &mut AxumAdapter {
            store: store.clone(),
        },
        &store,
    );
}

#[test]
fn known_non_browser_navigation_axum() {
    let store = RecordingStore::new(false);
    verify_known_non_browser_navigation(
        &mut AxumAdapter {
            store: store.clone(),
        },
        &store,
    );
}

#[test]
fn api_identity_expiries_axum() {
    let mut adapter = AxumAdapter {
        store: RecordingStore::new(false),
    };
    verify_api_identity_expiries(&mut adapter);
    verify_ec_get_optout_expiries(&mut adapter);
}

/// The page-lookup budget of the provider fixtures.
const IDENTITY_BUDGET: Duration = Duration::from_millis(200);
/// The UID the fixture's ID5 endpoint answers with.
const ID5_UID: &str = "example-id5-uid";

thread_local! {
    /// After-response tasks the capturing scheduler holds, in schedule order.
    static HELD_TASKS: RefCell<Vec<LocalBoxFuture<'static, ()>>> = const { RefCell::new(Vec::new()) };
}

/// Holds every after-response task on the test thread until the test runs it,
/// so a later request can be handled while the earlier task is pending.
struct HoldingScheduler;

impl AfterResponseScheduler for HoldingScheduler {
    fn schedule(
        &self,
        _budget: Duration,
        task: LocalBoxFuture<'static, ()>,
    ) -> Result<(), EdgeError> {
        HELD_TASKS.with_borrow_mut(|tasks| tasks.push(task));
        Ok(())
    }
}

/// The real Axum router with an ID5 provider for a mirrored partner, whose
/// lookups the scripted client answers after `id5_delay`. The publisher
/// answers after `origin_delay`.
struct ProviderFixture {
    clock: TestClock,
    client: ScriptedHttpClient,
    store: RecordingStore,
    router: RouterService,
}

impl ProviderFixture {
    fn new(
        origin_status: StatusCode,
        origin_delay: Duration,
        id5_delay: Duration,
        collect: &str,
        geo: Geo,
    ) -> Self {
        Self::with_origin(
            ScriptedReply::status(origin_status)
                .header("content-type", "text/html")
                .body(DOCUMENT)
                .after(origin_delay),
            id5_delay,
            collect,
            geo,
        )
    }

    /// Like [`Self::new`], with the publisher origin answering `origin`.
    fn with_origin(origin: ScriptedReply, id5_delay: Duration, collect: &str, geo: Geo) -> Self {
        HELD_TASKS.with_borrow_mut(Vec::clear);
        let clock = TestClock::new();
        let client = ScriptedHttpClient::new(&clock);
        client.respond_to(Method::GET, ORIGIN, origin);
        client.respond_to(
            Method::POST,
            ID5_LOOKUP,
            ScriptedReply::status(StatusCode::OK)
                .body(
                    serde_json::json!({"universal_uid": ID5_UID, "signature":"",
                        "cache_control":{"max_age_sec":3600}})
                    .to_string(),
                )
                .after(id5_delay),
        );
        let services = RuntimeServices::builder()
            .config_store(Arc::new(UnusedStores))
            .secret_store(Arc::new(UnusedStores))
            .kv_store(Arc::new(UnavailableKvStore))
            .outbound_client(client.http_client())
            .clock(clock.monotonic_clock())
            .geo(Arc::new(FixtureGeo(geo)))
            .client_info(ClientInfo {
                client_ip: Some("192.0.2.7".parse().expect("should parse IP")),
                ..ClientInfo::default()
            })
            .build();
        let mut configured = settings();
        configured.ec.identity_budget_ms =
            u64::try_from(IDENTITY_BUDGET.as_millis()).expect("should fit the budget");
        let mut provider = id5_provider_fixture();
        provider["collect"] = serde_json::Value::from(collect);
        configured.ec.identity_providers =
            vec![serde_json::from_value(provider).expect("should configure ID5")];
        configured.ec.partners.push(
            serde_json::from_value(id5_partner_fixture(true)).expect("should configure partner"),
        );
        let store = RecordingStore::new(false);
        let router = TrustedServerApp::routes_with_settings_services_and_ec_store(
            configured,
            services,
            store.clone(),
        )
        .expect("should build router");
        Self {
            clock,
            client,
            store,
            router,
        }
    }

    /// Sends `request` through the router and returns the response with how
    /// long the test clock advanced while it was handled.
    fn send(&self, mut request: Request) -> (edgezero_core::http::Response, Duration) {
        request.extensions_mut().insert(RuntimeRequestOrigin::new(
            InboundOrigin::parse("https", "publisher.example.com", OriginSource::RuntimeUri)
                .expect("should validate origin"),
        ));
        request
            .extensions_mut()
            .insert(AfterResponseHandle::new(HoldingScheduler));
        let timer = self.clock.monotonic_clock();
        let started = timer.now();
        let response = self
            .clock
            .drive(self.router.clone().oneshot(request))
            .expect("should dispatch the request");
        (response, timer.now().duration_since(started))
    }

    /// Runs every after-response task the requests so far scheduled, as the
    /// runtime would once their responses were sent.
    fn run_held_tasks(&self) {
        for task in HELD_TASKS.with_borrow_mut(std::mem::take) {
            self.clock.drive(task);
        }
    }

    fn id5_lookups(&self) -> usize {
        self.client
            .requests()
            .iter()
            .filter(|request| request.uri.host() == Some("id5.example.com"))
            .count()
    }

    fn record(&self, identity: &str) -> trusted_server_core::ec::kv_types::KvEntry {
        // Read the record without adding a Tokio runtime to TestClock fixtures.
        block_on(KvIdentityGraph::new(self.store.clone()).get(&normalize_ec_id_for_kv(identity)))
            .expect("should read the identity record")
            .expect("should retain the identity record")
            .0
    }
}

fn navigation() -> Request {
    navigation_with("us_privacy=1YNN")
}

fn navigation_with(cookie: &str) -> Request {
    request_builder()
        .method(Method::GET)
        .uri("https://publisher.example.com/article")
        .header("sec-fetch-dest", "document")
        .header("sec-fetch-mode", "navigate")
        .header(header::ACCEPT, "text/html")
        .header(header::USER_AGENT, CHROME_USER_AGENT)
        .header(header::COOKIE, cookie)
        .body(Body::empty())
        .expect("should build navigation")
}

fn ec_post(tcf_cookie: &str, cookie: &str) -> Request {
    let tc_string = tcf_cookie
        .strip_prefix("euconsent-v2=")
        .expect("should encode TCF");
    request_builder()
        .method(Method::POST)
        .uri("https://publisher.example.com/_ts/api/v1/ec")
        .header(header::ORIGIN, "https://publisher.example.com")
        .header(header::USER_AGENT, CHROME_USER_AGENT)
        .header(header::COOKIE, cookie)
        .body(Body::from(
            serde_json::json!({"tcString": tc_string, "applicableSections": []}).to_string(),
        ))
        .expect("should build EC POST")
}

fn set_cookies(response: &edgezero_core::http::Response) -> Vec<String> {
    response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|value| {
            value
                .to_str()
                .expect("should decode response cookie")
                .to_owned()
        })
        .collect()
}

/// The live value of cookie `name` the response sets, if any.
fn set_value(response: &edgezero_core::http::Response, name: &str) -> Option<String> {
    set_cookies(response).iter().find_map(|cookie| {
        cookie
            .strip_prefix(&format!("{name}="))
            .and_then(|rest| rest.split(';').next())
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    })
}

fn decoded_mirror(response: &edgezero_core::http::Response) -> Option<String> {
    set_value(response, "__Host-ts-eids-mirror").map(|value| {
        String::from_utf8(
            URL_SAFE_NO_PAD
                .decode(value)
                .expect("should encode the mirror as unpadded base64url"),
        )
        .expect("should encode the mirror as UTF-8 JSON")
    })
}

#[test]
fn page_lookup_within_the_deadline_reaches_the_record_and_the_mirror_cookie() {
    // Arrange: ID-4. The origin and ID5 each take a quarter of the budget, so
    // overlapped work holds the response a quarter and serial work a half.
    let fixture = ProviderFixture::new(
        StatusCode::OK,
        IDENTITY_BUDGET / 4,
        IDENTITY_BUDGET / 4,
        "page",
        Geo::UsCalifornia,
    );

    // Act
    let (response, held) = fixture.send(navigation());
    fixture.run_held_tasks();

    // Assert
    assert_eq!(response.status(), StatusCode::OK, "should serve the page");
    assert_eq!(fixture.id5_lookups(), 1, "should look up ID5 on navigation");
    let identity = set_value(&response, "ts-ec").expect("should issue an EC");
    assert_eq!(
        fixture
            .record(&identity)
            .ids
            .get("id5.example.com")
            .map(|id| id.uid.as_str()),
        Some(ID5_UID),
        "should write the ID5 UID in the navigation's page-load write"
    );
    let mirror = decoded_mirror(&response)
        .expect("should set the mirror cookie on the navigation's response");
    assert!(
        mirror.contains(ID5_UID) && mirror.contains("id5.example.com"),
        "should mirror the ID5 UID found on this navigation, got {mirror}"
    );
    assert!(
        held < IDENTITY_BUDGET / 2,
        "should start ID5 while the origin fetch is pending, not after it, held {held:?}"
    );
}

#[test]
fn page_lookup_past_the_deadline_is_skipped_without_delaying_the_response() {
    // Arrange
    let fixture = ProviderFixture::new(
        StatusCode::OK,
        Duration::ZERO,
        IDENTITY_BUDGET * 5,
        "page",
        Geo::UsCalifornia,
    );

    // Act
    let (response, held) = fixture.send(navigation());
    fixture.run_held_tasks();

    // Assert
    assert_eq!(response.status(), StatusCode::OK, "should serve the page");
    assert_eq!(fixture.id5_lookups(), 1, "should look up ID5 on navigation");
    let identity = set_value(&response, "ts-ec").expect("should issue an EC");
    assert!(
        !fixture
            .record(&identity)
            .ids
            .contains_key("id5.example.com"),
        "should skip a provider that misses the deadline"
    );
    assert_eq!(
        decoded_mirror(&response),
        None,
        "should set no mirror cookie from a skipped lookup"
    );
    assert!(
        held <= IDENTITY_BUDGET,
        "should release the response at the deadline, held {held:?}"
    );
}

/// ID-9 with a page-only provider: grant A arrives with no EC while its ID5
/// lookup is slower than the deadline, and the script sends withdrawal B once
/// A answers. A's lookup is skipped at the deadline and its UID is never
/// stored, and B leaves no identity cookie. The after-response case is
/// [`follow_up_from_a_grant_with_no_ec_calls_no_provider`].
#[test]
fn withdrawal_after_a_grant_with_a_slow_lookup_leaves_no_live_identity() {
    // Arrange
    let fixture = ProviderFixture::new(
        StatusCode::OK,
        Duration::ZERO,
        IDENTITY_BUDGET * 5,
        "page",
        Geo::Gdpr,
    );
    let (grant, held) = fixture.send(ec_post(&tcf_consent_cookie(true), ""));
    let identity = set_value(&grant, "ts-ec").expect("should mint an EC for grant A");
    let sharedid = set_value(&grant, "_pubcid").expect("should set SharedID for grant A");
    assert_eq!(fixture.id5_lookups(), 1, "should look up ID5 for grant A");
    assert!(
        held <= IDENTITY_BUDGET,
        "should answer grant A by the lookup deadline, held {held:?}"
    );

    // Act
    let (withdrawal, _) = fixture.send(ec_post(
        &tcf_consent_cookie(false),
        &format!("ts-ec={identity}; _pubcid={sharedid}"),
    ));
    fixture.run_held_tasks();

    // Assert: A set no mirror (its lookup was skipped), so B has none to expire.
    for name in ["ts-ec", "_pubcid", "_pubcid_cst"] {
        assert!(
            set_cookies(&withdrawal)
                .iter()
                .any(|cookie| cookie.starts_with(&format!("{name}=;"))
                    && cookie.contains("Max-Age=0")),
            "withdrawal B should expire {name}: {:?}",
            set_cookies(&withdrawal)
        );
    }
    assert!(
        set_cookies(&withdrawal)
            .iter()
            .all(|cookie| cookie.contains("Max-Age=0")),
        "withdrawal B should set no identity cookie: {:?}",
        set_cookies(&withdrawal)
    );
    let record = fixture.record(&identity);
    assert!(!record.consent.ok, "should keep A's record withdrawn");
    assert!(
        !record.ids.contains_key("id5.example.com"),
        "should never store the slow lookup's UID"
    );
}

/// ID-9 with an after-response provider and a grant with no EC: the grant's
/// follow-up lookup never calls a provider, because follow-ups run only for
/// an EC that existed before the request. So no late UID can arrive after a
/// withdrawal that follows the grant.
#[test]
fn follow_up_from_a_grant_with_no_ec_calls_no_provider() {
    // Arrange
    let fixture = ProviderFixture::new(
        StatusCode::OK,
        Duration::ZERO,
        IDENTITY_BUDGET / 4,
        "after_response",
        Geo::Gdpr,
    );

    // Act
    let (grant, _) = fixture.send(ec_post(&tcf_consent_cookie(true), ""));
    let identity = set_value(&grant, "ts-ec").expect("should mint an EC for grant A");
    fixture.run_held_tasks();

    // Assert: whatever grant A scheduled has run, and called no provider.
    assert_eq!(
        fixture.id5_lookups(),
        0,
        "should call no provider for an EC minted by grant A"
    );
    assert!(
        !fixture
            .record(&identity)
            .ids
            .contains_key("id5.example.com"),
        "should store no UID from grant A's follow-up"
    );
}

/// Mints an EC with a grant, then sends a returning navigation whose
/// after-response lookup is held. With `withdraw`, a withdrawal is handled
/// before the held lookup runs. Returns the fixture and the EC.
fn held_follow_up_for_a_returning_reader(withdraw: bool) -> (ProviderFixture, String) {
    let fixture = ProviderFixture::new(
        StatusCode::OK,
        Duration::ZERO,
        IDENTITY_BUDGET / 4,
        "after_response",
        Geo::Gdpr,
    );
    let granted = tcf_consent_cookie(true);
    let (grant, _) = fixture.send(ec_post(&granted, ""));
    let identity = set_value(&grant, "ts-ec").expect("should mint an EC for the grant");
    let sharedid = set_value(&grant, "_pubcid").expect("should set SharedID for the grant");
    fixture.run_held_tasks();
    let cookies = format!("ts-ec={identity}; _pubcid={sharedid}");
    let (page, _) = fixture.send(navigation_with(&format!("{granted}; {cookies}")));
    assert_eq!(
        page.status(),
        StatusCode::OK,
        "should serve the returning page"
    );
    assert_eq!(
        fixture.id5_lookups(),
        0,
        "should hold the returning navigation's follow-up lookup until it runs"
    );
    if withdraw {
        let (withdrawal, _) = fixture.send(ec_post(&tcf_consent_cookie(false), &cookies));
        assert_eq!(
            withdrawal.status(),
            StatusCode::OK,
            "should accept the withdrawal"
        );
    }
    fixture.run_held_tasks();
    (fixture, identity)
}

/// Sends a returning, consented reader's navigation to a publisher origin
/// answering `origin`, then runs the navigation's held follow-up.
///
/// Returns the fixture, the navigation's response and the reader's EC.
fn returning_navigation_behind(
    origin: ScriptedReply,
) -> (ProviderFixture, edgezero_core::http::Response, String) {
    let fixture = ProviderFixture::with_origin(origin, Duration::ZERO, "after_response", Geo::Gdpr);
    let granted = tcf_consent_cookie(true);
    let (grant, _) = fixture.send(ec_post(&granted, ""));
    let identity = set_value(&grant, "ts-ec").expect("should mint an EC for the grant");
    let sharedid = set_value(&grant, "_pubcid").expect("should set SharedID for the grant");
    fixture.run_held_tasks();
    let cookies = format!("ts-ec={identity}; _pubcid={sharedid}");

    let (page, _) = fixture.send(navigation_with(&format!("{granted}; {cookies}")));
    fixture.run_held_tasks();
    (fixture, page, identity)
}

/// An after-response provider sends no lookup behind the `502` that Trusted
/// Server generates when the publisher origin is unreachable: that plain-text
/// error is not an eligible document, so finalize issues no follow-up permit.
#[test]
fn held_follow_up_calls_no_provider_behind_a_generated_502() {
    let (fixture, page, identity) = returning_navigation_behind(ScriptedReply::error(
        EdgeError::bad_gateway("example connection failure"),
    ));

    assert_eq!(
        page.status(),
        StatusCode::BAD_GATEWAY,
        "should answer the unreachable origin with a generated 502"
    );
    assert_eq!(
        page.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/plain; charset=utf-8"),
        "should generate the 502 as plain text"
    );
    assert_eq!(
        fixture.id5_lookups(),
        0,
        "should call no provider behind a generated 502"
    );
    assert!(
        !fixture
            .record(&identity)
            .ids
            .contains_key("id5.example.com"),
        "should store no follow-up UID"
    );
}

/// Control for [`held_follow_up_calls_no_provider_behind_a_generated_502`]: an
/// HTML `502` page that the origin sends is an eligible document, so the held
/// follow-up still calls ID5 and stores its UID.
#[test]
fn held_follow_up_calls_the_provider_behind_an_origin_html_502() {
    let (fixture, page, identity) = returning_navigation_behind(
        ScriptedReply::status(StatusCode::BAD_GATEWAY)
            .header("content-type", "text/html")
            .body(DOCUMENT),
    );

    assert_eq!(
        page.status(),
        StatusCode::BAD_GATEWAY,
        "should pass the origin's 502 through"
    );
    assert_eq!(
        page.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/html"),
        "should keep the origin's HTML error document"
    );
    assert_eq!(
        fixture.id5_lookups(),
        1,
        "should call ID5 behind an origin-sent 502"
    );
    assert_eq!(
        fixture
            .record(&identity)
            .ids
            .get("id5.example.com")
            .map(|id| id.uid.as_str()),
        Some(ID5_UID),
        "should store the follow-up's UID"
    );
}

/// Control for [`held_follow_up_for_a_returning_reader_calls_no_provider_after_a_withdrawal`]:
/// without the withdrawal, the same held lookup calls ID5 and stores its UID.
#[test]
fn held_follow_up_for_a_returning_reader_stores_the_uid() {
    let (fixture, identity) = held_follow_up_for_a_returning_reader(false);

    assert_eq!(
        fixture.id5_lookups(),
        1,
        "should call ID5 from the follow-up, proving the capture"
    );
    assert_eq!(
        fixture
            .record(&identity)
            .ids
            .get("id5.example.com")
            .map(|id| id.uid.as_str()),
        Some(ID5_UID),
        "should store the follow-up's UID"
    );
}

/// ID-9: a follow-up lookup held across a withdrawal reads the withdrawn row
/// when it runs, so it calls no provider and stores no UID.
#[test]
fn held_follow_up_for_a_returning_reader_calls_no_provider_after_a_withdrawal() {
    let (fixture, identity) = held_follow_up_for_a_returning_reader(true);

    assert_eq!(
        fixture.id5_lookups(),
        0,
        "should call no provider once consent is withdrawn"
    );
    let record = fixture.record(&identity);
    assert!(!record.consent.ok, "should keep the record withdrawn");
    assert!(
        !record.ids.contains_key("id5.example.com"),
        "should store no late UID"
    );
}

#[test]
fn redirect_cancels_page_lookups_without_waiting() {
    let fixture = ProviderFixture::new(
        StatusCode::FOUND,
        Duration::ZERO,
        Duration::from_secs(1),
        "page",
        Geo::UsCalifornia,
    );
    let (response, held) = fixture.send(navigation());
    assert_eq!(
        response.status(),
        StatusCode::FOUND,
        "should preserve redirect"
    );
    assert_eq!(
        fixture.client.requests().len(),
        2,
        "should start origin and page provider before cancellation"
    );
    assert!(
        held < IDENTITY_BUDGET,
        "should cancel redirect lookups without waiting for their deadline"
    );
    assert!(
        !response.headers().contains_key(header::SET_COOKIE),
        "should issue no identity cookies on redirect"
    );
    assert!(
        fixture.store.events().is_empty(),
        "should write no identity record on redirect"
    );
}

#[test]
fn redirect_cancels_delayed_hashed_email_status_without_waiting() {
    let clock = TestClock::new();
    let client = ScriptedHttpClient::new(&clock);
    client.respond_to(
        Method::GET,
        ORIGIN,
        ScriptedReply::status(StatusCode::FOUND).header("content-type", "text/html"),
    );
    let services = RuntimeServices::builder()
        .config_store(Arc::new(UnusedStores))
        .secret_store(Arc::new(UnusedStores))
        .kv_store(Arc::new(UnavailableKvStore))
        .outbound_client(client.http_client())
        .clock(clock.monotonic_clock())
        .geo(Arc::new(FixtureGeo(Geo::UsCalifornia)))
        .client_info(ClientInfo {
            client_ip: Some("192.0.2.7".parse().expect("should parse IP")),
            ..ClientInfo::default()
        })
        .build();
    let mut configured = settings();
    configured.ec.identity_budget_ms = 200;
    configured.ec.hashed_email = Some(
        serde_json::from_value(serde_json::json!({
            "endpoint":"https://status.example.com/status", "timeout_ms":100
        }))
        .expect("should configure bounded status lookup"),
    );
    configured.ec.identity_providers = vec![
        serde_json::from_value(serde_json::json!({
            "id": "liveramp",
            "kind": "liveramp",
            "endpoint": "https://envelope.example.com/lookup",
            "allowed_domains": ["envelope.example.com"],
            "sources": ["liveramp.example.com"],
            "settings": {
                "placement_id": 14,
                "hashed_email": {"enabled": true, "path": ".liveramp"}
            }
        }))
        .expect("should configure status-dependent provider"),
    ];
    configured.ec.partners = serde_json::from_value(serde_json::json!([
        {
            "name": "Example envelope",
            "source_domain": "liveramp.example.com",
            "bidstream_enabled": true
        }
    ]))
    .expect("should configure envelope source");
    client.respond_to(
        Method::GET,
        "https://status.example.com/status",
        ScriptedReply::status(StatusCode::OK)
            .body(serde_json::json!({"liveramp":"fictional-hash"}).to_string())
            .after(std::time::Duration::from_secs(1)),
    );
    let store = RecordingStore::new(false);
    let router = TrustedServerApp::routes_with_settings_services_and_ec_store(
        configured,
        services,
        store.clone(),
    )
    .expect("should build router");
    let mut request = request_builder()
        .method(Method::GET)
        .uri("https://publisher.example.com/article")
        .header("sec-fetch-dest", "document")
        .header("sec-fetch-mode", "navigate")
        .header(header::USER_AGENT, CHROME_USER_AGENT)
        .header(header::COOKIE, "us_privacy=1YNN")
        .body(Body::empty())
        .expect("should build navigation");
    request.extensions_mut().insert(RuntimeRequestOrigin::new(
        InboundOrigin::parse("https", "publisher.example.com", OriginSource::RuntimeUri)
            .expect("should validate origin"),
    ));
    let timer = clock.monotonic_clock();
    let started = timer.now();
    let response = clock
        .drive(router.oneshot(request))
        .expect("should dispatch redirect");
    assert_eq!(
        response.status(),
        StatusCode::FOUND,
        "should preserve redirect"
    );
    assert_eq!(
        client.requests().len(),
        2,
        "should start origin and status request before cancelling unfinished dispatch"
    );
    assert!(
        timer.now().duration_since(started) < std::time::Duration::from_millis(100),
        "should cancel redirect lookups without waiting for their deadline"
    );
    assert!(
        !response.headers().contains_key(header::SET_COOKIE),
        "should issue no identity cookies on redirect"
    );
    assert!(
        store.events().is_empty(),
        "should write no identity record on redirect"
    );
}

#[tokio::test]
async fn operator_cookie_provenance_survives_the_routed_finalize_pass() {
    for (cookie, retained) in [
        ("ts-ec=operator; Path=/", false),
        ("ordinary=operator; Path=/", true),
    ] {
        let clock = TestClock::new();
        let origin = ScriptedHttpClient::new(&clock);
        origin.respond_to(
            Method::GET,
            ORIGIN,
            ScriptedReply::status(StatusCode::OK)
                .header("content-type", "image/png")
                .header("cache-control", "public, max-age=600")
                .header("cdn-cache-control", "public, max-age=600")
                .body("example-image"),
        );
        let services = RuntimeServices::builder()
            .config_store(Arc::new(UnusedStores))
            .secret_store(Arc::new(UnusedStores))
            .kv_store(Arc::new(UnavailableKvStore))
            .outbound_client(origin.http_client())
            .clock(clock.monotonic_clock())
            .geo(Arc::new(FixtureGeo(Geo::Missing)))
            .client_info(ClientInfo::default())
            .build();
        let mut configured = settings();
        configured
            .response_headers
            .insert("Set-Cookie".to_owned(), cookie.to_owned());
        configured.response_headers.insert(
            "x-ts-version".to_owned(),
            "example-operator-version".to_owned(),
        );
        let router = TrustedServerApp::routes_with_settings_and_services(configured, services)
            .expect("should build the actual Axum router");
        let mut request = request_builder()
            .method(Method::GET)
            .uri("https://publisher.example.com/article")
            .header("sec-fetch-dest", "image")
            .header("sec-fetch-mode", "no-cors")
            .header(header::ACCEPT, "image/*")
            .header(header::USER_AGENT, CHROME_USER_AGENT)
            .body(Body::empty())
            .expect("should request a non-document response");
        request.extensions_mut().insert(RuntimeRequestOrigin::new(
            InboundOrigin::parse("https", "publisher.example.com", OriginSource::RuntimeUri)
                .expect("should establish the trusted public origin"),
        ));

        let response = router
            .oneshot(request)
            .await
            .expect("should run identity and adapter response finalization");

        assert_eq!(
            response.status(),
            StatusCode::OK,
            "should serve the actual origin response"
        );
        assert_eq!(
            origin.requests().len(),
            1,
            "should reach the actual configured origin once"
        );
        let cookies = response.headers().get_all(header::SET_COOKIE);
        assert!(
            !cookies
                .iter()
                .any(|value| value.as_bytes().starts_with(b"ts-ec=operator")),
            "should not reintroduce the operator's managed cookie after core filtering"
        );
        assert_eq!(
            cookies
                .iter()
                .any(|value| value.as_bytes().starts_with(b"ordinary=operator")),
            retained,
            "should preserve an ordinary operator cookie through the same route"
        );
        assert_eq!(
            response.headers()["x-ts-version"],
            "example-operator-version",
            "should apply ordinary operator overrides after adapter version headers"
        );
        assert!(
            response.headers()[header::CACHE_CONTROL]
                .to_str()
                .expect("should decode cache privacy")
                .contains("private"),
            "should preserve the cookie privacy downgrade"
        );
        assert!(
            !response.headers().contains_key("cdn-cache-control"),
            "should not restore edge caching after cookie privacy is established"
        );
    }
}

#[tokio::test]
async fn ec_route_claims_every_unsupported_standard_method_locally() {
    let clock = TestClock::new();
    let origin = ScriptedHttpClient::new(&clock);
    let configured = settings();
    let origin_uri = format!("{}/_ts/api/v1/ec", configured.publisher.origin_url);
    let router = TrustedServerApp::routes_with_settings_and_outbound_client(
        configured,
        origin.http_client(),
    )
    .expect("should build the actual Axum router");
    for method in [
        Method::HEAD,
        Method::OPTIONS,
        Method::PUT,
        Method::PATCH,
        Method::DELETE,
        Method::TRACE,
        Method::CONNECT,
    ] {
        origin.respond_to(
            method.clone(),
            &origin_uri,
            ScriptedReply::status(StatusCode::OK)
                .header("content-type", "application/octet-stream")
                .body("forgiving-publisher"),
        );
        let request = request_builder()
            .method(method.clone())
            .uri("https://publisher.example.com/_ts/api/v1/ec")
            .body(Body::empty())
            .expect("should build an unsupported EC method request");
        let response = router
            .oneshot(request)
            .await
            .expect("should dispatch through the actual router");
        assert_eq!(
            response.status(),
            StatusCode::METHOD_NOT_ALLOWED,
            "should reject {method} through the local EC contract; publisher requests={}",
            origin.requests().len()
        );
        assert_eq!(
            response.headers()[header::ALLOW],
            "GET, POST",
            "should preserve the EC method contract for {method}"
        );
    }
    origin.assert_no_requests();
}
