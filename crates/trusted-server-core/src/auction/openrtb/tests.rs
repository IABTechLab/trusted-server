use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::str::FromStr as _;

use base64::Engine as _;
use edgezero_core::body::Body as EdgeBody;
use http::{Method, Request, StatusCode, header};
use serde_json::{Value, json};

use super::*;
use crate::auction::plan::{
    AuctionPlan, AuctionPlanConfig, BidderId, BidderRouteConfig, NotificationConfig,
    ProviderConfig, ProviderId, RoutingMode,
};
use crate::auction::provider::{GenericOpenRtbProvider, ProviderRequestOutcome};
use crate::auction::routing::RoutedAuction;
use crate::auction::routing::route_auction;
use crate::auction::test_support::{
    aps_user_eids, assert_no_user_eids, canonical_parity_auction_request,
    server_side_auction_request, user_eids,
};
use crate::auction::types::AuctionResponse;
use crate::auction::types::{AdFormat, AdSlot, BidStatus, MediaType};
use crate::consent::jurisdiction::Jurisdiction;
use crate::consent::{ConsentContext, ConsentSource};
use crate::platform::test_support::{
    HashMapConfigStore, HashMapSecretStore, build_services_with_config_and_secret,
};
use crate::request_signing::RequestSigner;
use crate::test_support::scripted_client::{ScriptedHttpClient, ScriptedReply, TestClock};
use crate::test_support::tests::{
    VALID_SYNTHETIC_ID, purpose_one_and_four_consent, purpose_one_only_consent,
};

fn config(profile: &str, profile_config: Value) -> AuctionPlanConfig {
    config_with_endpoint(
        profile,
        profile_config,
        "https://exchange.example.test/openrtb",
    )
}

fn config_with_endpoint(profile: &str, profile_config: Value, endpoint: &str) -> AuctionPlanConfig {
    let provider_id = ProviderId::from_str("fictional-provider").expect("should parse provider ID");
    let prebid_server = profile == "prebid-server";
    AuctionPlanConfig {
        timeout_ms: 321,
        providers: BTreeMap::from([(
            provider_id.clone(),
            ProviderConfig {
                allow_insecure_http: false,
                mtls: false,
                protocol: "openrtb-2.6".to_string(),
                profile: profile.to_string(),
                endpoint: endpoint.to_string(),
                timeout_ms: Some(321),
                routing: if prebid_server {
                    RoutingMode::Explicit
                } else {
                    RoutingMode::AllEligible
                },
                notifications: NotificationConfig::default(),
                profile_config,
            },
        )]),
        bidders: if prebid_server {
            BTreeMap::from([(
                BidderId::from_str("exampleBidder").expect("should parse bidder ID"),
                BidderRouteConfig {
                    provider: provider_id,
                },
            )])
        } else {
            BTreeMap::new()
        },
        mediator: None,
        request_signing: None,
        mtls_slot: Default::default(),
    }
}

fn routed(profile: &str, profile_config: Value) -> (AuctionPlan, RoutedAuction) {
    let plan = AuctionPlan::compile(config(profile, profile_config)).expect("should compile plan");
    let inbound = Request::builder()
        .uri("https://publisher.example/auction")
        .header(
            header::REFERER,
            "https://referrer.example/story?fictional=1",
        )
        .header(header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
        .header("dnt", "1")
        .body(EdgeBody::empty())
        .expect("should build inbound request");
    let routed = route_auction(canonical_parity_auction_request(), &inbound, &plan, None);
    (plan, routed)
}

fn routed_with_request(
    profile: &str,
    profile_config: Value,
    request: crate::auction::types::AuctionRequest,
    accept_language: Option<&str>,
) -> (AuctionPlan, RoutedAuction) {
    let plan = AuctionPlan::compile(config(profile, profile_config)).expect("should compile plan");
    let mut builder = Request::builder().uri("https://publisher.example/auction");
    if let Some(language) = accept_language {
        builder = builder.header(header::ACCEPT_LANGUAGE, language);
    }
    let inbound = builder
        .body(EdgeBody::empty())
        .expect("should build inbound request");
    let routed = route_auction(request, &inbound, &plan, None);
    (plan, routed)
}

fn build_with_request(
    profile: &str,
    profile_config: Value,
    request: crate::auction::types::AuctionRequest,
    accept_language: Option<&str>,
) -> OpenRtbRequest {
    let (plan, routed) = routed_with_request(profile, profile_config, request, accept_language);
    match build_request(
        &routed.inputs()[0],
        &routed,
        &plan.providers()[0],
        321,
        &finalization(None),
    )
    .expect("should build request")
    {
        OpenRtbBuildOutcome::Ready(request) => request,
        OpenRtbBuildOutcome::NoImpressions => panic!("should retain impression"),
    }
}

fn finalization<'a>(signer: Option<&'a RequestSigner>) -> RequestFinalization<'a> {
    RequestFinalization {
        signer,
        signing_params: SigningParams {
            request_id: "fictional-auction".to_string(),
            request_host: "publisher.example".to_string(),
            request_scheme: "https".to_string(),
            timestamp: 1_706_900_000,
        },
    }
}

fn build(profile: &str, profile_config: Value, signer: Option<&RequestSigner>) -> OpenRtbRequest {
    let (plan, routed) = routed(profile, profile_config);
    match build_request(
        &routed.inputs()[0],
        &routed,
        &plan.providers()[0],
        321,
        &finalization(signer),
    )
    .expect("should build request")
    {
        OpenRtbBuildOutcome::Ready(request) => request,
        OpenRtbBuildOutcome::NoImpressions => panic!("should retain impression"),
    }
}

fn deterministic_signer() -> RequestSigner {
    let mut config_data = HashMap::new();
    config_data.insert("current-kid".to_string(), "fictional-kid".to_string());
    let mut secret_data = HashMap::new();
    secret_data.insert(
        "fictional-kid".to_string(),
        base64::engine::general_purpose::STANDARD
            .encode([7_u8; 32])
            .into_bytes(),
    );
    let services = build_services_with_config_and_secret(
        HashMapConfigStore::new(config_data),
        HashMapSecretStore::new(secret_data),
    );
    RequestSigner::from_services(&services).expect("should load deterministic signer")
}

/// Build an auction request for an active EC through the server-side auction
/// builder, with slots that the Prebid Server and APS test profiles admit.
fn identity_auction_request(consent: &ConsentContext) -> crate::auction::types::AuctionRequest {
    let mut request = server_side_auction_request(VALID_SYNTHETIC_ID, consent);
    // The canonical slots route to the configured Prebid Server bidder. Slots
    // carry no identity, so the identity fields still come from the real builder.
    request.slots = canonical_parity_auction_request().slots;
    request
}

/// Serialize the outbound body a profile builds for `request`, as both the
/// exact JSON text and a parsed value.
fn identity_body(profile: &str, request: crate::auction::types::AuctionRequest) -> (String, Value) {
    let config = if profile == "aps" {
        json!({"account_id": "example-account-id"})
    } else {
        json!({})
    };
    let (plan, routed) = routed_with_request(profile, config, request, None);
    let finalization = RequestFinalization {
        signer: None,
        signing_params: SigningParams {
            request_id: routed.inputs()[0].common_request().id.clone(),
            request_host: "publisher.example".to_string(),
            request_scheme: "https".to_string(),
            timestamp: 1_706_900_000,
        },
    };
    let built = match build_request(
        &routed.inputs()[0],
        &routed,
        &plan.providers()[0],
        321,
        &finalization,
    )
    .expect("should build request")
    {
        OpenRtbBuildOutcome::Ready(request) => request,
        OpenRtbBuildOutcome::NoImpressions => panic!("should retain impression"),
    };
    let text = serde_json::to_string(&built).expect("should serialize request");
    let value = serde_json::from_str(&text).expect("should parse serialized request");
    (text, value)
}

/// The EC's stable hash prefix. Any EC-derived value in a body contains it.
fn ec_hash_prefix() -> &'static str {
    VALID_SYNTHETIC_ID
        .split_once('.')
        .map(|(hash, _)| hash)
        .expect("should have a hash prefix")
}

#[test]
fn bid_bodies_carry_no_ec_without_purpose_four_consent() {
    for profile in ["prebid-server", "aps"] {
        let (body, _) = identity_body(
            profile,
            identity_auction_request(&purpose_one_only_consent()),
        );

        assert!(
            !body.contains(ec_hash_prefix()),
            "{profile} body should carry no EC when Purpose 4 is refused: {body}"
        );
    }
}

#[test]
fn bid_bodies_carry_ec_only_as_user_id_with_purpose_one_and_four_consent() {
    for profile in ["prebid-server", "aps"] {
        let (body, value) = identity_body(
            profile,
            identity_auction_request(&purpose_one_and_four_consent()),
        );

        assert_eq!(
            value["user"]["id"],
            json!(VALID_SYNTHETIC_ID),
            "{profile} body should send the EC as user.id with Purposes 1 and 4"
        );
        let request_id = value["id"].as_str().expect("should have a request id");
        assert!(
            request_id.starts_with("ts-req-") && !request_id.contains(ec_hash_prefix()),
            "{profile} request id should be random, got {request_id}"
        );
        assert_eq!(
            body.matches(ec_hash_prefix()).count(),
            1,
            "{profile} body should carry the EC only in user.id: {body}"
        );
    }
}

#[test]
fn geo_exports_omit_unavailable_partial_fields_across_profiles() {
    for (profile, config) in [
        ("prebid-server", json!({})),
        ("standard", json!({})),
        ("aps", json!({"account_id": "example-account"})),
    ] {
        for region in [None, Some("CA".to_owned())] {
            let mut request = canonical_parity_auction_request();
            request.device.as_mut().expect("should have device").geo = Some(
                crate::platform::GeoInfo::country_region("US", region.clone()),
            );
            let serialized =
                serde_json::to_value(build_with_request(profile, config.clone(), request, None))
                    .expect("should serialize partial geography");
            let mut expected = json!({"country": "US", "type": 2});
            if let Some(region) = region {
                expected["region"] = json!(region);
            }
            assert_eq!(serialized["device"]["geo"], expected, "{profile}");
        }
    }
}

#[test]
fn geo_exports_preserve_populated_fields_and_real_zero_coordinates() {
    for (profile, config) in [
        ("prebid-server", json!({})),
        ("standard", json!({})),
        ("aps", json!({"account_id": "example-account"})),
    ] {
        for coordinates in [
            crate::platform::GeoCoordinates {
                latitude: 12.34,
                longitude: 56.78,
            },
            crate::platform::GeoCoordinates {
                latitude: 0.0,
                longitude: 0.0,
            },
        ] {
            let mut request = canonical_parity_auction_request();
            request
                .device
                .as_mut()
                .expect("should have device")
                .geo
                .as_mut()
                .expect("should have geo")
                .coordinates = Some(coordinates);
            let serialized =
                serde_json::to_value(build_with_request(profile, config.clone(), request, None))
                    .expect("should serialize populated geography");
            let mut expected = json!({"country": "US", "region": "CA", "city": "Example City",
                "metro": "501", "type": 2});
            if profile == "prebid-server" {
                expected["lat"] = json!(coordinates.latitude);
                expected["lon"] = json!(coordinates.longitude);
            }
            assert_eq!(serialized["device"]["geo"], expected, "{profile}");
        }
    }
}

