//! KV identity graph operations.
//!
//! This module provides [`KvIdentityGraph`] which implements the
//! read-modify-write operations for the EC identity graph on top of the
//! platform-neutral [`EcKvStore`] primitives. Every adapter backs them with
//! [`super::record_backend::RecordEcKvStore`] over the `EdgeZero` record
//! binding it opens.
//!
//! All methods return `Result` — callers decide whether to swallow errors
//! (organic request paths) or propagate them (sync endpoints). See the
//! per-operation error handling policy in the spec §7.5.

use std::borrow::Cow;
use std::fmt;
use std::num::{NonZeroU8, NonZeroU16};
use std::sync::Arc;
use std::time::Duration;

use error_stack::{Report, ResultExt};

use crate::consent_config::ConsentConfig;
use crate::error::TrustedServerError;

use super::coordinator::results::LookupResults;
use super::eid_types::UnixSeconds;
use super::generation::ec_hash;
use super::kv_backend::{
    EcKvLookup, EcKvReplacement, EcKvStore, EcKvUpdateError, EcKvUpdateOutcome, EcKvWrite,
    EcKvWriteMode, EcKvWriteOutcome,
};
use super::kv_types::{KvEntry, KvMetadata, KvNetwork, MAX_ENTRY_BYTES, ReadSkips};
use super::page_load::{
    AfterResponseCommit, AfterResponseRejection, AfterResponseWrite, KvWriteError, PageLoadWrite,
    RowChange,
};
use super::registry::PartnerRegistry;
use super::write_plan::{WritePlanInput, plan_write, set_aside_retry_after};
use super::{EcKvSnapshot, checked_current_timestamp, current_timestamp, log_id};

/// Maximum number of CAS retry attempts before giving up.
const MAX_CAS_RETRIES: u32 = 5;

/// Maximum Add attempts, each with a fresh ID, when creating the row of a new
/// EC ID collides with an existing row.
pub const MAX_CREATE_ATTEMPTS: u32 = 5;

/// Write attempts a navigation's follow-up update makes: the first, then one
/// re-read and re-plan after a conflict.
pub(super) const MAX_AFTER_RESPONSE_ATTEMPTS: NonZeroU8 =
    NonZeroU8::new(2).expect("should be a nonzero attempt count");

/// Maximum number of keys to request when counting hash-prefix matches
/// for cluster size evaluation. Anything above this is clearly a large
/// shared network; the exact count doesn't matter.
const CLUSTER_LIST_LIMIT: u32 = 100;

/// TTL for live entries (1 year), matching the EC cookie `Max-Age`.
const ENTRY_TTL: Duration = Duration::from_secs(365 * 24 * 60 * 60);

/// TTL for withdrawal tombstones (24 hours).
const TOMBSTONE_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Namespace for completion markers written after a withdrawal tombstone.
pub(crate) const WITHDRAWAL_MARKER_PREFIX: &str = "__ts_ec_withdrawal_complete__:";

/// Maximum completion markers inspected for one EC ID.
const WITHDRAWAL_MARKER_LIST_LIMIT: u32 = 100;

/// Outcome of an [`KvIdentityGraph::upsert_partner_id_if_exists`] call.
///
/// Like [`KvIdentityGraph::upsert_partner_id`], this method fails closed when
/// the root entry is missing. This enum encodes the per-mapping rejection
/// reasons needed by the S2S batch sync endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpsertResult {
    /// The partner ID was successfully written.
    Written,
    /// The KV key does not exist — S2S must not create new entries.
    NotFound,
    /// The entry's `consent.ok` is `false` (withdrawal tombstone).
    ConsentWithdrawn,
    /// The consent stored with the entry withholds TCF vendor consent from a
    /// vendor that gates the partner, so nothing was written.
    VendorConsentDenied,
    /// The partner ID already had the requested UID, so no write was needed.
    Unchanged,
    /// The row with this partner ID would exceed [`MAX_ENTRY_BYTES`], so
    /// nothing was written. Retrying gives the same result.
    RowFull,
}

/// A serialized entry, or the size that kept it from being written.
enum SerializedEntry {
    /// Body and metadata ready to write.
    Fits { body: String, meta: String },
    /// The body is this many bytes, over [`MAX_ENTRY_BYTES`].
    TooLarge(usize),
}

/// Partner UID update to apply to a KV identity graph entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartnerIdUpdate {
    /// Source domain key in [`KvEntry::ids`].
    pub partner_id: String,
    /// UID to fill in.
    pub uid: String,
}

impl PartnerIdUpdate {
    /// Creates a partner UID update.
    pub fn new(partner_id: impl Into<String>, uid: impl Into<String>) -> Self {
        Self {
            partner_id: partner_id.into(),
            uid: uid.into(),
        }
    }
}

/// EC identity graph on top of the platform KV store primitives.
///
/// Each EC ID (`{64hex}.{6alnum}`) maps to a JSON-encoded [`KvEntry`]
/// containing consent state, geo location, and accumulated partner IDs.
///
/// Methods use optimistic concurrency (generation markers) for safe
/// read-modify-write operations on concurrent requests.
#[derive(Clone)]
pub struct KvIdentityGraph {
    store: Arc<dyn EcKvStore>,
    /// Registry whose provider policy every read and write applies
    /// ([`KvEntry::apply_provider_policy`]).
    registry: Option<Arc<PartnerRegistry>>,
}

impl fmt::Debug for KvIdentityGraph {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KvIdentityGraph")
            .field("store_name", &self.store.store_name())
            .finish()
    }
}

/// Result of [`KvIdentityGraph::write_withdrawal_tombstone`].
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub(crate) enum TombstoneOutcome {
    /// The identity was found and is now tombstoned.
    Written,
    /// No such identity is held, so there was nothing to mark withdrawn.
    UnknownIdentity,
}

impl KvIdentityGraph {
    /// Creates a new identity graph backed by the given store primitives.
    #[must_use]
    pub fn new(store: impl EcKvStore + 'static) -> Self {
        Self {
            store: Arc::new(store),
            registry: None,
        }
    }

    /// Applies `registry`'s provider policy to every row this graph reads
    /// and writes ([`KvEntry::apply_provider_policy`]).
    ///
    /// A runtime graph shares the registry its coordinators and egress use,
    /// so the policy has one source.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// let graph = KvIdentityGraph::new(store).with_registry(Arc::clone(&partners));
    /// ```
    #[must_use]
    pub fn with_registry(mut self, registry: Arc<PartnerRegistry>) -> Self {
        self.registry = Some(registry);
        self
    }

    fn apply_provider_policy(&self, entry: &mut KvEntry) {
        if let Some(registry) = &self.registry {
            entry.apply_provider_policy(registry);
        }
    }

