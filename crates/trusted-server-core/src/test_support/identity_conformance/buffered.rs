//! Request, platform and response fixtures for native buffered routers.

use std::net::IpAddr;
use std::sync::Arc;

use edgezero_core::body::Body;
use edgezero_core::http::{Method, Request, Response, StatusCode, header, request_builder};
use error_stack::Report;
use serde_json::json;

use crate::platform::{
    ClientInfo, GeoInfo, PlatformConfigStore, PlatformError, PlatformGeo, PlatformSecretStore,
    RuntimeServices, StoreId, StoreName, UnavailableKvStore,
};
use crate::settings::Settings;
use crate::test_support::scripted_client::{ScriptedHttpClient, ScriptedReply, TestClock};

use super::{
    ApiObservation, ApiRequest, BIDDER_ENDPOINT, Consent, Geo, ID5_LOOKUP, Navigation, Observation,
    RecordingStore, configure_api_request, configure_http_fixture, tcf_consent_cookie,
};

/// Publisher navigation response body.
pub const DOCUMENT: &str = "<html><head></head><body>Example article</body></html>";
/// Public fixture origin.
pub const PUBLISHER: &str = "https://publisher.example.com";
/// Upstream fixture origin.
pub const ORIGIN: &str = "https://origin.example.com";
/// UID returned by the scripted ID5 service.
pub const ID5_UID: &str = "example-id5-uid";

struct UnusedStores;

#[async_trait::async_trait(?Send)]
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

#[async_trait::async_trait(?Send)]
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

/// Common publisher and admin configuration.
///
/// # Panics
/// Panics if the fixture no longer validates.
#[must_use]
pub fn settings() -> Settings {
    let mut settings = Settings::from_toml(
        r#"
        [[handlers]]
        path = "^/_ts/admin"
        username = "admin"
        password = "admin-pass"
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

/// Scripted services with the selected geographic outcome.
///
/// # Panics
/// Panics if the fixture address is invalid.
#[must_use]
pub fn runtime_services(
    clock: &TestClock,
    client: &ScriptedHttpClient,
    geo: Geo,
) -> RuntimeServices {
    RuntimeServices::builder()
        .config_store(Arc::new(UnusedStores))
        .secret_store(Arc::new(UnusedStores))
        .kv_store(Arc::new(UnavailableKvStore))
        .outbound_client(client.http_client())
        .clock(clock.monotonic_clock())
        .geo(Arc::new(FixtureGeo(geo)))
        .client_info(ClientInfo {
            client_ip: Some("192.0.2.7".parse().expect("should parse fixture IP")),
            ..ClientInfo::default()
        })
        .build()
}

fn request(navigation: &Navigation, api: Option<&ApiRequest>) -> Request {
    let builder = request_builder().header(header::USER_AGENT, navigation.user_agent);
    if let Some(api) = api {
        let mut builder = builder
            .method(api.method.clone())
            .uri(format!("{PUBLISHER}{}", api.path));
        for (name, value) in &api.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        return builder
            .body(Body::from(api.body.clone()))
            .expect("should build API conformance request");
    }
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
    builder
        .method(Method::GET)
        .uri(format!("{PUBLISHER}/article"))
        .header("sec-fetch-dest", navigation.destination)
        .header(
            "sec-fetch-mode",
            if document { "navigate" } else { "no-cors" },
        )
        .header(header::ACCEPT, if document { "text/html" } else { "*/*" })
        .header(header::COOKIE, cookies.join("; "))
        .body(Body::empty())
        .expect("should build conformance navigation")
}

/// Successful ID5 lookup for the fixture UID.
#[must_use]
pub fn id5_reply() -> ScriptedReply {
    ScriptedReply::status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(json!({"universal_uid": ID5_UID, "signature": "", "cache_control": {"max_age_sec": 3600}}).to_string())
}

/// Read each Set-Cookie field independently.
///
/// # Panics
/// Panics on non-text cookie values.
pub fn set_cookies(response: &Response) -> impl Iterator<Item = &str> {
    response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|value| value.to_str().expect("should decode response cookie"))
}

/// Run a navigation or API exchange through the adapter's own ingress and router.
///
/// # Panics
/// Panics on invalid fixture requests or incomplete response bodies.
pub fn execute(
    records: &RecordingStore,
    navigation: &Navigation,
    api: Option<&ApiRequest>,
    dispatch: impl FnOnce(
        &TestClock,
        Settings,
        RuntimeServices,
        Option<&RecordingStore>,
        Request,
        Option<&str>,
    ) -> Response,
) -> ApiObservation {
    let clock = TestClock::new();
    let client = ScriptedHttpClient::new(&clock);
    let request = request(navigation, api);
    let mime = api.map_or("text/html", |api| api.origin_content_type);
    let mut reply = ScriptedReply::status(api.map_or(StatusCode::OK, |api| api.origin_status))
        .header("cache-control", "public, max-age=600, s-maxage=600")
        .header("surrogate-control", "max-age=600")
        .header("cdn-cache-control", "public, max-age=600")
        .header("cloudflare-cdn-cache-control", "public, max-age=600")
        .body(DOCUMENT);
    if !mime.is_empty() {
        reply = reply.header("content-type", mime);
    }
    let path = request
        .uri()
        .path_and_query()
        .expect("should have a fixture path");
    client.respond_to(request.method().clone(), &format!("{ORIGIN}{path}"), reply);
    let mut configured = settings();
    if let Some(api) = api {
        configure_api_request(&mut configured, api);
        if api.identity_provider {
            client.respond_to(Method::POST, ID5_LOOKUP, id5_reply());
        }
        if api.bidder {
            client.respond_to(
                Method::POST,
                BIDDER_ENDPOINT,
                ScriptedReply::status(StatusCode::NO_CONTENT),
            );
        }
    }
    let services = runtime_services(&clock, &client, navigation.geo);
    let store = api.is_none_or(|api| api.store_enabled).then_some(records);
    let response = dispatch(&clock, configured, services, store, request, navigation.ja4);
    records.response_released();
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
    let status = response.status();
    let cookies = set_cookies(&response).map(str::to_owned).collect();
    let body = clock
        .drive(response.into_body().into_bytes_bounded(1024 * 1024))
        .expect("should consume the complete response")
        .to_vec();
    ApiObservation {
        response: Observation {
            status,
            cookies,
            body,
        },
        outbound: client.requests(),
        cache_control,
        edge_cache_headers_present,
    }
}