#[test]
fn consent_matrix_preserves_pbs_standard_and_aps_policies() {
    let cases = [
        ("empty", ConsentContext::default()),
        (
            "us-country-only-empty",
            ConsentContext {
                jurisdiction: Jurisdiction::UsState("US".to_owned()),
                ..Default::default()
            },
        ),
        (
            "us-country-only-signals",
            ConsentContext {
                raw_us_privacy: Some("1YNN".to_owned()),
                raw_gpp_string: Some("DBABLA~BVQqAAAAAgA.QA".to_owned()),
                gpp_section_ids: Some(vec![7]),
                jurisdiction: Jurisdiction::UsState("US".to_owned()),
                ..Default::default()
            },
        ),
        (
            "gdpr",
            ConsentContext {
                gdpr_applies: true,
                raw_tc_string: Some("tc-string".to_string()),
                jurisdiction: Jurisdiction::Gdpr,
                ..Default::default()
            },
        ),
        (
            "unknown-gpc",
            ConsentContext {
                gpc: true,
                jurisdiction: Jurisdiction::Unknown,
                ..Default::default()
            },
        ),
        (
            "nonregulated-gpc",
            ConsentContext {
                gpc: true,
                jurisdiction: Jurisdiction::NonRegulated,
                ..Default::default()
            },
        ),
        (
            "usp-gpp",
            ConsentContext {
                raw_us_privacy: Some("1YNN".to_string()),
                raw_gpp_string: Some("gpp-string".to_string()),
                gpp_section_ids: Some(vec![7, 8]),
                jurisdiction: Jurisdiction::NonRegulated,
                ..Default::default()
            },
        ),
        (
            "gpp-not-applicable",
            ConsentContext {
                raw_gpp_string: Some("gpp-string".to_string()),
                applicable_sections: Some(vec![-1]),
                gpp_section_ids: Some(vec![-1]),
                jurisdiction: Jurisdiction::NonRegulated,
                ..Default::default()
            },
        ),
        (
            "gdpr-gpp-excludes-tcf",
            ConsentContext {
                gdpr_applies: true,
                raw_tc_string: Some("tc-string".to_string()),
                raw_gpp_string: Some("gpp-string".to_string()),
                applicable_sections: Some(vec![-1]),
                gpp_section_ids: Some(vec![-1]),
                jurisdiction: Jurisdiction::Gdpr,
                ..Default::default()
            },
        ),
        (
            "us-tcf-gpp",
            ConsentContext {
                gdpr_applies: true,
                raw_tc_string: Some("tc-string".to_string()),
                raw_gpp_string: Some("gpp-string".to_string()),
                applicable_sections: Some(vec![7]),
                gpp_section_ids: Some(vec![7]),
                jurisdiction: Jurisdiction::UsState("CA".to_string()),
                ..Default::default()
            },
        ),
    ];
    for (name, consent) in cases {
        for profile in ["standard", "prebid-server", "aps"] {
            let mut canonical = canonical_parity_auction_request();
            canonical.user.consent = Some(consent.clone());
            let config = if profile == "aps" {
                json!({"account_id": "example-account-id"})
            } else {
                json!({})
            };
            let value = serde_json::to_value(build_with_request(profile, config, canonical, None))
                .expect("should serialize request");
            let regs = value.get("regs");
            if profile == "aps" {
                let regs = regs.expect("APS should preserve empty admitted context");
                assert_eq!(
                    regs["gdpr"],
                    json!(u8::from(consent.gdpr_applies)),
                    "{name}"
                );
            } else if name == "empty" || name == "us-country-only-empty" {
                assert!(regs.is_none(), "{profile} should omit empty regs");
            } else {
                let regs = regs.expect("should emit actionable regs");
                let expected_gdpr = match consent.jurisdiction {
                    Jurisdiction::Gdpr => Some(true),
                    Jurisdiction::Unknown if !consent.gdpr_applies => None,
                    _ => Some(consent.gdpr_applies),
                };
                assert_eq!(
                    regs.get("gdpr"),
                    expected_gdpr.map(|value| json!(u8::from(value))).as_ref(),
                    "{name} {profile}"
                );
            }
            let serialized = value.to_string();
            assert!(
                !serialized.contains("1YYY"),
                "must never synthesize USP from GPC"
            );
            if name == "us-country-only-signals" {
                let regs = regs.expect("should forward country-only US signals");
                assert_eq!(
                    regs["gdpr"],
                    json!(0),
                    "should not serialize the US pseudo-state as GDPR"
                );
                for fields in [regs, &regs["ext"]] {
                    assert_eq!(fields["us_privacy"], "1YNN", "should preserve US Privacy");
                    assert_eq!(
                        fields["gpp"], "DBABLA~BVQqAAAAAgA.QA",
                        "should preserve GPP"
                    );
                    assert_eq!(
                        fields["gpp_sid"],
                        json!([7]),
                        "should preserve real GPP section IDs"
                    );
                }
            }
            if name == "usp-gpp" {
                let regs = regs.expect("should have explicit fields");
                assert_eq!(regs["us_privacy"], "1YNN");
                assert_eq!(regs["gpp"], "gpp-string");
                assert_eq!(regs["gpp_sid"], json!([7, 8]));
                assert_eq!(regs["ext"]["us_privacy"], "1YNN");
                assert_eq!(regs["ext"]["gpp"], "gpp-string");
                assert_eq!(regs["ext"]["gpp_sid"], json!([7, 8]));
            }
            if name == "gpp-not-applicable" {
                let regs = regs.expect("should have explicit fields");
                assert_eq!(regs["gpp"], "gpp-string");
                assert_eq!(regs["gpp_sid"], json!([-1]));
                assert_eq!(regs["ext"]["gpp"], "gpp-string");
                assert_eq!(regs["ext"]["gpp_sid"], json!([-1]));
            }
            if name == "gdpr-gpp-excludes-tcf" {
                let regs = regs.expect("should have explicit fields");
                if profile == "aps" {
                    assert_eq!(regs["gpp_sid"], json!([-1]), "APS forwards GPP verbatim");
                } else {
                    assert!(
                        regs.get("gpp").is_none() && regs.get("gpp_sid").is_none(),
                        "{profile} should omit GPP fields that would override regs.gdpr in PBS"
                    );
                    assert!(
                        regs["ext"].get("gpp").is_none() && regs["ext"].get("gpp_sid").is_none(),
                        "{profile} should omit regs.ext GPP fields"
                    );
                }
            }
            if name == "us-tcf-gpp" {
                let regs = regs.expect("should have explicit fields");
                assert_eq!(regs["gpp"], "gpp-string", "{profile}");
                assert_eq!(regs["gpp_sid"], json!([7]), "{profile}");
            }
        }
    }
}

#[test]
fn pbs_body_consent_respects_source_and_forwarding_mode() {
    for (mode, source, expected) in [
        ("cookies_only", ConsentSource::Cookie, false),
        ("cookies_only", ConsentSource::PolicyDefault, true),
        ("openrtb_only", ConsentSource::Cookie, true),
        ("both", ConsentSource::Cookie, true),
    ] {
        let mut canonical = canonical_parity_auction_request();
        canonical
            .user
            .consent
            .as_mut()
            .expect("should have consent context")
            .source = source;
        let value = serde_json::to_value(build_with_request(
            "prebid-server",
            json!({"consent_forwarding": mode}),
            canonical,
            None,
        ))
        .expect("should serialize request");
        assert_eq!(
            value["user"].get("consent").is_some(),
            expected,
            "{mode:?} {source:?}"
        );
        assert_eq!(value.get("regs").is_some(), expected, "{mode:?} {source:?}");
    }
}

#[test]
fn language_limits_are_profile_specific() {
    let language = "abcdefghijk";
    for (profile, expected) in [
        ("prebid-server", Some(language)),
        ("aps", None),
        ("standard", None),
    ] {
        let config = if profile == "aps" {
            json!({"account_id": "example-account-id"})
        } else {
            json!({})
        };
        let request = build_with_request(
            profile,
            config,
            canonical_parity_auction_request(),
            Some(language),
        );
        assert_eq!(
            request.device.and_then(|device| device.language).as_deref(),
            expected
        );
    }
    for profile in ["prebid-server", "aps", "standard"] {
        let config = if profile == "aps" {
            json!({"account_id": "example-account-id"})
        } else {
            json!({})
        };
        let request = build_with_request(
            profile,
            config,
            canonical_parity_auction_request(),
            Some("en-US,en;q=0.9"),
        );
        assert_eq!(
            request.device.and_then(|device| device.language).as_deref(),
            Some("en")
        );
    }
}

#[test]
fn pbs_debug_query_fragment_preserves_exact_legacy_configured_semantics() {
    for (page, fragment, expected) in [
        (
            "https://publisher.example/article",
            "pbjs_debug=true",
            "https://publisher.example/article?pbjs_debug=true",
        ),
        (
            "https://publisher.example/article?existing=1",
            "pbjs_debug=true",
            "https://publisher.example/article?existing=1&pbjs_debug=true",
        ),
        (
            "https://publisher.example/article",
            "?pbjs_debug=true",
            "https://publisher.example/article??pbjs_debug=true",
        ),
        (
            "https://publisher.example/article?pbjs_debug=true",
            "pbjs_debug=true",
            "https://publisher.example/article?pbjs_debug=true",
        ),
        (
            "https://publisher.example/article",
            "",
            "https://publisher.example/article",
        ),
    ] {
        let mut request = canonical_parity_auction_request();
        request.publisher.page_url = Some(page.to_string());
        let built = build_with_request(
            "prebid-server",
            json!({"debug_query_params": fragment}),
            request,
            None,
        );
        assert_eq!(
            built.site.and_then(|site| site.page).as_deref(),
            Some(expected),
            "should preserve exact legacy query fragment semantics"
        );
    }
}

