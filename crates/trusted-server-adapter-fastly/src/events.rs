//! Auction submissions through `EdgeZero`'s request-scoped event writers.

use std::collections::BTreeMap;
use std::fmt;

use edgezero_core::events::{EventError, EventRegistry, EventWriter};

use crate::telemetry::QueuedAuction;

/// Safe categories: no raw errors, records, provider text or physical targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum FailureReason {
    UnsupportedTarget,
    MissingBinding,
    ResolutionFailed,
    ScopeClosed,
    UnrepresentableRecord,
    PreflightTooLarge,
    SubmissionTooLarge,
    ShortWrite,
    EndpointUnavailable,
    SubmissionFailed,
    Unknown,
}

impl From<&EventError> for FailureReason {
    fn from(error: &EventError) -> Self {
        match error {
            EventError::UnsupportedTarget => Self::UnsupportedTarget,
            EventError::MissingBinding => Self::MissingBinding,
            EventError::ResolutionFailed => Self::ResolutionFailed,
            EventError::ScopeClosed => Self::ScopeClosed,
            EventError::UnrepresentableRecord => Self::UnrepresentableRecord,
            EventError::RecordTooLarge { limit: Some(_) } => Self::PreflightTooLarge,
            EventError::RecordTooLarge { limit: None } => Self::SubmissionTooLarge,
            EventError::ShortWrite { .. } => Self::ShortWrite,
            EventError::EndpointUnavailable => Self::EndpointUnavailable,
            EventError::SubmissionFailed => Self::SubmissionFailed,
            _ => Self::Unknown,
        }
    }
}

#[derive(Default)]
struct WriteOutcomes {
    attempted: usize,
    submitted: usize,
    failed: usize,
    rejected_before_submission: usize,
    skipped: usize,
    resolution: Option<FailureReason>,
    failures: BTreeMap<FailureReason, usize>,
}

impl WriteOutcomes {
    async fn write(&mut self, writer: &dyn EventWriter, record: &str) -> bool {
        match writer.write(record).await {
            Ok(()) => {
                self.attempted += 1;
                self.submitted += 1;
                true
            }
            Err(error) => {
                let reason = FailureReason::from(&error);
                self.failed += 1;
                *self.failures.entry(reason).or_default() += 1;
                match reason {
                    FailureReason::UnsupportedTarget
                    | FailureReason::MissingBinding
                    | FailureReason::ResolutionFailed
                    | FailureReason::ScopeClosed
                    | FailureReason::UnrepresentableRecord
                    | FailureReason::PreflightTooLarge => self.rejected_before_submission += 1,
                    FailureReason::SubmissionTooLarge
                    | FailureReason::ShortWrite
                    | FailureReason::EndpointUnavailable
                    | FailureReason::SubmissionFailed => self.attempted += 1,
                    FailureReason::Unknown => {}
                }
                false
            }
        }
    }

    fn log_failures(&self, destination: &str, log_context: &dyn fmt::Display) {
        if self.resolution.is_none() && self.failed == 0 {
            return;
        }
        log::warn!(
            "platform auction telemetry incomplete: destination={destination} attempted={} \
             submitted={} failed={} rejected_before_submission={} skipped={} resolution={:?} \
             failures={:?}{log_context}",
            self.attempted,
            self.submitted,
            self.failed,
            self.rejected_before_submission,
            self.skipped,
            self.resolution,
            self.failures,
        );
    }
}

