//! Per-provider outcomes of one navigation's lookups.

use std::collections::{BTreeMap, BTreeSet};

use crate::ec::eid_types::{EidValidationError, ProviderId, SourceDomain};
use crate::ec::kv_types::{FAILURE_RETRY_SECONDS, KvEid, NO_MATCH_RETRY_SECONDS};

/// Validation drops for one response, by reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DropCounts {
    /// Blank or oversized UIDs, or negative agent types.
    pub invalid_uid: u16,
    /// Invalid `ext`, `inserter`, `matcher` or `mm`.
    pub invalid_field: u16,
    /// Entries for sources the provider does not claim.
    pub unclaimed_source: u16,
    /// UIDs whose expiry is not after the request time.
    pub expired: u16,
    /// Entries or UIDs beyond the provider's shape limits.
    pub over_limit: u16,
    /// Duplicate UIDs within one source.
    pub duplicate: u16,
}

impl DropCounts {
    /// Counts one validation failure.
    pub fn record(&mut self, reason: EidValidationError) {
        let counter = match reason {
            EidValidationError::EmptyUid
            | EidValidationError::UidTooLong
            | EidValidationError::NegativeAgentType => &mut self.invalid_uid,
            EidValidationError::UnknownMatchMethod
            | EidValidationError::InvalidExt
            | EidValidationError::FieldTooLong => &mut self.invalid_field,
            EidValidationError::UnclaimedSource => &mut self.unclaimed_source,
            EidValidationError::Expired => &mut self.expired,
        };
        *counter = counter.saturating_add(1);
    }

    /// Total drops.
    #[must_use]
    pub fn total(&self) -> u16 {
        self.invalid_uid
            .saturating_add(self.invalid_field)
            .saturating_add(self.unclaimed_source)
            .saturating_add(self.expired)
            .saturating_add(self.over_limit)
            .saturating_add(self.duplicate)
    }
}

/// Why a provider was not called.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// The EC has no readable row yet, so it may never be issued.
    NoRow,
    /// Consent does not permit this provider.
    Consent,
    /// None of its sources is due.
    NotDue,
    /// A retry deadline after a miss or failure has not lapsed.
    RetryPending,
    /// Every due source needs a hashed email, and none was available: no
    /// `[ec.hashed_email]` endpoint is configured, the provider does not
    /// enable the capability, or the status call gave no usable value.
    Input,
    /// The built URL is not `https` or not allowlisted.
    Destination,
    /// The provider's hourly rate limit is reached.
    RateLimited,
    /// Pull sync already dispatched `pull_sync_concurrency` partners on this
    /// navigation.
    ConcurrencyCap,
    /// An opt-out remembered in the row has not lapsed; the provider's
    /// stored UIDs are removed.
    OptedOut,
    /// Every source of the provider is excluded where GDPR applies; the
    /// provider's stored UIDs are removed.
    Region,
    /// The row snapshot read failed, so consent state (such as a withdrawal
    /// tombstone) is unknown.
    SnapshotUnavailable,
    /// The provider makes no lookup for this request: its kind only reads
    /// cookies, or a per-request input it needs is missing.
    NoLookup,
}

/// One outcome per provider per navigation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LookupStatus {
    /// Valid entries were returned.
    Found {
        /// UIDs kept after validation.
        kept: u16,
        /// UIDs or entries dropped by validation.
        dropped: DropCounts,
    },
    /// The provider knows no ID for this visitor.
    NoMatch,
    /// No response before the shared deadline.
    Timeout,
    /// A non-success HTTP status.
    HttpError(http::StatusCode),
    /// The provider could not build its request.
    RequestFailed,
    /// The request could not be sent or the body exceeded the limit.
    TransportFailed,
    /// The body could not be parsed at all.
    InvalidResponse,
    /// The provider reported an opt-out in this navigation; its stored UIDs
    /// are removed and the opt-out is remembered.
    OptedOut,
    /// The provider was not called.
    Skipped(SkipReason),
}

impl LookupStatus {
    /// Default retry action for a lookup or generated result; skipped
    /// providers never establish or renew retry memory.
    pub(crate) fn retry_action(self) -> RetryAction {
        match self {
            Self::NoMatch => RetryAction::NoMatch,
            Self::Timeout
            | Self::HttpError(_)
            | Self::RequestFailed
            | Self::TransportFailed
            | Self::InvalidResponse => RetryAction::Failure,
            Self::Found { .. } | Self::OptedOut => RetryAction::Clear,
            Self::Skipped(_) => RetryAction::Preserve,
        }
    }

