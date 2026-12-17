//! Request timing and sampled access telemetry for the Fastly entry point.
//!
//! The entry point's `finalize` step is the freeze point: it stamps
//! headers-ready, appends `Server-Timing` to a conclusively private response,
//! and, for a request sampled into access telemetry, captures the response's
//! dimensions. `EdgeZero` then delivers the response. After a committed
//! application body, [`AccessCapture::into_row`] completes the timings from
//! the delivery report and renders the access row, which the entry point
//! queues for the post-delivery Tinybird send.

use std::time::Instant;

use edgezero_core::http::Response as HttpResponse;
use std::time::{SystemTime, UNIX_EPOCH};
use trusted_server_core::access_telemetry::{
    AccessTelemetrySnapshot, RouteClass, RouteMetadata, access_event_row,
};
use trusted_server_core::constants::{
    ENV_FASTLY_IS_STAGING, ENV_FASTLY_POP, ENV_FASTLY_SERVICE_ID,
};
use trusted_server_core::geo::GeoInfo;
use trusted_server_core::publisher::TemplateCacheResponseState;
use trusted_server_core::request_timing::{Phase, RequestTimings, append_server_timing_if_private};
use trusted_server_core::settings::Settings;

use crate::delivery::CommittedDelivery;
use crate::tinybird::sampled_in;

/// The per-request inputs of the freeze point.
pub(crate) struct ResponseTiming<'a> {
    /// The request's phase-timing collector.
    pub(crate) timings: &'a RequestTimings,
    /// The request's HTTP method, captured before dispatch consumed it.
    pub(crate) method: &'a str,
    /// The settings the application was assembled with.
    pub(crate) settings: &'a Settings,
    /// The request's one geo lookup.
    pub(crate) geo: Option<&'a GeoInfo>,
}

impl ResponseTiming<'_> {
    /// Freezes the request's timing on `response`, before its headers commit.
    ///
    /// Always stamps headers-ready. Appends `Server-Timing` when enabled and the
    /// response is conclusively private. Samples once with `roll` and, when
    /// access telemetry is enabled and the request is sampled in, captures the
    /// response's access dimensions. A disabled or sampled-out request builds
    /// nothing and reads no environment value.
    pub(crate) fn freeze(
        &self,
        response: &mut HttpResponse,
        roll: impl FnOnce() -> f64,
    ) -> Option<AccessCapture> {
        append_server_timing_if_private(
            response,
            self.timings,
            self.settings.observability.server_timing_enabled,
        );
        let tinybird = &self.settings.tinybird;
        if !tinybird.enabled
            || !tinybird.access_enabled
            || !sampled_in(tinybird.access_sample_rate, roll())
        {
            return None;
        }
        Some(self.capture(response))
    }

    fn capture(&self, response: &HttpResponse) -> AccessCapture {
        let route = response.extensions().get::<RouteMetadata>();
        let streamed = response.body().is_stream();
        AccessCapture {
            snapshot: AccessTelemetrySnapshot {
                method: self.method.to_owned(),
                status: response.status().as_u16(),
                route_class: route.map_or(RouteClass::Other, |route| route.route_class),
                route_template: route
                    .map_or_else(|| UNKNOWN.to_owned(), |route| route.route_template.clone()),
                publisher_domain: self.settings.publisher.domain.clone(),
                env: env_dimension(),
                service_id: trusted_server_core::runtime_env!(ENV_FASTLY_SERVICE_ID)
                    .unwrap_or_else(|_| UNKNOWN.to_owned()),
                pop: trusted_server_core::runtime_env!(ENV_FASTLY_POP)
                    .unwrap_or_else(|_| UNKNOWN.to_owned()),
                country: self
                    .geo
                    .map_or_else(|| UNKNOWN.to_owned(), |geo| geo.country.clone()),
                template_cache_state: response
                    .extensions()
                    .get::<TemplateCacheResponseState>()
                    .map_or_else(|| UNKNOWN.to_owned(), |state| state.as_str().to_owned()),
                body_mode: if streamed { "streamed" } else { "buffered" },
                sample_rate: self.settings.tinybird.access_sample_rate,
            },
            route_attached: route.is_some(),
            streamed,
            frozen_at: Instant::now(),
        }
    }
}

const UNKNOWN: &str = "unknown";

/// One sampled request's access dimensions, captured at the freeze point.
#[derive(Debug)]
pub(crate) struct AccessCapture {
    snapshot: AccessTelemetrySnapshot,
    /// Whether the response carried Trusted Server route metadata. Without it,
    /// the row takes the `EdgeZero` route pattern from the delivery report.
    route_attached: bool,
    streamed: bool,
    frozen_at: Instant,
}

impl AccessCapture {
    /// Completes the timings from `committed` and renders the access row.
    ///
    /// Records the streamed body's delivery as the stream phase, the bytes
    /// handed to the transport and the request's elapsed time, then renders
    /// the row with `committed`'s delivery result.
    pub(crate) fn into_row(
        mut self,
        timings: &RequestTimings,
        committed: &CommittedDelivery,
    ) -> String {
        if self.streamed {
            timings.record(Phase::Stream, self.frozen_at.elapsed());
        }
        timings.set_resp_bytes(committed.bytes_written);
        timings.mark_request_elapsed();
        if !self.route_attached
            && let Some(route) = &committed.route
        {
            // A handler error or an `EdgeZero` 404 or 405 carries no Trusted
            // Server route metadata. The registered pattern is a bounded,
            // content-free template.
            route
                .pattern()
                .clone_into(&mut self.snapshot.route_template);
        }
        let epoch_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| {
                u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
            });
        access_event_row(
            &self.snapshot,
            &timings.snapshot(),
            committed.result,
            epoch_ms,
        )
    }
}

