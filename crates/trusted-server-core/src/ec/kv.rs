//! KV identity graph operations.
//!
//! This module provides [`KvIdentityGraph`] which implements the
//! read-modify-write operations for the EC identity graph on top of the
//! platform-neutral [`EcKvStore`] primitives. The platform adapter supplies
//! the concrete store backend (e.g. the Fastly KV Store implementation in
//! `trusted-server-adapter-fastly`).
//!
//! All methods return `Result` — callers decide whether to swallow errors
//! (organic request paths) or propagate them (sync endpoints). See the
//! per-operation error handling policy in the spec §7.5.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use error_stack::{Report, ResultExt};

use super::registry::ConfiguredProviders;
use crate::error::TrustedServerError;
use crate::settings::IdentityProviderConfig;

use super::generation::ec_hash;
use super::kv_backend::{EcKvLookup, EcKvStore, EcKvWrite, EcKvWriteMode, EcKvWriteOutcome};
use super::kv_types::{KvEntry, KvMetadata, KvNetwork, MAX_ENTRY_BYTES};
use super::page_load::{AfterResponseWrite, Generation, KvWriteError, PageLoadWrite, RowChange};
use super::{EcKvSnapshot, checked_current_timestamp, current_timestamp, log_id};

/// Maximum number of CAS retry attempts before giving up.
const MAX_CAS_RETRIES: u32 = 5;

/// Maximum number of keys to request when counting hash-prefix matches
/// for cluster size evaluation. Anything above this is clearly a large
/// shared network; the exact count doesn't matter.
const CLUSTER_LIST_LIMIT: u32 = 100;

/// TTL for live entries (1 year), matching the EC cookie `Max-Age`.
const ENTRY_TTL: Duration = Duration::from_secs(365 * 24 * 60 * 60);

/// TTL for withdrawal tombstones (24 hours).
const TOMBSTONE_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Namespace for completion markers written after a withdrawal tombstone.
const WITHDRAWAL_MARKER_PREFIX: &str = "__ts_ec_withdrawal_complete__:";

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

