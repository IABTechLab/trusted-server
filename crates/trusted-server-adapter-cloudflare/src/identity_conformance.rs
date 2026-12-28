//! Shared identity contracts through Cloudflare's real router on the native host.

use std::cell::RefCell;
use std::sync::Arc;
use std::task::{Context, Waker};
use std::time::Duration;

use edgezero_core::after_response::{AfterResponseHandle, AfterResponseScheduler};
use edgezero_core::body::Body;
use edgezero_core::error::EdgeError;
use edgezero_core::http::{Method, Request, Response, StatusCode, header, request_builder};
use edgezero_core::ingress::{
    CapturedTarget, HeaderFidelity, InboundOrigin, OriginSource, RequestIngress, TargetUnavailable,
};
use edgezero_core::ja4::Ja4Source;
use edgezero_core::key_value_store::{KvHandle, NoopKvStore};
use edgezero_core::record_store::RecordLayout;
use edgezero_core::store_registry::KvRegistry;
use futures::executor::block_on;
use futures::future::LocalBoxFuture;
use serde_json::json;
use trusted_server_core::ec::kv::KvIdentityGraph;
use trusted_server_core::ec::kv_types::KvEntry;
use trusted_server_core::ec::normalize_ec_id_for_kv;
use trusted_server_core::ec::record_backend::EcRecordLayout;
use trusted_server_core::platform::RuntimeServices;
use trusted_server_core::publisher::{PAGE_BIDS_LEGACY_PATH, PAGE_BIDS_PATH};
use trusted_server_core::settings::Settings;
use trusted_server_core::test_support::identity_conformance::{
    Adapter, ApiObservation, ApiRequest, BIDDER_ENDPOINT, Geo, ID5_LOOKUP, Navigation, Observation,
    RecordingStore, Scenario, configure_api_request, id5_partner_fixture, id5_provider_fixture,
    tcf_consent_cookie, verify_api_identity_expiries, verify_ec_get_optout_expiries,
    verify_failed_ec_creation, verify_http_contract, verify_identity_gates,
    verify_known_non_browser_navigation,
};
use trusted_server_core::test_support::ja4::{
    CHROME_USER_AGENT, PYTHON_JA4, captured_ja4, insert_ja4,
};
use trusted_server_core::test_support::nextjs_auction;
use trusted_server_core::test_support::scripted_client::{
    ScriptedHttpClient, ScriptedReply, TestClock,
};

use crate::app::TrustedServerApp;

use trusted_server_core::test_support::identity_conformance::buffered::{
    DOCUMENT, ID5_UID, ORIGIN, PUBLISHER, execute, id5_reply, runtime_services, set_cookies,
    settings,
};

const IDENTITY_BUDGET: Duration = Duration::from_millis(200);

fn dispatch(
    clock: &TestClock,
    mut settings: Settings,
    services: RuntimeServices,
    store: Option<&RecordingStore>,
    mut req: Request,
    ja4: Option<&str>,
) -> Response {
    // Rebuild on every fetch. Only the backing rows survive across requests.
    if let Some(store) = store {
        settings.ec.storage = Some(
            serde_json::from_value(json!({
                "provider": "records", "store": "trusted_server_kv"
            }))
            .expect("should configure fixture storage"),
        );
        // Choosing the default rather than the configured ID must not work.
        let handle = store
            .record_handle(RecordLayout::new(EcRecordLayout).expect("should validate EC layout"));
        let registry = KvRegistry::from_parts(
            [
                ("trusted_server_kv".to_owned(), handle),
                ("other".to_owned(), KvHandle::new(Arc::new(NoopKvStore))),
            ]
            .into(),
            "other".to_owned(),
        )
        .expect("should register the fixture stores");
        req.extensions_mut().insert(registry);
    }
    let router = TrustedServerApp::routes_with_settings_and_services(settings, services)
        .expect("should build the Cloudflare conformance router");
    // Native oneshot skips the Worker's ingress: supply the captured metadata.
    req.extensions_mut().insert(RequestIngress::new(
        CapturedTarget::Unavailable(TargetUnavailable::NotExposed),
        Some(
            InboundOrigin::parse("https", "publisher.example.com", OriginSource::RuntimeUri)
                .expect("should validate the fixture origin"),
        ),
        HeaderFidelity::default(),
    ));
    if let Some(ja4) = ja4 {
        insert_ja4(
            req.extensions_mut(),
            captured_ja4(ja4, Ja4Source::RuntimeTls),
        );
    }
    clock
        .drive(router.oneshot(req))
        .expect("should dispatch through the Cloudflare router")
}

