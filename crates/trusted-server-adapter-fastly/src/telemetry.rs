//! Request-local collection of canonical auction event records.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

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

/// Records and exclusions drain together, only after response commitment.
#[derive(Default)]
pub(crate) struct PendingTelemetry {
    pub(crate) auctions: Vec<QueuedAuction>,
    pub(crate) over_limit_auctions: usize,
    pub(crate) over_limit_rows: usize,
}

impl PendingTelemetry {
    pub(crate) fn is_empty(&self) -> bool {
        self.auctions.is_empty() && self.over_limit_auctions == 0
    }
}

/// Shared only within one request: the sink collects, post-delivery drains.
#[derive(Clone, Default)]
pub(crate) struct TelemetryQueue(Arc<Mutex<PendingTelemetry>>);

impl TelemetryQueue {
    fn pending(&self) -> MutexGuard<'_, PendingTelemetry> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes the queued auctions and leaves the request queue empty.
    pub(crate) fn take(&self) -> PendingTelemetry {
        std::mem::take(&mut *self.pending())
    }
}

/// Auction telemetry sink that collects records without choosing a destination.
pub(crate) struct QueueingTelemetrySink {
    queue: TelemetryQueue,
    tinybird_only: bool,
}

impl QueueingTelemetrySink {
    /// Creates a sink that appends to this request's shared queue.
    pub(crate) fn new(queue: TelemetryQueue) -> Self {
        Self {
            queue,
            tinybird_only: false,
        }
    }

    /// No platform writer needs records Tinybird must reject as a whole.
    pub(crate) fn tinybird_only(queue: TelemetryQueue) -> Self {
        Self {
            queue,
            tinybird_only: true,
        }
    }
}

#[async_trait::async_trait(?Send)]
impl AuctionTelemetrySink for QueueingTelemetrySink {
    async fn emit_auction_events(
        &self,
        _services: &RuntimeServices,
        batch: AuctionEventBatch,
    ) -> Result<(), Report<TrustedServerError>> {
        if self.tinybird_only
            && crate::tinybird::rejects_row_count(
                batch.row_count(),
                batch.is_synchronous_launch_failure(),
            )
        {
            let mut pending = self.queue.pending();
            pending.over_limit_auctions += 1;
            pending.over_limit_rows += batch.row_count();
        } else if let Some(auction) = QueuedAuction::from_batch(&batch)? {
            self.queue.pending().auctions.push(auction);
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

        let auctions = queue.take().auctions;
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