pub(crate) fn apply_partner_id_updates(entry: &mut KvEntry, updates: &[PartnerIdUpdate]) -> bool {
    let mut latest_updates = BTreeMap::new();
    for update in updates {
        latest_updates.insert(update.partner_id.as_str(), update.uid.as_str());
    }

    let mut changed = false;
    for (partner_id, uid) in latest_updates {
        if entry
            .ids
            .get(partner_id)
            .is_some_and(|existing| existing.uid == uid)
        {
            continue;
        }

        entry.ids.insert(
            partner_id.to_owned(),
            super::kv_types::KvPartnerId::single(uid.to_owned()),
        );
        changed = true;
    }

    changed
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
    providers: Option<ConfiguredProviders>,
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
            providers: None,
        }
    }

    /// Applies configured provider ownership to reads and every row write.
    ///
    /// Call when constructing a runtime graph, including with an empty list
    /// after providers are removed. Disabled providers remain configured.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// let graph = KvIdentityGraph::new(store)
    ///     .with_provider_config(&settings.ec.identity_providers);
    /// ```
    #[must_use]
    pub fn with_provider_config(mut self, providers: &[IdentityProviderConfig]) -> Self {
        self.providers = Some(ConfiguredProviders::new(providers));
        self
    }

    fn prepare_entry(&self, entry: &mut KvEntry) {
        if let Some(providers) = &self.providers {
            entry.normalize_provider_expiries();
            entry.prune_unconfigured_owners(providers);
        }
    }

    fn entry_for_write<'a>(&self, entry: &'a KvEntry) -> Cow<'a, KvEntry> {
        let Some(providers) = &self.providers else {
            return Cow::Borrowed(entry);
        };
        let mut entry = entry.clone();
        entry.normalize_provider_expiries();
        entry.prune_unconfigured_owners(providers);
        Cow::Owned(entry)
    }

    fn serialize_configured_entry(
        &self,
        entry: &KvEntry,
    ) -> Result<(String, String), Report<TrustedServerError>> {
        Self::serialize_entry(&self.entry_for_write(entry), self.store_name())
    }

    fn serialize_configured_entry_unless_full(
        &self,
        entry: &KvEntry,
    ) -> Result<SerializedEntry, Report<TrustedServerError>> {
        Self::serialize_entry_unless_full(&self.entry_for_write(entry), self.store_name())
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

    /// Serializes an entry body and metadata for insertion.
    ///
    /// A body over [`MAX_ENTRY_BYTES`] is an error; callers that report a
    /// full row separately use [`Self::serialize_entry_unless_full`].
    fn serialize_entry(
        entry: &KvEntry,
        store_name: &str,
    ) -> Result<(String, String), Report<TrustedServerError>> {
        match Self::serialize_entry_unless_full(entry, store_name)? {
            SerializedEntry::Fits { body, meta } => Ok((body, meta)),
            SerializedEntry::TooLarge(bytes) => Err(Report::new(TrustedServerError::KvStore {
                store_name: store_name.to_owned(),
                message: format!(
                    "Refusing to write KV entry of {bytes} bytes (limit {MAX_ENTRY_BYTES})"
                ),
            })),
        }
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

        let mut entry = Self::deserialize_entry(self.store_name(), ec_id, &lookup.body)?;
        if let Some(providers) = &self.providers {
            entry.prune_unconfigured_owners(providers);
        }
        Ok(Some((entry, lookup.generation)))
    }

    /// Loads one request-scoped snapshot, preserving miss versus failure at the caller boundary.
    #[must_use]
    pub async fn load_snapshot(&self, ec_id: &str) -> EcKvSnapshot {
        match self.get(ec_id).await {
            Ok(Some((entry, generation))) => EcKvSnapshot::Present {
                ec_id: ec_id.to_owned(),
                entry: Box::new(entry),
                generation: Some(generation),
            },
            Ok(None) => EcKvSnapshot::Missing {
                ec_id: ec_id.to_owned(),
            },
            Err(err) => {
                log::warn!(
                    "EC KV snapshot read failed for '{}': {err:?}",
                    log_id(ec_id)
                );
                EcKvSnapshot::Failed {
                    ec_id: ec_id.to_owned(),
                }
            }
        }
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

        entry.normalize_provider_expiries();
        let dropped = entry.drop_unreadable_ids();
        if dropped > 0 {
            log::warn!(
                "Dropped {dropped} unreadable partner IDs loading key '{}'",
                log_id(ec_id)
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

    /// Reads only the metadata for an EC ID key.
    ///
    /// Returns `Ok(None)` when the key does not exist or has no metadata.
    ///
    /// # Errors
    ///
    /// Returns [`TrustedServerError::KvStore`] on store open or read failure.
    pub async fn get_metadata(
        &self,
        ec_id: &str,
    ) -> Result<Option<KvMetadata>, Report<TrustedServerError>> {
        let Some(lookup) = self.store.lookup(ec_id).await? else {
            return Ok(None);
        };

        let Some(meta_bytes) = lookup.metadata else {
            return Ok(None);
        };

        let meta: KvMetadata =
            serde_json::from_slice(&meta_bytes).change_context(TrustedServerError::KvStore {
                store_name: self.store_name().to_owned(),
                message: format!("Failed to deserialize metadata for key '{}'", log_id(ec_id)),
            })?;

        Ok(Some(meta))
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
    /// a row over [`MAX_ENTRY_BYTES`]. Callers must not retry.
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
        let mut entry = entry;
        self.prepare_entry(&mut entry);
        self.write_row(ec_id, &entry, ENTRY_TTL, mode).await?;
        Ok(entry)
    }

    /// Applies a navigation's follow-up update after its response was sent.
    ///
    /// The row is replaced only while it is still at `expected`, so a
    /// concurrent write is never overwritten. The `permit` is consumed.
    ///
    /// # Errors
    ///
    /// Returns [`KvWriteError::Conflict`] when the row changed since it was
    /// read, or [`KvWriteError::Store`] on a serialization or store failure,
    /// including a row over [`MAX_ENTRY_BYTES`]. Callers must not retry.
    pub async fn commit_after_response(
        &self,
        permit: AfterResponseWrite,
        ec_id: &str,
        entry: &KvEntry,
        expected: Generation,
    ) -> Result<(), Report<KvWriteError>> {
        permit.spend();
        self.write_row(
            ec_id,
            entry,
            ENTRY_TTL,
            EcKvWriteMode::IfGenerationMatch(expected.get()),
        )
        .await
    }

    /// Serializes `entry` and writes it with `mode`, mapping a failed
    /// precondition to [`KvWriteError::AlreadyExists`] for a create and
    /// [`KvWriteError::Conflict`] otherwise.
    async fn write_row(
        &self,
        ec_id: &str,
        entry: &KvEntry,
        ttl: Duration,
        mode: EcKvWriteMode,
    ) -> Result<(), Report<KvWriteError>> {
        let (body, metadata) = self
            .serialize_configured_entry(entry)
            .change_context(KvWriteError::Store)?;
        let outcome = self
            .write_entry(ec_id, &body, &metadata, ttl, mode)
            .await
            .change_context(KvWriteError::Store)?;
        match outcome {
            EcKvWriteOutcome::Written => Ok(()),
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
    /// # Errors
    ///
    /// Returns [`TrustedServerError::KvStore`] on store error or CAS
    /// exhaustion.
    pub async fn create_or_revive(
        &self,
        ec_id: &str,
        entry: &KvEntry,
    ) -> Result<(), Report<TrustedServerError>> {
        // Serialize once and reuse across the fast path and CAS loop.
        let (body, meta_str) = self.serialize_configured_entry(entry)?;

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
            None => return self.create(ec_id, entry).await,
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
                        None => return self.create(ec_id, entry).await,
                    }
                }
            }
        }

        Err(self.kv_error(format!(
            "CAS conflict after {MAX_CAS_RETRIES} retries reviving tombstone for '{}'",
            log_id(ec_id),
        )))
    }

    /// Merges partner IDs using request-scoped persisted state as the first CAS input.
    ///
    /// A caller-supplied `Present` snapshot is *proof* that the row exists —
    /// an earlier authoritative read or a confirmed write in the same
    /// request. Partner-ID enrichment is
    /// best effort, so a refresh that reads absent or unreadable never
    /// downgrades that proof: the update is skipped and logged, and the proven
    /// snapshot is returned so cookie issuance continues from the confirmed
    /// write. A failed *write* still reports [`EcKvSnapshot::Failed`] — that is
    /// an operation failure, not an ambiguous read.
    ///
    /// A caller-supplied `Missing` snapshot is revalidated once before the
    /// updates are dropped, because a point read on an eventually-consistent
    /// store cannot prove absence and routes without orphan recovery have no
    /// later chance to retry.
    pub(crate) async fn upsert_partner_ids_from_snapshot(
        &self,
        ec_id: &str,
        updates: &[PartnerIdUpdate],
        snapshot: EcKvSnapshot,
    ) -> EcKvSnapshot {
        if updates.is_empty() {
            return snapshot;
        }

        // Existence proof carried by the incoming snapshot. Retained across
        // every refresh so a best-effort enrichment read can never retract it.
        let proven = match snapshot {
            EcKvSnapshot::Present {
                ec_id: ref snapshot_id,
                ..
            } if snapshot_id == ec_id => Some(snapshot.clone()),
            _ => None,
        };

        // Resolve the initial usable snapshot without spending a CAS attempt.
        // Every snapshot except a usable `Present` for this EC ID and a read
        // that already failed is refreshed once. A `Missing` recorded earlier
        // in the request is not proof of absence: edge KV point reads are
        // eventually consistent, and named routes such as `/auction` and
        // `/_ts/page-bids` never run orphan recovery, so short-circuiting on a
        // stale miss there would drop the request's collected partner IDs
        // outright. A refresh that still misses keeps the no-create behavior.
        // A `Failed` read is returned as-is — the hot path never retries a
        // lookup that already errored. Resolving here keeps all
        // `MAX_CAS_RETRIES` iterations available for actual writes.
        let mut current = match snapshot {
            EcKvSnapshot::Present {
                ec_id: ref snapshot_id,
                generation: Some(_),
                ..
            } if snapshot_id == ec_id => snapshot,
            EcKvSnapshot::Failed {
                ec_id: ref snapshot_id,
            } if snapshot_id == ec_id => return snapshot,
            _ => self.load_snapshot(ec_id).await,
        };

        for _attempt in 0..MAX_CAS_RETRIES {
            let (mut entry, generation) = match current {
                EcKvSnapshot::Present {
                    ec_id: ref snapshot_id,
                    ref entry,
                    generation: Some(generation),
                } if snapshot_id == ec_id => (entry.as_ref().clone(), generation),
                // A refreshed read that is absent or unreadable is authoritative
                // for this write: never create or overwrite a missing root. It
                // is not authoritative for *existence* though, so a snapshot
                // that already proved the row exists survives the refresh.
                EcKvSnapshot::Missing { .. } | EcKvSnapshot::Failed { .. } => {
                    return Self::keep_proven(ec_id, current, proven.as_ref());
                }
                // `load_snapshot` never yields `NotRead` or a generation-less
                // `Present`; fail closed if that invariant is ever violated.
                EcKvSnapshot::Present { .. } | EcKvSnapshot::NotRead => {
                    return EcKvSnapshot::Failed {
                        ec_id: ec_id.to_owned(),
                    };
                }
            };

            if !entry.consent.ok {
                return current;
            }
            if !apply_partner_id_updates(&mut entry, updates) {
                return current;
            }
            self.prepare_entry(&mut entry);
            let (body, meta_str) = match self.serialize_configured_entry_unless_full(&entry) {
                Ok(SerializedEntry::Fits { body, meta }) => (body, meta),
                Ok(SerializedEntry::TooLarge(bytes)) => {
                    log::warn!(
                        "snapshot partner upsert for '{}' skipped: row would be {bytes} bytes \
                             (limit {MAX_ENTRY_BYTES})",
                        log_id(ec_id)
                    );
                    return EcKvSnapshot::Failed {
                        ec_id: ec_id.to_owned(),
                    };
                }
                Err(err) => {
                    log::warn!(
                        "snapshot partner upsert for '{}' could not serialize the row: {err:?}",
                        log_id(ec_id)
                    );
                    return EcKvSnapshot::Failed {
                        ec_id: ec_id.to_owned(),
                    };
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
                Ok(EcKvWriteOutcome::Written) => {
                    return EcKvSnapshot::Present {
                        ec_id: ec_id.to_owned(),
                        entry: Box::new(entry),
                        generation: None,
                    };
                }
                Ok(EcKvWriteOutcome::PreconditionFailed) => {
                    current = self.load_snapshot(ec_id).await;
                }
                Err(err) => {
                    log::warn!(
                        "snapshot partner upsert failed for '{}': {err:?}",
                        log_id(ec_id)
                    );
                    return EcKvSnapshot::Failed {
                        ec_id: ec_id.to_owned(),
                    };
                }
            }
        }

        log::warn!(
            "snapshot partner upsert for '{}': CAS conflict after {MAX_CAS_RETRIES} retries; \
             {} partner updates were not persisted",
            log_id(ec_id),
            updates.len(),
        );
        EcKvSnapshot::Failed {
            ec_id: ec_id.to_owned(),
        }
    }

    /// Returns `proven` instead of a read outcome that cannot disprove it.
    ///
    /// Partner-ID enrichment is best effort. When the caller already held proof
    /// that the row exists — the page-load write's `Add`-confirmed create or an
    /// earlier authoritative read in the same request — a refresh that misses or fails
    /// says nothing about existence, so the proof is kept and the skipped
    /// update is logged. Write failures are *not* routed here: they are real
    /// operation failures and stay [`EcKvSnapshot::Failed`] so callers can
    /// report them.
    fn keep_proven(
        ec_id: &str,
        downgraded: EcKvSnapshot,
        proven: Option<&EcKvSnapshot>,
    ) -> EcKvSnapshot {
        match proven {
            Some(proven) => {
                log::warn!(
                    "snapshot partner upsert skipped for '{}': refresh was not authoritative; \
                     keeping the confirmed row",
                    log_id(ec_id)
                );
                proven.clone()
            }
            None => downgraded,
        }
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

            if entry
                .ids
                .get(partner_id)
                .is_some_and(|existing| existing.uid == uid)
            {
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
    /// Returns [`UpsertResult::Unchanged`] when the existing UID already
    /// matches the incoming UID, skipping the write.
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
    ) -> Result<UpsertResult, Report<TrustedServerError>> {
        for attempt in 0..MAX_CAS_RETRIES {
            let (mut entry, generation) = match self.get(ec_id).await? {
                Some(pair) => pair,
                None => return Ok(UpsertResult::NotFound),
            };

            if !entry.consent.ok {
                return Ok(UpsertResult::ConsentWithdrawn);
            }

            if entry
                .ids
                .get(partner_id)
                .is_some_and(|existing| existing.uid == uid)
            {
                return Ok(UpsertResult::Unchanged);
            }

            entry.ids.insert(
                partner_id.to_owned(),
                super::kv_types::KvPartnerId::single(uid.to_owned()),
            );

            let (body, meta_str) = match self.serialize_configured_entry_unless_full(&entry)? {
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
        // The prefix ensures we only match EC IDs derived from the same
        // IP+passphrase (i.e. same 64-hex hash). The backend already attaches
        // store context to list failures, so propagate without re-wrapping.
        self.store
            .count_keys_with_prefix(hash_prefix, CLUSTER_LIST_LIMIT)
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
    /// Test helper: a graph whose every store operation fails, mimicking a
    /// missing or unreachable platform store.
    pub(crate) fn failing(store_name: impl Into<String>) -> Self {
        Self::new(super::kv_backend::test_support::FailingEcKv::new(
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
        Self::new(store)
    }

    /// Test helper: a graph backed by an in-memory store with generation
    /// tracking.
    pub(crate) fn in_memory(store_name: impl Into<String>) -> Self {
        Self::new(super::kv_backend::test_support::InMemoryEcKv::new(
            store_name,
        ))
    }

    /// Test helper: a graph whose first `stale_lookups` point reads report the
    /// key absent while the list API still sees it, mimicking an
    /// eventually-consistent edge data store.
    pub(crate) fn stale_lookup(store_name: impl Into<String>, stale_lookups: u32) -> Self {
        Self::new(super::kv_backend::test_support::StaleLookupEcKv::new(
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
        Self::new(super::kv_backend::test_support::CountingEcKv::new(
            store_name, lookups,
        ))
    }

    /// Test helper: a graph whose point reads always miss and whose list API
    /// errors, so absence can neither be observed nor proved.
    pub(crate) fn unprovable_absence(store_name: impl Into<String>) -> Self {
        Self::new(super::kv_backend::test_support::StaleLookupEcKv::new(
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
    use crate::ec::kv_backend::test_support::{InMemoryEcKv, WriteFailingEcKv};
    use crate::ec::kv_types::{KvEid, KvUid};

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
    fn constants_have_expected_values() {
        assert_eq!(MAX_CAS_RETRIES, 5);
        assert_eq!(ENTRY_TTL, Duration::from_secs(31_536_000));
        assert_eq!(TOMBSTONE_TTL, Duration::from_secs(86_400));
        assert_eq!(CLUSTER_LIST_LIMIT, 100);
    }

    #[test]
    fn current_timestamp_is_nonzero() {
        let ts = current_timestamp();
        assert!(ts > 0, "should return a nonzero timestamp");
    }

    #[test]
    fn serialize_entry_produces_valid_json() {
        let entry = KvEntry::tombstone(1000);
        let (body, meta) =
            KvIdentityGraph::serialize_entry(&entry, "test-store").expect("should serialize entry");

        // Verify body is valid JSON.
        let _: KvEntry =
            serde_json::from_str(&body).expect("should deserialize body back to KvEntry");

        // Verify metadata is valid JSON.
        let _: KvMetadata =
            serde_json::from_str(&meta).expect("should deserialize metadata back to KvMetadata");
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
    fn deserialize_entry_rejects_unsupported_schema_version() {
        let mut entry = KvEntry::tombstone(1000);
        entry.v = crate::ec::kv_types::SCHEMA_VERSION + 1;
        let body = serde_json::to_vec(&entry).expect("should serialize future-version entry");

        let err = KvIdentityGraph::deserialize_entry("test-store", "ec-id", &body)
            .expect_err("should reject unsupported schema versions");
        let err_text = format!("{err}");
        assert!(
            err_text.contains("unsupported KV entry schema version"),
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
        let err_text = format!("{err}");
        assert!(
            err_text.contains("Refusing to serialize invalid KV entry"),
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
            format!("{err}").contains("Refusing to write KV entry"),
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

    /// [`EcKvStore`] wrapper that injects generation conflicts: the first
    /// `conflicts_remaining` `IfGenerationMatch` inserts return
    /// [`EcKvWriteOutcome::PreconditionFailed`] without writing, optionally
    /// reviving the underlying entry to simulate a concurrent writer.
    struct ConflictInjectingEcKv {
        inner: InMemoryEcKv,
        conflicts_remaining: std::sync::Mutex<u32>,
        revive_on_conflict: bool,
        partner_update_on_conflict: bool,
    }

    impl ConflictInjectingEcKv {
        fn new(conflicts: u32, revive_on_conflict: bool) -> Self {
            Self {
                inner: InMemoryEcKv::new("conflict-store"),
                conflicts_remaining: std::sync::Mutex::new(conflicts),
                revive_on_conflict,
                partner_update_on_conflict: false,
            }
        }

        async fn seed_tombstone(&self, ec_id: &str) {
            let (body, meta) = KvIdentityGraph::serialize_entry(
                &KvEntry::tombstone(1000),
                self.inner.store_name(),
            )
            .expect("should serialize tombstone");
            self.inner
                .insert(
                    ec_id,
                    EcKvWrite {
                        body: &body,
                        metadata: &meta,
                        ttl: TOMBSTONE_TTL,
                        mode: EcKvWriteMode::Add,
                    },
                )
                .await
                .expect("should seed tombstone");
        }

        async fn seed_live(&self, ec_id: &str) {
            let (body, meta) =
                KvIdentityGraph::serialize_entry(&live_entry(), self.inner.store_name())
                    .expect("should serialize live entry");
            self.inner
                .insert(
                    ec_id,
                    EcKvWrite {
                        body: &body,
                        metadata: &meta,
                        ttl: TOMBSTONE_TTL,
                        mode: EcKvWriteMode::Add,
                    },
                )
                .await
                .expect("should seed live entry");
        }
    }

    #[async_trait::async_trait(?Send)]
    impl EcKvStore for ConflictInjectingEcKv {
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
                    if self.revive_on_conflict {
                        // Simulate a concurrent writer reviving the entry
                        // between this writer's read and its CAS write.
                        let concurrent_entry = if self.partner_update_on_conflict {
                            concurrent_live_entry()
                        } else {
                            live_entry()
                        };
                        let (body, meta) = KvIdentityGraph::serialize_entry(
                            &concurrent_entry,
                            self.inner.store_name(),
                        )
                        .expect("should serialize concurrent live entry");
                        self.inner
                            .insert(
                                key,
                                EcKvWrite {
                                    body: &body,
                                    metadata: &meta,
                                    ttl: ENTRY_TTL,
                                    mode: EcKvWriteMode::Overwrite,
                                },
                            )
                            .await
                            .expect("should apply concurrent revive");
                    }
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
    async fn create_or_revive_retries_cas_conflict_and_succeeds() {
        let store = ConflictInjectingEcKv::new(2, false);
        store.seed_tombstone("ec-1").await;
        let graph = KvIdentityGraph::new(store);

        graph
            .create_or_revive("ec-1", &live_entry())
            .await
            .expect("should revive after re-reading a fresh generation");

        let (entry, _) = graph
            .get("ec-1")
            .await
            .expect("should read entry")
            .expect("entry should exist");
        assert!(
            entry.consent.ok,
            "tombstone should be revived after CAS retries"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn create_or_revive_short_circuits_on_concurrent_revive() {
        // Inject more conflicts than MAX_CAS_RETRIES so the only way the call
        // can succeed is the concurrent-revive short-circuit on re-read.
        let store = ConflictInjectingEcKv::new(MAX_CAS_RETRIES + 1, true);
        store.seed_tombstone("ec-2").await;
        let graph = KvIdentityGraph::new(store);

        graph
            .create_or_revive("ec-2", &live_entry())
            .await
            .expect("should return Ok when a concurrent writer already revived the entry");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn create_or_revive_errors_after_cas_exhaustion() {
        let store = ConflictInjectingEcKv::new(MAX_CAS_RETRIES + 1, false);
        store.seed_tombstone("ec-3").await;
        let graph = KvIdentityGraph::new(store);

        let err = graph
            .create_or_revive("ec-3", &live_entry())
            .await
            .expect_err("should fail after exhausting CAS retries");
        assert!(
            format!("{err}").contains("CAS conflict after"),
            "should report CAS exhaustion as the terminal error"
        );
    }

    #[test]
    fn apply_partner_id_updates_returns_unchanged_for_empty_updates() {
        let mut entry = live_entry();

        let changed = apply_partner_id_updates(&mut entry, &[]);

        assert!(!changed, "should not change entry for empty updates");
        assert!(entry.ids.is_empty(), "should not add partner IDs");
    }

    #[test]
    fn apply_partner_id_updates_skips_matching_existing_uid() {
        let mut entry = live_entry();
        entry.ids.insert(
            "ssp_x".to_owned(),
            crate::ec::kv_types::KvPartnerId::single("uid-1".to_owned()),
        );
        let updates = vec![PartnerIdUpdate::new("ssp_x", "uid-1")];

        let changed = apply_partner_id_updates(&mut entry, &updates);

        assert!(!changed, "should not change when UID already matches");
        assert_eq!(entry.ids["ssp_x"].uid, "uid-1");
    }

    #[test]
    fn apply_partner_id_updates_inserts_new_partner_uid() {
        let mut entry = live_entry();
        let updates = vec![PartnerIdUpdate::new("ssp_x", "uid-1")];

        let changed = apply_partner_id_updates(&mut entry, &updates);

        assert!(changed, "should report changed entry");
        assert_eq!(entry.ids["ssp_x"].uid, "uid-1");
    }

    #[test]
    fn apply_partner_id_updates_overwrites_different_uid() {
        let mut entry = live_entry();
        entry.ids.insert(
            "ssp_x".to_owned(),
            crate::ec::kv_types::KvPartnerId::single("old-uid".to_owned()),
        );
        let updates = vec![PartnerIdUpdate::new("ssp_x", "new-uid")];

        let changed = apply_partner_id_updates(&mut entry, &updates);

        assert!(changed, "should report changed entry");
        assert_eq!(entry.ids["ssp_x"].uid, "new-uid");
    }

    #[test]
    fn apply_partner_id_updates_applies_multiple_updates() {
        let mut entry = live_entry();
        let updates = vec![
            PartnerIdUpdate::new("ssp_x", "uid-x"),
            PartnerIdUpdate::new("ssp_y", "uid-y"),
        ];

        let changed = apply_partner_id_updates(&mut entry, &updates);

        assert!(changed, "should report changed entry");
        assert_eq!(entry.ids["ssp_x"].uid, "uid-x");
        assert_eq!(entry.ids["ssp_y"].uid, "uid-y");
    }

    #[test]
    fn apply_partner_id_updates_uses_last_duplicate_value() {
        let mut entry = live_entry();
        entry.ids.insert(
            "ssp_x".to_owned(),
            crate::ec::kv_types::KvPartnerId::single("original".to_owned()),
        );
        let updates = vec![
            PartnerIdUpdate::new("ssp_x", "intermediate"),
            PartnerIdUpdate::new("ssp_x", "original"),
        ];

        let changed = apply_partner_id_updates(&mut entry, &updates);

        assert!(
            !changed,
            "should not write when the final duplicate value matches existing state"
        );
        assert_eq!(entry.ids["ssp_x"].uid, "original");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn evaluate_cluster_returns_stored_value_without_store_io() {
        let kv = KvIdentityGraph::failing("nonexistent_store_for_cluster_cache_test");
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        let mut entry = live_entry();
        entry.network = Some(KvNetwork {
            cluster_size: Some(5),
        });

        let cluster_size = kv
            .evaluate_cluster(&ec_id, &entry, 0)
            .await
            .expect("should not touch store when cluster_size is already known");

        assert_eq!(
            cluster_size,
            Some(5),
            "should return stored cluster_size without re-listing keys"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn evaluate_cluster_skips_tombstone_without_store_io() {
        let kv = KvIdentityGraph::failing("nonexistent_store_for_tombstone_cluster_test");
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        let entry = KvEntry::tombstone(1000);

        let cluster_size = kv
            .evaluate_cluster(&ec_id, &entry, 0)
            .await
            .expect("should not touch store for tombstone entries");

        assert_eq!(
            cluster_size, None,
            "should not evaluate or write cluster_size for tombstones"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn create_then_get_roundtrips_entry() {
        let kv = KvIdentityGraph::in_memory("test_store");
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        let entry = live_entry();

        kv.create(&ec_id, &entry)
            .await
            .expect("should create new entry");
        let (loaded, generation) = kv
            .get(&ec_id)
            .await
            .expect("should read entry back")
            .expect("should find created entry");

        assert!(loaded.consent.ok, "should preserve consent state");
        assert!(generation > 0, "should expose a generation marker");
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
            format!("{err}").contains("already exists"),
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
    async fn upsert_partner_id_if_exists_reports_missing_key() {
        let kv = KvIdentityGraph::in_memory("test_store");
        let ec_id = format!("{}.ABC123", "a".repeat(64));

        let result = kv
            .upsert_partner_id_if_exists(&ec_id, "ssp_x", "uid-1")
            .await
            .expect("should not error on missing key");
        assert_eq!(
            result,
            UpsertResult::NotFound,
            "should reject a partner upsert for an EC ID the store does not hold"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn upsert_partner_id_if_exists_reports_a_full_row_without_writing() {
        let kv = KvIdentityGraph::in_memory("test_store");
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        let mut entry = live_entry();
        let uid = "u".repeat(500);
        let mut partner = 0;
        while serde_json::to_string(&entry)
            .expect("should serialize entry")
            .len()
            < MAX_ENTRY_BYTES - 600
        {
            entry.ids.insert(
                format!("ssp{partner}.example.com"),
                crate::ec::kv_types::KvPartnerId::single(uid.clone()),
            );
            partner += 1;
        }
        kv.create(&ec_id, &entry)
            .await
            .expect("should create a near-full row");

        let result = kv
            .upsert_partner_id_if_exists(&ec_id, "full.example.com", &uid)
            .await
            .expect("should report a full row as a result, not an error");

        assert_eq!(
            result,
            UpsertResult::RowFull,
            "should refuse a partner ID that would overflow the row"
        );
        let (stored, _) = kv
            .get(&ec_id)
            .await
            .expect("should read the row")
            .expect("should keep the row");
        assert!(
            !stored.ids.contains_key("full.example.com"),
            "should not write the refused partner ID"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn upsert_partner_id_if_exists_writes_and_detects_unchanged() {
        let kv = KvIdentityGraph::in_memory("test_store");
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        kv.create(&ec_id, &live_entry())
            .await
            .expect("should create");

        let first = kv
            .upsert_partner_id_if_exists(&ec_id, "ssp_x", "uid-1")
            .await
            .expect("should write partner id");
        assert_eq!(
            first,
            UpsertResult::Written,
            "should report the first partner upsert as written"
        );

        let second = kv
            .upsert_partner_id_if_exists(&ec_id, "ssp_x", "uid-1")
            .await
            .expect("should detect unchanged uid");
        assert_eq!(
            second,
            UpsertResult::Unchanged,
            "should report an identical partner upsert as unchanged"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn upsert_partner_id_if_exists_retries_cas_conflict() {
        let graph = KvIdentityGraph::new(ConflictInjectingEcKv::new(1, false));
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        graph
            .create(&ec_id, &live_entry())
            .await
            .expect("should seed live entry");

        let result = graph
            .upsert_partner_id_if_exists(&ec_id, "ssp_x", "uid-1")
            .await
            .expect("should retry and write after one generation conflict");

        assert_eq!(result, UpsertResult::Written);
        let (entry, _) = graph
            .get(&ec_id)
            .await
            .expect("should read persisted entry")
            .expect("should retain entry after conflict");
        assert_eq!(
            entry.ids.get("ssp_x").map(|id| id.uid.as_str()),
            Some("uid-1"),
            "should persist requested UID after retry"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn upsert_partner_id_if_exists_rejects_tombstone() {
        let kv = KvIdentityGraph::in_memory("test_store");
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        kv.create(&ec_id, &KvEntry::tombstone(1000))
            .await
            .expect("should create tombstone");

        let result = kv
            .upsert_partner_id_if_exists(&ec_id, "ssp_x", "uid-1")
            .await
            .expect("should not error on tombstone");
        assert_eq!(
            result,
            UpsertResult::ConsentWithdrawn,
            "should reject a partner upsert for a withdrawn identity"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn snapshot_bulk_upsert_returns_persisted_entry_without_stale_generation() {
        let kv = KvIdentityGraph::in_memory("test_store");
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        kv.create(&ec_id, &live_entry())
            .await
            .expect("should create");
        let snapshot = kv.load_snapshot(&ec_id).await;
        let updates = [PartnerIdUpdate::new("ssp_x", "uid-1")];

        let outcome = kv
            .upsert_partner_ids_from_snapshot(&ec_id, &updates, snapshot)
            .await;

        let entry = outcome
            .entry_for(&ec_id)
            .expect("should retain persisted entry");
        assert_eq!(
            entry.ids.get("ssp_x").map(|id| id.uid.as_str()),
            Some("uid-1")
        );
        assert_eq!(
            outcome.generation_for(&ec_id),
            None,
            "backend does not return the post-write generation"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn snapshot_bulk_upsert_does_not_create_missing_root() {
        let kv = KvIdentityGraph::in_memory("test_store");
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        let updates = [PartnerIdUpdate::new("ssp_x", "uid-1")];

        let outcome = kv
            .upsert_partner_ids_from_snapshot(
                &ec_id,
                &updates,
                EcKvSnapshot::Missing {
                    ec_id: ec_id.clone(),
                },
            )
            .await;

        assert!(
            matches!(outcome, EcKvSnapshot::Missing { .. }),
            "missing snapshot should remain missing"
        );
        assert!(kv.get(&ec_id).await.expect("should read store").is_none());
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
    async fn snapshot_upsert_with_generation_writes_without_reading() {
        let lookups = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let graph = KvIdentityGraph::counting("counting-store", lookups.clone());
        let ec_id = snapshot_ec_id();
        graph
            .create(&ec_id, &live_entry())
            .await
            .expect("should seed");
        let snapshot = EcKvSnapshot::Present {
            ec_id: ec_id.clone(),
            entry: Box::new(live_entry()),
            generation: Some(1),
        };
        let updates = [PartnerIdUpdate::new("ssp_x", "uid-1")];

        let outcome = graph
            .upsert_partner_ids_from_snapshot(&ec_id, &updates, snapshot)
            .await;

        assert_eq!(
            lookups.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "a usable generation must avoid the initial read"
        );
        assert_eq!(
            outcome
                .entry_for(&ec_id)
                .and_then(|entry| entry.ids.get("ssp_x"))
                .map(|id| id.uid.as_str()),
            Some("uid-1")
        );
        assert_eq!(
            outcome.generation_for(&ec_id),
            None,
            "a successful write should clear the stale generation"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn snapshot_upsert_unchanged_updates_preserve_generation() {
        let kv = KvIdentityGraph::in_memory("test_store");
        let ec_id = snapshot_ec_id();
        let mut seeded = live_entry();
        apply_partner_id_updates(&mut seeded, &[PartnerIdUpdate::new("ssp_x", "uid-1")]);
        kv.create(&ec_id, &seeded).await.expect("should seed");
        let snapshot = kv.load_snapshot(&ec_id).await;
        assert_eq!(
            snapshot.generation_for(&ec_id),
            Some(1),
            "seeded snapshot should carry its stored generation"
        );

        let outcome = kv
            .upsert_partner_ids_from_snapshot(
                &ec_id,
                &[PartnerIdUpdate::new("ssp_x", "uid-1")],
                snapshot,
            )
            .await;

        assert_eq!(
            outcome.generation_for(&ec_id),
            Some(1),
            "an unchanged merge preserves the usable generation and performs no write"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn snapshot_upsert_refreshes_unavailable_generation_exactly_once() {
        let lookups = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let graph = KvIdentityGraph::counting("counting-store", lookups.clone());
        let ec_id = snapshot_ec_id();
        graph
            .create(&ec_id, &live_entry())
            .await
            .expect("should seed");
        // Finalize-written style snapshot: entry known, generation unavailable.
        let snapshot = EcKvSnapshot::Present {
            ec_id: ec_id.clone(),
            entry: Box::new(live_entry()),
            generation: None,
        };
        let updates = [PartnerIdUpdate::new("ssp_x", "uid-1")];

        let outcome = graph
            .upsert_partner_ids_from_snapshot(&ec_id, &updates, snapshot)
            .await;

        assert_eq!(
            lookups.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "an unavailable generation refreshes exactly once before CAS"
        );
        assert!(
            outcome
                .entry_for(&ec_id)
                .is_some_and(|e| e.ids.contains_key("ssp_x")),
            "refreshing an unavailable generation should persist the partner update"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn snapshot_upsert_gen_unavailable_survives_four_conflicts_then_writes() {
        // A generation-unavailable snapshot (finalize-written style) refreshes
        // once to obtain a usable generation. That refresh must not consume a
        // CAS attempt, so all five write attempts remain: four conflicts
        // followed by a successful fifth write still persist the update.
        let graph = KvIdentityGraph::new(ConflictInjectingEcKv::new(4, false));
        let ec_id = snapshot_ec_id();
        graph
            .create(&ec_id, &live_entry())
            .await
            .expect("should seed");
        let snapshot = EcKvSnapshot::Present {
            ec_id: ec_id.clone(),
            entry: Box::new(live_entry()),
            generation: None,
        };
        let updates = [PartnerIdUpdate::new("ssp_x", "uid-1")];

        let outcome = graph
            .upsert_partner_ids_from_snapshot(&ec_id, &updates, snapshot)
            .await;

        assert_eq!(
            outcome
                .entry_for(&ec_id)
                .and_then(|entry| entry.ids.get("ssp_x"))
                .map(|id| id.uid.as_str()),
            Some("uid-1"),
            "the fifth CAS attempt must still succeed after a refresh and four conflicts"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn snapshot_upsert_cas_conflict_remerges_concurrent_data() {
        let graph = KvIdentityGraph::new(ConflictInjectingEcKv::new(1, true));
        let ec_id = snapshot_ec_id();
        graph
            .create(&ec_id, &live_entry())
            .await
            .expect("should seed");
        let snapshot = graph.load_snapshot(&ec_id).await;
        let updates = [PartnerIdUpdate::new("ssp_x", "uid-1")];

        let outcome = graph
            .upsert_partner_ids_from_snapshot(&ec_id, &updates, snapshot)
            .await;

        let entry = outcome
            .entry_for(&ec_id)
            .expect("should persist re-merged entry");
        assert_eq!(
            entry.ids.get("ssp_x").map(|id| id.uid.as_str()),
            Some("uid-1"),
            "conflict must re-merge our update onto the concurrently revived row"
        );
        assert!(entry.consent.ok, "concurrent revive keeps the row live");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn snapshot_upsert_revalidates_transient_missing_and_persists() {
        // An eventually-consistent point read earlier in the request missed a
        // row that exists. Named routes such as `/auction` never run orphan
        // recovery, so this refresh is the request's only chance to persist the
        // collected partner IDs.
        let kv = KvIdentityGraph::in_memory("test_store");
        let ec_id = snapshot_ec_id();
        kv.create(&ec_id, &live_entry())
            .await
            .expect("should seed live");
        let updates = [PartnerIdUpdate::new("ssp_x", "uid-1")];

        let outcome = kv
            .upsert_partner_ids_from_snapshot(
                &ec_id,
                &updates,
                EcKvSnapshot::Missing {
                    ec_id: ec_id.clone(),
                },
            )
            .await;

        assert_eq!(
            outcome
                .entry_for(&ec_id)
                .and_then(|entry| entry.ids.get("ssp_x").map(|id| id.uid.clone())),
            Some("uid-1".to_owned()),
            "a stale miss must be revalidated before the updates are dropped"
        );
        let (stored, _) = kv
            .get(&ec_id)
            .await
            .expect("should read store")
            .expect("should keep the row");
        assert_eq!(
            stored.ids.get("ssp_x").map(|id| id.uid.as_str()),
            Some("uid-1"),
            "the revalidated update must reach the store"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn snapshot_upsert_confirmed_missing_still_never_creates() {
        // Revalidation only changes what a *stale* miss does. A row that is
        // genuinely absent on the refresh must stay absent.
        let kv = KvIdentityGraph::in_memory("test_store");
        let ec_id = snapshot_ec_id();
        let updates = [PartnerIdUpdate::new("ssp_x", "uid-1")];

        let outcome = kv
            .upsert_partner_ids_from_snapshot(
                &ec_id,
                &updates,
                EcKvSnapshot::Missing {
                    ec_id: ec_id.clone(),
                },
            )
            .await;

        assert!(
            matches!(outcome, EcKvSnapshot::Missing { .. }),
            "a confirmed miss must stay missing"
        );
        assert!(
            kv.get(&ec_id).await.expect("should read store").is_none(),
            "must not create a root entry for a missing key"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn snapshot_upsert_failed_snapshot_is_not_revalidated() {
        // A lookup that already errored is not retried on the hot path, even
        // though the row exists.
        let kv = KvIdentityGraph::in_memory("test_store");
        let ec_id = snapshot_ec_id();
        kv.create(&ec_id, &live_entry())
            .await
            .expect("should seed live");
        let updates = [PartnerIdUpdate::new("ssp_x", "uid-1")];

        let outcome = kv
            .upsert_partner_ids_from_snapshot(
                &ec_id,
                &updates,
                EcKvSnapshot::Failed {
                    ec_id: ec_id.clone(),
                },
            )
            .await;

        assert!(
            matches!(outcome, EcKvSnapshot::Failed { .. }),
            "a failed lookup must not be retried by partner enrichment"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn snapshot_upsert_rejects_tombstone() {
        let kv = KvIdentityGraph::in_memory("test_store");
        let ec_id = snapshot_ec_id();
        kv.create(&ec_id, &KvEntry::tombstone(1000))
            .await
            .expect("should seed tombstone");
        let snapshot = kv.load_snapshot(&ec_id).await;
        let updates = [PartnerIdUpdate::new("ssp_x", "uid-1")];

        let outcome = kv
            .upsert_partner_ids_from_snapshot(&ec_id, &updates, snapshot)
            .await;

        assert!(
            outcome
                .entry_for(&ec_id)
                .is_some_and(|entry| entry.ids.is_empty()),
            "a tombstone must reject partner enrichment"
        );
        let (stored, _) = kv
            .get(&ec_id)
            .await
            .expect("should read store")
            .expect("should keep the tombstone");
        assert!(stored.ids.is_empty(), "no update should reach the store");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn snapshot_upsert_store_failure_returns_failed_not_request_local() {
        let graph = KvIdentityGraph::new(WriteFailingEcKv::new());
        let ec_id = snapshot_ec_id();
        let snapshot = EcKvSnapshot::Present {
            ec_id: ec_id.clone(),
            entry: Box::new(live_entry()),
            generation: Some(1),
        };
        let updates = [PartnerIdUpdate::new("ssp_x", "uid-1")];

        let outcome = graph
            .upsert_partner_ids_from_snapshot(&ec_id, &updates, snapshot)
            .await;

        assert!(
            matches!(outcome, EcKvSnapshot::Failed { .. }),
            "a store write failure must not claim request-local IDs were persisted"
        );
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
    async fn key_exists_confirmed_distinguishes_absence_from_a_stale_point_read() {
        let graph = KvIdentityGraph::stale_lookup("stale-store", 1);
        let ec_id = snapshot_ec_id();
        graph
            .create(&ec_id, &live_entry())
            .await
            .expect("should seed live");

        assert!(
            graph
                .get(&ec_id)
                .await
                .expect("should read store")
                .is_none(),
            "the first point read is stale by construction"
        );
        assert!(
            graph
                .key_exists_confirmed(&ec_id)
                .await
                .expect("should list the store"),
            "the list API must still see a row the point read missed"
        );

        let absent = KvIdentityGraph::in_memory("empty-store");
        assert!(
            !absent
                .key_exists_confirmed(&ec_id)
                .await
                .expect("should list the store"),
            "an empty store must prove absence"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn snapshot_upsert_keeps_add_confirmed_present_when_refresh_misses() {
        // The page-load write records its successful `Add` create as `Present`
        // without a generation. EID ingestion refreshes that snapshot to obtain one; on an
        // eventually-consistent store the refresh can miss. Enrichment is best
        // effort, so the miss must not retract the confirmed create — otherwise
        // finalization suppresses the `ts-ec` cookie for a root that was written.
        let graph = KvIdentityGraph::in_memory("empty-store");
        let ec_id = snapshot_ec_id();
        let add_confirmed = EcKvSnapshot::Present {
            ec_id: ec_id.clone(),
            entry: Box::new(live_entry()),
            generation: None,
        };
        let updates = [PartnerIdUpdate::new("ssp_x", "uid-1")];

        let outcome = graph
            .upsert_partner_ids_from_snapshot(&ec_id, &updates, add_confirmed)
            .await;

        assert!(
            outcome.entry_for(&ec_id).is_some(),
            "an Add-confirmed row must survive a non-authoritative refresh miss"
        );
        assert!(
            graph
                .get(&ec_id)
                .await
                .expect("should read store")
                .is_none(),
            "a missed refresh must not create or overwrite a root"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn snapshot_upsert_keeps_add_confirmed_present_when_refresh_fails() {
        let graph = KvIdentityGraph::failing("failing-store");
        let ec_id = snapshot_ec_id();
        let add_confirmed = EcKvSnapshot::Present {
            ec_id: ec_id.clone(),
            entry: Box::new(live_entry()),
            generation: None,
        };
        let updates = [PartnerIdUpdate::new("ssp_x", "uid-1")];

        let outcome = graph
            .upsert_partner_ids_from_snapshot(&ec_id, &updates, add_confirmed)
            .await;

        assert!(
            outcome.entry_for(&ec_id).is_some(),
            "a read failure is not evidence of absence and must not retract the create"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn snapshot_upsert_without_proof_still_reports_a_refresh_miss() {
        // No prior proof of existence: a `NotRead` snapshot that refreshes into
        // a miss must stay `Missing` so finalization can run orphan recovery.
        let graph = KvIdentityGraph::in_memory("empty-store");
        let ec_id = snapshot_ec_id();
        let updates = [PartnerIdUpdate::new("ssp_x", "uid-1")];

        let outcome = graph
            .upsert_partner_ids_from_snapshot(&ec_id, &updates, EcKvSnapshot::NotRead)
            .await;

        assert!(
            matches!(outcome, EcKvSnapshot::Missing { .. }),
            "an unproven refresh miss must remain a miss"
        );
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
            let store = ConflictInjectingEcKv::new(MAX_CAS_RETRIES + 1, false);
            store.seed_tombstone(&ec_id).await;
            KvIdentityGraph::new(store)
                .create_or_revive(&ec_id, &live_entry())
                .await
                .expect_err("should exhaust CAS retries")
        };
        let cas_upsert = {
            let store = ConflictInjectingEcKv::new(MAX_CAS_RETRIES + 1, false);
            store.seed_live(&ec_id).await;
            KvIdentityGraph::new(store)
                .upsert_partner_id(&ec_id, "partner", "uid")
                .await
                .expect_err("should exhaust CAS retries")
        };
        let cas_if_exists = {
            let store = ConflictInjectingEcKv::new(MAX_CAS_RETRIES + 1, false);
            store.seed_live(&ec_id).await;
            KvIdentityGraph::new(store)
                .upsert_partner_id_if_exists(&ec_id, "partner", "uid")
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
    async fn write_withdrawal_tombstone_ignores_an_identity_the_store_does_not_hold() {
        let kv = KvIdentityGraph::in_memory("test_store");
        let ec_id = format!("{}.ABC123", "b".repeat(64));

        assert_eq!(
            kv.write_withdrawal_tombstone(&ec_id, drop)
                .await
                .expect("should resolve the withdrawal"),
            TombstoneOutcome::UnknownIdentity,
            "an identity that was never issued has nothing to withdraw"
        );
        assert!(
            kv.get(&ec_id).await.expect("should read back").is_none(),
            "should not create a row for an identity the store never held"
        );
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
            kv.upsert_partner_id_if_exists(&ec_id, "partner", "uid")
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

    #[tokio::test(flavor = "current_thread")]
    async fn a_longer_key_does_not_answer_for_the_identity_it_starts_with() {
        let kv = KvIdentityGraph::in_memory("test_store");
        let ec_id = format!("{}.ABC123", "7".repeat(64));
        // Only a longer key exists. The identity itself was never issued, so a
        // check that matched by prefix would report it as held and tombstone it.
        kv.create(&format!("{ec_id}trailing"), &live_entry())
            .await
            .expect("should create");

        assert!(
            !kv.key_exists_confirmed(&ec_id).await.expect("should check"),
            "a longer key is a different identity"
        );
        assert_eq!(
            kv.write_withdrawal_tombstone(&ec_id, drop)
                .await
                .expect("should resolve the withdrawal"),
            TombstoneOutcome::UnknownIdentity,
            "should not tombstone an identity the store never held"
        );
        assert!(
            kv.get(&ec_id).await.expect("should read back").is_none(),
            "should not create a row via a prefix match"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn key_exists_confirmed_distinguishes_held_identities() {
        let kv = KvIdentityGraph::in_memory("test_store");
        let held = format!("{}.ABC123", "d".repeat(64));
        let sibling = format!("{}.ZZZ999", "d".repeat(64));
        kv.create(&held, &live_entry())
            .await
            .expect("should create");

        assert!(
            kv.key_exists_confirmed(&held).await.expect("should check"),
            "should confirm a held identity"
        );
        assert!(
            !kv.key_exists_confirmed(&sibling)
                .await
                .expect("should check"),
            "a different suffix under the same hash is a different identity"
        );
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
    async fn clear_withdrawal_marker_accepts_concurrent_removal_after_delete_error() {
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        let operations = Arc::new(RecordedEcKvOperations::default());
        let kv = KvIdentityGraph::new(RecordingEcKv::with_marker_delete_failure(operations, true));
        kv.create(&ec_id, &live_entry())
            .await
            .expect("should create live entry");
        tombstone_via_page_load(&kv, &ec_id).await;

        kv.clear_withdrawal_marker(&ec_id)
            .await
            .expect("should accept a marker removed by another request");

        assert!(
            !kv.withdrawal_marker_exists(&ec_id, checked_current_timestamp())
                .await
                .expect("should confirm marker removal"),
            "completion marker should remain absent"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn clear_withdrawal_marker_preserves_delete_error_when_marker_remains() {
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        let operations = Arc::new(RecordedEcKvOperations::default());
        let kv = KvIdentityGraph::new(RecordingEcKv::with_marker_delete_failure(operations, false));
        kv.create(&ec_id, &live_entry())
            .await
            .expect("should create live entry");
        tombstone_via_page_load(&kv, &ec_id).await;

        assert!(
            kv.clear_withdrawal_marker(&ec_id).await.is_err(),
            "a marker that remains after delete failure should block revival"
        );
        assert!(
            kv.withdrawal_marker_exists(&ec_id, checked_current_timestamp())
                .await
                .expect("should confirm marker remains"),
            "completion marker should remain present"
        );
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
    async fn tombstone_existing_from_snapshot_retries_cas_conflict() {
        let graph = KvIdentityGraph::new(ConflictInjectingEcKv::new(1, false));
        let ec_id = snapshot_ec_id();
        graph
            .create(&ec_id, &live_entry())
            .await
            .expect("should seed");
        let snapshot = graph.load_snapshot(&ec_id).await;

        let outcome = graph
            .tombstone_existing_from_snapshot(&ec_id, snapshot)
            .await;

        assert!(
            outcome
                .entry_for(&ec_id)
                .is_some_and(|entry| !entry.consent.ok),
            "should retry the conflict and persist the tombstone"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tombstone_gen_unavailable_survives_four_conflicts_then_writes() {
        // A generation-unavailable snapshot refreshes once before its CAS. That
        // refresh must not spend a CAS attempt, so a withdrawal tombstone still
        // persists after four conflicts and a successful fifth write.
        let graph = KvIdentityGraph::new(ConflictInjectingEcKv::new(4, false));
        let ec_id = snapshot_ec_id();
        graph
            .create(&ec_id, &live_entry())
            .await
            .expect("should seed");
        let snapshot = EcKvSnapshot::Present {
            ec_id: ec_id.clone(),
            entry: Box::new(live_entry()),
            generation: None,
        };

        let outcome = graph
            .tombstone_existing_from_snapshot(&ec_id, snapshot)
            .await;

        assert!(
            outcome
                .entry_for(&ec_id)
                .is_some_and(|entry| !entry.consent.ok),
            "the fifth CAS attempt must persist the tombstone after a refresh and four conflicts"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tombstone_existing_from_snapshot_returns_failed_after_cas_exhaustion() {
        // Every CAS attempt loses its race, so the row stays live with consent
        // granted while the browser cookie is already cleared. The caller must
        // see a failure it can report rather than a silent no-op.
        let graph = KvIdentityGraph::new(ConflictInjectingEcKv::new(MAX_CAS_RETRIES, false));
        let ec_id = snapshot_ec_id();
        graph
            .create(&ec_id, &live_entry())
            .await
            .expect("should seed");
        let snapshot = graph.load_snapshot(&ec_id).await;

        let outcome = graph
            .tombstone_existing_from_snapshot(&ec_id, snapshot)
            .await;

        assert!(
            matches!(outcome, EcKvSnapshot::Failed { .. }),
            "CAS exhaustion must report a failed withdrawal"
        );
        let (stored, _) = graph
            .get(&ec_id)
            .await
            .expect("should read store")
            .expect("row should remain");
        assert!(
            stored.consent.ok,
            "the row is still live, which is exactly why the failure must be reported"
        );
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
    async fn tombstone_existing_from_snapshot_noop_when_row_disappears_on_retry() {
        let store = DisappearOnConflictEcKv::new(1);
        store.seed_live(&snapshot_ec_id()).await;
        let graph = KvIdentityGraph::new(store);
        let ec_id = snapshot_ec_id();
        let snapshot = graph.load_snapshot(&ec_id).await;

        let outcome = graph
            .tombstone_existing_from_snapshot(&ec_id, snapshot)
            .await;

        assert!(
            matches!(outcome, EcKvSnapshot::Missing { .. }),
            "a row that disappears during retry becomes a no-op"
        );
        assert!(
            graph
                .get(&ec_id)
                .await
                .expect("should read store")
                .is_none(),
            "must not recreate the disappeared key"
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
        let graph = KvIdentityGraph::new(ConflictInjectingEcKv::new(1, true));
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
    async fn tombstone_existing_from_snapshot_succeeds_without_backend_for_tombstone() {
        let graph = KvIdentityGraph::failing("unavailable-store");
        let ec_id = snapshot_ec_id();
        let snapshot = EcKvSnapshot::Present {
            ec_id: ec_id.clone(),
            entry: Box::new(KvEntry::tombstone(1_000)),
            generation: Some(3),
        };

        let outcome = graph
            .tombstone_existing_from_snapshot(&ec_id, snapshot.clone())
            .await;

        assert_eq!(
            outcome, snapshot,
            "authoritative tombstone should not touch unavailable backend"
        );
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
    async fn withdrawal_failed_clock_does_not_create_absent_root() {
        let operations = Arc::new(RecordedEcKvOperations::default());
        let graph = KvIdentityGraph::new(RecordingEcKv::new(Arc::clone(&operations)));
        let ec_id = snapshot_ec_id();
        graph
            .write_withdrawal_marker(&ec_id, 1000)
            .await
            .expect("should seed a marker without a root");
        operations.reset();
        let missing = graph.load_snapshot(&ec_id).await;

        let outcome = graph
            .tombstone_unproven_missing(&ec_id, missing, None)
            .await;

        assert!(
            matches!(outcome, EcKvSnapshot::Missing { .. }),
            "absent root should remain missing"
        );
        assert!(
            graph
                .get(&ec_id)
                .await
                .expect("should read absent root")
                .is_none(),
            "clock failure must not mint an unknown root"
        );
        assert_eq!(
            operations.exact_check_count(),
            1,
            "should prove root absence despite the marker"
        );
        assert!(
            operations.inserts().is_empty(),
            "absent identity should cause no writes"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn withdrawal_failed_clock_stale_miss_tombstones_live_root() {
        let operations = Arc::new(RecordedEcKvOperations::default());
        let graph = KvIdentityGraph::new(RecordingEcKv::with_stale_lookups(
            Arc::clone(&operations),
            1,
        ));
        let ec_id = snapshot_ec_id();
        graph
            .create(&ec_id, &concurrent_live_entry())
            .await
            .expect("should seed a live row with partner IDs");
        graph
            .write_withdrawal_marker(&ec_id, 1000)
            .await
            .expect("should seed a completion marker left after root recreation");
        operations.reset();
        let missing = graph.load_snapshot(&ec_id).await;
        assert!(
            matches!(missing, EcKvSnapshot::Missing { .. }),
            "should reproduce a stale point-read miss for the live row"
        );

        // None is the checked clock's failure result, not Unix epoch zero.
        let outcome = graph
            .tombstone_unproven_missing(&ec_id, missing, None)
            .await;

        let (stored, generation) = graph
            .get(&ec_id)
            .await
            .expect("should read back persisted withdrawal")
            .expect("should retain the root");
        assert!(
            !stored.consent.ok,
            "an unusable clock must not let a marker suppress withdrawal"
        );
        assert!(
            stored.ids.is_empty(),
            "withdrawal should clear stored partner IDs"
        );
        assert_eq!(
            generation, 2,
            "withdrawal should write the existing root once"
        );
        assert!(
            outcome
                .entry_for(&ec_id)
                .is_some_and(|entry| !entry.consent.ok),
            "clock failure should not fail a strongly confirmed withdrawal"
        );
        assert_eq!(
            operations.exact_check_count(),
            1,
            "should strongly check the root"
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
            "should write only the root tombstone and its completion marker"
        );
    }
    #[test]
    fn legacy_provider_expiries_are_clamped_to_a_stable_row_deadline_on_read() {
        for expiry in [serde_json::Value::Null, serde_json::json!(u64::MAX)] {
            let mut row =
                serde_json::to_value(KvEntry::minimal("ids.example.com", "old-uid", 1000))
                    .expect("should encode row");
            row["ids"]["ids.example.com"]["eids"] = serde_json::json!([{"uids":[{
                "id":"old-uid", "atype":1, "owner":"old-provider", "exp":expiry
            }]}]);
            let bytes = serde_json::to_vec(&row).expect("should encode legacy row");
            let read = KvIdentityGraph::deserialize_entry("test", "example-ec", &bytes)
                .expect("should read legacy row");
            let expiry = read.ids["ids.example.com"].eids()[0].uids()[0].expiry();
            assert_eq!(
                expiry,
                Expiry::At(
                    UnixSeconds::new(1000)
                        .saturating_add_secs(crate::ec::eid_types::MAX_EXPIRY_SECS)
                ),
                "should clamp legacy expiry to row creation plus the existing maximum"
            );
            let reread = KvIdentityGraph::deserialize_entry(
                "test",
                "example-ec",
                &serde_json::to_vec(&read).expect("should encode normalized row"),
            )
            .expect("should reread row");
            assert_eq!(
                reread, read,
                "should never extend lifetime when rereading the row"
            );
        }
    }

    fn orphan_provider_row() -> KvEntry {
        let mut row = serde_json::to_value(KvEntry::minimal("ids.example.com", "orphan-uid", 1000))
            .expect("should encode row");
        row["ids"]["ids.example.com"]["eids"] = serde_json::json!([{"uids":[{"id":"orphan-uid","atype":1,"owner":"removed-provider"}]}]);
        serde_json::from_value(row).expect("should build orphan row")
    }

    #[tokio::test(flavor = "current_thread")]
    async fn configured_page_commit_returns_the_same_pruned_row_it_writes() {
        let graph = KvIdentityGraph::in_memory("configured-create").with_provider_config(&[]);
        let permit = crate::ec::page_load::NavigationPermit::for_test()
            .confirm(http::StatusCode::OK)
            .expect("should allow write");
        let returned = graph
            .commit_page_load(
                permit,
                "example-ec",
                RowChange::Create(orphan_provider_row()),
            )
            .await
            .expect("should commit page row");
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
    async fn every_graph_writer_prunes_unconfigured_provider_uids() {
        for operation in [
            "create", "revive", "upsert", "batch", "snapshot", "cluster", "page", "after",
        ] {
            let raw_graph = KvIdentityGraph::in_memory(operation);
            let row = orphan_provider_row();
            let graph = raw_graph.clone().with_provider_config(&[]);
            if operation == "create" {
                graph
                    .create("example-ec", &row)
                    .await
                    .expect("should create");
            } else if operation == "revive" {
                graph
                    .create_or_revive("example-ec", &row)
                    .await
                    .expect("should create or revive");
            } else {
                raw_graph
                    .create("example-ec", &row)
                    .await
                    .expect("should seed the legacy row");
                let snapshot = raw_graph.load_snapshot("example-ec").await;
                match operation {
                    "upsert" => graph
                        .upsert_partner_id("example-ec", "browser.example.com", "browser-uid")
                        .await
                        .expect("should upsert"),
                    "batch" => {
                        graph
                            .upsert_partner_id_if_exists(
                                "example-ec",
                                "browser.example.com",
                                "browser-uid",
                            )
                            .await
                            .expect("should batch upsert");
                    }
                    "snapshot" => {
                        let returned = graph
                            .upsert_partner_ids_from_snapshot(
                                "example-ec",
                                &[PartnerIdUpdate::new("browser.example.com", "browser-uid")],
                                snapshot,
                            )
                            .await;
                        assert!(
                            !returned
                                .entry_for("example-ec")
                                .expect("should return row")
                                .ids
                                .contains_key("ids.example.com"),
                            "should sanitize the returned enrichment snapshot"
                        );
                    }
                    "cluster" => {
                        graph
                            .evaluate_cluster("example-ec", &row, 1)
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
                                "example-ec",
                                RowChange::Update {
                                    entry: row,
                                    expected: Generation::of(&snapshot, "example-ec")
                                        .expect("should have generation"),
                                },
                            )
                            .await
                            .expect("should update page row");
                    }
                    "after" => graph
                        .commit_after_response(
                            AfterResponseWrite::for_test(),
                            "example-ec",
                            &row,
                            Generation::of(&snapshot, "example-ec")
                                .expect("should have generation"),
                        )
                        .await
                        .expect("should update after response"),
                    _ => panic!("should use a covered writer"),
                }
            }
            let raw = graph
                .lookup_raw("example-ec")
                .await
                .expect("should read raw store")
                .expect("should persist row");
            assert!(
                !String::from_utf8_lossy(&raw.body).contains("orphan-uid"),
                "should prune provider UID and alias on {operation}"
            );
        }
    }

    #[test]
    fn provider_read_preserves_near_expiry_and_new_acquisition_on_an_old_row() {
        let maximum = crate::ec::eid_types::MAX_EXPIRY_SECS;
        for (acquired, expiry, expected) in [
            (None, Some(1100), 1100),
            (Some(9000), None, 9000 + maximum),
            (Some(9000), Some(u64::MAX), 9000 + maximum),
        ] {
            let mut row = serde_json::to_value(orphan_provider_row()).expect("should encode row");
            let uid = &mut row["ids"]["ids.example.com"]["eids"][0]["uids"][0];
            uid["acquired_at"] = serde_json::json!(acquired);
            uid["exp"] = serde_json::json!(expiry);
            let read = KvIdentityGraph::deserialize_entry(
                "test",
                "example-ec",
                &serde_json::to_vec(&row).expect("should encode fixture"),
            )
            .expect("should read row");
            assert_eq!(
                read.ids["ids.example.com"].eids()[0].uids()[0].expiry(),
                Expiry::At(UnixSeconds::new(expected)),
                "should preserve earlier expiry and use acquisition time for newer IDs"
            );
        }
    }
}