fn document_reply(status: StatusCode) -> ScriptedReply {
    ScriptedReply::status(status)
        .header("content-type", "text/html")
        .body(DOCUMENT)
}

struct CloudflareAdapter(RecordingStore);

impl Adapter for CloudflareAdapter {
    fn navigate(&mut self, navigation: &Navigation) -> Observation {
        execute(&self.0, navigation, None, dispatch).response
    }

    fn exchange(&mut self, api: &ApiRequest) -> ApiObservation {
        execute(
            &self.0,
            &Navigation {
                geo: api.geo,
                ja4: api.known_non_browser.then_some(PYTHON_JA4),
                ..Navigation::default()
            },
            Some(api),
            dispatch,
        )
    }
}

#[test]
fn navigation_conformance() {
    for scenario in Scenario::NAVIGATION_SCENARIOS {
        let store = RecordingStore::new(scenario == Scenario::WriteFailure);
        log::info!("Running Cloudflare identity scenario {scenario:?}");
        scenario.verify(&mut CloudflareAdapter(store.clone()), &store);
    }
    let store = RecordingStore::new(false);
    verify_known_non_browser_navigation(&mut CloudflareAdapter(store.clone()), &store);
}

#[test]
fn http_identity_contract() {
    let store = RecordingStore::new(false);
    verify_http_contract(&mut CloudflareAdapter(store.clone()), &store);
    let store = RecordingStore::new(true);
    verify_failed_ec_creation(&mut CloudflareAdapter(store.clone()), &store);
}

#[test]
fn identity_gates_and_expiries() {
    let store = RecordingStore::new(false);
    let mut adapter = CloudflareAdapter(store.clone());
    verify_identity_gates(&mut adapter, &store);
    verify_api_identity_expiries(&mut adapter);
    verify_ec_get_optout_expiries(&mut adapter);
}

struct Fixture {
    clock: TestClock,
    client: ScriptedHttpClient,
    store: RecordingStore,
    settings: Settings,
    geo: Geo,
}

impl Fixture {
    fn new(settings: Settings, geo: Geo) -> Self {
        let clock = TestClock::new();
        let client = ScriptedHttpClient::new(&clock);
        Self {
            clock,
            client,
            store: RecordingStore::new(false),
            settings,
            geo,
        }
    }

    fn send(&self, request: Request) -> Response {
        let services = runtime_services(&self.clock, &self.client, self.geo);
        dispatch(
            &self.clock,
            self.settings.clone(),
            services,
            Some(&self.store),
            request,
            None,
        )
    }

    fn record(&self, id: &str) -> KvEntry {
        block_on(KvIdentityGraph::new(self.store.clone()).get(&normalize_ec_id_for_kv(id)))
            .expect("should read the identity row")
            .expect("should retain the identity row")
            .0
    }

    fn grant_ec(&self) -> String {
        let grant = self.send(ec_post(true, ""));
        assert_eq!(
            grant.status(),
            StatusCode::OK,
            "should accept the EC POST grant"
        );
        cookie_value(&grant, "ts-ec").expect("should mint the consented EC")
    }
}

fn with_id5(collect: &str) -> Settings {
    let mut configured = settings();
    configured.ec.identity_budget_ms = u64::try_from(IDENTITY_BUDGET.as_millis())
        .expect("should fit the provider budget in milliseconds");
    let mut provider = id5_provider_fixture();
    provider["collect"] = json!(collect);
    configured
        .ec
        .identity_providers
        .push(serde_json::from_value(provider).expect("should configure ID5"));
    configured
        .ec
        .partners
        .push(serde_json::from_value(id5_partner_fixture(true)).expect("should mirror ID5"));
    configured
}

fn document_request(path: &str, cookies: &str) -> Request {
    request_builder()
        .uri(format!("{PUBLISHER}{path}"))
        .header(header::USER_AGENT, CHROME_USER_AGENT)
        .header("sec-fetch-dest", "document")
        .header("sec-fetch-mode", "navigate")
        .header(header::ACCEPT, "text/html")
        .header(header::COOKIE, cookies)
        .body(Body::empty())
        .expect("should build document navigation")
}

fn snapshot_post(path: &str, snapshot: &serde_json::Value, cookies: &str) -> Request {
    request_builder()
        .method(Method::POST)
        .uri(format!("{PUBLISHER}{path}"))
        .header(header::ORIGIN, PUBLISHER)
        .header(header::USER_AGENT, CHROME_USER_AGENT)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::COOKIE, cookies)
        .body(Body::from(snapshot.to_string()))
        .expect("should build snapshot POST")
}

