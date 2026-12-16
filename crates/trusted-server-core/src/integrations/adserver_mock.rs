//! Mock Ad Server Integration
//!
//! Provides a mock ad server mediator that calls mocktioneer's mediation endpoint.
//! This integration acts as a mediator in the auction flow, selecting winning bids
//! based on price (highest price wins).

use async_trait::async_trait;
use edgezero_core::outbound::{OutboundCachePolicy, OutboundResponse, ResponseDecoding};
use error_stack::{Report, ResultExt};
use http::{Method, StatusCode, header};
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;
use validator::Validate;

use crate::auction::context::{ContextQueryParams, build_url_with_context_params};
use crate::auction::openrtb::{
    BidDimensionIndex, BidRejectionReason, build_bid_dimension_index_from_slots,
    parse_optional_bid_dimension, resolve_bid_dimensions,
};
use crate::auction::provider::{AuctionProvider, ProviderRequestOutcome};
use crate::auction::types::{
    AuctionContext, AuctionRequest, AuctionResponse, Bid, BidStatus, MediaType,
};
use crate::error::TrustedServerError;
use crate::integrations::UPSTREAM_RTB_MAX_RESPONSE_BYTES;
use crate::outbound::{OutboundRequestSource, buffered, outbound_error, outbound_request};
use crate::settings::{IntegrationConfig, Settings};

// ============================================================================
// Configuration
// ============================================================================

/// Configuration for mock ad server integration.
#[derive(Debug, Clone, Deserialize, Serialize, Validate)]
#[serde(deny_unknown_fields)]
pub struct AdServerMockConfig {
    /// Whether this integration is enabled
    #[serde(default = "default_enabled")]
    pub enabled: bool,

    /// Mediation endpoint URL
    #[validate(url)]
    pub endpoint: String,

    /// Timeout in milliseconds
    #[serde(default = "default_timeout_ms")]
    #[validate(range(min = 1, max = 60000))]
    pub timeout_ms: u32,

    /// Optional price floor (minimum acceptable CPM)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price_floor: Option<f64>,

    /// Mapping from auction-request context keys to query-parameter names.
    /// Allows forwarding integration-supplied data (e.g. audience segments)
    /// to the mediation endpoint without hard-coding integration knowledge.
    ///
    /// ```toml
    /// [integrations.adserver_mock.context_query_params]
    /// permutive_segments = "permutive"
    /// ```
    #[serde(default)]
    pub context_query_params: ContextQueryParams,
}

fn default_enabled() -> bool {
    false
}

fn default_timeout_ms() -> u32 {
    500
}

impl Default for AdServerMockConfig {
    fn default() -> Self {
        Self {
            enabled: default_enabled(),
            endpoint: "http://localhost:6767/adserver/mediate".to_string(),
            timeout_ms: default_timeout_ms(),
            price_floor: None,
            context_query_params: BTreeMap::new(),
        }
    }
}

impl IntegrationConfig for AdServerMockConfig {
    fn is_enabled(&self) -> bool {
        self.enabled
    }
}

// ============================================================================
// Provider
// ============================================================================

/// Lookup index built from the original SSP bids, used while parsing the
/// mediation response to restore render/accounting fields that the mock
/// mediator endpoint does not echo back.
///
/// Keyed by `(provider_name, slot_id, bidder_name)`.
type BidIndex = HashMap<(String, String, String), Bid>;

/// Builds the SSP-bid lookup index from the orchestrator-provided
/// bidder responses on the auction context.
fn build_bid_index(bidder_responses: &[AuctionResponse]) -> BidIndex {
    let mut index = BidIndex::new();
    for response in bidder_responses {
        for bid in &response.bids {
            let key = (
                response.provider.clone(),
                bid.slot_id.clone(),
                bid.bidder.clone(),
            );
            // OpenRTB permits a seat to return multiple bids per imp. This index
            // is last-write-wins, so a collision means an earlier bid's
            // nurl/burl/cache_* are dropped and win/billing-URL restoration can
            // be mis-attributed during mediation. Low severity for the mock
            // mediator, but log it so the collision is visible.
            if index.insert(key, bid.clone()).is_some() {
                log::warn!(
                    "adserver_mock: duplicate bid for (provider '{}', slot '{}', bidder '{}'); keeping the last — win/billing URL restoration may be mis-attributed",
                    response.provider,
                    bid.slot_id,
                    bid.bidder
                );
            }
        }
    }
    index
}

/// Mock ad server mediator provider.
pub struct AdServerMockProvider {
    config: AdServerMockConfig,
}

impl AdServerMockProvider {
    /// Create a new mock ad server provider.
    #[must_use]
    pub fn new(config: AdServerMockConfig) -> Self {
        Self { config }
    }

    /// Build the mediation endpoint URL, appending context values as query
    /// parameters according to the `context_query_params` config mapping.
    ///
    /// For example, with `context_query_params = { permutive_segments = "permutive" }`
    /// and segments `[10000001, 10000003]` in context, the URL becomes
    /// `https://…/adserver/mediate?permutive=10000001,10000003`.
    fn build_endpoint_url(&self, request: &AuctionRequest) -> String {
        build_url_with_context_params(
            &self.config.endpoint,
            &request.context,
            &self.config.context_query_params,
        )
    }

    /// Build mediation request from auction request and bidder responses.
    ///
    /// Only bids with decoded numeric prices are eligible for mediation.
    fn build_mediation_request(
        &self,
        request: &AuctionRequest,
        bidder_responses: &[AuctionResponse],
    ) -> Result<Json, Report<TrustedServerError>> {
        // Convert bidder responses to mediation format
        let bidder_responses_json: Vec<Json> = bidder_responses
            .iter()
            .filter(|r| r.status == BidStatus::Success)
            .map(|response| {
                let bids: Vec<Json> = response
                    .bids
                    .iter()
                    .filter_map(|bid| {
                        let Some(price) = bid.price else {
                            log::debug!(
                                "adserver_mock: omitting bid for slot '{}' without decoded price",
                                bid.slot_id
                            );
                            return None;
                        };
                        Some(json!({
                            "imp_id": bid.slot_id,
                            "price": price,
                            "adm": bid.creative,
                            "w": bid.width,
                            "h": bid.height,
                            "crid": format!("{}-creative", bid.bidder),
                            "adomain": bid.adomain,
                        }))
                    })
                    .collect();

                json!({
                    "bidder": response.provider,
                    "bids": bids,
                })
            })
            .collect();

        // Build impressions from request slots
        let imps: Vec<Json> = request
            .slots
            .iter()
            .map(|slot| {
                let banner_format = slot
                    .formats
                    .iter()
                    .find(|f| f.media_type == MediaType::Banner);

                json!({
                    "id": slot.id,
                    "banner": banner_format.map(|f| json!({
                        "w": f.width,
                        "h": f.height,
                    })),
                })
            })
            .collect();

        // Build mediation config
        let config_json = if self.config.price_floor.is_some() {
            json!({
                "price_floor": self.config.price_floor,
            })
        } else {
            json!(null)
        };

        // Build consent summary from ConsentContext
        let consent_json = request.user.consent.as_ref().map(|ctx| {
            json!({
                "gdpr": if ctx.gdpr_applies { 1 } else { 0 },
                "consent": ctx.raw_tc_string,
                "us_privacy": ctx.raw_us_privacy,
                "gpp": ctx.raw_gpp_string,
                "gpp_sid": ctx.gpp_section_ids,
            })
        });

        // Build full mediation request
        Ok(json!({
            "id": request.id,
            "imp": imps,
            "ext": {
                "bidder_responses": bidder_responses_json,
                "config": config_json,
                "consent": consent_json,
            },
        }))
    }

