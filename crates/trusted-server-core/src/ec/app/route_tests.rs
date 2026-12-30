//! EC route provider eligibility through the complete shared application.

use std::net::IpAddr;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use base64::Engine as _;
use cookie::Cookie;
use edgezero_core::body::Body;
use edgezero_core::http::{HeaderValue, Method, StatusCode, header, request_builder};
use edgezero_core::ingress::{
    CapturedTarget, HeaderFidelity, InboundOrigin, OriginSource, RequestIngress, TargetUnavailable,
};
use edgezero_core::ja4::Ja4Source;
use error_stack::Report;
use serde_json::json;

use super::{EC_PATH, IdentityApp, IdentityPlatform, IdentityProviders};
use crate::ec::coordinator::{ProviderCoordinator, RegisteredProvider};
use crate::ec::eid_types::{ProviderId, SourceDomain};
use crate::ec::kv_backend::EcKvStore;
use crate::ec::kv_backend::test_support::{FailingEcKv, InMemoryEcKv};
use crate::ec::kv_types::{FAILURE_RETRY_SECONDS, KvEntry};
use crate::ec::provider::{
    EidLevelFields, EidShape, IdentityProvider, LookupInput, LookupOutcome, ProviderCapabilities,
    ProviderError, ProviderRequest, ProviderResponse, SourceCapability, SourceInput,
};
use crate::ec::rate_limiter::NoRateLimit;
use crate::ec::registry::PartnerRegistry;
use crate::http_util::RuntimeRequestOrigin;
use crate::platform::test_support::{NoopConfigStore, NoopSecretStore, noop_services};
use crate::platform::{ClientInfo, GeoInfo, PlatformError, PlatformGeo, RuntimeServices};
use crate::settings::FrontedConsentOrigin;
use crate::test_support::ja4::{
    CHROME_USER_AGENT, CHROMIUM_JA4, PYTHON_JA4, captured_ja4, insert_ja4,
};
use crate::test_support::tests::create_test_settings;

const EXISTING_EC: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.ABC123";

struct CountingProvider {
    capabilities: ProviderCapabilities,
    calls: Arc<AtomicUsize>,
    sends_ec_id: bool,
}

impl IdentityProvider for CountingProvider {
    fn capabilities(&self) -> &ProviderCapabilities {
        &self.capabilities
    }

    fn build_request(
        &self,
        _lookup: &LookupInput<'_>,
    ) -> Result<ProviderRequest, Report<ProviderError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        // Count the attempted provider lookup without starting network traffic.
        Err(Report::new(ProviderError::Request))
    }

    fn parse_response<'body>(
        &self,
        _response: ProviderResponse<'body>,
    ) -> Result<LookupOutcome<'body>, Report<ProviderError>> {
        Ok(LookupOutcome::NoMatch)
    }

    // Without the EC ID the provider is eligible on the request that mints
    // the EC, so a fresh grant is a positive control for the refused requests.
    fn sends_ec_id(&self) -> bool {
        self.sends_ec_id
    }
}

struct KnownGeo;

impl PlatformGeo for KnownGeo {
    fn lookup(&self, _ip: Option<IpAddr>) -> Result<Option<GeoInfo>, Report<PlatformError>> {
        Ok(Some(GeoInfo::country_region("AU", None)))
    }
}

/// A complete identity app with one counting page provider and its record store.
fn counting_app(
    calls: &Arc<AtomicUsize>,
    sends_ec_id: bool,
) -> (Arc<IdentityApp>, Arc<InMemoryEcKv>) {
    let store = Arc::new(InMemoryEcKv::new("route-provider-gate"));
    (
        counting_app_with_store(calls, sends_ec_id, store.clone()),
        store,
    )
}

