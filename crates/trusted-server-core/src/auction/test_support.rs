use std::collections::HashMap;
use std::sync::LazyLock;

use edgezero_core::body::Body as EdgeBody;
use http::Request;
use serde_json::{Value, json};

use super::AuctionContext;
use super::telemetry::AuctionEventBatch;
use crate::auction::types::{
    AdFormat, AdSlot, AuctionRequest, DeviceInfo, FloorEnforcement, MediaType, PublisherInfo,
    UserInfo,
};
use crate::consent::ConsentContext;
use crate::creative_opportunities::{CreativeOpportunityFormat, CreativeOpportunitySlot};
use crate::geo::GeoInfo;
use crate::http_util::RequestInfo;
use crate::openrtb::{Eid, Uid};
use crate::platform::{RuntimeServices, test_support::noop_services};
use crate::settings::Settings;

static TEST_SERVICES: LazyLock<RuntimeServices> = LazyLock::new(noop_services);

pub(crate) fn create_test_auction_context<'a>(
    settings: &'a Settings,
    request: &'a Request<EdgeBody>,
    timeout_ms: u32,
) -> AuctionContext<'a> {
    let services: &'static RuntimeServices = &TEST_SERVICES;
    AuctionContext {
        settings,
        request,
        timeout_ms,
        provider_responses: None,
        services,
    }
}

/// Assert a failed synchronous auction emits one summary and one row per failed bidder.
pub(crate) fn assert_launch_failure_telemetry(
    batches: &[AuctionEventBatch],
    source: &str,
    expected_providers: &[&str],
) {
    assert_eq!(batches.len(), 1, "should emit one terminal batch");
    assert!(
        batches[0].is_synchronous_launch_failure(),
        "should mark the batch as a synchronous launch failure"
    );
    let (summary, provider_rows) = batches[0]
        .rows()
        .split_first()
        .expect("should emit a terminal summary");
    assert_eq!(
        (summary.event_kind.as_str(), summary.auction_source.as_str()),
        ("summary", source),
        "should start with a summary for the request source"
    );
    assert_eq!(
        (
            summary.terminal_status.as_deref(),
            summary.terminal_reason.as_deref(),
            summary.winning_bid_count,
        ),
        (Some("execution_failed"), Some("execution_failed"), Some(0)),
        "should preserve the terminal failure with zero winners"
    );
    let providers: Vec<_> = provider_rows
        .iter()
        .map(|row| {
            let provider = row
                .provider
                .as_deref()
                .expect("should identify the provider");
            assert_eq!(
                (
                    row.event_kind.as_str(),
                    row.provider_role.as_deref(),
                    row.status.as_deref(),
                    row.provider_bid_count
                ),
                (
                    "provider_call",
                    Some("bidder"),
                    Some("launch_error"),
                    Some(0)
                ),
                "{provider} should be a failed bidder launch with zero bids"
            );
            assert_eq!(
                (&row.auction_id, row.auction_source.as_str()),
                (&summary.auction_id, source),
                "{provider} should belong to the same auction as the summary"
            );
            provider
        })
        .collect();
    assert_eq!(
        providers, expected_providers,
        "should emit exactly one row per failed bidder"
    );
}