    fn entry_for_write<'a>(&self, entry: &'a KvEntry) -> Cow<'a, KvEntry> {
        let Some(registry) = &self.registry else {
            return Cow::Borrowed(entry);
        };
        let mut entry = entry.clone();
        entry.apply_provider_policy(registry);
        Cow::Owned(entry)
    }

    fn serialize_configured_entry(
        &self,
        entry: &KvEntry,
    ) -> Result<(String, String), Report<TrustedServerError>> {
        Self::require_fit(
            self.serialize_configured_entry_unless_full(entry)?,
            self.store_name(),
        )
    }

    fn serialize_configured_entry_unless_full(
        &self,
        entry: &KvEntry,
    ) -> Result<SerializedEntry, Report<TrustedServerError>> {
        let mut entry = self.entry_for_write(entry);
        if entry.has_derived_expiries() {
            return Self::serialize_storing_bounds(entry.to_mut(), self.store_name());
        }
        Self::serialize_entry_unless_full(&entry, self.store_name())
    }

    /// Serializes a row the provider policy has applied to, storing the
    /// lifetime bounds it derived as `exp` when the whole row still fits with
    /// them.
    ///
    /// Otherwise the bounds stay derived and out of the body, which then
    /// keeps those UIDs' stored form, and the next read derives the same
    /// bounds again. Leaves `entry` in the form it serialized.
    fn serialize_storing_bounds(
        entry: &mut KvEntry,
        store_name: &str,
    ) -> Result<SerializedEntry, Report<TrustedServerError>> {
        if entry.has_derived_expiries() {
            let mut stored = entry.clone();
            stored.store_derived_expiries();
            let serialized = Self::serialize_entry_unless_full(&stored, store_name)?;
            if matches!(serialized, SerializedEntry::Fits { .. }) {
                *entry = stored;
                return Ok(serialized);
            }
        }
        Self::serialize_entry_unless_full(entry, store_name)
    }

    /// Turns a body over [`MAX_ENTRY_BYTES`] into an error.
    fn require_fit(
        serialized: SerializedEntry,
        store_name: &str,
    ) -> Result<(String, String), Report<TrustedServerError>> {
        match serialized {
            SerializedEntry::Fits { body, meta } => Ok((body, meta)),
            SerializedEntry::TooLarge(bytes) => Err(Report::new(TrustedServerError::KvStore {
                store_name: store_name.to_owned(),
                message: format!(
                    "Refusing to write KV entry of {bytes} bytes (limit {MAX_ENTRY_BYTES})"
                ),
            })),
        }
    }

    /// Creates an identity graph over a store that other graphs share.
    ///
    /// The core identity app holds one store for its lifetime and hands each
    /// request a graph over it.
    #[must_use]
    pub fn from_shared(store: Arc<dyn EcKvStore>) -> Self {
        Self {
            store,
            registry: None,
        }
    }

    /// Returns the configured store name.
    #[must_use]
    pub fn store_name(&self) -> &str {
        self.store.store_name()
    }

    fn kv_error(&self, message: String) -> Report<TrustedServerError> {
        Report::new(TrustedServerError::KvStore {
            store_name: self.store_name().to_owned(),
            message,
        })
    }

    /// Serializes an entry body and metadata for insertion, as stored with
    /// no provider policy.
    ///
    /// A body over [`MAX_ENTRY_BYTES`] is an error; callers that report a
    /// full row separately use [`Self::serialize_entry_unless_full`]. Graph
    /// writes go through [`Self::serialize_storing_bounds`] instead, so only
    /// tests seed rows with this.
    #[cfg(test)]
    fn serialize_entry(
        entry: &KvEntry,
        store_name: &str,
    ) -> Result<(String, String), Report<TrustedServerError>> {
        Self::require_fit(
            Self::serialize_entry_unless_full(entry, store_name)?,
            store_name,
        )
    }

    /// Serializes an entry like [`Self::serialize_entry`], for test stores
    /// outside this module that seed or race rows with real metadata.
    #[cfg(test)]
    pub(super) fn serialize_entry_for_test(
        entry: &KvEntry,
        store_name: &str,
    ) -> Result<(String, String), Report<TrustedServerError>> {
        Self::serialize_entry(entry, store_name)
    }

    /// Serializes an entry body and metadata, reporting an oversized body as
    /// [`SerializedEntry::TooLarge`] rather than an error.
    fn serialize_entry_unless_full(
        entry: &KvEntry,
        store_name: &str,
    ) -> Result<SerializedEntry, Report<TrustedServerError>> {
        entry.validate().map_err(|message| {
            Report::new(TrustedServerError::KvStore {
                store_name: store_name.to_owned(),
                message: format!("Refusing to serialize invalid KV entry: {message}"),
            })
        })?;

        let body = serde_json::to_string(entry).change_context(TrustedServerError::KvStore {
            store_name: store_name.to_owned(),
            message: "Failed to serialize KV entry body".to_owned(),
        })?;
        if body.len() > MAX_ENTRY_BYTES {
            return Ok(SerializedEntry::TooLarge(body.len()));
        }
        let meta = KvMetadata::from_entry(entry);
        let meta_str =
            serde_json::to_string(&meta).change_context(TrustedServerError::KvStore {
                store_name: store_name.to_owned(),
                message: "Failed to serialize KV entry metadata".to_owned(),
            })?;
        Ok(SerializedEntry::Fits {
            body,
            meta: meta_str,
        })
    }

    /// Reads the raw stored body, metadata, and generation for an EC ID key.
    ///
    /// Unlike [`Self::get`], the entry body is returned without
    /// deserialization or validation, so corrupt or legacy-schema records can
    /// still be inspected instead of failing closed. Used by the admin EC
    /// lookup endpoint.
    ///
    /// Returns `Ok(None)` when the key does not exist.
    ///
    /// # Errors
    ///
    /// Returns [`TrustedServerError::KvStore`] on store open or read failure.
    pub async fn lookup_raw(
        &self,
        ec_id: &str,
    ) -> Result<Option<EcKvLookup>, Report<TrustedServerError>> {
        self.store.lookup(ec_id).await
    }

    /// Reads the full entry and its generation marker for CAS writes.
    ///
    /// Returns `Ok(None)` when the key does not exist.
    ///
    /// # Errors
    ///
    /// Returns [`TrustedServerError::KvStore`] on store open or read failure.
    pub async fn get(
        &self,
        ec_id: &str,
    ) -> Result<Option<(KvEntry, u64)>, Report<TrustedServerError>> {
        let Some(lookup) = self.store.lookup(ec_id).await? else {
            return Ok(None);
        };

        let entry = self.read_entry(ec_id, &lookup.body)?;
        Ok(Some((entry, lookup.generation)))
    }

    /// Loads one request-scoped snapshot, preserving miss versus failure at the caller boundary.
    #[must_use]
    pub async fn load_snapshot(&self, ec_id: &str) -> EcKvSnapshot {
        self.read_snapshot(ec_id).await.unwrap_or_else(|err| {
            log::warn!(
                "EC KV snapshot read failed for '{}': {err:?}",
                log_id(ec_id)
            );
            EcKvSnapshot::Failed {
                ec_id: ec_id.to_owned(),
            }
        })
    }

    /// Reads the row of `ec_id` as a snapshot, returning a failed read as its
    /// error.
    async fn read_snapshot(&self, ec_id: &str) -> Result<EcKvSnapshot, Report<TrustedServerError>> {
        Ok(match self.get(ec_id).await? {
            Some((entry, generation)) => EcKvSnapshot::Present {
                ec_id: ec_id.to_owned(),
                entry: Box::new(entry),
                generation: Some(generation),
            },
            None => EcKvSnapshot::Missing {
                ec_id: ec_id.to_owned(),
            },
        })
    }

    /// Builds the snapshot of `ec_id` from a raw `lookup`, or a missing one.
    fn snapshot_of(
        &self,
        ec_id: &str,
        lookup: Option<&EcKvLookup>,
    ) -> Result<EcKvSnapshot, Report<TrustedServerError>> {
        Ok(match lookup {
            Some(lookup) => EcKvSnapshot::Present {
                ec_id: ec_id.to_owned(),
                entry: Box::new(self.read_entry(ec_id, &lookup.body)?),
                generation: Some(lookup.generation),
            },
            None => EcKvSnapshot::Missing {
                ec_id: ec_id.to_owned(),
            },
        })
    }

    /// Deserializes a stored body and applies the provider policy.
    fn read_entry(
        &self,
        ec_id: &str,
        body_bytes: &[u8],
    ) -> Result<KvEntry, Report<TrustedServerError>> {
        let mut entry = Self::deserialize_entry(self.store_name(), ec_id, body_bytes)?;
        self.apply_provider_policy(&mut entry);
        Ok(entry)
    }

    fn deserialize_entry(
        store_name: &str,
        ec_id: &str,
        body_bytes: &[u8],
    ) -> Result<KvEntry, Report<TrustedServerError>> {
        let mut entry: KvEntry =
            serde_json::from_slice(body_bytes).change_context(TrustedServerError::KvStore {
                store_name: store_name.to_owned(),
                message: format!("Failed to deserialize entry for key '{}'", log_id(ec_id)),
            })?;

        let skipped = entry.drop_unreadable_ids();
        if !skipped.is_empty() {
            // Destructured rather than read as `skipped.uids`: CodeQL's name
            // heuristic takes a field named `uids` for an account identifier,
            // but every value logged here is a count.
            let ReadSkips {
                eids,
                uids: skipped_ids,
                fields,
                ..
            } = &skipped;
            log::warn!(
                "Skipped unreadable stored values loading key '{}': {} partner records, \
                 {} EID entries, {} UIDs, {} fields",
                log_id(ec_id),
                skipped.records(),
                eids,
                skipped_ids,
                fields
            );
        }

        entry.validate().map_err(|message| {
            Report::new(TrustedServerError::KvStore {
                store_name: store_name.to_owned(),
                message: format!(
                    "Loaded invalid entry for key '{}': {message}",
                    log_id(ec_id)
                ),
            })
        })?;

        Ok(entry)
    }

    /// Creates a new entry. Fails if the key already exists.
    ///
    /// Uses [`EcKvWriteMode::Add`] so concurrent creates for the same EC ID
    /// are safely rejected (only one wins).
    ///
    /// # Errors
    ///
    /// Returns [`TrustedServerError::KvStore`] on store error or if the
    /// key already exists.
    pub async fn create(
        &self,
        ec_id: &str,
        entry: &KvEntry,
    ) -> Result<(), Report<TrustedServerError>> {
        let (body, meta_str) = self.serialize_configured_entry(entry)?;
        match self
            .write_entry(ec_id, &body, &meta_str, ENTRY_TTL, EcKvWriteMode::Add)
            .await?
        {
            EcKvWriteOutcome::Written => Ok(()),
            EcKvWriteOutcome::PreconditionFailed => {
                Err(self.kv_error(format!("Key '{}' already exists", log_id(ec_id))))
            }
        }
    }

    /// Low-level write with shared error context.
    async fn write_entry(
        &self,
        ec_id: &str,
        body: &str,
        meta_str: &str,
        ttl: Duration,
        mode: EcKvWriteMode,
    ) -> Result<EcKvWriteOutcome, Report<TrustedServerError>> {
        self.store
            .insert(
                ec_id,
                EcKvWrite {
                    body,
                    metadata: meta_str,
                    ttl,
                    mode,
                },
            )
            .await
    }

    /// Applies the navigation's single row change in one attempt.
    ///
    /// The `permit` is consumed, so a navigation cannot write twice. Consent
    /// withdrawals do not go through here: their tombstone is a privacy write
    /// on any request (`tombstone_existing_from_snapshot`).
    ///
    /// # Errors
    ///
    /// Returns [`KvWriteError::Conflict`] when the row changed since it was
    /// read, [`KvWriteError::AlreadyExists`] when a create finds a row, or
    /// [`KvWriteError::Store`] on a serialization or store failure, including
    /// a row over [`MAX_ENTRY_BYTES`]. Callers must not retry; a create that
    /// may retry an ID collision goes through [`Self::commit_page_load_create`].
    pub async fn commit_page_load(
        &self,
        permit: PageLoadWrite,
        ec_id: &str,
        change: RowChange,
    ) -> Result<KvEntry, Report<KvWriteError>> {
        permit.spend();
        let (entry, mode) = match change {
            RowChange::Create(entry) => (entry, EcKvWriteMode::Add),
            RowChange::Update { entry, expected } => {
                (entry, EcKvWriteMode::IfGenerationMatch(expected.get()))
            }
        };
        self.write_row(ec_id, entry, ENTRY_TTL, mode).await
    }

    /// Creates the row of a new EC ID (a generated EC or orphan recovery) as
    /// the navigation's single write, retrying an ID collision with a fresh ID.
    ///
    /// `first` is the planned `(ec_id, entry)`. When an Add finds an existing
    /// row, `fresh` builds the next candidate with a new ID, for at most
    /// [`MAX_CREATE_ATTEMPTS`] Add attempts in all. A collision writes
    /// nothing, so at most one row is written. The `permit` is consumed.
    ///
    /// Returns the ID and entry that were written.
    ///
    /// # Errors
    ///
    /// Returns [`KvWriteError::AlreadyExists`] when every attempt collided or
    /// `fresh` could not build another candidate, or [`KvWriteError::Store`]
    /// on a serialization or store failure, including a row over
    /// [`MAX_ENTRY_BYTES`].
    pub async fn commit_page_load_create(
        &self,
        permit: PageLoadWrite,
        first: (String, KvEntry),
        mut fresh: impl FnMut() -> Option<(String, KvEntry)>,
    ) -> Result<(String, KvEntry), Report<KvWriteError>> {
        permit.spend();
        let (mut ec_id, mut entry) = first;
        let mut attempt = 1;
        loop {
            match self
                .write_row(&ec_id, entry, ENTRY_TTL, EcKvWriteMode::Add)
                .await
            {
                Ok(entry) => return Ok((ec_id, entry)),
                Err(report) if matches!(report.current_context(), KvWriteError::AlreadyExists) => {
                    log::warn!(
                        "Generated EC ID collision on attempt {attempt}/{MAX_CREATE_ATTEMPTS}"
                    );
                    if attempt >= MAX_CREATE_ATTEMPTS {
                        return Err(report.attach(format!(
                            "no unique EC ID after {MAX_CREATE_ATTEMPTS} attempts"
                        )));
                    }
                    let Some(next) = fresh() else {
                        return Err(report.attach("no fresh EC ID could be built"));
                    };
                    (ec_id, entry) = next;
                    attempt += 1;
                }
                Err(report) => return Err(report),
            }
        }
    }

    /// Applies a navigation's follow-up update after its response was sent.
    ///
    /// Spends `permit`, then makes one [`EcKvStore::update`]: the store reads
    /// the row, `plan` decides the update to make to it, and the store writes
    /// that update only while the row is still at the generation it read, so a
    /// concurrent write is never overwritten. A write that loses its CAS wrote
    /// nothing, so the store reads the row and `plan` is asked again, for at
    /// most [`MAX_AFTER_RESPONSE_ATTEMPTS`] writes: a retry plans against
    /// every write since and never resends a stale update. A re-read that
    /// returns the generation that just lost, or no row, is stale, as an
    /// eventually consistent store can return; the store stops and
    /// [`AfterResponseRejection::StaleRead`] comes back. That bounded loop is
    /// `EdgeZero`'s; the graph keeps the permit and the plan, so at most one
    /// update lands and the permit never leaves the graph.
    ///
    /// A store without a conditional update falls back to one read, one plan
    /// and one write guarded by that read's generation. A write that lands in
    /// between, such as a withdrawal's tombstone, makes that write fail, and
    /// [`AfterResponseRejection::Conflict`] comes back without a retry.
    ///
    /// `plan` returns `Err` with its reason when the row as read needs no
    /// write, such as a missing or withdrawn row; that reason comes back in
    /// [`AfterResponseRejection::Skipped`].
    ///
    /// # Panics
    ///
    /// Panics if the store reports a skipped update that `plan` did not
    /// decline, which no store does.
    ///
    /// # Performance
    ///
    /// One KV read and at most one conditional KV write per attempt; the
    /// second attempt runs only after a conflict.
    pub async fn commit_after_response<S>(
        &self,
        permit: AfterResponseWrite,
        ec_id: &str,
        mut plan: impl FnMut(&EcKvSnapshot) -> Result<KvEntry, S>,
    ) -> AfterResponseCommit<S> {
        permit.spend();
        let mut declined = None;
        let mut plan_row = |lookup: Option<&EcKvLookup>| -> Option<EcKvReplacement> {
            let snapshot = match self.snapshot_of(ec_id, lookup) {
                Ok(snapshot) => snapshot,
                Err(report) => {
                    declined = Some(AfterResponseRejection::StoreFailed(report));
                    return None;
                }
            };
            let entry = match plan(&snapshot) {
                Ok(entry) => entry,
                Err(reason) => {
                    declined = Some(AfterResponseRejection::Skipped(reason));
                    return None;
                }
            };
            match self.serialize_configured_entry(&entry) {
                Ok((body, metadata)) => Some(EcKvReplacement {
                    body,
                    metadata,
                    ttl: ENTRY_TTL,
                }),
                Err(report) => {
                    declined = Some(AfterResponseRejection::WriteFailed(
                        report.change_context(KvWriteError::Store),
                    ));
                    None
                }
            }
        };
        let update = self
            .store
            .update(ec_id, MAX_AFTER_RESPONSE_ATTEMPTS, &mut plan_row)
            .await;
        let mut conflicts = update.conflicts;
        let result = match update.result {
            Ok(EcKvUpdateOutcome::Written) => Ok(()),
            Ok(EcKvUpdateOutcome::Skipped) => Err(declined
                .take()
                .expect("should record why the plan declined the row")),
            Ok(EcKvUpdateOutcome::Conflict) => {
                log::warn!(
                    "After-response write for '{}' conflicts on every attempt, dropping results",
                    log_id(ec_id)
                );
                Err(AfterResponseRejection::Conflict)
            }
            Ok(EcKvUpdateOutcome::StaleRead) => {
                log::warn!(
                    "After-response re-read for '{}' is stale, dropping results",
                    log_id(ec_id)
                );
                Err(AfterResponseRejection::StaleRead)
            }
            Err(EcKvUpdateError::Store(report)) => Err(AfterResponseRejection::StoreFailed(report)),
            Err(EcKvUpdateError::Unsupported) => {
                let result = self.write_after_response_once(ec_id, plan).await;
                if matches!(result, Err(AfterResponseRejection::Conflict)) {
                    conflicts = conflicts.saturating_add(1);
                }
                result
            }
        };
        AfterResponseCommit { result, conflicts }
    }

    /// Writes a follow-up update for a store without a conditional update:
    /// reads the row, plans once and writes the plan guarded by the read's
    /// generation, so a concurrent write is never overwritten.
    async fn write_after_response_once<S>(
        &self,
        ec_id: &str,
        mut plan: impl FnMut(&EcKvSnapshot) -> Result<KvEntry, S>,
    ) -> Result<(), AfterResponseRejection<S>> {
        log::info!(
            "EC store '{}' has no conditional update; the after-response write for '{}' \
             makes one write guarded by the read generation",
            self.store_name(),
            log_id(ec_id)
        );
        let snapshot = self
            .read_snapshot(ec_id)
            .await
            .map_err(AfterResponseRejection::StoreFailed)?;
        let entry = plan(&snapshot).map_err(AfterResponseRejection::Skipped)?;
        // Without a read generation the write may only create the row, never
        // replace one written since the read.
        let mode = match &snapshot {
            EcKvSnapshot::Present {
                generation: Some(generation),
                ..
            } => EcKvWriteMode::IfGenerationMatch(*generation),
            _ => EcKvWriteMode::Add,
        };
        self.write_row(ec_id, entry, ENTRY_TTL, mode)
            .await
            .map(|_| ())
            .map_err(|report| match report.current_context() {
                KvWriteError::Conflict | KvWriteError::AlreadyExists => {
                    AfterResponseRejection::Conflict
                }
                KvWriteError::Store => AfterResponseRejection::WriteFailed(report),
            })
    }

    /// Saves auction body EIDs to an existing live record using its read generation.
    ///
    /// Updates follow the same fill-missing, ownership and size rules as navigation
    /// ingestion. The caller must first apply identity, EID and vendor consent and
    /// browser opt-outs. Missing rows and tombstones are never created or revived.
    /// A conflicting write is not retried, preserving a concurrent withdrawal.
    /// Without a readable clock nothing is written, as in finalize: a plan made
    /// at time 0 would treat every stored UID and opt-out as live.
    ///
    /// # Errors
    ///
    /// Returns [`KvWriteError::Conflict`] if the record changed after `snapshot`,
    /// or [`KvWriteError::Store`] for serialization or storage errors.
    pub(crate) async fn commit_auction_body(
        &self,
        ec_id: &str,
        snapshot: &EcKvSnapshot,
        updates: &[PartnerIdUpdate],
        registry: &PartnerRegistry,
    ) -> Result<Option<KvEntry>, Report<KvWriteError>> {
        let Some(now) = checked_current_timestamp() else {
            log::warn!("Auction body EIDs not saved: the clock cannot be read");
            return Ok(None);
        };
        let Some(RowChange::Update { entry, expected }) = plan_write(&WritePlanInput {
            ec_id,
            snapshot,
            new_entry: None,
            browser_ingest: updates,
            lookups: &LookupResults::default(),
            registry,
            now: UnixSeconds::new(now),
            consent_refresh: None,
        }) else {
            return Ok(None);
        };
        self.write_row(
            ec_id,
            entry,
            ENTRY_TTL,
            EcKvWriteMode::IfGenerationMatch(expected.get()),
        )
        .await
        .map(Some)
    }

    /// Applies the provider policy, writes the sanitized row with `mode`,
    /// and returns that same row. Stores the policy's derived lifetime
    /// bounds when the row has room for them. Maps a failed precondition to
    /// [`KvWriteError::AlreadyExists`] for a create and
    /// [`KvWriteError::Conflict`] otherwise.
    async fn write_row(
        &self,
        ec_id: &str,
        mut entry: KvEntry,
        ttl: Duration,
        mode: EcKvWriteMode,
    ) -> Result<KvEntry, Report<KvWriteError>> {
        self.apply_provider_policy(&mut entry);
        let (body, metadata) = Self::serialize_storing_bounds(&mut entry, self.store_name())
            .and_then(|serialized| Self::require_fit(serialized, self.store_name()))
            .change_context(KvWriteError::Store)?;
        let outcome = self
            .write_entry(ec_id, &body, &metadata, ttl, mode)
            .await
            .change_context(KvWriteError::Store)?;
        match outcome {
            EcKvWriteOutcome::Written => Ok(entry),
            EcKvWriteOutcome::PreconditionFailed => Err(Report::new(match mode {
                EcKvWriteMode::Add => KvWriteError::AlreadyExists,
                _ => KvWriteError::Conflict,
            })),
        }
    }

    /// Creates a new entry, or overwrites an existing tombstone on re-consent.
    ///
    /// Three-way behavior:
    /// - **No existing key** — creates the entry (same as [`create`](Self::create)).
    /// - **Existing live entry** (`consent.ok = true`) — no-op, returns `Ok(())`.
    /// - **Existing tombstone** (`consent.ok = false`) — CAS overwrite with
    ///   the new entry. Retries up to [`MAX_CAS_RETRIES`] on conflict.
    ///
    /// This method is reserved for explicit same-key revival. A freshly
    /// generated EC's row is created by the navigation's page-load write
    /// ([`Self::commit_page_load`]).
    ///
    /// Every row it writes carries a new random
    /// [`revival`](super::kv_types::KvConsent::revival) marker, so results of
    /// lookups dispatched against an earlier live row of `ec_id` are
    /// discarded at their write.
    ///
    /// The marker adds about 30 bytes to the serialized row. It is added
    /// before the store is read, so an `entry` that serialized within
    /// [`MAX_ENTRY_BYTES`] without it can exceed the limit with it. That fails
    /// even for a key that already holds a live row, which would otherwise be
    /// a no-op. Callers must leave room for the marker.
    ///
    /// # Errors
    ///
    /// Returns [`TrustedServerError::KvStore`] on store error, CAS
    /// exhaustion, or an `entry` that exceeds [`MAX_ENTRY_BYTES`] once the
    /// marker is added.
    pub async fn create_or_revive(
        &self,
        ec_id: &str,
        entry: &KvEntry,
    ) -> Result<(), Report<TrustedServerError>> {
        // A new marker on each call, so a revival differs from every earlier
        // live row of this key, even one written within the same second.
        let mut revived = entry.clone();
        revived.consent.revival = Some(rand::random());
        // Serialize once and reuse across the fast path and CAS loop.
        let (body, meta_str) = self.serialize_configured_entry(&revived)?;

        // Try create first — fast path for new entries.
        if self
            .write_entry(ec_id, &body, &meta_str, ENTRY_TTL, EcKvWriteMode::Add)
            .await?
            == EcKvWriteOutcome::Written
        {
            return Ok(());
        }

        // Key exists — read it to determine if it's live or a tombstone.
        let (existing, generation) = match self.get(ec_id).await? {
            Some(pair) => pair,
            // Raced with a delete — try create again.
            None => return self.create(ec_id, &revived).await,
        };

        // Live entry — nothing to do.
        if existing.consent.ok {
            log::debug!(
                "create_or_revive: live entry exists for '{}', no-op",
                log_id(ec_id)
            );
            return Ok(());
        }

        // Tombstone — CAS overwrite to revive.
        log::info!(
            "create_or_revive: reviving tombstone for '{}'",
            log_id(ec_id)
        );

        let mut current_gen = generation;
        for attempt in 0..MAX_CAS_RETRIES {
            // A completion marker belongs to the tombstone generation. Remove
            // it before making this key live so a later withdrawal cannot be
            // suppressed by stale fallback state.
            self.clear_withdrawal_marker(ec_id).await?;

            match self
                .write_entry(
                    ec_id,
                    &body,
                    &meta_str,
                    ENTRY_TTL,
                    EcKvWriteMode::IfGenerationMatch(current_gen),
                )
                .await?
            {
                EcKvWriteOutcome::Written => return Ok(()),
                EcKvWriteOutcome::PreconditionFailed => {
                    log::debug!(
                        "create_or_revive: CAS conflict on attempt {}/{MAX_CAS_RETRIES} for '{}'",
                        attempt + 1,
                        log_id(ec_id),
                    );
                    // Re-read immediately to get a fresh generation. Sleeping in
                    // the CAS loop would block the edge compute request worker.
                    match self.get(ec_id).await? {
                        Some((refreshed, generation)) => {
                            if refreshed.consent.ok {
                                // Someone else revived it — done.
                                return Ok(());
                            }
                            current_gen = generation;
                        }
                        None => return self.create(ec_id, &revived).await,
                    }
                }
            }
        }

        Err(self.kv_error(format!(
            "CAS conflict after {MAX_CAS_RETRIES} retries reviving tombstone for '{}'",
            log_id(ec_id),
        )))
    }

    /// Atomically merges a partner ID into the existing entry.
    ///
    /// Uses CAS (generation markers) to avoid clobbering concurrent writes
    /// from other partners. Retries up to [`MAX_CAS_RETRIES`] on conflict.
    ///
    /// If the root entry does not exist, returns an error. This method
    /// intentionally fails closed to prevent phantom identity entries.
    ///
    /// # Errors
    ///
    /// Returns [`TrustedServerError::KvStore`] on store error or CAS
    /// exhaustion after [`MAX_CAS_RETRIES`] attempts.
    pub async fn upsert_partner_id(
        &self,
        ec_id: &str,
        partner_id: &str,
        uid: &str,
    ) -> Result<(), Report<TrustedServerError>> {
        for attempt in 0..MAX_CAS_RETRIES {
            let (mut entry, generation) = match self.get(ec_id).await? {
                Some(pair) => pair,
                None => {
                    log::info!(
                        "upsert_partner_id: no entry for '{}', rejecting partner upsert",
                        log_id(ec_id)
                    );
                    return Err(self.kv_error(format!(
                        "Cannot upsert partner '{partner_id}' for missing key '{}'",
                        log_id(ec_id),
                    )));
                }
            };

            // Reject upserts on withdrawn entries — a late sync must not
            // repopulate partner IDs after consent withdrawal.
            if !entry.consent.ok {
                log::info!(
                    "upsert_partner_id: entry for '{}' is a tombstone, rejecting upsert",
                    log_id(ec_id),
                );
                return Err(self.kv_error(format!(
                    "Cannot upsert partner '{partner_id}' for withdrawn key '{}'",
                    log_id(ec_id),
                )));
            }

            if entry.ids.get(partner_id).is_some_and(|existing| {
                existing.matches_live_uid(uid, checked_current_timestamp().map(UnixSeconds::new))
            }) {
                return Ok(());
            }

            entry.ids.insert(
                partner_id.to_owned(),
                super::kv_types::KvPartnerId::single(uid.to_owned()),
            );

            let (body, meta_str) = self.serialize_configured_entry(&entry)?;

            match self
                .write_entry(
                    ec_id,
                    &body,
                    &meta_str,
                    ENTRY_TTL,
                    EcKvWriteMode::IfGenerationMatch(generation),
                )
                .await?
            {
                EcKvWriteOutcome::Written => return Ok(()),
                EcKvWriteOutcome::PreconditionFailed => {
                    log::debug!(
                        "upsert_partner_id: CAS conflict on attempt {}/{MAX_CAS_RETRIES} for '{}'",
                        attempt + 1,
                        log_id(ec_id),
                    );
                    // Loop will re-read on next iteration. Do not sleep here:
                    // blocking sleeps burn edge compute while holding the request worker.
                }
            }
        }

        Err(self.kv_error(format!(
            "CAS conflict after {MAX_CAS_RETRIES} retries upserting partner '{partner_id}' for '{}'",
            log_id(ec_id),
        )))
    }

    /// Upserts a partner ID only if the KV entry already exists.
    ///
    /// Unlike [`Self::upsert_partner_id`], this method does **not** create
    /// entries for missing keys. Used by the S2S batch sync endpoint where
    /// the KV entry must have been created by the organic EC flow.
    ///
    /// Returns [`UpsertResult::Unchanged`] when the existing UID matches
    /// the incoming UID and is still live, skipping the write.
    ///
    /// Returns [`UpsertResult::VendorConsentDenied`] without writing when the
    /// consent stored with the entry withholds TCF vendor consent from any of
    /// `gating_tcf_vendor_ids`, or carries a TC string older than
    /// `consent_config` allows. A server-to-server write carries no reader
    /// consent of its own, so the consent stored with the row decides: the
    /// strings of the request that created it, replaced by page-load writes
    /// when the reader's strings change.
    ///
    /// # Errors
    ///
    /// Returns [`TrustedServerError::KvStore`] on store I/O or CAS
    /// exhaustion errors.
    pub async fn upsert_partner_id_if_exists(
        &self,
        ec_id: &str,
        partner_id: &str,
        uid: &str,
        gating_tcf_vendor_ids: &[NonZeroU16],
        consent_config: &ConsentConfig,
    ) -> Result<UpsertResult, Report<TrustedServerError>> {
        for attempt in 0..MAX_CAS_RETRIES {
            let (mut entry, generation) = match self.get(ec_id).await? {
                Some(pair) => pair,
                None => return Ok(UpsertResult::NotFound),
            };

            if !entry.consent.ok {
                return Ok(UpsertResult::ConsentWithdrawn);
            }

            if crate::consent::stored_consent_denies_any_vendor(
                entry.consent.tcf.as_deref(),
                entry.consent.gpp.as_deref(),
                entry.consent.gpp_sid.as_deref(),
                gating_tcf_vendor_ids,
                consent_config,
            ) {
                return Ok(UpsertResult::VendorConsentDenied);
            }

            if entry.ids.get(partner_id).is_some_and(|existing| {
                existing.matches_live_uid(uid, checked_current_timestamp().map(UnixSeconds::new))
            }) {
                return Ok(UpsertResult::Unchanged);
            }

            entry.ids.insert(
                partner_id.to_owned(),
                super::kv_types::KvPartnerId::single(uid.to_owned()),
            );

            let mut serialized = self.serialize_configured_entry_unless_full(&entry)?;
            // Retry memory yields to every partner ID, as in the write
            // planner, so a row is full only when the ID does not fit
            // without it.
            if matches!(serialized, SerializedEntry::TooLarge(_)) && !entry.retry_after.is_empty() {
                set_aside_retry_after(&mut entry);
                serialized = self.serialize_configured_entry_unless_full(&entry)?;
            }
            let (body, meta_str) = match serialized {
                SerializedEntry::Fits { body, meta } => (body, meta),
                SerializedEntry::TooLarge(bytes) => {
                    log::warn!(
                        "upsert_partner_id_if_exists: row for '{}' would be {bytes} bytes \
                             (limit {MAX_ENTRY_BYTES}); partner '{partner_id}' not written",
                        log_id(ec_id),
                    );
                    return Ok(UpsertResult::RowFull);
                }
            };

            match self
                .write_entry(
                    ec_id,
                    &body,
                    &meta_str,
                    ENTRY_TTL,
                    EcKvWriteMode::IfGenerationMatch(generation),
                )
                .await?
            {
                EcKvWriteOutcome::Written => return Ok(UpsertResult::Written),
                EcKvWriteOutcome::PreconditionFailed => {
                    log::debug!(
                        "upsert_partner_id_if_exists: CAS conflict on attempt {}/{MAX_CAS_RETRIES} for '{}'",
                        attempt + 1,
                        log_id(ec_id),
                    );
                    // Retry immediately; sleeping here blocks the edge worker.
                }
            }
        }

        Err(self.kv_error(format!(
            "CAS conflict after {MAX_CAS_RETRIES} retries upserting partner '{partner_id}' for '{}'",
            log_id(ec_id),
        )))
    }

    /// Checks exact existence against strongly consistent store state.
    ///
    /// # Errors
    ///
    /// Returns [`TrustedServerError::KvStore`] if existence cannot be confirmed.
    pub async fn key_exists_confirmed(
        &self,
        ec_id: &str,
    ) -> Result<bool, Report<TrustedServerError>> {
        self.store.key_exists(ec_id).await
    }

    fn withdrawal_marker_prefix(ec_id: &str) -> String {
        format!("{WITHDRAWAL_MARKER_PREFIX}{ec_id}:")
    }

    fn withdrawal_marker_key(ec_id: &str, valid_until: u64) -> String {
        format!("{}{valid_until}", Self::withdrawal_marker_prefix(ec_id))
    }

    async fn withdrawal_marker_keys(
        &self,
        ec_id: &str,
    ) -> Result<Vec<String>, Report<TrustedServerError>> {
        self.store
            .list_keys_with_prefix(
                &Self::withdrawal_marker_prefix(ec_id),
                WITHDRAWAL_MARKER_LIST_LIMIT,
            )
            .await
    }

    /// Whether a still-valid withdrawal-completion marker exists for `ec_id`.
    ///
    /// # Errors
    ///
    /// Returns [`TrustedServerError::KvStore`] when the marker listing fails.
    pub(crate) async fn withdrawal_marker_exists(
        &self,
        ec_id: &str,
        now: Option<u64>,
    ) -> Result<bool, Report<TrustedServerError>> {
        // An unusable clock cannot prove the tombstone is still valid. Ignore
        // completion markers and let withdrawal strongly check the root instead.
        let Some(now) = now else {
            return Ok(false);
        };
        let marker_prefix = Self::withdrawal_marker_prefix(ec_id);
        Ok(self
            .store
            .list_keys_with_prefix(&marker_prefix, WITHDRAWAL_MARKER_LIST_LIMIT)
            .await?
            .iter()
            .filter_map(|key| key.strip_prefix(&marker_prefix))
            .filter_map(|valid_until| valid_until.parse::<u64>().ok())
            .any(|valid_until| valid_until > now))
    }

    async fn write_withdrawal_marker(
        &self,
        ec_id: &str,
        tombstone_updated: u64,
    ) -> Result<(), Report<TrustedServerError>> {
        let valid_until = tombstone_updated.saturating_add(TOMBSTONE_TTL.as_secs());
        let marker_key = Self::withdrawal_marker_key(ec_id, valid_until);
        match self
            .store
            .insert(
                &marker_key,
                EcKvWrite {
                    body: "1",
                    metadata: "{}",
                    ttl: TOMBSTONE_TTL,
                    mode: EcKvWriteMode::Add,
                },
            )
            .await?
        {
            EcKvWriteOutcome::Written | EcKvWriteOutcome::PreconditionFailed => Ok(()),
        }
    }

    async fn clear_withdrawal_marker(&self, ec_id: &str) -> Result<(), Report<TrustedServerError>> {
        let marker_keys = self.withdrawal_marker_keys(ec_id).await?;
        if marker_keys.len() >= WITHDRAWAL_MARKER_LIST_LIMIT as usize {
            return Err(self.kv_error(format!(
                "Withdrawal marker cleanup exceeds list budget for '{}'",
                log_id(ec_id)
            )));
        }

        for marker_key in marker_keys {
            if let Err(delete_err) = self.store.delete(&marker_key).await {
                match self.store.key_exists(&marker_key).await {
                    // Another request removed the marker first.
                    Ok(false) => {}
                    Ok(true) | Err(_) => return Err(delete_err),
                }
            }
        }
        Ok(())
    }

    async fn record_withdrawal_completion(&self, ec_id: &str, tombstone_updated: u64) {
        if let Err(err) = self.write_withdrawal_marker(ec_id, tombstone_updated).await {
            // The root is already tombstoned. Preserve that successful privacy
            // write even if the cost-control marker cannot be recorded.
            log::warn!(
                "withdrawal completion marker failed for '{}': {err:?}",
                log_id(ec_id)
            );
        }
    }

    /// Writes a withdrawal tombstone for consent enforcement.
    ///
    /// Overwrites the entry with `consent.ok = false`, empty partner IDs,
    /// and a 24-hour TTL. Uses unconditional overwrite (no CAS) since the
    /// entry is being withdrawn regardless of concurrent state.
    ///
    /// A successful write records a completion marker whose key carries the
    /// tombstone's absolute validity bound. Stale misses trust the marker only
    /// while the original tombstone should still exist, so a marker that
    /// outlives its root cannot suppress withdrawal of a recreated live row.
    ///
    /// The tombstone preserves consent enforcement for batch sync clients
    /// (`POST /_ts/api/v1/batch-sync`) during the 24-hour revocation window.
    ///
    /// Only an identity this store already holds is tombstoned. The marker
    /// exists to stop later reads of a real row, so writing one for an ID that
    /// was never issued enforces nothing while still consuming a write and a
    /// row; the identifier in a request is chosen by the client, so that write
    /// would be the client's to trigger at will. Existence is confirmed with
    /// [`Self::key_exists_confirmed`], which checks exact equality against
    /// strongly consistent state, so no neighbouring key can answer for it.
    ///
    /// The check and the write are not one atomic operation: an entry that
    /// expires between them is still tombstoned, briefly restoring a row that
    /// had gone. That is deliberate — the write stays unconditional so a
    /// withdrawal is not lost to a concurrent update — and it cannot be used to
    /// create an identity, because the entry must have existed to pass the
    /// check at all.
    ///
    /// An eventually consistent lookup miss cannot establish absence: a
    /// recently issued identity may already have been shared with a partner.
    /// The strong check prevents that replication gap from losing withdrawal.
    /// An inconclusive check is reported as an error without a lookup fallback.
    ///
    /// # Propagating the result
    ///
    /// A withdrawal is only half-enforced by the store write. Post-send work in
    /// the same request — pull sync in particular — decides what to disclose to
    /// partners from the in-request snapshot, not from a fresh read, so a
    /// tombstone that never reaches that snapshot still leaks the identity it
    /// just withdrew. `record_snapshot` is therefore a parameter rather than
    /// something the caller may remember to do afterwards: every path out of
    /// this method, including the error path, hands back the state the caller
    /// must now hold, and a caller that drops it cannot compile.
    ///
    /// # Errors
    ///
    /// Returns [`TrustedServerError::KvStore`] when the tombstone write fails,
    /// and when it cannot be determined whether the identity exists — in that
    /// case nothing is written and the recorded snapshot is
    /// [`EcKvSnapshot::Failed`]. Callers on the browser path should log at
    /// `error` level and continue: cookie deletion is the primary enforcement
    /// mechanism.
    #[cfg(test)]
    pub(crate) async fn write_withdrawal_tombstone(
        &self,
        ec_id: &str,
        record_snapshot: impl FnOnce(EcKvSnapshot),
    ) -> Result<TombstoneOutcome, Report<TrustedServerError>> {
        let written = self.tombstone_held_identity(ec_id).await;

        record_snapshot(match &written {
            Ok(Some(entry)) => EcKvSnapshot::Present {
                ec_id: ec_id.to_owned(),
                entry: Box::new(entry.clone()),
                generation: None,
            },
            Ok(None) => EcKvSnapshot::Missing {
                ec_id: ec_id.to_owned(),
            },
            Err(_) => EcKvSnapshot::Failed {
                ec_id: ec_id.to_owned(),
            },
        });

        if let Ok(Some(entry)) = &written {
            self.record_withdrawal_completion(ec_id, entry.consent.updated)
                .await;
        }
        written.map(|entry| {
            if entry.is_some() {
                TombstoneOutcome::Written
            } else {
                TombstoneOutcome::UnknownIdentity
            }
        })
    }

    /// Tombstones a held identity, returning the entry written.
    ///
    /// `Ok(None)` means the store does not hold the identity, so nothing was
    /// written.
    #[cfg(test)]
    async fn tombstone_held_identity(
        &self,
        ec_id: &str,
    ) -> Result<Option<KvEntry>, Report<TrustedServerError>> {
        // A store failure is an error, not a third outcome: writing blind
        // would restore the unconditional write whenever the store can be made
        // to fail, and an extra `Ok` variant would be discarded in silence by a
        // caller that only inspects the error case.
        if !self.key_exists_confirmed(ec_id).await? {
            return Ok(None);
        }

        self.overwrite_withdrawal_tombstone(ec_id).await.map(Some)
    }

    async fn overwrite_withdrawal_tombstone(
        &self,
        ec_id: &str,
    ) -> Result<KvEntry, Report<TrustedServerError>> {
        let entry = KvEntry::tombstone(current_timestamp());
        let (body, meta_str) = self.serialize_configured_entry(&entry)?;

        self.write_entry(
            ec_id,
            &body,
            &meta_str,
            TOMBSTONE_TTL,
            EcKvWriteMode::Overwrite,
        )
        .await
        .map(|_| entry)
        .map_err(|report| {
            report.change_context(TrustedServerError::KvStore {
                store_name: self.store_name().to_owned(),
                message: format!("Failed to write tombstone for key '{}'", log_id(ec_id)),
            })
        })
    }

    /// Writes a withdrawal tombstone only when an existing row can be confirmed.
    ///
    /// This is a privacy write outside the one-write-per-page-load rule: it
    /// runs on any finalized request that carries an explicit withdrawal and
    /// an EC cookie, whatever the route or response status.
    ///
    /// Existing-key-only behavior is deliberate: a forged or expired `ts-ec`
    /// cookie must not mint a row. But a *point read* cannot prove absence on
    /// an eventually-consistent store, and dropping a withdrawal is worse than
    /// a redundant read, so absence is established in two stages:
    ///
    /// 1. Any snapshot that is not a usable `Present` for this EC ID — a
    ///    publisher preload that read `Missing`, a read that `Failed`, or one
    ///    lacking a CAS generation — is re-read.
    /// 2. A re-read that still reports the row absent is checked against
    ///    [`key_exists_confirmed`](Self::key_exists_confirmed), which reads
    ///    the primary data source.
    ///
    /// A tombstone is idempotent, so a CAS conflict re-reads and retries up to
    /// [`MAX_CAS_RETRIES`] times. Resolving the initial snapshot happens
    /// outside the retry counter.
    pub(crate) async fn tombstone_existing_from_snapshot(
        &self,
        ec_id: &str,
        snapshot: EcKvSnapshot,
    ) -> EcKvSnapshot {
        let mut current = match snapshot {
            EcKvSnapshot::Present {
                ec_id: ref snapshot_id,
                ref entry,
                ..
            } if snapshot_id == ec_id && !entry.consent.ok => return snapshot,
            EcKvSnapshot::Present {
                ec_id: ref snapshot_id,
                generation: Some(_),
                ..
            } if snapshot_id == ec_id => snapshot,
            _ => self.load_snapshot(ec_id).await,
        };

        for _attempt in 0..MAX_CAS_RETRIES {
            let generation = match current {
                EcKvSnapshot::Present {
                    ec_id: ref snapshot_id,
                    ref entry,
                    ..
                } if snapshot_id == ec_id && !entry.consent.ok => return current,
                EcKvSnapshot::Present {
                    ec_id: ref snapshot_id,
                    generation: Some(generation),
                    ..
                } if snapshot_id == ec_id => generation,
                // A missing row (including one that disappeared mid-retry) is
                // only a no-op once absence is proven against the primary data
                // source.
                EcKvSnapshot::Missing {
                    ec_id: ref snapshot_id,
                } if snapshot_id == ec_id => {
                    return self
                        .tombstone_unproven_missing(ec_id, current, checked_current_timestamp())
                        .await;
                }
                // A refreshed read that failed (or any other unusable state)
                // fails closed rather than silently dropping the withdrawal.
                _ => {
                    return EcKvSnapshot::Failed {
                        ec_id: ec_id.to_owned(),
                    };
                }
            };

            let tombstone = KvEntry::tombstone(current_timestamp());
            let Ok((body, meta_str)) = self.serialize_configured_entry(&tombstone) else {
                return EcKvSnapshot::Failed {
                    ec_id: ec_id.to_owned(),
                };
            };
            match self
                .write_entry(
                    ec_id,
                    &body,
                    &meta_str,
                    TOMBSTONE_TTL,
                    EcKvWriteMode::IfGenerationMatch(generation),
                )
                .await
            {
                Ok(EcKvWriteOutcome::Written) => {
                    self.record_withdrawal_completion(ec_id, tombstone.consent.updated)
                        .await;
                    return EcKvSnapshot::Present {
                        ec_id: ec_id.to_owned(),
                        entry: Box::new(tombstone),
                        generation: None,
                    };
                }
                Ok(EcKvWriteOutcome::PreconditionFailed) => {
                    current = self.load_snapshot(ec_id).await;
                }
                Err(err) => {
                    log::warn!(
                        "conditional withdrawal tombstone failed for '{}': {err:?}",
                        log_id(ec_id)
                    );
                    return EcKvSnapshot::Failed {
                        ec_id: ec_id.to_owned(),
                    };
                }
            }
        }

        log::warn!(
            "withdrawal tombstone for '{}': CAS conflict after {MAX_CAS_RETRIES} retries; the \
             identity-graph row may still be live with consent granted",
            log_id(ec_id)
        );
        EcKvSnapshot::Failed {
            ec_id: ec_id.to_owned(),
        }
    }

    /// Resolves a withdrawal whose row read as missing.
    ///
    /// A still-valid completion marker or a confirmed absent root means
    /// there is nothing to withdraw, and a forged cookie must not mint a row. A
    /// key that provably exists is tombstoned unconditionally because no CAS
    /// generation is available after a missed read. Marker-check failure falls
    /// back to that privacy write; root-existence failure leaves withdrawal
    /// unresolved rather than silently dropped.
    async fn tombstone_unproven_missing(
        &self,
        ec_id: &str,
        missing: EcKvSnapshot,
        now: Option<u64>,
    ) -> EcKvSnapshot {
        match self.withdrawal_marker_exists(ec_id, now).await {
            Ok(true) => {
                log::debug!(
                    "withdrawal tombstone for '{}': completion marker already exists",
                    log_id(ec_id)
                );
                return missing;
            }
            Ok(false) => {}
            Err(err) => {
                // Marker failure must not weaken withdrawal. Fall back to the
                // existing root existence check and unconditional privacy write.
                log::warn!(
                    "withdrawal completion marker lookup failed for '{}': {err:?}",
                    log_id(ec_id)
                );
            }
        }

        match self.key_exists_confirmed(ec_id).await {
            Ok(false) => missing,
            Ok(true) => {
                log::warn!(
                    "withdrawal tombstone for '{}': point read missed a row the store still \
                     lists; writing an unconditional tombstone",
                    log_id(ec_id)
                );
                match self.overwrite_withdrawal_tombstone(ec_id).await {
                    Ok(tombstone) => {
                        self.record_withdrawal_completion(ec_id, tombstone.consent.updated)
                            .await;
                        EcKvSnapshot::Present {
                            ec_id: ec_id.to_owned(),
                            entry: Box::new(tombstone),
                            generation: None,
                        }
                    }
                    Err(err) => {
                        log::warn!(
                            "unconditional withdrawal tombstone failed for '{}': {err:?}",
                            log_id(ec_id)
                        );
                        EcKvSnapshot::Failed {
                            ec_id: ec_id.to_owned(),
                        }
                    }
                }
            }
            Err(err) => {
                log::warn!(
                    "withdrawal tombstone for '{}': existence check failed, cannot confirm \
                     absence: {err:?}",
                    log_id(ec_id)
                );
                EcKvSnapshot::Failed {
                    ec_id: ec_id.to_owned(),
                }
            }
        }
    }

    /// Counts the number of keys sharing the same EC hash prefix.
    ///
    /// Uses the platform KV list API with a prefix filter, limited to
    /// [`CLUSTER_LIST_LIMIT`] keys. If the limit is reached, the count
    /// is capped — the exact number beyond the limit is not meaningful
    /// for disambiguation.
    ///
    /// # Errors
    ///
    /// Returns [`TrustedServerError::KvStore`] on store error.
    pub async fn count_hash_prefix_keys(
        &self,
        hash_prefix: &str,
    ) -> Result<u32, Report<TrustedServerError>> {
        // The delimiter makes this a complete IP-hash partition, not a partial
        // prefix. The backend already attaches store context to list failures,
        // so propagate without re-wrapping.
        let partition_prefix = format!("{hash_prefix}.");
        self.store
            .count_keys_with_prefix(&partition_prefix, CLUSTER_LIST_LIMIT)
            .await
    }

    /// Evaluates the cluster size for an EC entry.
    ///
    /// Returns the stored `cluster_size` when it has already been evaluated
    /// for a live entry. Tombstone entries return `None` without store I/O so
    /// their 24-hour withdrawal TTL is not extended. Otherwise, counts the
    /// number of keys sharing the same hash prefix via
    /// [`count_hash_prefix_keys`](Self::count_hash_prefix_keys) and writes the
    /// result back to the entry. The CAS write is best-effort — on conflict
    /// or write failure, the computed value is still returned.
    ///
    /// # Errors
    ///
    /// Returns [`TrustedServerError::KvStore`] on store or list failure.
    pub async fn evaluate_cluster(
        &self,
        ec_id: &str,
        entry: &KvEntry,
        generation: u64,
    ) -> Result<Option<u32>, Report<TrustedServerError>> {
        if !entry.consent.ok {
            log::trace!("evaluate_cluster: skipping tombstone entry");
            return Ok(None);
        }

        if let Some(cluster_size) = entry
            .network
            .as_ref()
            .and_then(|network| network.cluster_size)
        {
            log::trace!("evaluate_cluster: using stored cluster_size");
            return Ok(Some(cluster_size));
        }

        // Compute cluster size via prefix list.
        let hash_prefix = ec_hash(ec_id);
        let cluster_size = self.count_hash_prefix_keys(hash_prefix).await?;

        log::debug!(
            "evaluate_cluster: computed cluster_size={cluster_size} for '{}'",
            log_id(ec_id)
        );

        // Best-effort CAS write-back — update only the cluster size so any
        // future `network` fields are preserved across this lazy write.
        let mut updated_entry = entry.clone();
        let mut network = updated_entry
            .network
            .unwrap_or(KvNetwork { cluster_size: None });
        network.cluster_size = Some(cluster_size);
        updated_entry.network = Some(network);

        let (body, meta_str) = match self.serialize_configured_entry_unless_full(&updated_entry)? {
            SerializedEntry::Fits { body, meta } => (body, meta),
            SerializedEntry::TooLarge(bytes) => {
                // The computed value is still valid; only the cache write
                // is skipped.
                log::warn!(
                    "evaluate_cluster: row for '{}' would be {bytes} bytes \
                         (limit {MAX_ENTRY_BYTES}); cluster_size not stored",
                    log_id(ec_id)
                );
                return Ok(Some(cluster_size));
            }
        };

        match self
            .write_entry(
                ec_id,
                &body,
                &meta_str,
                ENTRY_TTL,
                EcKvWriteMode::IfGenerationMatch(generation),
            )
            .await
        {
            Ok(EcKvWriteOutcome::Written) => {}
            Ok(EcKvWriteOutcome::PreconditionFailed) => {
                log::debug!(
                    "evaluate_cluster: CAS conflict writing cluster_size for '{}', \
                     returning computed value anyway",
                    log_id(ec_id),
                );
            }
            Err(report) => {
                // Log but don't fail — the computed value is still valid.
                log::warn!(
                    "evaluate_cluster: failed to write cluster_size for '{}': {report}",
                    log_id(ec_id)
                );
            }
        }

        Ok(Some(cluster_size))
    }

    /// Hard-deletes the entry and any withdrawal completion marker.
    ///
    /// Reserved for the IAB data deletion framework (deferred). Consent
    /// withdrawal writes a tombstone through `tombstone_existing_from_snapshot`
    /// instead.
    ///
    /// # Errors
    ///
    /// Returns [`TrustedServerError::KvStore`] on store error.
    pub async fn delete(&self, ec_id: &str) -> Result<(), Report<TrustedServerError>> {
        // The backend's delete already attaches store context, so propagate
        // without re-wrapping the same message.
        self.clear_withdrawal_marker(ec_id).await?;
        self.store.delete(ec_id).await
    }
}

