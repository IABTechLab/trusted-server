//! Auction telemetry row construction and sink abstraction.
//!
//! Core owns the auction observation model and pure row builder. Platform
//! adapters provide the concrete sink implementation.

use std::collections::HashSet;

use chrono::Utc;
use error_stack::Report;
use serde::Serialize;
use uuid::Uuid;
use web_time::Instant;

use crate::auction::orchestrator::{DeliveryPath, OrchestrationResult, is_routing_placeholder};
use crate::auction::types::{AuctionRequest, AuctionResponse, Bid, BidStatus, MediaType};
use crate::ec::EcContext;
use crate::error::TrustedServerError;
use crate::platform::RuntimeServices;

const MAX_PAGE_PATH_BYTES: usize = 256;
const DYNAMIC_SEGMENT_REPLACEMENT: &str = ":id";
/// Provider-call status for a provider whose request failed to launch.
const PROVIDER_STATUS_LAUNCH_ERROR: &str = "launch_error";
#[cfg(any(test, feature = "test-utils"))]
const TEST_USER_AGENT: &str =
    "FictionalBrowser/123.4 (FictionalOS 10.2; FictionalDevice) ExampleRenderer/567.8";

/// Source path that initiated an auction candidate.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum AuctionSource {
    /// Initial publisher navigation using server-side ad templates.
    InitialNavigation,
    /// SPA navigation through `GET /_ts/page-bids`.
    SpaNavigation,
    /// Explicit `POST /auction` API.
    AuctionApi,
}

impl AuctionSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::InitialNavigation => "initial_navigation",
            Self::SpaNavigation => "spa_navigation",
            Self::AuctionApi => "auction_api",
        }
    }
}

/// Terminal status for one auction observation.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum AuctionTerminalStatus {
    /// Auction completed and produced an [`OrchestrationResult`].
    Completed,
    /// Auction execution failed after initiation.
    ExecutionFailed,
    /// No provider request could be launched.
    DispatchFailed,
    /// Split-phase auction was dispatched but could not be collected.
    Abandoned,
    /// Candidate was skipped by policy before provider calls were made.
    Skipped,
}

impl AuctionTerminalStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::ExecutionFailed => "execution_failed",
            Self::DispatchFailed => "dispatch_failed",
            Self::Abandoned => "abandoned",
            Self::Skipped => "skipped",
        }
    }
}

/// Provider call that was still pending when a split auction was abandoned.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct AbandonedProviderCall {
    /// Provider name.
    pub provider: String,
    /// Provider role, usually `bidder` or `mediator`.
    pub provider_role: &'static str,
    /// Optional elapsed time for this provider at abandonment.
    pub response_time_ms: Option<u32>,
}

impl AbandonedProviderCall {
    /// Construct an abandoned bidder call.
    #[must_use]
    pub fn bidder(provider: impl Into<String>, response_time_ms: Option<u32>) -> Self {
        Self {
            provider: provider.into(),
            provider_role: "bidder",
            response_time_ms,
        }
    }
}

/// Context shared by all rows in one auction observation.
#[derive(Debug, Clone)]
pub struct AuctionObservationContext {
    /// Fresh telemetry UUID, independent of EC and internal auction IDs.
    pub auction_id: Uuid,
    /// Source path that initiated the auction candidate.
    pub auction_source: AuctionSource,
    /// Publisher domain.
    pub publisher_domain: String,
    /// Normalized, bounded page path.
    pub page_path: String,
    /// Country code, when available.
    pub country: String,
    /// Region code, when available.
    pub region: Option<String>,
    /// `0` = desktop, `1` = mobile, `2` = unknown.
    pub is_mobile: u8,
    /// `0` = bot, `1` = browser, `2` = unknown.
    pub is_known_browser: u8,
    /// Complete User-Agent supplied by the auction request, when present.
    pub user_agent: Option<String>,
    /// Whether GDPR applies.
    pub gdpr_applies: bool,
    /// Whether any consent signal was present.
    pub consent_present: bool,
    /// Requested slot count for this candidate.
    pub slot_count: u16,
    /// Whether this request's origin response *would be* eligible to share.
    ///
    /// Records a predicate, not a cache hit. Origin readthrough is unavailable until
    /// `EdgeZero` surrogate keys (EZ-11) restore it, so this measures the reach it
    /// would have.
    ///
    /// `None` on sources that do not make the decision, which is not the same as
    /// `Some(false)` — a dashboard that reads absence as "not shareable" will be wrong for
    /// every `/auction` row.
    pub origin_cache_shareable: Option<bool>,
    started_at: Instant,
}

impl AuctionObservationContext {
    /// Build an observation context from an auction request.
    #[must_use]
    pub fn from_auction_request(
        auction_source: AuctionSource,
        request: &AuctionRequest,
        ec_context: &EcContext,
    ) -> Self {
        let raw_path = request
            .publisher
            .page_url
            .as_deref()
            .and_then(|page_url| url::Url::parse(page_url).ok())
            .map(|url| url.path().to_owned())
            .unwrap_or_else(|| "/".to_owned());
        let user_agent = request
            .device
            .as_ref()
            .and_then(|device| device.user_agent.as_deref());
        Self::from_parts(
            auction_source,
            &request.publisher.domain,
            &raw_path,
            request.slots.len(),
            user_agent,
            ec_context,
        )
    }

    /// Build an observation context from publisher request parts.
    #[must_use]
    pub fn from_parts(
        auction_source: AuctionSource,
        publisher_domain: &str,
        raw_page_path: &str,
        slot_count: usize,
        user_agent: Option<&str>,
        ec_context: &EcContext,
    ) -> Self {
        let device = ec_context.device_signals();
        let geo = ec_context.geo_info();
        let consent = ec_context.consent();
        let slot_count = u16::try_from(slot_count).unwrap_or(u16::MAX);
        Self {
            auction_id: Uuid::new_v4(),
            auction_source,
            publisher_domain: publisher_domain.to_owned(),
            page_path: normalize_page_path(raw_page_path),
            country: geo
                .map(|info| info.country.clone())
                .filter(|country| !country.is_empty())
                .unwrap_or_else(|| "ZZ".to_owned()),
            region: geo.and_then(|info| info.region.clone()),
            is_mobile: device.map_or(2, |signals| signals.is_mobile),
            is_known_browser: match device.and_then(|signals| signals.known_browser) {
                Some(true) => 1,
                Some(false) => 0,
                None => 2,
            },
            user_agent: user_agent.map(str::to_owned),
            gdpr_applies: consent.gdpr_applies,
            consent_present: !consent.is_empty(),
            slot_count,
            origin_cache_shareable: None,
            started_at: Instant::now(),
        }
    }

    /// Record whether this request's origin response would be shareable between readers.
    ///
    /// A predicate about the request, not a cache outcome: origin readthrough is
    /// unavailable.
    pub fn set_origin_cache_shareable(&mut self, shareable: bool) {
        self.origin_cache_shareable = Some(shareable);
    }

    /// Return elapsed milliseconds since the observation was created.
    ///
    /// On Cloudflare Workers, [`Instant`] reads `performance.now()`, which only
    /// advances after I/O. There this counts time spent waiting on I/O and
    /// reads 0 for CPU-only spans, so it is not comparable with the wall-clock
    /// value other adapters report.
    #[must_use]
    pub fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn for_test(
        auction_source: AuctionSource,
        page_path: &str,
        slot_count: u16,
    ) -> Self {
        Self {
            auction_id: Uuid::new_v4(),
            auction_source,
            publisher_domain: "test-publisher.example".to_owned(),
            page_path: normalize_page_path(page_path),
            country: "US".to_owned(),
            region: Some("CA".to_owned()),
            is_mobile: 0,
            is_known_browser: 1,
            user_agent: Some(TEST_USER_AGENT.to_owned()),
            gdpr_applies: false,
            consent_present: false,
            slot_count,
            origin_cache_shareable: None,
            started_at: Instant::now(),
        }
    }
}