/// The `env` dimension, from the same input as the `x-ts-env` response header.
///
/// `unknown` covers contexts without the variable, such as native unit tests.
fn env_dimension() -> String {
    match trusted_server_core::runtime_env!(ENV_FASTLY_IS_STAGING) {
        Ok(value) if value == "1" => "staging".to_owned(),
        Ok(_) => "production".to_owned(),
        Err(_) => UNKNOWN.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use edgezero_core::body::Body as EdgeBody;
    use edgezero_core::http::{StatusCode, header, response_builder};
    use edgezero_core::router::RouteMetadata as EdgeRouteMetadata;
    use serde_json::Value;
    use trusted_server_core::access_telemetry::DeliveryResult;

    use super::*;

    fn access_settings(sample_rate: f64) -> Settings {
        let mut settings = Settings::from_toml(
            r#"
            [[handlers]]
            path = "^/_ts/admin"
            username = "admin"
            password = "admin-pass"

            [publisher]
            domain = "test-publisher.example"
            cookie_domain = ".test-publisher.example"
            origin_url = "https://origin.test-publisher.example"
            proxy_secret = "unit-test-proxy-secret"

            [ec]
            passphrase = "test-secret-key-32-bytes-minimum"

            [request_signing]
            enabled = false
            config_store_id = "test-config-store-id"
            secret_store_id = "test-secret-store-id"
            "#,
        )
        .expect("should parse test settings");
        settings.tinybird.enabled = true;
        settings.tinybird.access_enabled = true;
        settings.tinybird.access_sample_rate = sample_rate;
        settings.observability.server_timing_enabled = true;
        settings
    }

    fn private_response() -> HttpResponse {
        response_builder()
            .status(StatusCode::OK)
            .header(header::CACHE_CONTROL, "private, no-store")
            .body(EdgeBody::from("example body"))
            .expect("should build the example response")
    }

    fn committed(result: DeliveryResult, route: Option<EdgeRouteMetadata>) -> CommittedDelivery {
        CommittedDelivery {
            bytes_written: 12,
            result,
            route,
        }
    }

    fn row_json(row: &str) -> Value {
        serde_json::from_str(row).expect("should render one JSON access row")
    }

    #[test]
    fn freeze_appends_server_timing_and_samples_once() {
        let settings = access_settings(0.5);
        let timings = RequestTimings::new();
        let timing = ResponseTiming {
            timings: &timings,
            method: "GET",
            settings: &settings,
            geo: None,
        };
        let mut response = private_response();
        let mut rolls = 0;

        let capture = timing.freeze(&mut response, || {
            rolls += 1;
            0.75
        });

        assert!(capture.is_none(), "a roll above the rate should sample out");
        assert_eq!(rolls, 1, "should sample exactly once");
        assert!(
            response.headers().contains_key("server-timing"),
            "should append Server-Timing to a private response"
        );
    }

    #[test]
    fn freeze_skips_sampling_when_access_telemetry_is_disabled() {
        let mut settings = access_settings(1.0);
        settings.tinybird.access_enabled = false;
        let timings = RequestTimings::new();
        let timing = ResponseTiming {
            timings: &timings,
            method: "GET",
            settings: &settings,
            geo: None,
        };

        let capture = timing.freeze(&mut private_response(), || {
            panic!("a disabled deployment should never roll")
        });

        assert!(capture.is_none(), "should capture nothing when disabled");
    }

    #[test]
    fn row_carries_route_metadata_delivery_and_bytes() {
        let settings = access_settings(1.0);
        let timings = RequestTimings::new();
        let timing = ResponseTiming {
            timings: &timings,
            method: "GET",
            settings: &settings,
            geo: None,
        };
        let mut response = private_response();
        response.extensions_mut().insert(RouteMetadata {
            route_class: RouteClass::AuctionApi,
            route_template: "/auction".to_owned(),
        });

        let capture = timing
            .freeze(&mut response, || 0.0)
            .expect("a full sample rate should capture");
        let row = row_json(&capture.into_row(&timings, &committed(DeliveryResult::Partial, None)));

        assert_eq!(row["route_class"], "auction_api");
        assert_eq!(row["route_template"], "/auction");
        assert_eq!(row["delivery_result"], "partial");
        assert_eq!(row["resp_bytes"], 12);
        assert_eq!(row["body_mode"], "buffered");
        assert!(
            row["request_elapsed_ms"].is_number(),
            "should mark the request elapsed after delivery"
        );
        assert!(
            row["stream_ms"].is_null(),
            "a buffered body records no stream phase"
        );
    }

    #[test]
    fn row_without_route_metadata_takes_the_edgezero_route_pattern() {
        let settings = access_settings(1.0);
        let timings = RequestTimings::new();
        let timing = ResponseTiming {
            timings: &timings,
            method: "POST",
            settings: &settings,
            geo: None,
        };
        let route =
            EdgeRouteMetadata::new(edgezero_core::http::Method::POST, "/_ts/api/v1/identify");

        let capture = timing
            .freeze(&mut private_response(), || 0.0)
            .expect("a full sample rate should capture");
        let row = row_json(
            &capture.into_row(&timings, &committed(DeliveryResult::Complete, Some(route))),
        );

        assert_eq!(row["route_class"], "other");
        assert_eq!(
            row["route_template"], "/_ts/api/v1/identify",
            "should keep route identity for a response without route metadata"
        );
    }
}