fn ec_post(granted: bool, cookies: &str) -> Request {
    let consent = tcf_consent_cookie(granted);
    let tc = consent
        .strip_prefix("euconsent-v2=")
        .expect("should carry TCF");
    snapshot_post(
        "/_ts/api/v1/ec",
        &json!({"tcString": tc, "applicableSections": []}),
        cookies,
    )
}

fn cookie_value(response: &Response, name: &str) -> Option<String> {
    set_cookies(response).find_map(|cookie| {
        let (cookie_name, rest) = cookie.split_once('=')?;
        let (value, _) = rest.split_once(';')?;
        (cookie_name == name && !value.is_empty()).then(|| value.to_owned())
    })
}

fn assert_ec_expired(response: &Response) {
    assert_eq!(
        set_cookies(response)
            .filter(|cookie| cookie.starts_with("ts-ec="))
            .count(),
        1,
        "should finalize with exactly one EC expiry",
    );
    assert!(
        set_cookies(response)
            .any(|cookie| cookie.starts_with("ts-ec=;") && cookie.contains("Max-Age=0")),
        "should expire the browser EC even when returning an error"
    );
}

#[test]
fn navigation_provider_only_writes_and_mirrors_eligible_results_within_budget() {
    for (status, delay, provider_saved) in [
        (StatusCode::OK, IDENTITY_BUDGET / 4, true),
        (StatusCode::OK, IDENTITY_BUDGET * 5, false),
        (StatusCode::FOUND, IDENTITY_BUDGET * 5, false),
    ] {
        let fixture = Fixture::new(with_id5("page"), Geo::UsCalifornia);
        fixture.client.respond_to(
            Method::GET,
            &format!("{ORIGIN}/article"),
            document_reply(status).after(IDENTITY_BUDGET / 4),
        );
        fixture
            .client
            .respond_to(Method::POST, ID5_LOOKUP, id5_reply().after(delay));
        let clock = fixture.clock.monotonic_clock();
        let start = clock.now();

        let response = fixture.send(document_request("/article", "us_privacy=1YNN"));
        let held = clock.now().duration_since(start);

        assert_eq!(
            response.status(),
            status,
            "should preserve publisher status"
        );
        assert_eq!(
            fixture
                .client
                .requests()
                .iter()
                .filter(|req| req.uri == ID5_LOOKUP)
                .count(),
            1,
            "should exercise the real ID5 provider"
        );
        if status.is_redirection() {
            assert!(
                held < IDENTITY_BUDGET,
                "should cancel the lookup on redirect: {held:?}"
            );
            assert!(
                set_cookies(&response).next().is_none(),
                "should set no redirect identity cookies"
            );
            assert!(
                fixture.store.events().is_empty(),
                "should persist no redirect identity"
            );
            continue;
        }
        let id = cookie_value(&response, "ts-ec").expect("should mint an EC for the document");
        assert_eq!(
            fixture
                .record(&id)
                .ids
                .get("id5.example.com")
                .map(|id| id.uid.as_str()),
            provider_saved.then_some(ID5_UID),
            "should only persist a provider result collected before deadline"
        );
        assert_eq!(
            cookie_value(&response, "__Host-ts-eids-mirror").is_some(),
            provider_saved,
            "should mirror only the persisted UID"
        );
        if provider_saved {
            assert!(
                held < IDENTITY_BUDGET / 2,
                "should overlap origin and provider: {held:?}"
            );
        } else {
            assert!(
                held <= IDENTITY_BUDGET,
                "should release at the provider deadline: {held:?}"
            );
        }
    }
}

thread_local! {
    // Non-Send tasks stay on the simulated request executor, as in the Worker.
    static HELD_TASKS: RefCell<Vec<LocalBoxFuture<'static, ()>>> = const { RefCell::new(Vec::new()) };
}

struct HoldingScheduler;

impl AfterResponseScheduler for HoldingScheduler {
    fn schedule(&self, _: Duration, task: LocalBoxFuture<'static, ()>) -> Result<(), EdgeError> {
        HELD_TASKS.with_borrow_mut(|tasks| tasks.push(task));
        Ok(())
    }
}