/// Terminal outcome used by the row builder.
pub enum AuctionTerminalOutcome<'a> {
    /// Completed auction.
    Completed {
        /// Auction request used for slot and bid context.
        request: &'a AuctionRequest,
        /// Orchestration result.
        result: &'a OrchestrationResult,
        /// Winners actually serialized for delivery, when conversion can drop bids.
        delivered_winner_slots: Option<&'a HashSet<String>>,
    },
    /// Execution failure.
    ExecutionFailed {
        /// Optional auction request.
        request: Option<&'a AuctionRequest>,
        /// Provider responses observed before the failure.
        provider_responses: &'a [AuctionResponse],
        /// Bounded terminal reason.
        reason: &'a str,
        /// Elapsed time in milliseconds.
        elapsed_ms: u64,
    },
    /// Dispatch failure.
    DispatchFailed {
        /// Auction request.
        request: &'a AuctionRequest,
        /// Provider responses observed during dispatch.
        provider_responses: &'a [AuctionResponse],
        /// Bounded terminal reason.
        reason: &'a str,
        /// Elapsed time in milliseconds.
        elapsed_ms: u64,
    },
    /// Split auction was abandoned.
    Abandoned {
        /// Auction request.
        request: &'a AuctionRequest,
        /// Provider responses observed before abandonment.
        provider_responses: &'a [AuctionResponse],
        /// Providers still pending at abandonment time.
        abandoned_providers: &'a [AbandonedProviderCall],
        /// Bounded terminal reason.
        reason: &'a str,
        /// Elapsed time in milliseconds.
        elapsed_ms: u64,
    },
    /// Candidate was skipped before provider calls.
    Skipped {
        /// Bounded terminal reason.
        reason: &'a str,
        /// Elapsed time in milliseconds.
        elapsed_ms: u64,
    },
}

/// One row for the `auction_events_raw` datasource.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct AuctionEventRow {
    /// Terminal observation timestamp in UTC.
    pub event_ts: String,
    /// `summary`, `provider_call`, or `bid`.
    pub event_kind: String,
    /// Fresh telemetry auction UUID.
    pub auction_id: String,
    /// Source path label.
    pub auction_source: String,
    /// Publisher domain.
    pub publisher_domain: String,
    /// Normalized page path.
    pub page_path: String,
    /// Country code.
    pub country: String,
    /// Region code.
    pub region: Option<String>,
    /// `0` = desktop, `1` = mobile, `2` = unknown.
    pub is_mobile: u8,
    /// `0` = bot, `1` = browser, `2` = unknown.
    pub is_known_browser: u8,
    /// Complete User-Agent supplied by the auction request, when present.
    pub user_agent: Option<String>,
    /// `0` or `1`.
    pub gdpr_applies: u8,
    /// `0` or `1`.
    pub consent_present: u8,
    /// Summary terminal status.
    pub terminal_status: Option<String>,
    /// Summary terminal reason.
    pub terminal_reason: Option<String>,
    /// Requested slots.
    pub slot_count: Option<u16>,
    /// Total elapsed time.
    pub total_time_ms: Option<u32>,
    /// Number of winning bids.
    pub winning_bid_count: Option<u16>,
    /// Provider name.
    pub provider: Option<String>,
    /// `bidder` or `mediator`.
    pub provider_role: Option<String>,
    /// Provider-call status.
    pub status: Option<String>,
    /// Provider elapsed time.
    pub provider_response_time_ms: Option<u32>,
    /// Parsed provider bid count.
    pub provider_bid_count: Option<u16>,
    /// Bid slot ID.
    pub slot_id: Option<String>,
    /// Creative width.
    pub slot_w: Option<u16>,
    /// Creative height.
    pub slot_h: Option<u16>,
    /// Media type.
    pub media_type: Option<String>,
    /// Seat/bidder.
    pub seat: Option<String>,
    /// Delivered CPM for a win (including mediator repricing), submitted CPM otherwise.
    pub price_cpm: Option<f64>,
    /// Currency.
    pub currency: Option<String>,
    /// Whether this is the canonical winning row for its slot.
    pub is_win: Option<u8>,
    /// Advertiser domain.
    pub ad_domain: Option<String>,
    /// Creative/ad ID.
    pub ad_id: Option<String>,
    /// `0` or `1`; absent when this source does not judge shareability.
    ///
    /// Absent is not the same as `0` — see
    /// [`AuctionObservationContext::origin_cache_shareable`].
    pub origin_cache_shareable: Option<u8>,
}

impl AuctionEventRow {
    /// Serialize this row as one compact JSON object without a trailing newline.
    ///
    /// # Errors
    ///
    /// Returns an error when the row cannot be serialized.
    pub fn to_compact_json(&self) -> Result<String, Report<TrustedServerError>> {
        serde_json::to_string(self).map_err(|err| {
            Report::new(TrustedServerError::Proxy {
                message: format!("failed to serialize auction telemetry row: {err}"),
            })
        })
    }

    /// Serialize this row as one NDJSON line, trailing newline included.
    ///
    /// [`AuctionEventBatch::to_ndjson`] joins these lines, so a sink that packs
    /// rows itself produces the same bytes.
    ///
    /// # Errors
    ///
    /// Returns an error when the row cannot be serialized.
    pub fn to_ndjson_line(&self) -> Result<String, Report<TrustedServerError>> {
        let mut line = self.to_compact_json()?;
        line.push('\n');
        Ok(line)
    }

    fn base(observation: &AuctionObservationContext, event_kind: &str, event_ts: &str) -> Self {
        Self {
            event_ts: event_ts.to_owned(),
            event_kind: event_kind.to_owned(),
            auction_id: observation.auction_id.to_string(),
            auction_source: observation.auction_source.as_str().to_owned(),
            publisher_domain: observation.publisher_domain.clone(),
            page_path: observation.page_path.clone(),
            country: observation.country.clone(),
            region: observation.region.clone(),
            is_mobile: observation.is_mobile,
            is_known_browser: observation.is_known_browser,
            user_agent: observation.user_agent.clone(),
            gdpr_applies: u8::from(observation.gdpr_applies),
            consent_present: u8::from(observation.consent_present),
            terminal_status: None,
            terminal_reason: None,
            slot_count: None,
            total_time_ms: None,
            winning_bid_count: None,
            provider: None,
            provider_role: None,
            status: None,
            provider_response_time_ms: None,
            provider_bid_count: None,
            slot_id: None,
            slot_w: None,
            slot_h: None,
            media_type: None,
            seat: None,
            price_cpm: None,
            currency: None,
            is_win: None,
            ad_domain: None,
            ad_id: None,
            origin_cache_shareable: observation.origin_cache_shareable.map(u8::from),
        }
    }
}

/// A bounded group of rows emitted for one auction observation.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AuctionEventBatch {
    rows: Vec<AuctionEventRow>,
    synchronous_launch_failure: bool,
}

impl AuctionEventBatch {
    /// Create a batch from rows.
    ///
    /// The batch is never a synchronous launch failure: only
    /// [`build_auction_events`] marks one.
    #[must_use]
    pub fn new(rows: Vec<AuctionEventRow>) -> Self {
        Self {
            rows,
            synchronous_launch_failure: false,
        }
    }

    /// Return whether this batch records a synchronous auction in which every
    /// called bidder failed to launch.
    ///
    /// When true, the first row is the auction's summary and every other row
    /// is a bidder launch failure. A sink may split such a batch across
    /// requests to keep the summary when the batch exceeds its body limit.
    /// Split-phase dispatch failures and every other outcome return false.
    #[must_use]
    pub fn is_synchronous_launch_failure(&self) -> bool {
        self.synchronous_launch_failure
    }

    /// Return rows in this batch.
    #[must_use]
    pub fn rows(&self) -> &[AuctionEventRow] {
        &self.rows
    }

    /// Return the number of rows in this batch.
    #[must_use]
    pub fn row_count(&self) -> usize {
        self.rows.len()
    }

    /// Return true when there are no rows.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Serialize rows as newline-delimited JSON and enforce a maximum body size.
    ///
    /// # Errors
    ///
    /// Returns an error when serialization fails or the body exceeds `max_body_bytes`.
    pub fn to_ndjson(&self, max_body_bytes: usize) -> Result<String, Report<TrustedServerError>> {
        let mut body = String::new();
        for row in &self.rows {
            body.push_str(&row.to_ndjson_line()?);
            if body.len() > max_body_bytes {
                return Err(Report::new(TrustedServerError::Proxy {
                    message: format!(
                        "auction telemetry payload exceeds {max_body_bytes} byte limit"
                    ),
                }));
            }
        }
        Ok(body)
    }
}

/// Sink for auction telemetry batches.
#[async_trait::async_trait(?Send)]
pub trait AuctionTelemetrySink: Send + Sync {
    /// Return whether this sink emits telemetry.
    ///
    /// Callers use this as a cheap hot-path gate before allocating telemetry
    /// rows. Enabled sinks may still drop individual empty or invalid batches.
    fn is_enabled(&self) -> bool {
        true
    }

    /// Emit an auction telemetry batch.
    ///
    /// # Errors
    ///
    /// Returns an error when the sink cannot start emission. Callers should use
    /// [`emit_auction_events_best_effort_lazy`] on the hot path.
    async fn emit_auction_events(
        &self,
        services: &RuntimeServices,
        batch: AuctionEventBatch,
    ) -> Result<(), Report<TrustedServerError>>;
}

/// No-op auction telemetry sink used when telemetry is disabled.
pub struct NoopAuctionTelemetrySink;

#[async_trait::async_trait(?Send)]
impl AuctionTelemetrySink for NoopAuctionTelemetrySink {
    fn is_enabled(&self) -> bool {
        false
    }