#[test]
fn pbs_routed_overrides_are_ordered_and_stored_request_is_trusted_fallback() {
    let mut raw = config(
        "prebid-server",
        json!({
            "debug": true,
            "test_mode": true,
            "bid_param_overrides": {"exampleBidder": {"generic": 1, "shared": "generic"}},
            "bid_param_zone_overrides": {"exampleBidder": {"zone-a": {"zone": 2, "shared": "zone"}}},
            "bid_param_override_rules": [
                {"when":{"bidder":"exampleBidder"},"set":{"ordered":1,"shared":"rule-one"}},
                {"when":{"bidder":"exampleBidder","zone":"zone-a"},"set":{"ordered":2,"shared":"rule-two"}}
            ]
        }),
    );
    raw.providers
        .get_mut(&ProviderId::from_str("fictional-provider").expect("should parse provider"))
        .expect("should find provider")
        .routing = RoutingMode::Explicit;
    raw.bidders.insert(
        crate::auction::plan::BidderId::from_str("exampleBidder").expect("should parse bidder"),
        BidderRouteConfig {
            provider: ProviderId::from_str("fictional-provider").expect("should parse provider"),
        },
    );
    let plan = AuctionPlan::compile(raw).expect("should compile PBS override plan");
    let mut request = canonical_parity_auction_request();
    request.slots[0].bidders = HashMap::from([(
        "trustedServer".to_string(),
        json!({"zone":"zone-a","bidderParams":{"exampleBidder":{"original":true,"shared":"original"}}}),
    )]);
    let inbound = Request::builder()
        .uri("https://publisher.example/auction")
        .body(EdgeBody::empty())
        .expect("should build inbound request");
    let routed = route_auction(request, &inbound, &plan, None);
    let built = match build_request(
        &routed.inputs()[0],
        &routed,
        &plan.providers()[0],
        321,
        &finalization(None),
    )
    .expect("should build request")
    {
        OpenRtbBuildOutcome::Ready(request) => request,
        OpenRtbBuildOutcome::NoImpressions => panic!("should retain impression"),
    };
    let value = serde_json::to_value(built).expect("should serialize request");
    assert_eq!(
        value["imp"][0]["ext"]["prebid"]["bidder"]["exampleBidder"],
        json!({"generic":1,"ordered":2,"original":true,"shared":"rule-two","zone":2})
    );
    assert_eq!(value["ext"]["prebid"]["debug"], true);
    assert_eq!(value["ext"]["prebid"]["returnallbidstatus"], true);
    assert_eq!(value["test"], 1);

    let mut empty_overridden = canonical_parity_auction_request();
    empty_overridden.slots[0].bidders = HashMap::from([(
        "trustedServer".to_string(),
        json!({"zone":"zone-a","bidderParams":{"exampleBidder":{}}}),
    )]);
    let routed = route_auction(empty_overridden, &inbound, &plan, None);
    let built = match build_request(
        &routed.inputs()[0],
        &routed,
        &plan.providers()[0],
        321,
        &finalization(None),
    )
    .expect("should build request after populating empty params")
    {
        OpenRtbBuildOutcome::Ready(request) => request,
        OpenRtbBuildOutcome::NoImpressions => panic!("should retain overridden impression"),
    };
    let value = serde_json::to_value(built).expect("should serialize overridden request");
    assert_eq!(
        value["imp"][0]["ext"]["prebid"]["bidder"]["exampleBidder"],
        json!({"generic":1,"ordered":2,"shared":"rule-two","zone":2}),
        "should allow profile overrides to populate empty browser params"
    );

    let mut stored = canonical_parity_auction_request();
    stored.slots[0].bidders.clear();
    let routed = route_auction(stored, &inbound, &plan, None);
    let built = match build_request(
        &routed.inputs()[0],
        &routed,
        &plan.providers()[0],
        321,
        &finalization(None),
    )
    .expect("should build stored request")
    {
        OpenRtbBuildOutcome::Ready(request) => request,
        OpenRtbBuildOutcome::NoImpressions => panic!("should retain impression"),
    };
    let value = serde_json::to_value(built).expect("should serialize stored request");
    assert_eq!(
        value["imp"][0]["ext"]["prebid"]["storedrequest"]["id"],
        "fictional-slot"
    );
}

#[test]
fn pbs_pairs_each_impression_with_its_routed_slot_params() {
    let mut raw = config("prebid-server", json!({}));
    raw.providers
        .get_mut(&ProviderId::from_str("fictional-provider").expect("should parse provider"))
        .expect("should find provider")
        .routing = RoutingMode::Explicit;
    raw.bidders.insert(
        crate::auction::plan::BidderId::from_str("exampleBidder").expect("should parse bidder"),
        BidderRouteConfig {
            provider: ProviderId::from_str("fictional-provider").expect("should parse provider"),
        },
    );
    let plan = AuctionPlan::compile(raw).expect("should compile PBS plan");
    let mut request = canonical_parity_auction_request();
    request.slots[0].id = "first-slot".to_string();
    request.slots[0].bidders = HashMap::from([(
        "trustedServer".to_string(),
        json!({"bidderParams":{"exampleBidder":{"placement":"first"}}}),
    )]);
    let mut second_slot = request.slots[0].clone();
    second_slot.id = "second-slot".to_string();
    second_slot.bidders = HashMap::from([(
        "trustedServer".to_string(),
        json!({"bidderParams":{"exampleBidder":{"placement":"second"}}}),
    )]);
    request.slots.push(second_slot);
    let inbound = Request::builder()
        .uri("https://publisher.example/auction")
        .body(EdgeBody::empty())
        .expect("should build inbound request");
    let routed = route_auction(request, &inbound, &plan, None);

    let built = match build_request(
        &routed.inputs()[0],
        &routed,
        &plan.providers()[0],
        321,
        &finalization(None),
    )
    .expect("should build request")
    {
        OpenRtbBuildOutcome::Ready(request) => request,
        OpenRtbBuildOutcome::NoImpressions => panic!("should retain impressions"),
    };
    let value = serde_json::to_value(built).expect("should serialize request");

    assert_eq!(value["imp"][0]["id"], "first-slot");
    assert_eq!(
        value["imp"][0]["ext"]["prebid"]["bidder"]["exampleBidder"],
        json!({"placement":"first"})
    );
    assert_eq!(value["imp"][1]["id"], "second-slot");
    assert_eq!(
        value["imp"][1]["ext"]["prebid"]["bidder"]["exampleBidder"],
        json!({"placement":"second"})
    );
}

#[test]
fn pbs_stored_intent_is_applied_after_overrides_with_inline_first() {
    for intent in [None, Some(false), Some(true)] {
        for inline in [false, true] {
            for fill_override in [false, true] {
                let profile = if fill_override {
                    json!({"bid_param_overrides":{"exampleBidder":{"filled":1}}})
                } else {
                    json!({})
                };
                let plan = AuctionPlan::compile(config("prebid-server", profile))
                    .expect("should compile plan");
                let mut request = canonical_parity_auction_request();
                let mut envelope = json!({"bidderParams":{"exampleBidder":if inline { json!({"original":1}) } else { json!({}) }}});
                if let Some(intent) = intent {
                    envelope["storedRequest"] = json!(intent);
                }
                request.slots[0].bidders = HashMap::from([("trustedServer".to_string(), envelope)]);
                let inbound = Request::new(EdgeBody::empty());
                let routed = route_auction(request, &inbound, &plan, None);
                let result = build_request(
                    &routed.inputs()[0],
                    &routed,
                    &plan.providers()[0],
                    321,
                    &finalization(None),
                )
                .expect("should build request");
                if !inline && !fill_override && intent == Some(false) {
                    assert!(matches!(result, OpenRtbBuildOutcome::NoImpressions));
                    continue;
                }
                let OpenRtbBuildOutcome::Ready(request) = result else {
                    panic!("should retain demand")
                };
                let wire = serde_json::to_value(request).expect("should serialize request");
                let prebid = &wire["imp"][0]["ext"]["prebid"];
                if inline || fill_override {
                    assert!(prebid.get("storedrequest").is_none());
                    assert_eq!(
                        prebid["bidder"]["exampleBidder"].get("original"),
                        inline.then_some(&json!(1))
                    );
                    assert_eq!(
                        prebid["bidder"]["exampleBidder"].get("filled"),
                        fill_override.then_some(&json!(1))
                    );
                } else {
                    assert_eq!(prebid["storedrequest"]["id"], "fictional-slot");
                }
            }
        }
    }
}

#[test]
fn pbs_filtering_keeps_slot_pairs_and_drops_demandless_trusted_routes() {
    let plan =
        AuctionPlan::compile(config("prebid-server", json!({}))).expect("should compile plan");
    let mut request = canonical_parity_auction_request();
    let template = request.slots[0].clone();
    request.slots = [
        (
            "drop-first",
            json!({"storedRequest":false,"bidderParams":{"exampleBidder":{}}}),
        ),
        (
            "keep-inline",
            json!({"storedRequest":false,"bidderParams":{"exampleBidder":{"id":2}}}),
        ),
        (
            "drop-trusted",
            json!({"storedRequest":false,"bidderParams":{}}),
        ),
        (
            "keep-stored",
            json!({"storedRequest":true,"bidderParams":{}}),
        ),
    ]
    .into_iter()
    .map(|(id, envelope)| AdSlot {
        id: id.to_string(),
        bidders: HashMap::from([("trustedServer".to_string(), envelope)]),
        ..template.clone()
    })
    .collect();
    let inbound = Request::new(EdgeBody::empty());
    let routes = crate::auction::routing::TrustedProviderRoutes::new(vec![
        vec![],
        vec![],
        vec![plan.providers()[0].id.clone()],
        vec![],
    ]);
    let routed = crate::auction::routing::route_auction_with_trusted_routes(
        request, &inbound, &plan, None, &routes,
    );
    assert_eq!(
        routed.inputs()[0].slots().len(),
        4,
        "should preserve server-owned route admission"
    );
    let result = build_request(
        &routed.inputs()[0],
        &routed,
        &plan.providers()[0],
        321,
        &finalization(None),
    )
    .expect("should build request");
    let OpenRtbBuildOutcome::Ready(request) = result else {
        panic!("should retain siblings")
    };
    let wire = serde_json::to_value(request).expect("should serialize request");
    assert_eq!(
        wire["imp"]
            .as_array()
            .expect("should have impressions")
            .len(),
        2
    );
    assert_eq!(wire["imp"][0]["id"], "keep-inline");
    assert_eq!(
        wire["imp"][0]["ext"]["prebid"]["bidder"]["exampleBidder"],
        json!({"id":2})
    );
    assert_eq!(wire["imp"][1]["id"], "keep-stored");
    assert_eq!(
        wire["imp"][1]["ext"]["prebid"]["storedrequest"]["id"],
        "keep-stored"
    );
}

#[test]
fn pbs_disabled_empty_candidate_does_not_become_stored_demand() {
    let mut raw = config("prebid-server", json!({}));
    raw.providers
        .get_mut(&ProviderId::from_str("fictional-provider").expect("should parse provider"))
        .expect("should find provider")
        .routing = RoutingMode::Explicit;
    raw.bidders.insert(
        crate::auction::plan::BidderId::from_str("exampleBidder").expect("should parse bidder"),
        BidderRouteConfig {
            provider: ProviderId::from_str("fictional-provider").expect("should parse provider"),
        },
    );
    let plan = AuctionPlan::compile(raw).expect("should compile PBS plan");
    let mut request = canonical_parity_auction_request();
    request.slots[0].bidders = HashMap::from([(
        "trustedServer".to_string(),
        json!({"bidderParams":{"exampleBidder":{}}, "storedRequest": false}),
    )]);
    let inbound = Request::builder()
        .uri("https://publisher.example.com/auction")
        .body(EdgeBody::empty())
        .expect("should build inbound request");
    let routed = route_auction(request, &inbound, &plan, None);
    assert_eq!(
        routed.inputs().len(),
        1,
        "should route candidate for overrides"
    );
    assert!(matches!(
        build_request(
            &routed.inputs()[0],
            &routed,
            &plan.providers()[0],
            321,
            &finalization(None),
        )
        .expect("should build request"),
        OpenRtbBuildOutcome::NoImpressions
    ));
}

