//! Auction telemetry batches built by the production row builder, for sink tests.

use crate::auction::orchestrator::provider_launch_failed_response;
use crate::auction::telemetry::{
    AuctionEventBatch, AuctionObservationContext, AuctionSource, AuctionTerminalOutcome,
    build_auction_events,
};

/// Build the batch a synchronous `/auction` emits when every bidder in
/// `providers` fails to launch.
///
/// The rows come from [`build_auction_events`] with the orchestrator's own
/// launch-failure responses, so the batch carries the labels and the
/// [`AuctionEventBatch::is_synchronous_launch_failure`] mark production does.
/// Every row carries `user_agent`, which lets a test size the rows.
#[must_use]
pub fn launch_failure_batch(user_agent: &str, providers: &[&str]) -> AuctionEventBatch {
    let mut observation = AuctionObservationContext::for_test(AuctionSource::AuctionApi, "/", 1);
    observation.user_agent = Some(user_agent.to_owned());
    let responses = providers
        .iter()
        .map(|provider| provider_launch_failed_response(provider, 0))
        .collect::<Vec<_>>();
    build_auction_events(
        observation,
        AuctionTerminalOutcome::ExecutionFailed {
            request: None,
            provider_responses: &responses,
            reason: "execution_failed",
            elapsed_ms: 0,
        },
    )
}
