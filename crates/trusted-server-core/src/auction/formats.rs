//! Auction request/response format conversions.
//!
//! This module handles:
//! - Parsing incoming tsjs/Prebid.js format requests
//! - Converting internal auction results to `OpenRTB` 2.x responses

use edgezero_core::body::Body as EdgeBody;
use error_stack::{Report, ResultExt, ensure};
use http::{HeaderValue, Request, Response, StatusCode, header};
use serde::Deserialize;
use serde_json::Value as JsonValue;
use std::collections::{BTreeMap, HashMap, HashSet};
use url::Url;
use uuid::Uuid;

use crate::auction::context::ContextValue;
use crate::consent::ConsentContext;
use crate::constants::{HEADER_X_TS_EC_CONSENT, HEADER_X_TS_EIDS, HEADER_X_TS_EIDS_TRUNCATED};
use crate::creative;
use crate::ec::eids::encode_eids_header;
use crate::error::TrustedServerError;
use crate::geo::GeoInfo;
use crate::openrtb::{
    BidExt, BidTrustedServerExt, OpenRtbBid, OpenRtbResponse, ResponseExt, SeatBid, ToExt,
    TraceResponseExt, to_openrtb_i32,
};
use crate::platform::RuntimeServices;
use crate::response_privacy::enforce_terminal_private_cache_privacy;
use crate::settings::Settings;
use crate::trace::{TraceAuctionCarry, TraceAuctionTransportV1, TraceClientSlotRefs};

use super::orchestrator::OrchestrationResult;
use super::types::{
    AdFormat, AdSlot, AuctionRequest, BidRenderer, DeviceInfo, MediaType, OrchestratorExt,
    ProviderSummary, PublisherInfo, SiteInfo, UserInfo, is_valid_floor_price,
};

/// The only floor currency `/auction` accepts; providers price in USD.
const FLOOR_CURRENCY: &str = "USD";

/// Request body for `POST /auction` (tsjs / Prebid.js wire format).
///
/// `adUnits` lists the placements to bid on. `config` carries optional
/// context values (e.g. audience segments) filtered through
/// [`auction.allowed_context_keys`][`crate::settings::AuctionConfig::allowed_context_keys`].
///
/// `eids` carries the browser's persistent EIDs, which `/auction` may store in
/// the EC's record. `forwardOnlyEids` carries EIDs present only in the
/// auction's first-party data, such as a Prebid RTD provider's: they pass the
/// same filters as `eids` and reach bidders on this auction, but are never
/// stored.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdRequest {
    pub ad_units: Vec<AdUnit>,
    pub config: Option<JsonValue>,
    pub eids: Option<JsonValue>,
    pub forward_only_eids: Option<JsonValue>,
}

/// A single ad placement in an [`AdRequest`].
///
/// `code` identifies the slot (e.g. `"atf_sidebar_ad"`) and becomes the
/// impression ID in the outgoing `OpenRTB` request.
///
/// `bids` is optional. Absent or empty bids retain legacy PBS stored fallback
/// keyed by `code` (`imp.ext.prebid.storedrequest.id`). Bidder params route through
/// the server-owned auction plan. The reserved `trustedServer` entry accepts
/// `bidderParams`, `zone`, and boolean `storedRequest` inside its params. False
/// disables stored fallback, true permits it, and omission retains legacy
/// inference. Usable inline PBS params take precedence after provider overrides.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdUnit {
    pub code: String,
    pub media_types: Option<MediaTypes>,
    pub bids: Option<Vec<BidConfig>>,
    /// Minimum CPM for this unit, which becomes [`AdSlot::floor_price`].
    ///
    /// Applied only when it is a JSON number that is finite, `>= 0`, and
    /// priced in USD. Any other value is ignored with a debug log, and the unit
    /// is auctioned without a floor. It is kept as raw JSON so that a floor of
    /// the wrong type costs the floor, not the request. `null` means no floor.
    #[serde(default)]
    pub bidfloor: Option<JsonValue>,
    /// Currency of [`bidfloor`](Self::bidfloor). Absent or `null` means USD,
    /// as in `OpenRTB`. Any value other than the string `"USD"` makes the floor
    /// ignored.
    #[serde(default)]
    pub bidfloorcur: Option<JsonValue>,
}

impl AdUnit {
    /// Returns the unit's floor when it is a usable USD amount.
    fn floor_price(&self) -> Option<f64> {
        let floor = self.bidfloor.as_ref().filter(|value| !value.is_null())?;
        let Some(floor) = floor.as_f64() else {
            log::debug!(
                "Auction ad unit '{}': ignoring bidfloor that is not a JSON number",
                self.code
            );
            return None;
        };
        match &self.bidfloorcur {
            None | Some(JsonValue::Null) => {}
            Some(JsonValue::String(currency)) if currency == FLOOR_CURRENCY => {}
            Some(JsonValue::String(_)) => {
                log::debug!(
                    "Auction ad unit '{}': ignoring floor in a currency other than {FLOOR_CURRENCY}",
                    self.code
                );
                return None;
            }
            Some(_) => {
                log::debug!(
                    "Auction ad unit '{}': ignoring floor with a bidfloorcur that is not a string",
                    self.code
                );
                return None;
            }
        }
        if !is_valid_floor_price(floor) {
            log::debug!(
                "Auction ad unit '{}': ignoring floor {floor} that is not a finite value >= 0",
                self.code
            );
            return None;
        }
        Some(floor)
    }
}

/// Inline bidder params for one SSP within an [`AdUnit`].
///
/// `params` is passed verbatim to the corresponding PBS bidder adapter.
/// When the `bids` array is absent, the slot falls back to PBS stored
/// requests — see [`AdUnit`] for details.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BidConfig {
    pub bidder: String,
    #[serde(default)]
    pub params: serde_json::Value,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaTypes {
    pub banner: Option<BannerUnit>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BannerUnit {
    pub sizes: Vec<Vec<u32>>,
}

const MAX_PUBLISHER_PAGE_URL_BYTES: usize = 8192;

/// Sanitize publisher page identity before forwarding it into the bidstream.
///
/// The candidate must be credential-free HTTP(S) on the configured publisher
/// host or a DNS-boundary subdomain. Query and fragment components are always
/// removed to prevent client-controlled private data from reaching providers.
/// Accepting publisher subdomains is deliberate; deployments with delegated or
/// user-content subdomains should account for that inventory trust boundary.
pub(crate) fn sanitize_publisher_page_url(
    candidate: Option<&str>,
    publisher_domain: &str,
) -> String {
    let fallback = format!("https://{publisher_domain}");
    let Some(candidate) = candidate.filter(|value| value.len() <= MAX_PUBLISHER_PAGE_URL_BYTES)
    else {
        log::debug!("Auction page URL: using publisher origin because input is absent or invalid");
        return fallback;
    };
    let Ok(mut parsed) = Url::parse(candidate) else {
        log::debug!("Auction page URL: using publisher origin because input is not a URL");
        return fallback;
    };
    let publisher_domain = publisher_domain.trim_end_matches('.').to_ascii_lowercase();
    let host_matches = !publisher_domain.is_empty()
        && parsed.host_str().is_some_and(|host| {
            let host = host.trim_end_matches('.').to_ascii_lowercase();
            host == publisher_domain
                || host
                    .strip_suffix(&publisher_domain)
                    .is_some_and(|prefix| prefix.ends_with('.'))
        });
    if !matches!(parsed.scheme(), "http" | "https")
        || !host_matches
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        log::debug!(
            "Auction page URL: using publisher origin because input is not publisher-owned HTTP(S)"
        );
        return fallback;
    }
    parsed.set_query(None);
    parsed.set_fragment(None);
    parsed.to_string()
}

fn publisher_page_url(req: &Request<EdgeBody>, publisher_domain: &str) -> String {
    let candidate = req.headers().get(header::REFERER).and_then(|value| {
        value.to_str().map_or_else(
            |_| {
                log::debug!("Auction page URL: ignoring non-ASCII Referer header");
                None
            },
            Some,
        )
    });
    sanitize_publisher_page_url(candidate, publisher_domain)
}

/// Convert tsjs/Prebid.js request format to internal [`AuctionRequest`].
///
/// The `consent` parameter carries decoded consent signals extracted from the
/// incoming request's cookies and headers. It is populated by the caller
/// (the `/auction` endpoint handler) and forwarded through to the
/// [`OpenRTB`][`crate::openrtb::OpenRtbRequest`] bid request.
///
/// The `ec_id` is generated by the caller before the consent pipeline
/// runs, so that KV Store operations can use it as a key.
/// It becomes `user.id` only when `consent` also allows it (TCF Purposes 1
/// and 4, the rule that gates partner EIDs).
///
/// # Errors
///
/// Returns an error if the request contains invalid banner sizes
/// (must be `[width, height]`). An invalid ad unit floor is not an error; see
/// [`AdUnit::bidfloor`].
pub fn convert_tsjs_to_auction_request(
    body: &AdRequest,
    settings: &Settings,
    services: &RuntimeServices,
    req: &Request<EdgeBody>,
    consent: ConsentContext,
    ec_id: Option<&str>,
    geo: Option<GeoInfo>,
) -> Result<AuctionRequest, Report<TrustedServerError>> {
    // Convert ad units to slots
    let mut slots = Vec::new();
    let trace_refs = req.extensions().get::<TraceClientSlotRefs>();
    if let Some(refs) = trace_refs {
        refs.begin_conversion();
    }
    for (input_index, unit) in body.ad_units.iter().enumerate() {
        if let Some(media_types) = &unit.media_types
            && let Some(banner) = &media_types.banner
        {
            let mut formats = Vec::new();
            for size in &banner.sizes {
                ensure!(
                    size.len() == 2,
                    TrustedServerError::BadRequest {
                        message: "Invalid banner size; expected [width, height]".to_string(),
                    }
                );

                formats.push(AdFormat {
                    width: size[0],
                    height: size[1],
                    media_type: MediaType::Banner,
                });
            }

            // Extract bidder params from the bids array
            let mut bidders = HashMap::new();
            if let Some(bids) = &unit.bids {
                for bid in bids {
                    bidders.insert(bid.bidder.clone(), bid.params.clone());
                }
            }

            slots.push(AdSlot {
                id: unit.code.clone(),
                formats,
                floor_price: unit.floor_price(),
                targeting: HashMap::new(),
                bidders,
            });
            if let Some(refs) = trace_refs {
                refs.record_accepted(input_index);
            }
        }
    }

    // Build device info with user-agent (always) and geo (if available)
    let device = Some(DeviceInfo {
        user_agent: req
            .headers()
            .get(header::USER_AGENT)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string),
        ip: services.client_info().client_ip.map(|ip| ip.to_string()),
        geo,
    });

    // Forward allowed config entries from the JS request into the context map.
    // Only keys listed in `auction.allowed_context_keys` are accepted;
    // unrecognised keys are silently dropped to prevent injection of
    // arbitrary data by a malicious client payload.
    let mut context = HashMap::new();
    if let Some(ref config) = body.config
        && let Some(obj) = config.as_object()
    {
        for (key, value) in obj {
            if settings.auction.allowed_context_keys.contains(key) {
                match ContextValue::from_keyed_value(key, value.clone()) {
                    Ok(cv) => {
                        context.insert(key.clone(), cv);
                    }
                    Err(_) => {
                        log::debug!(
                            "Auction context: dropping key '{}' with unsupported type",
                            key
                        );
                    }
                }
            } else {
                log::debug!("Auction context: dropping disallowed key '{}'", key);
            }
        }
        if !context.is_empty() {
            log::debug!(
                "Auction request context: {} entries ({})",
                context.len(),
                context.keys().cloned().collect::<Vec<_>>().join(", ")
            );
        }
    }

    let page_url = publisher_page_url(req, &settings.publisher.domain);

    Ok(AuctionRequest {
        id: Uuid::new_v4().to_string(),
        slots,
        publisher: PublisherInfo {
            domain: settings.publisher.domain.clone(),
            page_url: Some(page_url.clone()),
        },
        user: UserInfo::for_auction(ec_id, consent),
        device,
        site: Some(SiteInfo {
            domain: settings.publisher.domain.clone(),
            page: page_url,
        }),
        context,
    })
}