/// [`counting_app`] over `store`, with the provider's partner mirrored.
fn counting_app_with_store(
    calls: &Arc<AtomicUsize>,
    sends_ec_id: bool,
    store: Arc<dyn EcKvStore + Send + Sync>,
) -> Arc<IdentityApp> {
    let mut settings = create_test_settings();
    settings.publisher.domain = "publisher.example.com".to_owned();
    settings.ec.partners = serde_json::from_value(json!([{
        "name": "Example provider", "source_domain": "ids.example.com", "bidstream_enabled": true,
        "mirror_enabled": true
    }]))
    .expect("should configure fictional partner");
    let partners =
        Arc::new(PartnerRegistry::from_ec(&settings.ec).expect("should build partner registry"));
    let config = serde_json::from_value(json!({
        "id": "example-provider", "kind": "counter", "sources": ["ids.example.com"],
        "endpoint": "https://ids.example.com/lookup", "allowed_domains": ["ids.example.com"]
    }))
    .expect("should configure counting provider");
    let provider: Box<dyn IdentityProvider> = Box::new(CountingProvider {
        capabilities: ProviderCapabilities {
            sources: Box::new([SourceCapability {
                source: SourceDomain::try_from("ids.example.com")
                    .expect("should parse provider source"),
                input: SourceInput::Anonymous,
            }]),
            shape: EidShape {
                max_eids: NonZeroUsize::new(1).expect("should have one source"),
                max_uids_per_eid: NonZeroUsize::new(1).expect("should have one UID"),
                eid_level_fields: EidLevelFields::Ignored,
            },
        },
        calls: Arc::clone(calls),
        sends_ec_id,
    });
    let page = Arc::new(
        ProviderCoordinator::new(
            vec![RegisteredProvider::new(config, provider)],
            Arc::clone(&partners),
            Duration::from_millis(100),
        )
        .expect("should build enabled page coordinator"),
    );
    IdentityApp::build(
        Arc::new(settings),
        IdentityPlatform {
            record_store: Some(store),
            rate_limiter: Some(Arc::new(NoRateLimit)),
            providers: Some(IdentityProviders {
                partners,
                page: Some(page),
                after_response: None,
            }),
        },
    )
    .expect("should build complete identity application")
}

/// Services with a known location and a routable client IP.
fn located_services() -> RuntimeServices {
    let existing = noop_services();
    RuntimeServices::builder()
        .config_store(Arc::new(NoopConfigStore))
        .secret_store(Arc::new(NoopSecretStore))
        .kv_store(Arc::new(edgezero_core::key_value_store::NoopKvStore))
        .outbound_client(existing.outbound_client().clone())
        .clock(existing.clock().clone())
        .geo(Arc::new(KnownGeo))
        .client_info(ClientInfo {
            client_ip: Some("192.0.2.7".parse().expect("should parse fixture IP")),
            ..ClientInfo::default()
        })
        .build()
}

/// An EC route request from a trusted public origin with the given browser verdict.
fn route_request(
    method: Method,
    origin: Option<&str>,
    cookie: Option<&str>,
    ja4: &str,
) -> edgezero_core::http::Request {
    let mut builder = request_builder()
        .method(method)
        .uri(format!("https://publisher.example.com{EC_PATH}"));
    if let Some(origin) = origin {
        builder = builder.header(header::ORIGIN, origin);
    }
    if let Some(cookie) = cookie {
        builder = builder.header(
            header::COOKIE,
            HeaderValue::from_bytes(cookie.as_bytes()).expect("should build fixture Cookie field"),
        );
    }
    let mut request = builder
        .body(Body::from(json!({}).to_string()))
        .expect("should build EC route request");
    request.extensions_mut().insert(RuntimeRequestOrigin::new(
        InboundOrigin::parse("https", "publisher.example.com", OriginSource::RuntimeUri)
            .expect("should supply trusted fixture ingress"),
    ));
    // A trusted Python JA4 behind a Chrome User-Agent is one ID-7 refuses.
    request.headers_mut().insert(
        header::USER_AGENT,
        HeaderValue::from_static(CHROME_USER_AGENT),
    );
    insert_ja4(
        request.extensions_mut(),
        captured_ja4(ja4, Ja4Source::RuntimeTls),
    );
    request
}