/// Build canonical request facts shared by the PBS and APS Stage 1 wire goldens.
///
/// The supported and unsupported formats deliberately exercise each profile's
/// existing filtering and field-ownership policy. `trustedServer` bidder
/// parameters are included to pin that PBS consumes them while APS ignores
/// them.
pub(crate) fn canonical_parity_auction_request() -> AuctionRequest {
    AuctionRequest {
        id: "fictional-auction".to_string(),
        slots: vec![AdSlot {
            id: "fictional-slot".to_string(),
            formats: vec![
                AdFormat {
                    media_type: MediaType::Banner,
                    width: 300,
                    height: 250,
                },
                AdFormat {
                    media_type: MediaType::Video,
                    width: 640,
                    height: 480,
                },
                AdFormat {
                    media_type: MediaType::Banner,
                    width: u32::MAX,
                    height: 90,
                },
                AdFormat {
                    media_type: MediaType::Banner,
                    width: 728,
                    height: 90,
                },
            ],
            floor_price: Some(1.0),
            floor_enforcement: FloorEnforcement::Enforced,
            targeting: HashMap::new(),
            bidders: HashMap::from([(
                "trustedServer".to_string(),
                json!({
                    "bidderParams": {
                        "exampleBidder": { "placement": "fictional-placement" }
                    }
                }),
            )]),
        }],
        publisher: PublisherInfo {
            domain: "publisher.example".to_string(),
            page_url: Some("https://publisher.example/article".to_string()),
        },
        user: UserInfo {
            id: Some("fictional-user".to_string()),
            consent: Some(ConsentContext {
                gdpr_applies: true,
                raw_tc_string: Some("fictional-tcf".to_string()),
                raw_us_privacy: Some("1YNN".to_string()),
                raw_gpp_string: Some("fictional-gpp".to_string()),
                gpp_section_ids: Some(vec![2, 6]),
                raw_ac_string: Some("fictional-ac".to_string()),
                ..Default::default()
            }),
            eids: Some(vec![Eid::new(
                "identity.example".to_string(),
                vec![Uid {
                    id: "fictional-uid".to_string(),
                    atype: Some(1),
                    ext: None,
                }],
            )]),
        },
        device: Some(DeviceInfo {
            user_agent: Some("Fictional Browser".to_string()),
            ip: Some("192.0.2.10".to_string()),
            geo: Some(GeoInfo {
                city: Some("Example City".to_string()),
                country: "US".to_string(),
                continent: Some("NA".to_string()),
                coordinates: Some(crate::platform::GeoCoordinates {
                    latitude: 12.34,
                    longitude: 56.78,
                }),
                metro_code: Some(501),
                region: Some("CA".to_string()),
                asn: None,
            }),
        }),
        site: None,
        context: HashMap::new(),
    }
}

/// Asserts a serialized `OpenRTB` request carries no EIDs in `user.eids` or `user.ext.eids`.
pub(crate) fn assert_no_user_eids(request: &Value, context: &str) {
    assert!(
        request["user"].get("eids").is_none(),
        "{context}: should omit user.eids"
    );
    assert!(
        request["user"]["ext"].get("eids").is_none(),
        "{context}: should omit user.ext.eids"
    );
}

/// Returns the `user.eids` array of a serialized `OpenRTB` request.
///
/// # Panics
///
/// Panics when `user.eids` is missing or `user.ext.eids` is present.
pub(crate) fn user_eids<'a>(request: &'a Value, context: &str) -> &'a [Value] {
    assert!(
        request["user"]["ext"].get("eids").is_none(),
        "{context}: should not write user.ext.eids"
    );
    request["user"]["eids"]
        .as_array()
        .unwrap_or_else(|| panic!("{context}: should write user.eids"))
}

/// Returns the `user.eids` array of a serialized APS `OpenRTB` request.
///
/// # Panics
///
/// Panics when `user.eids` is missing or `user.ext.eids` does not mirror it.
pub(crate) fn aps_user_eids<'a>(request: &'a Value, context: &str) -> &'a [Value] {
    let eids = request["user"]["eids"]
        .as_array()
        .unwrap_or_else(|| panic!("{context}: should write user.eids"));
    assert_eq!(
        request["user"]["ext"]["eids"].as_array(),
        Some(eids),
        "{context}: should mirror user.eids into user.ext.eids for APS"
    );
    eids
}

/// Build an auction request through the server-side auction builder for an
/// active EC under `consent`.
///
/// Provider tests use this to check what the real builder lets reach a bid
/// body, rather than hand-writing `user.id` and `id`.
pub(crate) fn server_side_auction_request(ec_id: &str, consent: &ConsentContext) -> AuctionRequest {
    let slots = [CreativeOpportunitySlot {
        id: "fictional-slot".to_string(),
        gam_unit_path: None,
        div_id: None,
        page_patterns: vec!["/**".to_string()],
        formats: vec![CreativeOpportunityFormat {
            width: 300,
            height: 250,
            media_type: MediaType::Banner,
        }],
        floor_price: None,
        targeting: HashMap::new(),
        providers: Default::default(),
        compiled_patterns: Vec::new(),
        compiled_unit: None,
    }];
    let slots_ctx = crate::publisher::MatchedSlotsContext {
        matched_slots: &slots,
        request_path: "/article",
    };
    let request_info = RequestInfo {
        host: "publisher.example.com".to_string(),
        scheme: "https".to_string(),
    };
    crate::publisher::build_auction_request(
        &slots_ctx,
        Some(ec_id),
        true,
        consent,
        &request_info,
        "publisher.example.com",
        Some("Fictional Browser"),
    )
}