    /// Parse `OpenRTB` response from mediation endpoint.
    /// Mediation returns decoded prices for all selected bids.
    ///
    /// `bid_index` is the SSP-bid lookup built from the auction context's
    /// bidder responses. The mock mediator does not echo render/accounting
    /// fields back, so they are restored from the index using
    /// `(seat, impid, bidder)` where bidder is recovered from the echoed `crid`
    /// field (`"{bidder}-creative"` format set during request construction).
    fn parse_mediation_response(
        &self,
        json: &Json,
        response_time_ms: u64,
        bid_index: &BidIndex,
        dimensions_by_slot: Option<&BidDimensionIndex>,
    ) -> AuctionResponse {
        let empty_array = vec![];
        let seatbid = json["seatbid"].as_array().unwrap_or(&empty_array);

        let mut all_bids = Vec::new();

        for seat in seatbid {
            let seat_name = seat["seat"].as_str().unwrap_or("unknown");
            let empty_bids = vec![];
            let bids = seat["bid"].as_array().unwrap_or(&empty_bids);

            for bid in bids {
                let slot_id = bid["impid"].as_str().unwrap_or("").to_string();

                // Recover bidder name from crid ("{bidder}-creative") to look up the
                // original SSP bid and restore render/accounting fields the mediator drops.
                let crid = bid["crid"].as_str().unwrap_or("");
                let bidder = crid.strip_suffix("-creative").unwrap_or_else(|| {
                    log::debug!(
                        "adserver_mock: crid '{crid}' does not match '<bidder>-creative'; render/accounting fields may be missing"
                    );
                    ""
                });
                let key = (seat_name.to_string(), slot_id.clone(), bidder.to_string());
                let original = bid_index.get(&key);
                let restored_bidder =
                    original.map_or_else(|| seat_name.to_string(), |b| b.bidder.clone());

                // Reuse the shared `OpenRTB` dimension parser and slot-format
                // validation so this provider admits the same dimensions as the
                // other auction providers. Keep `{:?}` for the raw upstream
                // values below: Debug escapes newlines and quotes, which
                // prevents log injection.
                let dimensions = match (
                    parse_optional_bid_dimension(bid, "w"),
                    parse_optional_bid_dimension(bid, "h"),
                ) {
                    (Ok(width), Ok(height)) => match dimensions_by_slot {
                        Some(index) => resolve_bid_dimensions(index, &slot_id, width, height),
                        None => width.zip(height).ok_or(BidRejectionReason::InvalidBid),
                    },
                    _ => Err(BidRejectionReason::InvalidBid),
                };
                let (width, height) = match dimensions {
                    Ok(dimensions) => dimensions,
                    Err(reason) => {
                        log::debug!(
                            "adserver_mock: bid for slot '{slot_id}' has unusable dimensions {:?}×{:?} ({reason:?}), skipping",
                            bid["w"],
                            bid["h"]
                        );
                        continue;
                    }
                };

                all_bids.push(Bid {
                    slot_id,
                    price: bid["price"].as_f64(),
                    currency: "USD".to_string(),
                    creative: if original.is_some_and(|bid| bid.renderer.is_some()) {
                        None
                    } else {
                        bid["adm"].as_str().map(String::from)
                    },
                    width,
                    height,
                    bidder: restored_bidder,
                    returned_seat: original.and_then(|bid| bid.returned_seat.clone()),
                    adomain: bid["adomain"].as_array().map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    }),
                    nurl: original.and_then(|b| b.nurl.clone()),
                    burl: original.and_then(|b| b.burl.clone()),
                    // The mediation response is itself `OpenRTB`, so the mediated
                    // bid's own `id` is this bid's identifier. Fall back to the
                    // original SSP bid's id when the mediator omits one. Without
                    // either, a mediated bid whose only `hb_adid` source is the bid
                    // id would lose it and never render — including APS bids, which
                    // carry no `ad_id` or `cache_id` for the restore to recover.
                    bid_id: bid["id"]
                        .as_str()
                        .filter(|id| !id.is_empty())
                        .map(String::from)
                        .or_else(|| original.and_then(|bid| bid.bid_id.clone())),
                    ad_id: original.and_then(|bid| bid.ad_id.clone()),
                    creative_id: original.and_then(|bid| bid.creative_id.clone()),
                    renderer: original.and_then(|bid| bid.renderer.clone()),
                    cache_id: original.and_then(|b| b.cache_id.clone()),
                    cache_host: original.and_then(|b| b.cache_host.clone()),
                    cache_path: original.and_then(|b| b.cache_path.clone()),
                    metadata: HashMap::new(),
                });
            }
        }

        if all_bids.is_empty() {
            AuctionResponse::no_bid("adserver_mock", response_time_ms)
        } else {
            AuctionResponse::success("adserver_mock", all_bids, response_time_ms)
        }
    }

    /// Shared parse body for the context-aware and context-less trait methods.
    ///
    /// # Errors
    ///
    /// Returns an error when the mediation response has a non-success HTTP status,
    /// its body cannot be read within the response limit, or it is not valid JSON.
    async fn parse_response_inner(
        &self,
        response: OutboundResponse,
        response_time_ms: u64,
        bid_index: &BidIndex,
        dimensions_by_slot: Option<&BidDimensionIndex>,
    ) -> Result<AuctionResponse, Report<TrustedServerError>> {
        // OpenRTB signals an empty auction with a bodiless 204, and the bidder
        // providers already treat it that way. Keep it a final mediation no-bid.
        if response.status() == StatusCode::NO_CONTENT {
            return Ok(AuctionResponse::no_bid("adserver_mock", response_time_ms));
        }

        if !response.status().is_success() {
            return Err(Report::new(TrustedServerError::Auction {
                message: format!(
                    "AdServer Mock returned non-success HTTP {}",
                    response.status()
                ),
            }));
        }

        // The request buffered the response under the same cap.
        let body_bytes = response
            .into_bytes_bounded(UPSTREAM_RTB_MAX_RESPONSE_BYTES)
            .await
            .map_err(|error| {
                outbound_error(
                    error,
                    TrustedServerError::Auction {
                        message: "Failed to read AdServer Mock response body".to_string(),
                    },
                    OutboundRequestSource::Internal,
                )
            })?;
        let response_json: Json =
            serde_json::from_slice(&body_bytes).change_context(TrustedServerError::Auction {
                message: "Failed to parse mediation response".to_string(),
            })?;

        log::trace!("AdServer Mock response: {:?}", response_json);

        let auction_response = self.parse_mediation_response(
            &response_json,
            response_time_ms,
            bid_index,
            dimensions_by_slot,
        );

        log::info!(
            "AdServer Mock returned {} bids in {}ms",
            auction_response.bids.len(),
            response_time_ms
        );

        Ok(auction_response)
    }
}

#[async_trait(?Send)]
impl AuctionProvider for AdServerMockProvider {
    fn provider_name(&self) -> &str {
        "adserver_mock"
    }