#[tokio::test(flavor = "current_thread")]
async fn ec_route_refused_requests_without_identity_mint_nothing_and_call_no_provider() {
    let same_origin = Some("https://publisher.example.com");
    // Fixture TCF strings are age-checked elsewhere; a non-regulated location
    // lets the control mint without one.
    for (label, method, origin, ja4, mints) in [
        (
            "same-origin control",
            Method::POST,
            same_origin,
            CHROMIUM_JA4,
            true,
        ),
        (
            "cross-site Origin",
            Method::POST,
            Some("https://cross-site.example.com"),
            CHROMIUM_JA4,
            false,
        ),
        ("missing Origin", Method::POST, None, CHROMIUM_JA4, false),
        ("pixel GET", Method::GET, same_origin, CHROMIUM_JA4, false),
        (
            "ID-7 refused client",
            Method::POST,
            same_origin,
            PYTHON_JA4,
            false,
        ),
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let (app, store) = counting_app(&calls, false);

        let response = app
            .ec_route(
                &located_services(),
                route_request(method, origin, None, ja4),
            )
            .await;

        let keys = store
            .list_keys_with_prefix("", 10)
            .await
            .expect("should inspect authoritative keys");
        let minted = response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .any(|value| {
                value.as_bytes().starts_with(b"ts-ec=") && !value.as_bytes().starts_with(b"ts-ec=;")
            });
        assert_eq!(
            (calls.load(Ordering::SeqCst), keys.len(), minted),
            (usize::from(mints), usize::from(mints), mints),
            "{label}: should call the provider, create a record and set ts-ec only when allowed"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn ec_post_ignores_fronted_consent_origin_and_still_requires_the_ingress_origin() {
    let mut settings = create_test_settings();
    settings.publisher.domain = "www.example.com".to_owned();
    let public = "https://www.example.com";
    let transport = "https://publisher.example.com";
    settings.fronted_consent_origin = Some(FrontedConsentOrigin {
        public: public.to_owned(),
        transport: transport.to_owned(),
    });
    let app = IdentityApp::build(
        Arc::new(settings),
        IdentityPlatform {
            record_store: Some(Arc::new(InMemoryEcKv::new("ec-route-origin"))),
            rate_limiter: Some(Arc::new(NoRateLimit)),
            providers: None,
        },
    )
    .expect("should build the EC app");
    for (origin, expected) in [
        (public, StatusCode::FORBIDDEN),
        (transport, StatusCode::BAD_REQUEST),
    ] {
        let mut req = route_request(Method::POST, Some(origin), None, CHROMIUM_JA4);
        req.extensions_mut().insert(RequestIngress::new(
            CapturedTarget::Unavailable(TargetUnavailable::NotExposed),
            Some(
                InboundOrigin::parse("https", "publisher.example.com", OriginSource::RuntimeUri)
                    .expect("should capture the transport origin"),
            ),
            HeaderFidelity::default(),
        ));
        req.headers_mut()
            .insert("sec-fetch-site", HeaderValue::from_static("same-origin"));
        // Only the transport page should reach the snapshot parser.
        *req.body_mut() = Body::from("not json");
        assert_eq!(
            app.ec_route(&noop_services(), req).await.status(),
            expected,
            "EC POST from {origin}"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn ec_post_rejects_invalid_utf8_in_a_later_cookie_field_after_checking_origin() {
    let calls = Arc::new(AtomicUsize::new(0));
    let (app, _) = counting_app(&calls, false);
    for (origin, expected) in [
        ("https://publisher.example.com", StatusCode::BAD_REQUEST),
        ("https://cross-site.example.com", StatusCode::FORBIDDEN),
    ] {
        let mut request = route_request(Method::POST, Some(origin), Some("other=1"), CHROMIUM_JA4);
        request.headers_mut().append(
            header::COOKIE,
            HeaderValue::from_bytes(b"city=\xff").expect("should build opaque field"),
        );

        let response = app.ec_route(&located_services(), request).await;
        assert_eq!(
            response.status(),
            expected,
            "should reject POST from {origin}"
        );
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "should not call a provider"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn ec_route_refused_client_with_existing_identity_never_calls_page_provider() {
    // A returning identity makes both a provider that sends the EC ID and one
    // that does not eligible, so the refusal must hold for each.
    for (allowed, sends_ec_id) in [(true, false), (false, false), (true, true), (false, true)] {
        let calls = Arc::new(AtomicUsize::new(0));
        let (app, store) = counting_app(&calls, sends_ec_id);
        let graph = app.identity_graph().expect("should have shared graph");
        let seeded = crate::ec::current_timestamp();
        let mut row = KvEntry::tombstone(seeded);
        row.consent.ok = true;
        graph
            .create(EXISTING_EC, &row)
            .await
            .expect("should seed returning identity");
        let cookie = format!("city=Zürich; ts-ec={EXISTING_EC}");
        let request = route_request(
            Method::POST,
            Some("https://publisher.example.com"),
            Some(&cookie),
            if allowed { CHROMIUM_JA4 } else { PYTHON_JA4 },
        );

        let response = app.ec_route(&located_services(), request).await;

        assert_eq!(
            response.status(),
            StatusCode::OK,
            "should handle returning EC request"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            usize::from(allowed),
            "should call the provider only for accepted trusted signals \
             (sends_ec_id = {sends_ec_id})"
        );
        assert!(
            !response.headers().contains_key(header::SET_COOKIE),
            "should not issue cookies for an unchanged returning identity"
        );
        assert_eq!(
            store
                .list_keys_with_prefix("", 10)
                .await
                .expect("should inspect authoritative keys"),
            vec![EXISTING_EC.to_owned()],
            "should never create another identity"
        );
        let mut stored = graph
            .get(EXISTING_EC)
            .await
            .expect("should inspect returning row")
            .expect("should retain existing identity")
            .0;
        // A failed lookup records only its five-minute retry deadline, and a
        // refused client records none.
        if allowed {
            let until = stored
                .retry_after
                .remove(&ProviderId::new("example-provider"))
                .expect("should record the failed lookup's retry deadline");
            let earliest = seeded + FAILURE_RETRY_SECONDS;
            let latest = crate::ec::current_timestamp() + FAILURE_RETRY_SECONDS;
            assert!(
                (earliest..=latest).contains(&until),
                "should record the failure's five-minute deadline (sends_ec_id = {sends_ec_id})"
            );
        }
        assert_eq!(
            stored, row,
            "should preserve the seeded identity when the provider returns no data"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn ec_route_uses_configured_consent_hash_format_without_rewriting_matching_cookies() {
    // A synthetic TCF v2 core grants Purposes 1 and 4. Tagged Prebid hash
    // implementations produce the distinct vectors below for this string.
    let tcf_cookie = "euconsent-v2=CAAAAAAAAAAAAAAAAAAAAAAAAJAAAAAAAAAAAAAAAAA";
    let initial = format!("{tcf_cookie}; _pubcid=11111111-2222-4333-8444-555555555555");
    for (format, expected_hashes) in [
        (
            "legacy",
            ["pDG1vw==", "gXoWoQ==", "kaULaw==", "SBp4Zg==", "znv0HA=="],
        ),
        (
            "with-coppa",
            ["Msemug==", "EReQqw==", "UB3nlw==", "wgb05Q==", "166wsg=="],
        ),
        (
            "with-addtl-consent",
            ["T78XhQ==", "tSRQYw==", "mf1EVA==", "SDPFTg==", "166wsg=="],
        ),
        (
            "with-null-hash",
            ["miBFnA==", "SNCakw==", "WIyqrQ==", "ZXbmjg==", "WqQzgg=="],
        ),
    ] {
        let mut settings = create_test_settings();
        // This static fixture tests transport, not consent-age policy.
        settings.consent.check_expiration = false;
        settings.ec.partners = serde_json::from_value(json!([{
            "name": "Example SharedID", "source_domain": "pubcid.org",
            "bidstream_enabled": true
        }]))
        .expect("should configure the SharedID partner");
        settings
            .integrations
            .insert_config(
                "prebid",
                &json!({
                    "consent_hash_format": format,
                    "managed_user_ids": [{
                        "name": "sharedId",
                        "storage": {"type": "cookie", "name": "_pubcid"}
                    }]
                }),
            )
            .expect("should configure the SharedID cookie and format");
        let app = IdentityApp::build(
            Arc::new(settings),
            IdentityPlatform {
                record_store: Some(Arc::new(InMemoryEcKv::new("consent-hash-format"))),
                rate_limiter: Some(Arc::new(NoRateLimit)),
                providers: None,
            },
        )
        .expect("should build the identity app");
        let first = app
            .ec_route(
                &located_services(),
                route_request(
                    Method::POST,
                    Some("https://publisher.example.com"),
                    Some(&initial),
                    CHROMIUM_JA4,
                ),
            )
            .await;
        assert_eq!(first.status(), StatusCode::OK, "should accept the EC POST");
        let cookies: Vec<_> = first
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|header| {
                Cookie::parse(header.to_str().expect("should read Set-Cookie"))
                    .expect("should parse Set-Cookie")
            })
            .collect();
        let companion = cookies
            .iter()
            .find(|cookie| cookie.name() == "_pubcid_cst")
            .map(|cookie| urlencoding::decode(cookie.value()).expect("should decode companion"));
        assert!(
            companion.is_none(),
            "should defer a hash whose CMP scope is unknown"
        );
        let returning = cookies
            .iter()
            .map(|cookie| format!("{}={}", cookie.name(), cookie.value()))
            .chain([initial.clone()])
            .collect::<Vec<_>>()
            .join("; ");
        let base_cookies = returning;
        let mut returning = base_cookies.clone();
        for (observation, expected) in [
            "1:CAAAAAAAAAAAAAAAAAAAAAAAAJAAAAAAAAAAAAAAAAA",
            "0:CAAAAAAAAAAAAAAAAAAAAAAAAJAAAAAAAAAAAAAAAAA",
            "0",
            "0:",
            "none",
        ]
        .into_iter()
        .zip(expected_hashes)
        {
            for duplicate in [false, true] {
                let mut request = route_request(
                    Method::GET,
                    Some("https://publisher.example.com"),
                    Some(&returning),
                    CHROMIUM_JA4,
                );
                request.headers_mut().insert(
                    "x-ts-prebid-tcf",
                    observation
                        .parse()
                        .expect("should encode the observed TCF reading"),
                );
                let refreshed = app.ec_route(&located_services(), request).await;
                assert_eq!(refreshed.status(), StatusCode::NO_CONTENT);
                assert_eq!(
                    refreshed.headers()["x-ts-prebid-hash"],
                    "confirmed",
                    "should acknowledge a current companion"
                );
                let writes: Vec<_> = refreshed
                    .headers()
                    .get_all(header::SET_COOKIE)
                    .iter()
                    .map(|value| {
                        Cookie::parse(value.to_str().expect("should read cookie"))
                            .expect("should parse cookie")
                    })
                    .collect();
                if duplicate {
                    assert!(
                        writes.is_empty(),
                        "should keep the confirmed companion for {format}"
                    );
                } else {
                    assert_eq!(
                        writes.len(),
                        1,
                        "should refresh only the companion for {format}"
                    );
                    assert_eq!(writes[0].name(), "_pubcid_cst");
                    assert_eq!(
                        urlencoding::decode(writes[0].value()).expect("should decode hash"),
                        expected
                    );
                    returning = format!("{base_cookies}; _pubcid_cst={}", writes[0].value());
                }
            }
        }
        let opted_out = format!("{returning}; _pubcid_optout=1");
        for (cookies, observation, status) in [
            ("", "none", StatusCode::NO_CONTENT),
            (opted_out.as_str(), "0", StatusCode::NO_CONTENT),
            (returning.as_str(), "1:", StatusCode::BAD_REQUEST),
        ] {
            let mut request = route_request(
                Method::GET,
                Some("https://publisher.example.com"),
                Some(cookies),
                CHROMIUM_JA4,
            );
            request.headers_mut().insert(
                "x-ts-prebid-tcf",
                observation.parse().expect("should encode fixture"),
            );
            let result = app.ec_route(&located_services(), request).await;
            assert_eq!(result.status(), status);
            assert!(
                !result.headers().contains_key("x-ts-prebid-hash"),
                "should never confirm a rejected or ineligible update"
            );
            assert!(
                result
                    .headers()
                    .get_all(header::SET_COOKIE)
                    .iter()
                    .all(|h| h
                        .to_str()
                        .expect("should be an ASCII cookie")
                        .contains("Max-Age=0")),
                "should never issue an identity or positive companion on a rejected or ineligible update"
            );
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn ec_route_lists_no_eids_when_it_leaves_a_carried_mirror_untouched() {
    // Arrange: the record cannot be read, so finalize cannot rebuild the
    // mirror and leaves the carried one untouched. The carried value is a
    // well-formed mirror of the mirrored partner, so echoing it would list it.
    let calls = Arc::new(AtomicUsize::new(0));
    let app = counting_app_with_store(&calls, false, Arc::new(FailingEcKv::new("unreadable")));
    let carried = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
        json!({ "v": 1, "eids": [{
            "source": "ids.example.com",
            "uids": [{ "id": "carried", "atype": 1, "exp": 1_767_225_600 }]
        }] })
        .to_string(),
    );
    let cookie = format!("ts-ec={EXISTING_EC}; __Host-ts-eids-mirror={carried}");
    let request = route_request(
        Method::POST,
        Some("https://publisher.example.com"),
        Some(&cookie),
        CHROMIUM_JA4,
    );

    // Act
    let response = app.ec_route(&located_services(), request).await;

    // Assert
    let mirror_cookies = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter(|value| value.as_bytes().starts_with(b"__Host-ts-eids-mirror="))
        .count();
    assert_eq!(
        mirror_cookies, 0,
        "should leave the carried mirror untouched when the record cannot be read"
    );
    let body: serde_json::Value = serde_json::from_slice(
        &response
            .into_body()
            .into_bytes()
            .expect("should hold a buffered body"),
    )
    .expect("should answer with JSON");
    assert_eq!(
        body,
        json!({ "v": 1, "eids": [] }),
        "should list no EIDs rather than echo a mirror it could not rebuild"
    );
}