    /// Metric name for logs (spec §12.2).
    #[must_use]
    pub fn metric_name(&self) -> &'static str {
        match self {
            Self::Found { .. } => "found",
            Self::NoMatch => "no_match",
            Self::Timeout => "timeout",
            Self::HttpError(_) => "http_error",
            Self::RequestFailed => "request_error",
            Self::TransportFailed => "transport_error",
            Self::InvalidResponse => "invalid_response",
            Self::OptedOut => "opted_out",
            Self::Skipped(SkipReason::NoRow) => "skipped_no_row",
            Self::Skipped(SkipReason::Consent) => "skipped_consent",
            Self::Skipped(SkipReason::NotDue) => "skipped_not_due",
            Self::Skipped(SkipReason::RetryPending) => "skipped_retry_after",
            Self::Skipped(SkipReason::Input) => "skipped_input",
            Self::Skipped(SkipReason::RateLimited) => "skipped_rate_limited",
            Self::Skipped(SkipReason::Region) => "skipped_region",
            Self::Skipped(SkipReason::ConcurrencyCap) => "skipped_concurrency_cap",
            Self::Skipped(SkipReason::SnapshotUnavailable) => "skipped_snapshot_unavailable",
            Self::Skipped(SkipReason::Destination) => "destination_rejected",
            Self::Skipped(SkipReason::OptedOut) => "skipped_opted_out",
            Self::Skipped(SkipReason::NoLookup) => "skipped_no_lookup",
        }
    }
}

/// What a lookup does to the provider's remembered opt-out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OptOutMemory {
    /// Leaves it as it is.
    #[default]
    Unchanged,
    /// Remembers an opt-out the vendor's server reported, so the vendor is
    /// not called again for the memory period.
    Remember,
    /// Forgets it: the vendor's cookies hold an ID again, so the visitor
    /// opted back in.
    Forget,
}

/// How a result changes the provider's persisted retry deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryAction {
    /// Keep the existing deadline, as cookie-only results and skips do.
    Preserve,
    /// Remove the deadline after lookup success or a fresh opt-out.
    Clear,
    /// Record the one-hour delay for a lookup with no matching ID.
    NoMatch,
    /// Record the five-minute delay for a failed lookup.
    Failure,
}

impl RetryAction {
    /// Interval for a fresh miss or failure; other actions record no deadline.
    pub(crate) fn delay_seconds(self) -> Option<u64> {
        match self {
            Self::NoMatch => Some(NO_MATCH_RETRY_SECONDS),
            Self::Failure => Some(FAILURE_RETRY_SECONDS),
            Self::Preserve | Self::Clear => None,
        }
    }
}

/// One provider's outcome and validated entries.
#[derive(Debug, Clone)]
pub struct ProviderLookup {
    /// The provider.
    pub provider: ProviderId,
    /// What happened.
    pub status: LookupStatus,
    /// What this result does to the provider's retry deadline.
    ///
    /// Kept apart from `status`: a cookie ID can be kept while another
    /// source's lookup fails, and filtering those IDs later must not change
    /// the lookup's retry interval.
    pub retry: RetryAction,
    /// Validated entries per returned source; empty unless `Found`.
    pub entries: Vec<(SourceDomain, Vec<KvEid>)>,
    /// Sources whose stored records are removed, because the user opted
    /// out of the provider or GDPR excludes them; empty unless `OptedOut`,
    /// `Skipped(OptedOut)` or `Skipped(Region)`, or a source is excluded.
    pub cleared: Vec<SourceDomain>,
    /// What this lookup does to the provider's remembered opt-out.
    pub opt_out: OptOutMemory,
}

/// Validated results of one navigation's lookups.
#[derive(Debug, Clone, Default)]
pub struct LookupResults {
    /// EC ID the lookups were made for; `None` when nothing was looked up.
    ec_id: Option<String>,
    lookups: Vec<ProviderLookup>,
    /// The row's revocations when the lookups were dispatched.
    revocations: BTreeMap<ProviderId, u64>,
    /// The end times of the row's remembered opt-outs when the lookups were
    /// dispatched.
    opt_outs: BTreeMap<ProviderId, u64>,
    /// The row's revival marker when the lookups were dispatched; `None` for
    /// a row that `create_or_revive` never wrote.
    revival: Option<u64>,
    /// Hashes of the UIDs known for each looked-up provider at dispatch, kept
    /// with an opt-out its server reports.
    known_uids: BTreeMap<ProviderId, Vec<String>>,
    /// The looked-up providers that keep a stored UID outliving the one a
    /// result carries.
    keeps_fresher_stored_uids: BTreeSet<ProviderId>,
}