    async fn request_bids(
        &self,
        request: &AuctionRequest,
        context: &AuctionContext<'_>,
    ) -> Result<ProviderRequestOutcome, Report<TrustedServerError>> {
        // Get bidder responses from context (passed by orchestrator for mediation)
        let bidder_responses = context.provider_responses.unwrap_or(&[]);

        log::info!(
            "AdServer Mock: mediating {} slots with {} bidder responses",
            request.slots.len(),
            bidder_responses.len()
        );

        // Build mediation request
        let mediation_req = self
            .build_mediation_request(request, bidder_responses)
            .change_context(TrustedServerError::Auction {
                message: "Failed to build mediation request".to_string(),
            })?;

        log::trace!("AdServer Mock: mediation request: {:?}", mediation_req);

        // Build endpoint URL with context-driven query parameters
        let endpoint_url = self.build_endpoint_url(request);

        // Create HTTP POST request
        let mediation_body =
            serde_json::to_vec(&mediation_req).change_context(TrustedServerError::Auction {
                message: "Failed to serialize mediation request".to_string(),
            })?;
        let target = outbound_request(Method::POST, &endpoint_url).map_err(|error| {
            outbound_error(
                error,
                TrustedServerError::Auction {
                    message: "Failed to build mediation request".to_string(),
                },
                OutboundRequestSource::Internal,
            )
        })?;
        // The mediator's own timeout bounds it, and the orchestrator adds the
        // auction deadline. `EdgeZero` sends the endpoint's authority, port
        // included, as the Host, which mocktioneer needs for its iframe URLs.
        let mut mediation_request = buffered(
            target,
            Duration::from_millis(u64::from(self.config.timeout_ms)),
            UPSTREAM_RTB_MAX_RESPONSE_BYTES,
            ResponseDecoding::Decode,
        )
        .cache_policy(OutboundCachePolicy::Bypass)
        .body(mediation_body);
        mediation_request.headers_mut().insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/json"),
        );

        Ok(ProviderRequestOutcome::ready(mediation_request))
    }

    async fn parse_response(
        &self,
        response: OutboundResponse,
        response_time_ms: u64,
    ) -> Result<AuctionResponse, Report<TrustedServerError>> {
        // No auction context available — nurl/burl/ad_id restoration from the
        // original SSP bids is skipped. The orchestrator always calls
        // [`parse_response_with_context`], so this path only serves callers
        // outside the orchestration flow.
        log::debug!("adserver_mock: parsing without context — SSP bid metadata unavailable");
        self.parse_response_inner(response, response_time_ms, &BidIndex::new(), None)
            .await
    }

    async fn parse_response_with_context(
        &self,
        response: OutboundResponse,
        response_time_ms: u64,
        request: &AuctionRequest,
        context: &AuctionContext<'_>,
    ) -> Result<AuctionResponse, Report<TrustedServerError>> {
        // Rebuild the SSP-bid lookup from the orchestrator-provided bidder
        // responses so nurl/burl/ad_id survive mediation. Request-scoped data
        // travels on the context instead of provider-instance state.
        let bid_index = build_bid_index(context.provider_responses.unwrap_or(&[]));
        let dimensions_by_slot = build_bid_dimension_index_from_slots(&request.slots);
        self.parse_response_inner(
            response,
            response_time_ms,
            &bid_index,
            Some(&dimensions_by_slot),
        )
        .await
    }

    fn supports_media_type(&self, media_type: &MediaType) -> bool {
        matches!(media_type, MediaType::Banner)
    }

    fn timeout_ms(&self) -> u32 {
        self.config.timeout_ms
    }

    fn is_enabled(&self) -> bool {
        self.config.enabled
    }
}

// ============================================================================
// Auto-Registration
// ============================================================================