#[cfg(test)]
impl KvIdentityGraph {
    /// Test helper: a graph over `store` with the production conditional
    /// update, `EdgeZero`'s `RecordHandle::update`, reading and writing
    /// through `store`.
    pub(crate) fn with_record_update(store: impl EcKvStore + Send + Sync + 'static) -> Self {
        Self::shared_with_record_update(Arc::new(store))
    }

    /// Test helper: [`Self::with_record_update`] over a store the test keeps
    /// a handle to.
    pub(crate) fn shared_with_record_update(store: Arc<dyn EcKvStore + Send + Sync>) -> Self {
        Self::new(super::kv_backend::test_support::RecordBackedEcKv::new(
            store,
        ))
    }

    /// Test helper: a graph whose every store operation fails, mimicking a
    /// missing or unreachable platform store.
    pub(crate) fn failing(store_name: impl Into<String>) -> Self {
        Self::with_record_update(super::kv_backend::test_support::FailingEcKv::new(
            store_name,
        ))
    }

    /// A graph holding `entry` at `ec_id` whose reads succeed and whose
    /// writes all fail.
    pub(crate) async fn write_failing_with(ec_id: &str, entry: &KvEntry) -> Self {
        let store = super::kv_backend::test_support::WriteFailingEcKv::new();
        let (body, meta) = Self::serialize_entry(entry, store.store_name())
            .expect("should serialize the seed row");
        store.seed(ec_id, &body, &meta).await;
        Self::with_record_update(store)
    }