#[test]
fn pbs_empty_params_without_matching_override_fall_back_to_stored_request() {
    let mut raw = config("prebid-server", json!({}));
    raw.providers
        .get_mut(&ProviderId::from_str("fictional-provider").expect("should parse provider"))
        .expect("should find provider")
        .routing = RoutingMode::Explicit;
    raw.bidders.insert(
        crate::auction::plan::BidderId::from_str("exampleBidder").expect("should parse bidder"),
        BidderRouteConfig {
            provider: ProviderId::from_str("fictional-provider").expect("should parse provider"),
        },
    );
    let plan = AuctionPlan::compile(raw).expect("should compile PBS plan");
    let mut request = canonical_parity_auction_request();
    request.slots[0].bidders = HashMap::from([(
        "trustedServer".to_string(),
        json!({"bidderParams":{"exampleBidder":{}}}),
    )]);
    let inbound = Request::builder()
        .uri("https://publisher.example/auction")
        .body(EdgeBody::empty())
        .expect("should build inbound request");
    let routed = route_auction(request, &inbound, &plan, None);
    let built = match build_request(
        &routed.inputs()[0],
        &routed,
        &plan.providers()[0],
        321,
        &finalization(None),
    )
    .expect("should build stored request")
    {
        OpenRtbBuildOutcome::Ready(request) => request,
        OpenRtbBuildOutcome::NoImpressions => panic!("should retain stored impression"),
    };
    let value = serde_json::to_value(built).expect("should serialize stored request");
    assert_eq!(
        value["imp"][0]["ext"]["prebid"]["storedrequest"]["id"],
        "fictional-slot"
    );
    assert!(value["imp"][0]["ext"]["prebid"].get("bidder").is_none());
}