/// Auto-register ad server mock provider based on settings configuration.
///
/// # Errors
///
/// Returns an error when the ad server mock provider is enabled with invalid
/// configuration.
pub fn register_providers(
    settings: &Settings,
) -> Result<Vec<Arc<dyn AuctionProvider>>, Report<TrustedServerError>> {
    let mut providers: Vec<Arc<dyn AuctionProvider>> = Vec::new();

    match settings.integration_config::<AdServerMockConfig>("adserver_mock") {
        Ok(Some(config)) => {
            log::info!(
                "Registering AdServer Mock mediator (endpoint: {})",
                config.endpoint
            );
            providers.push(Arc::new(AdServerMockProvider::new(config)));
        }
        Ok(None) => {
            log::debug!("AdServer Mock config found but is disabled");
        }
        Err(e) => {
            return Err(e);
        }
    }

    Ok(providers)
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auction::context::ContextValue;
    use crate::auction::formats::convert_to_openrtb_response;
    use crate::auction::orchestrator::OrchestrationResult;
    use crate::auction::types::*;
    use crate::test_support::tests::create_test_settings;

    fn create_test_auction_request() -> AuctionRequest {
        AuctionRequest {
            id: "test-auction-123".to_string(),
            slots: vec![AdSlot {
                id: "header-banner".to_string(),
                formats: vec![AdFormat {
                    media_type: MediaType::Banner,
                    width: 728,
                    height: 90,
                }],
                floor_price: Some(1.50),
                targeting: HashMap::new(),
                bidders: HashMap::new(),
            }],
            publisher: PublisherInfo {
                domain: "test.com".to_string(),
                page_url: Some("https://test.com/article".to_string()),
            },
            user: UserInfo {
                id: Some("user-123".to_string()),
                consent: None,
                eids: None,
            },
            device: Some(DeviceInfo {
                user_agent: Some("Mozilla/5.0".to_string()),
                ip: Some("192.168.1.1".to_string()),
                geo: None,
            }),
            site: None,
            context: HashMap::new(),
        }
    }

    fn aps_bid(bid_id: &str, price: f64) -> Bid {
        Bid {
            slot_id: "header-banner".to_string(),
            price: Some(price),
            currency: "USD".to_string(),
            creative: None,
            width: 728,
            height: 90,
            bidder: "aps".to_string(),
            returned_seat: None,
            adomain: Some(vec!["advertiser.example".to_string()]),
            nurl: None,
            burl: None,
            bid_id: Some(bid_id.to_string()),
            ad_id: None,
            creative_id: Some(format!("creative-{bid_id}")),
            renderer: Some(BidRenderer::Aps(ApsRendererV1 {
                version: 1,
                account_id: "example-account".to_string(),
                bid_id: bid_id.to_string(),
                creative_id: Some(format!("creative-{bid_id}")),
                tag_type: ApsTagType::Iframe,
                creative_url: format!("https://creative.example/{bid_id}"),
                aax_response: format!("fictional-{bid_id}-base64"),
                width: 728,
                height: 90,
            })),
            cache_id: None,
            cache_host: None,
            cache_path: None,
            metadata: HashMap::new(),
        }
    }

    #[test]
    fn test_build_mediation_request() {
        let config = AdServerMockConfig {
            enabled: true,
            endpoint: "http://localhost:6767/adserver/mediate".to_string(),
            timeout_ms: 500,
            price_floor: Some(1.00),
            context_query_params: BTreeMap::new(),
        };

        let provider = AdServerMockProvider::new(config);
        let auction_request = create_test_auction_request();

        let bidder_responses = vec![
            AuctionResponse {
                provider: "aps".to_string(),
                status: BidStatus::Success,
                bids: vec![Bid {
                    slot_id: "header-banner".to_string(),
                    price: Some(3.00),
                    currency: "USD".to_string(),
                    creative: Some("<div>APS Ad</div>".to_string()),
                    width: 728,
                    height: 90,
                    bidder: "aps".to_string(),
                    returned_seat: None,
                    adomain: Some(vec!["advertiser.example".to_string()]),
                    nurl: None,
                    burl: None,
                    bid_id: None,
                    ad_id: None,
                    creative_id: None,
                    renderer: None,
                    cache_id: None,
                    cache_host: None,
                    cache_path: None,
                    metadata: HashMap::new(),
                }],
                response_time_ms: 150,
                metadata: HashMap::new(),
            },
            AuctionResponse {
                provider: "test-bidder".to_string(),
                status: BidStatus::Success,
                bids: vec![Bid {
                    slot_id: "header-banner".to_string(),
                    price: Some(3.50),
                    currency: "USD".to_string(),
                    creative: Some("<div>Test Ad</div>".to_string()),
                    width: 728,
                    height: 90,
                    bidder: "test-bidder".to_string(),
                    returned_seat: None,
                    adomain: None,
                    nurl: Some("https://ssp.example/win?id=mock-bid-001".to_string()),
                    burl: Some("https://ssp.example/bill?id=mock-bid-001".to_string()),
                    bid_id: None,
                    ad_id: Some("mock-bid-001".to_string()),
                    creative_id: None,
                    renderer: None,
                    cache_id: None,
                    cache_host: None,
                    cache_path: None,
                    metadata: HashMap::new(),
                }],
                response_time_ms: 120,
                metadata: HashMap::new(),
            },
        ];

        let mediation_req = provider
            .build_mediation_request(&auction_request, &bidder_responses)
            .expect("should build mediation request");

        // Verify structure
        assert_eq!(mediation_req["id"], "test-auction-123");
        assert_eq!(
            mediation_req["imp"]
                .as_array()
                .expect("imp should be array")
                .len(),
            1
        );
        assert_eq!(
            mediation_req["ext"]["bidder_responses"]
                .as_array()
                .expect("bidder_responses should be array")
                .len(),
            2
        );
        assert_eq!(mediation_req["ext"]["config"]["price_floor"], 1.00);
    }

    #[test]
    fn openrtb_shared_types_preserves_empty_mediator_seat_and_valid_sibling() {
        let provider = AdServerMockProvider::new(AdServerMockConfig::default());
        let payload = json!({
            "seatbid": [
                {"seat": "", "bid": [{
                    "id": "empty-seat-bid", "impid": "header-banner", "price": 3.5,
                    "adm": "<div>Ad</div>", "w": 728, "h": 90
                }]},
                {"seat": "fictional-bidder", "bid": [{
                    "id": "sibling-bid", "impid": "sibling-slot", "price": 2.5,
                    "adm": "<div>Sibling</div>", "w": 728, "h": 90
                }]}
            ]
        });
        let admitted = provider.parse_mediation_response(&payload, 1, &BidIndex::new(), None);
        assert_eq!(admitted.bids.len(), 2, "should retain both admitted bids");
        assert!(
            admitted.bids[0].bidder.is_empty(),
            "should preserve admitted empty seat"
        );
        let result = OrchestrationResult {
            provider_responses: vec![],
            winning_bids: admitted
                .bids
                .iter()
                .cloned()
                .map(|bid| (bid.slot_id.clone(), bid))
                .collect(),
            mediator_response: Some(admitted),
            total_time_ms: 1,
            metadata: HashMap::new(),
        };
        let mut settings = create_test_settings();
        settings.auction.sanitize_creatives = false;
        settings.auction.rewrite_creatives = false;
        settings.auction.rewrite_clicks = Some(false);
        let response =
            convert_to_openrtb_response(&result, &settings, &create_test_auction_request(), true)
                .expect("should deliver admitted mediator winners");
        let bytes = response
            .into_body()
            .into_bytes()
            .expect("should read output");
        let wire: Json = serde_json::from_slice(&bytes).expect("should decode output");
        let seats = wire["seatbid"]
            .as_array()
            .expect("should retain seat population");
        assert_eq!(seats.len(), 2, "should deliver both seeded winners");
        for (bid_id, expected_seat) in [("empty-seat-bid", ""), ("sibling-bid", "fictional-bidder")]
        {
            let seat = seats
                .iter()
                .find(|seat| seat["bid"][0]["id"] == bid_id)
                .expect("should retain seeded bid");
            assert_eq!(
                seat.get("seat"),
                Some(&json!(expected_seat)),
                "should preserve explicit seat presence"
            );
        }
        let encoded = String::from_utf8(bytes.to_vec()).expect("should emit UTF-8 JSON");
        assert_eq!(
            encoded.matches("\"seat\":").count(),
            2,
            "should emit exactly one seat key per delivered seat"
        );
    }

    #[test]
    fn test_parse_mediation_response() {
        let config = AdServerMockConfig::default();
        let provider = AdServerMockProvider::new(config);

        let mediation_response = json!({
            "id": "test-auction-123",
            "seatbid": [
                {
                    "seat": "test-bidder",
                    "bid": [
                        {
                            "id": "bid-001",
                            "impid": "header-banner",
                            "price": 3.50,
                            "adm": "<div>Test Ad</div>",
                            "w": 728,
                            "h": 90,
                            "crid": "test-creative",
                            "adomain": ["test.com"]
                        }
                    ]
                }
            ],
            "cur": "USD"
        });

        let auction_response =
            provider.parse_mediation_response(&mediation_response, 200, &BidIndex::new(), None);

        assert_eq!(auction_response.provider, "adserver_mock");
        assert_eq!(auction_response.status, BidStatus::Success);
        assert_eq!(auction_response.bids.len(), 1);
        assert_eq!(auction_response.response_time_ms, 200);

        let bid = &auction_response.bids[0];
        assert_eq!(bid.slot_id, "header-banner");
        assert_eq!(bid.price, Some(3.50)); // Mediation returns decoded price
        assert_eq!(bid.bidder, "test-bidder");
        assert_eq!(bid.width, 728);
        assert_eq!(bid.height, 90);
    }

    #[test]
    fn unmatched_mediator_seats_do_not_become_upstream_returned_seats() {
        let provider = AdServerMockProvider::new(AdServerMockConfig::default());
        let mediation_response = json!({
            "seatbid": [
                {
                    "seat": "provider-instance",
                    "bid": [{
                        "id": "bid-provider",
                        "impid": "slot-provider",
                        "price": 1.0,
                        "adm": "<div>Provider</div>",
                        "w": 300,
                        "h": 250,
                        "crid": "uncorrelated-provider-creative"
                    }]
                },
                {
                    "seat": "unknown",
                    "bid": [{
                        "id": "bid-unknown",
                        "impid": "slot-unknown",
                        "price": 2.0,
                        "adm": "<div>Unknown</div>",
                        "w": 728,
                        "h": 90,
                        "crid": "uncorrelated-unknown-creative"
                    }]
                }
            ]
        });

        let response =
            provider.parse_mediation_response(&mediation_response, 10, &BidIndex::new(), None);

        assert_eq!(response.bids.len(), 2);
        assert_eq!(response.bids[0].bidder, "provider-instance");
        assert_eq!(response.bids[1].bidder, "unknown");
        assert!(
            response.bids.iter().all(|bid| bid.returned_seat.is_none()),
            "an unmatched mediator seat is provider correlation identity, not an upstream seat"
        );
    }

    #[test]
    fn openrtb_shared_types_admission_mediator_restores_original_bid_render_fields() {
        let provider = AdServerMockProvider::new(AdServerMockConfig::default());
        let mediation_response = json!({
            "id": "test-auction-123",
            "seatbid": [
                {
                    "seat": "prebid",
                    "bid": [
                        {
                            "id": "mediated-bid-001",
                            "impid": "header-banner",
                            "price": 0.20,
                            "adm": "<div>Mediated Ad</div>",
                            "w": 728,
                            "h": 90,
                            "crid": "mocktioneer-creative",
                            "adomain": ["example.com"]
                        }
                    ]
                }
            ],
            "cur": "USD"
        });
        let mut bid_index = BidIndex::new();
        bid_index.insert(
            (
                "prebid".to_string(),
                "header-banner".to_string(),
                "mocktioneer".to_string(),
            ),
            Bid {
                slot_id: "header-banner".to_string(),
                price: Some(0.20),
                currency: "USD".to_string(),
                creative: Some("<div>Original Ad</div>".to_string()),
                adomain: Some(vec!["example.com".to_string()]),
                bidder: "mocktioneer".to_string(),
                returned_seat: Some("upstream-seat".to_string()),
                width: 728,
                height: 90,
                nurl: Some("https://ssp.example/win".to_string()),
                burl: Some("https://ssp.example/bill".to_string()),
                bid_id: Some("source-bid-id".to_string()),
                ad_id: Some("bid-impression-id".to_string()),
                creative_id: Some("source-creative-id".to_string()),
                renderer: Some(BidRenderer::Aps(ApsRendererV1 {
                    version: 1,
                    account_id: "example-account".to_string(),
                    bid_id: "source-bid-id".to_string(),
                    creative_id: Some("source-creative-id".to_string()),
                    tag_type: ApsTagType::Iframe,
                    creative_url: "https://creative.example/render".to_string(),
                    aax_response: "fictional-base64".to_string(),
                    width: 728,
                    height: 90,
                })),
                cache_id: Some("cache-uuid".to_string()),
                cache_host: Some("cache.example".to_string()),
                cache_path: Some("/cache".to_string()),
                metadata: HashMap::new(),
            },
        );

        let auction_response =
            provider.parse_mediation_response(&mediation_response, 42, &bid_index, None);

        assert_eq!(auction_response.status, BidStatus::Success);
        assert_eq!(auction_response.bids.len(), 1);
        let bid = &auction_response.bids[0];
        assert_eq!(
            bid.bidder, "mocktioneer",
            "should preserve underlying bidder for hb_bidder targeting"
        );
        assert_eq!(
            bid.nurl.as_deref(),
            Some("https://ssp.example/win"),
            "should restore nurl"
        );
        assert_eq!(
            bid.burl.as_deref(),
            Some("https://ssp.example/bill"),
            "should restore burl"
        );
        assert_eq!(
            bid.bid_id.as_deref(),
            Some("mediated-bid-001"),
            "should carry the mediated OpenRTB bid id so hb_adid always has a source"
        );
        assert_eq!(
            bid.ad_id.as_deref(),
            Some("bid-impression-id"),
            "should restore ad_id"
        );
        assert_eq!(bid.creative_id.as_deref(), Some("source-creative-id"));
        assert!(bid.renderer.is_some(), "should restore typed renderer");
        assert_eq!(
            bid.cache_id.as_deref(),
            Some("cache-uuid"),
            "should restore PBS cache UUID"
        );
        assert_eq!(
            bid.cache_host.as_deref(),
            Some("cache.example"),
            "should restore PBS cache host"
        );
        assert_eq!(
            bid.cache_path.as_deref(),
            Some("/cache"),
            "should restore PBS cache path"
        );
        assert_eq!(
            bid.returned_seat.as_deref(),
            Some("upstream-seat"),
            "should restore returned seat only from the matched original bid"
        );

        let sibling_response = json!({
            "id": "unrelated-response",
            "seatbid": [{"seat": "prebid", "bid": [{
                "id": null,
                "impid": "header-banner",
                "adm": "<script>do-not-forward</script>",
                "w": 728,
                "h": 90,
                "crid": "mocktioneer-creative",
                "adomain": ["example.com"],
                "nurl": "https://untrusted.example/win",
                "ext": {"unknown": {"private": "do-not-forward"}}
            }, {
                "id": "malformed-dimensions",
                "impid": "header-banner",
                "price": 99.0,
                "w": 0,
                "h": 90,
                "crid": "mocktioneer-creative"
            }]}]
        });
        let parsed = provider.parse_mediation_response(&sibling_response, 42, &bid_index, None);

        assert_eq!(
            parsed.status,
            BidStatus::Success,
            "should retain the valid mediator sibling"
        );
        assert_eq!(
            parsed.bids.len(),
            1,
            "should reject only the malformed dimensions"
        );
        assert_eq!(
            parsed.bids[0].returned_seat.as_deref(),
            Some("upstream-seat"),
            "should restore the original upstream seat"
        );
        assert_eq!(
            serde_json::to_value(&parsed.bids).expect("should serialize mediated bids"),
            json!([{
                "slot_id": "header-banner",
                "price": null,
                "currency": "USD",
                "creative": null,
                "adomain": ["example.com"],
                "bidder": "mocktioneer",
                "width": 728,
                "height": 90,
                "nurl": "https://ssp.example/win",
                "burl": "https://ssp.example/bill",
                "bid_id": "source-bid-id",
                "ad_id": "bid-impression-id",
                "creative_id": "source-creative-id",
                "renderer": {
                    "type": "aps",
                    "version": 1,
                    "accountId": "example-account",
                    "bidId": "source-bid-id",
                    "creativeId": "source-creative-id",
                    "tagType": "iframe",
                    "creativeUrl": "https://creative.example/render",
                    "aaxResponse": "fictional-base64",
                    "width": 728,
                    "height": 90
                },
                "cache_id": "cache-uuid",
                "cache_host": "cache.example",
                "cache_path": "/cache",
                "metadata": {}
            }]),
            "should preserve omitted price, fallback identity and all source-owned render fields"
        );
        assert!(
            parsed.metadata.is_empty(),
            "should not forward mediator extensions"
        );
    }

    #[test]
    fn parse_mediation_response_falls_back_to_original_bid_id() {
        // A mediator that omits the per-bid `id` must not strand a pass-through
        // bid whose only hb_adid source is its OpenRTB bid id.
        let provider = AdServerMockProvider::new(AdServerMockConfig::default());
        let mediation_response = json!({
            "id": "test-auction-123",
            "seatbid": [{
                "seat": "prebid",
                "bid": [{
                    "impid": "header-banner",
                    "price": 0.20,
                    "adm": "<div>Mediated Ad</div>",
                    "w": 728,
                    "h": 90,
                    "crid": "example-bidder-creative"
                }]
            }],
            "cur": "USD"
        });
        let mut bid_index = BidIndex::new();
        bid_index.insert(
            (
                "prebid".to_string(),
                "header-banner".to_string(),
                "example-bidder".to_string(),
            ),
            Bid {
                slot_id: "header-banner".to_string(),
                price: Some(0.20),
                currency: "USD".to_string(),
                creative: Some("<div>Original Ad</div>".to_string()),
                adomain: None,
                bidder: "example-bidder".to_string(),
                returned_seat: None,
                width: 728,
                height: 90,
                nurl: None,
                burl: None,
                bid_id: Some("019f7e2a-b45b-70b0-a2d1-b651c430700b".to_string()),
                ad_id: None,
                creative_id: None,
                renderer: None,
                cache_id: None,
                cache_host: None,
                cache_path: None,
                metadata: HashMap::new(),
            },
        );

        let auction_response =
            provider.parse_mediation_response(&mediation_response, 42, &bid_index, None);

        assert_eq!(
            auction_response.bids[0].bid_id.as_deref(),
            Some("019f7e2a-b45b-70b0-a2d1-b651c430700b"),
            "should restore the original SSP bid id when the mediator omits one"
        );
    }

    #[test]
    fn reduced_aps_bid_avoids_mediation_index_renderer_collision() {
        let provider = AdServerMockProvider::new(AdServerMockConfig::default());

        // Document why APS must reduce before mediation: the mediator index is
        // intentionally last-write-wins for identical provider/slot/bidder keys.
        let unreduced = AuctionResponse::success(
            "aps",
            vec![aps_bid("selected", 2.0), aps_bid("losing-last", 1.0)],
            1,
        );
        let collision_index = build_bid_index(&[unreduced]);
        let key = (
            "aps".to_string(),
            "header-banner".to_string(),
            "aps".to_string(),
        );
        assert_eq!(
            collision_index
                .get(&key)
                .and_then(|bid| bid.bid_id.as_deref()),
            Some("losing-last"),
            "an unreduced response would restore the last candidate's renderer"
        );

        let reduced = AuctionResponse::success("aps", vec![aps_bid("selected", 2.0)], 1);
        let mediation_request = provider
            .build_mediation_request(
                &create_test_auction_request(),
                std::slice::from_ref(&reduced),
            )
            .expect("should build mediation request from reduced APS response");
        assert_eq!(
            mediation_request["ext"]["bidder_responses"][0]["bids"]
                .as_array()
                .map(Vec::len),
            Some(1)
        );

        let reduced_index = build_bid_index(&[reduced]);
        let mediated = provider.parse_mediation_response(
            &json!({
                "seatbid": [{
                    "seat": "aps",
                    "bid": [{
                        "impid": "header-banner",
                        "price": 2.0,
                        "w": 728,
                        "h": 90,
                        "crid": "aps-creative"
                    }]
                }]
            }),
            2,
            &reduced_index,
            None,
        );
        let winner = mediated
            .bids
            .first()
            .expect("should restore mediated APS winner");
        assert_eq!(winner.bid_id.as_deref(), Some("selected"));
        assert_eq!(
            winner
                .renderer
                .as_ref()
                .expect("should restore APS renderer")
                .as_aps()
                .expect("should be APS renderer")
                .bid_id,
            "selected"
        );
        assert!(winner.creative.is_none());
    }

    #[test]
    fn test_parse_empty_mediation_response() {
        let config = AdServerMockConfig::default();
        let provider = AdServerMockProvider::new(config);

        let mediation_response = json!({
            "id": "test-auction-123",
            "seatbid": [],
            "cur": "USD"
        });

        let auction_response =
            provider.parse_mediation_response(&mediation_response, 100, &BidIndex::new(), None);

        assert_eq!(auction_response.status, BidStatus::NoBid);
        assert_eq!(auction_response.bids.len(), 0);
    }

    #[test]
    fn test_mediation_request_handles_decoded_bid_without_creative() {
        // Typed-renderer bids retain their decoded price when sent to mediation.
        let config = AdServerMockConfig::default();
        let provider = AdServerMockProvider::new(config);

        let auction_request = AuctionRequest {
            id: "test-auction".to_string(),
            slots: vec![AdSlot {
                id: "slot-1".to_string(),
                formats: vec![AdFormat {
                    media_type: MediaType::Banner,
                    width: 300,
                    height: 250,
                }],
                floor_price: None,
                targeting: HashMap::new(),
                bidders: HashMap::new(),
            }],
            publisher: PublisherInfo {
                domain: "test.com".to_string(),
                page_url: None,
            },
            user: UserInfo {
                id: Some("user-1".to_string()),
                consent: None,
                eids: None,
            },
            device: None,
            site: None,
            context: HashMap::new(),
        };

        let bidder_responses = vec![AuctionResponse {
            provider: "aps".to_string(),
            status: BidStatus::Success,
            bids: vec![Bid {
                slot_id: "slot-1".to_string(),
                price: Some(1.75),
                currency: "USD".to_string(),
                creative: None,
                width: 300,
                height: 250,
                bidder: "aps".to_string(),
                returned_seat: None,
                adomain: Some(vec!["advertiser.example".to_string()]),
                nurl: None,
                burl: None,
                bid_id: None,
                ad_id: None,
                creative_id: None,
                renderer: None,
                cache_id: None,
                cache_host: None,
                cache_path: None,
                metadata: HashMap::new(),
            }],
            response_time_ms: 100,
            metadata: HashMap::new(),
        }];

        let mediation_req = provider
            .build_mediation_request(&auction_request, &bidder_responses)
            .expect("should build request");

        // Verify the mediation request structure
        assert_eq!(mediation_req["id"], "test-auction");

        let bidder_resp = &mediation_req["ext"]["bidder_responses"][0];
        assert_eq!(bidder_resp["bidder"], "aps");

        let bid = &bidder_resp["bids"][0];
        assert_eq!(bid["imp_id"], "slot-1");

        assert_eq!(
            bid["price"].as_f64(),
            Some(1.75),
            "should preserve the decoded APS price"
        );
        // adm should be null (not a string)
        assert!(
            bid["adm"].is_null(),
            "Creative-less bids should have null adm, got: {:?}",
            bid["adm"]
        );
    }

    #[test]
    fn test_provider_metadata() {
        let config = AdServerMockConfig::default();
        let provider = AdServerMockProvider::new(config);

        assert_eq!(provider.provider_name(), "adserver_mock");
        assert!(!provider.is_enabled()); // Default is disabled
        assert_eq!(provider.timeout_ms(), 500);
        assert!(provider.supports_media_type(&MediaType::Banner));
        assert!(!provider.supports_media_type(&MediaType::Video));
        assert!(!provider.supports_media_type(&MediaType::Native));
    }

    #[test]
    fn test_mediation_request_includes_consent() {
        use crate::consent::ConsentContext;

        let config = AdServerMockConfig {
            enabled: true,
            endpoint: "http://localhost:6767/adserver/mediate".to_string(),
            timeout_ms: 500,
            price_floor: None,
            context_query_params: BTreeMap::new(),
        };

        let provider = AdServerMockProvider::new(config);

        let mut request = create_test_auction_request();
        request.user.consent = Some(ConsentContext {
            raw_tc_string: Some("BOEFEAyO".to_string()),
            gdpr_applies: true,
            raw_us_privacy: Some("1YNN".to_string()),
            raw_gpp_string: Some("DBACNYA~CPXxRfAPXxRfA".to_string()),
            gpp_section_ids: Some(vec![2, 6]),
            ..Default::default()
        });

        let mediation_req = provider
            .build_mediation_request(&request, &[])
            .expect("should build request");

        let consent = &mediation_req["ext"]["consent"];
        assert_eq!(consent["gdpr"], 1);
        assert_eq!(consent["consent"], "BOEFEAyO");
        assert_eq!(consent["us_privacy"], "1YNN");
        assert_eq!(consent["gpp"], "DBACNYA~CPXxRfAPXxRfA");
        assert_eq!(consent["gpp_sid"], json!([2, 6]));
    }

    #[test]
    fn test_mediation_request_no_consent() {
        let config = AdServerMockConfig::default();
        let provider = AdServerMockProvider::new(config);
        let request = create_test_auction_request(); // consent is None

        let mediation_req = provider
            .build_mediation_request(&request, &[])
            .expect("should build request");

        assert!(
            mediation_req["ext"]["consent"].is_null(),
            "consent should be null when no consent context"
        );
    }

    #[test]
    fn test_parse_mediation_response_with_missing_prices() {
        // A malformed mediator response can still omit a selected bid price.
        let config = AdServerMockConfig::default();
        let provider = AdServerMockProvider::new(config);

        let mediation_response = json!({
            "id": "test-auction-123",
            "seatbid": [
                {
                    "seat": "test-bidder",
                    "bid": [
                        {
                            "id": "bid-001",
                            "impid": "header-banner",
                            "price": 3.50,
                            "adm": "<div>Valid Ad</div>",
                            "w": 728,
                            "h": 90,
                        },
                        {
                            "id": "bid-002",
                            "impid": "sidebar",
                            // Note: No "price" field - mediation failed to decode
                            "adm": "<div>Failed decode</div>",
                            "w": 300,
                            "h": 250,
                        }
                    ]
                }
            ],
            "cur": "USD"
        });

        let auction_response =
            provider.parse_mediation_response(&mediation_response, 200, &BidIndex::new(), None);

        assert_eq!(auction_response.status, BidStatus::Success);
        assert_eq!(auction_response.bids.len(), 2);

        // First bid should have decoded price
        let bid1 = &auction_response.bids[0];
        assert_eq!(bid1.slot_id, "header-banner");
        assert_eq!(bid1.price, Some(3.50));

        // Second bid should have None price (failed decode)
        let bid2 = &auction_response.bids[1];
        assert_eq!(bid2.slot_id, "sidebar");
        assert_eq!(
            bid2.price, None,
            "Bid without price field should have None price"
        );
    }

    #[test]
    fn test_parse_mediation_response_skips_oversized_dimensions() {
        // A dimension above u32::MAX must be rejected rather than silently
        // wrapped into a small, plausible-looking value. The offset of 101 is
        // load-bearing: u32::MAX + 1 truncates to 0, which is already rejected
        // as a zero dimension, so it would not pin this fix.
        let config = AdServerMockConfig::default();
        let provider = AdServerMockProvider::new(config);

        let oversized_dimension = u64::from(u32::MAX) + 101;
        let mediation_response = json!({
            "id": "test-auction-123",
            "seatbid": [
                {
                    "seat": "test-bidder",
                    "bid": [
                        {
                            "id": "bid-oversized-width",
                            "impid": "header-banner",
                            "price": 3.50,
                            "adm": "<div>Oversized width</div>",
                            "w": oversized_dimension,
                            "h": 90,
                        },
                        {
                            "id": "bid-oversized-height",
                            "impid": "sidebar",
                            "price": 1.25,
                            "adm": "<div>Oversized height</div>",
                            "w": 300,
                            "h": oversized_dimension,
                        },
                        {
                            "id": "bid-valid",
                            "impid": "footer",
                            "price": 2.00,
                            "adm": "<div>Valid Ad</div>",
                            "w": 728,
                            "h": 90,
                        }
                    ]
                }
            ],
            "cur": "USD"
        });

        let auction_response =
            provider.parse_mediation_response(&mediation_response, 200, &BidIndex::new(), None);

        assert_eq!(
            auction_response.bids.len(),
            1,
            "Bids with oversized w/h should be skipped, only the valid bid should remain"
        );
        assert_eq!(auction_response.bids[0].slot_id, "footer");
        assert_eq!(auction_response.bids[0].width, 728);
        assert_eq!(auction_response.bids[0].height, 90);
    }

    #[test]
    fn test_parse_mediation_response_skips_zero_dimensions() {
        // Zero or missing dimensions must keep their existing skip behavior.
        let config = AdServerMockConfig::default();
        let provider = AdServerMockProvider::new(config);

        let mediation_response = json!({
            "id": "test-auction-123",
            "seatbid": [
                {
                    "seat": "test-bidder",
                    "bid": [
                        {
                            "id": "bid-zero-width",
                            "impid": "header-banner",
                            "price": 3.50,
                            "adm": "<div>Zero width</div>",
                            "w": 0,
                            "h": 90,
                        },
                        {
                            "id": "bid-zero-height",
                            "impid": "sidebar",
                            "price": 1.25,
                            "adm": "<div>Zero height</div>",
                            "w": 300,
                            "h": 0,
                        },
                        {
                            "id": "bid-missing-dimensions",
                            "impid": "skyscraper",
                            "price": 1.10,
                            "adm": "<div>Missing dimensions</div>",
                        },
                        {
                            "id": "bid-valid",
                            "impid": "footer",
                            "price": 2.00,
                            "adm": "<div>Valid Ad</div>",
                            "w": 728,
                            "h": 90,
                        }
                    ]
                }
            ],
            "cur": "USD"
        });

        let auction_response =
            provider.parse_mediation_response(&mediation_response, 200, &BidIndex::new(), None);

        let slots: Vec<&str> = auction_response
            .bids
            .iter()
            .map(|bid| bid.slot_id.as_str())
            .collect();
        assert_eq!(
            slots,
            ["footer"],
            "should drop the zero-width, zero-height, and missing-dimension bids"
        );
    }

    #[test]
    fn openrtb_shared_types_admission_mediator_accepts_u32_max_dimensions() {
        // u32::MAX is the largest representable dimension and must be accepted,
        // pinning the upper boundary of the oversized-dimension check.
        let config = AdServerMockConfig::default();
        let provider = AdServerMockProvider::new(config);

        let mediation_response = json!({
            "id": "test-auction-123",
            "seatbid": [
                {
                    "seat": "test-bidder",
                    "bid": [
                        {
                            "id": "bid-max-dimensions",
                            "impid": "header-banner",
                            "price": 3.50,
                            "adm": "<div>Max dimensions</div>",
                            "w": u32::MAX,
                            "h": u32::MAX,
                        }
                    ]
                }
            ],
            "cur": "USD"
        });

        let auction_response =
            provider.parse_mediation_response(&mediation_response, 200, &BidIndex::new(), None);

        assert_eq!(
            auction_response.bids.len(),
            1,
            "should accept a bid whose w/h equal u32::MAX"
        );
        assert_eq!(
            auction_response.bids[0].width,
            u32::MAX,
            "should keep width at u32::MAX"
        );
        assert_eq!(
            auction_response.bids[0].height,
            u32::MAX,
            "should keep height at u32::MAX"
        );
    }

    #[test]
    fn test_parse_mediation_response_skips_negative_dimensions() {
        // Negative dimensions are not valid u64 values and must be skipped.
        let config = AdServerMockConfig::default();
        let provider = AdServerMockProvider::new(config);

        let mediation_response = json!({
            "id": "test-auction-123",
            "seatbid": [
                {
                    "seat": "test-bidder",
                    "bid": [
                        {
                            "id": "bid-negative-width",
                            "impid": "header-banner",
                            "price": 3.50,
                            "adm": "<div>Negative width</div>",
                            "w": -1,
                            "h": 90,
                        },
                        {
                            "id": "bid-negative-height",
                            "impid": "sidebar",
                            "price": 1.25,
                            "adm": "<div>Negative height</div>",
                            "w": 300,
                            "h": -1,
                        },
                        {
                            "id": "bid-valid",
                            "impid": "footer",
                            "price": 2.00,
                            "adm": "<div>Valid Ad</div>",
                            "w": 728,
                            "h": 90,
                        }
                    ]
                }
            ],
            "cur": "USD"
        });

        let auction_response =
            provider.parse_mediation_response(&mediation_response, 200, &BidIndex::new(), None);

        let slots: Vec<&str> = auction_response
            .bids
            .iter()
            .map(|bid| bid.slot_id.as_str())
            .collect();
        assert_eq!(
            slots,
            ["footer"],
            "should drop the negative-width and negative-height bids"
        );
    }

    #[test]
    fn test_parse_mediation_response_accepts_integral_float_dimensions() {
        // Integral floats (`300.0`) are a legitimate dimension encoding, matching
        // the shared `OpenRTB` parser; fractional floats are still skipped.
        let config = AdServerMockConfig::default();
        let provider = AdServerMockProvider::new(config);

        let mediation_response = json!({
            "id": "test-auction-123",
            "seatbid": [
                {
                    "seat": "test-bidder",
                    "bid": [
                        {
                            "id": "bid-float-dimensions",
                            "impid": "header-banner",
                            "price": 3.50,
                            "adm": "<div>Float dimensions</div>",
                            "w": 300.0,
                            "h": 250.0,
                        },
                        {
                            "id": "bid-fractional-width",
                            "impid": "sidebar",
                            "price": 1.25,
                            "adm": "<div>Fractional width</div>",
                            "w": 300.5,
                            "h": 250,
                        }
                    ]
                }
            ],
            "cur": "USD"
        });

        let auction_response =
            provider.parse_mediation_response(&mediation_response, 200, &BidIndex::new(), None);

        assert_eq!(
            auction_response.bids.len(),
            1,
            "should accept the integral-float bid and skip the fractional one"
        );
        assert_eq!(
            auction_response.bids[0].slot_id, "header-banner",
            "should keep the integral-float bid"
        );
        assert_eq!(
            (
                auction_response.bids[0].width,
                auction_response.bids[0].height
            ),
            (300, 250),
            "should convert integral floats to u32 dimensions"
        );
    }

    #[test]
    fn test_parse_mediation_response_validates_dimensions_against_slots() {
        // With the request slots available, mediated bids must match a
        // requested format, and missing dimensions are inferred from the
        // slot's single format, matching the other auction providers.
        let config = AdServerMockConfig::default();
        let provider = AdServerMockProvider::new(config);
        let request = create_test_auction_request();
        let dimensions_by_slot = build_bid_dimension_index_from_slots(&request.slots);

        let mediation_response = json!({
            "id": "test-auction-123",
            "seatbid": [
                {
                    "seat": "test-bidder",
                    "bid": [
                        {
                            "id": "bid-exact",
                            "impid": "header-banner",
                            "price": 3.50,
                            "w": 728,
                            "h": 90,
                        },
                        {
                            "id": "bid-mismatch",
                            "impid": "header-banner",
                            "price": 3.00,
                            "w": 300,
                            "h": 250,
                        },
                        {
                            "id": "bid-inferred",
                            "impid": "header-banner",
                            "price": 2.50,
                        },
                        {
                            "id": "bid-unrequested",
                            "impid": "sidebar",
                            "price": 1.25,
                            "w": 728,
                            "h": 90,
                        }
                    ]
                }
            ],
            "cur": "USD"
        });

        let auction_response = provider.parse_mediation_response(
            &mediation_response,
            200,
            &BidIndex::new(),
            Some(&dimensions_by_slot),
        );

        let admitted: Vec<(Option<&str>, u32, u32)> = auction_response
            .bids
            .iter()
            .map(|bid| (bid.bid_id.as_deref(), bid.width, bid.height))
            .collect();
        assert_eq!(
            admitted,
            [
                (Some("bid-exact"), 728, 90),
                (Some("bid-inferred"), 728, 90)
            ],
            "should keep the exact and inferred bids and drop the mismatched and unrequested ones"
        );
    }

    #[test]
    fn test_build_endpoint_url_with_context_query_params() {
        let config = AdServerMockConfig {
            enabled: true,
            endpoint: "http://localhost:6767/adserver/mediate".to_string(),
            timeout_ms: 500,
            price_floor: None,
            context_query_params: BTreeMap::from([(
                "permutive_segments".to_string(),
                "permutive".to_string(),
            )]),
        };
        let provider = AdServerMockProvider::new(config);

        let mut request = create_test_auction_request();
        request.context.insert(
            "permutive_segments".to_string(),
            ContextValue::StringList(vec![
                "10000001".into(),
                "10000003".into(),
                "adv".into(),
                "bhgp".into(),
            ]),
        );

        let url = provider.build_endpoint_url(&request);
        assert_eq!(
            url,
            "http://localhost:6767/adserver/mediate?permutive=10000001%2C10000003%2Cadv%2Cbhgp"
        );
    }

    #[test]
    fn test_build_endpoint_url_no_mapping_no_params() {
        // With an empty context_query_params, no query params are appended
        // even if context contains data.
        let config = AdServerMockConfig {
            enabled: true,
            endpoint: "http://localhost:6767/adserver/mediate".to_string(),
            timeout_ms: 500,
            price_floor: None,
            context_query_params: BTreeMap::new(),
        };
        let provider = AdServerMockProvider::new(config);

        let mut request = create_test_auction_request();
        request.context.insert(
            "permutive_segments".to_string(),
            ContextValue::StringList(vec!["10000001".into()]),
        );

        let url = provider.build_endpoint_url(&request);
        assert_eq!(url, "http://localhost:6767/adserver/mediate");
    }

    #[test]
    fn test_build_endpoint_url_empty_array_skipped() {
        let config = AdServerMockConfig {
            context_query_params: BTreeMap::from([(
                "permutive_segments".to_string(),
                "permutive".to_string(),
            )]),
            ..Default::default()
        };
        let provider = AdServerMockProvider::new(config);

        let mut request = create_test_auction_request();
        request.context.insert(
            "permutive_segments".to_string(),
            ContextValue::StringList(vec![]),
        );

        let url = provider.build_endpoint_url(&request);
        assert!(
            !url.contains("permutive="),
            "Empty segments should not add query param"
        );
    }

    #[test]
    fn test_build_endpoint_url_preserves_existing_query_params() {
        let config = AdServerMockConfig {
            enabled: true,
            endpoint: "http://localhost:6767/adserver/mediate?debug=true".to_string(),
            timeout_ms: 500,
            price_floor: None,
            context_query_params: BTreeMap::from([(
                "permutive_segments".to_string(),
                "permutive".to_string(),
            )]),
        };
        let provider = AdServerMockProvider::new(config);

        let mut request = create_test_auction_request();
        request.context.insert(
            "permutive_segments".to_string(),
            ContextValue::StringList(vec!["123".into(), "adv".into()]),
        );

        let url = provider.build_endpoint_url(&request);
        assert_eq!(
            url,
            "http://localhost:6767/adserver/mediate?debug=true&permutive=123%2Cadv"
        );
    }
}