impl LookupResults {
    /// Wraps per-provider results, made for `ec_id`, in provider-config
    /// order.
    #[must_use]
    pub fn new(ec_id: &str, lookups: Vec<ProviderLookup>) -> Self {
        Self {
            ec_id: Some(ec_id.to_owned()),
            lookups,
            revocations: BTreeMap::new(),
            opt_outs: BTreeMap::new(),
            revival: None,
            known_uids: BTreeMap::new(),
            keeps_fresher_stored_uids: BTreeSet::new(),
        }
    }

    /// Records the looked-up providers that keep a stored UID outliving the
    /// one a result carries.
    ///
    /// The write planner checks the rule against the row it writes, which a
    /// newer request may have refreshed since dispatch.
    pub fn set_keeps_fresher_stored_uids(&mut self, providers: BTreeSet<ProviderId>) {
        self.keeps_fresher_stored_uids = providers;
    }

    /// Whether `provider` keeps a stored UID that outlives the one its result
    /// carries.
    #[must_use]
    pub fn keeps_fresher_stored_uids(&self, provider: &ProviderId) -> bool {
        self.keeps_fresher_stored_uids.contains(provider)
    }

    /// Records the hashes of the UIDs known for each looked-up provider at
    /// dispatch: its cookies' and the row's.
    ///
    /// This is a setter rather than a builder because static analysis treats
    /// the value a UID-named call returns as sensitive, and the write planner
    /// logs the provider IDs it reads from these results.
    pub fn set_known_uids(&mut self, known_uids: BTreeMap<ProviderId, Vec<String>>) {
        self.known_uids = known_uids;
    }

    /// Hashes of the UIDs known for `provider` when its lookup was
    /// dispatched; an opt-out its server reports is remembered with them.
    #[must_use]
    pub fn known_uids(&self, provider: &ProviderId) -> &[String] {
        self.known_uids.get(provider).map_or(&[], Vec::as_slice)
    }

    /// Records the row's revocations as the lookups' dispatch saw them.
    #[must_use]
    pub fn dispatched_with(mut self, revocations: BTreeMap<ProviderId, u64>) -> Self {
        self.revocations = revocations;
        self
    }

    /// Records the [`revival`](crate::ec::kv_types::KvConsent::revival)
    /// marker of the row the lookups' dispatch read.
    ///
    /// A withdrawal followed by a revive writes a new marker, so results
    /// dispatched under the earlier consent are discarded at the write.
    #[must_use]
    pub fn dispatched_for_revival(mut self, revival: Option<u64>) -> Self {
        self.revival = revival;
        self
    }

    /// Whether these results were dispatched against a row whose revival
    /// marker was `revival`.
    ///
    /// A row with another marker was withdrawn and revived since dispatch,
    /// and previous consent's results must not be restored to it.
    #[must_use]
    pub fn dispatched_against(&self, revival: Option<u64>) -> bool {
        self.revival == revival
    }

    /// The revocation of `provider` the row held when its lookup was
    /// dispatched.
    ///
    /// A row holding a different one has seen a newer opt-out since, so the
    /// lookup's result is stale.
    #[must_use]
    pub fn revocation_at_dispatch(&self, provider: &ProviderId) -> Option<u64> {
        self.revocations.get(provider).copied()
    }

    /// Records the end times of the row's remembered opt-outs as the
    /// lookups' dispatch saw them.
    #[must_use]
    pub fn dispatched_with_opt_outs(mut self, opt_outs: BTreeMap<ProviderId, u64>) -> Self {
        self.opt_outs = opt_outs;
        self
    }

    /// The end time of the opt-out of `provider` the row remembered when its
    /// lookup was dispatched.
    ///
    /// A row holding a live opt-out with a different end time has seen a
    /// newer opt-out since, so the lookup's result is stale.
    #[must_use]
    pub fn opt_out_at_dispatch(&self, provider: &ProviderId) -> Option<u64> {
        self.opt_outs.get(provider).copied()
    }

    /// Whether these results were looked up for `ec_id`.
    ///
    /// A navigation can switch EC IDs after dispatch (orphan recovery mints a
    /// new one), so results for another ID must not be attributed to it.
    #[must_use]
    pub fn is_for(&self, ec_id: &str) -> bool {
        self.ec_id.as_deref() == Some(ec_id)
    }

    /// Iterates results in provider-config order.
    pub fn iter(&self) -> impl Iterator<Item = &ProviderLookup> {
        self.lookups.iter()
    }

    /// Whether no provider produced a result.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lookups.is_empty()
    }
}