/// Delivery facts produced while serializing winning bids.
#[derive(Debug, Default)]
pub(crate) struct AuctionDeliveryReport {
    /// Winning slot IDs included in the serialized response.
    pub delivered_winner_slots: HashSet<String>,
    /// Winners omitted because they could not be delivered safely.
    pub dropped_winner_count: usize,
    /// Machine-readable reasons for omitted winners.
    pub dropped_winner_reasons: BTreeMap<String, usize>,
}

impl AuctionDeliveryReport {
    fn record_drop(&mut self, reason: &str) {
        self.dropped_winner_count += 1;
        *self
            .dropped_winner_reasons
            .entry(reason.to_string())
            .or_default() += 1;
    }
}

/// Serialized response and the delivery facts used to produce it.
pub(crate) struct OpenRtbResponseConversion {
    /// HTTP response returned to the auction client.
    pub response: Response<EdgeBody>,
    /// Delivery facts for telemetry and diagnostics.
    pub delivery: AuctionDeliveryReport,
}

/// Convert `OrchestrationResult` to `OpenRTB` response format.
///
/// Creative HTML in the `adm` field is optionally sanitized and optionally
/// rewritten according to the auction configuration
/// ([`AuctionConfig::sanitize_creatives`], opt-in;
/// [`AuctionConfig::rewrite_creatives`] for assets, default-on; and
/// [`AuctionConfig::rewrite_clicks`] for links, following `rewrite_creatives`
/// when unset); with all disabled the creative ships exactly as the bidder
/// returned it, subject to the 1 MiB per-creative cap. Typed renderers are serialized in the response extension
/// instead of entering that pipeline at all.
///
/// [`AuctionConfig::sanitize_creatives`]: crate::auction_config_types::AuctionConfig::sanitize_creatives
/// [`AuctionConfig::rewrite_creatives`]: crate::auction_config_types::AuctionConfig::rewrite_creatives
/// [`AuctionConfig::rewrite_clicks`]: crate::auction_config_types::AuctionConfig::rewrite_clicks
///
/// # Errors
///
/// Returns an error if response serialization fails.
///
/// Winners without a decoded price or a deliverable creative are omitted and
/// recorded in the returned delivery report so other slots can still render.
pub fn convert_to_openrtb_response(
    result: &OrchestrationResult,
    settings: &Settings,
    auction_request: &AuctionRequest,
    ec_allowed: bool,
) -> Result<Response<EdgeBody>, Report<TrustedServerError>> {
    Ok(
        convert_to_openrtb_response_with_report(result, settings, auction_request, ec_allowed)?
            .response,
    )
}

pub(crate) fn convert_to_openrtb_response_with_report(
    result: &OrchestrationResult,
    settings: &Settings,
    auction_request: &AuctionRequest,
    ec_allowed: bool,
) -> Result<OpenRtbResponseConversion, Report<TrustedServerError>> {
    convert_to_openrtb_response_with_trace(result, settings, auction_request, ec_allowed, None)
}

