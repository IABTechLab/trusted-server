//! Fastly's direct Tinybird Events API delivery, after application commitment.

use std::fmt;
use std::time::Duration;

use edgezero_core::error::EdgeError;
use edgezero_core::http::{Method, header};
use edgezero_core::outbound::{HttpClient, OutboundCachePolicy, ResponseDecoding};
use edgezero_core::time::MonotonicClock;
use trusted_server_core::outbound::{DEFAULT_BUFFERED_RESPONSE_BYTES, buffered, outbound_request};
use trusted_server_core::settings::TinybirdSettings;

use crate::telemetry::{PendingTelemetry, QueuedAuction};

const TINYBIRD_EVENTS_PATH: &str = "/v0/events";
const TINYBIRD_NDJSON_CONTENT_TYPE: &str = "application/x-ndjson";
/// Total timeout for one Events API request or for one split auction.
const TINYBIRD_TIMEOUT: Duration = Duration::from_secs(2);
const TINYBIRD_MAX_ROWS_PER_AUCTION_BATCH: usize = 512;
// Limit extra Fastly backend requests when a launch failure exceeds the body cap.
const TINYBIRD_MAX_LAUNCH_FAILURE_BODIES: usize = 4;

#[derive(Debug, PartialEq, Eq)]
enum PackingError {
    RowLimit,
    BodyLimit,
}

struct PackedAuction {
    bodies: Vec<String>,
    excluded_rows: usize,
}

fn framed_bytes(record: &str) -> usize {
    record.len() + 1
}

fn append_line(body: &mut String, record: &str) {
    body.push_str(record);
    body.push('\n');
}

/// Only ordinary batches can be rejected from their row count alone.
pub(crate) fn rejects_row_count(rows: usize, synchronous_launch_failure: bool) -> bool {
    !synchronous_launch_failure && rows > TINYBIRD_MAX_ROWS_PER_AUCTION_BATCH
}

fn pack_auction(
    auction: &QueuedAuction,
    max_body_bytes: usize,
) -> Result<PackedAuction, PackingError> {
    if rejects_row_count(auction.row_count(), auction.synchronous_launch_failure) {
        return Err(PackingError::RowLimit);
    }
    if !auction.synchronous_launch_failure {
        let bytes = auction.records().map(framed_bytes).sum();
        if bytes > max_body_bytes {
            return Err(PackingError::BodyLimit);
        }
        let mut body = String::with_capacity(bytes);
        for record in auction.records() {
            append_line(&mut body, record);
        }
        return Ok(PackedAuction {
            bodies: vec![body],
            excluded_rows: 0,
        });
    }

    // Only a marked launch failure may split, and details must never go
    // without the summary. Consider only the first 512 rows of the auction.
    if framed_bytes(&auction.summary) > max_body_bytes {
        return Err(PackingError::BodyLimit);
    }
    let mut bodies = Vec::new();
    let mut body = String::new();
    append_line(&mut body, &auction.summary);
    let mut packed_rows = 1;
    for detail in auction
        .details
        .iter()
        .take(TINYBIRD_MAX_ROWS_PER_AUCTION_BATCH - 1)
    {
        let bytes = framed_bytes(detail);
        if bytes > max_body_bytes {
            continue;
        }
        if bytes > max_body_bytes - body.len() {
            bodies.push(std::mem::take(&mut body));
            if bodies.len() == TINYBIRD_MAX_LAUNCH_FAILURE_BODIES {
                break;
            }
        }
        append_line(&mut body, detail);
        packed_rows += 1;
    }
    if !body.is_empty() {
        bodies.push(body);
    }
    Ok(PackedAuction {
        bodies,
        excluded_rows: auction.row_count() - packed_rows,
    })
}

#[derive(Default)]
struct SendOutcomes {
    excluded_rows: usize,
    row_limit: usize,
    body_limit: usize,
    missing_token: usize,
    attempted: usize,
    accepted: usize,
    unbuilt: usize,
    http_rejected: usize,
    transport_failed: usize,
    timed_out: usize,
    skipped_summary: usize,
    skipped_deadline: usize,
}

