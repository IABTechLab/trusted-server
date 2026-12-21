//! Request-local collection of canonical auction event records.

use std::sync::{Arc, Mutex, PoisonError};

use error_stack::Report;
use trusted_server_core::auction::telemetry::{
    AuctionEventBatch, AuctionEventRow, AuctionTelemetrySink,
};
use trusted_server_core::error::TrustedServerError;
use trusted_server_core::platform::RuntimeServices;

/// One auction's compact JSON records in summary and detail order.
pub(crate) struct QueuedAuction {
    pub(crate) summary: String,
    pub(crate) details: Vec<String>,
    pub(crate) synchronous_launch_failure: bool,
}

impl QueuedAuction {
    /// Serializes the batch once, keeping the core launch-failure marker.
    ///
    /// # Errors
    ///
    /// Returns an error if an event row cannot be serialized.
    pub(crate) fn from_batch(
        batch: &AuctionEventBatch,
    ) -> Result<Option<Self>, Report<TrustedServerError>> {
        let Some((summary, details)) = batch.rows().split_first() else {
            return Ok(None);
        };
        Ok(Some(Self {
            summary: encode_record(summary)?,
            details: details
                .iter()
                .map(encode_record)
                .collect::<Result<_, _>>()?,
            synchronous_launch_failure: batch.is_synchronous_launch_failure(),
        }))
    }

    /// Counts the summary and all details.
    pub(crate) fn row_count(&self) -> usize {
        1 + self.details.len()
    }

    /// Borrows the summary followed by its details, without NDJSON delimiters.
    pub(crate) fn records(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.summary.as_str()).chain(self.details.iter().map(String::as_str))
    }
}

fn encode_record(row: &AuctionEventRow) -> Result<String, Report<TrustedServerError>> {
    let mut line = row.to_ndjson_line()?;
    // Remove only the delimiter supplied by the core serializer.
    if line.ends_with('\n') {
        line.pop();
    }
    Ok(line)
}

/// Shared only within one request: the sink collects, post-delivery drains.
#[derive(Clone, Default)]
pub(crate) struct TelemetryQueue(Arc<Mutex<Vec<QueuedAuction>>>);

impl TelemetryQueue {
    fn push(&self, auction: QueuedAuction) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(auction);
    }

    /// Takes the queued auctions and leaves the request queue empty.
    pub(crate) fn take(&self) -> Vec<QueuedAuction> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// Auction telemetry sink that collects records without choosing a destination.
pub(crate) struct QueueingTelemetrySink(TelemetryQueue);

impl QueueingTelemetrySink {
    /// Creates a sink that appends to this request's shared queue.
    pub(crate) fn new(queue: TelemetryQueue) -> Self {
        Self(queue)
    }
}

#[async_trait::async_trait(?Send)]
impl AuctionTelemetrySink for QueueingTelemetrySink {
    async fn emit_auction_events(
        &self,
        _services: &RuntimeServices,
        batch: AuctionEventBatch,
    ) -> Result<(), Report<TrustedServerError>> {
        if let Some(auction) = QueuedAuction::from_batch(&batch)? {
            self.0.push(auction);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use trusted_server_core::test_support::scripted_client::ScriptedHttpClient;
    use trusted_server_core::test_support::telemetry::launch_failure_batch;

    use super::*;
    use crate::tinybird::tests::{test_row, test_services};

    #[tokio::test]
    async fn queue_preserves_wire_bytes_order_and_launch_marker_without_tinybird_limits() {
        let client = ScriptedHttpClient::forbidding();
        let services = test_services(&client);
        let queue = TelemetryQueue::default();
        let sink = QueueingTelemetrySink::new(queue.clone());
        let mut summary = test_row();
        summary.user_agent = Some("  FictionalBrowser\nExampleRenderer  ".to_owned());
        let marked = launch_failure_batch("ExampleBrowser", &["first", "second"]);
        let large = AuctionEventBatch::new(vec![summary; 513]);
        let expected = [&marked, &large].map(|batch| {
            batch
                .to_ndjson(usize::MAX)
                .expect("should serialize the auction with the existing NDJSON encoder")
        });

        for batch in [AuctionEventBatch::default(), marked, large] {
            sink.emit_auction_events(&services, batch)
                .await
                .expect("should accept each batch without a Tinybird limit");
        }
        client.assert_no_requests();

        let auctions = queue.take();
        let [marked, ordinary] = auctions.as_slice() else {
            panic!("should keep the two nonempty auctions in order");
        };
        assert!(
            marked.synchronous_launch_failure,
            "should keep core's marker"
        );
        assert!(
            !ordinary.synchronous_launch_failure,
            "should not infer a marker"
        );
        assert_eq!(ordinary.row_count(), 513, "should keep every row");
        for (auction, expected) in auctions.iter().zip(expected) {
            assert!(
                auction.records().all(|record| !record.contains('\n')),
                "should remove only NDJSON framing"
            );
            let reframed: String = auction
                .records()
                .flat_map(|record| [record, "\n"])
                .collect();
            assert_eq!(
                reframed, expected,
                "should preserve the existing wire bytes"
            );
        }
        assert!(
            queue.take().is_empty(),
            "should leave the request queue empty"
        );
    }
}