pub(crate) fn convert_to_openrtb_response_with_trace(
    result: &OrchestrationResult,
    settings: &Settings,
    auction_request: &AuctionRequest,
    ec_allowed: bool,
    trace: Option<&TraceAuctionCarry>,
) -> Result<OpenRtbResponseConversion, Report<TrustedServerError>> {
    let mut seatbids = Vec::with_capacity(result.winning_bids.len());
    let rewrite_creatives = settings.auction.rewrite_creatives;
    let mut delivery = AuctionDeliveryReport::default();

    for (slot_id, bid) in &result.winning_bids {
        let Some(price) = bid.price else {
            log::warn!(
                "Auction {}: skipping winning bid for slot '{}' from '{}' because it has no decoded price",
                auction_request.id,
                slot_id,
                bid.bidder
            );
            delivery.record_drop("no_decoded_price");
            continue;
        };

        let bid_context = format!(
            "auction {} slot {} bidder {}",
            auction_request.id, slot_id, bid.bidder
        );
        let width = to_openrtb_i32(bid.width, "width", &bid_context);
        let height = to_openrtb_i32(bid.height, "height", &bid_context);

        // Ordinary markup goes through the configured creative processing:
        // sanitization is opt-in, asset rewriting and click wrapping are on by
        // default, and with all three disabled the creative ships exactly as
        // the bidder returned it. A typed renderer is serialized separately and
        // never enters that pipeline.
        let serialize_renderer = |renderer: &BidRenderer| {
            (BidExt {
                trusted_server: BidTrustedServerExt { renderer },
            })
            .to_ext()
        };
        let (adm, ext) = if let Some(raw_creative) = bid
            .creative
            .as_deref()
            .filter(|creative| !creative.trim().is_empty())
        {
            if bid.renderer.is_some() {
                log::warn!(
                    "Auction {}: winning bid for slot '{}' from '{}' has both creative markup and a renderer; using creative markup when it remains renderable",
                    auction_request.id,
                    slot_id,
                    bid.bidder
                );
            }
            let processed = creative::process_auction_creative(settings, raw_creative);

            log::debug!(
                "Processed creative for auction {} slot {} bidder {} (sanitize {}, rewrite {}, clicks {}, raw {} bytes, output {} bytes)",
                auction_request.id,
                slot_id,
                bid.bidder,
                settings.auction.sanitize_creatives,
                rewrite_creatives,
                settings.auction.rewrites_auction_clicks(),
                raw_creative.len(),
                processed.len()
            );

            if processed.trim().is_empty() {
                let Some(renderer) = bid.renderer.as_ref() else {
                    log::warn!(
                        "Auction {}: skipping winning bid for slot '{}' from '{}' because creative processing rejected its only render source",
                        auction_request.id,
                        slot_id,
                        bid.bidder
                    );
                    delivery.record_drop("creative_processing_rejected");
                    continue;
                };
                let Some(ext) = serialize_renderer(renderer) else {
                    log::warn!(
                        "Auction {}: skipping winning bid for slot '{}' from '{}' because its renderer extension could not be serialized",
                        auction_request.id,
                        slot_id,
                        bid.bidder
                    );
                    delivery.record_drop("renderer_extension_serialization_failed");
                    continue;
                };
                (None, Some(ext))
            } else {
                (Some(processed), None)
            }
        } else if let Some(renderer) = bid.renderer.as_ref() {
            let Some(ext) = serialize_renderer(renderer) else {
                log::warn!(
                    "Auction {}: skipping winning bid for slot '{}' from '{}' because its renderer extension could not be serialized",
                    auction_request.id,
                    slot_id,
                    bid.bidder
                );
                delivery.record_drop("renderer_extension_serialization_failed");
                continue;
            };
            (None, Some(ext))
        } else {
            log::warn!(
                "Auction {}: skipping winning bid for slot '{}' from '{}' because it has no render source",
                auction_request.id,
                slot_id,
                bid.bidder
            );
            delivery.record_drop("no_render_source");
            continue;
        };

        let openrtb_bid = OpenRtbBid {
            id: bid
                .bid_id
                .clone()
                .or_else(|| Some(format!("{}-{}", bid.bidder, slot_id))),
            impid: Some(slot_id.to_string()),
            price: Some(price),
            adm,
            adid: bid.ad_id.clone(),
            crid: bid.creative_id.clone(),
            w: width,
            h: height,
            adomain: bid.adomain.clone().unwrap_or_default(),
            ext,
            ..Default::default()
        };

        seatbids.push(SeatBid {
            seat: Some(bid.bidder.clone()),
            bid: vec![openrtb_bid],
            ..Default::default()
        });
        delivery.delivered_winner_slots.insert(slot_id.clone());
    }

    // Determine strategy name for response metadata
    let strategy_name = if settings.auction.has_mediator() {
        "parallel_mediation"
    } else {
        "parallel_only"
    };

    // Build per-provider summaries from the orchestration result
    let provider_details: Vec<ProviderSummary> = result
        .provider_responses
        .iter()
        .map(ProviderSummary::from)
        .collect();

    let trusted_server = trace.map(|carry| {
        carry.observe_delivery(&result.winning_bids, &delivery.delivered_winner_slots);
        TraceResponseExt {
            trace_auction: carry
                .transport()
                .unwrap_or_else(TraceAuctionTransportV1::unavailable),
        }
    });

    let response_body = OpenRtbResponse {
        id: Some(auction_request.id.to_string()),
        seatbid: seatbids,
        ext: ResponseExt {
            trusted_server,
            orchestrator: OrchestratorExt {
                strategy: strategy_name.to_string(),
                providers: result.provider_responses.len(),
                total_bids: result.total_bids(),
                time_ms: result.total_time_ms,
                provider_details,
                dropped_winner_count: delivery.dropped_winner_count,
                dropped_winner_reasons: delivery.dropped_winner_reasons.clone(),
            },
        }
        .to_ext(),
        ..Default::default()
    };

    let body_bytes =
        serde_json::to_vec(&response_body).change_context(TrustedServerError::Auction {
            message: "Failed to serialize auction response".to_string(),
        })?;

    let mut response = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(EdgeBody::from(body_bytes))
        .change_context(TrustedServerError::Auction {
            message: "Failed to build auction response".to_string(),
        })?;

    // Signal consent status independently of whether EIDs were resolved.
    if ec_allowed {
        response
            .headers_mut()
            .insert(HEADER_X_TS_EC_CONSENT, HeaderValue::from_static("ok"));
    }

    // Attach EID response headers when consent-gated EIDs are available.
    if let Some(ref eids) = auction_request.user.eids {
        let (encoded, truncated) = encode_eids_header(eids)?;
        let header_val =
            HeaderValue::from_str(&encoded).change_context(TrustedServerError::Auction {
                message: "Failed to encode EIDs header value".to_string(),
            })?;
        response.headers_mut().insert(HEADER_X_TS_EIDS, header_val);
        if truncated {
            response
                .headers_mut()
                .insert(HEADER_X_TS_EIDS_TRUNCATED, HeaderValue::from_static("true"));
        }
    }

    if trace.is_some() {
        enforce_terminal_private_cache_privacy(&mut response);
    }

    Ok(OpenRtbResponseConversion { response, delivery })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auction::plan::{
        AuctionPlan, AuctionPlanConfig, NotificationConfig, ProviderConfig, ProviderId, RoutingMode,
    };
    use crate::auction::routing::route_auction;
    use crate::auction::types::{
        ApsRendererV1, ApsTagType, AuctionResponse, Bid, BidRenderer, BidStatus,
    };
    use crate::openrtb::{Eid, Uid};
    use crate::platform::test_support::noop_services;
    use crate::test_support::logging::RecordCapture;
    use crate::test_support::tests::create_test_settings;
    use http::Method;
    use serde_json::json;
    use std::collections::{BTreeMap, BTreeSet, HashSet};
    use std::str::FromStr as _;

    fn make_request() -> Request<EdgeBody> {
        Request::builder()
            .method(Method::POST)
            .uri("https://publisher.example.com/auction")
            .header(header::USER_AGENT, "Mozilla/5.0 test")
            .body(EdgeBody::empty())
            .expect("should build request")
    }

    fn make_settings() -> Settings {
        create_test_settings()
    }

    fn single_prebid_plan() -> AuctionPlan {
        AuctionPlan::compile(AuctionPlanConfig {
            timeout_ms: 900,
            providers: BTreeMap::from([(
                ProviderId::from_str("pbs-primary").expect("should parse provider ID"),
                ProviderConfig {
                    allow_insecure_http: false,
                    mtls: false,
                    protocol: "openrtb-2.6".to_string(),
                    profile: "prebid-server".to_string(),
                    endpoint: "https://pbs.example.test/openrtb".to_string(),
                    timeout_ms: None,
                    routing: RoutingMode::Explicit,
                    notifications: NotificationConfig::default(),
                    profile_config: json!({}),
                },
            )]),
            bidders: BTreeMap::new(),
            mediator: None,
            request_signing: None,
            mtls_slot: Default::default(),
        })
        .expect("should compile plan")
    }

    fn make_auction_request() -> AuctionRequest {
        AuctionRequest {
            id: "auction-1".to_string(),
            slots: vec![AdSlot {
                id: "div-gpt-top".to_string(),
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
                domain: "publisher.example.com".to_string(),
                page_url: Some("https://publisher.example.com".to_string()),
            },
            user: UserInfo {
                id: Some("ec-id".to_string()),
                consent: Some(ConsentContext::default()),
                eids: None,
            },
            device: None,
            site: None,
            context: HashMap::new(),
        }
    }

    fn make_empty_result() -> OrchestrationResult {
        OrchestrationResult {
            provider_responses: Vec::new(),
            mediator_response: None,
            winning_bids: HashMap::new(),
            total_time_ms: 10,
            metadata: HashMap::new(),
        }
    }

    fn make_bid(slot_id: &str, bidder: &str, price: Option<f64>) -> Bid {
        Bid {
            slot_id: slot_id.to_string(),
            price,
            currency: "USD".to_string(),
            creative: Some("<div>Ad</div>".to_string()),
            adomain: Some(vec!["advertiser.example.com".to_string()]),
            bidder: bidder.to_string(),
            returned_seat: None,
            width: 300,
            height: 250,
            nurl: None,
            burl: None,
            bid_id: Some(format!("{bidder}-{slot_id}")),
            ad_id: None,
            creative_id: Some(format!("{bidder}-creative")),
            renderer: None,
            cache_id: None,
            cache_host: None,
            cache_path: None,
            metadata: HashMap::new(),
        }
    }

    fn make_complete_creative_bid() -> Bid {
        let mut bid = make_bid("div-gpt-top", "appnexus", Some(2.75));
        bid.creative = Some(
            r#"<html><body><a href="https://advertiser.example.com/landing"><img src="https://cdn.example.com/ad.png" style="background-image:url(https://styles.example.com/bg.png)" onerror="auction-handler-marker()"></a><script>auction-script-marker</script></body></html>"#
                .to_string(),
        );
        bid
    }

    fn make_result(bid: Bid) -> OrchestrationResult {
        OrchestrationResult {
            provider_responses: vec![AuctionResponse {
                provider: "prebid".to_string(),
                bids: vec![bid.clone()],
                status: BidStatus::Success,
                response_time_ms: 42,
                metadata: HashMap::new(),
            }],
            mediator_response: None,
            winning_bids: HashMap::from([(bid.slot_id.clone(), bid)]),
            total_time_ms: 50,
            metadata: HashMap::new(),
        }
    }

    fn response_json(response: Response<EdgeBody>) -> JsonValue {
        serde_json::from_slice(&response.into_body().into_bytes().unwrap_or_default())
            .expect("should parse JSON response")
    }

    fn response_adm(response: Response<EdgeBody>) -> String {
        response_json(response)["seatbid"][0]["bid"][0]["adm"]
            .as_str()
            .expect("should serialize adm as a string")
            .to_string()
    }

    fn make_banner_body(config: Option<JsonValue>) -> AdRequest {
        AdRequest {
            ad_units: vec![AdUnit {
                code: "div-gpt-top".to_string(),
                media_types: Some(MediaTypes {
                    banner: Some(BannerUnit {
                        sizes: vec![vec![300, 250], vec![728, 90]],
                    }),
                }),
                bids: Some(vec![
                    BidConfig {
                        bidder: "appnexus".to_string(),
                        params: json!({ "placementId": 123 }),
                    },
                    BidConfig {
                        bidder: "rubicon".to_string(),
                        params: json!({ "accountId": 456 }),
                    },
                ]),
                bidfloor: None,
                bidfloorcur: None,
            }],
            config,
            eids: None,
            forward_only_eids: None,
        }
    }

    fn convert_body_to_auction_request(body: &AdRequest, settings: &Settings) -> AuctionRequest {
        let req = make_request();
        let services = noop_services();

        convert_tsjs_to_auction_request(
            body,
            settings,
            &services,
            &req,
            ConsentContext::default(),
            Some("existing-ec-id"),
            None,
        )
        .expect("should convert banner request")
    }

    #[test]
    fn tsjs_wire_stored_intent_survives_conversion_and_atomic_admission() {
        for (intent, expected_inputs, malformed) in [
            (json!(true), 1, 0),
            (json!(false), 0, 0),
            (json!(null), 0, 1),
        ] {
            let body: AdRequest = serde_json::from_value(json!({
                "adUnits":[{"code":"example-slot","mediaTypes":{"banner":{"sizes":[[300,250]]}},
                    "bids":[{"bidder":"trustedServer","params":{"bidderParams":{},"storedRequest":intent}}]}]
            })).expect("should deserialize wire request");
            let request = convert_body_to_auction_request(&body, &make_settings());
            let routed = route_auction(request, &make_request(), &single_prebid_plan(), None);
            assert_eq!(routed.inputs().len(), expected_inputs);
            assert_eq!(routed.diagnostics().malformed_envelope_count(), malformed);
        }
    }

    #[test]
    fn canonical_tsjs_request_without_bids_feeds_stored_request_router() {
        let body = AdRequest {
            ad_units: vec![AdUnit {
                code: "stored-slot".to_string(),
                media_types: Some(MediaTypes {
                    banner: Some(BannerUnit {
                        sizes: vec![vec![300, 250]],
                    }),
                }),
                bids: None,
                bidfloor: None,
                bidfloorcur: None,
            }],
            config: None,
            eids: None,
            forward_only_eids: None,
        };
        let request = convert_body_to_auction_request(&body, &make_settings());
        let routed = route_auction(request, &make_request(), &single_prebid_plan(), None);

        assert_eq!(routed.inputs().len(), 1);
        assert!(
            routed.inputs()[0].slots()[0].allows_stored_fallback_without_candidates(),
            "canonical empty bidder map should preserve stored-request intent"
        );
    }

    #[test]
    fn response_serializes_prebid_immediate_no_bid_without_error_metadata() {
        let request = make_auction_request();
        let settings = make_settings();
        let mut result = make_empty_result();
        result.provider_responses = vec![AuctionResponse::no_bid("prebid", 0)];

        let response = convert_to_openrtb_response(&result, &settings, &request, false)
            .expect("should serialize immediate no-bid response");
        let json = response_json(response);
        let details = &json["ext"]["orchestrator"]["provider_details"][0];

        assert_eq!(details["name"], "prebid");
        assert_eq!(details["status"], "nobid");
        assert_eq!(details["bid_count"], 0);
        assert_eq!(details["bidders"], json!([]));
        assert!(
            details.get("metadata").is_none(),
            "should omit empty launch/error metadata"
        );
    }

    #[test]
    fn response_includes_eid_headers_when_eids_present() {
        let mut request = make_auction_request();
        request.user.eids = Some(vec![Eid::new(
            "ssp.com".to_owned(),
            vec![Uid {
                id: "uid-1".to_owned(),
                atype: Some(3),
                ext: None,
            }],
        )]);

        let settings = make_settings();
        let result = make_empty_result();

        let response = convert_to_openrtb_response(&result, &settings, &request, true)
            .expect("should build response");

        assert!(
            response.headers().get(&HEADER_X_TS_EIDS).is_some(),
            "should include x-ts-eids header when EIDs are present"
        );
        assert_eq!(
            response
                .headers()
                .get(&HEADER_X_TS_EC_CONSENT)
                .and_then(|v| v.to_str().ok()),
            Some("ok"),
            "should include x-ts-ec-consent: ok when ec_allowed is true"
        );
        assert!(
            response
                .headers()
                .get(&HEADER_X_TS_EIDS_TRUNCATED)
                .is_none(),
            "should not include truncated header for small payload"
        );
    }

    #[test]
    fn response_sets_consent_header_even_without_eids() {
        let request = make_auction_request();
        let settings = make_settings();
        let result = make_empty_result();

        let response = convert_to_openrtb_response(&result, &settings, &request, true)
            .expect("should build response");

        assert_eq!(
            response
                .headers()
                .get(&HEADER_X_TS_EC_CONSENT)
                .and_then(|v| v.to_str().ok()),
            Some("ok"),
            "should set x-ts-ec-consent: ok based on consent, not EID presence"
        );
        assert!(
            response.headers().get(&HEADER_X_TS_EIDS).is_none(),
            "should omit x-ts-eids when no EIDs available"
        );
    }

    #[test]
    fn response_omits_consent_header_when_not_allowed() {
        let request = make_auction_request();
        let settings = make_settings();
        let result = make_empty_result();

        let response = convert_to_openrtb_response(&result, &settings, &request, false)
            .expect("should build response");

        assert!(
            response.headers().get(&HEADER_X_TS_EC_CONSENT).is_none(),
            "should omit x-ts-ec-consent when ec_allowed is false"
        );
        assert!(
            response.headers().get(&HEADER_X_TS_EIDS).is_none(),
            "should omit x-ts-eids when no EIDs available"
        );
    }

    #[test]
    fn response_omits_ec_header_when_ec_id_is_none() {
        let mut request = make_auction_request();
        request.user.id = None;

        let settings = make_settings();
        let result = make_empty_result();

        let response = convert_to_openrtb_response(&result, &settings, &request, false)
            .expect("should build response");

        assert!(
            response.headers().get("x-ts-ec").is_none(),
            "should omit x-ts-ec when no EC ID is available"
        );
    }

    #[test]
    fn publisher_page_url_accepts_publisher_hosts_and_strips_private_components() {
        for (candidate, expected) in [
            (
                "https://publisher.example.com/article?id=1#comments",
                "https://publisher.example.com/article",
            ),
            (
                "http://news.publisher.example.com/nested/story?token=secret",
                "http://news.publisher.example.com/nested/story",
            ),
            (
                "https://www.publisher.example.com/",
                "https://www.publisher.example.com/",
            ),
        ] {
            let request = Request::builder()
                .uri("https://publisher.example.com/auction")
                .header(header::REFERER, candidate)
                .body(EdgeBody::empty())
                .expect("should build request");
            assert_eq!(
                publisher_page_url(&request, "Publisher.Example.Com"),
                expected,
                "should sanitize publisher-owned Referer"
            );
        }
    }

    #[test]
    fn publisher_page_url_rejects_untrusted_or_oversized_referers() {
        let oversized = format!(
            "https://publisher.example.com/{}",
            "x".repeat(MAX_PUBLISHER_PAGE_URL_BYTES)
        );
        for candidate in [
            "https://other.example/article",
            "https://publisher.example.com.evil.example/article",
            "https://evilpublisher.example.com/article",
            "javascript:alert(1)",
            "https://user:password@publisher.example.com/article",
            "not a url",
            &oversized,
        ] {
            let request = Request::builder()
                .uri("https://publisher.example.com/auction")
                .header(header::REFERER, candidate)
                .body(EdgeBody::empty())
                .expect("should build request");
            assert_eq!(
                publisher_page_url(&request, "publisher.example.com"),
                "https://publisher.example.com",
                "should reject {candidate}"
            );
        }
    }

    #[test]
    fn convert_tsjs_to_auction_request_maps_banner_sizes_to_formats() {
        let settings = make_settings();
        let body = make_banner_body(None);
        let auction_request = convert_body_to_auction_request(&body, &settings);

        assert_eq!(auction_request.slots.len(), 1, "should create one slot");
        let slot = &auction_request.slots[0];
        assert_eq!(slot.id, "div-gpt-top", "should preserve ad unit code");
        assert_eq!(
            slot.formats,
            vec![
                AdFormat {
                    width: 300,
                    height: 250,
                    media_type: MediaType::Banner,
                },
                AdFormat {
                    width: 728,
                    height: 90,
                    media_type: MediaType::Banner,
                },
            ],
            "should convert banner sizes to formats"
        );
    }

    /// Deserializes a one-unit `/auction` body whose unit also carries `floor_fields`.
    fn floored_wire_body(floor_fields: &JsonValue) -> AdRequest {
        let mut unit = json!({
            "code": "div-gpt-top",
            "mediaTypes": { "banner": { "sizes": [[300, 250]] } },
            "bids": [{ "bidder": "trustedServer", "params": {} }]
        });
        for (key, value) in floor_fields
            .as_object()
            .expect("should pass floor fields as an object")
        {
            unit[key] = value.clone();
        }
        serde_json::from_value(json!({ "adUnits": [unit] }))
            .expect("should deserialize any floor field types")
    }

    #[test]
    fn convert_tsjs_to_auction_request_maps_valid_floor_to_floor_price() {
        let settings = make_settings();
        for (floor_fields, expected) in [
            (json!({ "bidfloor": 1.25, "bidfloorcur": "USD" }), 1.25),
            (json!({ "bidfloor": 0.5 }), 0.5),
            (json!({ "bidfloor": 2, "bidfloorcur": null }), 2.0),
            (json!({ "bidfloor": 0.0, "bidfloorcur": "USD" }), 0.0),
        ] {
            let body = floored_wire_body(&floor_fields);

            let auction_request = convert_body_to_auction_request(&body, &settings);

            assert_eq!(
                auction_request.slots[0].floor_price,
                Some(expected),
                "should map {floor_fields} to the slot floor price"
            );
        }
    }

    #[test]
    fn convert_tsjs_to_auction_request_ignores_invalid_floors() {
        let settings = make_settings();
        for (floor_fields, expected_log) in [
            (
                json!({ "bidfloor": -0.01, "bidfloorcur": "USD" }),
                "not a finite value >= 0",
            ),
            (
                json!({ "bidfloor": 1.0, "bidfloorcur": "EUR" }),
                "currency other than USD",
            ),
            (
                json!({ "bidfloor": "1.0", "bidfloorcur": "USD" }),
                "not a JSON number",
            ),
            (json!({ "bidfloor": true }), "not a JSON number"),
            (json!({ "bidfloor": { "floor": 1.0 } }), "not a JSON number"),
            (json!({ "bidfloor": [1.0] }), "not a JSON number"),
            (
                json!({ "bidfloor": 1.0, "bidfloorcur": 840 }),
                "bidfloorcur that is not a string",
            ),
            (
                json!({ "bidfloor": 1.0, "bidfloorcur": ["USD"] }),
                "bidfloorcur that is not a string",
            ),
        ] {
            let records = RecordCapture::start();
            let body = floored_wire_body(&floor_fields);

            let auction_request = convert_body_to_auction_request(&body, &settings);

            assert_eq!(
                auction_request.slots.len(),
                1,
                "should still auction the unit with {floor_fields}"
            );
            assert_eq!(
                auction_request.slots[0].floor_price, None,
                "should ignore the floor in {floor_fields}"
            );
            assert!(
                records
                    .take()
                    .iter()
                    .any(|record| record.level == log::Level::Debug
                        && record.message.contains("div-gpt-top")
                        && record.message.contains(expected_log)),
                "should log the ignored floor in {floor_fields} at debug"
            );
        }
    }

    #[test]
    fn convert_tsjs_to_auction_request_leaves_floor_unset_without_bidfloor() {
        let settings = make_settings();
        for floor_fields in [
            json!({}),
            json!({ "bidfloor": null }),
            json!({ "bidfloorcur": "USD" }),
        ] {
            let records = RecordCapture::start();
            let body = floored_wire_body(&floor_fields);

            let auction_request = convert_body_to_auction_request(&body, &settings);

            assert_eq!(
                auction_request.slots[0].floor_price, None,
                "should leave the slot floor unset for {floor_fields}"
            );
            assert!(
                !records
                    .take()
                    .iter()
                    .any(|record| record.message.contains("ignoring")),
                "should not report an ignored floor for {floor_fields}"
            );
        }
    }

    #[test]
    fn auction_body_rejects_a_floor_beyond_the_json_number_range() {
        // `serde_json` rejects a number it cannot hold as `f64` while parsing,
        // before any field type applies, as it would anywhere in the body.
        // Browsers cannot produce one: `JSON.stringify` writes `Infinity` as `null`.
        let result = serde_json::from_slice::<AdRequest>(
            br#"{"adUnits":[{"code":"div-gpt-top","bidfloor":1e400}]}"#,
        );

        assert!(
            result.is_err(),
            "should fail JSON parsing for an out-of-range number"
        );
    }

    #[test]
    fn convert_tsjs_to_auction_request_preserves_bidder_params() {
        let settings = make_settings();
        let body = make_banner_body(None);
        let auction_request = convert_body_to_auction_request(&body, &settings);
        let slot = &auction_request.slots[0];

        assert_eq!(
            slot.bidders.get("appnexus"),
            Some(&json!({ "placementId": 123 })),
            "should preserve bidder params"
        );
        assert_eq!(
            slot.bidders.get("rubicon"),
            Some(&json!({ "accountId": 456 })),
            "should preserve all bidder params"
        );
    }

    #[test]
    fn convert_tsjs_to_auction_request_populates_publisher_user_device_and_site_metadata() {
        let settings = make_settings();
        let body = make_banner_body(None);
        let auction_request = convert_body_to_auction_request(&body, &settings);

        assert_eq!(
            auction_request.publisher.domain, settings.publisher.domain,
            "should copy publisher domain"
        );
        assert_eq!(
            auction_request
                .site
                .as_ref()
                .map(|site| site.domain.as_str()),
            Some(settings.publisher.domain.as_str()),
            "should create site metadata from settings"
        );
        assert_eq!(
            auction_request.user.id.as_deref(),
            Some("existing-ec-id"),
            "should use caller-provided EC ID"
        );
        assert!(
            auction_request.user.consent.is_some(),
            "should preserve consent context"
        );
        assert!(
            auction_request.user.eids.is_none(),
            "should not attach EIDs during request conversion"
        );
        assert_eq!(
            auction_request
                .device
                .as_ref()
                .and_then(|device| device.user_agent.as_deref()),
            Some("Mozilla/5.0 test"),
            "should copy user-agent into device info"
        );
    }

    #[test]
    fn convert_tsjs_to_auction_request_propagates_missing_ec_id() {
        let settings = make_settings();
        let req = make_request();
        let services = noop_services();
        let auction_request = convert_tsjs_to_auction_request(
            &make_banner_body(None),
            &settings,
            &services,
            &req,
            ConsentContext::default(),
            None,
            None,
        )
        .expect("should convert request without EC ID");

        assert!(
            auction_request.user.id.is_none(),
            "should leave user ID unset when caller provides no EC ID"
        );
    }

    #[test]
    fn convert_tsjs_to_auction_request_omits_ec_without_purpose_four_consent() {
        let settings = make_settings();
        let req = make_request();
        let services = noop_services();
        let auction_request = convert_tsjs_to_auction_request(
            &make_banner_body(None),
            &settings,
            &services,
            &req,
            crate::test_support::tests::purpose_one_only_consent(),
            Some("existing-ec-id"),
            None,
        )
        .expect("should convert request with an EC ID");

        assert!(
            auction_request.user.id.is_none(),
            "should not forward the EC as user.id when Purpose 4 is refused"
        );
        let serialized =
            serde_json::to_string(&auction_request).expect("should serialize auction request");
        assert!(
            !serialized.contains("existing-ec-id"),
            "should carry the EC nowhere in the auction request: {serialized}"
        );
    }

    #[test]
    fn convert_tsjs_to_auction_request_filters_context_values() {
        let mut settings = make_settings();
        settings.auction.allowed_context_keys = BTreeSet::from([
            "segments".to_string(),
            "lockr_id".to_string(),
            "count".to_string(),
            "unsupported".to_string(),
        ]);
        let body = make_banner_body(Some(json!({
            "segments": ["seg-a", "seg-b"],
            "lockr_id": "lockr-123",
            "count": 2,
            "unsupported": { "nested": true },
            "blocked": "drop-me"
        })));
        let auction_request = convert_body_to_auction_request(&body, &settings);

        assert_eq!(
            auction_request.context.get("segments"),
            Some(&ContextValue::StringList(vec![
                "seg-a".to_string(),
                "seg-b".to_string()
            ])),
            "should keep allowed string-list context values"
        );
        assert_eq!(
            auction_request.context.get("lockr_id"),
            Some(&ContextValue::Text("lockr-123".to_string())),
            "should keep allowed text context values"
        );
        assert_eq!(
            auction_request.context.get("count"),
            Some(&ContextValue::Number(2.0)),
            "should keep allowed number context values"
        );
        assert!(
            !auction_request.context.contains_key("unsupported"),
            "should drop allowed keys with unsupported value types"
        );
        assert!(
            !auction_request.context.contains_key("blocked"),
            "should drop disallowed context keys"
        );
    }

    fn permutive_bidder_ortb2_config() -> JsonValue {
        json!({
            "permutive_segments": ["10000001", "10000002"],
            "permutive_bidder_ortb2": {
                "exampleBidder": {
                    "user": {
                        "data": [{"name": "permutive.com", "segment": [{"id": "20000001"}]}],
                        "keywords": "p_standard=20000001",
                        "id": "dropped-user-id"
                    },
                    "site": {"ext": {"permutive": {"p_standard": ["20000001"]}}},
                    "device": {"ip": "192.0.2.1"}
                }
            }
        })
    }

    #[test]
    fn convert_tsjs_to_auction_request_parses_allowed_bidder_ortb2() {
        let mut settings = make_settings();
        settings.auction.allowed_context_keys = BTreeSet::from([
            "permutive_segments".to_string(),
            "permutive_bidder_ortb2".to_string(),
        ]);
        let body = make_banner_body(Some(permutive_bidder_ortb2_config()));

        let auction_request = convert_body_to_auction_request(&body, &settings);

        let Some(ContextValue::BidderOrtb2(fragments)) =
            auction_request.context.get("permutive_bidder_ortb2")
        else {
            panic!("should parse the allowed per-bidder value");
        };
        assert_eq!(
            serde_json::to_value(fragments.get("exampleBidder"))
                .expect("should serialize fragment"),
            json!({
                "user": {
                    "data": [{"name": "permutive.com", "segment": [{"id": "20000001"}]}],
                    "keywords": "p_standard=20000001"
                },
                "site": {"ext": {"permutive": {"p_standard": ["20000001"]}}}
            }),
            "should keep admitted paths and drop the rest"
        );
        assert_eq!(
            auction_request.context.get("permutive_segments"),
            Some(&ContextValue::StringList(vec![
                "10000001".to_string(),
                "10000002".to_string()
            ])),
            "should keep existing string-list values unchanged"
        );
    }

    #[test]
    fn convert_tsjs_to_auction_request_drops_bidder_ortb2_unless_allowed() {
        let mut settings = make_settings();
        settings.auction.allowed_context_keys = BTreeSet::from(["permutive_segments".to_string()]);
        let body = make_banner_body(Some(permutive_bidder_ortb2_config()));

        let auction_request = convert_body_to_auction_request(&body, &settings);

        assert!(
            !auction_request
                .context
                .contains_key("permutive_bidder_ortb2"),
            "should drop per-bidder data when its key is not allowed"
        );
        assert!(
            auction_request.context.contains_key("permutive_segments"),
            "should keep the allowed key"
        );
    }

    #[test]
    fn convert_tsjs_to_auction_request_drops_objects_under_other_keys() {
        let mut settings = make_settings();
        settings.auction.allowed_context_keys = BTreeSet::from(["other_integration".to_string()]);
        let fragments = permutive_bidder_ortb2_config()["permutive_bidder_ortb2"].clone();
        let body = make_banner_body(Some(json!({ "other_integration": fragments })));

        let auction_request = convert_body_to_auction_request(&body, &settings);

        assert!(
            auction_request.context.is_empty(),
            "should drop an object under a key other than permutive_bidder_ortb2"
        );
    }

    #[test]
    fn convert_tsjs_to_auction_request_allows_empty_banner_sizes() {
        let settings = make_settings();
        let req = make_request();
        let services = noop_services();
        let body = AdRequest {
            ad_units: vec![AdUnit {
                code: "div-gpt-top".to_string(),
                media_types: Some(MediaTypes {
                    banner: Some(BannerUnit { sizes: vec![] }),
                }),
                bids: None,
                bidfloor: None,
                bidfloorcur: None,
            }],
            config: None,
            eids: None,
            forward_only_eids: None,
        };

        let auction_request = convert_tsjs_to_auction_request(
            &body,
            &settings,
            &services,
            &req,
            ConsentContext::default(),
            Some("existing-ec-id"),
            None,
        )
        .expect("should convert request with empty banner sizes");

        assert_eq!(auction_request.slots.len(), 1, "should create one slot");
        assert!(
            auction_request.slots[0].formats.is_empty(),
            "should preserve current behavior by allowing empty formats"
        );
    }

    #[test]
    fn convert_tsjs_to_auction_request_rejects_banner_sizes_that_are_not_width_height_pairs() {
        let settings = make_settings();
        let req = make_request();
        let services = noop_services();
        let body = AdRequest {
            ad_units: vec![AdUnit {
                code: "div-gpt-top".to_string(),
                media_types: Some(MediaTypes {
                    banner: Some(BannerUnit {
                        sizes: vec![vec![300, 250, 1]],
                    }),
                }),
                bids: None,
                bidfloor: None,
                bidfloorcur: None,
            }],
            config: None,
            eids: None,
            forward_only_eids: None,
        };

        let err = convert_tsjs_to_auction_request(
            &body,
            &settings,
            &services,
            &req,
            ConsentContext::default(),
            Some("existing-ec-id"),
            None,
        )
        .expect_err("should reject malformed banner size");

        assert!(
            format!("{err:?}").contains("Invalid banner size; expected [width, height]"),
            "should explain invalid banner size"
        );
    }

    #[test]
    fn convert_tsjs_to_auction_request_skips_units_without_banner_media() {
        let settings = make_settings();
        let req = make_request();
        let services = noop_services();
        let body = AdRequest {
            ad_units: vec![
                AdUnit {
                    code: "no-media".to_string(),
                    media_types: None,
                    bids: None,
                    bidfloor: None,
                    bidfloorcur: None,
                },
                AdUnit {
                    code: "no-banner".to_string(),
                    media_types: Some(MediaTypes { banner: None }),
                    bids: None,
                    bidfloor: None,
                    bidfloorcur: None,
                },
            ],
            config: None,
            eids: None,
            forward_only_eids: None,
        };

        let auction_request = convert_tsjs_to_auction_request(
            &body,
            &settings,
            &services,
            &req,
            ConsentContext::default(),
            Some("existing-ec-id"),
            None,
        )
        .expect("should skip unsupported media units");

        assert!(
            auction_request.slots.is_empty(),
            "should only create slots for banner media"
        );
    }

    #[test]
    fn convert_to_openrtb_response_serializes_winning_bid_and_orchestrator_ext() {
        let settings = make_settings();
        let auction_request = make_auction_request();
        let result = make_result(make_bid("div-gpt-top", "appnexus", Some(2.75)));

        let response = convert_to_openrtb_response(&result, &settings, &auction_request, true)
            .expect("should convert auction result to OpenRTB response");

        assert_eq!(response.status(), StatusCode::OK, "should return OK");
        assert_eq!(
            response
                .headers()
                .get(&header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/json"),
            "should set JSON content type"
        );
        assert_eq!(
            response
                .headers()
                .get(&HEADER_X_TS_EC_CONSENT)
                .and_then(|v| v.to_str().ok()),
            Some("ok"),
            "should set EC consent header when allowed"
        );
        assert!(
            response.headers().get("x-ts-ec").is_none(),
            "should not emit removed EC ID header"
        );

        let json = response_json(response);
        assert_eq!(json["id"], json!("auction-1"), "should preserve auction ID");
        assert_eq!(
            json["seatbid"][0]["seat"],
            json!("appnexus"),
            "should use bidder as seat"
        );
        let bid = &json["seatbid"][0]["bid"][0];
        assert_eq!(bid["id"], json!("appnexus-div-gpt-top"));
        assert_eq!(bid["impid"], json!("div-gpt-top"));
        assert_eq!(bid["price"], json!(2.75));
        // Rewriting is on by default, and a body-less fragment still receives
        // the creative runtime (prepended), so the markup is carried rather
        // than returned verbatim.
        let adm = bid["adm"].as_str().expect("should serialize adm");
        assert!(
            adm.contains("<div>Ad</div>"),
            "should carry the creative: {adm}"
        );
        assert!(
            adm.contains("/static/tsjs=tsjs-unified.min.js"),
            "should inject the creative runtime into a body-less fragment: {adm}"
        );
        assert_eq!(bid["crid"], json!("appnexus-creative"));
        assert_eq!(bid["w"], json!(300));
        assert_eq!(bid["h"], json!(250));
        assert_eq!(bid["adomain"], json!(["advertiser.example.com"]));
        assert_eq!(
            json["ext"]["orchestrator"]["strategy"],
            json!("parallel_only"),
            "should use default parallel-only strategy"
        );
        assert_eq!(json["ext"]["orchestrator"]["providers"], json!(1));
        assert_eq!(json["ext"]["orchestrator"]["total_bids"], json!(1));
        assert_eq!(json["ext"]["orchestrator"]["time_ms"], json!(50));
        assert_eq!(
            json["ext"]["orchestrator"]["provider_details"][0]["name"],
            json!("prebid"),
            "should include provider summary details"
        );
    }

    #[test]
    fn convert_to_openrtb_response_uses_public_origin_for_creative_rewrites() {
        let mut settings = make_settings();
        settings.publisher.public_origin = Some("https://ads.publisher.example:8443".to_string());
        let auction_request = make_auction_request();
        let mut bid = make_bid("div-gpt-top", "appnexus", Some(2.75));
        bid.creative = Some(
            r#"<body><img src="https://cdn.example.com/ad.png"><a href="https://advertiser.example.com/landing">ad</a></body>"#
                .to_string(),
        );
        let result = make_result(bid);

        let response = convert_to_openrtb_response(&result, &settings, &auction_request, true)
            .expect("should convert rewritten creative");
        let json = response_json(response);
        let adm = json["seatbid"][0]["bid"][0]["adm"]
            .as_str()
            .expect("should serialize creative HTML");
        assert!(adm.contains("https://ads.publisher.example:8443/first-party/proxy?"));
        assert!(adm.contains("https://ads.publisher.example:8443/first-party/click?"));
        assert!(adm.contains("https://ads.publisher.example:8443/static/tsjs="));
    }

    #[test]
    fn convert_to_openrtb_response_rewrites_sanitized_creative_when_enabled() {
        let mut settings = make_settings();
        settings.auction.sanitize_creatives = true;
        settings.auction.rewrite_creatives = true;
        let auction_request = make_auction_request();
        let result = make_result(make_complete_creative_bid());

        let response = convert_to_openrtb_response(&result, &settings, &auction_request, false)
            .expect("should convert creative with rewriting enabled");
        let adm = response_adm(response);

        assert!(
            adm.matches("/first-party/proxy?tsurl=").count() >= 2,
            "should rewrite image and inline CSS URLs through the proxy: {adm}"
        );
        assert!(
            adm.contains("/first-party/click?tsurl="),
            "should rewrite click URLs: {adm}"
        );
        assert!(
            adm.contains("data-tsclick"),
            "should add the click guard attribute: {adm}"
        );
        assert!(
            adm.contains("tsjs-unified.min.js"),
            "should inject the unified creative runtime: {adm}"
        );
        assert!(
            !adm.contains(r#"src="https://cdn.example.com/ad.png""#),
            "should not retain the image URL as a direct attribute: {adm}"
        );
        assert!(
            !adm.contains(r#"href="https://advertiser.example.com/landing""#),
            "should not retain the click URL as a direct attribute: {adm}"
        );
        assert!(
            !adm.contains("url(https://styles.example.com/bg.png)"),
            "should not retain the CSS URL as a direct value: {adm}"
        );
        assert!(
            !adm.contains("auction-script-marker"),
            "should remove malicious script content before rewriting: {adm}"
        );
        assert!(
            !adm.contains("auction-handler-marker") && !adm.contains("onerror"),
            "should remove event handlers before rewriting: {adm}"
        );
    }

    #[test]
    fn convert_to_openrtb_response_can_skip_sanitization_when_disabled() {
        // Sanitization strips every executable element with its inner content, which
        // destroys script-based creatives (the majority of programmatic display).
        // Publishers whose creatives render in a foreign-origin frame — where the
        // markup cannot reach the publisher origin — can opt out and deliver the
        // creative exactly as the bidder returned it.
        let mut settings = make_settings();
        settings.auction.sanitize_creatives = false;
        settings.auction.rewrite_creatives = false;
        let auction_request = make_auction_request();
        let result = make_result(make_complete_creative_bid());

        let original = make_complete_creative_bid()
            .creative
            .expect("should have a creative fixture");

        let response = convert_to_openrtb_response(&result, &settings, &auction_request, false)
            .expect("should convert creative with sanitization disabled");
        let adm = response_adm(response);

        assert_eq!(
            adm, original,
            "should deliver the creative byte-for-byte as the bidder returned it"
        );
    }

    #[test]
    fn convert_to_openrtb_response_rewrites_raw_markup_without_sanitizing() {
        // The fourth mode: rewriting enabled while sanitization stays off. The
        // rewriter converts eligible resource/click URLs on the raw bidder
        // markup and preserves executable content.
        let mut settings = make_settings();
        settings.auction.sanitize_creatives = false;
        settings.auction.rewrite_creatives = true;
        let auction_request = make_auction_request();
        let result = make_result(make_complete_creative_bid());

        let response = convert_to_openrtb_response(&result, &settings, &auction_request, false)
            .expect("should convert creative with rewriting only");
        let adm = response_adm(response);

        assert!(
            adm.contains("/first-party/proxy?tsurl="),
            "should rewrite accepted resource URLs: {adm}"
        );
        assert!(
            adm.contains("/first-party/click?tsurl="),
            "should rewrite accepted click URLs: {adm}"
        );
        assert!(
            adm.contains("auction-script-marker"),
            "should preserve script content when sanitization is disabled: {adm}"
        );
        assert!(
            adm.contains("auction-handler-marker"),
            "should preserve event handlers when sanitization is disabled: {adm}"
        );
    }

    #[test]
    fn convert_to_openrtb_response_wraps_clicks_without_rewriting_assets() {
        let mut settings = make_settings();
        settings.auction.sanitize_creatives = false;
        settings.auction.rewrite_creatives = false;
        settings.auction.rewrite_clicks = Some(true);
        let auction_request = make_auction_request();
        let result = make_result(make_complete_creative_bid());

        let response = convert_to_openrtb_response(&result, &settings, &auction_request, false)
            .expect("should convert creative with click rewriting only");
        let adm = response_adm(response);

        assert!(
            adm.contains("/first-party/click?tsurl=") && adm.contains("data-tsclick"),
            "should wrap the landing link: {adm}"
        );
        assert!(
            !adm.contains("/first-party/proxy?tsurl="),
            "should not proxy any asset: {adm}"
        );
        assert!(
            adm.contains(r#"src="https://cdn.example.com/ad.png""#),
            "should keep the image URL direct: {adm}"
        );
        assert!(
            adm.contains("tsjs-unified.min.js"),
            "should inject the creative runtime for the click guard: {adm}"
        );
    }

    #[test]
    fn sanitize_creatives_defaults_to_disabled() {
        let config = crate::auction_config_types::AuctionConfig::default();
        assert!(
            !config.sanitize_creatives,
            "sanitization is opt-in: it blanks script-based creatives"
        );
        assert!(
            config.rewrite_creatives,
            "creative URL rewriting stays enabled by default"
        );
    }

    #[test]
    fn convert_to_openrtb_response_can_skip_rewriting_while_sanitizing() {
        // The two controls are independent: sanitization can stay on while URL
        // rewriting is off.
        let mut settings = make_settings();
        settings.auction.rewrite_creatives = false;
        settings.auction.sanitize_creatives = true;
        let auction_request = make_auction_request();
        let result = make_result(make_complete_creative_bid());

        let response = convert_to_openrtb_response(&result, &settings, &auction_request, false)
            .expect("should convert creative with rewriting disabled");
        let adm = response_adm(response);

        assert!(
            adm.contains(r#"src="https://cdn.example.com/ad.png""#),
            "should retain the sanitizer-accepted image URL: {adm}"
        );
        assert!(
            adm.contains(r#"href="https://advertiser.example.com/landing""#),
            "should retain the sanitizer-accepted click URL: {adm}"
        );
        assert!(
            adm.contains("url(https://styles.example.com/bg.png)"),
            "should retain the sanitizer-accepted CSS URL: {adm}"
        );
        assert!(
            !adm.contains("/first-party/proxy"),
            "should not rewrite resource URLs: {adm}"
        );
        assert!(
            !adm.contains("/first-party/click"),
            "should not rewrite click URLs: {adm}"
        );
        assert!(
            !adm.contains("data-tsclick"),
            "should not add the click guard attribute: {adm}"
        );
        assert!(
            !adm.contains("tsjs-unified.min.js"),
            "should not inject the unified creative runtime: {adm}"
        );
        assert!(
            !adm.contains("auction-script-marker"),
            "should still remove malicious script content: {adm}"
        );
        assert!(
            !adm.contains("auction-handler-marker") && !adm.contains("onerror"),
            "should still remove event handlers: {adm}"
        );
    }

    #[test]
    fn convert_to_openrtb_response_preserves_aps_debug_metadata() {
        let settings = make_settings();
        let auction_request = make_auction_request();
        let bid = make_bid("div-gpt-top", "aps", Some(2.75));
        let debug = json!({
            "httpcalls": {
                "aps": [{
                    "requestbody": "{\"id\":\"fictional-auction\"}",
                    "requestheaders": {"content-type": ["application/json"]},
                    "responsebody": "{\"seatbid\":[]}",
                    "responseheaders": {"content-type": ["application/json"]},
                    "status": 200,
                    "uri": "https://aps.example/openrtb"
                }]
            }
        });
        let result = OrchestrationResult {
            provider_responses: vec![AuctionResponse {
                provider: "aps".to_string(),
                bids: vec![bid.clone()],
                status: BidStatus::Success,
                response_time_ms: 42,
                metadata: HashMap::from([("debug".to_string(), debug.clone())]),
            }],
            mediator_response: None,
            winning_bids: HashMap::from([(bid.slot_id.clone(), bid)]),
            total_time_ms: 50,
            metadata: HashMap::new(),
        };

        let response = convert_to_openrtb_response(&result, &settings, &auction_request, false)
            .expect("should convert APS response with debug metadata");
        let json = response_json(response);

        assert_eq!(
            json["ext"]["orchestrator"]["provider_details"][0]["metadata"]["debug"], debug,
            "should preserve APS debug metadata in the auction response"
        );
    }

    #[test]
    fn convert_to_openrtb_response_skips_invalid_winners_without_dropping_valid_slots() {
        // Sanitization is opt-in, so enable it here: script-only markup is what
        // makes the `rejected` and `renderer` fixtures below reach the
        // processing-rejected path. Left at the default they would survive
        // processing as ordinary (script-bearing) creatives.
        let mut settings = make_settings();
        settings.auction.sanitize_creatives = true;
        let auction_request = make_auction_request();
        let mut missing = make_bid("missing", "invalid", Some(3.0));
        missing.creative = None;
        let mut whitespace = make_bid("whitespace", "invalid", Some(2.9));
        whitespace.creative = Some(" \n\t ".to_string());
        let mut rejected = make_bid("rejected", "invalid", Some(2.8));
        rejected.creative = Some("<script>reject()</script>".to_string());
        let unpriced = make_bid("unpriced", "invalid", None);
        let ordinary = make_bid("ordinary", "appnexus", Some(2.75));
        let mut renderer = make_bid("renderer", "aps", Some(2.5));
        renderer.creative = Some("<script>reject()</script>".to_string());
        renderer.bid_id = Some("upstream-renderer-bid".to_string());
        renderer.creative_id = None;
        renderer.renderer = Some(BidRenderer::Aps(ApsRendererV1 {
            version: 1,
            account_id: "example-account".to_string(),
            bid_id: "upstream-renderer-bid".to_string(),
            creative_id: None,
            tag_type: ApsTagType::Iframe,
            creative_url: "https://creative.example/render".to_string(),
            aax_response: "fictional-base64".to_string(),
            width: 300,
            height: 250,
        }));
        let result = OrchestrationResult {
            provider_responses: vec![],
            mediator_response: None,
            winning_bids: HashMap::from([
                (missing.slot_id.clone(), missing),
                (whitespace.slot_id.clone(), whitespace),
                (rejected.slot_id.clone(), rejected),
                (unpriced.slot_id.clone(), unpriced),
                (ordinary.slot_id.clone(), ordinary),
                (renderer.slot_id.clone(), renderer),
            ]),
            total_time_ms: 50,
            metadata: HashMap::new(),
        };

        let conversion =
            convert_to_openrtb_response_with_report(&result, &settings, &auction_request, false)
                .expect("should omit invalid winners and preserve valid slots");
        assert_eq!(
            conversion.delivery.delivered_winner_slots,
            HashSet::from(["ordinary".to_string(), "renderer".to_string()]),
            "should report only serialized winners as delivered"
        );
        assert_eq!(conversion.delivery.dropped_winner_count, 4);
        assert_eq!(
            conversion.delivery.dropped_winner_reasons["no_render_source"],
            2
        );
        assert_eq!(
            conversion.delivery.dropped_winner_reasons["no_decoded_price"],
            1
        );
        assert_eq!(
            conversion.delivery.dropped_winner_reasons["creative_processing_rejected"],
            1
        );
        let json = response_json(conversion.response);
        let bids: Vec<&JsonValue> = json["seatbid"]
            .as_array()
            .expect("should include valid seatbids")
            .iter()
            .map(|seatbid| &seatbid["bid"][0])
            .collect();

        assert_eq!(bids.len(), 2, "should omit only invalid winners");
        assert_eq!(json["ext"]["orchestrator"]["dropped_winner_count"], 4);
        assert_eq!(
            json["ext"]["orchestrator"]["dropped_winner_reasons"]["no_render_source"],
            2
        );
        assert_eq!(
            json["ext"]["orchestrator"]["dropped_winner_reasons"]["no_decoded_price"],
            1
        );
        assert_eq!(
            json["ext"]["orchestrator"]["dropped_winner_reasons"]["creative_processing_rejected"],
            1
        );
        let ordinary = bids
            .iter()
            .find(|bid| bid["impid"] == "ordinary")
            .expect("should preserve ordinary winner");
        assert!(
            ordinary["adm"]
                .as_str()
                .is_some_and(|adm| adm.contains("<div>Ad</div>")),
            "should preserve ordinary creative markup: {}",
            ordinary["adm"]
        );
        let renderer = bids
            .iter()
            .find(|bid| bid["impid"] == "renderer")
            .expect("should preserve renderer winner");
        assert!(renderer.get("adm").is_none(), "should omit renderer adm");
        assert!(
            renderer.get("crid").is_none(),
            "should omit absent upstream crid"
        );
        assert_eq!(renderer["id"], "upstream-renderer-bid");
        assert!(renderer.get("ext").is_some(), "should include renderer ext");
    }

    #[test]
    fn convert_to_openrtb_response_prefers_creative_when_both_render_sources_exist() {
        let settings = make_settings();
        let auction_request = make_auction_request();
        let mut bid = make_bid("div-gpt-top", "aps", Some(2.75));
        bid.renderer = Some(BidRenderer::Aps(ApsRendererV1 {
            version: 1,
            account_id: "example-account".to_string(),
            bid_id: "fictional-bid".to_string(),
            creative_id: None,
            tag_type: ApsTagType::Iframe,
            creative_url: "https://creative.example/render".to_string(),
            aax_response: "fictional-base64".to_string(),
            width: 300,
            height: 250,
        }));
        let result = make_result(bid);

        let response = convert_to_openrtb_response(&result, &settings, &auction_request, false)
            .expect("should prefer ordinary creative markup");
        let json = response_json(response);
        let bid = &json["seatbid"][0]["bid"][0];

        // Rewriting is on by default and a body-less fragment still receives the
        // creative runtime, so the markup is carried rather than returned verbatim.
        let adm = bid["adm"].as_str().expect("should serialize adm");
        assert!(
            adm.contains("<div>Ad</div>"),
            "should carry the creative markup: {adm}"
        );
        assert!(
            bid.get("ext").is_none(),
            "should omit renderer extension when creative markup wins precedence"
        );
    }

    #[test]
    fn convert_to_openrtb_response_emits_typed_aps_renderer_without_adm() {
        let settings = make_settings();
        let auction_request = make_auction_request();
        let mut bid = make_bid("div-gpt-top", "aps", Some(2.75));
        bid.creative = None;
        bid.bid_id = Some("fictional-bid".to_string());
        bid.ad_id = Some("fictional-ad".to_string());
        bid.creative_id = Some("fictional-creative".to_string());
        bid.renderer = Some(BidRenderer::Aps(ApsRendererV1 {
            version: 1,
            account_id: "example-account".to_string(),
            bid_id: "fictional-bid".to_string(),
            creative_id: Some("fictional-creative".to_string()),
            tag_type: ApsTagType::Iframe,
            creative_url: "https://creative.example/render".to_string(),
            aax_response: "fictional-base64".to_string(),
            width: 300,
            height: 250,
        }));
        let result = make_result(bid);

        let response = convert_to_openrtb_response(&result, &settings, &auction_request, false)
            .expect("should convert APS renderer bid");
        let json = response_json(response);
        let bid = json["seatbid"][0]["bid"][0]
            .as_object()
            .expect("should serialize bid object");

        assert!(
            !bid.contains_key("adm"),
            "should omit adm for renderer bids"
        );
        assert_eq!(bid["id"], json!("fictional-bid"));
        assert_eq!(json["seatbid"][0]["seat"], json!("aps"));
        assert_eq!(bid["adid"], json!("fictional-ad"));
        assert_eq!(bid["crid"], json!("fictional-creative"));
        assert_eq!(
            bid["ext"]["trusted_server"]["renderer"]["type"],
            json!("aps")
        );
        assert_eq!(
            bid["ext"]["trusted_server"]["renderer"]["bidId"],
            json!("fictional-bid")
        );
    }

    #[test]
    fn convert_to_openrtb_response_omits_missing_adomain() {
        let settings = make_settings();
        let auction_request = make_auction_request();
        let mut bid = make_bid("div-gpt-top", "appnexus", Some(2.75));
        bid.adomain = None;
        let result = make_result(bid);

        let response = convert_to_openrtb_response(&result, &settings, &auction_request, false)
            .expect("should convert bid without advertiser domains");

        assert_eq!(response.status(), StatusCode::OK, "should return OK");
        let json = response_json(response);
        let bid = json["seatbid"][0]["bid"][0]
            .as_object()
            .expect("should serialize bid as object");
        assert!(
            !bid.contains_key("adomain"),
            "should preserve current wire format by omitting empty adomain"
        );
    }

    #[test]
    fn convert_to_openrtb_response_allows_empty_winning_bids() {
        let settings = make_settings();
        let auction_request = make_auction_request();
        let result = OrchestrationResult {
            provider_responses: vec![],
            mediator_response: None,
            winning_bids: HashMap::new(),
            total_time_ms: 50,
            metadata: HashMap::new(),
        };

        let response = convert_to_openrtb_response(&result, &settings, &auction_request, false)
            .expect("should convert auction result without winning bids");

        assert_eq!(response.status(), StatusCode::OK, "should return OK");
        let json = response_json(response);
        assert!(
            json.get("seatbid").is_none(),
            "should preserve current wire format by omitting empty seatbid"
        );
        assert_eq!(
            json["ext"]["orchestrator"]["total_bids"],
            json!(0),
            "should report zero total bids"
        );
    }

    #[test]
    fn convert_to_openrtb_response_serializes_multiple_winning_bids() {
        let settings = make_settings();
        let auction_request = make_auction_request();
        let top_bid = make_bid("div-gpt-top", "appnexus", Some(2.75));
        let mut sidebar_bid = make_bid("div-gpt-sidebar", "rubicon", Some(1.25));
        sidebar_bid.creative = Some("<div>Sidebar</div>".to_string());
        let result = OrchestrationResult {
            provider_responses: vec![AuctionResponse {
                provider: "prebid".to_string(),
                bids: vec![top_bid.clone(), sidebar_bid.clone()],
                status: BidStatus::Success,
                response_time_ms: 42,
                metadata: HashMap::new(),
            }],
            mediator_response: None,
            winning_bids: HashMap::from([
                (top_bid.slot_id.clone(), top_bid),
                (sidebar_bid.slot_id.clone(), sidebar_bid),
            ]),
            total_time_ms: 50,
            metadata: HashMap::new(),
        };

        let response = convert_to_openrtb_response(&result, &settings, &auction_request, false)
            .expect("should convert multiple winning bids");
        let json = response_json(response);
        let seatbids = json["seatbid"]
            .as_array()
            .expect("should serialize seatbid array");

        assert_eq!(seatbids.len(), 2, "should emit one seatbid per winner");

        let top_seatbid = seatbids
            .iter()
            .find(|seatbid| seatbid["bid"][0]["impid"].as_str() == Some("div-gpt-top"))
            .expect("should include top slot seatbid");
        assert_eq!(
            top_seatbid["seat"],
            json!("appnexus"),
            "should preserve top bidder as seat"
        );
        let top_bid = &top_seatbid["bid"][0];
        assert_eq!(
            top_bid["id"],
            json!("appnexus-div-gpt-top"),
            "should preserve top bid ID"
        );
        assert_eq!(
            top_bid["impid"],
            json!("div-gpt-top"),
            "should preserve top slot impid"
        );
        assert_eq!(top_bid["price"], json!(2.75), "should preserve top price");
        assert!(
            top_bid["adm"]
                .as_str()
                .is_some_and(|adm| adm.contains("<div>Ad</div>")),
            "should preserve top creative: {}",
            top_bid["adm"]
        );

        let sidebar_seatbid = seatbids
            .iter()
            .find(|seatbid| seatbid["bid"][0]["impid"].as_str() == Some("div-gpt-sidebar"))
            .expect("should include sidebar slot seatbid");
        assert_eq!(
            sidebar_seatbid["seat"],
            json!("rubicon"),
            "should preserve sidebar bidder as seat"
        );
        let sidebar_bid = &sidebar_seatbid["bid"][0];
        assert_eq!(
            sidebar_bid["id"],
            json!("rubicon-div-gpt-sidebar"),
            "should preserve sidebar bid ID"
        );
        assert_eq!(
            sidebar_bid["impid"],
            json!("div-gpt-sidebar"),
            "should preserve sidebar slot impid"
        );
        assert_eq!(
            sidebar_bid["price"],
            json!(1.25),
            "should preserve sidebar price"
        );
        assert!(
            sidebar_bid["adm"]
                .as_str()
                .is_some_and(|adm| adm.contains("<div>Sidebar</div>")),
            "should preserve sidebar creative: {}",
            sidebar_bid["adm"]
        );
        assert_eq!(
            json["ext"]["orchestrator"]["total_bids"],
            json!(2),
            "should count both provider bids"
        );
    }

    #[test]
    fn convert_to_openrtb_response_uses_parallel_mediation_when_mediator_configured() {
        let mut settings = make_settings();
        settings.auction.mediator = Some("adserver_mock".to_string());
        let auction_request = make_auction_request();
        let result = make_result(make_bid("div-gpt-top", "appnexus", Some(2.75)));

        let response = convert_to_openrtb_response(&result, &settings, &auction_request, false)
            .expect("should convert auction result to OpenRTB response");
        let json = response_json(response);

        assert_eq!(
            json["ext"]["orchestrator"]["strategy"],
            json!("parallel_mediation"),
            "should use mediation strategy when mediator is configured"
        );
    }

    #[test]
    fn convert_to_openrtb_response_drops_winning_bid_without_price() {
        let settings = make_settings();
        let auction_request = make_auction_request();
        let result = make_result(make_bid("div-gpt-top", "appnexus", None));

        let conversion =
            convert_to_openrtb_response_with_report(&result, &settings, &auction_request, false)
                .expect("should omit a winner without a decoded price");
        assert!(conversion.delivery.delivered_winner_slots.is_empty());
        assert_eq!(conversion.delivery.dropped_winner_count, 1);
        assert_eq!(
            conversion.delivery.dropped_winner_reasons["no_decoded_price"], 1,
            "should report the omitted malformed winner"
        );
    }

    #[test]
    fn convert_to_openrtb_response_omits_out_of_range_dimensions() {
        let settings = make_settings();
        let auction_request = make_auction_request();
        let mut bid = make_bid("div-gpt-top", "appnexus", Some(2.75));
        bid.width = u32::MAX;
        bid.height = u32::MAX;
        let result = make_result(bid);

        let response = convert_to_openrtb_response(&result, &settings, &auction_request, false)
            .expect("should convert bid with out-of-range OpenRTB dimensions");
        let json = response_json(response);
        let bid = &json["seatbid"][0]["bid"][0];

        assert!(bid.get("w").is_none(), "should omit out-of-range width");
        assert!(bid.get("h").is_none(), "should omit out-of-range height");
    }
    mod trace_slot_conversion_api_transport_tests {
        use super::*;
        use crate::response_privacy::TerminalPrivateResponse;
        use crate::trace::{TraceAuctionSource, TraceAuctionTerminalStatus, TraceProviderRole};

        fn observed(request: &AuctionRequest, result: &OrchestrationResult) -> TraceAuctionCarry {
            let carry = TraceAuctionCarry::capture_if_enabled(
                true,
                TraceAuctionSource::AuctionApi,
                &request.slots,
            )
            .expect("should capture the active API auction");
            for response in &result.provider_responses {
                let call = carry.launch_provider(TraceProviderRole::Bidder);
                carry.observe_response(call, response);
            }
            carry.finish(TraceAuctionTerminalStatus::Completed, None);
            carry
        }

        #[test]
        fn trace_slot_conversion_api_uses_actual_delivery_dispositions_and_preserves_bids() {
            for deliverable in [false, true] {
                let settings = make_settings();
                let auction = make_auction_request();
                let mut bid = make_bid("div-gpt-top", "private-bidder-sentinel", Some(1.0));
                if !deliverable {
                    bid.creative = None;
                }
                let result = make_result(bid);
                let carry = observed(&auction, &result);
                let token = carry.token();
                let baseline = response_json(
                    convert_to_openrtb_response(&result, &settings, &auction, false)
                        .expect("should produce ordinary baseline bids"),
                );

                let conversion = convert_to_openrtb_response_with_trace(
                    &result,
                    &settings,
                    &auction,
                    false,
                    Some(&carry),
                )
                .expect("should preserve ordinary response conversion");

                assert_eq!(
                    conversion
                        .response
                        .headers()
                        .get(header::CACHE_CONTROL)
                        .and_then(|header| header.to_str().ok()),
                    Some("no-store, private"),
                    "should make evidence-bearing API responses terminal-private"
                );
                assert!(
                    conversion
                        .response
                        .extensions()
                        .get::<TerminalPrivateResponse>()
                        .is_some(),
                    "should retain ordinary ads/identity finalization with terminal privacy"
                );
                let actual = response_json(conversion.response);
                assert_eq!(
                    actual["seatbid"], baseline["seatbid"],
                    "should preserve actual bids and seats"
                );
                assert_eq!(
                    actual["ext"]["orchestrator"], baseline["ext"]["orchestrator"],
                    "should preserve existing orchestrator extension"
                );
                let transport = &actual["ext"]["trusted_server"]["trace_auction"];
                assert_eq!(
                    transport["evidence"]["diagnostic_auction_id"],
                    token.as_str(),
                    "should publish the original pre-dispatch token"
                );
                assert_eq!(
                    transport["evidence"]["slots"][0]["candidate"],
                    if deliverable {
                        "selected"
                    } else {
                        "selected_unrenderable"
                    },
                    "should use the definitive conversion delivery set"
                );
                assert!(
                    !transport.to_string().contains("private-bidder-sentinel"),
                    "should exclude ordinary bidder identities from evidence"
                );
            }
        }

        #[test]
        fn trace_slot_conversion_api_projection_failure_preserves_normal_bids() {
            let settings = make_settings();
            let mut auction = make_auction_request();
            // The ordinary auction may retain its full work; only public trace
            // omission-counter overflow fails the diagnostic projection.
            auction.slots[0].formats = vec![
                AdFormat {
                    width: 300,
                    height: 250,
                    media_type: MediaType::Banner
                };
                usize::from(u16::MAX) + 17
            ];
            let result = make_result(make_bid("div-gpt-top", "fictional-bidder", Some(1.0)));
            let carry = observed(&auction, &result);
            let baseline = response_json(
                convert_to_openrtb_response(&result, &settings, &auction, false)
                    .expect("should preserve ordinary bids without trace"),
            );

            let conversion = convert_to_openrtb_response_with_trace(
                &result,
                &settings,
                &auction,
                false,
                Some(&carry),
            )
            .expect("should not fail bids on trace projection failure");

            let actual = response_json(conversion.response);
            assert_eq!(
                actual["seatbid"], baseline["seatbid"],
                "should preserve ordinary bids after bounded projection fails"
            );
            assert_eq!(
                actual["ext"]["trusted_server"]["trace_auction"],
                json!({"schema_version":1,"unavailable_reason":"evidence_projection_failed"}),
                "should publish only the exact exclusive unavailable envelope"
            );
        }

        #[test]
        fn trace_slot_conversion_api_absent_gate_keeps_ordinary_response_and_headers() {
            let settings = make_settings();
            let auction = make_auction_request();
            let result = make_empty_result();

            let conversion =
                convert_to_openrtb_response_with_trace(&result, &settings, &auction, false, None)
                    .expect("should preserve trace-off conversion");

            assert!(
                !conversion
                    .response
                    .headers()
                    .contains_key(header::CACHE_CONTROL),
                "should not change ordinary cache policy when trace is absent"
            );
            let actual = response_json(conversion.response);
            assert!(
                actual["ext"].get("trusted_server").is_none(),
                "should allocate no public trace member when the base gate is absent"
            );
        }
    }
}

#[cfg(test)]
mod convert_tests {
    use super::*;
    use crate::consent::ConsentContext;
    use crate::platform::test_support::noop_services;
    use crate::test_support::tests::crate_test_settings_str;
    use http::Method;

    fn make_settings() -> Settings {
        Settings::from_toml(&crate_test_settings_str()).expect("should parse test settings")
    }

    fn make_req() -> Request<EdgeBody> {
        Request::builder()
            .method(Method::POST)
            .uri("https://test-publisher.com/auction")
            .body(EdgeBody::empty())
            .expect("should build test request")
    }

    fn call_convert(body: &AdRequest) -> AuctionRequest {
        let settings = make_settings();
        let services = noop_services();
        let req = make_req();
        convert_tsjs_to_auction_request(
            body,
            &settings,
            &services,
            &req,
            ConsentContext::default(),
            Some("test-ec-id"),
            None,
        )
        .expect("should convert without error")
    }

    #[test]
    fn no_bids_produces_empty_bidders_map() {
        // An ad unit with no `bids` array must produce an empty bidders map.
        // An empty bidders map triggers the PBS stored-request fallback:
        // the PBS provider sets imp.ext.prebid.storedrequest = { id: "<code>" }.
        let body = AdRequest {
            ad_units: vec![AdUnit {
                code: "atf_sidebar_ad".to_string(),
                media_types: Some(MediaTypes {
                    banner: Some(BannerUnit {
                        sizes: vec![vec![300, 250]],
                    }),
                }),
                bids: None,
                bidfloor: None,
                bidfloorcur: None,
            }],
            config: None,
            eids: None,
            forward_only_eids: None,
        };

        let auction_request = call_convert(&body);

        assert_eq!(auction_request.slots.len(), 1, "should have one slot");
        let slot = &auction_request.slots[0];
        assert_eq!(slot.id, "atf_sidebar_ad", "slot id should match unit code");
        assert!(
            slot.bidders.is_empty(),
            "absent bids array should yield empty bidders map (PBS stored-request path)"
        );
    }

    #[test]
    fn inline_bids_populate_bidders_map() {
        // When bids are supplied, each bidder+params pair should appear in the
        // slot's bidders map so PBS receives inline params.
        let body = AdRequest {
            ad_units: vec![AdUnit {
                code: "homepage_header_ad".to_string(),
                media_types: Some(MediaTypes {
                    banner: Some(BannerUnit {
                        sizes: vec![vec![970, 90]],
                    }),
                }),
                bids: Some(vec![BidConfig {
                    bidder: "kargo".to_string(),
                    params: serde_json::json!({ "placementId": "client_123" }),
                }]),
                bidfloor: None,
                bidfloorcur: None,
            }],
            config: None,
            eids: None,
            forward_only_eids: None,
        };

        let auction_request = call_convert(&body);

        let slot = &auction_request.slots[0];
        assert!(
            slot.bidders.contains_key("kargo"),
            "kargo bidder should be present in slot bidders map"
        );
        assert_eq!(
            slot.bidders["kargo"]["placementId"], "client_123",
            "bidder params should be forwarded verbatim"
        );
    }

    #[test]
    fn config_allowed_key_passes_through() {
        // Keys in auction.allowed_context_keys must reach the auction context.
        // The test settings do not set allowed_context_keys so the default
        // (empty) applies — verify a key is NOT present rather than IS.
        // To test the allow-list, inject a key via a custom settings string.
        let settings_str = format!(
            "{}\n[auction]\nallowed_context_keys = [\"permutive_segments\"]\n",
            crate_test_settings_str()
        );
        let settings = Settings::from_toml(&settings_str).expect("should parse");
        let services = noop_services();
        let req = make_req();

        let body = AdRequest {
            ad_units: vec![],
            config: Some(serde_json::json!({
                "permutive_segments": ["seg1", "seg2"],
                "disallowed_key": "should be dropped",
            })),
            eids: None,
            forward_only_eids: None,
        };

        let auction_request = convert_tsjs_to_auction_request(
            &body,
            &settings,
            &services,
            &req,
            ConsentContext::default(),
            Some("test-ec-id"),
            None,
        )
        .expect("should convert");

        assert!(
            auction_request.context.contains_key("permutive_segments"),
            "allowed key should be in auction context"
        );
        assert!(
            !auction_request.context.contains_key("disallowed_key"),
            "unlisted key should be dropped"
        );
    }

    #[test]
    fn invalid_banner_size_returns_error() {
        // Banner sizes must be [width, height] pairs; a 3-element size is invalid.
        let body = AdRequest {
            ad_units: vec![AdUnit {
                code: "bad_slot".to_string(),
                media_types: Some(MediaTypes {
                    banner: Some(BannerUnit {
                        sizes: vec![vec![300, 250, 99]], // invalid — 3 elements
                    }),
                }),
                bids: None,
                bidfloor: None,
                bidfloorcur: None,
            }],
            config: None,
            eids: None,
            forward_only_eids: None,
        };

        let settings = make_settings();
        let services = noop_services();
        let req = make_req();
        let result = convert_tsjs_to_auction_request(
            &body,
            &settings,
            &services,
            &req,
            ConsentContext::default(),
            Some("test-ec-id"),
            None,
        );

        assert!(
            result.is_err(),
            "3-element banner size should return an error"
        );
    }
}

#[cfg(test)]
mod trace_slot_conversion_tests {
    use super::*;
    use crate::platform::test_support::noop_services;
    use crate::test_support::tests::create_test_settings;
    use crate::trace::{TraceClientSlotRefs, TraceSlotRef};
    use serde_json::json;

    const FIRST: &str = "ts-slot-00000000-0000-4000-8000-000000000001";
    const SECOND: &str = "ts-slot-00000000-0000-4000-8000-000000000002";

    fn convert(raw: &[u8]) -> (AuctionRequest, Vec<Option<TraceSlotRef>>) {
        let body: AdRequest =
            serde_json::from_slice(raw).expect("should preserve ordinary request acceptance");
        let settings = create_test_settings();
        let services = noop_services();
        let mut request = Request::new(EdgeBody::empty());
        let baseline = convert_tsjs_to_auction_request(
            &body,
            &settings,
            &services,
            &request,
            ConsentContext::default(),
            None,
            None,
        )
        .expect("should accept the ordinary request");
        let refs = TraceClientSlotRefs::from_raw(raw);
        request.extensions_mut().insert(refs.clone());

        let converted = convert_tsjs_to_auction_request(
            &body,
            &settings,
            &services,
            &request,
            ConsentContext::default(),
            None,
            None,
        )
        .expect("should not reject optional trace input");

        assert_eq!(
            serde_json::to_value(&converted.slots).expect("should serialize converted slots"),
            serde_json::to_value(&baseline.slots).expect("should serialize baseline slots"),
            "should keep ordinary slot acceptance, ordering, formats and bidder params"
        );
        let accepted = refs
            .accepted_refs()
            .expect("should retain request-local occurrence observations");
        assert_eq!(
            accepted.len(),
            converted.slots.len(),
            "should bind in the exact accepted slots.push branch"
        );
        (converted, accepted)
    }

    #[test]
    fn trace_slot_conversion_follows_accepted_occurrences_after_filtering_and_grouping() {
        let raw = serde_json::to_vec(&json!({"adUnits":[
            {"code":"filtered","mediaTypes":{"video":{}},"ext":{"trusted_server":{"trace_slot_ref":SECOND}}},
            {"code":"duplicate-code","mediaTypes":{"banner":{"sizes":[[300,250]]}},"bids":[{"bidder":"fictional-a","params":{"zone":1}},{"bidder":"fictional-b","params":{"zone":2}}],"ext":{"trusted_server":{"trace_slot_ref":FIRST}}},
            {"code":"filtered-again","ext":{"trusted_server":{"trace_slot_ref":FIRST}}},
            {"code":"duplicate-code","mediaTypes":{"banner":{"sizes":[]}},"ext":{"trusted_server":{"trace_slot_ref":SECOND}}}
        ]})).expect("should serialize final grouped units");

        let (auction, refs) = convert(&raw);

        assert_eq!(
            auction.slots.len(),
            2,
            "should keep only accepted banner occurrences"
        );
        assert_eq!(
            auction.slots[0].bidders.len(),
            2,
            "should preserve grouping of ordinary bidder params"
        );
        assert_eq!(
            refs,
            vec![
                Some(TraceSlotRef::parse(FIRST).expect("should parse the first client ref")),
                Some(TraceSlotRef::parse(SECOND).expect("should parse the second client ref"))
            ],
            "should use exact accepted source occurrences despite duplicate ordinary keys"
        );
    }

    #[test]
    fn trace_slot_conversion_malformed_optional_shapes_preserve_ordinary_acceptance() {
        for ext in [
            json!(null),
            json!(true),
            json!(42),
            json!("private-string"),
            json!([]),
            json!({}),
            json!({"trusted_server":null}),
            json!({"trusted_server":true}),
            json!({"trusted_server":[]}),
            json!({"trusted_server":"private-string"}),
            json!({"trusted_server":{"trace_slot_ref":null}}),
            json!({"trusted_server":{"trace_slot_ref":42}}),
            json!({"trusted_server":{"trace_slot_ref":true}}),
            json!({"trusted_server":{"trace_slot_ref":{}}}),
            json!({"trusted_server":{"trace_slot_ref":[]}}),
            json!({"trusted_server":{"trace_slot_ref":format!(" {FIRST}")}}),
        ] {
            let raw = serde_json::to_vec(&json!({"adUnits":[{"code":"example-slot","mediaTypes":{"banner":{"sizes":[[300,250]]}},"ext":ext}]})).expect("should serialize a malformed optional extension");
            let (_, refs) = convert(&raw);
            assert_eq!(
                refs,
                vec![None],
                "should decline only optional association for malformed input"
            );
        }
    }

    #[test]
    fn trace_slot_conversion_oversized_optional_number_declines_only_one_occurrence() {
        // This numeric JSON literal cannot be represented by json! or Value.
        for ext in [
            r#"1e999"#,
            r#"{"trusted_server":1e999}"#,
            r#"{"trusted_server":{"trace_slot_ref":1e999}}"#,
        ] {
            let raw = format!(
                r#"{{"adUnits":[{{"code":"first","mediaTypes":{{"banner":{{"sizes":[[300,250]]}}}},"ext":{{"trusted_server":{{"trace_slot_ref":"{FIRST}"}}}}}},{{"code":"invalid","mediaTypes":{{"banner":{{"sizes":[[300,250]]}}}},"ext":{ext}}},{{"code":"last","mediaTypes":{{"banner":{{"sizes":[[300,250]]}}}},"ext":{{"trusted_server":{{"trace_slot_ref":"{SECOND}"}}}}}}]}}"#
            );
            let (_, refs) = convert(raw.as_bytes());
            assert_eq!(
                refs,
                vec![
                    Some(TraceSlotRef::parse(FIRST).expect("should parse first ref")),
                    None,
                    Some(TraceSlotRef::parse(SECOND).expect("should parse last ref"))
                ],
                "should isolate malformed optional numeric association to its source occurrence"
            );
        }
    }

    #[test]
    fn trace_slot_conversion_duplicate_members_decline_only_the_affected_occurrence() {
        // Duplicate object members cannot be expressed by json! or Value.
        for ext in [
            r#""ext":{"trusted_server":{"trace_slot_ref":"ts-slot-00000000-0000-4000-8000-000000000001"}},"ext":{"trusted_server":{"trace_slot_ref":"ts-slot-00000000-0000-4000-8000-000000000001"}}"#,
            r#""ext":{"trusted_server":{"trace_slot_ref":"ts-slot-00000000-0000-4000-8000-000000000001"},"trusted_server":{"trace_slot_ref":"ts-slot-00000000-0000-4000-8000-000000000001"}}"#,
            r#""ext":{"trusted_server":{"trace_slot_ref":"ts-slot-00000000-0000-4000-8000-000000000001","trace_slot_ref":"ts-slot-00000000-0000-4000-8000-000000000001"}}"#,
            r#""ext":{"trusted_server":{"trace_slot_ref":"ts-slot-00000000-0000-4000-8000-000000000001","\u0074race_slot_ref":"ts-slot-00000000-0000-4000-8000-000000000001"}}"#,
        ] {
            let raw = format!(
                r#"{{"adUnits":[{{"code":"example-slot","mediaTypes":{{"banner":{{"sizes":[[300,250]]}}}},{ext}}},{{"code":"other-slot","mediaTypes":{{"banner":{{"sizes":[[300,250]]}}}},"ext":{{"trusted_server":{{"trace_slot_ref":"{SECOND}"}}}}}}]}}"#
            );
            let (_, refs) = convert(raw.as_bytes());
            assert_eq!(
                refs,
                vec![
                    None,
                    Some(
                        TraceSlotRef::parse(SECOND).expect("should retain the unrelated valid ref")
                    )
                ],
                "should detect decoded duplicate members without rejecting or poisoning other units"
            );
        }
    }
}
