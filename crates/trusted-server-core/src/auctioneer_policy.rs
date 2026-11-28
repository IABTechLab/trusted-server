//! Shared Auctioneer policy authoring for the existing app-config pipeline.
//!
//! The nondefault `auctioneer` feature enables structural validation and typed
//! round trips. Effective policy admission needs the engine's compiled defaults
//! and selected catalog, which remain unavailable. Staging a policy never
//! enables internal execution or resolves bidder credentials.

use std::sync::Arc;

use serde::Deserializer;
#[cfg(not(feature = "auctioneer"))]
use serde::{Serialize, de::Error as _};
#[cfg(feature = "auctioneer")]
use validator::Validate as _;
use validator::ValidationError;

/// Whether this binary can stage the shared Auctioneer policy.
///
/// This reports the effective core feature, including Cargo feature unification;
/// it does not indicate that the local engine is available.
pub const CONFIG_AVAILABLE: bool = cfg!(feature = "auctioneer");

/// Auctioneer's exact operator policy with its generated bidder settings.
///
/// This is the same type as `auctioneer_core::config::AuctioneerAppConfig`.
/// Validation checks shared structural constraints, not effective engine policy.
#[cfg(feature = "auctioneer")]
pub type AuctioneerConfig =
    auctioneer_config::policy::OperatorPolicy<auctioneer_bidder::BidderSettings>;

/// Uninhabited policy marker when shared configuration support is not compiled.
///
/// Configurations without `[auctioneer]` retain their existing wire shape;
/// authored sections fail with an actionable feature-unavailable error.
#[cfg(not(feature = "auctioneer"))]
#[derive(Debug, Serialize)]
pub enum AuctioneerConfig {}

pub(crate) fn deserialize_policy<'de, D>(
    deserializer: D,
) -> Result<Option<Arc<AuctioneerConfig>>, D::Error>
where
    D: Deserializer<'de>,
{
    #[cfg(feature = "auctioneer")]
    {
        <AuctioneerConfig as serde::Deserialize<'de>>::deserialize(deserializer)
            .map(|policy| Some(Arc::new(policy)))
    }
    #[cfg(not(feature = "auctioneer"))]
    {
        let _ = deserializer;
        Err(D::Error::custom(
            "AuctioneerUnavailable: [auctioneer] requires the auctioneer Cargo feature; internal execution remains unavailable",
        ))
    }
}

pub(crate) fn validate_policy(policy: &Arc<AuctioneerConfig>) -> Result<(), ValidationError> {
    #[cfg(feature = "auctioneer")]
    {
        policy
            .as_ref()
            .validate()
            .map_err(|_| ValidationError::new("auctioneer_policy_invalid"))
    }
    #[cfg(not(feature = "auctioneer"))]
    {
        match **policy {}
    }
}