    async fn emit_auction_events(
        &self,
        _services: &RuntimeServices,
        _batch: AuctionEventBatch,
    ) -> Result<(), Report<TrustedServerError>> {
        Ok(())
    }
}

/// Emit a telemetry batch without letting errors affect customer traffic.
pub async fn emit_auction_events_best_effort(services: &RuntimeServices, batch: AuctionEventBatch) {
    emit_auction_events_best_effort_lazy(services, || batch).await;
}

/// Lazily build and emit a telemetry batch without affecting customer traffic.
///
/// The batch builder is skipped when the configured sink is disabled, avoiding
/// per-auction row allocations on the default no-op telemetry path.
pub async fn emit_auction_events_best_effort_lazy(
    services: &RuntimeServices,
    build_batch: impl FnOnce() -> AuctionEventBatch,
) {
    let sink = services.auction_telemetry_sink();
    if !sink.is_enabled() {
        return;
    }

    let batch = build_batch();
    if batch.is_empty() {
        return;
    }
    if let Err(err) = sink.emit_auction_events(services, batch).await {
        log::warn!("auction telemetry emission skipped: {err:?}");
    }
}

/// Build auction telemetry rows for one terminal observation.
#[allow(
    clippy::needless_pass_by_value,
    reason = "call sites hand off terminal observations by value to keep ownership explicit"
)]
#[must_use]
pub fn build_auction_events(
    observation: AuctionObservationContext,
    terminal: AuctionTerminalOutcome<'_>,
) -> AuctionEventBatch {
    let event_ts = current_event_timestamp();
    let mut rows = Vec::new();
    let mut synchronous_launch_failure = false;

    match terminal {
        AuctionTerminalOutcome::Completed {
            request,
            result,
            delivered_winner_slots,
        } => {
            push_summary(
                &mut rows,
                &observation,
                &event_ts,
                AuctionTerminalStatus::Completed,
                None,
                result.total_time_ms,
                delivered_winner_slots.map_or(result.winning_bids.len(), HashSet::len),
            );
            push_provider_rows(
                &mut rows,
                &observation,
                &event_ts,
                &result.provider_responses,
                "bidder",
            );
            if let Some(mediator_response) = &result.mediator_response {
                push_provider_row(
                    &mut rows,
                    &observation,
                    &event_ts,
                    mediator_response,
                    "mediator",
                );
            }
            push_bid_rows(
                &mut rows,
                &observation,
                &event_ts,
                request,
                result,
                delivered_winner_slots,
            );
        }
        AuctionTerminalOutcome::ExecutionFailed {
            request: _,
            provider_responses,
            reason,
            elapsed_ms,
        } => {
            push_summary(
                &mut rows,
                &observation,
                &event_ts,
                AuctionTerminalStatus::ExecutionFailed,
                Some(reason),
                elapsed_ms,
                0,
            );
            push_provider_rows(
                &mut rows,
                &observation,
                &event_ts,
                provider_responses,
                "bidder",
            );
            let mut called = provider_responses
                .iter()
                .filter(|response| !is_routing_placeholder(response))
                .peekable();
            synchronous_launch_failure = called.peek().is_some()
                && called.all(|response| provider_status(response) == PROVIDER_STATUS_LAUNCH_ERROR);
        }
        AuctionTerminalOutcome::DispatchFailed {
            request: _,
            provider_responses,
            reason,
            elapsed_ms,
        } => {
            push_summary(
                &mut rows,
                &observation,
                &event_ts,
                AuctionTerminalStatus::DispatchFailed,
                Some(reason),
                elapsed_ms,
                0,
            );
            push_provider_rows(
                &mut rows,
                &observation,
                &event_ts,
                provider_responses,
                "bidder",
            );
        }
        AuctionTerminalOutcome::Abandoned {
            request: _,
            provider_responses,
            abandoned_providers,
            reason,
            elapsed_ms,
        } => {
            push_summary(
                &mut rows,
                &observation,
                &event_ts,
                AuctionTerminalStatus::Abandoned,
                Some(reason),
                elapsed_ms,
                0,
            );
            push_provider_rows(
                &mut rows,
                &observation,
                &event_ts,
                provider_responses,
                "bidder",
            );
            for provider in abandoned_providers {
                let mut row = AuctionEventRow::base(&observation, "provider_call", &event_ts);
                row.provider = Some(provider.provider.clone());
                row.provider_role = Some(provider.provider_role.to_owned());
                row.status = Some("abandoned".to_owned());
                row.provider_response_time_ms = provider.response_time_ms;
                row.provider_bid_count = Some(0);
                rows.push(row);
            }
        }
        AuctionTerminalOutcome::Skipped { reason, elapsed_ms } => {
            push_summary(
                &mut rows,
                &observation,
                &event_ts,
                AuctionTerminalStatus::Skipped,
                Some(reason),
                elapsed_ms,
                0,
            );
        }
    }

    AuctionEventBatch {
        rows,
        synchronous_launch_failure,
    }
}

fn push_summary(
    rows: &mut Vec<AuctionEventRow>,
    observation: &AuctionObservationContext,
    event_ts: &str,
    status: AuctionTerminalStatus,
    reason: Option<&str>,
    elapsed_ms: u64,
    winning_bid_count: usize,
) {
    let mut row = AuctionEventRow::base(observation, "summary", event_ts);
    row.terminal_status = Some(status.as_str().to_owned());
    row.terminal_reason = reason.map(sanitize_reason);
    row.slot_count = Some(observation.slot_count);
    row.total_time_ms = Some(u32::try_from(elapsed_ms).unwrap_or(u32::MAX));
    row.winning_bid_count = Some(u16::try_from(winning_bid_count).unwrap_or(u16::MAX));
    rows.push(row);
}

fn push_provider_rows(
    rows: &mut Vec<AuctionEventRow>,
    observation: &AuctionObservationContext,
    event_ts: &str,
    responses: &[AuctionResponse],
    role: &str,
) {
    // A provider that routing skipped was never called, so it has no call to record.
    for response in responses
        .iter()
        .filter(|response| !is_routing_placeholder(response))
    {
        push_provider_row(rows, observation, event_ts, response, role);
    }
}

fn push_provider_row(
    rows: &mut Vec<AuctionEventRow>,
    observation: &AuctionObservationContext,
    event_ts: &str,
    response: &AuctionResponse,
    role: &str,
) {
    let mut row = AuctionEventRow::base(observation, "provider_call", event_ts);
    row.provider = Some(response.provider.clone());
    row.provider_role = Some(role.to_owned());
    row.status = Some(provider_status(response).to_owned());
    row.provider_response_time_ms =
        Some(u32::try_from(response.response_time_ms).unwrap_or(u32::MAX));
    row.provider_bid_count = Some(u16::try_from(response.bids.len()).unwrap_or(u16::MAX));
    rows.push(row);
}

fn push_bid_rows(
    rows: &mut Vec<AuctionEventRow>,
    observation: &AuctionObservationContext,
    event_ts: &str,
    request: &AuctionRequest,
    result: &OrchestrationResult,
    delivered_winner_slots: Option<&HashSet<String>>,
) {
    // Every provider bid produces a row. Avoid doubling the row allocation
    // just to accommodate the last bid of a large auction.
    rows.reserve_exact(result.total_bids());
    let mut matched_wins = HashSet::new();
    // A rejected bid can share the fallback's seat, IDs and price. Local
    // winners are verbatim clones, so match the entire bid. Only mediation
    // may rewrite fields and require the looser provider association.
    let path = match observation.auction_source {
        AuctionSource::AuctionApi => DeliveryPath::Auction,
        AuctionSource::InitialNavigation | AuctionSource::SpaNavigation => DeliveryPath::Page,
    };
    let mediated = result
        .mediator_response
        .as_ref()
        .is_some_and(|response| response.status == BidStatus::Success);
    let eligible = |bid: &Bid| path.mediator_candidate(bid);
    let exact_winner_slots = result
        .provider_responses
        .iter()
        .filter(|response| mediated && response.status == BidStatus::Success)
        .flat_map(|response| &response.bids)
        .filter(|bid| {
            eligible(bid)
                && result
                    .winning_bids
                    .get(&bid.slot_id)
                    .is_some_and(|winning| is_exact_winning_bid(bid, winning))
        })
        .map(|bid| bid.slot_id.as_str())
        .collect::<HashSet<_>>();

    for response in &result.provider_responses {
        for bid in &response.bids {
            let slot = &bid.slot_id;
            let winner = result.winning_bids.get(slot).filter(|winning| {
                response.status == BidStatus::Success
                    && delivered_winner_slots.is_none_or(|slots| slots.contains(slot))
                    && !matched_wins.contains(slot)
                    && if mediated {
                        eligible(bid)
                            && bid_matches_winning_bid(bid, winning)
                            && (!exact_winner_slots.contains(slot.as_str())
                                || is_exact_winning_bid(bid, winning))
                    } else {
                        bid == *winning
                    }
            });
            let (is_win, price) = if let Some(winning) = winner {
                matched_wins.insert(slot.clone());
                (1, winning.price)
            } else {
                (0, bid.price)
            };
            rows.push(bid_row(
                observation,
                event_ts,
                request,
                &response.provider,
                bid,
                is_win,
                price,
            ));
        }
    }

    if let Some(mediator_response) = &result.mediator_response {
        for (slot_id, winning) in &result.winning_bids {
            if delivered_winner_slots.is_some_and(|slots| !slots.contains(slot_id))
                || matched_wins.contains(slot_id)
            {
                continue;
            }
            if mediator_response
                .bids
                .iter()
                .any(|bid| bid_matches_winning_bid(bid, winning))
            {
                rows.push(bid_row(
                    observation,
                    event_ts,
                    request,
                    &mediator_response.provider,
                    winning,
                    1,
                    winning.price,
                ));
                matched_wins.insert(slot_id.clone());
            }
        }
    }
}