impl SendOutcomes {
    fn log_failures(&self, log_context: &dyn fmt::Display) {
        if self.excluded_rows == 0
            && self.unbuilt == 0
            && self.attempted == self.accepted
            && self.skipped_summary == 0
            && self.skipped_deadline == 0
        {
            return;
        }
        // API responses describe HTTP requests, not per-row ingestion.
        // Never log outbound errors, which can carry URL or provider text.
        log::warn!(
            "Tinybird auction telemetry incomplete: excluded_rows={} auctions_row_limit={} \
             auctions_body_limit={} auctions_no_token={} requests_attempted={} \
             requests_accepted={} requests_unbuilt={} requests_http_rejected={} \
             requests_transport_failed={} requests_timed_out={} requests_skipped_summary={} \
             requests_skipped_deadline={}{log_context}",
            self.excluded_rows,
            self.row_limit,
            self.body_limit,
            self.missing_token,
            self.attempted,
            self.accepted,
            self.unbuilt,
            self.http_rejected,
            self.transport_failed,
            self.timed_out,
            self.skipped_summary,
            self.skipped_deadline,
        );
    }
}

/// Packs and sends each auction to the configured Tinybird Events API.
///
/// Best effort: each split auction shares one 2 s budget, and its details
/// are skipped if the summary request was not accepted. Other auctions are
/// independent. Every send bypasses cache. Failures are reported once.
pub(crate) async fn send_auctions(
    client: &HttpClient,
    config: &TinybirdSettings,
    pending: &PendingTelemetry,
    log_context: &dyn fmt::Display,
    clock: &MonotonicClock,
) {
    if !config.enabled || pending.is_empty() {
        return;
    }
    let mut outcomes = SendOutcomes {
        excluded_rows: pending.over_limit_rows,
        ..SendOutcomes::default()
    };
    let Some(token) = config.auction_token_secret.as_ref() else {
        outcomes.missing_token = pending.auctions.len() + pending.over_limit_auctions;
        outcomes.excluded_rows += pending
            .auctions
            .iter()
            .map(QueuedAuction::row_count)
            .sum::<usize>();
        outcomes.log_failures(log_context);
        return;
    };
    outcomes.row_limit = pending.over_limit_auctions;
    let uri = tinybird_events_uri(&config.api_host, &config.auction_dataset);

    for auction in &pending.auctions {
        let packed = match pack_auction(auction, config.max_body_bytes) {
            Ok(packed) => packed,
            Err(error) => {
                outcomes.excluded_rows += auction.row_count();
                match error {
                    PackingError::RowLimit => outcomes.row_limit += 1,
                    PackingError::BodyLimit => outcomes.body_limit += 1,
                }
                continue;
            }
        };
        outcomes.excluded_rows += packed.excluded_rows;
        let count = packed.bodies.len();
        let deadline = (count > 1).then(|| clock.deadline_after(TINYBIRD_TIMEOUT));
        for (index, body) in packed.bodies.into_iter().enumerate() {
            if deadline.is_some_and(|deadline| deadline.is_expired_at(clock.now())) {
                outcomes.skipped_deadline += count - index;
                break;
            }
            let request = outbound_request(Method::POST, &uri)
                .and_then(|request| {
                    request.header(header::AUTHORIZATION, format!("Bearer {}", token.expose()))
                })
                .and_then(|request| {
                    request.header(header::CONTENT_TYPE, TINYBIRD_NDJSON_CONTENT_TYPE)
                });
            let accepted = match request {
                Ok(request) => {
                    let request = buffered(
                        request.body(body),
                        TINYBIRD_TIMEOUT,
                        DEFAULT_BUFFERED_RESPONSE_BYTES,
                        ResponseDecoding::Original,
                    )
                    .cache_policy(OutboundCachePolicy::Bypass);
                    let request = match deadline {
                        Some(deadline) => request.deadline(deadline),
                        None => request,
                    };
                    outcomes.attempted += 1;
                    match client.send(request).await {
                        Ok(response) if response.status().is_success() => {
                            outcomes.accepted += 1;
                            true
                        }
                        Ok(_) => {
                            outcomes.http_rejected += 1;
                            false
                        }
                        Err(EdgeError::GatewayTimeout { .. }) => {
                            outcomes.timed_out += 1;
                            false
                        }
                        Err(_) => {
                            outcomes.transport_failed += 1;
                            false
                        }
                    }
                }
                Err(_) => {
                    outcomes.unbuilt += 1;
                    false
                }
            };
            if index == 0 && !accepted {
                outcomes.skipped_summary += count - 1;
                break;
            }
        }
    }
    outcomes.log_failures(log_context);
}