#[test]
fn mounted_ec_registers_one_task_and_an_in_flight_lookup_cannot_undo_withdrawal() {
    for withdraw in [false, true] {
        let fixture = Fixture::new(with_id5("after_response"), Geo::Gdpr);
        let (reply, release) = id5_reply().held();
        fixture.client.respond_to(Method::POST, ID5_LOOKUP, reply);
        let id = fixture.grant_ec();
        let cookies = format!("ts-ec={id}");
        let mut returning = ec_post(true, &cookies);
        returning
            .extensions_mut()
            .insert(AfterResponseHandle::new(HoldingScheduler));

        let response = fixture.send(returning);
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "should accept the returning EC POST"
        );
        fixture.client.assert_no_requests();
        let mut tasks = HELD_TASKS.with_borrow_mut(std::mem::take);
        assert_eq!(
            tasks.len(),
            1,
            "should register exactly one returning EC task"
        );
        let mut lookup = tasks.pop().expect("should hold the provider task");
        assert!(
            lookup
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending(),
            "should wait for the held ID5 reply"
        );
        assert_eq!(
            fixture.client.requests().len(),
            1,
            "should start one provider lookup after response"
        );
        assert!(
            !fixture.record(&id).ids.contains_key("id5.example.com"),
            "should not write back the held reply"
        );

        if withdraw {
            let withdrawal = fixture.send(ec_post(false, &cookies));
            assert_eq!(
                withdrawal.status(),
                StatusCode::OK,
                "should persist withdrawal while the response is held"
            );
            assert_ec_expired(&withdrawal);
            assert!(
                !fixture.record(&id).consent.ok,
                "should tombstone before releasing the provider"
            );
        }
        release.release();
        fixture.clock.drive(lookup);
        let row = fixture.record(&id);
        assert_eq!(
            row.consent.ok, !withdraw,
            "should not restore the withdrawn row"
        );
        assert_eq!(
            row.ids.get("id5.example.com").map(|id| id.uid.as_str()),
            (!withdraw).then_some(ID5_UID),
            "should commit the same lookup only without intervening withdrawal"
        );
    }
}

#[test]
fn consent_snapshot_expiry_does_not_acknowledge_a_failed_withdrawal() {
    const GRANT: &str = "DBABLA~BVQqAAAAAgA.QA";
    const OPT_OUT: &str = "DBABRg~BVVVVVVVVWA.AA";
    let fixture = Fixture::new(settings(), Geo::UsCalifornia);
    let consent_cookies = format!("__gpp={GRANT}; __gpp_sid=7");
    fixture.client.respond_to(
        Method::GET,
        &format!("{ORIGIN}/article"),
        document_reply(StatusCode::OK),
    );
    let page = fixture.send(document_request("/article", &consent_cookies));
    let id = cookie_value(&page, "ts-ec").expect("should mint an EC with the grant");
    let cookies = format!("ts-ec={id}; {consent_cookies}");

    for (reject, status) in [
        (true, StatusCode::SERVICE_UNAVAILABLE),
        (false, StatusCode::NO_CONTENT),
    ] {
        fixture.store.reject_writes(reject);
        // The posted withdrawal wins even though the browser carries the granting GPP cookie.
        let response = fixture.send(snapshot_post(
            "/_ts/consent",
            &json!({"gppString": OPT_OUT, "applicableSections": [9]}),
            &cookies,
        ));
        assert_eq!(
            response.status(),
            status,
            "should acknowledge only a persisted snapshot"
        );
        assert_ec_expired(&response);
        assert_eq!(
            fixture.record(&id).consent.ok,
            reject,
            "should only tombstone on confirmed withdrawal"
        );
    }
    let response = fixture.send(snapshot_post(
        "/_ts/consent",
        &json!({"gppString": GRANT, "applicableSections": [7]}),
        &cookies,
    ));
    assert_eq!(
        response.status(),
        StatusCode::NO_CONTENT,
        "should accept a later grant snapshot"
    );
    assert!(
        cookie_value(&response, "ts-ec").is_none(),
        "should not remint on a snapshot grant"
    );
    assert!(
        !fixture.record(&id).consent.ok,
        "should not restore the old identity on the snapshot route"
    );
    assert_eq!(
        fixture.client.requests().len(),
        1,
        "should forward only the original document, never snapshots"
    );
}

#[test]
fn origin_error_still_tombstones_and_expires_withdrawn_identity() {
    let fixture = Fixture::new(settings(), Geo::Gdpr);
    let id = fixture.grant_ec();
    fixture.client.respond_to(
        Method::GET,
        &format!("{ORIGIN}/article"),
        ScriptedReply::error(EdgeError::bad_gateway("example origin failure")),
    );

    let response = fixture.send(document_request(
        "/article",
        &format!("{}; ts-ec={id}", tcf_consent_cookie(false)),
    ));

    assert_eq!(
        response.status(),
        StatusCode::BAD_GATEWAY,
        "should preserve the handled origin error"
    );
    assert_ec_expired(&response);
    assert!(
        !fixture.record(&id).consent.ok,
        "should persist withdrawal even on the error path"
    );
}

