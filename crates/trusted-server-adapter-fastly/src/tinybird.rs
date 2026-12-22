//! Tinybird direct-ingest telemetry for the Fastly adapter.
//!
//! During a request, [`QueueingTelemetrySink`] serializes each auction
//! telemetry batch to NDJSON and queues the body on the request's
//! [`TelemetryQueue`]. After the response is delivered, the entry point
//! queues the sampled access row, and [`send_queued_batches`] sends each
//! queued body as one Events API request to its own dataset.
//! `EdgeZero` cancels an outbound request whose pending handle is dropped, so a
//! request cannot be left to finish on its own while the response streams.

use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use edgezero_core::error::EdgeError;
use edgezero_core::http::{Method, header};
use edgezero_core::outbound::{HttpClient, OutboundCachePolicy, ResponseDecoding};
use edgezero_core::time::MonotonicClock;
use error_stack::Report;
use trusted_server_core::auction::telemetry::{AuctionEventBatch, AuctionTelemetrySink};
use trusted_server_core::error::TrustedServerError;
use trusted_server_core::outbound::{
    DEFAULT_BUFFERED_RESPONSE_BYTES, OutboundRequestSource, buffered, outbound_error,
    outbound_request,
};
use trusted_server_core::platform::RuntimeServices;
use trusted_server_core::settings::TinybirdSettings;

const TINYBIRD_EVENTS_PATH: &str = "/v0/events";
const TINYBIRD_NDJSON_CONTENT_TYPE: &str = "application/x-ndjson";
/// Total timeout for one Events API request.
const TINYBIRD_TIMEOUT: Duration = Duration::from_secs(2);
const TINYBIRD_MAX_ROWS_PER_AUCTION_BATCH: usize = 512;
// Limit extra Fastly backend requests when a launch failure exceeds the body cap.
const TINYBIRD_MAX_LAUNCH_FAILURE_BODIES: usize = 4;

/// NDJSON bodies one request queued for sending after its response is delivered.
///
/// The Fastly entry point creates one per request and `prepare` inserts a
/// clone into the request extensions, where the per-request services find it.
/// Clones share one queue: [`QueueingTelemetrySink`] pushes onto it during
/// the request, the entry point adds the access row after delivery, and
/// [`send_queued_batches`] takes the bodies.
#[derive(Debug, Clone, Default)]
pub(crate) struct TelemetryQueue {
    auction: Arc<Mutex<Vec<Vec<String>>>>,
    access: Arc<Mutex<Option<String>>>,
}

impl TelemetryQueue {
    fn push(&self, bodies: Vec<String>) {
        self.auction
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(bodies);
    }