fn tinybird_events_uri(api_host: &str, dataset: &str) -> String {
    format!(
        "https://{api_host}{TINYBIRD_EVENTS_PATH}?name={}",
        urlencoding::encode(dataset)
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Arc;

    use edgezero_core::http::StatusCode;
    use edgezero_core::outbound::ResponseMode;
    use trusted_server_core::auction::telemetry::{AuctionEventBatch, AuctionEventRow};
    use trusted_server_core::platform::{ClientInfo, RuntimeServices};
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
            auction_token_secret: Some(Redacted::new("append-token".to_owned())),
            access_enabled: false,
            access_dataset: "access_logs_raw".to_owned(),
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

    fn encode(batch: &AuctionEventBatch) -> QueuedAuction {
        QueuedAuction::from_batch(batch)
            .expect("should encode test auction")
            .expect("should include a summary")
    }

    /// Encoded length of a row, newline included.
    fn line_len(row: &AuctionEventRow) -> usize {
        row.to_ndjson_line().expect("should encode the row").len()
    }

    fn lines(rows: &[AuctionEventRow]) -> Vec<String> {
        rows.iter()
            .map(|row| row.to_ndjson_line().expect("should encode the row"))
            .collect()
    }

    /// Grows the longest row of a launch failure to exactly `max_body_bytes`.
    fn filling_user_agent(max_body_bytes: usize, providers: &[&str]) -> String {
        let longest = launch_failure_batch("", providers)
            .rows()
            .iter()
            .map(line_len)
            .max()
            .expect("should build a summary row");
        "x".repeat(max_body_bytes - longest)
    }

    #[test]
    fn packing_preserves_the_row_limit_for_ordinary_and_marked_auctions() {
        for count in [511, 512, 513] {
            let batch = launch_failure_batch(TEST_USER_AGENT, &vec!["provider"; count - 1]);
            let budget = enabled_config().max_body_bytes;
            let marked =
                pack_auction(&encode(&batch), budget).expect("should keep the launch failure");
            let expected: String = lines(&batch.rows()[..count.min(512)]).concat();
            assert_eq!(
                marked.bodies.as_slice(),
                std::slice::from_ref(&expected),
                "should keep at most the first 512 rows"
            );
            assert_eq!(
                marked.excluded_rows,
                count.saturating_sub(512),
                "should count excluded rows"
            );

            // Identical rows, but only the explicit marker permits partial delivery.
            let ordinary = AuctionEventBatch::new(batch.rows().to_vec());
            let packed = pack_auction(&encode(&ordinary), budget);
            if count > 512 {
                assert_eq!(
                    packed.err(),
                    Some(PackingError::RowLimit),
                    "should reject the whole auction"
                );
            } else {
                assert_eq!(
                    packed.expect("should fit an ordinary auction").bodies,
                    [expected],
                    "should keep all rows"
                );
            }
        }
    }

    #[test]
    fn packing_counts_the_newline_at_the_exact_body_boundary() {
        let batch = launch_failure_batch(TEST_USER_AGENT, &["first", "second"]);
        let expected = batch
            .to_ndjson(usize::MAX)
            .expect("should produce the existing wire bytes");
        let ordinary = encode(&AuctionEventBatch::new(batch.rows().to_vec()));
        let marked = encode(&batch);
        let bound = expected.len();
        for auction in [&ordinary, &marked] {
            assert_eq!(
                pack_auction(auction, bound)
                    .expect("should fit the exact byte bound")
                    .bodies
                    .as_slice(),
                std::slice::from_ref(&expected),
                "should produce the same body as to_ndjson",
            );
        }
        assert_eq!(
            pack_auction(&ordinary, bound - 1).err(),
            Some(PackingError::BodyLimit),
            "should reject an ordinary auction one byte over the bound",
        );
        let split = pack_auction(&marked, bound - 1).expect("should split a marked batch");
        assert_eq!(split.bodies.len(), 2, "should split before the bound");
        assert_eq!(
            split.bodies.concat(),
            expected,
            "should keep the complete records in order"
        );
        assert_eq!(split.excluded_rows, 0, "should retain every row here");
    }

    #[test]
    fn packing_caps_launch_failure_requests_and_skips_individually_oversized_details() {
        let bound = 1024;
        let user_agent = filling_user_agent(bound, &["first", "second"]);
        let oversized = "x".repeat(bound);
        let mut providers = vec!["first", oversized.as_str(), "second"];
        providers.extend(["third"; 5]);
        let batch = launch_failure_batch(&user_agent, &providers);
        let fitting = batch
            .rows()
            .iter()
            .filter(|row| line_len(row) <= bound)
            .take(TINYBIRD_MAX_LAUNCH_FAILURE_BODIES)
            .cloned()
            .collect::<Vec<_>>();

        let packed = pack_auction(&encode(&batch), bound)
            .expect("should pack fitting rows despite an oversized detail");

        assert_eq!(
            packed.bodies,
            lines(&fitting),
            "should skip the oversized row and cap requests"
        );
        assert_eq!(
            packed.excluded_rows,
            batch.row_count() - fitting.len(),
            "should count exclusions"
        );
    }

    #[test]
    fn packing_rejects_a_launch_failure_whose_summary_exceeds_the_body_limit() {
        let bound = 1024;
        // Pad the shared user agent until the bidder row exactly fits. The
        // summary row is longer, so it alone exceeds the limit.
        let bidder_len = line_len(&launch_failure_batch("", &["a"]).rows()[1]);
        let batch = launch_failure_batch(&"x".repeat(bound - bidder_len), &["a"]);
        let [summary, bidder] = batch.rows() else {
            panic!("should build a summary and one bidder row");
        };
        assert!(
            line_len(summary) > bound,
            "the summary row should exceed the body limit"
        );
        assert_eq!(
            line_len(bidder),
            bound,
            "the bidder row should fit the body limit"
        );

        assert_eq!(
            pack_auction(&encode(&batch), bound).err(),
            Some(PackingError::BodyLimit),
            "should never pack the bidder without its summary"
        );
    }

    fn pending(auctions: impl Into<Vec<QueuedAuction>>) -> PendingTelemetry {
        PendingTelemetry {
            auctions: auctions.into(),
            ..PendingTelemetry::default()
        }
    }

    fn one_row() -> QueuedAuction {
        encode(&AuctionEventBatch::new(vec![test_row()]))
    }

    fn split_auction() -> (TinybirdSettings, QueuedAuction, Vec<String>) {
        let mut config = enabled_config();
        config.max_body_bytes = 1024;
        let providers = ["first", "second"];
        let agent = filling_user_agent(config.max_body_bytes, &providers);
        let batch = launch_failure_batch(&agent, &providers);
        (config, encode(&batch), lines(batch.rows()))
    }

    #[test]
    fn auctions_post_once_each_with_the_token_timeout_and_bypass() {
        let clock = TestClock::new();
        let client = ScriptedHttpClient::new(&clock);
        for _ in 0..2 {
            client.respond_to(
                Method::POST,
                EVENTS_URI,
                ScriptedReply::status(StatusCode::ACCEPTED),
            );
        }

        clock.drive(send_auctions(
            &client.http_client(),
            &enabled_config(),
            &pending([one_row(), one_row()]),
            &"",
            &clock.monotonic_clock(),
        ));

        let requests = client.requests();
        let [first, second] = requests.as_slice() else {
            panic!("should send one request per auction, got {requests:?}");
        };
        let expected = test_row().to_ndjson_line().expect("should encode the row");
        assert_events_request(first, &expected);
        assert_events_request(second, &expected);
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
        let (config, auction, expected) = split_auction();
        let capture = LogCapture::start();

        clock.drive(send_auctions(
            &client.http_client(),
            &config,
            &pending([auction]),
            &"",
            &monotonic_clock,
        ));

        let requests = client.requests();
        let [summary, first_provider] = requests.as_slice() else {
            panic!("the second provider should not start after the budget expires");
        };
        assert_eq!(
            summary.body.as_ref(),
            expected[0].as_bytes(),
            "should send the summary first"
        );
        assert_eq!(
            first_provider.body.as_ref(),
            expected[1].as_bytes(),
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
        let warnings = capture.take_all();
        let [warning] = warnings.as_slice() else {
            panic!(
                "should emit one warning for the timeout and skipped request, got {}",
                warnings.len()
            );
        };
        assert!(
            warning.message.contains(
                "requests_timed_out=1 requests_skipped_summary=0 requests_skipped_deadline=1"
            ),
            "should distinguish timeout from expiry before a send: {}",
            warning.message
        );
    }

    #[test]
    fn a_split_group_continues_only_after_its_summary_is_accepted() {
        let accepted = || ScriptedReply::status(StatusCode::ACCEPTED);
        let failed = || ScriptedReply::error(EdgeError::bad_gateway("scripted Tinybird failure"));
        for (case, replies, keep_details) in [
            (
                "summary answered 503",
                vec![
                    ScriptedReply::status(StatusCode::SERVICE_UNAVAILABLE),
                    accepted(),
                ],
                false,
            ),
            ("summary transport error", vec![failed(), accepted()], false),
            (
                "detail failure after the summary",
                vec![accepted(), failed(), accepted(), accepted()],
                true,
            ),
        ] {
            let clock = TestClock::new();
            let client = ScriptedHttpClient::new(&clock);
            for reply in replies {
                client.respond_to(Method::POST, EVENTS_URI, reply);
            }
            let (config, auction, mut expected) = split_auction();
            if !keep_details {
                expected.truncate(1);
            }
            expected.push(
                test_row()
                    .to_ndjson_line()
                    .expect("should encode the ordinary summary"),
            );

            clock.drive(send_auctions(
                &client.http_client(),
                &config,
                &pending([auction, one_row()]),
                &"",
                &clock.monotonic_clock(),
            ));

            let sent: Vec<_> = client
                .requests()
                .iter()
                .map(|request| String::from_utf8_lossy(request.body.as_ref()).into_owned())
                .collect();
            assert_eq!(
                sent, expected,
                "{case}: should send the next auction regardless of earlier failures"
            );
        }
    }

    #[test]
    fn failures_log_once_per_request_without_provider_text() {
        let clock = TestClock::new();
        let client = ScriptedHttpClient::new(&clock);
        client
            .respond_to(
                Method::POST,
                EVENTS_URI,
                ScriptedReply::error(EdgeError::bad_gateway("secret Tinybird provider text")),
            )
            .respond_to(
                Method::POST,
                EVENTS_URI,
                ScriptedReply::status(StatusCode::SERVICE_UNAVAILABLE),
            );
        let mut unbuildable = enabled_config();
        unbuildable.api_host = "secret api tinybird.example.com".to_owned();
        let capture = LogCapture::start();

        for config in [enabled_config(), unbuildable] {
            clock.drive(send_auctions(
                &client.http_client(),
                &config,
                &pending([one_row(), one_row()]),
                &" [request=example]",
                &clock.monotonic_clock(),
            ));
        }

        let warnings = capture.take_all();
        let [send, build] = warnings.as_slice() else {
            panic!("should log one warning per request, got {}", warnings.len());
        };
        assert!(
            send.message.contains("requests_attempted=2 requests_accepted=0 requests_unbuilt=0 requests_http_rejected=1 requests_transport_failed=1"),
            "should report HTTP versus transport failure counts: {}", send.message
        );
        assert!(
            build
                .message
                .contains("requests_attempted=0 requests_accepted=0 requests_unbuilt=2"),
            "should not count unbuilt requests as transport attempts: {}",
            build.message
        );
        for warning in warnings {
            assert_eq!(warning.level, log::Level::Warn, "should warn on failure");
            assert!(
                warning.message.ends_with(" [request=example]"),
                "should include safe request context"
            );
            assert!(
                !warning.message.contains("secret"),
                "should redact error details"
            );
        }
        assert_eq!(
            client.requests().len(),
            2,
            "should only send requests that could be built"
        );
    }

    #[test]
    fn disabled_delivery_and_empty_input_neither_send_nor_report_a_missing_token() {
        let clock = TestClock::new();
        let client = ScriptedHttpClient::forbidding();
        let disabled = TinybirdSettings::default();
        let mut token_missing = enabled_config();
        token_missing.auction_token_secret = None;
        let capture = LogCapture::start();
        for (config, auctions) in [(&disabled, vec![one_row()]), (&token_missing, Vec::new())] {
            clock.drive(send_auctions(
                &client.http_client(),
                config,
                &pending(auctions),
                &"",
                &clock.monotonic_clock(),
            ));
        }
        client.assert_no_requests();
        assert!(
            capture.take_all().is_empty(),
            "should not diagnose disabled or empty delivery"
        );
    }

    #[test]
    fn missing_token_excludes_queued_records_and_does_not_attempt_to_send() {
        let clock = TestClock::new();
        let client = ScriptedHttpClient::forbidding();
        let mut settings = enabled_config();
        settings.auction_token_secret = None;
        let capture = LogCapture::start();

        clock.drive(send_auctions(
            &client.http_client(),
            &settings,
            &PendingTelemetry {
                auctions: vec![one_row(), one_row()],
                over_limit_auctions: 1,
                over_limit_rows: 513,
            },
            &" [request=example]",
            &clock.monotonic_clock(),
        ));

        client.assert_no_requests();
        let warnings = capture.take_warnings();
        let [warning] = warnings.as_slice() else {
            panic!("should report missing token once, got {}", warnings.len());
        };
        assert!(
            warning.message.contains("excluded_rows=515 auctions_row_limit=0 auctions_body_limit=0 auctions_no_token=3 requests_attempted=0"),
            "should distinguish missing credentials from a transport failure: {}", warning.message,
        );
    }
}