#[test]
fn pbs_driver_exact_golden_preserves_profile_policy() {
    let mut raw = config("prebid-server", json!({"consent_forwarding": "both"}));
    raw.providers
        .get_mut(&ProviderId::from_str("fictional-provider").expect("should parse provider"))
        .expect("should find provider")
        .routing = RoutingMode::Explicit;
    raw.bidders.insert(
        crate::auction::plan::BidderId::from_str("exampleBidder").expect("should parse bidder"),
        BidderRouteConfig {
            provider: ProviderId::from_str("fictional-provider").expect("should parse provider"),
        },
    );
    let plan = AuctionPlan::compile(raw).expect("should compile PBS plan");
    let mut common = canonical_parity_auction_request();
    common.slots[0].bidders = HashMap::from([(
        "exampleBidder".to_string(),
        json!({"placement": "fictional-placement"}),
    )]);
    let inbound = Request::builder()
        .uri("https://publisher.example/auction")
        .header(
            header::REFERER,
            "https://referrer.example/story?fictional=1",
        )
        .header(header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
        .header("dnt", "1")
        .body(EdgeBody::empty())
        .expect("should build inbound request");
    let routed = route_auction(common, &inbound, &plan, None);
    let request = match build_request(
        &routed.inputs()[0],
        &routed,
        &plan.providers()[0],
        321,
        &finalization(None),
    )
    .expect("should build PBS request")
    {
        OpenRtbBuildOutcome::Ready(request) => request,
        OpenRtbBuildOutcome::NoImpressions => panic!("should retain impression"),
    };
    assert_eq!(
        serde_json::to_string(&request).expect("should serialize PBS driver request"),
        r#"{"id":"fictional-auction","imp":[{"id":"fictional-slot","banner":{"format":[{"w":300,"h":250},{"w":728,"h":90}]},"tagid":"fictional-slot","bidfloor":1.0,"bidfloorcur":"USD","secure":1,"ext":{"prebid":{"bidder":{"exampleBidder":{"placement":"fictional-placement"}}}}}],"site":{"domain":"publisher.example","page":"https://publisher.example/article","ref":"https://referrer.example/story?fictional=1","publisher":{"domain":"publisher.example"}},"device":{"geo":{"lat":12.34,"lon":56.78,"type":2,"country":"US","region":"CA","metro":"501","city":"Example City"},"dnt":1,"ua":"Fictional Browser","ip":"192.0.2.10","language":"en"},"user":{"id":"fictional-user","consent":"fictional-tcf","eids":[{"source":"identity.example","uids":[{"id":"fictional-uid","atype":1}]}],"ext":{"ConsentedProvidersSettings":{"consented_providers":"fictional-ac"},"consent":"fictional-tcf"}},"tmax":321,"cur":["USD"],"regs":{"gdpr":1,"us_privacy":"1YNN","gpp":"fictional-gpp","gpp_sid":[2,6],"ext":{"gdpr":1,"gpp":"fictional-gpp","gpp_sid":[2,6],"us_privacy":"1YNN"}},"ext":{"prebid":{},"trusted_server":{"request_host":"publisher.example","request_scheme":"https"}}}"#,
        "should preserve PBS parity differences"
    );
}

#[test]
fn aps_inventory_identity_and_page_fallback_preserve_legacy_policy() {
    let mut request = canonical_parity_auction_request();
    request.publisher.domain = "deployment.example".to_string();
    request.publisher.page_url =
        Some("https://deployment.example/news/story?edition=fictional#section".to_string());
    let built = build_with_request(
        "aps",
        json!({
            "account_id": "example-account-id",
            "inventory_domain": "publisher.example",
            "inventory_page_origin": "https://www.publisher.example"
        }),
        request,
        None,
    );
    let site = built.site.expect("should include APS site");
    assert_eq!(site.domain.as_deref(), Some("publisher.example"));
    assert_eq!(
        site.page.as_deref(),
        Some("https://www.publisher.example/news/story?edition=fictional")
    );
    assert_eq!(
        site.publisher
            .and_then(|publisher| publisher.domain)
            .as_deref(),
        Some("publisher.example")
    );

    for unsafe_page in [
        "https://user:password@publisher.example/private",
        "data:text/html,fictional",
    ] {
        let mut request = canonical_parity_auction_request();
        request.publisher.page_url = Some(unsafe_page.to_string());
        let built = build_with_request(
            "aps",
            json!({"account_id":"example-account-id"}),
            request,
            None,
        );
        assert_eq!(
            built.site.and_then(|site| site.page).as_deref(),
            Some("https://publisher.example"),
            "unsafe page should fall back to publisher domain"
        );
    }
}

#[test]
fn aps_driver_exact_golden_preserves_profile_policy() {
    let request = build("aps", json!({"account_id": "example-account-id"}), None);
    assert_eq!(
        serde_json::to_string(&request).expect("should serialize APS driver request"),
        r#"{"id":"fictional-auction","imp":[{"id":"fictional-slot","banner":{"format":[{"w":300,"h":250},{"w":728,"h":90}],"w":300,"h":250,"topframe":0},"bidfloor":1.0,"bidfloorcur":"USD","secure":1}],"site":{"domain":"publisher.example","page":"https://publisher.example/article","publisher":{"domain":"publisher.example"}},"device":{"geo":{"type":2,"country":"US","region":"CA","metro":"501","city":"Example City"},"dnt":1,"ua":"Fictional Browser","ip":"192.0.2.10","language":"en"},"user":{"id":"fictional-user","consent":"fictional-tcf","eids":[{"source":"identity.example","uids":[{"id":"fictional-uid","atype":1}]}],"ext":{"consent":"fictional-tcf","eids":[{"source":"identity.example","uids":[{"atype":1,"id":"fictional-uid"}]}]}},"tmax":321,"cur":["USD"],"regs":{"gdpr":1,"us_privacy":"1YNN","gpp":"fictional-gpp","gpp_sid":[2,6],"ext":{"gdpr":1,"gpp":"fictional-gpp","gpp_sid":[2,6],"us_privacy":"1YNN"}},"ext":{"account":"example-account-id","sdk":{"source":"prebid","version":"2.2.0"}}}"#,
        "should preserve APS parity differences"
    );
}

#[test]
fn signing_finalization_is_after_profiles_and_asserts_every_owned_key() {
    let signer = deterministic_signer();
    for (profile, config) in [
        ("standard", json!({"request_ext": {"fictional": true}})),
        ("prebid-server", json!({})),
        ("aps", json!({"account_id": "example-account-id"})),
    ] {
        let unsigned = serde_json::to_value(build(profile, config.clone(), None))
            .expect("should serialize unsigned request");
        let unsigned_ts = unsigned["ext"].get("trusted_server");
        if profile == "prebid-server" {
            assert_eq!(
                unsigned_ts,
                Some(&json!({"request_host": "publisher.example", "request_scheme": "https"})),
                "should retain only PBS host and scheme when unsigned"
            );
        } else {
            assert!(
                unsigned_ts.is_none(),
                "should omit unsigned non-PBS extension"
            );
        }

        let signed = serde_json::to_value(build(profile, config, Some(&signer)))
            .expect("should serialize signed request");
        let extension = &signed["ext"]["trusted_server"];
        assert_eq!(extension["version"], "1.1", "should set signing version");
        assert_eq!(extension["kid"], "fictional-kid", "should set key ID");
        assert_eq!(
            extension["request_host"], "publisher.example",
            "should set host"
        );
        assert_eq!(extension["request_scheme"], "https", "should set scheme");
        assert_eq!(
            extension["ts"], 1_706_900_000_u64,
            "should set explicit time"
        );
        assert!(
            extension["signature"]
                .as_str()
                .is_some_and(|value| !value.is_empty()),
            "should set signature"
        );
    }
}

#[test]
fn signed_profiles_and_unsigned_standard_have_exact_full_goldens() {
    let signer = deterministic_signer();
    let cases = [
        (
            "standard",
            json!({"request_ext": {"fictional": true}}),
            r#"{"id":"fictional-auction","imp":[{"id":"fictional-slot","banner":{"format":[{"w":300,"h":250},{"w":728,"h":90}]},"bidfloor":1.0,"bidfloorcur":"USD","secure":1}],"site":{"domain":"publisher.example","page":"https://publisher.example/article","publisher":{"domain":"publisher.example"}},"device":{"geo":{"type":2,"country":"US","region":"CA","metro":"501","city":"Example City"},"dnt":1,"ua":"Fictional Browser","ip":"192.0.2.10","language":"en"},"user":{"id":"fictional-user","consent":"fictional-tcf","eids":[{"source":"identity.example","uids":[{"id":"fictional-uid","atype":1}]}],"ext":{"consent":"fictional-tcf"}},"tmax":321,"cur":["USD"],"regs":{"gdpr":1,"us_privacy":"1YNN","gpp":"fictional-gpp","gpp_sid":[2,6],"ext":{"gdpr":1,"gpp":"fictional-gpp","gpp_sid":[2,6],"us_privacy":"1YNN"}},"ext":{"fictional":true,"trusted_server":{"kid":"fictional-kid","request_host":"publisher.example","request_scheme":"https","signature":"LU_JUIA1BT80ShZNjSa4PIF5T-uMjEeodwKrV_6bXgh0hi1SYVtCKn9g_DTW62krmjCOFgoFYPHsu6L0nAcuDg","ts":1706900000,"version":"1.1"}}}"#,
        ),
        (
            "prebid-server",
            json!({}),
            r#"{"id":"fictional-auction","imp":[{"id":"fictional-slot","banner":{"format":[{"w":300,"h":250},{"w":728,"h":90}]},"tagid":"fictional-slot","bidfloor":1.0,"bidfloorcur":"USD","secure":1,"ext":{"prebid":{"bidder":{"exampleBidder":{"placement":"fictional-placement"}}}}}],"site":{"domain":"publisher.example","page":"https://publisher.example/article","ref":"https://referrer.example/story?fictional=1","publisher":{"domain":"publisher.example"}},"device":{"geo":{"lat":12.34,"lon":56.78,"type":2,"country":"US","region":"CA","metro":"501","city":"Example City"},"dnt":1,"ua":"Fictional Browser","ip":"192.0.2.10","language":"en"},"user":{"id":"fictional-user","consent":"fictional-tcf","eids":[{"source":"identity.example","uids":[{"id":"fictional-uid","atype":1}]}],"ext":{"ConsentedProvidersSettings":{"consented_providers":"fictional-ac"},"consent":"fictional-tcf"}},"tmax":321,"cur":["USD"],"regs":{"gdpr":1,"us_privacy":"1YNN","gpp":"fictional-gpp","gpp_sid":[2,6],"ext":{"gdpr":1,"gpp":"fictional-gpp","gpp_sid":[2,6],"us_privacy":"1YNN"}},"ext":{"prebid":{},"trusted_server":{"kid":"fictional-kid","request_host":"publisher.example","request_scheme":"https","signature":"LU_JUIA1BT80ShZNjSa4PIF5T-uMjEeodwKrV_6bXgh0hi1SYVtCKn9g_DTW62krmjCOFgoFYPHsu6L0nAcuDg","ts":1706900000,"version":"1.1"}}}"#,
        ),
        (
            "aps",
            json!({"account_id": "example-account-id"}),
            r#"{"id":"fictional-auction","imp":[{"id":"fictional-slot","banner":{"format":[{"w":300,"h":250},{"w":728,"h":90}],"w":300,"h":250,"topframe":0},"bidfloor":1.0,"bidfloorcur":"USD","secure":1}],"site":{"domain":"publisher.example","page":"https://publisher.example/article","publisher":{"domain":"publisher.example"}},"device":{"geo":{"type":2,"country":"US","region":"CA","metro":"501","city":"Example City"},"dnt":1,"ua":"Fictional Browser","ip":"192.0.2.10","language":"en"},"user":{"id":"fictional-user","consent":"fictional-tcf","eids":[{"source":"identity.example","uids":[{"id":"fictional-uid","atype":1}]}],"ext":{"consent":"fictional-tcf","eids":[{"source":"identity.example","uids":[{"atype":1,"id":"fictional-uid"}]}]}},"tmax":321,"cur":["USD"],"regs":{"gdpr":1,"us_privacy":"1YNN","gpp":"fictional-gpp","gpp_sid":[2,6],"ext":{"gdpr":1,"gpp":"fictional-gpp","gpp_sid":[2,6],"us_privacy":"1YNN"}},"ext":{"account":"example-account-id","sdk":{"source":"prebid","version":"2.2.0"},"trusted_server":{"kid":"fictional-kid","request_host":"publisher.example","request_scheme":"https","signature":"LU_JUIA1BT80ShZNjSa4PIF5T-uMjEeodwKrV_6bXgh0hi1SYVtCKn9g_DTW62krmjCOFgoFYPHsu6L0nAcuDg","ts":1706900000,"version":"1.1"}}}"#,
        ),
    ];
    for (profile, config, expected) in cases {
        assert_eq!(
            serde_json::to_string(&build(profile, config, Some(&signer)))
                .expect("should serialize signed request"),
            expected,
            "{profile} signed wire fixture should stay exact"
        );
    }

    assert_eq!(
        serde_json::to_string(&build(
            "standard",
            json!({"request_ext": {"fictional": true}}),
            None,
        ))
        .expect("should serialize unsigned standard request"),
        r#"{"id":"fictional-auction","imp":[{"id":"fictional-slot","banner":{"format":[{"w":300,"h":250},{"w":728,"h":90}]},"bidfloor":1.0,"bidfloorcur":"USD","secure":1}],"site":{"domain":"publisher.example","page":"https://publisher.example/article","publisher":{"domain":"publisher.example"}},"device":{"geo":{"type":2,"country":"US","region":"CA","metro":"501","city":"Example City"},"dnt":1,"ua":"Fictional Browser","ip":"192.0.2.10","language":"en"},"user":{"id":"fictional-user","consent":"fictional-tcf","eids":[{"source":"identity.example","uids":[{"id":"fictional-uid","atype":1}]}],"ext":{"consent":"fictional-tcf"}},"tmax":321,"cur":["USD"],"regs":{"gdpr":1,"us_privacy":"1YNN","gpp":"fictional-gpp","gpp_sid":[2,6],"ext":{"gdpr":1,"gpp":"fictional-gpp","gpp_sid":[2,6],"us_privacy":"1YNN"}},"ext":{"fictional":true}}"#,
        "unsigned standard wire fixture should stay exact"
    );
}

#[test]
fn every_profile_writes_eids_to_openrtb_26_user_eids() {
    let expected =
        [json!({"source": "identity.example", "uids": [{"id": "fictional-uid", "atype": 1}]})];
    for (profile, profile_config) in [("standard", json!({})), ("prebid-server", json!({}))] {
        let request = build(profile, profile_config, None);

        let value = serde_json::to_value(request).expect("should serialize request");

        assert_eq!(
            user_eids(&value, profile),
            expected,
            "{profile} should carry the routed EIDs only in user.eids"
        );
    }

    let request = build("aps", json!({"account_id": "example-account-id"}), None);

    let value = serde_json::to_value(request).expect("should serialize request");

    assert_eq!(
        aps_user_eids(&value, "aps"),
        expected,
        "aps should carry the routed EIDs in user.eids and user.ext.eids"
    );
}

#[test]
fn every_profile_omits_both_eid_fields_without_eids() {
    for (profile, profile_config) in [
        ("standard", json!({})),
        ("prebid-server", json!({})),
        ("aps", json!({"account_id": "example-account-id"})),
    ] {
        let mut common = canonical_parity_auction_request();
        common.user.eids = None;
        let request = build_with_request(profile, profile_config, common, None);

        let value = serde_json::to_value(request).expect("should serialize request");

        assert_no_user_eids(&value, profile);
    }
}

#[test]
fn standard_static_extensions_have_no_invented_bidder_param_location() {
    let request = build(
        "standard",
        json!({
            "request_ext": {"fictional_request": {"enabled": true}},
            "imp_ext": {"fictional_imp": "value"}
        }),
        None,
    );
    let value = serde_json::to_value(request).expect("should serialize request");
    assert_eq!(value["ext"]["fictional_request"]["enabled"], true);
    assert_eq!(value["imp"][0]["ext"]["fictional_imp"], "value");
    assert!(
        !value.to_string().contains("exampleBidder"),
        "standard profile must not invent bidder params placement"
    );
}

#[test]
fn defensive_no_impression_outcome_does_not_build_transportable_request() {
    let (plan, mut routed) = routed("standard", json!({}));
    let mut common = routed.inputs()[0].common_request().clone();
    common.slots = vec![AdSlot {
        id: "video-only".to_string(),
        formats: vec![AdFormat {
            media_type: MediaType::Video,
            width: 640,
            height: 480,
        }],
        floor_price: None,
        targeting: HashMap::new(),
        bidders: HashMap::new(),
    }];
    let inbound = Request::builder()
        .uri("https://publisher.example/auction")
        .body(EdgeBody::empty())
        .expect("should build inbound request");
    routed = route_auction(common, &inbound, &plan, None);
    assert!(
        routed.inputs().is_empty(),
        "should omit provider input before build"
    );
}

fn standard_fixture_with_formats(
    formats: Vec<AdFormat>,
) -> (AuctionPlan, RoutedAuction, OpenRtbRequest) {
    let mut raw = config(
        "standard",
        json!({"request_ext": {"fixture": true}, "imp_ext": {"slot_fixture": true}}),
    );
    raw.providers
        .get_mut(&ProviderId::from_str("fictional-provider").expect("should parse provider"))
        .expect("should find provider")
        .routing = RoutingMode::Explicit;
    raw.bidders.insert(
        crate::auction::plan::BidderId::from_str("exampleBidder").expect("should parse bidder"),
        BidderRouteConfig {
            provider: ProviderId::from_str("fictional-provider").expect("should parse provider"),
        },
    );
    let plan = AuctionPlan::compile(raw).expect("should compile standard fixture plan");
    let inbound = Request::builder()
        .uri("https://publisher.example/auction")
        .body(EdgeBody::empty())
        .expect("should build inbound request");
    let mut auction_request = canonical_parity_auction_request();
    auction_request.slots[0].formats = formats;
    let routed = route_auction(auction_request, &inbound, &plan, None);
    let request = match build_request(
        &routed.inputs()[0],
        &routed,
        &plan.providers()[0],
        321,
        &finalization(None),
    )
    .expect("should build standard fixture request")
    {
        OpenRtbBuildOutcome::Ready(request) => request,
        OpenRtbBuildOutcome::NoImpressions => panic!("should retain impression"),
    };
    (plan, routed, request)
}

fn standard_fixture() -> (AuctionPlan, RoutedAuction, OpenRtbRequest) {
    standard_fixture_with_formats(vec![AdFormat {
        media_type: MediaType::Banner,
        width: 300,
        height: 250,
    }])
}

#[test]
fn standard_response_extraction_isolates_malformed_siblings_and_ignores_response_id() {
    let (_plan, routed, _request) = standard_fixture();
    let response = extract_standard_response(
        "fictional-provider",
        &routed.inputs()[0],
        &json!({
            "id": "informational-mismatch",
            "seatbid": [{"seat": "fictional-seat", "bid": [
                {"id": "good", "impid": "fictional-slot", "price": 1.5, "adm": "<div>ok</div>", "w": 300, "h": 250},
                {"id": "bad", "impid": "fictional-slot", "price": "bad", "adm": "<div>bad</div>", "w": 300, "h": 250}
            ]}]
        }),
        9,
    );
    assert_eq!(response.status, BidStatus::Success);
    assert_eq!(response.bids.len(), 1, "should isolate malformed sibling");
    assert_eq!(
        response.bids[0].returned_seat.as_deref(),
        Some("fictional-seat")
    );
}

#[test]
fn standard_response_currency_accepts_omitted_and_usd_but_rejects_other_or_malformed_values() {
    let (_plan, routed, _request) = standard_fixture();
    let bid = json!({"seatbid": [{"seat": "seat", "bid": [
        {"id":"good","impid":"fictional-slot","price":1.0,"adm":"ok","w":300,"h":250}
    ]}]});

    for currency in [None, Some(json!("USD")), Some(json!("usd"))] {
        let mut value = bid.clone();
        if let Some(currency) = currency {
            value["cur"] = currency;
        }
        let response =
            extract_standard_response("fictional-provider", &routed.inputs()[0], &value, 0);
        assert_eq!(
            response.status,
            BidStatus::Success,
            "should accept omitted or USD currency"
        );
        assert_eq!(response.bids[0].currency, "USD");
    }

    let mut eur = bid.clone();
    eur["cur"] = json!("EUR");
    let response = extract_standard_response("fictional-provider", &routed.inputs()[0], &eur, 0);
    assert_eq!(response.status, BidStatus::NoBid);
    assert_eq!(response.metadata["unsupported_currency"], "EUR");

    let mut malformed = bid;
    malformed["cur"] = json!(["USD"]);
    let response =
        extract_standard_response("fictional-provider", &routed.inputs()[0], &malformed, 0);
    assert_eq!(response.status, BidStatus::Error);
    assert_eq!(response.metadata["error_type"], "parse_response");
}

#[test]
fn standard_response_rejects_unknown_impressions_and_dimensions_but_keeps_siblings() {
    let (_plan, routed, _request) = standard_fixture();
    let response = extract_standard_response(
        "fictional-provider",
        &routed.inputs()[0],
        &json!({"seatbid": [{"seat": "seat", "bid": [
            {"id":"good","impid":"fictional-slot","price":1.0,"adm":"ok","w":300,"h":250},
            {"id":"unknown","impid":"unknown-slot","price":2.0,"adm":"bad","w":300,"h":250},
            {"id":"dimension","impid":"fictional-slot","price":3.0,"adm":"bad","w":320,"h":50}
        ]}]}),
        0,
    );
    assert_eq!(response.status, BidStatus::Success);
    assert_eq!(response.bids.len(), 1);
    assert_eq!(response.bids[0].bid_id.as_deref(), Some("good"));
    assert_eq!(
        response.metadata["response_admission"]["rejected_bid_count"],
        2
    );
    assert_eq!(
        response.metadata["response_admission"]["rejection_reasons"]["unrequested_impression"],
        1
    );
    assert_eq!(
        response.metadata["response_admission"]["rejection_reasons"]["dimension_mismatch"],
        1
    );
}

#[test]
fn standard_response_infers_only_unambiguous_missing_dimensions() {
    let (_plan, routed, _request) = standard_fixture();
    let inferred = extract_standard_response(
        "fictional-provider",
        &routed.inputs()[0],
        &json!({"seatbid": [{"bid": [
            {"id":"inferred","impid":"fictional-slot","price":1.0,"adm":"ok"}
        ]}]}),
        0,
    );
    assert_eq!(inferred.status, BidStatus::Success);
    assert_eq!(inferred.bids[0].width, 300);
    assert_eq!(inferred.bids[0].height, 250);

    let formats = vec![
        AdFormat {
            media_type: MediaType::Banner,
            width: 300,
            height: 250,
        },
        AdFormat {
            media_type: MediaType::Banner,
            width: 320,
            height: 50,
        },
    ];
    let (_plan, routed, _request) = standard_fixture_with_formats(formats);
    let ambiguous = extract_standard_response(
        "fictional-provider",
        &routed.inputs()[0],
        &json!({"seatbid": [{"bid": [
            {"id":"ambiguous","impid":"fictional-slot","price":1.0,"adm":"ok"}
        ]}]}),
        0,
    );
    assert_eq!(ambiguous.status, BidStatus::NoBid);
    assert_eq!(
        ambiguous.metadata["response_admission"]["rejected_bid_count"],
        1
    );
    assert_eq!(
        ambiguous.metadata["response_admission"]["rejection_reasons"]["ambiguous_dimensions"],
        1
    );
}

#[test]
fn standard_response_infers_dimensions_from_partial_unique_matches() {
    let formats = vec![
        AdFormat {
            media_type: MediaType::Banner,
            width: 300,
            height: 250,
        },
        AdFormat {
            media_type: MediaType::Banner,
            width: 320,
            height: 50,
        },
    ];
    let (_plan, routed, _request) = standard_fixture_with_formats(formats);

    let response = extract_standard_response(
        "fictional-provider",
        &routed.inputs()[0],
        &json!({"seatbid": [{"bid": [
            {"id":"width-only","impid":"fictional-slot","price":1.0,"adm":"width","w":300},
            {"id":"height-only","impid":"fictional-slot","price":2.0,"adm":"height","h":50}
        ]}]}),
        0,
    );

    assert_eq!(
        response.status,
        BidStatus::Success,
        "should admit both bids"
    );
    assert_eq!(response.bids.len(), 2, "should retain both unique matches");
    assert_eq!(
        (response.bids[0].width, response.bids[0].height),
        (300, 250),
        "should infer height from a unique width"
    );
    assert_eq!(
        (response.bids[1].width, response.bids[1].height),
        (320, 50),
        "should infer width from a unique height"
    );
}

#[test]
fn standard_response_accepts_null_and_integral_float_dimensions() {
    let (_plan, routed, _request) = standard_fixture();

    let response = extract_standard_response(
        "fictional-provider",
        &routed.inputs()[0],
        &json!({"seatbid": [{"bid": [
            {"id":"null","impid":"fictional-slot","price":1.0,"adm":"null","w":null,"h":null},
            {"id":"integral-float","impid":"fictional-slot","price":2.0,"adm":"float","w":300.0,"h":250.0}
        ]}]}),
        0,
    );

    assert_eq!(
        response.status,
        BidStatus::Success,
        "should admit both bids"
    );
    assert_eq!(
        response.bids.len(),
        2,
        "should retain both tolerated shapes"
    );
    assert!(
        response
            .bids
            .iter()
            .all(|bid| (bid.width, bid.height) == (300, 250)),
        "should resolve both bids to the requested format"
    );
}

#[test]
fn standard_response_rejects_partial_dimension_mismatch_and_ambiguity() {
    let formats = vec![
        AdFormat {
            media_type: MediaType::Banner,
            width: 300,
            height: 250,
        },
        AdFormat {
            media_type: MediaType::Banner,
            width: 300,
            height: 600,
        },
        AdFormat {
            media_type: MediaType::Banner,
            width: 320,
            height: 50,
        },
    ];
    let (_plan, routed, _request) = standard_fixture_with_formats(formats);

    let response = extract_standard_response(
        "fictional-provider",
        &routed.inputs()[0],
        &json!({"seatbid": [{"bid": [
            {"id":"ambiguous","impid":"fictional-slot","price":1.0,"adm":"ambiguous","w":300},
            {"id":"mismatch","impid":"fictional-slot","price":2.0,"adm":"mismatch","w":999}
        ]}]}),
        0,
    );

    assert_eq!(
        response.status,
        BidStatus::NoBid,
        "should reject both partial dimensions"
    );
    assert_eq!(
        response.metadata["response_admission"]["rejection_reasons"]["ambiguous_dimensions"], 1,
        "should report the width matching multiple formats"
    );
    assert_eq!(
        response.metadata["response_admission"]["rejection_reasons"]["dimension_mismatch"], 1,
        "should report the width matching no formats"
    );
}

#[test]
fn standard_response_rejects_invalid_numeric_dimension_shapes() {
    let (_plan, routed, _request) = standard_fixture();

    let response = extract_standard_response(
        "fictional-provider",
        &routed.inputs()[0],
        &json!({"seatbid": [{"bid": [
            {"id":"fractional","impid":"fictional-slot","price":1.0,"adm":"bad","w":300.5},
            {"id":"zero","impid":"fictional-slot","price":1.0,"adm":"bad","w":0},
            {"id":"negative","impid":"fictional-slot","price":1.0,"adm":"bad","w":-1},
            {"id":"large","impid":"fictional-slot","price":1.0,"adm":"bad","w":4294967296.0},
            {"id":"string","impid":"fictional-slot","price":1.0,"adm":"bad","w":"300"}
        ]}]}),
        0,
    );

    assert_eq!(
        response.status,
        BidStatus::NoBid,
        "should reject all invalid numeric shapes"
    );
    assert_eq!(
        response.metadata["response_admission"]["rejected_bid_count"], 5,
        "should report every invalid bid"
    );
    assert_eq!(
        response.metadata["response_admission"]["rejection_reasons"]["invalid_bid"], 5,
        "should classify every invalid dimension as an invalid bid"
    );
}

#[test]
fn notification_suppression_matrix_uses_only_exact_valid_returned_seat() {
    let (_plan, routed, _request) = standard_fixture();
    let response = extract_standard_response(
        "fictional-provider",
        &routed.inputs()[0],
        &json!({"seatbid": [
            {"seat": "exact", "bid": [{"id":"exact","impid":"fictional-slot","price":1.0,"adm":"ok","w":300,"h":250,"nurl":"https://n.example","burl":"https://b.example"}]},
            {"seat": "Exact", "bid": [{"id":"case","impid":"fictional-slot","price":1.0,"adm":"ok","w":300,"h":250,"nurl":"https://n.example","burl":"https://b.example"}]},
            {"bid": [{"id":"missing","impid":"fictional-slot","price":1.0,"adm":"ok","w":300,"h":250,"nurl":"https://n.example","burl":"https://b.example"}]},
            {"seat": 7, "bid": [{"id":"nonstring","impid":"fictional-slot","price":1.0,"adm":"ok","w":300,"h":250,"nurl":"https://n.example","burl":"https://b.example"}]}
        ]}),
        0,
    );
    let mut exact = response.bids.clone();
    apply_notification_policy(
        &mut exact,
        &NotificationPolicy {
            suppress_all: false,
            suppress_seats: BTreeSet::from(["exact".to_string(), "unknown".to_string()]),
        },
    );
    assert!(exact[0].nurl.is_none(), "should suppress exact seat");
    assert!(exact[1].nurl.is_some(), "matching should be case-sensitive");
    assert!(exact[2].nurl.is_some(), "missing seat must not match");
    assert!(exact[3].nurl.is_some(), "non-string seat must not match");
    assert_eq!(exact[2].bidder, "unknown");
    assert_eq!(exact[3].bidder, "unknown");

    let mut all = response.bids;
    apply_notification_policy(
        &mut all,
        &NotificationPolicy {
            suppress_all: true,
            suppress_seats: BTreeSet::new(),
        },
    );
    assert!(
        all.iter()
            .all(|bid| bid.nurl.is_none() && bid.burl.is_none()),
        "suppress_all should remove every notification"
    );
}

/// Builds, sends, and parses one request through the real provider and a scripted client.
///
/// The client answers the provider's endpoint with `reply`, and the parsed response comes
/// back with the client so the test can read what was sent.
async fn execute_through_provider(
    plan: &AuctionPlan,
    routed: &RoutedAuction,
    reply: ScriptedReply,
) -> (AuctionResponse, ScriptedHttpClient) {
    execute_through_provider_with(plan, routed, reply, ScriptedHttpClient::http_client).await
}

/// [`execute_through_provider`] through the facade `facade` builds over the scripted client.
async fn execute_through_provider_with(
    plan: &AuctionPlan,
    routed: &RoutedAuction,
    reply: ScriptedReply,
    facade: impl FnOnce(&ScriptedHttpClient) -> edgezero_core::outbound::HttpClient,
) -> (AuctionResponse, ScriptedHttpClient) {
    let provider_plan = plan.providers()[0].clone();
    let provider = GenericOpenRtbProvider::new(provider_plan.clone());
    let client = ScriptedHttpClient::new(&TestClock::new());
    client.respond_to(Method::POST, provider_plan.endpoint.as_str(), reply);
    let ProviderRequestOutcome::Ready {
        request,
        parse_state,
    } = provider
        .request_bids_routed(&routed.inputs()[0], routed, 321, None)
        .expect("should build one provider request")
    else {
        panic!("should build an unsent provider request");
    };
    let response = facade(&client)
        .send(request)
        .await
        .expect("should answer the provider request");
    let parsed = provider
        .parse_response_with_state(response, 0, parse_state.as_deref())
        .await
        .expect("should parse the provider response");
    (parsed, client)
}

/// The standard fixture plan with its provider's `mtls` set to `mtls`.
fn standard_fixture_with_mtls(mtls: bool) -> (AuctionPlan, RoutedAuction) {
    let (plan, _routed, _request) = standard_fixture();
    let mut raw = config(
        "standard",
        json!({"request_ext": {"fixture": true}, "imp_ext": {"slot_fixture": true}}),
    );
    let provider_id = ProviderId::from_str("fictional-provider").expect("should parse provider");
    let provider = raw
        .providers
        .get_mut(&provider_id)
        .expect("should find provider");
    provider.routing = RoutingMode::Explicit;
    provider.mtls = mtls;
    raw.bidders.insert(
        crate::auction::plan::BidderId::from_str("exampleBidder").expect("should parse bidder"),
        BidderRouteConfig {
            provider: provider_id,
        },
    );
    let secured = AuctionPlan::compile(raw).expect("should compile the mtls fixture plan");
    assert_eq!(
        secured.providers()[0].endpoint,
        plan.providers()[0].endpoint,
        "should differ from the standard fixture only in mtls"
    );
    let inbound = Request::builder()
        .uri("https://publisher.example/auction")
        .body(EdgeBody::empty())
        .expect("should build inbound request");
    let routed = route_auction(canonical_parity_auction_request(), &inbound, &secured, None);
    (secured, routed)
}

fn bid_reply() -> ScriptedReply {
    ScriptedReply::status(StatusCode::OK).body(
        serde_json::to_vec(&json!({"seatbid":[{"seat":"fictional-seat","bid":[
            {"id":"good","impid":"fictional-slot","price":1.25,"adm":"<div>fictional</div>","w":300,"h":250}
        ]}]}))
        .expect("should serialize response"),
    )
}

#[test]
fn mtls_provider_presents_the_auction_identity_and_changes_nothing_else() {
    futures::executor::block_on(async {
        let (plain_plan, plain_routed) = standard_fixture_with_mtls(false);
        let (plain, plain_client) = execute_through_provider_with(
            &plain_plan,
            &plain_routed,
            bid_reply(),
            ScriptedHttpClient::http_client_with_manifest_identities,
        )
        .await;
        let (secured_plan, secured_routed) = standard_fixture_with_mtls(true);
        let (secured, secured_client) = execute_through_provider_with(
            &secured_plan,
            &secured_routed,
            bid_reply(),
            ScriptedHttpClient::http_client_with_manifest_identities,
        )
        .await;

        let plain_sent = plain_client.requests();
        let secured_sent = secured_client.requests();
        assert_eq!(
            (plain_sent.len(), secured_sent.len()),
            (1, 1),
            "should send one request each"
        );
        assert_eq!(
            plain_sent[0].client_identity, None,
            "should present no identity without mtls"
        );
        assert_eq!(
            secured_sent[0].client_identity.as_deref(),
            Some(crate::auction::plan::MtlsSlot::Blue.identity_name()),
            "should present the auction identity with mtls"
        );
        let (plain_request, secured_request) = (&plain_sent[0], &secured_sent[0]);
        assert_eq!(
            (
                &secured_request.method,
                &secured_request.uri,
                &secured_request.headers,
                &secured_request.body,
                &secured_request.timeout,
                &secured_request.cache_policy,
                &secured_request.max_decoded_response_bytes,
            ),
            (
                &plain_request.method,
                &plain_request.uri,
                &plain_request.headers,
                &plain_request.body,
                &plain_request.timeout,
                &plain_request.cache_policy,
                &plain_request.max_decoded_response_bytes,
            ),
            "should change nothing else about the request"
        );
        assert_eq!(
            (
                &secured.status,
                secured.bids.len(),
                secured.provider.as_str()
            ),
            (&plain.status, plain.bids.len(), plain.provider.as_str()),
            "should parse and attribute the response as without mtls"
        );
        assert_eq!(secured.status, BidStatus::Success);
    });
}

#[test]
fn standard_provider_covers_bid_no_bid_malformed_unused_and_redirect() {
    futures::executor::block_on(async {
        let (plan, routed, _request) = standard_fixture();
        let endpoint = plan.providers()[0].endpoint.as_str().to_owned();
        let (response, client) = execute_through_provider(
            &plan,
            &routed,
            ScriptedReply::status(StatusCode::OK).body(
                serde_json::to_vec(&json!({"id":"mismatch","seatbid":[{"seat":"fictional-seat","bid":[
                    {"id":"good","impid":"fictional-slot","price":1.25,"adm":"<div>fictional</div>","w":300,"h":250},
                    {"id":"bad","impid":"fictional-slot","price":null,"adm":"bad","w":300,"h":250}
                ]}]})).expect("should serialize response"),
            ),
        )
        .await;
        assert_eq!(response.status, BidStatus::Success);
        assert_eq!(response.bids.len(), 1, "should isolate malformed sibling");
        assert_eq!(
            response.metadata["routing"]["unused_bidder_params_count"],
            1
        );
        let sent = client.requests();
        assert_eq!(
            sent.iter()
                .map(|request| request.uri.to_string())
                .collect::<Vec<_>>(),
            vec![endpoint.clone()]
        );
        assert!(
            !sent[0].headers.contains_key(header::AUTHORIZATION),
            "should add no authentication"
        );
        let body: Value =
            serde_json::from_slice(&sent[0].body).expect("should parse recorded body");
        assert_eq!(body["ext"]["fixture"], true, "should send static extension");

        let (response, _client) = execute_through_provider(
            &plan,
            &routed,
            ScriptedReply::status(StatusCode::NO_CONTENT),
        )
        .await;
        assert_eq!(response.status, BidStatus::NoBid);

        let (response, _client) = execute_through_provider(
            &plan,
            &routed,
            ScriptedReply::status(StatusCode::OK).body("not-json"),
        )
        .await;
        assert_eq!(response.status, BidStatus::Error);
        assert_eq!(response.metadata["error_type"], "parse_response");

        let (response, redirect) = execute_through_provider(
            &plan,
            &routed,
            ScriptedReply::status(StatusCode::FOUND)
                .header("location", "https://redirect.example.test/openrtb"),
        )
        .await;
        assert_eq!(response.status, BidStatus::Error);
        assert_eq!(response.metadata["error_type"], "http_status");
        assert_eq!(response.metadata["http_status"], 302);
        let sent = redirect.requests();
        assert_eq!(
            sent.iter()
                .map(|request| request.uri.to_string())
                .collect::<Vec<_>>(),
            vec![endpoint],
            "a 3xx Location must not trigger a second HTTP request"
        );
        assert_eq!(
            sent[0].host_authority, "exchange.example.test",
            "should send the request to the provider's own authority"
        );
    });
}

#[test]
fn prebid_endpoint_normalization_reaches_generic_execution_and_preserves_custom_paths() {
    futures::executor::block_on(async {
        for (configured_endpoint, expected_endpoint) in [
            (
                "https://pbs.example",
                "https://pbs.example/openrtb2/auction",
            ),
            ("https://pbs.example/bid", "https://pbs.example/bid"),
        ] {
            let plan = AuctionPlan::compile(config_with_endpoint(
                "prebid-server",
                json!({}),
                configured_endpoint,
            ))
            .expect("should compile Prebid Server endpoint");
            let inbound = Request::builder()
                .uri("https://publisher.example/auction")
                .body(EdgeBody::empty())
                .expect("should build inbound request");
            let routed = route_auction(canonical_parity_auction_request(), &inbound, &plan, None);

            let (response, client) = execute_through_provider(
                &plan,
                &routed,
                ScriptedReply::status(StatusCode::NO_CONTENT),
            )
            .await;

            let sent = client.requests();
            assert_eq!(sent.len(), 1, "should send exactly one request");
            assert_eq!(
                response.provider, "fictional-provider",
                "should parse the provider response"
            );
            assert_eq!(
                (sent[0].method.as_str(), sent[0].uri.to_string()),
                ("POST", expected_endpoint.to_owned())
            );
            assert_eq!(sent[0].host_authority, "pbs.example");
            let body: Value =
                serde_json::from_slice(&sent[0].body).expect("should parse recorded body");
            assert!(
                !body
                    .as_object()
                    .expect("should serialize an object")
                    .is_empty()
            );
        }
    });
}

#[test]
fn opted_in_http_provider_is_sent_plain_http_on_its_configured_port() {
    futures::executor::block_on(async {
        let mut raw =
            config_with_endpoint("prebid-server", json!({}), "http://pbs.example.com:8000");
        raw.providers
            .values_mut()
            .for_each(|provider| provider.allow_insecure_http = true);
        let plan = AuctionPlan::compile(raw).expect("should compile the opted-in HTTP provider");
        let inbound = Request::builder()
            .uri("https://publisher.example/auction")
            .body(EdgeBody::empty())
            .expect("should build inbound request");
        let routed = route_auction(canonical_parity_auction_request(), &inbound, &plan, None);

        let (_response, client) = execute_through_provider(
            &plan,
            &routed,
            ScriptedReply::status(StatusCode::NO_CONTENT),
        )
        .await;

        let sent = client.requests();
        assert_eq!(sent.len(), 1, "should send exactly one request");
        assert_eq!(
            (
                sent[0].uri.scheme_str(),
                sent[0].uri.port_u16(),
                sent[0].uri.to_string()
            ),
            (
                Some("http"),
                Some(8000),
                "http://pbs.example.com:8000/openrtb2/auction".to_owned()
            ),
            "should target the opted-in provider without TLS on its configured port"
        );
    });
}

#[test]
fn malformed_top_level_standard_response_is_error() {
    let (_plan, routed, _request) = standard_fixture();
    let response =
        extract_standard_response("fictional-provider", &routed.inputs()[0], &json!([]), 0);
    assert_eq!(response.status, BidStatus::Error);
    assert_eq!(response.metadata["error_type"], "parse_response");
}

/// One fictional Permutive fragment for `bidder`'s cohorts.
fn permutive_fragment(cohort: &str) -> Value {
    json!({
        "user": {
            "data": [
                {"name": "permutive.com", "segment": [{"id": cohort}]},
                {"name": "permutive.com", "ext": {"segtax": 600}, "segment": [{"id": "101"}]}
            ],
            "keywords": format!("p_standard={cohort}"),
            "ext": {"data": {"p_standard": [cohort]}}
        },
        "site": {"ext": {"permutive": {"p_standard": [cohort]}}}
    })
}

/// Context carrying both Permutive keys, with fragments for routed and
/// unrouted bidders.
fn permutive_context() -> HashMap<String, crate::auction::context::ContextValue> {
    let parse = |key: &str, value: Value| {
        crate::auction::context::ContextValue::from_keyed_value(key, value)
            .expect("should parse context value")
    };
    HashMap::from([
        (
            "permutive_segments".to_string(),
            parse("permutive_segments", json!(["90000001", "90000002"])),
        ),
        (
            "permutive_bidder_ortb2".to_string(),
            parse(
                "permutive_bidder_ortb2",
                json!({
                    "alphaBidder": permutive_fragment("20000001"),
                    "betaBidder": permutive_fragment("20000002"),
                    "directBidder": permutive_fragment("20000003"),
                    "unroutedBidder": permutive_fragment("20000004")
                }),
            ),
        ),
    ])
}

/// Plan with a Prebid Server provider owning two bidders, a standard provider
/// owning one, and an all-eligible APS provider.
fn permutive_plan() -> AuctionPlan {
    let provider = |profile: &str, routing: RoutingMode, profile_config: Value| ProviderConfig {
        allow_insecure_http: false,
        mtls: false,
        protocol: "openrtb-2.6".to_string(),
        profile: profile.to_string(),
        endpoint: format!("https://{profile}.example.test/openrtb"),
        timeout_ms: Some(321),
        routing,
        notifications: NotificationConfig::default(),
        profile_config,
    };
    let route = |bidder: &str, provider: &str| {
        (
            BidderId::from_str(bidder).expect("should parse bidder"),
            BidderRouteConfig {
                provider: ProviderId::from_str(provider).expect("should parse provider"),
            },
        )
    };
    AuctionPlan::compile(AuctionPlanConfig {
        timeout_ms: 321,
        providers: BTreeMap::from([
            (
                ProviderId::from_str("fictional-aps").expect("should parse provider"),
                provider(
                    "aps",
                    RoutingMode::AllEligible,
                    json!({"account_id": "example-account-id"}),
                ),
            ),
            (
                ProviderId::from_str("fictional-direct").expect("should parse provider"),
                provider("standard", RoutingMode::Explicit, json!({})),
            ),
            (
                ProviderId::from_str("fictional-pbs").expect("should parse provider"),
                provider(
                    "prebid-server",
                    RoutingMode::Explicit,
                    json!({"debug": true}),
                ),
            ),
        ]),
        bidders: BTreeMap::from([
            route("alphaBidder", "fictional-pbs"),
            route("betaBidder", "fictional-pbs"),
            route("directBidder", "fictional-direct"),
        ]),
        mediator: None,
        request_signing: None,
        mtls_slot: Default::default(),
    })
    .expect("should compile Permutive plan")
}

/// Build every provider's request for `bidder_params` and `context`, keyed by
/// provider ID, for a reader who grants TCF Purposes 1 and 4.
fn permutive_bodies(
    bidder_params: &Value,
    context: HashMap<String, crate::auction::context::ContextValue>,
) -> BTreeMap<String, Value> {
    permutive_bodies_with_consent(bidder_params, context, Some(purpose_one_and_four_consent()))
}

/// Build every provider's request for `bidder_params`, `context` and
/// `consent`, keyed by provider ID.
fn permutive_bodies_with_consent(
    bidder_params: &Value,
    context: HashMap<String, crate::auction::context::ContextValue>,
    consent: Option<ConsentContext>,
) -> BTreeMap<String, Value> {
    let plan = permutive_plan();
    let mut request = canonical_parity_auction_request();
    request.slots[0].bidders = HashMap::from([(
        "trustedServer".to_string(),
        json!({"bidderParams": bidder_params}),
    )]);
    request.context = context;
    request.user.consent = consent;
    let inbound = Request::builder()
        .uri("https://publisher.example/auction")
        .body(EdgeBody::empty())
        .expect("should build inbound request");
    let routed = route_auction(request, &inbound, &plan, None);
    routed
        .inputs()
        .iter()
        .map(|input| {
            let provider = plan
                .providers()
                .iter()
                .find(|provider| provider.id == *input.provider_id())
                .expect("should find routed provider");
            let built = match build_request(input, &routed, provider, 321, &finalization(None))
                .expect("should build request")
            {
                OpenRtbBuildOutcome::Ready(request) => request,
                OpenRtbBuildOutcome::NoImpressions => panic!("should retain impression"),
            };
            (
                input.provider_id().to_string(),
                serde_json::to_value(built).expect("should serialize request"),
            )
        })
        .collect()
}

fn all_bidder_params() -> Value {
    json!({
        "alphaBidder": {"placement": "alpha"},
        "betaBidder": {"placement": "beta"},
        "directBidder": {"placement": "direct"}
    })
}

#[test]
fn pbs_bidderconfig_carries_permutive_data_for_routed_bidders_only() {
    let bodies = permutive_bodies(&all_bidder_params(), permutive_context());
    let pbs = &bodies["fictional-pbs"];

    assert_eq!(
        pbs["ext"]["prebid"]["bidderconfig"],
        json!([
            {"bidders": ["alphaBidder"], "config": {"ortb2": permutive_fragment("20000001")}},
            {"bidders": ["betaBidder"], "config": {"ortb2": permutive_fragment("20000002")}}
        ]),
        "should write one entry per routed Prebid Server bidder under its imp bidder name"
    );
    assert_eq!(
        pbs["imp"][0]["ext"]["prebid"]["bidder"],
        json!({"alphaBidder": {"placement": "alpha"}, "betaBidder": {"placement": "beta"}}),
        "should name bidders in bidderconfig as the impressions do"
    );
    assert_eq!(
        (
            &pbs["ext"]["prebid"]["debug"],
            &pbs["ext"]["prebid"]["returnallbidstatus"],
            &pbs["ext"]["trusted_server"]["request_host"],
        ),
        (&json!(true), &json!(true), &json!("publisher.example")),
        "should keep the existing ext.prebid fields and the trusted_server extension"
    );
    let serialized = pbs.to_string();
    for absent in ["directBidder", "unroutedBidder", "20000003", "20000004"] {
        assert!(
            !serialized.contains(absent),
            "should drop data for bidders outside this provider: {absent}"
        );
    }
    for segment in ["90000001", "90000002"] {
        assert!(
            !serialized.contains(segment),
            "should never send permutive_segments to bidders"
        );
    }
}

#[test]
fn pbs_bidderconfig_omits_bidders_absent_from_the_auction() {
    let bodies = permutive_bodies(
        &json!({"alphaBidder": {"placement": "alpha"}}),
        permutive_context(),
    );

    assert_eq!(
        bodies["fictional-pbs"]["ext"]["prebid"]["bidderconfig"],
        json!([{"bidders": ["alphaBidder"], "config": {"ortb2": permutive_fragment("20000001")}}]),
        "should write entries only for bidders this auction routes"
    );
}

#[test]
fn pbs_request_has_no_bidderconfig_without_routed_permutive_data() {
    let without_context = permutive_bodies(&all_bidder_params(), HashMap::new());
    let mut only_segments = permutive_context();
    only_segments.remove("permutive_bidder_ortb2");
    let segments_only = permutive_bodies(&all_bidder_params(), only_segments);
    let unrouted_only = permutive_bodies(
        &all_bidder_params(),
        HashMap::from([(
            "permutive_bidder_ortb2".to_string(),
            crate::auction::context::ContextValue::from_keyed_value(
                "permutive_bidder_ortb2",
                json!({"unroutedBidder": permutive_fragment("20000004")}),
            )
            .expect("should parse context value"),
        )]),
    );

    for (case, bodies) in [
        ("without context", without_context),
        ("with only permutive_segments", segments_only),
        ("with only unrouted bidders", unrouted_only),
    ] {
        assert_eq!(
            bodies["fictional-pbs"]["ext"]["prebid"],
            json!({"debug": true, "returnallbidstatus": true}),
            "should leave ext.prebid unchanged {case}"
        );
    }
}

#[test]
fn aps_and_standard_requests_carry_no_permutive_data() {
    let bodies = permutive_bodies(&all_bidder_params(), permutive_context());

    for provider in ["fictional-aps", "fictional-direct"] {
        let serialized = bodies[provider].to_string();
        for absent in [
            "permutive",
            "p_standard",
            "bidderconfig",
            "2000000",
            "9000000",
        ] {
            assert!(
                !serialized.contains(absent),
                "{provider} should carry no Permutive data: found {absent}"
            );
        }
    }
}

#[test]
fn pbs_bidderconfig_carries_no_permutive_data_without_consent() {
    let us_opt_out = ConsentContext {
        jurisdiction: Jurisdiction::UsState("CA".to_owned()),
        gpc: true,
        ..Default::default()
    };
    let gdpr_without_tcf = ConsentContext {
        jurisdiction: Jurisdiction::Gdpr,
        gdpr_applies: true,
        ..Default::default()
    };
    for (case, consent) in [
        ("without a consent context", None),
        (
            "with TCF Purpose 1 but not Purpose 4",
            Some(purpose_one_only_consent()),
        ),
        ("when GDPR applies without TCF", Some(gdpr_without_tcf)),
        ("with GPC in a US state", Some(us_opt_out)),
    ] {
        let bodies =
            permutive_bodies_with_consent(&all_bidder_params(), permutive_context(), consent);
        let pbs = &bodies["fictional-pbs"];

        assert_eq!(
            pbs["ext"]["prebid"],
            json!({"debug": true, "returnallbidstatus": true}),
            "should write no bidderconfig {case}"
        );
        assert!(
            !pbs.to_string().contains("2000000"),
            "should carry no Permutive cohort {case}"
        );
    }
}