fn bid_row(
    observation: &AuctionObservationContext,
    event_ts: &str,
    request: &AuctionRequest,
    provider: &str,
    bid: &Bid,
    is_win: u8,
    price: Option<f64>,
) -> AuctionEventRow {
    let mut row = AuctionEventRow::base(observation, "bid", event_ts);
    row.provider = Some(provider.to_owned());
    row.slot_id = Some(bid.slot_id.clone());
    row.slot_w = Some(u16::try_from(bid.width).unwrap_or(u16::MAX));
    row.slot_h = Some(u16::try_from(bid.height).unwrap_or(u16::MAX));
    row.media_type = media_type_for_slot(request, &bid.slot_id).map(str::to_owned);
    row.seat = Some(
        bid.returned_seat
            .clone()
            .unwrap_or_else(|| bid.bidder.clone()),
    );
    row.price_cpm = price;
    row.currency = Some(bid.currency.clone());
    row.is_win = Some(is_win);
    row.ad_domain = bid
        .adomain
        .as_ref()
        .and_then(|domains| domains.first().cloned());
    row.ad_id = bid.ad_id.clone();
    row
}

fn bid_matches_winning_bid(candidate: &Bid, winning: &Bid) -> bool {
    if candidate.slot_id != winning.slot_id || candidate.bidder != winning.bidder {
        return false;
    }
    match winning.ad_id.as_deref() {
        Some(winning_ad_id) => candidate.ad_id.as_deref() == Some(winning_ad_id),
        None => true,
    }
}

fn is_exact_winning_bid(candidate: &Bid, winning: &Bid) -> bool {
    bid_matches_winning_bid(candidate, winning)
        && candidate.bid_id == winning.bid_id
        && candidate.price == winning.price
}

fn media_type_for_slot<'a>(request: &'a AuctionRequest, slot_id: &str) -> Option<&'a str> {
    request
        .slots
        .iter()
        .find(|slot| slot.id == slot_id)
        .and_then(|slot| slot.formats.first())
        .map(|format| match format.media_type {
            MediaType::Banner => "banner",
            MediaType::Video => "video",
            MediaType::Native => "native",
        })
}

fn provider_status(response: &AuctionResponse) -> &'static str {
    match response.status {
        BidStatus::Success => "success",
        BidStatus::NoBid => "nobid",
        BidStatus::Error => match response
            .metadata
            .get("error_type")
            .and_then(serde_json::Value::as_str)
        {
            Some("launch_failed") => PROVIDER_STATUS_LAUNCH_ERROR,
            Some("parse_response") => "parse_error",
            Some("transport") => "transport_error",
            Some("timeout") => "timeout",
            Some("http_status") => "http_status_error",
            _ => "transport_error",
        },
        BidStatus::Pending => "timeout",
    }
}

fn current_event_timestamp() -> String {
    Utc::now().format("%Y-%m-%d %H:%M:%S%.3f").to_string()
}

fn sanitize_reason(reason: &str) -> String {
    let mut output = String::new();
    for ch in reason.chars().take(64) {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            output.push(ch.to_ascii_lowercase());
        } else if ch.is_ascii_whitespace() || ch == '/' || ch == ':' {
            output.push('_');
        }
    }
    if output.is_empty() {
        "unknown".to_owned()
    } else {
        output
    }
}

/// Normalize a raw page path into a bounded, low-cardinality route label.
#[must_use]
pub fn normalize_page_path(raw: &str) -> String {
    let without_query = raw.split(['?', '#']).next().unwrap_or("/");
    let path = if without_query.starts_with('/') {
        without_query.to_owned()
    } else {
        format!("/{without_query}")
    };
    let mut normalized = String::new();
    for segment in path.split('/') {
        if segment.is_empty() {
            if normalized.is_empty() {
                normalized.push('/');
            }
            continue;
        }
        if normalized.len() > 1 && !normalized.ends_with('/') {
            normalized.push('/');
        }
        if is_dynamic_segment(segment) {
            normalized.push_str(DYNAMIC_SEGMENT_REPLACEMENT);
        } else {
            normalized.push_str(segment);
        }
        if normalized.len() >= MAX_PAGE_PATH_BYTES {
            truncate_to_char_boundary(&mut normalized, MAX_PAGE_PATH_BYTES);
            break;
        }
    }
    if normalized.is_empty() {
        "/".to_owned()
    } else {
        normalized
    }
}

fn truncate_to_char_boundary(value: &mut String, max_bytes: usize) {
    if value.len() <= max_bytes {
        return;
    }
    let boundary = (0..=max_bytes)
        .rev()
        .find(|index| value.is_char_boundary(*index))
        .unwrap_or(0);
    value.truncate(boundary);
}

fn is_dynamic_segment(segment: &str) -> bool {
    let trimmed = segment.trim();
    if trimmed.len() >= 6 && trimmed.chars().all(|ch| ch.is_ascii_digit()) {
        return true;
    }
    if looks_like_uuid(trimmed) {
        return true;
    }
    if trimmed.len() >= 16
        && trimmed
            .chars()
            .all(|ch| ch.is_ascii_hexdigit() || matches!(ch, '-' | '_'))
    {
        return true;
    }
    trimmed.len() >= 24
        && trimmed
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
}