#[test]
fn publisher_and_page_bids_auctions_read_identity_from_the_same_graph() {
    let mut configured = settings();
    configured.creative_opportunities = nextjs_auction::settings().creative_opportunities;
    let mut auction = ApiRequest::new(Method::POST, "/auction");
    auction.bidder = true;
    configure_api_request(&mut configured, &auction);
    let fixture = Fixture::new(configured, Geo::Gdpr);
    let id = fixture.grant_ec();
    let sharedid = fixture.record(&id).ids["pubcid.org"].uid.clone();
    // Omit the SharedID cookie. Only the existing record can supply the UID.
    let cookies = format!("{}; ts-ec={id}", tcf_consent_cookie(true));
    fixture.client.respond_to(
        Method::GET,
        &format!("{ORIGIN}/article"),
        document_reply(StatusCode::OK),
    );
    for path in ["/article", PAGE_BIDS_PATH, PAGE_BIDS_LEGACY_PATH] {
        fixture.client.respond_to(
            Method::POST,
            BIDDER_ENDPOINT,
            ScriptedReply::status(StatusCode::NO_CONTENT),
        );
        let request = if path == "/article" {
            document_request(path, &cookies)
        } else {
            request_builder()
                .uri(format!("{PUBLISHER}{path}?path=/article"))
                .header(header::USER_AGENT, CHROME_USER_AGENT)
                .header(header::COOKIE, &cookies)
                .header("sec-fetch-site", "same-origin")
                .header("x-tsjs-page-bids", "1")
                .body(Body::empty())
                .expect("should build same-origin page-bids request")
        };
        let sent_before = fixture.client.requests().len();
        let response = fixture.send(request);
        assert_eq!(response.status(), StatusCode::OK, "should serve {path}");
        let requests = fixture.client.requests();
        let requests = &requests[sent_before..];
        assert_eq!(
            requests.len(),
            if path == "/article" { 2 } else { 1 },
            "should send one bid request and only fetch origin for the document: {path}"
        );
        let bid = requests
            .iter()
            .find(|req| req.uri == BIDDER_ENDPOINT)
            .expect("should reach the bidder");
        let body: serde_json::Value =
            serde_json::from_slice(&bid.body).expect("should send OpenRTB JSON");
        let eids = body["user"]["eids"]
            .as_array()
            .expect("should send stored EIDs to the bidder");
        assert!(
            eids.iter()
                .any(|eid| eid["source"] == "pubcid.org" && eid["uids"][0]["id"] == sharedid),
            "should send the stored SharedID for {path}"
        );
    }
}

#[test]
fn admin_lookup_and_unknown_reserved_navigation_never_mutate_or_reach_origin() {
    let fixture = Fixture::new(settings(), Geo::Gdpr);
    let id = fixture.grant_ec();
    let writes = fixture.store.events();
    for (auth, status) in [(false, StatusCode::UNAUTHORIZED), (true, StatusCode::OK)] {
        let mut builder = request_builder().uri(format!("{PUBLISHER}/_ts/admin/ec/{id}"));
        if auth {
            builder = builder.header(header::AUTHORIZATION, "Basic YWRtaW46YWRtaW4tcGFzcw==");
        }
        let response = fixture.send(
            builder
                .body(Body::empty())
                .expect("should build admin request"),
        );
        assert_eq!(
            response.status(),
            status,
            "should require auth to read the live row"
        );
        assert!(
            set_cookies(&response).next().is_none(),
            "should not set identity on admin reads"
        );
        if auth {
            let body = response
                .into_body()
                .into_bytes()
                .expect("should collect admin body");
            let json: serde_json::Value =
                serde_json::from_slice(&body).expect("should decode admin JSON");
            assert_eq!(
                json["ec_id"],
                normalize_ec_id_for_kv(&id),
                "should return the row persisted by the EC route"
            );
            assert_eq!(json["tombstone"], false, "should report the row as live");
        }
    }
    let response = fixture.send(document_request(
        "/_ts/api/v1/unknown",
        &tcf_consent_cookie(true),
    ));
    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "should keep the unknown route local"
    );
    assert!(
        set_cookies(&response).next().is_none(),
        "should not mint on an unknown reserved route"
    );
    assert_eq!(
        fixture.store.events(),
        writes,
        "should neither create nor update an identity from these routes"
    );
    fixture.client.assert_no_requests();
}
