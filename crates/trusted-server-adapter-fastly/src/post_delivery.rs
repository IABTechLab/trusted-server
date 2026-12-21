//! Work the Fastly entry point runs after a response is delivered.
//!
//! [`run_post_delivery`] sends the request's queued auction telemetry, then
//! runs the navigation's after-response identity lookups, pull sync among
//! them. Platform writers go first, then Tinybird, then identity. All run only
//! after a committed application body (see [`crate::delivery`]).
//!
//! HTTP sends use a fresh `EdgeZero` client because the routed request's client
//! is gone. Post-delivery work runs under [`futures::executor::block_on`] inside
//! the serving callback, after `send_request_with_registries_and_hooks`
//! returned. That is the only safe place: dispatch itself runs under
//! `block_on`, and nesting there panics. `EdgeZero` releases callback-owned
//! batch drivers when the callback returns, so both finish before it does.
//! The client already has its response; each extends only the sandbox's
//! lifetime.

use std::fmt;
use std::sync::Arc;

use edgezero_adapter_fastly::events::event_registry;
use edgezero_adapter_fastly::outbound::FastlyOutboundClient;
use edgezero_core::events::{EventError, EventRegistry};
use edgezero_core::outbound::HttpClient;
use edgezero_core::time::MonotonicClock;
use trusted_server_core::ec::app::IdentityApp;
use trusted_server_core::settings::Settings;

use crate::app::{AfterResponseLookups, EcFinalizeState};
use crate::events::submit_auctions;
use crate::telemetry::TelemetryQueue;
use crate::tinybird::send_auctions;

/// Inputs a routed response's finalize step hands to post-delivery work.
pub(crate) struct FinalizeState {
    /// The identity app built once with the retained application state.
    pub(crate) identity: Arc<IdentityApp>,
    pub(crate) ec_state: EcFinalizeState,
    /// The navigation's after-response identity lookups, if any.
    pub(crate) after_response: Option<AfterResponseLookups>,
}

/// Sends the queued telemetry, then runs after-response lookups for `state`,
/// on a fresh client.
///
/// `log_context` ends each failure log, so it matches the delivered response.
pub(crate) fn run_post_delivery(
    state: Option<FinalizeState>,
    queue: &TelemetryQueue,
    settings: &Settings,
    log_context: &dyn fmt::Display,
) {
    let client = post_delivery_client();
    futures::executor::block_on(post_delivery_work(
        state,
        queue,
        settings,
        &client,
        || event_registry(&settings.events).map_err(|_| EventError::ResolutionFailed),
        log_context,
    ));
}

/// A fresh Fastly client for post-delivery work, with the proxy marker off.
///
/// Tinybird and the after-response providers, pull-sync partners included,
/// never receive `x-edgezero-proxy`.
fn post_delivery_client() -> HttpClient {
    HttpClient::with_client(FastlyOutboundClient::new()).with_proxy_marker(false)
}

/// The post-delivery work itself, on `client`: telemetry, then
/// after-response lookups.
pub(super) async fn post_delivery_work(
    state: Option<FinalizeState>,
    queue: &TelemetryQueue,
    settings: &Settings,
    client: &HttpClient,
    create_registry: impl FnOnce() -> Result<EventRegistry, EventError>,
    log_context: &dyn fmt::Display,
) {
    let pending = queue.take();
    submit_auctions(
        settings.auction_event_destinations(),
        &pending.auctions,
        create_registry,
        log_context,
    )
    .await;
    send_auctions(
        client,
        &settings.tinybird,
        &pending,
        log_context,
        &MonotonicClock::default(),
    )
    .await;
    drop(pending);
    if let Some(state) = state {
        let FinalizeState {
            identity,
            mut ec_state,
            after_response,
        } = state;
        run_after_response_lookups(&mut ec_state, after_response, &identity, client).await;
    }
}