    /// Takes the queued bodies grouped by auction, leaving the queue empty.
    pub(crate) fn take(&self) -> Vec<Vec<String>> {
        std::mem::take(&mut *self.auction.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Queues this request's one access row, replacing any earlier row.
    pub(crate) fn set_access_row(&self, row: String) {
        *self.access.lock().unwrap_or_else(PoisonError::into_inner) = Some(row);
    }

    /// Takes the queued access row, if any.
    pub(crate) fn take_access_row(&self) -> Option<String> {
        self.access
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

/// Whether a request is sampled into access telemetry.
///
/// Compares a uniform `roll` in `[0, 1)` directly against `rate`, so every
/// positive rate samples with exactly that probability and the emitted
/// `sample_rate` stays a correct weight for volume estimates. `rate <= 0.0`
/// never samples and `rate >= 1.0` always does.
#[must_use]
pub(crate) fn sampled_in(rate: f64, roll: f64) -> bool {
    roll < rate
}

/// Auction telemetry sink that queues each batch as NDJSON instead of sending it.
pub(crate) struct QueueingTelemetrySink {
    max_body_bytes: usize,
    queue: TelemetryQueue,
}

impl QueueingTelemetrySink {
    /// Creates a sink that queues on `queue`, bounded by `config`'s body limit.
    pub(crate) fn new(config: &TinybirdSettings, queue: TelemetryQueue) -> Self {
        Self {
            max_body_bytes: config.max_body_bytes,
            queue,
        }
    }

    fn validate_batch(batch: &AuctionEventBatch) -> Result<(), Report<TrustedServerError>> {
        if batch.row_count() > TINYBIRD_MAX_ROWS_PER_AUCTION_BATCH {
            return Err(Report::new(TrustedServerError::Proxy {
                message: format!(
                    "auction telemetry batch has {} rows, exceeding {} row limit",
                    batch.row_count(),
                    TINYBIRD_MAX_ROWS_PER_AUCTION_BATCH
                ),
            }));
        }
        Ok(())
    }

    /// Packs a synchronous launch failure within the body, row and request
    /// limits, encoding each row once.
    ///
    /// The summary leads the first body, followed by as many provider rows as
    /// fit; the rest are logged as dropped. A batch that fits produces the one
    /// body [`AuctionEventBatch::to_ndjson`] would.
    ///
    /// # Errors
    ///
    /// Returns an error when a row cannot be serialized, or when the summary
    /// row alone exceeds the body limit, so provider rows are never queued
    /// without their summary.
    fn pack_launch_failure(
        &self,
        batch: &AuctionEventBatch,
    ) -> Result<Vec<String>, Report<TrustedServerError>> {
        let Some((summary, provider_rows)) = batch.rows().split_first() else {
            return Ok(Vec::new());
        };
        let mut body = summary.to_ndjson_line()?;
        if body.len() > self.max_body_bytes {
            // Provider rows without their summary would count failures for an
            // auction the overview never records.
            return Err(Report::new(TrustedServerError::Proxy {
                message: format!(
                    "auction telemetry summary row exceeds {} byte limit",
                    self.max_body_bytes
                ),
            }));
        }
        let mut bodies = Vec::new();
        let mut queued_rows = 1;
        for row in provider_rows
            .iter()
            .take(TINYBIRD_MAX_ROWS_PER_AUCTION_BATCH - 1)
        {
            let line = row.to_ndjson_line()?;
            if line.len() > self.max_body_bytes {
                continue;
            }
            if line.len() > self.max_body_bytes - body.len() {
                bodies.push(std::mem::take(&mut body));
                if bodies.len() == TINYBIRD_MAX_LAUNCH_FAILURE_BODIES {
                    break;
                }
            }
            body.push_str(&line);
            queued_rows += 1;
        }
        if !body.is_empty() {
            bodies.push(body);
        }
        if queued_rows < batch.row_count() {
            log::warn!(
                "dropping {} launch-failure telemetry rows that exceed Tinybird limits",
                batch.row_count() - queued_rows
            );
        }
        Ok(bodies)
    }
}

#[async_trait::async_trait(?Send)]
impl AuctionTelemetrySink for QueueingTelemetrySink {
    async fn emit_auction_events(
        &self,
        _services: &RuntimeServices,
        batch: AuctionEventBatch,
    ) -> Result<(), Report<TrustedServerError>> {
        if batch.is_empty() {
            return Ok(());
        }

        let bodies = if batch.is_synchronous_launch_failure() {
            self.pack_launch_failure(&batch)?
        } else {
            Self::validate_batch(&batch)?;
            vec![batch.to_ndjson(self.max_body_bytes)?]
        };
        if !bodies.is_empty() {
            log::info!(
                "queueing auction telemetry for Tinybird rows={} bodies={} bytes={}",
                batch.row_count(),
                bodies.len(),
                bodies.iter().map(String::len).sum::<usize>()
            );
            self.queue.push(bodies);
        }
        Ok(())
    }
}

/// Sends every body queued on `queue` to `config`'s Events API, one request each.
///
/// Auction groups go to their dataset first, then the access row goes to its own dataset.
/// Best effort: a failed request is logged, followed by `log_context`, and the
/// rest are attempted within their auction group's time budget. A group has
/// one 2 s budget even when split across requests. When the first request of a
/// split group, which carries the summary, is not delivered, the rest of that
/// group is dropped. Every request bypasses cache.
pub(crate) async fn send_queued_batches(
    client: &HttpClient,
    config: &TinybirdSettings,
    queue: &TelemetryQueue,
    log_context: &dyn fmt::Display,
    clock: &MonotonicClock,
) {
    let auction_groups = queue.take();
    let access_groups: Vec<_> = queue
        .take_access_row()
        .into_iter()
        .map(|row| vec![row])
        .collect();
    for (kind, dataset, token, groups) in [
        (
            "auction",
            &config.auction_dataset,
            &config.auction_token_secret,
            auction_groups,
        ),
        (
            "access",
            &config.access_dataset,
            &config.access_token_secret,
            access_groups,
        ),
    ] {
        if groups.is_empty() {
            continue;
        }
        let Some(token) = token.as_ref() else {
            log::error!(
                "dropping {} queued {kind} telemetry batch(es): no Tinybird {kind} token is resolved{log_context}",
                groups.len()
            );
            continue;
        };
        let uri = tinybird_events_uri(&config.api_host, dataset);
        for bodies in groups {
            let split = bodies.len() > 1;
            let deadline = split.then(|| clock.deadline_after(TINYBIRD_TIMEOUT));
            for (index, body) in bodies.into_iter().enumerate() {
                if deadline.is_some_and(|deadline| deadline.is_expired_at(clock.now())) {
                    log::warn!(
                        "dropping remaining launch-failure telemetry after the Tinybird timeout{log_context}"
                    );
                    break;
                }
                let bytes = body.len();
                let request = outbound_request(Method::POST, &uri)
                    .and_then(|request| {
                        request.header(header::AUTHORIZATION, format!("Bearer {}", token.expose()))
                    })
                    .and_then(|request| {
                        request.header(header::CONTENT_TYPE, TINYBIRD_NDJSON_CONTENT_TYPE)
                    });
                let request = match request {
                    Ok(request) => buffered(
                        request.body(body),
                        TINYBIRD_TIMEOUT,
                        DEFAULT_BUFFERED_RESPONSE_BYTES,
                        ResponseDecoding::Original,
                    )
                    .cache_policy(OutboundCachePolicy::Bypass),
                    Err(error) => {
                        log_send_failure(
                            error,
                            "the Events API request could not be built".to_owned(),
                            log_context,
                        );
                        if index == 0 && split {
                            break;
                        }
                        continue;
                    }
                };

                let request = match deadline {
                    Some(deadline) => request.deadline(deadline),
                    None => request,
                };
                log::info!(
                    "sending {kind} telemetry to Tinybird dataset={} bytes={bytes} host={}",
                    dataset,
                    config.api_host
                );
                let delivered = match client.send(request).await {
                    Ok(response) if response.status().is_success() => true,
                    Ok(response) => {
                        log::warn!(
                            "Tinybird Events API answered {} for dataset {}{log_context}",
                            response.status(),
                            dataset
                        );
                        false
                    }
                    Err(error) => {
                        log_send_failure(
                            error,
                            format!("the Events API request for dataset {} failed", dataset),
                            log_context,
                        );
                        false
                    }
                };
                // Provider rows without their summary would count failures for an
                // auction the overview never records.
                if split && index == 0 && !delivered {
                    log::warn!(
                        "dropping remaining launch-failure telemetry because its summary was not delivered{log_context}"
                    );
                    break;
                }
            }
        }
    }
}

/// Logs one failed Tinybird send at warn, as one line followed by `log_context`.
///
/// The line is the [`outbound_error`] report with the `failed` step. The
/// report carries the failure's budget source and provider detail, never the
/// error's message, which can hold provider text or a URL.
fn log_send_failure(error: EdgeError, failed: String, log_context: &dyn fmt::Display) {
    let report = outbound_error(
        error,
        TrustedServerError::Proxy { message: failed },
        OutboundRequestSource::Internal,
    );
    log::warn!("Tinybird telemetry send failed: {report:?}{log_context}");
}

fn tinybird_events_uri(api_host: &str, dataset: &str) -> String {
    format!(
        "https://{api_host}{TINYBIRD_EVENTS_PATH}?name={}",
        urlencoding::encode(dataset)
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use edgezero_core::http::StatusCode;
    use edgezero_core::outbound::ResponseMode;
    use trusted_server_core::auction::telemetry::AuctionEventRow;
    use trusted_server_core::platform::ClientInfo;
    use trusted_server_core::redacted::Redacted;
    use trusted_server_core::test_support::logging::LogCapture;
    use trusted_server_core::test_support::scripted_client::{
        ExpectedTransport, ScriptedHttpClient, ScriptedReply, TestClock,
    };
    use trusted_server_core::test_support::telemetry::launch_failure_batch;

    use super::*;
    use crate::platform::{
        FastlyPlatformConfigStore, FastlyPlatformSecretStore, RequestGeo, UnavailableKvStore,
    };

    const TEST_USER_AGENT: &str =
        "FictionalBrowser/123.4 (FictionalOS 10.2; FictionalDevice) ExampleRenderer/567.8";

    /// Events API URI of [`enabled_config`].
    pub(crate) const EVENTS_URI: &str =
        "https://api.tinybird.example.com/v0/events?name=auction_events_raw";

    pub(crate) fn test_row() -> AuctionEventRow {
        AuctionEventRow {
            event_ts: "2026-06-23 00:00:00.000".to_owned(),
            event_kind: "summary".to_owned(),
            auction_id: "550e8400-e29b-41d4-a716-446655440000".to_owned(),
            auction_source: "auction_api".to_owned(),
            publisher_domain: "test-publisher.example".to_owned(),
            page_path: "/".to_owned(),
            country: "US".to_owned(),
            region: None,
            is_mobile: 0,
            is_known_browser: 1,
            user_agent: Some(TEST_USER_AGENT.to_owned()),
            gdpr_applies: 0,
            consent_present: 0,
            terminal_status: Some("completed".to_owned()),
            terminal_reason: None,
            slot_count: Some(1),
            total_time_ms: Some(1),
            winning_bid_count: Some(0),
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
            origin_cache_shareable: None,
        }
    }

    pub(crate) fn enabled_config() -> TinybirdSettings {
        TinybirdSettings {
            enabled: true,
            api_host: "api.tinybird.example.com".to_owned(),
            secret_store: None,
            auction_dataset: "auction_events_raw".to_owned(),
            auction_enabled: true,
            auction_token_secret: Some(Redacted::new("append-token".to_owned())),
            access_enabled: false,
            access_dataset: "access_logs_v2".to_owned(),
            access_token_secret: None,
            access_sample_rate: 0.0,
            max_body_bytes: 1024 * 1024,
        }
    }

    /// Services whose outbound requests go through `client`.
    pub(crate) fn test_services(client: &ScriptedHttpClient) -> RuntimeServices {
        RuntimeServices::builder()
            .config_store(Arc::new(FastlyPlatformConfigStore::read_only()))
            .secret_store(Arc::new(FastlyPlatformSecretStore::read_only()))
            .kv_store(Arc::new(UnavailableKvStore))
            .outbound_client(client.http_client())
            .clock(TestClock::new().monotonic_clock())
            .geo(Arc::new(RequestGeo::default()))
            .client_info(ClientInfo::default())
            .build()
    }

    fn queue_of(bodies: &[&str]) -> TelemetryQueue {
        let queue = TelemetryQueue::default();
        for body in bodies {
            queue.push(vec![(*body).to_owned()]);
        }
        queue
    }

    /// Asserts `request` is one Events API POST of `body` with today's headers.
    pub(crate) fn assert_events_request(
        request: &trusted_server_core::test_support::scripted_client::RecordedRequest,
        body: &str,
    ) {
        assert_eq!(request.method, Method::POST, "should POST to Tinybird");
        assert_eq!(
            request.uri.to_string(),
            EVENTS_URI,
            "should target the dataset on the region host"
        );
        request.assert_headers(&[
            (header::AUTHORIZATION.as_str(), "Bearer append-token"),
            (header::CONTENT_TYPE.as_str(), TINYBIRD_NDJSON_CONTENT_TYPE),
        ]);
        assert_eq!(
            request.body.as_ref(),
            body.as_bytes(),
            "should send the queued NDJSON body"
        );
        request.assert_transport(ExpectedTransport {
            timeout: TINYBIRD_TIMEOUT,
            response_mode: ResponseMode::Buffered {
                max_bytes: DEFAULT_BUFFERED_RESPONSE_BYTES,
            },
            response_decoding: ResponseDecoding::Original,
            cache_policy: OutboundCachePolicy::Bypass,
        });
    }

    #[test]
    fn events_uri_targets_the_encoded_dataset_on_its_region_host() {
        for (case, dataset, expected) in [
            ("plain", "auction_events_raw", EVENTS_URI),
            (
                "escaped",
                "auction events/raw",
                "https://api.tinybird.example.com/v0/events?name=auction%20events%2Fraw",
            ),
        ] {
            assert_eq!(
                tinybird_events_uri("api.tinybird.example.com", dataset),
                expected,
                "{case}: should target the exact regional Events API URL"
            );
        }
    }

    #[tokio::test]
    async fn sink_queues_only_nonempty_batches_within_the_row_limit() {
        for (case, count, expected_queued) in [
            ("one row", 1, 1),
            ("empty", 0, 0),
            ("over limit", TINYBIRD_MAX_ROWS_PER_AUCTION_BATCH + 1, 0),
        ] {
            let client = ScriptedHttpClient::forbidding();
            let queue = TelemetryQueue::default();
            let sink = QueueingTelemetrySink::new(&enabled_config(), queue.clone());

            let result = sink
                .emit_auction_events(
                    &test_services(&client),
                    AuctionEventBatch::new(vec![test_row(); count]),
                )
                .await;

            assert_eq!(
                result.is_err(),
                count > TINYBIRD_MAX_ROWS_PER_AUCTION_BATCH,
                "{case}: should reject only the oversized batch: {result:?}"
            );
            client.assert_no_requests();
            let groups = queue.take();
            assert_eq!(
                groups.len(),
                expected_queued,
                "{case}: should queue only valid nonempty batches"
            );
            if let [group] = groups.as_slice() {
                let [body] = group.as_slice() else {
                    panic!("{case}: should queue one body per auction");
                };
                assert!(
                    body.ends_with('\n'),
                    "{case}: should keep the NDJSON newline"
                );
                assert!(
                    body.contains(TEST_USER_AGENT),
                    "{case}: should preserve the complete user agent"
                );
            }
        }
    }

    /// Encoded length of `row`, newline included.
    fn line_len(row: &AuctionEventRow) -> usize {
        row.to_ndjson_line().expect("should encode the row").len()
    }

    /// Encoded `rows`, one line each.
    fn lines(rows: &[AuctionEventRow]) -> Vec<String> {
        rows.iter()
            .map(|row| row.to_ndjson_line().expect("should encode the row"))
            .collect()
    }

    /// A user agent that grows the longest row of the launch failure for
    /// `providers` to exactly `max_body_bytes`.
    fn filling_user_agent(max_body_bytes: usize, providers: &[&str]) -> String {
        let longest = launch_failure_batch("", providers)
            .rows()
            .iter()
            .map(line_len)
            .max()
            .expect("should build a summary row");
        "x".repeat(max_body_bytes - longest)
    }

    #[tokio::test]
    async fn sink_splits_launch_failures_at_the_minimum_body_limit() {
        let client = ScriptedHttpClient::forbidding();
        let queue = TelemetryQueue::default();
        let mut config = enabled_config();
        config.max_body_bytes = 1024;
        let sink = QueueingTelemetrySink::new(&config, queue.clone());
        let user_agent = filling_user_agent(config.max_body_bytes, &["first", "second"]);
        let batch = launch_failure_batch(&user_agent, &["first", "second"]);
        let expected = lines(batch.rows());

        sink.emit_auction_events(&test_services(&client), batch)
            .await
            .expect("should queue the summary and provider rows in separate bounded bodies");

        let groups = queue.take();
        let [bodies] = groups.as_slice() else {
            panic!("should queue one auction group");
        };
        assert_eq!(
            *bodies, expected,
            "should queue one row per body at 1 KiB, summary first"
        );

        let oversized = "x".repeat(config.max_body_bytes);
        let mut providers = vec!["first", oversized.as_str(), "second"];
        providers.extend(["third"; 5]);
        let batch = launch_failure_batch(&user_agent, &providers);
        let fitting = batch
            .rows()
            .iter()
            .filter(|row| line_len(row) <= config.max_body_bytes)
            .take(TINYBIRD_MAX_LAUNCH_FAILURE_BODIES)
            .cloned()
            .collect::<Vec<_>>();
        sink.emit_auction_events(&test_services(&client), batch)
            .await
            .expect("should queue fitting rows despite an oversized one");

        let groups = queue.take();
        let [capped] = groups.as_slice() else {
            panic!("should queue one capped group");
        };
        assert_eq!(
            *capped,
            lines(&fitting),
            "should skip the oversized row and bound the backend requests"
        );
    }

    #[tokio::test]
    async fn sink_queues_a_fitting_launch_failure_as_one_unsplit_body() {
        let client = ScriptedHttpClient::forbidding();
        let queue = TelemetryQueue::default();
        let config = enabled_config();
        let sink = QueueingTelemetrySink::new(&config, queue.clone());
        let batch = launch_failure_batch(TEST_USER_AGENT, &["first", "second"]);
        let expected = batch
            .to_ndjson(config.max_body_bytes)
            .expect("should fit the default body limit");

        sink.emit_auction_events(&test_services(&client), batch)
            .await
            .expect("should queue the launch failure");

        assert_eq!(
            queue.take(),
            [vec![expected]],
            "should queue the one body to_ndjson produces"
        );
    }

    #[tokio::test]
    async fn sink_rejects_a_launch_failure_whose_summary_exceeds_the_body_limit() {
        let client = ScriptedHttpClient::forbidding();
        let queue = TelemetryQueue::default();
        let mut config = enabled_config();
        config.max_body_bytes = 1024;
        let sink = QueueingTelemetrySink::new(&config, queue.clone());
        // Pad the shared user agent until the bidder row exactly fits. The
        // summary row is longer, so it alone exceeds the limit.
        let bidder_len = line_len(&launch_failure_batch("", &["a"]).rows()[1]);
        let batch = launch_failure_batch(&"x".repeat(config.max_body_bytes - bidder_len), &["a"]);
        let [summary, bidder] = batch.rows() else {
            panic!("should build a summary and one bidder row");
        };
        assert!(
            line_len(summary) > config.max_body_bytes,
            "the summary row should exceed the body limit"
        );
        assert_eq!(
            line_len(bidder),
            config.max_body_bytes,
            "the bidder row should fit the body limit"
        );

        let error = sink
            .emit_auction_events(&test_services(&client), batch)
            .await
            .expect_err("should reject the batch like any other oversized batch");

        assert!(
            format!("{error:?}").contains("exceeds 1024 byte limit"),
            "should report the body limit: {error:?}"
        );
        assert!(
            queue.take().is_empty(),
            "should not queue the bidder row without its summary"
        );
    }

    #[tokio::test]
    async fn sink_splits_only_batches_core_marks_as_launch_failures() {
        let client = ScriptedHttpClient::forbidding();
        let queue = TelemetryQueue::default();
        let mut config = enabled_config();
        config.max_body_bytes = 1024;
        let sink = QueueingTelemetrySink::new(&config, queue.clone());
        // The same rows in the same order, without core's mark.
        let marked = launch_failure_batch(TEST_USER_AGENT, &["first", "second"]);
        assert!(
            marked.to_ndjson(config.max_body_bytes).is_err(),
            "the rows together should exceed the body limit"
        );
        let look_alike = AuctionEventBatch::new(marked.rows().to_vec());

        let result = sink
            .emit_auction_events(&test_services(&client), look_alike)
            .await;

        assert!(result.is_err(), "should reject an unmarked oversized batch");
        assert!(queue.take().is_empty(), "should queue nothing");
    }

    #[test]
    fn queued_batches_post_once_each_with_the_token_timeout_and_bypass() {
        let clock = TestClock::new();
        let client = ScriptedHttpClient::new(&clock);
        for _ in 0..2 {
            client.respond_to(
                Method::POST,
                EVENTS_URI,
                ScriptedReply::status(StatusCode::ACCEPTED),
            );
        }
        let queue = queue_of(&["{\"row\":1}\n", "{\"row\":2}\n"]);

        clock.drive(send_queued_batches(
            &client.http_client(),
            &enabled_config(),
            &queue,
            &"",
            &clock.monotonic_clock(),
        ));

        let requests = client.requests();
        let [first, second] = requests.as_slice() else {
            panic!("should send one request per queued body, got {requests:?}");
        };
        assert_events_request(first, "{\"row\":1}\n");
        assert_events_request(second, "{\"row\":2}\n");
        assert!(queue.take().is_empty(), "should drain the queue");
    }

    #[test]
    fn split_bodies_share_the_first_requests_timeout() {
        let clock = TestClock::new();
        let monotonic_clock = clock.monotonic_clock();
        let deadline = monotonic_clock.deadline_after(TINYBIRD_TIMEOUT);
        let client = ScriptedHttpClient::new(&clock);
        for delay in [Duration::from_millis(1500), Duration::from_secs(1)] {
            client.respond_to(
                Method::POST,
                EVENTS_URI,
                ScriptedReply::status(StatusCode::ACCEPTED).after(delay),
            );
        }
        let queue = TelemetryQueue::default();
        queue.push(vec![
            "summary".to_owned(),
            "first".to_owned(),
            "second".to_owned(),
        ]);

        clock.drive(send_queued_batches(
            &client.http_client(),
            &enabled_config(),
            &queue,
            &"",
            &monotonic_clock,
        ));

        let requests = client.requests();
        let [summary, first_provider] = requests.as_slice() else {
            panic!("the second provider should not start after the budget expires");
        };
        assert_eq!(
            summary.body.as_ref(),
            b"summary",
            "should send the summary first"
        );
        assert_eq!(
            first_provider.body.as_ref(),
            b"first",
            "should attempt a provider with remaining budget"
        );
        assert_eq!(
            summary.deadline.map(|deadline| deadline.instant()),
            Some(deadline.instant()),
            "should start a shared deadline"
        );
        assert_eq!(
            first_provider.deadline.map(|deadline| deadline.instant()),
            Some(deadline.instant()),
            "should reuse the same deadline"
        );
        assert_eq!(
            first_provider.budget.duration,
            Duration::from_millis(500),
            "should give the provider only the remaining budget"
        );
    }

    #[test]
    fn a_failed_batch_does_not_stop_the_next_one() {
        let clock = TestClock::new();
        let client = ScriptedHttpClient::new(&clock);
        client
            .respond_to(
                Method::POST,
                EVENTS_URI,
                ScriptedReply::error(edgezero_core::error::EdgeError::bad_gateway(
                    "scripted Tinybird failure",
                )),
            )
            .respond_to(
                Method::POST,
                EVENTS_URI,
                ScriptedReply::status(StatusCode::ACCEPTED),
            );
        let queue = queue_of(&["{\"row\":1}\n", "{\"row\":2}\n"]);

        clock.drive(send_queued_batches(
            &client.http_client(),
            &enabled_config(),
            &queue,
            &"",
            &clock.monotonic_clock(),
        ));

        assert_eq!(
            client.requests().len(),
            2,
            "should still send the second body after the first fails"
        );
    }

    #[test]
    fn access_row_goes_to_the_access_dataset_with_the_access_token_after_auction_bodies() {
        const ACCESS_URI: &str = "https://api.tinybird.example.com/v0/events?name=access_logs_v2";
        let clock = TestClock::new();
        let client = ScriptedHttpClient::new(&clock);
        client
            .respond_to(
                Method::POST,
                EVENTS_URI,
                ScriptedReply::status(StatusCode::ACCEPTED),
            )
            .respond_to(
                Method::POST,
                ACCESS_URI,
                ScriptedReply::status(StatusCode::ACCEPTED),
            );
        let mut config = enabled_config();
        config.access_enabled = true;
        config.access_token_secret = Some(Redacted::new("access-token".to_owned()));
        let queue = queue_of(&["{\"row\":1}\n"]);
        queue.set_access_row("{\"access\":1}".to_owned());

        clock.drive(send_queued_batches(
            &client.http_client(),
            &config,
            &queue,
            &"",
            &clock.monotonic_clock(),
        ));

        let requests = client.requests();
        assert_eq!(
            requests.len(),
            2,
            "should send the auction body and the access row"
        );
        assert_events_request(&requests[0], "{\"row\":1}\n");
        assert_eq!(
            requests[1].uri.to_string(),
            ACCESS_URI,
            "should send the access row last, to the access dataset"
        );
        requests[1].assert_headers(&[
            (header::AUTHORIZATION.as_str(), "Bearer access-token"),
            (header::CONTENT_TYPE.as_str(), TINYBIRD_NDJSON_CONTENT_TYPE),
        ]);
        assert_eq!(requests[1].body.as_ref(), b"{\"access\":1}");
        assert!(
            queue.take_access_row().is_none(),
            "should drain the access row"
        );
    }

    #[test]
    fn access_row_without_an_access_token_is_dropped_without_a_request() {
        let clock = TestClock::new();
        let client = ScriptedHttpClient::new(&clock);
        let queue = TelemetryQueue::default();
        queue.set_access_row("{\"access\":1}".to_owned());

        clock.drive(send_queued_batches(
            &client.http_client(),
            &enabled_config(),
            &queue,
            &"",
            &clock.monotonic_clock(),
        ));

        assert!(
            client.requests().is_empty(),
            "should not send an access row without its token"
        );
    }

    #[test]
    fn sampled_in_keeps_exact_probability_at_the_boundaries() {
        assert!(sampled_in(1.0, 0.999_999), "a full rate always samples in");
        assert!(!sampled_in(0.0, 0.0), "a zero rate never samples in");
        assert!(
            sampled_in(0.000_000_1, 0.000_000_05),
            "a tiny positive rate still samples proportionally"
        );
        assert!(!sampled_in(0.000_000_1, 0.000_000_2));
    }

    #[test]
    fn a_split_group_continues_only_after_its_summary_is_delivered() {
        const ACCESS_URI: &str = "https://api.tinybird.example.com/v0/events?name=access_logs_v2";
        let accepted = || ScriptedReply::status(StatusCode::ACCEPTED);
        let failed = || ScriptedReply::error(EdgeError::bad_gateway("scripted Tinybird failure"));
        for (case, replies, expected) in [
            (
                "summary answered 503",
                vec![
                    ScriptedReply::status(StatusCode::SERVICE_UNAVAILABLE),
                    accepted(),
                ],
                vec!["summary", "next auction"],
            ),
            (
                "summary transport error",
                vec![failed(), accepted()],
                vec!["summary", "next auction"],
            ),
            (
                "provider failure after the summary",
                vec![accepted(), failed(), accepted(), accepted()],
                vec!["summary", "first", "second", "next auction"],
            ),
        ] {
            let clock = TestClock::new();
            let client = ScriptedHttpClient::new(&clock);
            for reply in replies {
                client.respond_to(Method::POST, EVENTS_URI, reply);
            }
            let queue = TelemetryQueue::default();
            queue.push(vec![
                "summary".to_owned(),
                "first".to_owned(),
                "second".to_owned(),
            ]);
            queue.push(vec!["next auction".to_owned()]);
            queue.set_access_row("access".to_owned());
            client.respond_to(Method::POST, ACCESS_URI, accepted());
            let mut config = enabled_config();
            config.access_token_secret = Some(Redacted::new("access-token".to_owned()));

            clock.drive(send_queued_batches(
                &client.http_client(),
                &config,
                &queue,
                &"",
                &clock.monotonic_clock(),
            ));

            let requests = client.requests();
            let (access, auction) = requests.split_last().expect("should send the access row");
            assert_eq!(
                access.uri.to_string(),
                ACCESS_URI,
                "{case}: access is independent of auction delivery"
            );
            assert_eq!(access.body.as_ref(), b"access");
            let sent: Vec<_> = auction
                .iter()
                .map(|request| String::from_utf8_lossy(request.body.as_ref()).into_owned())
                .collect();
            assert_eq!(
                sent, expected,
                "{case}: should send provider bodies only after their summary is delivered"
            );
        }
    }

    #[test]
    fn send_and_build_failures_log_one_line_each() {
        let clock = TestClock::new();
        let client = ScriptedHttpClient::new(&clock);
        client.respond_to(
            Method::POST,
            EVENTS_URI,
            ScriptedReply::error(EdgeError::bad_gateway("tinybird provider text")),
        );
        let mut unbuildable = enabled_config();
        unbuildable.api_host = "api tinybird.example.com".to_owned();
        let capture = LogCapture::start();

        clock.drive(send_queued_batches(
            &client.http_client(),
            &enabled_config(),
            &queue_of(&["{\"row\":1}\n"]),
            &" [request=example]",
            &clock.monotonic_clock(),
        ));
        clock.drive(send_queued_batches(
            &client.http_client(),
            &unbuildable,
            &queue_of(&["{\"row\":2}\n"]),
            &" [request=example]",
            &clock.monotonic_clock(),
        ));

        let warnings = capture.take_all();
        let messages: Vec<&str> = warnings
            .iter()
            .map(|warning| warning.message.as_str())
            .collect();
        assert_eq!(
            messages.len(),
            2,
            "should log one line each for the send failure and the build failure, got {messages:?}"
        );
        for step in [
            "the Events API request for dataset auction_events_raw failed",
            "the Events API request could not be built",
        ] {
            assert!(
                warnings.iter().any(|warning| {
                    warning.level == log::Level::Warn
                        && warning
                            .message
                            .starts_with("Tinybird telemetry send failed:")
                        && warning.message.contains(step)
                        && warning.message.ends_with(" [request=example]")
                }),
                "should log the report for `{step}` with the log context"
            );
        }
        assert!(
            warnings
                .iter()
                .all(|warning| !warning.message.contains("tinybird provider text")),
            "should keep the provider text out of the logs"
        );
        assert_eq!(
            client.requests().len(),
            1,
            "should send only the request that could be built"
        );
    }

    #[tokio::test]
    async fn an_empty_queue_sends_nothing() {
        let client = ScriptedHttpClient::forbidding();

        send_queued_batches(
            &client.http_client(),
            &enabled_config(),
            &TelemetryQueue::default(),
            &"",
            &MonotonicClock::default(),
        )
        .await;

        client.assert_no_requests();
    }
}