    /// Test helper: a graph backed by an in-memory store with generation
    /// tracking.
    pub(crate) fn in_memory(store_name: impl Into<String>) -> Self {
        Self::with_record_update(super::kv_backend::test_support::InMemoryEcKv::new(
            store_name,
        ))
    }

    /// Test helper: a graph whose first `stale_lookups` point reads report the
    /// key absent while the list API still sees it, mimicking an
    /// eventually-consistent edge data store.
    pub(crate) fn stale_lookup(store_name: impl Into<String>, stale_lookups: u32) -> Self {
        Self::with_record_update(super::kv_backend::test_support::StaleLookupEcKv::new(
            store_name,
            stale_lookups,
            false,
        ))
    }

    /// Test helper: a graph that counts every point read through a shared
    /// counter so tests can prove exactly how many reads a flow performs.
    pub(crate) fn counting(
        store_name: impl Into<String>,
        lookups: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> Self {
        Self::with_record_update(super::kv_backend::test_support::CountingEcKv::new(
            store_name, lookups,
        ))
    }

    /// Test helper: a graph whose point reads always miss and whose list API
    /// errors, so absence can neither be observed nor proved.
    pub(crate) fn unprovable_absence(store_name: impl Into<String>) -> Self {
        Self::with_record_update(super::kv_backend::test_support::StaleLookupEcKv::new(
            store_name,
            u32::MAX,
            true,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ec::checked_current_timestamp;
    use crate::ec::eid_types::{AgentType, EidFields, Expiry, ProviderId, UidValue, UnixSeconds};
    use crate::ec::kv_backend::test_support::{
        ConflictInjectingEcKv, InMemoryEcKv, WriteFailingEcKv,
    };
    use crate::ec::kv_types::{KvEid, KvUid};
    use crate::ec::write_plan::serialized_len;
    use crate::test_support::logging::LogCapture;

    fn auction_body_registry() -> PartnerRegistry {
        let partner = serde_json::from_value(serde_json::json!({
            "name": "Example partner", "source_domain": "ids.example.com", "bidstream_enabled": true
        }))
        .expect("should parse fictional partner");
        PartnerRegistry::from_config(&[partner]).expect("should build partner registry")
    }

    #[tokio::test(flavor = "current_thread")]
    async fn auction_body_commit_never_retries_a_concurrent_withdrawal_or_deletion() {
        let ec_id = snapshot_ec_id();
        let registry = auction_body_registry();
        let updates = [PartnerIdUpdate::new("ids.example.com", "body-uid")];
        for deleted in [false, true] {
            let graph = KvIdentityGraph::in_memory("auction-conflict");
            graph
                .create(&ec_id, &live_entry())
                .await
                .expect("should seed live row");
            let snapshot = graph.load_snapshot(&ec_id).await;
            if deleted {
                graph
                    .delete(&ec_id)
                    .await
                    .expect("should concurrently delete row");
            } else {
                assert_eq!(
                    graph
                        .write_withdrawal_tombstone(&ec_id, drop)
                        .await
                        .expect("should concurrently withdraw consent"),
                    TombstoneOutcome::Written,
                    "should persist the concurrent withdrawal"
                );
            }
            let before = graph
                .get(&ec_id)
                .await
                .expect("should inspect concurrent result");
            let error = graph
                .commit_auction_body(&ec_id, &snapshot, &updates, &registry)
                .await
                .expect_err("should reject stale body update");
            assert!(
                matches!(error.current_context(), KvWriteError::Conflict),
                "should surface the failed conditional write"
            );
            assert_eq!(
                graph.get(&ec_id).await.expect("should inspect final row"),
                before,
                "should preserve concurrent withdrawal or deletion"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn auction_body_commit_refuses_unbound_or_generationless_snapshots() {
        let ec_id = snapshot_ec_id();
        let graph = KvIdentityGraph::in_memory("auction-snapshot");
        graph
            .create(&ec_id, &live_entry())
            .await
            .expect("should seed live row");
        let before = graph.get(&ec_id).await.expect("should inspect initial row");
        let registry = auction_body_registry();
        let updates = [PartnerIdUpdate::new("ids.example.com", "body-uid")];
        for snapshot in [
            EcKvSnapshot::Present {
                ec_id: "another-identity".to_owned(),
                entry: Box::new(live_entry()),
                generation: Some(1),
            },
            EcKvSnapshot::Present {
                ec_id: ec_id.clone(),
                entry: Box::new(live_entry()),
                generation: None,
            },
            EcKvSnapshot::Failed {
                ec_id: ec_id.clone(),
            },
        ] {
            assert!(
                graph
                    .commit_auction_body(&ec_id, &snapshot, &updates, &registry)
                    .await
                    .expect("should skip unsafe snapshot")
                    .is_none(),
                "should refuse an unsafe snapshot without writing"
            );
        }
        assert_eq!(
            graph
                .get(&ec_id)
                .await
                .expect("should inspect unchanged row"),
            before,
            "should leave authoritative row unchanged"
        );
    }

    struct DelayedLocalEcKv {
        inner: InMemoryEcKv,
        lookup_started: std::rc::Rc<std::cell::Cell<bool>>,
        release: std::cell::RefCell<Option<tokio::sync::oneshot::Receiver<()>>>,
    }

    #[async_trait::async_trait(?Send)]
    impl EcKvStore for DelayedLocalEcKv {
        fn store_name(&self) -> &str {
            self.inner.store_name()
        }

        async fn lookup(
            &self,
            key: &str,
        ) -> Result<Option<EcKvLookup>, Report<TrustedServerError>> {
            self.lookup_started.set(true);
            let release = self.release.borrow_mut().take().expect("should read once");
            release
                .await
                .expect("should release lookup from other work");
            self.inner.lookup(key).await
        }

        async fn key_exists(&self, key: &str) -> Result<bool, Report<TrustedServerError>> {
            self.inner.key_exists(key).await
        }

        async fn insert(
            &self,
            key: &str,
            write: EcKvWrite<'_>,
        ) -> Result<EcKvWriteOutcome, Report<TrustedServerError>> {
            self.inner.insert(key, write).await
        }

        async fn list_keys_with_prefix(
            &self,
            prefix: &str,
            limit: u32,
        ) -> Result<Vec<String>, Report<TrustedServerError>> {
            self.inner.list_keys_with_prefix(prefix, limit).await
        }

        async fn delete(&self, key: &str) -> Result<(), Report<TrustedServerError>> {
            self.inner.delete(key).await
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn graph_lookup_yields_to_other_work_with_a_non_send_store() {
        let lookup_started = std::rc::Rc::new(std::cell::Cell::new(false));
        let (release, waiting) = tokio::sync::oneshot::channel();
        let graph = KvIdentityGraph::new(DelayedLocalEcKv {
            inner: InMemoryEcKv::new("local-store"),
            lookup_started: lookup_started.clone(),
            release: std::cell::RefCell::new(Some(waiting)),
        });
        let ec_id = snapshot_ec_id();
        graph
            .create(&ec_id, &live_entry())
            .await
            .expect("should seed row");

        let (entry, ()) = tokio::join!(biased; graph.get(&ec_id), async {
            assert!(
                lookup_started.get(),
                "lookup should suspend before other work"
            );
            release.send(()).expect("should keep lookup pending");
        });
        assert!(
            entry.expect("should read row").is_some(),
            "should read the seeded row after yielding"
        );
    }

    fn snapshot_ec_id() -> String {
        format!("{}.ABC123", "a".repeat(64))
    }

    #[test]
    fn retention_ttls_keep_rows_one_year_and_tombstones_one_day() {
        assert_eq!(
            ENTRY_TTL,
            Duration::from_secs(365 * 24 * 60 * 60),
            "should keep live identity rows for one year"
        );
        assert_eq!(
            TOMBSTONE_TTL,
            Duration::from_secs(24 * 60 * 60),
            "should keep withdrawal tombstones for one day"
        );
    }

    #[test]
    fn write_retries_and_cluster_listing_keep_their_limits() {
        assert_eq!(
            MAX_CAS_RETRIES, 5,
            "should attempt a conflicting write five times"
        );
        assert_eq!(
            CLUSTER_LIST_LIMIT, 100,
            "should list at most 100 keys when sizing a cluster"
        );
    }

    #[test]
    fn deserialize_entry_drops_oversized_ids() {
        let mut entry = KvEntry::tombstone(1000);
        entry.ids.insert(
            "ssp_x".to_owned(),
            crate::ec::kv_types::KvPartnerId::single(
                "x".repeat(crate::ec::kv_types::MAX_STORED_UID_LENGTH + 1),
            ),
        );
        entry.ids.insert(
            "ssp_y".to_owned(),
            crate::ec::kv_types::KvPartnerId::single("kept"),
        );
        let body = serde_json::to_vec(&entry).expect("should serialize oversized entry payload");

        let loaded = KvIdentityGraph::deserialize_entry("test-store", "ec-id", &body)
            .expect("should load an entry holding an oversized ID");

        assert_eq!(
            loaded.ids.keys().collect::<Vec<_>>(),
            vec!["ssp_y"],
            "should drop only the oversized ID"
        );
    }

    #[test]
    fn deserialize_entry_keeps_a_row_with_one_invalid_stored_value() {
        let body = serde_json::json!({
            "v": crate::ec::kv_types::SCHEMA_VERSION,
            "created": 1,
            "consent": { "ok": true, "updated": 1 },
            "geo": { "country": "US" },
            "ids": {
                "ids.example.com": { "uid": "u-1", "eids": [{ "mm": 6, "uids": [
                    { "id": "u-1", "atype": 1, "owner": "example-provider" },
                    { "id": "u-2", "atype": -1 }
                ] }] },
                "broken.example.com": { "uid": 5 },
                "ssp_y": { "uid": "kept" }
            }
        })
        .to_string();

        let loaded = KvIdentityGraph::deserialize_entry("test-store", "ec-id", body.as_bytes())
            .expect("should load a row holding one invalid value per record");

        assert_eq!(
            loaded.ids.keys().collect::<Vec<_>>(),
            vec!["ids.example.com", "ssp_y"],
            "should drop only the unreadable record"
        );
        let provider = &loaded.ids["ids.example.com"];
        assert_eq!(provider.uid, "u-1", "should keep the valid UID");
        assert_eq!(
            provider.eids()[0].uids().len(),
            1,
            "should skip the invalid UID"
        );
        assert_eq!(
            provider.eids()[0].fields().mm,
            None,
            "should read the unknown mm as absent"
        );
    }

    #[test]
    fn deserialize_entry_warning_counts_skipped_uids() {
        let body = serde_json::json!({
            "v": crate::ec::kv_types::SCHEMA_VERSION,
            "created": 1,
            "consent": { "ok": true, "updated": 1 },
            "geo": { "country": "US" },
            "ids": {
                "ids.example.com": { "uid": "u-1", "eids": [{ "uids": [
                    { "id": "u-1", "atype": 1 },
                    { "id": "u-2", "atype": -1 }
                ] }] }
            }
        })
        .to_string();
        let capture = LogCapture::start();

        KvIdentityGraph::deserialize_entry("test-store", "ec-id", body.as_bytes())
            .expect("should load a row with one invalid UID");

        let warnings = capture.take_warnings();
        assert_eq!(warnings.len(), 1, "should log one warning for the read");
        assert!(
            warnings[0].message.contains("1 UIDs"),
            "should count the skipped UID: {}",
            warnings[0].message
        );
    }

    #[test]
    fn deserialize_entry_rejects_unsupported_schema_version() {
        let mut entry = KvEntry::tombstone(1000);
        entry.v = crate::ec::kv_types::SCHEMA_VERSION + 1;
        let body = serde_json::to_vec(&entry).expect("should serialize future-version entry");

        let err = KvIdentityGraph::deserialize_entry("test-store", "ec-id", &body)
            .expect_err("should reject unsupported schema versions");
        assert!(
            matches!(err.current_context(), TrustedServerError::KvStore { message, .. } if message.contains("unsupported KV entry schema version")),
            "should surface schema version validation failures on load"
        );
    }

    #[test]
    fn serialize_entry_rejects_invalid_values() {
        let mut entry = KvEntry::tombstone(1000);
        entry.ids.insert(
            "ssp_x".to_owned(),
            crate::ec::kv_types::KvPartnerId::single(
                "x".repeat(crate::ec::kv_types::MAX_STORED_UID_LENGTH + 1),
            ),
        );

        let err = KvIdentityGraph::serialize_entry(&entry, "test-store")
            .expect_err("should reject invalid entries before writing");
        assert!(
            matches!(err.current_context(), TrustedServerError::KvStore { message, .. } if message.contains("Refusing to serialize invalid KV entry")),
            "should fail closed before serializing invalid KV writes"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn create_refuses_oversized_provider_entry_before_write() {
        let graph = KvIdentityGraph::in_memory("test-store");
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        let uids = (0..40)
            .map(|index| {
                let id = format!("{index:03}{}", "x".repeat(480));
                KvUid::new(
                    UidValue::try_from(id).expect("should build uid"),
                    AgentType::try_from(1).expect("should build atype"),
                    None,
                    Some(ProviderId::new("example-provider")),
                    Expiry::Never,
                )
            })
            .collect();
        let record = crate::ec::kv_types::KvPartnerId::from_eids(
            vec![KvEid::new(EidFields::default(), uids)],
            UnixSeconds::new(0),
        )
        .expect("should build record");
        let mut entry = live_entry();
        entry.ids.insert("ids.example.com".to_owned(), record);
        assert!(
            entry.validate().is_ok(),
            "should be a valid entry apart from its size"
        );

        let err = graph
            .create(&ec_id, &entry)
            .await
            .expect_err("should refuse oversized entry");

        assert!(
            matches!(err.current_context(), TrustedServerError::KvStore { message, .. } if message.contains("Refusing to write KV entry")),
            "should report the size limit"
        );
        assert!(
            graph
                .get(&ec_id)
                .await
                .expect("should read store")
                .is_none(),
            "should not write the oversized entry"
        );
    }

    fn live_entry() -> KvEntry {
        let mut entry = KvEntry::tombstone(1000);
        entry.consent.ok = true;
        entry
    }

    fn concurrent_live_entry() -> KvEntry {
        let mut entry = live_entry();
        entry.ids.insert(
            "concurrent.example.com".to_owned(),
            crate::ec::kv_types::KvPartnerId::single("concurrent-uid".to_owned()),
        );
        entry
    }

    // -----------------------------------------------------------------------
    // CAS-conflict injection tests
    // -----------------------------------------------------------------------

    #[tokio::test(flavor = "current_thread")]
    async fn create_or_revive_handles_conflicts_and_concurrent_revival() {
        for (case, store, revived) in [
            (
                "two conflicts then success",
                ConflictInjectingEcKv::new(2),
                true,
            ),
            // More conflicts than MAX_CAS_RETRIES, so only the concurrent-revive
            // short-circuit on re-read can succeed.
            (
                "another writer already revived",
                ConflictInjectingEcKv::racing(MAX_CAS_RETRIES + 1, |entry| *entry = live_entry()),
                true,
            ),
            (
                "conflicts exhaust attempts",
                ConflictInjectingEcKv::new(MAX_CAS_RETRIES + 1),
                false,
            ),
        ] {
            store.seed("ec-1", &KvEntry::tombstone(1000)).await;
            let graph = KvIdentityGraph::new(store);

            let outcome = graph.create_or_revive("ec-1", &live_entry()).await;

            assert_eq!(
                outcome.is_ok(),
                revived,
                "{case}: should report success only for revival: {outcome:?}"
            );
            if let Err(error) = outcome {
                assert!(
                    matches!(error.current_context(), TrustedServerError::KvStore { message, .. }
                    if message.contains("CAS conflict after")),
                    "{case}: should report exhausted CAS retries"
                );
            }
            let (entry, _) = graph
                .get("ec-1")
                .await
                .expect("should read original key")
                .expect("should keep key");
            assert_eq!(
                entry.consent.ok, revived,
                "{case}: should persist the correct consent state"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn create_or_revive_marks_each_revival_with_a_new_marker() {
        // Arrange: the same entry revives the key twice.
        let graph = KvIdentityGraph::in_memory("revival_marker");
        graph
            .create("ec-1", &KvEntry::tombstone(1000))
            .await
            .expect("should seed tombstone");
        let mut markers = Vec::new();

        // Act
        for round in 0..2 {
            if round > 0 {
                graph
                    .overwrite_withdrawal_tombstone("ec-1")
                    .await
                    .expect("should withdraw the revived row");
            }
            graph
                .create_or_revive("ec-1", &live_entry())
                .await
                .expect("should revive tombstone");
            let (entry, _) = graph
                .get("ec-1")
                .await
                .expect("should read entry")
                .expect("entry should exist");
            markers.push(entry.consent.revival);
        }

        // Assert
        assert!(
            markers.iter().all(Option::is_some),
            "should mark every revived row"
        );
        assert_ne!(
            markers[0], markers[1],
            "should give each revival a different marker"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn evaluate_cluster_skips_store_for_cached_value_or_tombstone() {
        let graph = KvIdentityGraph::failing("unavailable-store");
        let key = snapshot_ec_id();
        let mut live = live_entry();
        live.network = Some(KvNetwork {
            cluster_size: Some(5),
        });
        for (case, entry, expected) in [
            ("known cluster size", live, Some(5)),
            ("tombstone", KvEntry::tombstone(1000), None),
        ] {
            let cluster = graph
                .evaluate_cluster(&key, &entry, 0)
                .await
                .expect("should not touch store");
            assert_eq!(
                cluster, expected,
                "{case}: should answer without a store call"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn create_then_get_roundtrips_body_and_metadata() {
        for (case, entry) in [
            ("live", live_entry()),
            ("tombstone", KvEntry::tombstone(1000)),
        ] {
            let graph = KvIdentityGraph::in_memory("test_store");
            let key = snapshot_ec_id();

            graph
                .create(&key, &entry)
                .await
                .expect("should write entry");
            let (loaded, generation) = graph
                .get(&key)
                .await
                .expect("should read entry")
                .expect("should have entry");
            let raw = graph
                .lookup_raw(&key)
                .await
                .expect("should read stored metadata")
                .expect("should have raw entry");
            let metadata = raw.metadata.expect("should store metadata");
            let meta: KvMetadata =
                serde_json::from_slice(&metadata).expect("should decode stored metadata");

            assert_eq!(loaded, entry, "{case}: should preserve stored entry body");
            assert!(generation > 0, "{case}: should expose a generation");
            assert_eq!(
                meta,
                KvMetadata::from_entry(&entry),
                "{case}: should preserve stored metadata"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn create_rejects_existing_key() {
        let kv = KvIdentityGraph::in_memory("test_store");
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        let entry = live_entry();

        kv.create(&ec_id, &entry)
            .await
            .expect("should create new entry");
        let err = kv
            .create(&ec_id, &entry)
            .await
            .expect_err("should reject duplicate create");
        assert!(
            matches!(err.current_context(), TrustedServerError::KvStore { message, .. } if message.contains("already exists")),
            "should report duplicate key"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn create_or_revive_revives_tombstone() {
        let kv = KvIdentityGraph::in_memory("test_store");
        let ec_id = format!("{}.ABC123", "a".repeat(64));

        kv.create(&ec_id, &KvEntry::tombstone(1000))
            .await
            .expect("should create tombstone");
        kv.create_or_revive(&ec_id, &live_entry())
            .await
            .expect("should revive tombstone");

        let (loaded, _) = kv
            .get(&ec_id)
            .await
            .expect("should read entry back")
            .expect("should find revived entry");
        assert!(loaded.consent.ok, "should be live after revive");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn create_or_revive_fresh_entry_does_not_access_marker_store() {
        let operations = Arc::new(RecordedEcKvOperations::default());
        let kv = KvIdentityGraph::new(RecordingEcKv::with_marker_failures(
            Arc::clone(&operations),
            0,
        ));
        let ec_id = format!("{}.ABC123", "a".repeat(64));

        kv.create_or_revive(&ec_id, &live_entry())
            .await
            .expect("should create without reading withdrawal markers");

        assert_eq!(
            operations.list_count(),
            0,
            "fresh create should not list withdrawal markers"
        );
        assert_eq!(
            operations.inserts().len(),
            1,
            "fresh create should only insert the live root"
        );
        assert!(
            kv.get(&ec_id)
                .await
                .expect("should read entry")
                .is_some_and(|(entry, _)| entry.consent.ok),
            "fresh create should persist a live entry"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn withdrawal_marker_validity_requires_a_usable_clock_before_expiry() {
        let graph = KvIdentityGraph::in_memory("test_store");
        let ec_id = snapshot_ec_id();
        graph
            .write_withdrawal_marker(&ec_id, 1000)
            .await
            .expect("should seed marker");
        let valid_until = 1000 + TOMBSTONE_TTL.as_secs();

        for (now, expected) in [
            (Some(valid_until - 1), true),
            (Some(valid_until), false),
            (Some(valid_until + 1), false),
            (None, false),
        ] {
            assert_eq!(
                graph
                    .withdrawal_marker_exists(&ec_id, now)
                    .await
                    .expect("should check marker validity"),
                expected,
                "marker validity should honor clock availability and exclusive expiry at {now:?}"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn withdrawal_marker_existence_rejects_malformed_expiry_suffix() {
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        let marker_key = KvIdentityGraph::withdrawal_marker_key(
            &ec_id,
            current_timestamp() + TOMBSTONE_TTL.as_secs(),
        );
        let longer_key = format!("{marker_key}-longer");
        let store = InMemoryEcKv::new("test_store");
        store
            .insert(
                &longer_key,
                EcKvWrite {
                    body: "1",
                    metadata: "{}",
                    ttl: TOMBSTONE_TTL,
                    mode: EcKvWriteMode::Add,
                },
            )
            .await
            .expect("should seed longer marker key");
        let kv = KvIdentityGraph::new(store);

        assert!(
            !kv.withdrawal_marker_exists(&ec_id, checked_current_timestamp())
                .await
                .expect("should validate withdrawal marker expiry"),
            "a malformed expiry suffix must not prove withdrawal completion"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn clear_absent_withdrawal_marker_lists_once_without_delete() {
        let operations = Arc::new(RecordedEcKvOperations::default());
        let kv = KvIdentityGraph::new(RecordingEcKv::new(Arc::clone(&operations)));
        let ec_id = snapshot_ec_id();

        kv.clear_withdrawal_marker(&ec_id)
            .await
            .expect("should accept an absent marker");

        assert_eq!(
            operations.list_count(),
            1,
            "absent marker guard should list once"
        );
        assert_eq!(
            operations.delete_count(),
            0,
            "absent marker guard should avoid a delete"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn writing_an_existing_withdrawal_marker_is_idempotent() {
        let operations = Arc::new(RecordedEcKvOperations::default());
        let kv = KvIdentityGraph::new(RecordingEcKv::new(Arc::clone(&operations)));
        let ec_id = snapshot_ec_id();
        let updated = current_timestamp();

        kv.write_withdrawal_marker(&ec_id, updated)
            .await
            .expect("should write first completion marker");
        kv.write_withdrawal_marker(&ec_id, updated)
            .await
            .expect("should accept completion marker add collision");

        assert_eq!(
            operations.inserts(),
            vec![
                RecordedEcKvInsert {
                    mode: EcKvWriteMode::Add,
                    ttl: TOMBSTONE_TTL,
                },
                RecordedEcKvInsert {
                    mode: EcKvWriteMode::Add,
                    ttl: TOMBSTONE_TTL,
                },
            ],
            "both marker add attempts should reach the store"
        );
        assert!(
            kv.withdrawal_marker_exists(&ec_id, checked_current_timestamp())
                .await
                .expect("should read completion marker"),
            "completion marker should remain valid"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn marker_list_saturation_blocks_revival_and_hard_delete_before_mutation() {
        let operations = Arc::new(RecordedEcKvOperations::default());
        let graph = KvIdentityGraph::new(RecordingEcKv::new(Arc::clone(&operations)));
        let ec_id = snapshot_ec_id();
        graph
            .create(&ec_id, &KvEntry::tombstone(current_timestamp()))
            .await
            .expect("should seed tombstone");
        let first_valid_until = current_timestamp() + TOMBSTONE_TTL.as_secs();
        for offset in 0..WITHDRAWAL_MARKER_LIST_LIMIT {
            let marker_key = KvIdentityGraph::withdrawal_marker_key(
                &ec_id,
                first_valid_until + u64::from(offset),
            );
            graph
                .store
                .insert(
                    &marker_key,
                    EcKvWrite {
                        body: "1",
                        metadata: "{}",
                        ttl: TOMBSTONE_TTL,
                        mode: EcKvWriteMode::Add,
                    },
                )
                .await
                .expect("should seed completion marker");
        }
        operations.reset();

        let result = graph.create_or_revive(&ec_id, &live_entry()).await;

        assert!(
            result.is_err(),
            "revival should fail when marker cleanup cannot prove the prefix is exhausted"
        );
        let (stored, _) = graph
            .get(&ec_id)
            .await
            .expect("should read root")
            .expect("should retain root");
        assert!(!stored.consent.ok, "root should remain tombstoned");
        assert_eq!(
            operations.delete_count(),
            0,
            "saturated marker cleanup should not make partial progress"
        );

        operations.reset();
        let delete_result = graph.delete(&ec_id).await;

        assert!(
            delete_result.is_err(),
            "hard deletion should fail when marker cleanup cannot prove the prefix is exhausted"
        );
        let (stored, _) = graph
            .get(&ec_id)
            .await
            .expect("should read root after rejected hard delete")
            .expect("should retain the root after a rejected hard delete");
        assert!(
            !stored.consent.ok,
            "rejected hard delete should leave the tombstoned root in place"
        );
        assert_eq!(
            operations.delete_count(),
            0,
            "hard deletion should not remove the root before saturated marker cleanup fails"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn partner_upsert_preserves_row_boundaries_and_retries_conflict() {
        let mut full = live_entry();
        let uid = "u".repeat(500);
        let mut partner = 0;
        while serde_json::to_string(&full)
            .expect("should serialize full")
            .len()
            < MAX_ENTRY_BYTES - 600
        {
            full.ids.insert(
                format!("ssp{partner}.example.com"),
                crate::ec::kv_types::KvPartnerId::single(uid.clone()),
            );
            partner += 1;
        }

        full.retry_after
            .insert(ProviderId::new("example-provider"), 6000);

        let ec_id = snapshot_ec_id();
        for (case, entry, conflict, source, uid, expected) in [
            (
                "live",
                Some(live_entry()),
                false,
                "ssp_x",
                "uid-1",
                UpsertResult::Written,
            ),
            (
                "retry one conflict",
                Some(live_entry()),
                true,
                "ssp_x",
                "uid-1",
                UpsertResult::Written,
            ),
            (
                "absent row",
                None,
                false,
                "ssp_x",
                "uid-1",
                UpsertResult::NotFound,
            ),
            (
                "withdrawn row",
                Some(KvEntry::tombstone(1000)),
                false,
                "ssp_x",
                "uid-1",
                UpsertResult::ConsentWithdrawn,
            ),
            (
                "full row",
                Some(full),
                false,
                "full.example.com",
                uid.as_str(),
                UpsertResult::RowFull,
            ),
        ] {
            let graph = if conflict {
                KvIdentityGraph::new(ConflictInjectingEcKv::new(1))
            } else {
                KvIdentityGraph::in_memory("test_store")
            };
            if let Some(entry) = &entry {
                graph.create(&ec_id, entry).await.expect("should seed row");
            }

            let result = graph
                .upsert_partner_id_if_exists(&ec_id, source, uid, &[], &ConsentConfig::default())
                .await
                .expect("should report outcome");

            assert_eq!(result, expected, "{case}: should report upsert result");
            let persisted = graph
                .get(&ec_id)
                .await
                .expect("should read store")
                .map(|(entry, _)| entry);
            if expected == UpsertResult::Written {
                assert_eq!(
                    persisted
                        .as_ref()
                        .and_then(|entry| entry.ids.get(source))
                        .map(|record| record.uid.as_str()),
                    Some(uid),
                    "{case}: should persist requested UID"
                );
                let again = graph
                    .upsert_partner_id_if_exists(
                        &ec_id,
                        source,
                        uid,
                        &[],
                        &ConsentConfig::default(),
                    )
                    .await
                    .expect("should detect identical UID");
                assert_eq!(
                    again,
                    UpsertResult::Unchanged,
                    "{case}: should not write identical UID"
                );
            } else {
                assert_eq!(
                    persisted, entry,
                    "{case}: should not create or change the row"
                );
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn general_partner_upsert_replaces_an_expired_matching_uid() {
        // Arrange
        let graph = KvIdentityGraph::in_memory("expired-upsert");
        let ec_id = snapshot_ec_id();
        let source = "ids.example.com";
        let mut row = serde_json::to_value(KvEntry::minimal(source, "matching-uid", 1000))
            .expect("should encode row");
        row["ids"][source]["eids"] = serde_json::json!([{"uids": [
            {"id": "matching-uid", "atype": 1, "owner": "example-provider", "exp": 2000}
        ]}]);
        let row = serde_json::from_value(row).expect("should decode row");
        graph.create(&ec_id, &row).await.expect("should seed row");

        // Act
        graph
            .upsert_partner_id(&ec_id, source, "matching-uid")
            .await
            .expect("should accept upsert");

        // Assert
        let (stored, _) = graph
            .get(&ec_id)
            .await
            .expect("should read")
            .expect("should have row");
        assert_eq!(
            stored.ids[source],
            crate::ec::kv_types::KvPartnerId::single("matching-uid"),
            "should replace an expired matching UID with a live single-UID mapping"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn upsert_partner_id_if_exists_sets_retry_memory_aside_for_an_id_that_fits_without_it() {
        // Arrange: the partner ID fills the row exactly once its retry memory
        // is set aside.
        let kv = KvIdentityGraph::in_memory("test_store");
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        let uid = "u".repeat(500);
        let mut with_id = live_entry();
        with_id.ids.insert(
            "batch.example.com".to_owned(),
            crate::ec::kv_types::KvPartnerId::single(uid.clone()),
        );
        let pad = MAX_ENTRY_BYTES - serialized_len(&with_id);
        let mut entry = live_entry();
        entry.geo.country.push_str(&"d".repeat(pad));
        entry
            .retry_after
            .insert(ProviderId::new("example-provider"), 6000);
        kv.create(&ec_id, &entry)
            .await
            .expect("should create a row that fits with its deadline");

        // Act
        let result = kv
            .upsert_partner_id_if_exists(
                &ec_id,
                "batch.example.com",
                &uid,
                &[],
                &ConsentConfig::default(),
            )
            .await
            .expect("should write the partner ID");

        // Assert
        assert_eq!(
            result,
            UpsertResult::Written,
            "should not let retry memory refuse a partner ID that fits without it"
        );
        let (stored, _) = kv
            .get(&ec_id)
            .await
            .expect("should read the row")
            .expect("should keep the row");
        assert_eq!(
            stored
                .ids
                .get("batch.example.com")
                .map(|record| &record.uid),
            Some(&uid),
            "should store the partner ID"
        );
        assert!(
            stored.retry_after.is_empty(),
            "should drop the retry memory that no longer fits"
        );
        assert_eq!(
            serialized_len(&stored),
            MAX_ENTRY_BYTES,
            "should fill the row exactly"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn upsert_partner_id_if_exists_refuses_a_vendor_the_stored_consent_refuses() {
        // Arrange: two live rows, created with TCF Purposes 1 and 4, that
        // differ only in vendor 7's consent bit.
        let kv = KvIdentityGraph::in_memory("test_store");
        let vendor = NonZeroU16::new(7).expect("should be nonzero");
        let refused_id = format!("{}.ABC123", "a".repeat(64));
        let granted_id = format!("{}.ABC123", "b".repeat(64));
        for (ec_id, vendors) in [(&refused_id, vec![3]), (&granted_id, vec![3, 7])] {
            let mut entry = live_entry();
            entry.consent.tcf = Some(crate::test_support::tests::encode_tc_string(
                &[1, 4],
                &vendors,
            ));
            kv.create(ec_id, &entry).await.expect("should create row");
        }

        // Act
        let refused = kv
            .upsert_partner_id_if_exists(
                &refused_id,
                "ssp_x",
                "uid-1",
                &[vendor],
                &ConsentConfig::default(),
            )
            .await
            .expect("should read the refusing row");
        let granted = kv
            .upsert_partner_id_if_exists(
                &granted_id,
                "ssp_x",
                "uid-1",
                &[vendor],
                &ConsentConfig::default(),
            )
            .await
            .expect("should write the granting row");

        // Assert
        assert_eq!(
            refused,
            UpsertResult::VendorConsentDenied,
            "should refuse a write the stored vendor consent withholds"
        );
        assert_eq!(
            granted,
            UpsertResult::Written,
            "should write with vendor consent"
        );
        let (stored, _) = kv
            .get(&refused_id)
            .await
            .expect("should read refusing row")
            .expect("should keep refusing row");
        assert!(
            !stored.ids.contains_key("ssp_x"),
            "should leave the refusing row unchanged"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn upsert_partner_id_if_exists_reads_the_stored_gpp_sections() {
        // Arrange: two rows store the same GPP string, whose EU TCF section
        // refuses vendor 7, next to a US section. Only one row's CMP declared
        // the EU TCF section applicable.
        let kv = KvIdentityGraph::in_memory("test_store");
        let vendor = NonZeroU16::new(7).expect("should be nonzero");
        let refused_section = crate::test_support::tests::encode_tc_string(&[1, 4], &[3]);
        let gpp = crate::consent::gpp::tests::gpp_with_sections(&[
            (2, refused_section.as_str()),
            (7, "BVQqAAAAAgA.QA"),
        ]);
        let us_only_id = format!("{}.ABC123", "c".repeat(64));
        let eu_tcf_id = format!("{}.ABC123", "d".repeat(64));
        for (ec_id, sections) in [(&us_only_id, vec![7]), (&eu_tcf_id, vec![2])] {
            let mut entry = live_entry();
            entry.consent.gpp = Some(gpp.clone());
            entry.consent.gpp_sid = Some(sections);
            kv.create(ec_id, &entry).await.expect("should create row");
        }

        // Act
        let mut results = Vec::new();
        for ec_id in [&us_only_id, &eu_tcf_id] {
            results.push(
                kv.upsert_partner_id_if_exists(
                    ec_id,
                    "ssp_x",
                    "uid-1",
                    &[vendor],
                    &ConsentConfig::default(),
                )
                .await
                .expect("should read the row"),
            );
        }

        // Assert
        assert_eq!(
            results,
            [UpsertResult::Written, UpsertResult::VendorConsentDenied],
            "should apply the EU TCF section only where the stored sections declare it"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn write_withdrawal_tombstone_overwrites_live_entry() {
        let kv = KvIdentityGraph::in_memory("test_store");
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        kv.create(&ec_id, &live_entry())
            .await
            .expect("should create");

        assert_eq!(
            kv.write_withdrawal_tombstone(&ec_id, drop)
                .await
                .expect("should write tombstone"),
            TombstoneOutcome::Written,
            "should tombstone an identity the store holds"
        );

        let (loaded, _) = kv
            .get(&ec_id)
            .await
            .expect("should read entry back")
            .expect("should find tombstone entry");
        assert!(!loaded.consent.ok, "should be withdrawn after tombstone");
    }

    // -----------------------------------------------------------------------
    // Snapshot-aware mutation stores and tests
    // -----------------------------------------------------------------------

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct RecordedEcKvInsert {
        mode: EcKvWriteMode,
        ttl: Duration,
    }

    #[derive(Default)]
    struct RecordedEcKvOperations {
        lookups: std::sync::atomic::AtomicUsize,
        exact_checks: std::sync::atomic::AtomicUsize,
        inserts: std::sync::Mutex<Vec<RecordedEcKvInsert>>,
        lists: std::sync::atomic::AtomicUsize,
        deletes: std::sync::atomic::AtomicUsize,
    }

    impl RecordedEcKvOperations {
        fn reset(&self) {
            self.lookups.store(0, std::sync::atomic::Ordering::Relaxed);
            self.exact_checks
                .store(0, std::sync::atomic::Ordering::Relaxed);
            self.inserts
                .lock()
                .expect("should lock recorded inserts")
                .clear();
            self.lists.store(0, std::sync::atomic::Ordering::Relaxed);
            self.deletes.store(0, std::sync::atomic::Ordering::Relaxed);
        }

        fn lookup_count(&self) -> usize {
            self.lookups.load(std::sync::atomic::Ordering::Relaxed)
        }

        fn operation_count(&self) -> usize {
            self.lookup_count()
                + self.exact_check_count()
                + self.inserts().len()
                + self.list_count()
                + self.delete_count()
        }

        fn exact_check_count(&self) -> usize {
            self.exact_checks.load(std::sync::atomic::Ordering::Relaxed)
        }

        fn list_count(&self) -> usize {
            self.lists.load(std::sync::atomic::Ordering::Relaxed)
        }

        fn delete_count(&self) -> usize {
            self.deletes.load(std::sync::atomic::Ordering::Relaxed)
        }

        fn inserts(&self) -> Vec<RecordedEcKvInsert> {
            self.inserts
                .lock()
                .expect("should lock recorded inserts")
                .clone()
        }
    }

    /// In-memory store that records operations and can inject focused failures.
    struct RecordingEcKv {
        inner: InMemoryEcKv,
        operations: Arc<RecordedEcKvOperations>,
        stale_lookups_remaining: std::sync::Mutex<u32>,
        lag_live_entries: bool,
        marker_operations_fail: bool,
        root_check_fails: bool,
        marker_delete_failure_removes_key: Option<bool>,
    }

    impl RecordingEcKv {
        fn new(operations: Arc<RecordedEcKvOperations>) -> Self {
            Self::with_stale_lookups(operations, 0)
        }

        fn with_stale_lookups(operations: Arc<RecordedEcKvOperations>, stale_lookups: u32) -> Self {
            Self {
                inner: InMemoryEcKv::new("recording-store"),
                operations,
                stale_lookups_remaining: std::sync::Mutex::new(stale_lookups),
                lag_live_entries: false,
                marker_operations_fail: false,
                root_check_fails: false,
                marker_delete_failure_removes_key: None,
            }
        }

        fn with_lagging_live_lookups(operations: Arc<RecordedEcKvOperations>) -> Self {
            Self {
                lag_live_entries: true,
                ..Self::new(operations)
            }
        }

        fn with_marker_failures(
            operations: Arc<RecordedEcKvOperations>,
            stale_lookups: u32,
        ) -> Self {
            Self {
                marker_operations_fail: true,
                ..Self::with_stale_lookups(operations, stale_lookups)
            }
        }

        async fn completed_with_root_check_failure(
            operations: Arc<RecordedEcKvOperations>,
            ec_id: &str,
        ) -> Self {
            let store = Self {
                root_check_fails: true,
                stale_lookups_remaining: std::sync::Mutex::new(u32::MAX),
                ..Self::new(operations)
            };
            let tombstone = KvEntry::tombstone(current_timestamp());
            let (body, metadata) =
                KvIdentityGraph::serialize_entry(&tombstone, store.inner.store_name())
                    .expect("should serialize tombstone");
            store
                .inner
                .insert(
                    ec_id,
                    EcKvWrite {
                        body: &body,
                        metadata: &metadata,
                        ttl: TOMBSTONE_TTL,
                        mode: EcKvWriteMode::Add,
                    },
                )
                .await
                .expect("should seed tombstone");
            store
                .inner
                .insert(
                    &KvIdentityGraph::withdrawal_marker_key(
                        ec_id,
                        tombstone.consent.updated + TOMBSTONE_TTL.as_secs(),
                    ),
                    EcKvWrite {
                        body: "1",
                        metadata: "{}",
                        ttl: TOMBSTONE_TTL,
                        mode: EcKvWriteMode::Add,
                    },
                )
                .await
                .expect("should seed completion marker");
            store
        }

        fn with_marker_delete_failure(
            operations: Arc<RecordedEcKvOperations>,
            remove_before_error: bool,
        ) -> Self {
            Self {
                marker_delete_failure_removes_key: Some(remove_before_error),
                ..Self::new(operations)
            }
        }

        fn marker_error(&self, operation: &str) -> Report<TrustedServerError> {
            Report::new(TrustedServerError::KvStore {
                store_name: self.inner.store_name().to_owned(),
                message: format!("completion marker {operation} failed"),
            })
        }

        fn root_check_error(&self) -> Report<TrustedServerError> {
            Report::new(TrustedServerError::KvStore {
                store_name: self.inner.store_name().to_owned(),
                message: "root existence check failed".to_owned(),
            })
        }
    }

    #[async_trait::async_trait(?Send)]
    impl EcKvStore for RecordingEcKv {
        fn store_name(&self) -> &str {
            self.inner.store_name()
        }

        async fn lookup(
            &self,
            key: &str,
        ) -> Result<Option<EcKvLookup>, Report<TrustedServerError>> {
            self.operations
                .lookups
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            {
                let mut stale_lookups = self
                    .stale_lookups_remaining
                    .lock()
                    .expect("should lock stale lookup counter");
                if *stale_lookups > 0 {
                    *stale_lookups -= 1;
                    return Ok(None);
                }
            }
            let found = self.inner.lookup(key).await?;
            if self.lag_live_entries
                && found.as_ref().is_some_and(|entry| {
                    serde_json::from_slice::<KvEntry>(&entry.body)
                        .expect("should decode test entry")
                        .consent
                        .ok
                })
            {
                return Ok(None);
            }
            Ok(found)
        }

        async fn key_exists(&self, key: &str) -> Result<bool, Report<TrustedServerError>> {
            self.operations
                .exact_checks
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if !key.starts_with(WITHDRAWAL_MARKER_PREFIX) && self.root_check_fails {
                return Err(self.root_check_error());
            }
            self.inner.key_exists(key).await
        }

        async fn insert(
            &self,
            key: &str,
            write: EcKvWrite<'_>,
        ) -> Result<EcKvWriteOutcome, Report<TrustedServerError>> {
            self.operations
                .inserts
                .lock()
                .expect("should lock recorded inserts")
                .push(RecordedEcKvInsert {
                    mode: write.mode,
                    ttl: write.ttl,
                });
            if key.starts_with(WITHDRAWAL_MARKER_PREFIX) && self.marker_operations_fail {
                return Err(self.marker_error("write"));
            }
            self.inner.insert(key, write).await
        }

        async fn list_keys_with_prefix(
            &self,
            prefix: &str,
            limit: u32,
        ) -> Result<Vec<String>, Report<TrustedServerError>> {
            self.operations
                .lists
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if prefix.starts_with(WITHDRAWAL_MARKER_PREFIX) && self.marker_operations_fail {
                return Err(self.marker_error("lookup"));
            }
            self.inner.list_keys_with_prefix(prefix, limit).await
        }

        async fn delete(&self, key: &str) -> Result<(), Report<TrustedServerError>> {
            self.operations
                .deletes
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if key.starts_with(WITHDRAWAL_MARKER_PREFIX)
                && let Some(remove_before_error) = self.marker_delete_failure_removes_key
            {
                if remove_before_error {
                    self.inner.delete(key).await?;
                }
                return Err(self.marker_error("delete"));
            }
            self.inner.delete(key).await
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn upsert_partner_id_rejects_tombstone() {
        let graph = KvIdentityGraph::in_memory("test-store");
        let ec_id = snapshot_ec_id();
        graph
            .create(&ec_id, &KvEntry::tombstone(1_000))
            .await
            .expect("should seed tombstone");

        let result = graph
            .upsert_partner_id(&ec_id, "ssp.example.com", "uid-1")
            .await;

        assert!(result.is_err(), "public upsert should reject a tombstone");
        let (stored, _) = graph
            .get(&ec_id)
            .await
            .expect("should read store")
            .expect("should preserve tombstone");
        assert!(!stored.consent.ok, "entry should remain withdrawn");
        assert!(
            stored.ids.is_empty(),
            "upsert should not repopulate partner IDs"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confirmed_existence_distinguishes_exact_keys_from_lag_and_prefix_matches() {
        let ec_id = snapshot_ec_id();
        let sibling = format!("{}.ZZZ999", "a".repeat(64));
        let longer = format!("{ec_id}trailing");
        for (case, seed, stale, held, withdraw) in [
            (
                "first point read misses a live row",
                Some(ec_id.as_str()),
                true,
                true,
                false,
            ),
            (
                "normal exact match",
                Some(ec_id.as_str()),
                false,
                true,
                false,
            ),
            ("empty store", None, false, false, false),
            (
                "different suffix under same hash",
                Some(sibling.as_str()),
                false,
                false,
                false,
            ),
            // The identity itself was never issued, so a check that matched by
            // prefix would report it as held and tombstone it.
            (
                "longer key with same prefix",
                Some(longer.as_str()),
                false,
                false,
                true,
            ),
        ] {
            let graph = if stale {
                KvIdentityGraph::stale_lookup("stale-store", 1)
            } else {
                KvIdentityGraph::in_memory("test_store")
            };
            if let Some(key) = seed {
                graph
                    .create(key, &live_entry())
                    .await
                    .expect("should seed live key");
            }
            if stale {
                assert!(
                    graph
                        .get(&ec_id)
                        .await
                        .expect("should read store")
                        .is_none(),
                    "{case}: should model an initial stale miss"
                );
            }

            assert_eq!(
                graph
                    .key_exists_confirmed(&ec_id)
                    .await
                    .expect("should list store"),
                held,
                "{case}: should confirm only exact keys"
            );
            if withdraw {
                assert_eq!(
                    graph
                        .write_withdrawal_tombstone(&ec_id, drop)
                        .await
                        .expect("should resolve withdrawal"),
                    TombstoneOutcome::UnknownIdentity,
                    "{case}: should not tombstone an unheld ID"
                );
                assert!(
                    graph
                        .get(&ec_id)
                        .await
                        .expect("should read store")
                        .is_none(),
                    "{case}: should not create a row via a prefix match"
                );
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_store_error_never_carries_the_whole_identifier() {
        // Every message in this module goes through `log_id`, so a report that
        // reaches a log cannot disclose the identifier it is about.
        let kv = KvIdentityGraph::failing("test_store");
        let ec_id = format!("{}.ABC123", "a".repeat(64));

        let report = kv
            .create(&ec_id, &live_entry())
            .await
            .expect_err("the failing store should error");

        let rendered = format!("{report:?}");
        assert!(
            !rendered.contains(&ec_id),
            "a store error must not disclose the identifier: {rendered}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_locally_built_error_never_carries_the_whole_identifier() {
        // The injected-failure case above covers errors the backend produces.
        // These are built in this module from the identifier itself, on every
        // path a request can reach: a duplicate create, single upserts naming a
        // key the store does not hold or has withdrawn, and the CAS-exhaustion
        // terminal errors.
        let kv = KvIdentityGraph::in_memory("test_store");
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        kv.create(&ec_id, &live_entry())
            .await
            .expect("should create");

        let duplicate = kv
            .create(&ec_id, &live_entry())
            .await
            .expect_err("a second create should be refused");
        let missing = kv
            .upsert_partner_id(&format!("{}.ZZZ999", "b".repeat(64)), "partner", "uid")
            .await
            .expect_err("an upsert on a missing key should be refused");
        let withdrawn = {
            assert_eq!(
                kv.write_withdrawal_tombstone(&ec_id, drop)
                    .await
                    .expect("should tombstone"),
                TombstoneOutcome::Written,
                "should tombstone the seeded identity"
            );
            kv.upsert_partner_id(&ec_id, "partner", "uid")
                .await
                .expect_err("an upsert on a withdrawn key should be refused")
        };

        // The remaining CAS-exhaustion paths build their message the same way,
        // and a store that never lets a write land is the only way to reach them.
        let cas_revive = {
            let store = ConflictInjectingEcKv::new(MAX_CAS_RETRIES + 1);
            store.seed(&ec_id, &KvEntry::tombstone(1000)).await;
            KvIdentityGraph::new(store)
                .create_or_revive(&ec_id, &live_entry())
                .await
                .expect_err("should exhaust CAS retries")
        };
        let cas_upsert = {
            let store = ConflictInjectingEcKv::new(MAX_CAS_RETRIES + 1);
            store.seed(&ec_id, &live_entry()).await;
            KvIdentityGraph::new(store)
                .upsert_partner_id(&ec_id, "partner", "uid")
                .await
                .expect_err("should exhaust CAS retries")
        };
        let cas_if_exists = {
            let store = ConflictInjectingEcKv::new(MAX_CAS_RETRIES + 1);
            store.seed(&ec_id, &live_entry()).await;
            KvIdentityGraph::new(store)
                .upsert_partner_id_if_exists(
                    &ec_id,
                    "partner",
                    "uid",
                    &[],
                    &ConsentConfig::default(),
                )
                .await
                .expect_err("should exhaust CAS retries")
        };

        for (label, report) in [
            ("duplicate create", duplicate),
            ("missing key", missing),
            ("withdrawn key", withdrawn),
            ("CAS exhaustion reviving", cas_revive),
            ("CAS exhaustion upserting", cas_upsert),
            ("CAS exhaustion upserting if present", cas_if_exists),
        ] {
            let rendered = format!("{report:?}");
            assert!(
                !rendered.contains(&ec_id) && !rendered.contains(&"b".repeat(64)),
                "the {label} error must not disclose the identifier: {rendered}"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn withdrawing_many_unheld_identities_creates_no_rows() {
        let kv = KvIdentityGraph::in_memory("test_store");
        let hash = "c".repeat(64);

        // The suffix is caller-supplied, so a shared hash prefix must not be
        // enough to have a row written under it.
        for suffix in ["aaaaaa", "bbbbbb", "cccccc", "dddddd"] {
            assert_eq!(
                kv.write_withdrawal_tombstone(&format!("{hash}.{suffix}"), drop)
                    .await
                    .expect("should resolve the withdrawal"),
                TombstoneOutcome::UnknownIdentity,
                "suffix `{suffix}` was never issued"
            );
            assert!(
                kv.get(&format!("{hash}.{suffix}"))
                    .await
                    .expect("should read back")
                    .is_none(),
                "{suffix}: should not create an unheld identity"
            );
        }

        assert_eq!(
            kv.count_hash_prefix_keys(&hash)
                .await
                .expect("should count the prefix"),
            0,
            "should hold no rows under a hash nothing was issued for"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn withdrawal_does_not_lose_a_new_identity_to_lookup_lag() {
        let operations = Arc::new(RecordedEcKvOperations::default());
        let kv = KvIdentityGraph::new(RecordingEcKv::with_lagging_live_lookups(operations));
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        kv.create(&ec_id, &live_entry())
            .await
            .expect("should issue an identity");
        assert!(
            kv.lookup_raw(&ec_id)
                .await
                .expect("should read lagging replica")
                .is_none(),
            "should model the issuance replication gap"
        );
        assert_eq!(
            kv.write_withdrawal_tombstone(&ec_id, drop)
                .await
                .expect("should process withdrawal"),
            TombstoneOutcome::Written,
            "should tombstone an issued identity despite a lagging lookup"
        );
        assert_eq!(
            kv.upsert_partner_id_if_exists(
                &ec_id,
                "partner",
                "uid",
                &[],
                &ConsentConfig::default()
            )
            .await
            .expect("should check batch-sync eligibility"),
            UpsertResult::ConsentWithdrawn,
            "should not revive the withdrawn identity through batch sync"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_withdrawal_checks_strong_existence_once_without_eventual_lookup() {
        // One existence operation may page at the backend, but must not be
        // followed by an eventually consistent lookup.
        let operations = Arc::new(RecordedEcKvOperations::default());
        let kv = KvIdentityGraph::new(RecordingEcKv::new(Arc::clone(&operations)));

        let absent = format!("{}.ABC123", "e".repeat(64));
        assert_eq!(
            kv.write_withdrawal_tombstone(&absent, drop)
                .await
                .expect("should resolve the withdrawal"),
            TombstoneOutcome::UnknownIdentity,
            "an absent identity is not held"
        );
        assert_eq!(
            operations.exact_check_count(),
            1,
            "an unknown identity should cost one strong read"
        );

        let held = format!("{}.ABC123", "a".repeat(64));
        kv.create(&held, &live_entry())
            .await
            .expect("should create");
        let before = operations.exact_check_count();
        assert_eq!(
            kv.write_withdrawal_tombstone(&held, drop)
                .await
                .expect("should resolve the withdrawal"),
            TombstoneOutcome::Written,
            "a held identity is tombstoned"
        );
        assert_eq!(
            operations.exact_check_count() - before,
            1,
            "a held identity is checked once, then written"
        );
        assert_eq!(
            operations.lookup_count(),
            0,
            "should not use an eventual lookup for withdrawal"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn write_withdrawal_tombstone_refuses_an_empty_identifier() {
        let kv = KvIdentityGraph::in_memory("test_store");
        kv.create(&format!("{}.ABC123", "f".repeat(64)), &live_entry())
            .await
            .expect("should create");

        assert_eq!(
            kv.write_withdrawal_tombstone("", drop)
                .await
                .expect("should resolve the withdrawal"),
            TombstoneOutcome::UnknownIdentity,
            "an empty identifier names no key and must not withdraw anything"
        );
        let (held, _) = kv
            .get(&format!("{}.ABC123", "f".repeat(64)))
            .await
            .expect("should read back")
            .expect("should still hold the identity");
        assert!(
            held.consent.ok,
            "should not have withdrawn an unrelated row"
        );
    }

    /// Store double whose reads always fail while writes still work.
    struct ReadFailingEcKv {
        inner: super::super::kv_backend::test_support::InMemoryEcKv,
    }

    impl ReadFailingEcKv {
        fn new() -> Self {
            Self {
                inner: super::super::kv_backend::test_support::InMemoryEcKv::new("test_store"),
            }
        }
    }

    #[async_trait::async_trait(?Send)]
    impl EcKvStore for ReadFailingEcKv {
        fn store_name(&self) -> &str {
            self.inner.store_name()
        }

        async fn lookup(
            &self,
            _key: &str,
        ) -> Result<Option<EcKvLookup>, Report<TrustedServerError>> {
            Err(Report::new(TrustedServerError::KvStore {
                store_name: "test_store".to_owned(),
                message: "reads unavailable".to_owned(),
            }))
        }

        async fn key_exists(&self, key: &str) -> Result<bool, Report<TrustedServerError>> {
            self.lookup(key).await.map(|entry| entry.is_some())
        }

        async fn insert(
            &self,
            key: &str,
            write: EcKvWrite<'_>,
        ) -> Result<EcKvWriteOutcome, Report<TrustedServerError>> {
            self.inner.insert(key, write).await
        }

        // Left working so a test can prove no row was created without going
        // through the read path it just made fail.
        async fn list_keys_with_prefix(
            &self,
            prefix: &str,
            limit: u32,
        ) -> Result<Vec<String>, Report<TrustedServerError>> {
            self.inner.list_keys_with_prefix(prefix, limit).await
        }

        async fn delete(&self, key: &str) -> Result<(), Report<TrustedServerError>> {
            self.inner.delete(key).await
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_failing_check_is_not_a_way_to_write_for_an_identity_that_was_never_issued() {
        // The caller controls the identifier and can drive load, so a store
        // failure must not become a route to the write this gate exists to
        // prevent.
        let kv = KvIdentityGraph::new(ReadFailingEcKv::new());
        let hash = "8".repeat(64);
        let ec_id = format!("{hash}.ABC123");

        assert!(
            kv.write_withdrawal_tombstone(&ec_id, drop).await.is_err(),
            "a check that cannot answer is a fault, so a caller inspecting only \
             the error case still reports it"
        );
        assert_eq!(
            kv.count_hash_prefix_keys(&hash)
                .await
                .expect("should count the prefix"),
            0,
            "should not create a row while the store is degraded"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_caller_that_only_inspects_the_error_case_still_sees_a_failed_check() {
        // The withdrawal call site is edited by more than one branch. Reporting
        // a failed check through `Err` means the common
        // `if let Err(..) = ...` shape cannot discard it, where a third `Ok`
        // variant would be dropped without a compiler complaint.
        let kv = KvIdentityGraph::new(ReadFailingEcKv::new());
        let ec_id = format!("{}.ABC123", "6".repeat(64));

        let mut reported = false;
        if let Err(_err) = kv.write_withdrawal_tombstone(&ec_id, drop).await {
            reported = true;
        }

        assert!(reported, "a failed check must reach an error-only caller");
    }

    async fn tombstone_via_page_load(kv: &KvIdentityGraph, ec_id: &str) {
        let outcome = kv
            .tombstone_existing_from_snapshot(ec_id, EcKvSnapshot::NotRead)
            .await;
        assert!(
            outcome
                .entry_for(ec_id)
                .is_some_and(|entry| !entry.consent.ok),
            "should write tombstone"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn create_or_revive_clears_withdrawal_marker() {
        let kv = KvIdentityGraph::in_memory("test_store");
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        kv.create(&ec_id, &live_entry())
            .await
            .expect("should create live entry");
        tombstone_via_page_load(&kv, &ec_id).await;
        assert!(
            kv.withdrawal_marker_exists(&ec_id, checked_current_timestamp())
                .await
                .expect("should read withdrawal marker"),
            "withdrawal should record completion"
        );

        kv.create_or_revive(&ec_id, &live_entry())
            .await
            .expect("should revive tombstone");

        let (loaded, _) = kv
            .get(&ec_id)
            .await
            .expect("should read revived entry")
            .expect("should find revived entry");
        assert!(loaded.consent.ok, "should be live after revive");
        assert!(
            !kv.withdrawal_marker_exists(&ec_id, checked_current_timestamp())
                .await
                .expect("should read withdrawal marker"),
            "revival should clear stale withdrawal completion"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn marker_delete_failure_requires_confirmed_removal() {
        let ec_id = snapshot_ec_id();
        for (case, removed) in [("concurrent removal", true), ("marker remains", false)] {
            let operations = Arc::new(RecordedEcKvOperations::default());
            let kv = KvIdentityGraph::new(RecordingEcKv::with_marker_delete_failure(
                operations, removed,
            ));
            kv.create(&ec_id, &live_entry())
                .await
                .expect("should seed row");
            tombstone_via_page_load(&kv, &ec_id).await;

            let result = kv.clear_withdrawal_marker(&ec_id).await;

            assert_eq!(
                result.is_ok(),
                removed,
                "{case}: should accept only a confirmed removal: {result:?}"
            );
            assert_eq!(
                kv.withdrawal_marker_exists(&ec_id, checked_current_timestamp())
                    .await
                    .expect("should check marker"),
                !removed,
                "{case}: should report final marker state"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn withdrawal_marker_is_excluded_from_hash_prefix_count() {
        let hash = "a".repeat(64);
        let ec_id = format!("{hash}.ABC123");
        let kv = KvIdentityGraph::in_memory("test_store");
        kv.create(&ec_id, &live_entry())
            .await
            .expect("should create live entry");
        assert_eq!(
            kv.count_hash_prefix_keys(&hash)
                .await
                .expect("should count live root"),
            1,
            "the root should be the only hash-prefix key"
        );

        tombstone_via_page_load(&kv, &ec_id).await;

        assert!(
            kv.withdrawal_marker_exists(&ec_id, checked_current_timestamp())
                .await
                .expect("should read withdrawal marker"),
            "withdrawal should record completion"
        );
        assert_eq!(
            kv.count_hash_prefix_keys(&hash)
                .await
                .expect("should count tombstoned root"),
            1,
            "the marker namespace must not affect cluster counts"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn delete_removes_withdrawal_marker() {
        let kv = KvIdentityGraph::in_memory("test_store");
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        kv.create(&ec_id, &live_entry())
            .await
            .expect("should create live entry");
        tombstone_via_page_load(&kv, &ec_id).await;

        kv.delete(&ec_id)
            .await
            .expect("should delete entry and marker");

        assert!(
            kv.get(&ec_id).await.expect("should read store").is_none(),
            "hard delete should remove the root"
        );
        assert!(
            !kv.withdrawal_marker_exists(&ec_id, checked_current_timestamp())
                .await
                .expect("should read withdrawal marker"),
            "hard delete should remove withdrawal completion"
        );
    }

    /// [`EcKvStore`] wrapper whose first CAS write both fails the precondition
    /// and deletes the key, simulating a concurrent withdrawal that removes the
    /// row between this writer's read and its write.
    struct DisappearOnConflictEcKv {
        inner: InMemoryEcKv,
        conflicts_remaining: std::sync::Mutex<u32>,
    }

    impl DisappearOnConflictEcKv {
        fn new(conflicts: u32) -> Self {
            Self {
                inner: InMemoryEcKv::new("disappear-store"),
                conflicts_remaining: std::sync::Mutex::new(conflicts),
            }
        }

        async fn seed_live(&self, ec_id: &str) {
            let (body, meta) =
                KvIdentityGraph::serialize_entry(&live_entry(), self.inner.store_name())
                    .expect("should serialize seeded entry");
            self.inner
                .insert(
                    ec_id,
                    EcKvWrite {
                        body: &body,
                        metadata: &meta,
                        ttl: ENTRY_TTL,
                        mode: EcKvWriteMode::Add,
                    },
                )
                .await
                .expect("should seed live entry");
        }
    }

    #[async_trait::async_trait(?Send)]
    impl EcKvStore for DisappearOnConflictEcKv {
        fn store_name(&self) -> &str {
            self.inner.store_name()
        }

        async fn lookup(
            &self,
            key: &str,
        ) -> Result<Option<EcKvLookup>, Report<TrustedServerError>> {
            self.inner.lookup(key).await
        }

        async fn key_exists(&self, key: &str) -> Result<bool, Report<TrustedServerError>> {
            self.inner.key_exists(key).await
        }

        async fn insert(
            &self,
            key: &str,
            write: EcKvWrite<'_>,
        ) -> Result<EcKvWriteOutcome, Report<TrustedServerError>> {
            if matches!(write.mode, EcKvWriteMode::IfGenerationMatch(_)) {
                let inject_conflict = {
                    let mut remaining = self
                        .conflicts_remaining
                        .lock()
                        .expect("should lock conflict counter");
                    let inject_conflict = *remaining > 0;
                    if inject_conflict {
                        *remaining -= 1;
                    }
                    inject_conflict
                };
                if inject_conflict {
                    self.inner
                        .delete(key)
                        .await
                        .expect("should delete on conflict");
                    return Ok(EcKvWriteOutcome::PreconditionFailed);
                }
            }
            self.inner.insert(key, write).await
        }

        async fn list_keys_with_prefix(
            &self,
            prefix: &str,
            limit: u32,
        ) -> Result<Vec<String>, Report<TrustedServerError>> {
            self.inner.list_keys_with_prefix(prefix, limit).await
        }

        async fn delete(&self, key: &str) -> Result<(), Report<TrustedServerError>> {
            self.inner.delete(key).await
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tombstone_stale_miss_valid_marker_skips_root_check_and_writes() {
        let ec_id = snapshot_ec_id();
        let operations = Arc::new(RecordedEcKvOperations::default());
        let graph = KvIdentityGraph::new(
            RecordingEcKv::completed_with_root_check_failure(Arc::clone(&operations), &ec_id).await,
        );

        let outcome = graph
            .tombstone_existing_from_snapshot(
                &ec_id,
                EcKvSnapshot::Missing {
                    ec_id: ec_id.clone(),
                },
            )
            .await;

        assert!(
            matches!(outcome, EcKvSnapshot::Missing { .. }),
            "a completion marker should resolve a repeated stale miss"
        );
        assert_eq!(
            operations.lookup_count(),
            1,
            "should retry the stale point read once"
        );
        assert_eq!(
            operations.list_count(),
            1,
            "should strongly list completion markers once"
        );
        assert_eq!(
            operations.exact_check_count(),
            0,
            "valid marker should bypass the failing root check"
        );
        assert!(
            operations.inserts().is_empty(),
            "valid marker should prevent redundant writes"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tombstone_stale_miss_still_writes_when_marker_operations_fail() {
        let operations = Arc::new(RecordedEcKvOperations::default());
        let graph = KvIdentityGraph::new(RecordingEcKv::with_marker_failures(
            Arc::clone(&operations),
            1,
        ));
        let ec_id = snapshot_ec_id();
        graph
            .create(&ec_id, &live_entry())
            .await
            .expect("should seed live row");
        operations.reset();

        let outcome = graph
            .tombstone_existing_from_snapshot(
                &ec_id,
                EcKvSnapshot::Missing {
                    ec_id: ec_id.clone(),
                },
            )
            .await;

        assert!(
            outcome
                .entry_for(&ec_id)
                .is_some_and(|entry| !entry.consent.ok),
            "marker failures must not suppress the withdrawal write"
        );
        assert_eq!(
            operations.inserts(),
            vec![
                RecordedEcKvInsert {
                    mode: EcKvWriteMode::Overwrite,
                    ttl: TOMBSTONE_TTL,
                },
                RecordedEcKvInsert {
                    mode: EcKvWriteMode::Add,
                    ttl: TOMBSTONE_TTL,
                },
            ],
            "failed completion recording should still be attempted after the root write"
        );
        let (stored, _) = graph
            .get(&ec_id)
            .await
            .expect("should read stored row")
            .expect("should preserve the root");
        assert!(!stored.consent.ok, "root should remain tombstoned");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tombstone_retry_classifies_conflict_success_exhaustion_and_disappearance() {
        let ec_id = snapshot_ec_id();
        for (case, conflicts, has_generation, disappears, live_after) in [
            ("retry succeeds", 1, true, false, Some(false)),
            // A generation-unavailable snapshot refreshes once before its CAS. The
            // refresh must not spend an attempt, so the fifth write still lands.
            (
                "refresh does not consume a write attempt",
                4,
                false,
                false,
                Some(false),
            ),
            // Every CAS attempt loses, so the row stays live after the cookie is
            // cleared and the caller must see a failure it can report.
            (
                "retry limit exhausted",
                MAX_CAS_RETRIES,
                true,
                false,
                Some(true),
            ),
            ("row disappears during retry", 1, true, true, None),
        ] {
            let graph = if disappears {
                let store = DisappearOnConflictEcKv::new(conflicts);
                store.seed_live(&ec_id).await;
                KvIdentityGraph::new(store)
            } else {
                let graph = KvIdentityGraph::new(ConflictInjectingEcKv::new(conflicts));
                graph
                    .create(&ec_id, &live_entry())
                    .await
                    .expect("should seed row");
                graph
            };
            let snapshot = if has_generation {
                graph.load_snapshot(&ec_id).await
            } else {
                EcKvSnapshot::Present {
                    ec_id: ec_id.clone(),
                    entry: Box::new(live_entry()),
                    generation: None,
                }
            };

            let outcome = graph
                .tombstone_existing_from_snapshot(&ec_id, snapshot)
                .await;

            match live_after {
                Some(false) => assert!(
                    outcome
                        .entry_for(&ec_id)
                        .is_some_and(|entry| !entry.consent.ok),
                    "{case}: should return persisted tombstone"
                ),
                Some(true) => assert!(
                    matches!(outcome, EcKvSnapshot::Failed { .. }),
                    "{case}: should report failure"
                ),
                None => assert!(
                    matches!(outcome, EcKvSnapshot::Missing { .. }),
                    "{case}: should return missing"
                ),
            }
            assert_eq!(
                graph
                    .get(&ec_id)
                    .await
                    .expect("should read store")
                    .map(|(entry, _)| entry.consent.ok),
                live_after,
                "{case}: should persist only a confirmed withdrawal"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tombstone_existing_from_snapshot_store_failure_returns_failed() {
        let graph = KvIdentityGraph::new(WriteFailingEcKv::new());
        let ec_id = snapshot_ec_id();
        let snapshot = EcKvSnapshot::Present {
            ec_id: ec_id.clone(),
            entry: Box::new(live_entry()),
            generation: Some(1),
        };

        let outcome = graph
            .tombstone_existing_from_snapshot(&ec_id, snapshot)
            .await;

        assert!(
            matches!(outcome, EcKvSnapshot::Failed { .. }),
            "a failed tombstone write should return failed snapshot state"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tombstone_existing_from_snapshot_reretries_failed_snapshot_read() {
        // A prior request-scoped read failed, so the snapshot is `Failed`. A
        // withdrawal must not silently drop consent removal: re-read the store
        // and tombstone the row if it is authoritatively present.
        let kv = KvIdentityGraph::in_memory("test_store");
        let ec_id = snapshot_ec_id();
        kv.create(&ec_id, &live_entry())
            .await
            .expect("should seed live");

        let outcome = kv
            .tombstone_existing_from_snapshot(
                &ec_id,
                EcKvSnapshot::Failed {
                    ec_id: ec_id.clone(),
                },
            )
            .await;

        assert!(
            outcome
                .entry_for(&ec_id)
                .is_some_and(|entry| !entry.consent.ok),
            "a failed snapshot must re-read and persist the tombstone"
        );
        let (stored, _) = kv
            .get(&ec_id)
            .await
            .expect("should read store")
            .expect("should preserve existing key");
        assert!(!stored.consent.ok, "withdrawal must reach the store");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stale_completion_marker_does_not_suppress_withdrawal_after_root_recreation() {
        let operations = Arc::new(RecordedEcKvOperations::default());
        let graph = KvIdentityGraph::new(RecordingEcKv::with_stale_lookups(
            Arc::clone(&operations),
            1,
        ));
        let ec_id = snapshot_ec_id();
        let expired_updated = current_timestamp().saturating_sub(TOMBSTONE_TTL.as_secs() + 1);
        let expired_tombstone = KvEntry::tombstone(expired_updated);
        graph
            .create(&ec_id, &expired_tombstone)
            .await
            .expect("should seed old tombstone");
        graph
            .write_withdrawal_marker(&ec_id, expired_updated)
            .await
            .expect("should seed old completion marker");

        // Model the root expiring just before its later-written completion
        // marker, followed by recreation of the same key.
        graph
            .store
            .delete(&ec_id)
            .await
            .expect("should expire root row");
        graph
            .create(&ec_id, &live_entry())
            .await
            .expect("should make the same key live again after root expiry");

        let outcome = graph
            .tombstone_existing_from_snapshot(
                &ec_id,
                EcKvSnapshot::Missing {
                    ec_id: ec_id.clone(),
                },
            )
            .await;

        assert!(
            outcome
                .entry_for(&ec_id)
                .is_some_and(|entry| !entry.consent.ok),
            "an expired completion marker must not suppress withdrawal of a recreated live row"
        );
        let (stored, _) = graph
            .get(&ec_id)
            .await
            .expect("should read recreated row")
            .expect("should retain recreated row");
        assert!(!stored.consent.ok, "recreated row should be tombstoned");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tombstone_existing_from_repeated_stale_miss_preserves_first_write() {
        let operations = Arc::new(RecordedEcKvOperations::default());
        let graph = KvIdentityGraph::new(RecordingEcKv::with_stale_lookups(
            Arc::clone(&operations),
            2,
        ));
        let ec_id = snapshot_ec_id();
        graph
            .create(&ec_id, &live_entry())
            .await
            .expect("should seed live row");
        operations.reset();

        let first_outcome = graph
            .tombstone_existing_from_snapshot(
                &ec_id,
                EcKvSnapshot::Missing {
                    ec_id: ec_id.clone(),
                },
            )
            .await;
        let first_updated = first_outcome
            .entry_for(&ec_id)
            .expect("should return first tombstone")
            .consent
            .updated;
        assert_eq!(
            operations.lookup_count(),
            1,
            "first stale miss should retry its point read once"
        );
        assert_eq!(
            operations.list_count(),
            1,
            "first stale miss should list completion markers once"
        );
        assert_eq!(
            operations.exact_check_count(),
            1,
            "first stale miss should confirm root existence once"
        );
        assert_eq!(
            operations.inserts().len(),
            2,
            "first stale miss should write the root and completion marker"
        );
        operations.reset();

        graph
            .tombstone_existing_from_snapshot(
                &ec_id,
                EcKvSnapshot::Missing {
                    ec_id: ec_id.clone(),
                },
            )
            .await;

        assert_eq!(
            operations.lookup_count(),
            1,
            "a repeated stale miss should retry its point read once"
        );
        assert_eq!(
            operations.exact_check_count(),
            0,
            "a valid completion marker should avoid a root existence check"
        );
        assert_eq!(
            operations.list_count(),
            1,
            "a repeated stale miss should list completion markers once"
        );
        assert_eq!(
            operations.delete_count(),
            0,
            "a repeated withdrawal should not delete marker state"
        );
        assert!(
            operations.inserts().is_empty(),
            "a repeated stale miss should not rewrite the completed tombstone"
        );
        let (stored, generation) = graph
            .get(&ec_id)
            .await
            .expect("should read stored tombstone")
            .expect("should preserve tombstone");
        assert_eq!(
            generation, 2,
            "only the first withdrawal should advance the root generation"
        );
        assert_eq!(
            stored.consent.updated, first_updated,
            "repeated withdrawal should preserve the first tombstone timestamp"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tombstone_existing_from_snapshot_never_creates_missing_key() {
        let kv = KvIdentityGraph::in_memory("test_store");
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        let snapshot = EcKvSnapshot::Missing {
            ec_id: ec_id.clone(),
        };

        let outcome = kv.tombstone_existing_from_snapshot(&ec_id, snapshot).await;

        assert!(
            matches!(outcome, EcKvSnapshot::Missing { .. }),
            "withdrawal should preserve the missing snapshot for an absent identity"
        );
        assert!(
            kv.get(&ec_id).await.expect("should read store").is_none(),
            "withdrawal must not create a tombstone for an absent key"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tombstone_existing_from_snapshot_non_authoritative_states_reread_live_row() {
        let ec_id = snapshot_ec_id();
        let states = [
            EcKvSnapshot::NotRead,
            EcKvSnapshot::Failed {
                ec_id: ec_id.clone(),
            },
            EcKvSnapshot::Present {
                ec_id: ec_id.clone(),
                entry: Box::new(live_entry()),
                generation: None,
            },
            EcKvSnapshot::Present {
                ec_id: "different-ec-id".to_owned(),
                entry: Box::new(KvEntry::tombstone(1_000)),
                generation: Some(9),
            },
        ];

        for state in states {
            let operations = Arc::new(RecordedEcKvOperations::default());
            let graph = KvIdentityGraph::new(RecordingEcKv::new(Arc::clone(&operations)));
            graph
                .create(&ec_id, &live_entry())
                .await
                .expect("should seed live row");
            operations.reset();

            let outcome = graph.tombstone_existing_from_snapshot(&ec_id, state).await;

            assert_eq!(
                operations.lookup_count(),
                1,
                "state should force one reread"
            );
            assert_eq!(
                operations.inserts().len(),
                2,
                "live reread should write the root and completion marker"
            );
            assert!(
                outcome
                    .entry_for(&ec_id)
                    .is_some_and(|entry| !entry.consent.ok),
                "reread live row should be tombstoned"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tombstone_existing_from_snapshot_overrides_concurrent_live_update() {
        let graph = KvIdentityGraph::new(ConflictInjectingEcKv::racing(1, |entry| {
            *entry = live_entry()
        }));
        let ec_id = snapshot_ec_id();
        graph
            .create(&ec_id, &live_entry())
            .await
            .expect("should seed live row");
        let snapshot = graph.load_snapshot(&ec_id).await;

        let outcome = graph
            .tombstone_existing_from_snapshot(&ec_id, snapshot)
            .await;

        let entry = outcome
            .entry_for(&ec_id)
            .expect("should return persisted tombstone");
        assert!(!entry.consent.ok, "withdrawal should win after retry");
        assert!(
            entry.ids.is_empty(),
            "withdrawal should clear concurrent partner IDs"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tombstone_existing_from_snapshot_repeated_request_preserves_first_write() {
        let operations = Arc::new(RecordedEcKvOperations::default());
        let graph = KvIdentityGraph::new(RecordingEcKv::new(Arc::clone(&operations)));
        let ec_id = snapshot_ec_id();
        graph
            .create(&ec_id, &live_entry())
            .await
            .expect("should seed live row");
        let live_snapshot = graph.load_snapshot(&ec_id).await;
        operations.reset();

        graph
            .tombstone_existing_from_snapshot(&ec_id, live_snapshot)
            .await;

        assert_eq!(
            operations.lookup_count(),
            0,
            "usable generation should avoid a read"
        );
        assert_eq!(
            operations.inserts(),
            vec![
                RecordedEcKvInsert {
                    mode: EcKvWriteMode::IfGenerationMatch(1),
                    ttl: TOMBSTONE_TTL,
                },
                RecordedEcKvInsert {
                    mode: EcKvWriteMode::Add,
                    ttl: TOMBSTONE_TTL,
                },
            ],
            "first withdrawal should write the root and its completion marker"
        );
        let first_snapshot = graph.load_snapshot(&ec_id).await;
        let (first_entry, first_generation) = match &first_snapshot {
            EcKvSnapshot::Present {
                entry, generation, ..
            } => (entry.as_ref().clone(), *generation),
            other => panic!("should load first tombstone, got {other:?}"),
        };
        operations.reset();

        let second_outcome = graph
            .tombstone_existing_from_snapshot(&ec_id, first_snapshot)
            .await;

        assert_eq!(
            operations.operation_count(),
            0,
            "repeated withdrawal should not access the backend"
        );
        assert_eq!(
            second_outcome.generation_for(&ec_id),
            first_generation,
            "repeated withdrawal should preserve the stored generation"
        );
        assert_eq!(
            second_outcome
                .entry_for(&ec_id)
                .map(|entry| entry.consent.updated),
            Some(first_entry.consent.updated),
            "repeated withdrawal should preserve the first tombstone timestamp"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tombstone_existing_from_snapshot_skips_backend_for_authoritative_tombstone() {
        for generation in [Some(7), None] {
            let operations = Arc::new(RecordedEcKvOperations::default());
            let graph = KvIdentityGraph::new(RecordingEcKv::new(Arc::clone(&operations)));
            let ec_id = snapshot_ec_id();
            let snapshot = EcKvSnapshot::Present {
                ec_id: ec_id.clone(),
                entry: Box::new(KvEntry::tombstone(1_000)),
                generation,
            };

            let outcome = graph
                .tombstone_existing_from_snapshot(&ec_id, snapshot.clone())
                .await;

            assert_eq!(
                outcome, snapshot,
                "should preserve authoritative tombstone state"
            );
            assert_eq!(
                operations.operation_count(),
                0,
                "an authoritative tombstone should not access the backend"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tombstone_existing_from_snapshot_uses_existing_generation() {
        let kv = KvIdentityGraph::in_memory("test_store");
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        kv.create(&ec_id, &live_entry())
            .await
            .expect("should create");
        let snapshot = kv.load_snapshot(&ec_id).await;

        let outcome = kv.tombstone_existing_from_snapshot(&ec_id, snapshot).await;

        assert!(
            outcome
                .entry_for(&ec_id)
                .is_some_and(|entry| !entry.consent.ok),
            "should return the persisted tombstone"
        );
        let (stored, _) = kv
            .get(&ec_id)
            .await
            .expect("should read store")
            .expect("should preserve existing key");
        assert!(!stored.consent.ok, "should persist withdrawal state");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tombstone_existing_from_stale_parallel_snapshot_stops_after_conflict() {
        let operations = Arc::new(RecordedEcKvOperations::default());
        let graph = KvIdentityGraph::new(RecordingEcKv::new(Arc::clone(&operations)));
        let ec_id = snapshot_ec_id();
        graph
            .create(&ec_id, &live_entry())
            .await
            .expect("should seed live row");
        let stale_snapshot = graph.load_snapshot(&ec_id).await;
        operations.reset();

        let first_outcome = graph
            .tombstone_existing_from_snapshot(&ec_id, stale_snapshot.clone())
            .await;
        let second_outcome = graph
            .tombstone_existing_from_snapshot(&ec_id, stale_snapshot)
            .await;

        assert_eq!(
            operations.inserts(),
            vec![
                RecordedEcKvInsert {
                    mode: EcKvWriteMode::IfGenerationMatch(1),
                    ttl: TOMBSTONE_TTL,
                },
                RecordedEcKvInsert {
                    mode: EcKvWriteMode::Add,
                    ttl: TOMBSTONE_TTL,
                },
                RecordedEcKvInsert {
                    mode: EcKvWriteMode::IfGenerationMatch(1),
                    ttl: TOMBSTONE_TTL,
                },
            ],
            "parallel loser should attempt stale CAS once and never replace the winner"
        );
        assert_eq!(
            operations.lookup_count(),
            1,
            "parallel loser should reread exactly once after its conflict"
        );
        assert_eq!(
            second_outcome.generation_for(&ec_id),
            Some(2),
            "parallel loser should return the winner's stored generation"
        );
        assert_eq!(
            second_outcome
                .entry_for(&ec_id)
                .map(|entry| entry.consent.updated),
            first_outcome
                .entry_for(&ec_id)
                .map(|entry| entry.consent.updated),
            "parallel loser should preserve the winner's tombstone"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn withdrawal_with_failed_clock_confirms_missing_or_held_root() {
        let ec_id = snapshot_ec_id();
        for (case, held) in [("absent root", false), ("live root with stale miss", true)] {
            let operations = Arc::new(RecordedEcKvOperations::default());
            let graph = if held {
                KvIdentityGraph::new(RecordingEcKv::with_stale_lookups(
                    Arc::clone(&operations),
                    1,
                ))
            } else {
                KvIdentityGraph::new(RecordingEcKv::new(Arc::clone(&operations)))
            };
            if held {
                graph
                    .create(&ec_id, &concurrent_live_entry())
                    .await
                    .expect("should seed live row with partner IDs");
            }
            graph
                .write_withdrawal_marker(&ec_id, 1000)
                .await
                .expect("should seed a completion marker");
            operations.reset();
            let missing = graph.load_snapshot(&ec_id).await;
            assert!(
                matches!(missing, EcKvSnapshot::Missing { .. }),
                "{case}: should start with a point-read miss"
            );

            // None is the checked clock's failure result, not Unix epoch zero.
            let outcome = graph
                .tombstone_unproven_missing(&ec_id, missing, None)
                .await;

            if held {
                let (stored, generation) = graph
                    .get(&ec_id)
                    .await
                    .expect("should read back persisted withdrawal")
                    .expect("should retain the root");
                assert!(
                    !stored.consent.ok,
                    "{case}: an unusable clock must not let a marker suppress withdrawal"
                );
                assert!(
                    stored.ids.is_empty(),
                    "{case}: withdrawal should clear stored partner IDs"
                );
                assert_eq!(
                    generation, 2,
                    "{case}: withdrawal should write the existing root once"
                );
                assert!(
                    outcome
                        .entry_for(&ec_id)
                        .is_some_and(|entry| !entry.consent.ok),
                    "{case}: clock failure should not fail a strongly confirmed withdrawal"
                );
                assert_eq!(
                    operations.exact_check_count(),
                    1,
                    "{case}: should strongly check the root"
                );
                assert_eq!(
                    operations.inserts(),
                    vec![
                        RecordedEcKvInsert {
                            mode: EcKvWriteMode::Overwrite,
                            ttl: TOMBSTONE_TTL
                        },
                        RecordedEcKvInsert {
                            mode: EcKvWriteMode::Add,
                            ttl: TOMBSTONE_TTL
                        },
                    ],
                    "{case}: should write only the root tombstone and its completion marker"
                );
            } else {
                assert!(
                    matches!(outcome, EcKvSnapshot::Missing { .. }),
                    "{case}: should remain missing"
                );
                assert!(
                    graph
                        .get(&ec_id)
                        .await
                        .expect("should read store")
                        .is_none(),
                    "{case}: should not mint a root"
                );
                assert_eq!(
                    operations.exact_check_count(),
                    1,
                    "{case}: should prove absence despite marker"
                );
                assert!(operations.inserts().is_empty(), "{case}: should not write");
            }
        }
    }

    fn orphan_provider_row() -> KvEntry {
        let mut row = serde_json::to_value(KvEntry::minimal("ids.example.com", "orphan-uid", 1000))
            .expect("should encode row");
        row["ids"]["ids.example.com"]["eids"] = serde_json::json!([{"uids": [
            {"id": "orphan-uid", "atype": 1, "owner": "removed-provider"}
        ]}]);
        serde_json::from_value(row).expect("should build orphan row")
    }

    #[tokio::test(flavor = "current_thread")]
    async fn configured_page_commit_returns_the_same_pruned_row_it_writes() {
        // Arrange: no provider owns the row's UID.
        let graph = KvIdentityGraph::in_memory("configured-create")
            .with_registry(Arc::new(PartnerRegistry::empty()));
        let permit = crate::ec::page_load::NavigationPermit::for_test()
            .confirm(http::StatusCode::OK)
            .expect("should allow write");

        // Act
        let returned = graph
            .commit_page_load(
                permit,
                "example-ec",
                RowChange::Create(orphan_provider_row()),
            )
            .await
            .expect("should commit page row");

        // Assert
        let (persisted, _) = graph
            .get("example-ec")
            .await
            .expect("should read")
            .expect("should have row");
        assert_eq!(
            returned, persisted,
            "should return the exact sanitized row persisted by the commit"
        );
        assert!(
            !returned.ids.contains_key("ids.example.com"),
            "should prune the orphan alias in the returned row too"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn configured_page_create_retry_returns_the_same_pruned_row_it_writes() {
        // Arrange: the first ID collides, and both candidates hold an orphan UID.
        let graph = KvIdentityGraph::in_memory("configured-create-retry")
            .with_registry(Arc::new(PartnerRegistry::empty()));
        graph
            .create("collision", &live_entry())
            .await
            .expect("should seed collision");
        let permit = crate::ec::page_load::NavigationPermit::for_test()
            .confirm(http::StatusCode::OK)
            .expect("should allow write");

        // Act
        let (ec_id, returned) = graph
            .commit_page_load_create(
                permit,
                ("collision".to_owned(), orphan_provider_row()),
                || Some(("fresh".to_owned(), orphan_provider_row())),
            )
            .await
            .expect("should commit fresh page row");

        // Assert
        assert_eq!(ec_id, "fresh", "should retry with fresh ID");
        let raw = graph
            .lookup_raw(&ec_id)
            .await
            .expect("should read")
            .expect("should have row");
        let persisted: KvEntry =
            serde_json::from_slice(&raw.body).expect("should decode persisted row");
        assert_eq!(
            returned, persisted,
            "should return the same sanitized row written to storage"
        );
        assert!(returned.ids.is_empty(), "should prune unconfigured UID");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn every_graph_writer_prunes_unconfigured_provider_uids() {
        for operation in [
            "create", "revive", "upsert", "batch", "cluster", "page", "after",
        ] {
            // Arrange: no provider owns the row's UID.
            let ec_id = format!("{}.ABC123", "a".repeat(64));
            let raw_graph = KvIdentityGraph::in_memory(operation);
            let row = orphan_provider_row();
            let graph = raw_graph
                .clone()
                .with_registry(Arc::new(PartnerRegistry::empty()));

            // Act: write the row through `operation`, seeding a legacy row
            // first for writers that update one.
            if operation == "create" {
                graph.create(&ec_id, &row).await.expect("should create");
            } else if operation == "revive" {
                graph
                    .create_or_revive(&ec_id, &row)
                    .await
                    .expect("should create or revive");
            } else {
                raw_graph
                    .create(&ec_id, &row)
                    .await
                    .expect("should seed the legacy row");
                let snapshot = raw_graph.load_snapshot(&ec_id).await;
                match operation {
                    "upsert" => graph
                        .upsert_partner_id(&ec_id, "browser.example.com", "browser-uid")
                        .await
                        .expect("should upsert"),
                    "batch" => {
                        graph
                            .upsert_partner_id_if_exists(
                                &ec_id,
                                "browser.example.com",
                                "browser-uid",
                                &[],
                                &ConsentConfig::default(),
                            )
                            .await
                            .expect("should batch upsert");
                    }
                    "cluster" => {
                        graph
                            .evaluate_cluster(&ec_id, &row, 1)
                            .await
                            .expect("should cache cluster size");
                    }
                    "page" => {
                        let permit = crate::ec::page_load::NavigationPermit::for_test()
                            .confirm(http::StatusCode::OK)
                            .expect("should allow write");
                        graph
                            .commit_page_load(
                                permit,
                                &ec_id,
                                RowChange::Update {
                                    entry: row,
                                    expected: crate::ec::page_load::Generation::of(
                                        &snapshot, &ec_id,
                                    )
                                    .expect("should have generation"),
                                },
                            )
                            .await
                            .expect("should update page row");
                    }
                    "after" => {
                        let commit = graph
                            .commit_after_response(AfterResponseWrite::for_test(), &ec_id, |_| {
                                Ok::<_, ()>(row.clone())
                            })
                            .await;
                        commit.result.expect("should update after response");
                    }
                    _ => panic!("should use a covered writer"),
                }
            }

            // Assert
            let raw = graph
                .lookup_raw(&ec_id)
                .await
                .expect("should read raw store")
                .expect("should persist row");
            assert!(
                !String::from_utf8_lossy(&raw.body).contains("orphan-uid"),
                "should prune provider UID and alias on {operation}"
            );
        }
    }

    /// A row created at `created` that holds a UID `example-provider` wrote
    /// before provider UIDs had a lifetime: owned, with no expiry.
    fn legacy_owned_row(created: u64) -> KvEntry {
        let mut row =
            serde_json::to_value(KvEntry::minimal("ids.example.com", "legacy-uid", created))
                .expect("should encode row");
        row["ids"]["ids.example.com"]["eids"] = serde_json::json!([{"uids": [
            {"id": "legacy-uid", "atype": 1, "owner": "example-provider"}
        ]}]);
        serde_json::from_value(row).expect("should build the legacy row")
    }

    fn legacy_uid_expiry(entry: &KvEntry) -> Expiry {
        entry.ids["ids.example.com"].eids()[0].uids()[0].expiry()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn legacy_owned_uid_is_bounded_from_row_creation_and_rereads_do_not_extend_it() {
        const DAY: u64 = 24 * 60 * 60;
        for (label, stable, lifetime_days) in [("a default", false, 30), ("a stable", true, 365)] {
            // Arrange
            let ec_id = format!("{}.ABC123", "a".repeat(64));
            let created = current_timestamp() - DAY;
            let partner: crate::settings::EcPartner = serde_json::from_value(serde_json::json!({
                "name": "ids", "source_domain": "ids.example.com", "bidstream_enabled": true
            }))
            .expect("should build partner");
            let mut registry = PartnerRegistry::from_config(&[partner])
                .expect("should build registry")
                .with_stored_owner("example-provider", &["ids.example.com"], None);
            if stable {
                assert!(
                    registry.mark_stable_uids("ids.example.com"),
                    "should mark the source stable"
                );
            }
            let raw_graph = KvIdentityGraph::in_memory("legacy-lifetime");
            raw_graph
                .create(&ec_id, &legacy_owned_row(created))
                .await
                .expect("should seed the legacy row");
            let graph = raw_graph.clone().with_registry(Arc::new(registry));
            let bound = Expiry::At(UnixSeconds::new(created + lifetime_days * DAY));

            // Act
            let (first_read, _) = graph
                .get(&ec_id)
                .await
                .expect("should read")
                .expect("should hold the row");
            graph
                .upsert_partner_id(&ec_id, "browser.example.com", "browser-uid")
                .await
                .expect("should write the row");
            let (reread, _) = graph
                .get(&ec_id)
                .await
                .expect("should reread")
                .expect("should still hold the row");
            let (persisted, _) = raw_graph
                .get(&ec_id)
                .await
                .expect("should read the stored row")
                .expect("should hold the stored row");

            // Assert
            assert_eq!(
                legacy_uid_expiry(&first_read),
                bound,
                "should bound the legacy UID of {label} source from the row's creation"
            );
            assert_eq!(
                legacy_uid_expiry(&reread),
                bound,
                "should not extend the bound of {label} source on a reread"
            );
            assert_eq!(
                legacy_uid_expiry(&persisted),
                bound,
                "should persist the bound of {label} source with the next write"
            );
        }
    }

    /// A registry under which `example-provider` owns `ids.example.com`, with
    /// the default 30-day UID lifetime.
    fn legacy_bound_registry() -> Arc<PartnerRegistry> {
        let partner: crate::settings::EcPartner = serde_json::from_value(serde_json::json!({
            "name": "ids", "source_domain": "ids.example.com", "bidstream_enabled": true
        }))
        .expect("should build partner");
        Arc::new(
            PartnerRegistry::from_config(&[partner])
                .expect("should build registry")
                .with_stored_owner("example-provider", &["ids.example.com"], None),
        )
    }

    /// A legacy row holding `b-1` for `batch.example.com`, padded to just
    /// under the cap, so it fits only while its legacy UID's lifetime bound
    /// stays out of the body.
    fn near_cap_legacy_row(created: u64, registry: &PartnerRegistry) -> KvEntry {
        let mut with_id = legacy_owned_row(created);
        with_id.ids.insert(
            "batch.example.com".to_owned(),
            crate::ec::kv_types::KvPartnerId::single("b-1"),
        );
        let mut filler = 0;
        loop {
            let mut candidate = with_id.clone();
            candidate.ids.insert(
                format!("filler{filler:03}.example.com"),
                crate::ec::kv_types::KvPartnerId::single("f".repeat(100)),
            );
            if serialized_len(&candidate) > MAX_ENTRY_BYTES - 300 {
                break;
            }
            with_id = candidate;
            filler += 1;
        }
        let with_id = (1..=500)
            .rev()
            .find_map(|len| {
                let mut candidate = with_id.clone();
                candidate.ids.insert(
                    "pad.example.com".to_owned(),
                    crate::ec::kv_types::KvPartnerId::single("p".repeat(len)),
                );
                (serialized_len(&candidate) <= MAX_ENTRY_BYTES - 2).then_some(candidate)
            })
            .expect("should pad the row to just under the cap");
        let mut stored_bound = with_id.clone();
        stored_bound.apply_provider_policy(registry);
        stored_bound.store_derived_expiries();
        assert!(
            serialized_len(&stored_bound) > MAX_ENTRY_BYTES,
            "should not fit once the bound is stored"
        );
        with_id
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_lifetime_bound_without_room_stays_derived_and_costs_no_partner_id() {
        const DAY: u64 = 24 * 60 * 60;
        // Arrange: a legacy row so full that a batch ID fits only without the
        // legacy UID's lifetime bound.
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        let created = current_timestamp() - DAY;
        let registry = legacy_bound_registry();
        let with_id = near_cap_legacy_row(created, &registry);
        let mut seed = with_id.clone();
        seed.ids.remove("batch.example.com");
        let raw_graph = KvIdentityGraph::in_memory("legacy-bound-room");
        raw_graph
            .create(&ec_id, &seed)
            .await
            .expect("should seed the legacy row");
        let graph = raw_graph.clone().with_registry(registry);
        let bound = Expiry::At(UnixSeconds::new(created + 30 * DAY));

        // Act
        let first = graph
            .upsert_partner_id_if_exists(
                &ec_id,
                "batch.example.com",
                "b-1",
                &[],
                &ConsentConfig::default(),
            )
            .await
            .expect("should handle the first batch ID");
        let second = graph
            .upsert_partner_id_if_exists(
                &ec_id,
                "batch.example.com",
                "b-2",
                &[],
                &ConsentConfig::default(),
            )
            .await
            .expect("should handle the replacement batch ID");
        let (read, _) = graph
            .get(&ec_id)
            .await
            .expect("should read")
            .expect("should hold the row");
        let (persisted, _) = raw_graph
            .get(&ec_id)
            .await
            .expect("should read the stored row")
            .expect("should hold the stored row");

        // Assert
        assert_eq!(
            (first, second),
            (UpsertResult::Written, UpsertResult::Written),
            "should write both batch IDs without room for the bound"
        );
        assert_eq!(
            persisted.ids.len(),
            with_id.ids.len(),
            "should keep every stored record"
        );
        assert_eq!(
            legacy_uid_expiry(&persisted),
            Expiry::Never,
            "should leave the bound out of a row without room for it"
        );
        assert_eq!(
            legacy_uid_expiry(&read),
            bound,
            "should derive the same bound again on every read"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_planned_write_without_room_for_a_lifetime_bound_still_lands() {
        const DAY: u64 = 24 * 60 * 60;
        // Arrange: a legacy row so full that a browser ID planned for it fits
        // only without the legacy UID's lifetime bound.
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        let created = current_timestamp() - DAY;
        let registry = legacy_bound_registry();
        let with_id = near_cap_legacy_row(created, &registry);
        let mut seed = with_id.clone();
        seed.ids.remove("batch.example.com");
        let raw_graph = KvIdentityGraph::in_memory("legacy-bound-planned");
        raw_graph
            .create(&ec_id, &seed)
            .await
            .expect("should seed the legacy row");
        let graph = raw_graph.clone().with_registry(Arc::clone(&registry));
        let snapshot = graph.load_snapshot(&ec_id).await;
        let updates = [PartnerIdUpdate::new("batch.example.com", "b-1")];

        // Act
        let written = graph
            .commit_auction_body(&ec_id, &snapshot, &updates, &registry)
            .await
            .expect("should write the browser ID without the bound");
        let (persisted, _) = raw_graph
            .get(&ec_id)
            .await
            .expect("should read the stored row")
            .expect("should hold the stored row");

        // Assert
        assert!(written.is_some(), "should plan and write the browser ID");
        assert_eq!(
            persisted.ids.len(),
            with_id.ids.len(),
            "should keep every stored record beside the browser ID"
        );
        assert_eq!(
            persisted.ids["batch.example.com"].uid, "b-1",
            "should store the browser ID"
        );
        assert_eq!(
            legacy_uid_expiry(&persisted),
            Expiry::Never,
            "should leave the bound out of a row without room for it"
        );
        assert_eq!(
            legacy_uid_expiry(written.as_ref().expect("should hold the written row")),
            Expiry::At(UnixSeconds::new(created + 30 * DAY)),
            "should return the written row with the bound still derived"
        );
    }
}