/// Submits every auction to each selected destination in selection order.
///
/// Resolves one writer per destination for this callback. The summary must
/// be submitted before any details of the same auction are attempted. A
/// successful write only confirms submission, not downstream persistence.
pub(crate) async fn submit_auctions(
    destinations: &[String],
    auctions: &[QueuedAuction],
    create_registry: impl FnOnce() -> Result<EventRegistry, EventError>,
    log_context: &dyn fmt::Display,
) {
    if destinations.is_empty() || auctions.is_empty() {
        return;
    }
    let registry = create_registry();
    for destination in destinations {
        let mut outcomes = WriteOutcomes::default();
        let writer = registry
            .as_ref()
            .map_err(FailureReason::from)
            .and_then(|registry| {
                registry
                    .writer(destination)
                    .map_err(|error| FailureReason::from(&error))
            });
        match writer {
            Ok(writer) => {
                for auction in auctions {
                    if !outcomes.write(writer.as_ref(), &auction.summary).await {
                        outcomes.skipped += auction.details.len();
                        continue;
                    }
                    for detail in &auction.details {
                        outcomes.write(writer.as_ref(), detail).await;
                    }
                }
            }
            Err(reason) => {
                outcomes.resolution = Some(reason);
                outcomes.skipped = auctions.iter().map(QueuedAuction::row_count).sum();
            }
        }
        outcomes.log_failures(destination, log_context);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use edgezero_core::events::testing::RecordingEventWriter;
    use edgezero_core::events::{EventCapabilities, EventDestination, FastlyEventBinding};
    use serde_json::json;
    use trusted_server_core::settings::Settings;
    use trusted_server_core::test_support::logging::LogCapture;

    use super::*;

    pub(crate) fn select_destinations(settings: &mut Settings, names: &[&str]) {
        for name in names {
            settings.events.destinations.insert(
                (*name).to_owned(),
                EventDestination {
                    fastly: Some(FastlyEventBinding {
                        endpoint: format!("{name}-endpoint"),
                    }),
                },
            );
            settings
                .telemetry
                .auction
                .destinations
                .push((*name).to_owned());
        }
    }

    #[derive(Default)]
    struct Script {
        calls: Vec<String>,
        results: VecDeque<Result<(), EventError>>,
    }

    struct ScriptedWriter(Arc<Mutex<Script>>);

    #[async_trait::async_trait(?Send)]
    impl EventWriter for ScriptedWriter {
        fn capabilities(&self) -> EventCapabilities {
            EventCapabilities::new(None)
        }

        async fn write(&self, record: &str) -> Result<(), EventError> {
            let mut script = self.0.lock().expect("should lock writer script");
            script.calls.push(record.to_owned());
            script
                .results
                .pop_front()
                .expect("should not call writer more than scripted")
        }
    }

    fn synthetic_auction(id: &str, status: &str, detail_count: usize) -> QueuedAuction {
        QueuedAuction {
            summary: json!({"auction_id": id, "event_kind": "summary", "terminal_status": status}).to_string(),
            details: (0..detail_count).map(|index| json!({"auction_id": id, "event_kind": "provider_call", "provider": format!("provider-{index}")}).to_string()).collect(),
            synchronous_launch_failure: false,
        }
    }

    #[test]
    fn failures_are_isolated_across_auctions_and_writers_with_safe_attempt_counts() {
        let auctions = [
            synthetic_auction("first", "failed", 1),
            synthetic_auction("second", "failed", 1),
            synthetic_auction("third", "completed", 5),
            synthetic_auction("fourth", "skipped", 0),
        ];
        let script = Arc::new(Mutex::new(Script {
            calls: Vec::new(),
            results: VecDeque::from([
                Err(EventError::UnrepresentableRecord),
                Err(EventError::ShortWrite {
                    expected: 32,
                    written: 17,
                }),
                Ok(()),
                Err(EventError::RecordTooLarge { limit: Some(32) }),
                Err(EventError::RecordTooLarge { limit: None }),
                Err(EventError::SubmissionFailed),
                Err(EventError::ShortWrite {
                    expected: 32,
                    written: 31,
                }),
                Ok(()),
                Ok(()),
            ]),
        }));
        let resolved = Arc::new(Mutex::new(Vec::new()));
        let good = RecordingEventWriter::default();
        let record_resolutions = Arc::clone(&resolved);
        let bad_writer = Arc::clone(&script);
        let good_writer = good.clone();
        let registry = EventRegistry::new(move |name| {
            record_resolutions
                .lock()
                .expect("should lock recorded resolutions")
                .push(name.to_owned());
            match name {
                "broken" => Ok(Box::new(ScriptedWriter(Arc::clone(&bad_writer)))),
                "missing" => Err(EventError::ResolutionFailed),
                "archive" => Ok(Box::new(good_writer.clone())),
                _ => panic!("should only resolve selected destinations"),
            }
        });
        let capture = LogCapture::start();

        futures::executor::block_on(submit_auctions(
            &[
                "broken".to_owned(),
                "missing".to_owned(),
                "archive".to_owned(),
            ],
            &auctions,
            || Ok(registry),
            &" [request=example]",
        ));

        assert_eq!(
            *resolved.lock().expect("should read resolutions"),
            ["broken", "missing", "archive"],
            "should resolve each selected writer once and in order"
        );
        let script = script.lock().expect("should inspect scripted writer");
        let mut partial = vec![auctions[0].summary.as_str(), &auctions[1].summary];
        partial.extend(auctions[2].records());
        partial.push(&auctions[3].summary);
        assert_eq!(
            script.calls, partial,
            "should skip details only after summary failure and never retry"
        );
        assert!(script.results.is_empty(), "should consume the full script");
        let expected: Vec<_> = auctions.iter().flat_map(QueuedAuction::records).collect();
        assert_eq!(
            good.records(),
            expected,
            "should send the original records to the second writer"
        );
        let warnings = capture.take_warnings();
        let [broken, missing] = warnings.as_slice() else {
            panic!(
                "should aggregate exactly one diagnostic per failing writer, got {}",
                warnings.len()
            );
        };
        assert!(broken.message.contains("destination=broken attempted=7 submitted=3 failed=6 rejected_before_submission=2 skipped=2"), "should distinguish rejection, short-write and dependents: {}", broken.message);
        assert!(
            broken.message.contains("ShortWrite: 2")
                && broken.message.contains("SubmissionTooLarge: 1"),
            "should count safe failure categories: {}",
            broken.message
        );
        assert!(missing.message.contains("destination=missing attempted=0 submitted=0 failed=0 rejected_before_submission=0 skipped=11 resolution=Some(ResolutionFailed)"), "should skip all records when the writer cannot resolve: {}", missing.message);
        for warning in warnings {
            assert!(
                warning.message.ends_with(" [request=example]"),
                "should add the request context"
            );
            assert!(
                !warning.message.contains("\"auction_id\"")
                    && !warning.message.contains("provider-"),
                "should never log record contents"
            );
        }
    }
}