/// Runs after-response identity lookups and applies their follow-up write.
///
/// Runs once the response has been delivered, so provider latency never
/// delays the page. Skipped unless finalize confirmed the navigation (it
/// issues the follow-up permit) and the EC is still the one the lookups were
/// prepared for. Lookups go out on the post-delivery `client`.
pub(crate) async fn run_after_response_lookups(
    ec_state: &mut EcFinalizeState,
    lookups: Option<AfterResponseLookups>,
    identity: &IdentityApp,
    client: &HttpClient,
) {
    identity
        .run_after_response_lookups(&mut ec_state.ec_context, lookups, client)
        .await;
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use edgezero_adapter_fastly::delivery::DeliveryError;
    use edgezero_core::events::testing::RecordingEventWriter;
    use edgezero_core::http::{Method, StatusCode};
    use edgezero_core::outbound::{OutboundCachePolicy, ResponseDecoding, ResponseMode};
    use serde_json::json;
    use trusted_server_core::auction::telemetry::{
        AuctionEventBatch, AuctionObservationContext, AuctionSource, AuctionTelemetrySink as _,
        AuctionTerminalOutcome, build_auction_events,
    };
    use trusted_server_core::ec::EcContext;
    use trusted_server_core::ec::coordinator::transport::MAX_PROVIDER_RESPONSE_BYTES;
    use trusted_server_core::ec::current_timestamp;
    use trusted_server_core::ec::eid_types::UnixSeconds;
    use trusted_server_core::ec::finalize::{FinalizeRequest, ec_finalize_response};
    use trusted_server_core::ec::kv_types::KvEntry;
    use trusted_server_core::ec::page_load::NavigationPermit;
    use trusted_server_core::geo::GeoInfo;
    use trusted_server_core::redacted::Redacted;
    use trusted_server_core::settings::EcPartner;
    use trusted_server_core::test_support::logging::LogCapture;
    use trusted_server_core::test_support::scripted_client::{
        ExpectedTransport, RecordedRequest, ScriptedHttpClient, ScriptedReply, TestClock,
    };

    use super::*;
    use crate::delivery::tests::{
        committed, committed_fallback, committed_then_failed, counters, not_committed,
        routed_delivery, unknown_commit,
    };
    use crate::delivery::{DeliveryAction, delivery_action, handle_delivery};
    use crate::events::tests::select_destinations;
    use crate::require_identity_graph;
    use crate::telemetry::QueueingTelemetrySink;
    use crate::tinybird::tests::{
        EVENTS_URI, assert_events_request, enabled_config, test_row, test_services,
    };

    fn settings_with_tinybird() -> Settings {
        Settings {
            tinybird: enabled_config(),
            ..Settings::default()
        }
    }

    /// A queue holding the NDJSON the queueing sink wrote for one auction, and that body.
    ///
    /// The sink emits through services built on `client`, so a test can show
    /// that queueing sent nothing.
    fn queue_with_one_auction(client: &ScriptedHttpClient) -> (TelemetryQueue, String) {
        let queue = TelemetryQueue::default();
        let sink = QueueingTelemetrySink::new(queue.clone());
        let batch = AuctionEventBatch::new(vec![test_row()]);
        let body = batch
            .to_ndjson(enabled_config().max_body_bytes)
            .expect("should serialize the auction's telemetry");
        // Queue telemetry without Tokio before driving the synchronous delivery callback.
        futures::executor::block_on(sink.emit_auction_events(&test_services(client), batch))
            .expect("should queue the auction's telemetry");
        (queue, body)
    }

    #[test]
    fn telemetry_rows_queue_during_request_and_send_after_delivery() {
        let clock = TestClock::new();
        let client = ScriptedHttpClient::new(&clock);
        client.respond_to(
            Method::POST,
            EVENTS_URI,
            ScriptedReply::status(StatusCode::ACCEPTED),
        );
        let settings = settings_with_tinybird();
        let (queue, body) = queue_with_one_auction(&client);

        client.assert_no_requests();
        handle_delivery(routed_delivery(committed), &counters(), |_state| {
            clock.drive(post_delivery_work(
                None,
                &queue,
                &settings,
                &client.http_client(),
                || panic!("should not build an unneeded platform registry"),
                &"",
            ));
        });

        let requests = client.requests();
        let [request] = requests.as_slice() else {
            panic!("should send the queued auction once after delivery, got {requests:?}");
        };
        assert_events_request(request, &body);
    }

    #[test]
    fn post_delivery_client_turns_the_proxy_marker_off() {
        assert!(
            !post_delivery_client().proxy_marker_enabled(),
            "should send telemetry and after-response lookups without the proxy marker"
        );
    }

    #[test]
    fn no_post_delivery_when_not_committed_or_fallback_body() {
        let client = ScriptedHttpClient::forbidding();
        let clock = TestClock::new();
        let mut settings = settings_with_tinybird();
        select_destinations(&mut settings, &["warehouse"]);
        let (queue, _body) = queue_with_one_auction(&client);
        let run = |_state| {
            clock.drive(post_delivery_work(
                None,
                &queue,
                &settings,
                &client.http_client(),
                || panic!("should not build an unneeded platform registry"),
                &"",
            ));
        };

        handle_delivery(routed_delivery(committed_fallback), &counters(), run);
        handle_delivery(routed_delivery(unknown_commit), &counters(), run);
        assert_eq!(
            delivery_action(routed_delivery(not_committed), &counters()),
            DeliveryAction::SendNativeError,
            "an uncommitted delivery gets a native 500 and no post-delivery work"
        );

        client.assert_no_requests();
        assert_eq!(
            queue.take().auctions.len(),
            1,
            "should leave the telemetry unsent"
        );
    }

    #[test]
    fn post_delivery_without_finalize_state_still_sends_telemetry() {
        let clock = TestClock::new();
        let client = ScriptedHttpClient::new(&clock);
        client.respond_to(
            Method::POST,
            EVENTS_URI,
            ScriptedReply::status(StatusCode::ACCEPTED),
        );
        let (queue, body) = queue_with_one_auction(&client);

        clock.drive(post_delivery_work(
            None,
            &queue,
            &settings_with_tinybird(),
            &client.http_client(),
            || panic!("should not build an unneeded platform registry"),
            &"",
        ));

        let requests = client.requests();
        let [request] = requests.as_slice() else {
            panic!("should send the queued auction once, got {requests:?}");
        };
        assert_events_request(request, &body);
        assert!(queue.take().is_empty(), "should drain the queue");
    }

    #[test]
    fn post_delivery_with_nothing_queued_makes_no_request() {
        let client = ScriptedHttpClient::forbidding();
        let clock = TestClock::new();
        let mut settings = settings_with_tinybird();
        select_destinations(&mut settings, &["warehouse"]);

        clock.drive(post_delivery_work(
            None,
            &TelemetryQueue::default(),
            &settings,
            &client.http_client(),
            || panic!("should not build an unneeded platform registry"),
            &"",
        ));

        client.assert_no_requests();
    }

    #[test]
    fn platform_only_does_not_send_or_diagnose_missing_tinybird_token() {
        let clock = TestClock::new();
        let client = ScriptedHttpClient::forbidding();
        let (queue, body) = queue_with_one_auction(&client);
        let mut settings = Settings::default();
        select_destinations(&mut settings, &["warehouse"]);
        let writer = RecordingEventWriter::default();
        let sink = writer.clone();
        let capture = LogCapture::start();

        clock.drive(post_delivery_work(
            None,
            &queue,
            &settings,
            &client.http_client(),
            || Ok(EventRegistry::new(move |_name| Ok(Box::new(sink.clone())))),
            &"",
        ));
        clock.drive(post_delivery_work(
            None,
            &queue,
            &settings,
            &client.http_client(),
            || panic!("should not resolve a writer after the only drain"),
            &"",
        ));

        assert!(queue.take().is_empty(), "should drain exactly once");
        client.assert_no_requests();
        assert_eq!(
            writer.records(),
            [body
                .strip_suffix('\n')
                .expect("should remove NDJSON framing")],
            "should submit the compact record unchanged"
        );
        assert!(
            capture.take_all().is_empty(),
            "should not diagnose disabled Tinybird"
        );
    }

    #[test]
    fn tinybird_only_row_rejections_are_reported_once_at_drain_with_other_auctions() {
        let clock = TestClock::new();
        let client = ScriptedHttpClient::new(&clock);
        client.respond_to(
            Method::POST,
            EVENTS_URI,
            ScriptedReply::status(StatusCode::ACCEPTED),
        );
        let settings = settings_with_tinybird();
        let queue = TelemetryQueue::default();
        let sink = QueueingTelemetrySink::tinybird_only(queue.clone());
        let capture = LogCapture::start();
        let services = test_services(&client);
        for count in [513, 1, 514] {
            let batch = AuctionEventBatch::new(vec![test_row(); count]);
            futures::executor::block_on(sink.emit_auction_events(&services, batch))
                .expect("should account for each batch without a collection error");
        }
        assert!(
            capture.take_warnings().is_empty(),
            "should wait until delivery"
        );
        for _ in 0..2 {
            clock.drive(post_delivery_work(
                None,
                &queue,
                &settings,
                &client.http_client(),
                || panic!("should not resolve writers for Tinybird alone"),
                &"",
            ));
        }
        let requests = client.requests();
        let [request] = requests.as_slice() else {
            panic!("should only send the fitting auction once");
        };
        assert_events_request(
            request,
            &test_row()
                .to_ndjson_line()
                .expect("should encode the summary"),
        );
        let warnings = capture.take_warnings();
        let [warning] = warnings.as_slice() else {
            panic!("should aggregate both exclusions and drain once");
        };
        assert!(
            warning
                .message
                .contains("excluded_rows=1027 auctions_row_limit=2")
                && warning
                    .message
                    .contains("requests_attempted=1 requests_accepted=1"),
            "should count exclusions and sends separately: {}",
            warning.message
        );
    }

    #[test]
    fn tinybird_packing_rejection_does_not_remove_platform_records() {
        let clock = TestClock::new();
        let client = ScriptedHttpClient::forbidding();
        let mut settings = settings_with_tinybird();
        select_destinations(&mut settings, &["warehouse"]);
        let row = test_row();
        let expected = row
            .to_ndjson_line()
            .expect("should serialize the original record");
        let queue = TelemetryQueue::default();
        let sink = QueueingTelemetrySink::new(queue.clone());
        let batch = AuctionEventBatch::new(vec![row; 513]);
        futures::executor::block_on(sink.emit_auction_events(&test_services(&client), batch))
            .expect("should queue the complete auction");
        let writer = RecordingEventWriter::default();
        let recorded = writer.clone();
        let capture = LogCapture::start();

        clock.drive(post_delivery_work(
            None,
            &queue,
            &settings,
            &client.http_client(),
            || {
                Ok(EventRegistry::new(move |_name| {
                    Ok(Box::new(recorded.clone()))
                }))
            },
            &"",
        ));

        client.assert_no_requests();
        assert_eq!(
            writer.records(),
            vec![
                expected
                    .strip_suffix('\n')
                    .expect("should remove NDJSON framing");
                513
            ],
            "should keep every row for platform delivery"
        );
        let warnings = capture.take_warnings();
        let [warning] = warnings.as_slice() else {
            panic!(
                "should report one Tinybird rejection, got {}",
                warnings.len()
            );
        };
        assert!(
            warning
                .message
                .contains("excluded_rows=513 auctions_row_limit=1")
                && warning.message.contains("requests_attempted=0"),
            "should report packaging rejection without inventing an attempt: {}",
            warning.message
        );
    }

    // -----------------------------------------------------------------------
    // Pull sync after delivery, against the local identity store
    // -----------------------------------------------------------------------

    /// EC ID `fastly.toml` seeds, consented, in logical `trusted_server_kv`.
    fn seeded_ec_id() -> String {
        format!("{}.test01", "a".repeat(64))
    }

    /// Pull-sync URL the example partner receives for `ec_id`.
    fn partner_pull_url(ec_id: &str) -> String {
        format!("https://sync.example.com/pull?ec_id={ec_id}")
    }

    /// Settings with Tinybird, the local identity store, and one pull-sync partner.
    fn pull_sync_settings() -> Settings {
        let mut settings = settings_with_tinybird();
        settings.ec.ec_store = Some("trusted_server_kv".to_owned());
        settings.ec.partners = vec![EcPartner {
            name: "Example partner".to_owned(),
            source_domain: "partner.example.com".to_owned(),
            openrtb_atype: EcPartner::default_openrtb_atype(),
            bidstream_enabled: true,
            api_token: Some(Redacted::new(
                "example-partner-api-token-32-bytes-ok".to_owned(),
            )),
            batch_rate_limit: EcPartner::default_batch_rate_limit(),
            pull_sync_enabled: true,
            pull_sync_url: Some("https://sync.example.com/pull".to_owned()),
            pull_sync_allowed_domains: vec!["sync.example.com".to_owned()],
            pull_sync_ttl_sec: 3600,
            pull_sync_rate_limit: 100,
            ts_pull_token: Some(Redacted::new("example-pull-token".to_owned())),
            mirror_enabled: false,
            uid_lifetime_days: None,
            tcf_vendor_id: None,
        }];
        settings
    }

    /// Finalize state for a returning browser whose EC row, `ec_id`, the local
    /// store holds.
    fn returning_reader_state(
        settings: &Settings,
        ec_id: &str,
        identity: Arc<IdentityApp>,
    ) -> FinalizeState {
        let request = edgezero_core::http::request_builder()
            .uri("https://test-publisher.example.com/article")
            .header("cookie", format!("ts-ec={ec_id}"))
            .body(edgezero_core::body::Body::empty())
            .expect("should build the reader request");
        let geo = GeoInfo {
            city: Some("Tokyo".to_owned()),
            country: "JP".to_owned(),
            continent: Some("Asia".to_owned()),
            coordinates: Some(trusted_server_core::platform::GeoCoordinates {
                latitude: 35.6762,
                longitude: 139.6503,
            }),
            metro_code: Some(0),
            region: None,
            asn: None,
        };
        let mut ec_context = EcContext::read_from_request_with_geo(
            settings,
            &request,
            &test_services(&ScriptedHttpClient::forbidding()),
            Some(&geo),
        )
        .expect("should read the reader's EC context");
        let kv = require_identity_graph(&identity).expect("should open the local identity store");
        // Read the real KV snapshot outside the manually driven post-delivery work.
        ec_context.set_kv_snapshot(futures::executor::block_on(kv.load_snapshot(ec_id)));
        FinalizeState {
            identity,
            ec_state: EcFinalizeState {
                ec_context,
                use_finalize_kv: false,
                eids_cookie: None,
                sharedid: trusted_server_core::ec::sharedid::SharedIdRequest::default(),
                after_response: None,
            },
            after_response: None,
        }
    }

    /// [`returning_reader_state`] after finalize confirmed the reader's
    /// navigation, with the after-response pull-sync lookups the entry point
    /// captured for it.
    fn returning_reader_after_response_state(
        settings: &Settings,
        ec_id: &str,
        identity: Arc<IdentityApp>,
    ) -> FinalizeState {
        let mut state = returning_reader_state(settings, ec_id, identity);
        let navigation = edgezero_core::http::request_builder()
            .uri("https://test-publisher.example.com/article")
            .header("sec-fetch-dest", "document")
            .header("sec-fetch-mode", "navigate")
            .body(edgezero_core::body::Body::empty())
            .expect("should build the navigation");
        state.ec_state.ec_context.set_navigation_permit(
            NavigationPermit::classify(&navigation).expect("should permit a navigation"),
        );
        let kv =
            require_identity_graph(&state.identity).expect("should open the local identity store");
        let mut response = edgezero_core::http::response_builder()
            .status(StatusCode::OK)
            .body(edgezero_core::body::Body::empty())
            .expect("should build the page response");
        // Run the same runtime-free executor bridge as the Fastly response callback.
        futures::executor::block_on(ec_finalize_response(
            settings,
            &mut state.ec_state.ec_context,
            Some(&kv),
            state.identity.partners(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &trusted_server_core::ec::sharedid::SharedIdRequest::default(),
                now: Some(UnixSeconds::new(current_timestamp())),
            },
            &mut response,
        ));
        state.after_response = Some(AfterResponseLookups {
            coordinator: Arc::clone(
                state
                    .identity
                    .after_response_identity()
                    .expect("should run pull sync after the response"),
            ),
            ec_id: ec_id.to_owned(),
            client_ip: None,
            user_agent: None,
            referer: None,
            accept_language: None,
            cookie_header: String::new(),
        });
        state
    }

    #[test]
    fn pull_sync_runs_after_both_telemetry_paths_even_when_the_stream_and_writers_fail() {
        let clock = TestClock::new();
        let failed_writer = RecordingEventWriter::default();
        failed_writer.fail_next(EventError::ShortWrite {
            expected: 40,
            written: 12,
        });
        let good_writer = RecordingEventWriter::default();
        let observed_writer = good_writer.clone();
        let client = ScriptedHttpClient::new(&clock).with_request_observer(move |request| {
            assert_eq!(
                observed_writer.records().len(),
                1,
                "should submit to the platform before HTTP"
            );
            if request.method == Method::POST {
                let platform = observed_writer.records();
                let mut reframed = platform[0].clone();
                reframed.push('\n');
                assert_events_request(request, &reframed);
            }
        });
        client
            .respond_to(
                Method::POST,
                EVENTS_URI,
                ScriptedReply::status(StatusCode::SERVICE_UNAVAILABLE),
            )
            .respond_to(
                Method::GET,
                &partner_pull_url(&seeded_ec_id()),
                ScriptedReply::status(StatusCode::OK)
                    .body(json!({"uid": "example-partner-uid"}).to_string()),
            );
        let mut settings = pull_sync_settings();
        select_destinations(&mut settings, &["broken", "warehouse"]);
        let identity = crate::app::build_identity_app(Arc::new(settings.clone()))
            .expect("should build identity app");
        let private_id = seeded_ec_id();
        let state = returning_reader_after_response_state(&settings, &private_id, identity);
        let ec_context = &state.ec_state.ec_context;
        assert_eq!(
            ec_context.existing_cookie_ec_id(),
            Some(private_id.as_str()),
            "should build telemetry from a request with a known EC"
        );
        let observation = AuctionObservationContext::from_parts(
            AuctionSource::InitialNavigation,
            "test-publisher.example.com",
            "/article",
            0,
            Some("ExampleBrowser"),
            ec_context,
        );
        let batch = build_auction_events(
            observation,
            AuctionTerminalOutcome::Skipped {
                reason: "consent_denied",
                elapsed_ms: 0,
            },
        );
        let queue = TelemetryQueue::default();
        let sink = QueueingTelemetrySink::new(queue.clone());
        futures::executor::block_on(sink.emit_auction_events(&test_services(&client), batch))
            .expect("should queue telemetry from the seeded reader's observation");

        // The origin aborted after the page head was committed.
        let capture = LogCapture::start();
        let platform_copy = good_writer.clone();
        handle_delivery(
            routed_delivery(|envelope| committed_then_failed(envelope, DeliveryError::Source)),
            &counters(),
            |_routed| {
                clock.drive(post_delivery_work(
                    Some(state),
                    &queue,
                    &settings,
                    &client.http_client(),
                    || {
                        Ok(EventRegistry::new(move |name| match name {
                            "broken" => Ok(Box::new(failed_writer.clone())),
                            "warehouse" => Ok(Box::new(platform_copy.clone())),
                            _ => panic!("should resolve only the selected destinations"),
                        }))
                    },
                    &" [request=example]",
                ));
            },
        );

        let records = good_writer.records();
        assert_eq!(records.len(), 1, "should emit only the skipped summary");
        let summary: serde_json::Value =
            serde_json::from_str(&records[0]).expect("should submit a JSON summary");
        assert_eq!(summary["terminal_reason"], "consent_denied");
        assert_eq!(summary["user_agent"], "ExampleBrowser");
        assert!(
            !records[0].contains(&private_id),
            "should omit the reader's EC from the platform record"
        );
        let warnings = capture.take_warnings();
        assert!(
            warnings
                .iter()
                .any(|warning| warning.message.contains("ShortWrite: 1")),
            "should report the failed writer"
        );
        assert!(
            warnings
                .iter()
                .any(|warning| warning.message.contains("requests_http_rejected=1")),
            "should report the Tinybird failure"
        );
        assert!(
            warnings
                .iter()
                .all(|warning| !warning.message.contains(&private_id)),
            "should omit the reader's EC from diagnostics"
        );
        assert!(
            queue.take().is_empty(),
            "should drain the request queue once"
        );

        let requests = client.requests();
        assert!(
            requests
                .iter()
                .filter(|request| request.method == Method::POST)
                .all(
                    |request| !String::from_utf8_lossy(request.body.as_ref()).contains(&private_id)
                ),
            "should omit the reader's EC from Tinybird records",
        );
        let requested: Vec<(Method, String)> = requests
            .iter()
            .map(|request| (request.method.clone(), request.uri.to_string()))
            .collect();
        assert_eq!(
            requested,
            vec![
                (Method::POST, EVENTS_URI.to_owned()),
                (Method::GET, partner_pull_url(&seeded_ec_id())),
            ],
            "should send the telemetry first, then reach the pull-sync partner"
        );
    }

    /// EC ID only [`pull_once`] writes, so its pulls never touch the row
    /// `fastly.toml` seeds for the other pull-sync tests.
    fn certificate_check_ec_id() -> String {
        format!("{}.cert01", "c".repeat(64))
    }

    /// Runs after-response pull sync for a returning reader of a fresh live row
    /// and returns the request it sent and the row it left.
    ///
    /// The row is removed again, so each run starts with pull sync due.
    fn pull_once(settings: &Settings) -> (RecordedRequest, KvEntry) {
        let ec_id = certificate_check_ec_id();
        let identity = crate::app::build_identity_app(Arc::new(settings.clone()))
            .expect("should build identity app");
        let kv = require_identity_graph(&identity).expect("should open the local identity store");
        let mut live = KvEntry::tombstone(trusted_server_core::ec::current_timestamp());
        live.consent.ok = true;
        // Seed and read the SDK record without Tokio around the TestClock callback.
        futures::executor::block_on(kv.create(&ec_id, &live)).expect("should seed a live row");
        let clock = TestClock::new();
        let client = ScriptedHttpClient::new(&clock);
        client.respond_to(
            Method::GET,
            &partner_pull_url(&ec_id),
            ScriptedReply::status(StatusCode::OK).body(json!({"uid": "synced-uid"}).to_string()),
        );
        let state = returning_reader_after_response_state(settings, &ec_id, Arc::clone(&identity));
        assert!(
            Arc::ptr_eq(&state.identity, &identity),
            "should retain the seeded identity app through finalization and post-delivery"
        );

        clock.drive(post_delivery_work(
            Some(state),
            &TelemetryQueue::default(),
            settings,
            &client.http_client().with_proxy_marker(false),
            || panic!("should not build an unneeded platform registry"),
            &"",
        ));

        let requests = client.requests();
        let [request] = requests.as_slice() else {
            panic!("should send one pull request, got {requests:?}");
        };
        let (entry, _) = futures::executor::block_on(kv.get(&ec_id))
            .expect("should read the local identity store")
            .expect("should keep the row");
        futures::executor::block_on(kv.delete(&ec_id)).expect("should remove the test row");
        (request.clone(), entry)
    }

    #[test]
    fn after_response_pull_sync_ignores_relaxed_certificate_check() {
        let strict = pull_sync_settings();
        assert!(
            strict.proxy.certificate_check,
            "should default certificate_check to true"
        );
        // A live config that still sets `false` loads with a warning and keeps the
        // value, so post-delivery work and the app state built from it receive it.
        let mut relaxed = pull_sync_settings();
        relaxed.proxy.certificate_check = false;

        let (strict_request, strict_entry) = pull_once(&strict);
        let (relaxed_request, relaxed_entry) = pull_once(&relaxed);

        assert_eq!(
            relaxed_request.method, strict_request.method,
            "should pull with the same method"
        );
        assert_eq!(
            relaxed_request.uri, strict_request.uri,
            "should pull the same HTTPS URL"
        );
        // Compare without printing header values, which carry the bearer token.
        assert!(
            relaxed_request.headers == strict_request.headers,
            "should send the same headers"
        );
        assert_eq!(
            relaxed_request.body, strict_request.body,
            "should send the same body"
        );
        for request in [&strict_request, &relaxed_request] {
            request.assert_transport(ExpectedTransport {
                timeout: Duration::from_millis(strict.ec.identity_after_response_budget_ms),
                response_mode: ResponseMode::Buffered {
                    max_bytes: u64::try_from(MAX_PROVIDER_RESPONSE_BYTES)
                        .expect("should fit the lookup body cap in u64"),
                },
                response_decoding: ResponseDecoding::Decode,
                cache_policy: OutboundCachePolicy::Bypass,
            });
        }
        for entry in [&strict_entry, &relaxed_entry] {
            assert_eq!(
                entry
                    .ids
                    .get("partner.example.com")
                    .map(|id| id.uid.as_str()),
                Some("synced-uid"),
                "should persist the partner UID with either setting"
            );
        }
    }

    #[test]
    fn framing_fallback_delivery_makes_no_pull_sync_call() {
        let client = ScriptedHttpClient::forbidding();
        let clock = TestClock::new();
        let settings = pull_sync_settings();
        let identity = crate::app::build_identity_app(Arc::new(settings.clone()))
            .expect("should build identity app");
        let state = returning_reader_state(&settings, &seeded_ec_id(), identity);
        let mut state = Some(state);

        handle_delivery(
            routed_delivery(committed_fallback),
            &counters(),
            |_routed| {
                clock.drive(post_delivery_work(
                    state.take(),
                    &TelemetryQueue::default(),
                    &settings,
                    &client.http_client(),
                    || panic!("should not build an unneeded platform registry"),
                    &"",
                ));
            },
        );

        client.assert_no_requests();
        assert!(
            state.is_some(),
            "should never run post-delivery work for a delivered framing fallback"
        );
    }
}