fn looks_like_uuid(value: &str) -> bool {
    let parts: Vec<_> = value.split('-').collect();
    if parts.len() != 5 {
        return false;
    }
    let lengths = [8, 4, 4, 4, 12];
    parts
        .iter()
        .zip(lengths)
        .all(|(part, len)| part.len() == len && part.chars().all(|ch| ch.is_ascii_hexdigit()))
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::HashMap;

    use chrono::NaiveDateTime;
    use serde_json::{Value, json};

    use crate::auction::orchestrator::{
        provider_launch_failed_response, provider_skipped_response,
    };
    use crate::auction::types::{AdFormat, AdSlot, DeviceInfo, PublisherInfo, UserInfo};

    use super::*;

    /// A plain observation context, for tests that only care about the fields they set.
    ///
    /// Wraps the existing [`AuctionObservationContext::for_test`] so the cache-field tests and
    /// the row tests build it identically.
    fn test_observation() -> AuctionObservationContext {
        AuctionObservationContext::for_test(AuctionSource::InitialNavigation, "/article", 1)
    }

    #[test]
    fn summary_row_carries_cache_outcomes_from_the_observation() {
        let mut observation = test_observation();
        observation.set_origin_cache_shareable(false);

        let mut rows = Vec::new();
        push_summary(
            &mut rows,
            &observation,
            "2026-09-15 00:00:00.000",
            AuctionTerminalStatus::Completed,
            None,
            12,
            1,
        );

        let row = rows.first().expect("should emit one summary row");
        assert_eq!(row.origin_cache_shareable, Some(0));
    }

    #[test]
    fn rows_omit_cache_outcomes_when_the_observation_has_none() {
        let observation = test_observation();
        let mut rows = Vec::new();
        push_summary(
            &mut rows,
            &observation,
            "2026-09-15 00:00:00.000",
            AuctionTerminalStatus::Completed,
            None,
            12,
            1,
        );

        let row = rows.first().expect("should emit one summary row");
        assert_eq!(
            row.origin_cache_shareable, None,
            "an unmeasured source must be distinguishable from a measured miss"
        );
    }

    #[test]
    fn observation_cache_fields_default_to_absent_and_round_trip() {
        let mut observation = test_observation();

        assert_eq!(
            observation.origin_cache_shareable, None,
            "a freshly built observation should not claim a cache outcome"
        );

        observation.set_origin_cache_shareable(true);

        assert_eq!(observation.origin_cache_shareable, Some(true));
    }

    fn test_request(id: &str) -> AuctionRequest {
        AuctionRequest {
            id: id.to_owned(),
            slots: vec![AdSlot {
                id: "slot-1".to_owned(),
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
                domain: "test-publisher.example".to_owned(),
                page_url: Some("https://test-publisher.example/articles/123456?x=1".to_owned()),
            },
            user: UserInfo {
                id: Some("ec-value-that-must-not-leak".to_owned()),
                consent: None,
                eids: None,
            },
            device: None,
            site: None,
            context: HashMap::new(),
        }
    }

    fn bid(slot_id: &str, bidder: &str, ad_id: Option<&str>, price: Option<f64>) -> Bid {
        Bid {
            slot_id: slot_id.to_owned(),
            price,
            currency: "USD".to_owned(),
            creative: Some("<div>ad</div>".to_owned()),
            adomain: Some(vec!["advertiser.example".to_owned()]),
            bidder: bidder.to_owned(),
            returned_seat: None,
            width: 300,
            height: 250,
            nurl: None,
            burl: None,
            bid_id: None,
            ad_id: ad_id.map(str::to_owned),
            creative_id: None,
            renderer: None,
            cache_id: None,
            cache_host: None,
            cache_path: None,
            metadata: HashMap::new(),
        }
    }

    #[tokio::test]
    async fn emit_lazy_skips_builder_when_sink_is_disabled() {
        let services = crate::platform::test_support::noop_services();
        let builder_called = Cell::new(false);

        emit_auction_events_best_effort_lazy(&services, || {
            builder_called.set(true);
            AuctionEventBatch::default()
        })
        .await;

        assert!(
            !builder_called.get(),
            "disabled telemetry sink should not build auction rows"
        );
    }

    #[test]
    fn observation_sources_preserve_complete_user_agent() {
        let ec_context =
            EcContext::new_for_test(None, crate::consent::types::ConsentContext::default());
        let mut request = test_request("request-id");
        request.device = Some(DeviceInfo {
            user_agent: Some(TEST_USER_AGENT.to_owned()),
            ip: None,
            geo: None,
        });

        let from_request = AuctionObservationContext::from_auction_request(
            AuctionSource::AuctionApi,
            &request,
            &ec_context,
        );
        let from_parts = AuctionObservationContext::from_parts(
            AuctionSource::InitialNavigation,
            "test-publisher.example",
            "/article",
            1,
            Some(TEST_USER_AGENT),
            &ec_context,
        );
        let without_user_agent = AuctionObservationContext::from_auction_request(
            AuctionSource::AuctionApi,
            &test_request("request-without-user-agent"),
            &ec_context,
        );

        assert_eq!(
            from_request.user_agent.as_deref(),
            Some(TEST_USER_AGENT),
            "should preserve the complete user agent from an auction request"
        );
        assert_eq!(
            from_parts.user_agent.as_deref(),
            Some(TEST_USER_AGENT),
            "should preserve the complete user agent from publisher request parts"
        );
        assert_eq!(
            without_user_agent.user_agent, None,
            "should omit a missing user agent"
        );
    }

    #[test]
    fn normalize_page_path_strips_query_and_redacts_dynamic_segments() {
        assert_eq!(
            normalize_page_path("/article/123456/comments?user=abc#frag"),
            "/article/:id/comments",
            "should strip query and redact long numeric segment"
        );
        assert_eq!(
            normalize_page_path("product/550e8400-e29b-41d4-a716-446655440000"),
            "/product/:id",
            "should force leading slash and redact UUID"
        );
    }

    #[test]
    fn normalize_page_path_truncates_unicode_at_char_boundary() {
        let normalized = normalize_page_path(&format!("/{}", "é".repeat(200)));

        assert!(
            normalized.len() <= MAX_PAGE_PATH_BYTES,
            "should stay within byte cap"
        );
        assert!(
            normalized.is_char_boundary(normalized.len()),
            "should not panic or split utf8 when truncating"
        );
    }

    #[test]
    fn build_completed_events_keeps_summary_provider_and_bid_grains_separate() {
        let request = test_request("ts-ec-derived-id");
        let provider_success = AuctionResponse::success(
            "prebid",
            vec![bid("slot-1", "kargo", Some("ad-1"), Some(1.25))],
            42,
        );
        let provider_no_bid = AuctionResponse::no_bid("aps", 55);
        let provider_error =
            AuctionResponse::error("mock", 12).with_metadata("error_type", json!("parse_response"));
        let winning = provider_success.bids[0].clone();
        let result = OrchestrationResult {
            provider_responses: vec![provider_success, provider_no_bid, provider_error],
            mediator_response: None,
            winning_bids: HashMap::from([("slot-1".to_owned(), winning)]),
            total_time_ms: 99,
            metadata: HashMap::new(),
        };
        let observation =
            AuctionObservationContext::for_test(AuctionSource::AuctionApi, "/article/1", 1);

        let batch = build_auction_events(
            observation,
            AuctionTerminalOutcome::Completed {
                request: &request,
                result: &result,
                delivered_winner_slots: None,
            },
        );

        let rows = batch.rows();
        assert!(
            rows.iter()
                .all(|row| row.user_agent.as_deref() == Some(TEST_USER_AGENT)),
            "should copy the complete user agent to every row kind"
        );
        assert_eq!(
            rows.iter()
                .filter(|row| row.event_kind == "summary")
                .count(),
            1,
            "should emit exactly one summary row"
        );
        assert_eq!(
            rows.iter()
                .filter(|row| row.event_kind == "provider_call")
                .count(),
            3,
            "should emit one provider row per provider response"
        );
        assert_eq!(
            rows.iter().filter(|row| row.event_kind == "bid").count(),
            1,
            "should emit bid rows only for actual bids"
        );
        assert_eq!(
            rows.iter()
                .find(|row| row.provider.as_deref() == Some("aps"))
                .and_then(|row| row.slot_id.as_deref()),
            None,
            "no-bid provider row should not invent slot data"
        );
        assert_eq!(
            rows.iter()
                .find(|row| row.provider.as_deref() == Some("mock"))
                .and_then(|row| row.status.as_deref()),
            Some("parse_error"),
            "should map provider parse failures"
        );
    }

    #[test]
    fn bid_rows_prefer_returned_seat_over_delivery_bidder() {
        let request = test_request("ts-ec-derived-id");
        let mut aps_bid = bid("slot-1", "aps", Some("ad-1"), Some(1.25));
        aps_bid.returned_seat = Some("upstream-seat".to_string());
        let provider = AuctionResponse::success("aps-primary", vec![aps_bid.clone()], 12);
        let result = OrchestrationResult {
            provider_responses: vec![provider],
            mediator_response: None,
            winning_bids: HashMap::from([("slot-1".to_owned(), aps_bid.clone())]),
            total_time_ms: 12,
            metadata: HashMap::new(),
        };
        let batch = build_auction_events(
            AuctionObservationContext::for_test(AuctionSource::AuctionApi, "/auction", 1),
            AuctionTerminalOutcome::Completed {
                request: &request,
                result: &result,
                delivered_winner_slots: None,
            },
        );

        let provider_row = batch
            .rows()
            .iter()
            .find(|row| row.event_kind == "provider_call")
            .expect("should emit provider row");
        assert_eq!(provider_row.provider.as_deref(), Some("aps-primary"));
        let bid_row = batch
            .rows()
            .iter()
            .find(|row| row.event_kind == "bid")
            .expect("should emit bid row");
        assert_eq!(bid_row.provider.as_deref(), Some("aps-primary"));
        assert_eq!(bid_row.seat.as_deref(), Some("upstream-seat"));

        let mut fallback_bid = aps_bid;
        fallback_bid.returned_seat = None;
        let fallback = OrchestrationResult {
            provider_responses: vec![AuctionResponse::success(
                "aps-primary",
                vec![fallback_bid.clone()],
                12,
            )],
            mediator_response: None,
            winning_bids: HashMap::from([("slot-1".to_owned(), fallback_bid)]),
            total_time_ms: 12,
            metadata: HashMap::new(),
        };
        let fallback_batch = build_auction_events(
            AuctionObservationContext::for_test(AuctionSource::AuctionApi, "/auction", 1),
            AuctionTerminalOutcome::Completed {
                request: &request,
                result: &fallback,
                delivered_winner_slots: None,
            },
        );
        assert_eq!(
            fallback_batch
                .rows()
                .iter()
                .find(|row| row.event_kind == "bid")
                .and_then(|row| row.seat.as_deref()),
            Some("aps")
        );
    }

    #[test]
    fn mediated_aps_telemetry_retains_provider_upstream_seat_and_delivery_identity() {
        let request = test_request("ts-ec-derived-id");
        let mut aps_bid = bid("slot-1", "aps", Some("ad-1"), Some(1.25));
        aps_bid.returned_seat = Some("upstream-seat".to_string());
        let provider = AuctionResponse::success("aps-primary", vec![aps_bid.clone()], 12);
        let mediator = AuctionResponse::success("adserver_mock", vec![aps_bid.clone()], 3);
        let result = OrchestrationResult {
            provider_responses: vec![provider],
            mediator_response: Some(mediator),
            winning_bids: HashMap::from([("slot-1".to_owned(), aps_bid.clone())]),
            total_time_ms: 15,
            metadata: HashMap::new(),
        };
        let batch = build_auction_events(
            AuctionObservationContext::for_test(AuctionSource::AuctionApi, "/auction", 1),
            AuctionTerminalOutcome::Completed {
                request: &request,
                result: &result,
                delivered_winner_slots: None,
            },
        );

        let provider_row = batch
            .rows()
            .iter()
            .find(|row| row.event_kind == "provider_call")
            .expect("should emit provider call");
        assert_eq!(provider_row.provider.as_deref(), Some("aps-primary"));
        let bid_row = batch
            .rows()
            .iter()
            .find(|row| row.event_kind == "bid")
            .expect("should emit provider bid");
        assert_eq!(bid_row.provider.as_deref(), Some("aps-primary"));
        assert_eq!(bid_row.seat.as_deref(), Some("upstream-seat"));
        assert_eq!(aps_bid.bidder, "aps", "delivery identity remains distinct");
    }

    #[test]
    fn completed_events_do_not_mark_dropped_winners_as_delivered() {
        let request = test_request("ts-ec-derived-id");
        let provider_success = AuctionResponse::success(
            "prebid",
            vec![bid("slot-1", "kargo", Some("ad-1"), Some(1.25))],
            42,
        );
        let result = OrchestrationResult {
            provider_responses: vec![provider_success.clone()],
            mediator_response: None,
            winning_bids: HashMap::from([("slot-1".to_owned(), provider_success.bids[0].clone())]),
            total_time_ms: 42,
            metadata: HashMap::new(),
        };
        let delivered = HashSet::new();
        let batch = build_auction_events(
            AuctionObservationContext::for_test(AuctionSource::AuctionApi, "/auction", 1),
            AuctionTerminalOutcome::Completed {
                request: &request,
                result: &result,
                delivered_winner_slots: Some(&delivered),
            },
        );

        let summary = batch
            .rows()
            .iter()
            .find(|row| row.event_kind == "summary")
            .expect("should emit summary row");
        assert_eq!(summary.winning_bid_count, Some(0));
        let bid_row = batch
            .rows()
            .iter()
            .find(|row| row.event_kind == "bid")
            .expect("should preserve parsed bid telemetry");
        assert_eq!(bid_row.is_win, Some(0));
    }

    #[test]
    fn provider_call_maps_http_status_errors_to_their_own_bucket() {
        // A non-2xx upstream status (e.g. a PBS 4xx/5xx) is tagged
        // `error_type = "http_status"` by the prebid provider; telemetry must
        // bucket it as `http_status_error` — distinct from a connection-level
        // `transport_error` — so provider-health error rates count it.
        let request = test_request("ts-ec-derived-id");
        let provider_http_error = AuctionResponse::error("prebid", 12)
            .with_metadata("error_type", json!("http_status"))
            .with_metadata("status", json!(403));
        let result = OrchestrationResult {
            provider_responses: vec![provider_http_error],
            mediator_response: None,
            winning_bids: HashMap::new(),
            total_time_ms: 12,
            metadata: HashMap::new(),
        };
        let observation =
            AuctionObservationContext::for_test(AuctionSource::AuctionApi, "/article/1", 1);

        let batch = build_auction_events(
            observation,
            AuctionTerminalOutcome::Completed {
                request: &request,
                result: &result,
                delivered_winner_slots: None,
            },
        );

        assert_eq!(
            batch
                .rows()
                .iter()
                .find(|row| row.provider.as_deref() == Some("prebid"))
                .and_then(|row| row.status.as_deref()),
            Some("http_status_error"),
            "should bucket upstream HTTP failures as http_status_error, not transport_error"
        );
    }

    #[test]
    fn local_winner_rows_identify_the_selected_bid() {
        for (lower_id, higher_id) in [
            (None, None),
            (Some("lower"), Some("higher")),
            (Some("shared"), Some("shared")),
        ] {
            for ad_id in [None, Some("shared-ad")] {
                for separate_providers in [false, true] {
                    let request = test_request("local-auction");
                    let mut lower = bid("slot-1", "example-bidder", ad_id, Some(1.5));
                    lower.bid_id = lower_id.map(String::from);
                    let mut higher = bid("slot-1", "example-bidder", ad_id, Some(2.0));
                    higher.bid_id = higher_id.map(String::from);
                    let winner = higher.clone();
                    let provider_responses = if separate_providers {
                        vec![
                            AuctionResponse::success("provider-a", vec![lower], 1),
                            AuctionResponse::success("provider-b", vec![higher], 2),
                        ]
                    } else {
                        vec![AuctionResponse::success(
                            "provider-a",
                            vec![lower, higher],
                            2,
                        )]
                    };
                    let result = OrchestrationResult {
                        provider_responses,
                        mediator_response: None,
                        winning_bids: HashMap::from([("slot-1".to_owned(), winner)]),
                        total_time_ms: 2,
                        metadata: HashMap::new(),
                    };
                    let events = build_auction_events(
                        AuctionObservationContext::for_test(
                            AuctionSource::AuctionApi,
                            "/auction",
                            1,
                        ),
                        AuctionTerminalOutcome::Completed {
                            request: &request,
                            result: &result,
                            delivered_winner_slots: None,
                        },
                    );
                    let rows = events
                        .rows()
                        .iter()
                        .filter(|row| row.event_kind == "bid")
                        .map(|row| (row.provider.as_deref(), row.price_cpm, row.is_win))
                        .collect::<Vec<_>>();
                    let winning_provider = if separate_providers {
                        "provider-b"
                    } else {
                        "provider-a"
                    };
                    assert_eq!(
                        rows,
                        vec![
                            (Some("provider-a"), Some(1.5), Some(0)),
                            (Some(winning_provider), Some(2.0), Some(1)),
                        ],
                        "should attribute the win and CPM to the selected bid even with absent or reused IDs"
                    );
                }
            }
        }
    }

    #[test]
    fn local_winner_is_attributed_when_failed_mediator_response_is_kept() {
        let request = test_request("failed-mediation");
        let lower = bid("slot-1", "example-bidder", None, Some(1.5));
        let higher = bid("slot-1", "example-bidder", None, Some(2.0));
        let result = OrchestrationResult {
            provider_responses: vec![AuctionResponse::success(
                "provider-a",
                vec![lower, higher.clone()],
                2,
            )],
            mediator_response: Some(AuctionResponse::error("adserver_mock", 3)),
            winning_bids: HashMap::from([("slot-1".to_owned(), higher)]),
            total_time_ms: 5,
            metadata: HashMap::new(),
        };
        let events = build_auction_events(
            AuctionObservationContext::for_test(AuctionSource::AuctionApi, "/auction", 1),
            AuctionTerminalOutcome::Completed {
                request: &request,
                result: &result,
                delivered_winner_slots: None,
            },
        );
        let rows = events
            .rows()
            .iter()
            .filter(|row| row.event_kind == "bid")
            .map(|row| (row.price_cpm, row.is_win))
            .collect::<Vec<_>>();
        assert_eq!(
            rows,
            vec![(Some(1.5), Some(0)), (Some(2.0), Some(1))],
            "should attribute the local winner even when a failed mediator response is kept"
        );
    }

    #[test]
    fn mediated_winner_keeping_provider_identity_marks_that_bid() {
        let request = test_request("identity-preserving-mediation");
        let mut lower = bid("slot-1", "example-bidder", None, Some(1.5));
        lower.bid_id = Some("lower".to_owned());
        let mut higher = bid("slot-1", "example-bidder", None, Some(2.0));
        higher.bid_id = Some("higher".to_owned());
        let result = OrchestrationResult {
            provider_responses: vec![AuctionResponse::success(
                "provider-a",
                vec![lower, higher.clone()],
                2,
            )],
            mediator_response: Some(AuctionResponse::success(
                "adserver_mock",
                vec![higher.clone()],
                3,
            )),
            winning_bids: HashMap::from([("slot-1".to_owned(), higher)]),
            total_time_ms: 5,
            metadata: HashMap::new(),
        };
        let events = build_auction_events(
            AuctionObservationContext::for_test(AuctionSource::AuctionApi, "/auction", 1),
            AuctionTerminalOutcome::Completed {
                request: &request,
                result: &result,
                delivered_winner_slots: None,
            },
        );
        let rows = events
            .rows()
            .iter()
            .filter(|row| row.event_kind == "bid")
            .map(|row| (row.price_cpm, row.is_win))
            .collect::<Vec<_>>();
        assert_eq!(
            rows,
            vec![(Some(1.5), Some(0)), (Some(2.0), Some(1))],
            "should mark the provider bid whose ID and price the mediator kept"
        );
    }

    #[test]
    fn local_tied_bids_keep_the_first_provider_as_the_only_winner() {
        let request = test_request("tied-auction");
        let first = bid("slot-1", "example-bidder", None, Some(2.0));
        let second = first.clone();
        let result = OrchestrationResult {
            winning_bids: HashMap::from([("slot-1".to_owned(), first.clone())]),
            provider_responses: vec![
                AuctionResponse::success("provider-a", vec![first], 1),
                AuctionResponse::success("provider-b", vec![second], 2),
            ],
            mediator_response: None,
            total_time_ms: 2,
            metadata: HashMap::new(),
        };
        let events = build_auction_events(
            AuctionObservationContext::for_test(AuctionSource::AuctionApi, "/auction", 1),
            AuctionTerminalOutcome::Completed {
                request: &request,
                result: &result,
                delivered_winner_slots: None,
            },
        );
        let winning_providers = events
            .rows()
            .iter()
            .filter(|row| row.event_kind == "bid" && row.is_win == Some(1))
            .map(|row| row.provider.as_deref())
            .collect::<Vec<_>>();
        assert_eq!(
            winning_providers,
            vec![Some("provider-a")],
            "should preserve local ranking's first-provider tie decision without duplicate wins"
        );
    }

    #[test]
    fn mediated_win_cannot_credit_a_bid_excluded_before_mediation() {
        let request = test_request("mediated");
        let mut unsupported = bid("slot-1", "shared", None, Some(5.0));
        unsupported.creative = None;
        let eligible = bid("slot-1", "shared", None, Some(3.0));
        let mut winner = eligible.clone();
        winner.bid_id = Some("mediator-id".to_owned());
        let result = OrchestrationResult {
            provider_responses: vec![
                AuctionResponse::success("first", vec![unsupported], 1),
                AuctionResponse::success("second", vec![eligible], 1),
            ],
            mediator_response: Some(AuctionResponse::success(
                "mediator",
                vec![winner.clone()],
                2,
            )),
            winning_bids: HashMap::from([("slot-1".to_owned(), winner)]),
            total_time_ms: 3,
            metadata: HashMap::new(),
        };
        let events = build_auction_events(
            AuctionObservationContext::for_test(AuctionSource::AuctionApi, "/auction", 1),
            AuctionTerminalOutcome::Completed {
                request: &request,
                result: &result,
                delivered_winner_slots: None,
            },
        );
        let bids = events
            .rows()
            .iter()
            .filter(|row| row.event_kind == "bid")
            .map(|row| (row.provider.as_deref(), row.price_cpm, row.is_win))
            .collect::<Vec<_>>();
        assert_eq!(
            bids,
            [
                (Some("first"), Some(5.0), Some(0)),
                (Some("second"), Some(3.0), Some(1))
            ]
        );
    }

    #[test]
    fn mediated_win_marks_original_bid_once() {
        let request = test_request("req");
        let mut original_bid = bid("slot-1", "example-bidder", Some("ad-1"), Some(3.0));
        original_bid.bid_id = Some("original-bid".to_owned());
        let provider_success = AuctionResponse::success("prebid", vec![original_bid], 42);
        let mut mediator_bid = bid("slot-1", "example-bidder", Some("ad-1"), Some(2.0));
        mediator_bid.bid_id = Some("mediated-bid".to_owned());
        let mediator_response =
            AuctionResponse::success("adserver_mock", vec![mediator_bid.clone()], 15);
        let result = OrchestrationResult {
            provider_responses: vec![provider_success],
            mediator_response: Some(mediator_response),
            winning_bids: HashMap::from([("slot-1".to_owned(), mediator_bid)]),
            total_time_ms: 80,
            metadata: HashMap::new(),
        };
        let observation =
            AuctionObservationContext::for_test(AuctionSource::InitialNavigation, "/", 1);

        let batch = build_auction_events(
            observation,
            AuctionTerminalOutcome::Completed {
                request: &request,
                result: &result,
                delivered_winner_slots: None,
            },
        );
        let winning_rows: Vec<_> = batch
            .rows()
            .iter()
            .filter(|row| row.event_kind == "bid" && row.is_win == Some(1))
            .collect();

        assert_eq!(winning_rows.len(), 1, "should have one canonical winner");
        assert_eq!(
            winning_rows[0].provider.as_deref(),
            Some("prebid"),
            "should mark original provider row when mediator winner matches"
        );
        assert_eq!(
            winning_rows[0].price_cpm,
            Some(2.0),
            "should report the mediated price on the selected source bid"
        );
    }

    #[test]
    fn ndjson_serialization_has_one_json_object_per_line_and_no_private_ids() {
        let request = test_request("ts-ec-derived-id");
        let result = OrchestrationResult {
            provider_responses: Vec::new(),
            mediator_response: None,
            winning_bids: HashMap::new(),
            total_time_ms: 1,
            metadata: HashMap::new(),
        };
        let observation =
            AuctionObservationContext::for_test(AuctionSource::AuctionApi, "/auction", 1);

        let body = build_auction_events(
            observation,
            AuctionTerminalOutcome::Completed {
                request: &request,
                result: &result,
                delivered_winner_slots: None,
            },
        )
        .to_ndjson(4096)
        .expect("should serialize ndjson");

        assert!(body.ends_with('\n'), "should end each row with newline");
        assert!(
            body.contains(TEST_USER_AGENT),
            "should preserve the complete user agent in serialized rows"
        );
        for line in body.lines() {
            let parsed: serde_json::Value = serde_json::from_str(line).expect("should parse row");
            assert_eq!(parsed["event_kind"], "summary");
        }
        assert!(
            !body.contains("ts-ec-derived-id") && !body.contains("ec-value-that-must-not-leak"),
            "should not serialize internal auction request IDs or EC values"
        );
    }

    #[test]
    fn auction_rows_match_tinybird_and_bigquery_schemas() {
        let tinybird =
            include_str!("../../../../tinybird/datasources/auction_events_raw.datasource");
        let fixture = include_str!("../../../../tinybird/fixtures/auction_events_raw.ndjson");
        let bigquery = include_str!("../../../../bigquery/auction_events_raw.sql");
        let (_, tinybird) = tinybird
            .split_once("SCHEMA >\n")
            .expect("should have a schema");
        let (tinybird, _) = tinybird.split_once("\n\n").expect("should end the schema");
        let (_, bigquery) = bigquery
            .split_once(" (\n")
            .expect("should open the table schema");
        let (bigquery, _) = bigquery
            .split_once("\n)")
            .expect("should close the table schema");
        let mut tinybird = field_definitions(tinybird);
        let mut bigquery = field_definitions(bigquery);

        // Tinybird derives this from event_ts. BigQuery partitions by DATE(event_ts)
        // without declaring a separate column. Neither expects event_date in JSON.
        assert_eq!(
            tinybird.remove("event_date"),
            Some("Date DEFAULT toDate(event_ts)"),
            "should derive Tinybird's event_date from the wire timestamp"
        );
        let mut wire_fields = HashMap::new();
        for (name, definition) in tinybird {
            let definition = unwrap_type(definition, "LowCardinality(").unwrap_or(definition);
            let nullable_type = unwrap_type(definition, "Nullable(");
            let nullable = nullable_type.is_some();
            let data_type = nullable_type.unwrap_or(definition);
            let bigquery_type = match data_type {
                "String" | "UUID" => "STRING",
                "DateTime64(3)" => "TIMESTAMP",
                "UInt8" | "UInt16" | "UInt32" => "INT64",
                "Float64" => "FLOAT64",
                other => panic!("should account for Tinybird type {other} on {name}"),
            };
            let bigquery_definition = if nullable {
                bigquery_type.to_owned()
            } else {
                format!("{bigquery_type} NOT NULL")
            };
            assert_eq!(
                bigquery.remove(name),
                Some(bigquery_definition.as_str()),
                "should match type and nullability for BigQuery column {name}"
            );
            wire_fields.insert(name, (data_type, nullable));
        }
        assert!(
            bigquery.is_empty(),
            "should not declare extra BigQuery wire columns: {bigquery:?}"
        );

        let completed = build_schema_fixture();
        let mut observation = test_observation();
        observation.region = None;
        observation.user_agent = None;
        observation.is_mobile = 2;
        observation.is_known_browser = 2;
        let skipped = build_auction_events(
            observation,
            AuctionTerminalOutcome::Skipped {
                reason: "consent_denied",
                elapsed_ms: 0,
            },
        )
        .to_ndjson(4096)
        .expect("should serialize skipped auction");
        let summary: Value =
            serde_json::from_str(&skipped).expect("should have a single skipped summary");
        assert_eq!(summary["is_mobile"], 2);
        assert_eq!(summary["is_known_browser"], 2);
        let mut observed_nulls = HashSet::new();
        let mut observed_values = HashSet::new();
        for (source, rows) in [
            ("producer completed", completed.as_str()),
            ("producer skipped", skipped.as_str()),
            ("Tinybird fixture", fixture),
        ] {
            assert!(!rows.is_empty(), "should have rows from {source}");
            for (index, line) in rows.lines().enumerate() {
                let value: Value = serde_json::from_str(line).expect("should parse telemetry row");
                let row = value.as_object().expect("should serialize a JSON object");
                assert_eq!(
                    row.len(),
                    wire_fields.len(),
                    "should have only wire columns in {source} line {}",
                    index + 1
                );
                for (&name, &(data_type, nullable)) in &wire_fields {
                    let field = row.get(name).unwrap_or_else(|| {
                        panic!("should have field {name} in {source} line {}", index + 1)
                    });
                    let compatible = if field.is_null() {
                        if source != "Tinybird fixture" {
                            observed_nulls.insert(name);
                        }
                        nullable
                    } else {
                        if source != "Tinybird fixture" {
                            observed_values.insert(name);
                        }
                        matches_wire_type(name, data_type, field)
                    };
                    assert!(
                        compatible,
                        "should have compatible type or null for {name} in {source} line {}: {field}",
                        index + 1
                    );
                }
            }
        }
        for (name, (_, nullable)) in wire_fields {
            assert!(
                observed_values.contains(name),
                "should exercise a populated producer field for {name}"
            );
            assert_eq!(
                observed_nulls.contains(name),
                nullable,
                "should exercise producer nulls for nullable fields only: {name}"
            );
        }
    }

    fn field_definitions(block: &str) -> HashMap<&str, &str> {
        let mut fields = HashMap::new();
        for line in block.lines() {
            let (name, definition) = line
                .trim()
                .trim_end_matches(',')
                .split_once(' ')
                .expect("should declare one named field per line");
            assert!(
                fields.insert(name.trim_matches('`'), definition).is_none(),
                "should declare {name} only once"
            );
        }
        fields
    }

    fn unwrap_type<'a>(definition: &'a str, prefix: &str) -> Option<&'a str> {
        definition.strip_prefix(prefix)?.strip_suffix(')')
    }

    fn matches_wire_type(name: &str, data_type: &str, field: &Value) -> bool {
        match data_type {
            "String" => field.is_string(),
            "UUID" => field.as_str().is_some_and(|text| {
                Uuid::parse_str(text).is_ok_and(|uuid| uuid.to_string() == text)
            }),
            "DateTime64(3)" => field.as_str().is_some_and(|text| {
                let format = "%Y-%m-%d %H:%M:%S%.3f";
                NaiveDateTime::parse_from_str(text, format)
                    .is_ok_and(|time| time.format(format).to_string() == text)
            }),
            "UInt8" => {
                let max = match name {
                    "is_mobile" | "is_known_browser" => 2,
                    "gdpr_applies" | "consent_present" | "is_win" | "origin_cache_shareable" => 1,
                    _ => u64::from(u8::MAX),
                };
                field.as_u64().is_some_and(|value| value <= max)
            }
            "UInt16" => field
                .as_u64()
                .is_some_and(|value| u16::try_from(value).is_ok()),
            "UInt32" => field
                .as_u64()
                .is_some_and(|value| u32::try_from(value).is_ok()),
            "Float64" => field.is_number(),
            _ => false,
        }
    }

    fn build_schema_fixture() -> String {
        let request = test_request("ts-ec-derived-id");
        let winning = bid("slot-1", "example-seat", Some("ad-1"), Some(1.25));
        let result = OrchestrationResult {
            provider_responses: vec![AuctionResponse::success(
                "prebid",
                vec![winning.clone()],
                42,
            )],
            mediator_response: None,
            winning_bids: HashMap::from([("slot-1".to_owned(), winning)]),
            total_time_ms: 99,
            metadata: HashMap::new(),
        };
        let mut observation = test_observation();
        observation.set_origin_cache_shareable(false);
        build_auction_events(
            observation,
            AuctionTerminalOutcome::Completed {
                request: &request,
                result: &result,
                delivered_winner_slots: None,
            },
        )
        .to_ndjson(4096)
        .expect("should serialize completed auction")
    }

    #[test]
    fn only_synchronous_launch_failures_are_marked_for_splitting() {
        let request = test_request("ts-ec-derived-id");
        let skipped = provider_skipped_response("skipped");
        let launch_failures = vec![
            provider_launch_failed_response("first", 0),
            skipped.clone(),
            provider_launch_failed_response("second", 0),
        ];
        let with_called_bidder = vec![
            provider_launch_failed_response("first", 0),
            AuctionResponse::no_bid("called", 10),
        ];
        fn execution_failed(provider_responses: &[AuctionResponse]) -> AuctionTerminalOutcome<'_> {
            AuctionTerminalOutcome::ExecutionFailed {
                request: None,
                provider_responses,
                reason: "execution_failed",
                elapsed_ms: 0,
            }
        }
        for (case, outcome, expected) in [
            (
                "every called bidder failed to launch",
                execution_failed(&launch_failures),
                true,
            ),
            (
                "a called bidder answered",
                execution_failed(&with_called_bidder),
                false,
            ),
            ("no bidder", execution_failed(&[]), false),
            (
                "only skipped bidders",
                execution_failed(std::slice::from_ref(&skipped)),
                false,
            ),
            (
                "split-phase dispatch failure",
                AuctionTerminalOutcome::DispatchFailed {
                    request: &request,
                    provider_responses: &launch_failures,
                    reason: "dispatch_failed",
                    elapsed_ms: 0,
                },
                false,
            ),
        ] {
            let batch = build_auction_events(test_observation(), outcome);

            assert_eq!(
                batch.is_synchronous_launch_failure(),
                expected,
                "{case}: should mark only synchronous launch failures"
            );
        }
        assert!(
            !AuctionEventBatch::new(Vec::new()).is_synchronous_launch_failure(),
            "should never mark a hand-built batch"
        );
    }

    #[test]
    fn routing_skipped_bidders_get_no_provider_row() {
        let request = test_request("ts-ec-derived-id");
        let responses = vec![
            provider_skipped_response("skipped"),
            AuctionResponse::no_bid("called", 10),
        ];
        let result = OrchestrationResult {
            provider_responses: responses.clone(),
            mediator_response: None,
            winning_bids: HashMap::new(),
            total_time_ms: 10,
            metadata: HashMap::new(),
        };
        for (case, outcome) in [
            (
                "completed",
                AuctionTerminalOutcome::Completed {
                    request: &request,
                    result: &result,
                    delivered_winner_slots: None,
                },
            ),
            (
                "execution failure",
                AuctionTerminalOutcome::ExecutionFailed {
                    request: None,
                    provider_responses: &responses,
                    reason: "execution_failed",
                    elapsed_ms: 10,
                },
            ),
            (
                "split-phase dispatch failure",
                AuctionTerminalOutcome::DispatchFailed {
                    request: &request,
                    provider_responses: &responses,
                    reason: "dispatch_failed",
                    elapsed_ms: 10,
                },
            ),
            (
                "abandoned",
                AuctionTerminalOutcome::Abandoned {
                    request: &request,
                    provider_responses: &responses,
                    abandoned_providers: &[],
                    reason: "abandoned",
                    elapsed_ms: 10,
                },
            ),
        ] {
            let batch = build_auction_events(test_observation(), outcome);

            let providers = batch
                .rows()
                .iter()
                .filter(|row| row.event_kind == "provider_call")
                .filter_map(|row| row.provider.as_deref())
                .collect::<Vec<_>>();
            assert_eq!(
                providers,
                ["called"],
                "{case}: should record only the bidder that was called"
            );
        }
    }

    #[test]
    fn ndjson_body_joins_the_row_lines() {
        let responses = vec![
            provider_launch_failed_response("first", 0),
            provider_launch_failed_response("second", 0),
        ];
        let batch = build_auction_events(
            test_observation(),
            AuctionTerminalOutcome::ExecutionFailed {
                request: None,
                provider_responses: &responses,
                reason: "execution_failed",
                elapsed_ms: 0,
            },
        );

        let lines = batch
            .rows()
            .iter()
            .map(|row| {
                let record = row.to_compact_json().expect("should encode the record");
                let line = row.to_ndjson_line().expect("should encode the row");
                assert!(!record.contains('\n'), "should not frame the JSON record");
                assert_eq!(line, format!("{record}\n"), "should add exactly one LF");
                line
            })
            .collect::<String>();

        assert_eq!(
            batch
                .to_ndjson(usize::MAX)
                .expect("should encode the batch"),
            lines,
            "should encode rows identically in the batch body and alone"
        );
    }
}
