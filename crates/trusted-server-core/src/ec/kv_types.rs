//! KV identity graph schema types.
//!
//! These types define the JSON schema stored in the EC record store for the
//! EC identity graph. Each EC ID (`{64hex}.{6alnum}`) maps to a [`KvEntry`]
//! containing consent state, geo location, and accumulated partner IDs.
//!
//! The schema is versioned (`v: 1`) to allow future migrations.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::value::RawValue;
use sha2::{Digest as _, Sha256};

use super::eid_types::{
    AgentType, EidFields, Expiry, MAX_EID_FIELD_BYTES, MAX_EXPIRY_SECS, ProviderId, RawJson,
    UidValue, UnixSeconds, optional_exp,
};
use super::registry::{PULL_SYNC_PROVIDER_ID_PREFIX, PartnerConfig, PartnerRegistry};
use crate::consent::ConsentContext;
use crate::geo::GeoInfo;

/// Current schema version for KV entries.
pub const SCHEMA_VERSION: u8 = 1;

// Unsupported schema versions fail closed on read. Future schema bumps must
// add an explicit lazy migration or backfill path before changing this value.

/// Maximum number of publisher-domain entries accepted in
/// [`KvPubProperties::seen_domains`].
///
/// New entries seed this set with the creation domain only. Runtime organic
/// requests no longer append domains.
pub const MAX_SEEN_DOMAINS: usize = 50;

/// Maximum allowed hostname length for publisher domains stored in KV.
pub const MAX_STORED_DOMAIN_LENGTH: usize = 255;

/// Maximum allowed length (in bytes) for a partner UID across all sync
/// mechanisms (pixel, batch, pull) and browser ingest. Defined centrally to
/// ensure consistent validation.
///
/// Builds before identity providers reject a row holding a longer UID, so
/// these writers stay at this limit until rollback past them is no longer
/// supported; only provider writes use [`MAX_STORED_UID_LENGTH`].
pub const MAX_UID_LENGTH: usize = 512;

/// Maximum length (in bytes) of a UID a row may hold: the limit for identity
/// provider writes and for reading stored rows. Sized for `LiveRamp` envelopes
/// (about 700 bytes).
pub const MAX_STORED_UID_LENGTH: usize = 1024;

/// How long a provider opt-out keeps that provider from being called again,
/// in seconds (30 days).
pub const OPT_OUT_MEMORY_SECONDS: u64 = 30 * 24 * 60 * 60;

/// Most UID hashes the row keeps with one remembered opt-out.
pub const MAX_OPT_OUT_UID_HASHES: usize = 16;

/// Short hash of a UID known when a provider's opt-out was remembered.
///
/// The row keeps hashes rather than the opted-out UIDs themselves: they only
/// need to recognise a cookie that repeats one.
#[must_use]
pub fn opt_out_uid_hash(uid: &str) -> String {
    let digest = Sha256::digest(uid.as_bytes());
    hex::encode(&digest[..8])
}

/// How long the row keeps the time of a provider's latest reported opt-out, in
/// seconds (one day): far longer than any lookup stays in flight.
pub const REVOCATION_MEMORY_SECONDS: u64 = 24 * 60 * 60;

/// Retry interval after a provider failure (five minutes).
///
/// Bounds repeated calls while allowing recovery from a transient outage.
pub(crate) const FAILURE_RETRY_SECONDS: u64 = 5 * 60;

/// Retry interval after a provider reports no matching ID (one hour).
///
/// A known miss is retried less often than a transient failure, at the cost
/// of delaying discovery of a newly available ID by up to an hour.
pub(crate) const NO_MATCH_RETRY_SECONDS: u64 = 60 * 60;

/// Full KV entry stored as the body of an EC identity graph record.
///
/// **KV key:** Full EC ID (`{64hex}.{6alnum}`).
/// **KV value:** JSON-serialized `KvEntry` (at most [`MAX_ENTRY_BYTES`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KvEntry {
    /// Schema version — always [`SCHEMA_VERSION`].
    pub v: u8,
    /// Unix timestamp (seconds) of initial entry creation.
    pub created: u64,
    /// Consent state sub-object.
    pub consent: KvConsent,
    /// Geo location sub-object.
    pub geo: KvGeo,
    /// Creation-time publisher property metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pub_properties: Option<KvPubProperties>,
    /// Device class signals (TLS handshake, UA platform).
    /// Written once on creation — never updated after.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<KvDevice>,
    /// Network cluster disambiguation data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<KvNetwork>,
    /// Map of partner ID namespace → UID record.
    /// Populated by pixel sync, batch sync, and pull sync operations.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ids: BTreeMap<String, KvPartnerId>,
    /// Provider ID → Unix time until which that provider's opt-out is
    /// honoured without calling the provider again.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub opt_outs: BTreeMap<ProviderId, u64>,
    /// Provider ID → hashes ([`opt_out_uid_hash`]) of the UIDs known for the
    /// provider when its server reported the remembered opt-out, and, after a
    /// newer report restarted it, those that report knew first. Cookies
    /// holding only these UIDs are not an opt-back-in.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub opt_out_uids: BTreeMap<ProviderId, Vec<String>>,
    /// Provider ID → Unix time of the latest opt-out the provider reported,
    /// from its cookies or its server, that removed its sources from the row.
    /// A lookup dispatched before that opt-out is discarded rather than
    /// written over it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub revocations: BTreeMap<ProviderId, u64>,
    /// Provider ID → Unix time before which a `NoMatch` or failed lookup is not retried.
    ///
    /// Older readers ignore this field and drop it on rewrite.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub retry_after: BTreeMap<ProviderId, u64>,
}

/// Consent state within a KV entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KvConsent {
    /// Raw TCF v2 consent string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tcf: Option<String>,
    /// Raw GPP consent string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpp: Option<String>,
    /// GPP section IDs the CMP declared applicable (`__gpp_sid`), stored
    /// with `gpp` so batch sync decodes it as a request does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpp_sid: Option<Vec<i32>>,
    /// `true` for a live entry, `false` for a withdrawal tombstone.
    pub ok: bool,
    /// Unix timestamp (seconds) of last consent state change.
    pub updated: u64,
    /// Random marker that [`KvIdentityGraph::create_or_revive`] writes into
    /// every row it writes, as when a withdrawn EC ID is granted consent
    /// again; `None` on a row it never wrote.
    ///
    /// Every other write keeps it. Lookups record it at dispatch, and their
    /// results are discarded when the row's marker has changed by the write,
    /// so IDs from before the withdrawal are not restored. It is random
    /// rather than a time, so a revival is told apart whatever clocks stamped
    /// the rows, even within one second.
    ///
    /// [`KvIdentityGraph::create_or_revive`]: super::kv::KvIdentityGraph::create_or_revive
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revival: Option<u64>,
}

/// Geo location within a KV entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KvGeo {
    /// ISO 3166-1 alpha-2 country code (e.g. `"US"`).
    pub country: String,
    /// ISO 3166-2 region code (e.g. `"CA"` for California).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// Autonomous System Number (e.g. `7922` = Comcast).
    /// Primary signal for distinguishing home ISP vs. corporate VPN.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asn: Option<u32>,
    /// DMA/metro code (e.g. `807` = San Francisco).
    /// Market-level targeting signal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dma: Option<i64>,
}

/// Maximum serialized size of a KV entry body. Every writer refuses a larger
/// row; only the page-load planner trims entries to fit.
pub const MAX_ENTRY_BYTES: usize = 16 * 1024;

/// A partner ID record within a KV entry, keyed by source domain.
///
/// `uid` is always present so older readers keep working. Records written by
/// an identity provider also carry full-fidelity `eids`; new code reads
/// `eids` whenever it is non-empty and treats `uid` as derived.
///
/// Deserialization is lenient (see [`ReadSkips`]): it never fails on the
/// record's own content, and [`KvEntry::drop_unreadable_ids`] removes a
/// record it could not read.
///
/// Equality also compares the read bookkeeping (what was unreadable or
/// skipped), so a record fresh from a read equals another only after
/// [`KvEntry::drop_unreadable_ids`] has taken that bookkeeping from both.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct KvPartnerId {
    /// First live UID of `eids`, or the single UID for records written by
    /// browser ingest, batch sync or older versions.
    pub uid: String,
    /// Full-fidelity entries written by a provider.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    eids: Vec<KvEid>,
    /// Whether the stored record could not be read, or held provider entries
    /// none of which could be read.
    #[serde(skip)]
    unreadable: bool,
    /// Stored values the read left out of this record.
    #[serde(skip)]
    skipped: ReadSkips,
}

/// Stored values a lenient row read left out.
///
/// A row written by a later build, or kept across a rollback, can hold values
/// this build rejects: an unknown `mm`, or a UID, `ext`, `inserter` or
/// `matcher` over a limit this build lowered. The read skips each such value
/// alone and keeps the rest of the row. [`KvEntry::drop_unreadable_ids`]
/// returns the totals so the caller can log them.
///
/// The next write of the row persists it without the skipped values.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReadSkips {
    /// Source domains of the partner records removed, in key order: each was
    /// unreadable, or left without a UID this build can hold.
    pub removed: Vec<String>,
    /// Provider EID entries that could not be read or arrived with no UIDs.
    /// An entry left empty because every UID in it was skipped is removed
    /// too, but counted only in [`Self::uids`].
    pub eids: usize,
    /// UIDs that could not be read, including any over
    /// [`MAX_STORED_UID_LENGTH`].
    pub uids: usize,
    /// Invalid `mm`, `ext`, `inserter`, `matcher` or `refresh` values read as
    /// absent.
    pub fields: usize,
}

impl ReadSkips {
    /// Whether the read left nothing out.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Number of partner records removed.
    #[must_use]
    pub fn records(&self) -> usize {
        self.removed.len()
    }
}

impl<'de> Deserialize<'de> for KvPartnerId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Box::<RawValue>::deserialize(deserializer)?;
        Ok(serde_json::from_str::<StoredPartnerId>(raw.get())
            .map_or_else(|_| Self::unreadable(), StoredPartnerId::read))
    }
}

/// Stored shape of [`KvPartnerId`], with each entry kept raw so one invalid
/// entry is skipped alone.
///
/// `uid` is kept raw too: a provider record derives it from `eids`, so an
/// invalid mirror there must not cost the record its provider UIDs.
#[derive(Deserialize)]
struct StoredPartnerId {
    #[serde(default)]
    uid: Option<Box<RawValue>>,
    #[serde(default)]
    eids: Vec<Box<RawValue>>,
}

impl StoredPartnerId {
    fn read(self) -> KvPartnerId {
        let mut skipped = ReadSkips::default();
        let eids: Vec<KvEid> = self
            .eids
            .iter()
            .filter_map(|raw| read_eid(raw, &mut skipped))
            .collect();
        // A provider record derives `uid` from its first surviving UID, so an
        // invalid stored mirror never leaves it empty.
        let uid = if self.eids.is_empty() {
            self.uid
                .as_deref()
                .and_then(|raw| serde_json::from_str::<String>(raw.get()).ok())
        } else {
            eids.first()
                .and_then(|eid| eid.uids.first())
                .map(|uid| uid.id().as_str().to_owned())
        };
        // A legacy record without a valid `uid`, or a provider record whose
        // entries all failed, is unreadable: the latter must not fall back to
        // its stale stored mirror.
        let unreadable = uid.is_none();
        KvPartnerId {
            uid: uid.unwrap_or_default(),
            unreadable,
            eids,
            skipped,
        }
    }
}

/// Stored shape of [`KvEid`]: optional fields and UIDs kept raw so each
/// invalid one is skipped alone.
#[derive(Deserialize)]
struct StoredEid {
    #[serde(default)]
    inserter: Option<Box<RawValue>>,
    #[serde(default)]
    matcher: Option<Box<RawValue>>,
    #[serde(default)]
    mm: Option<Box<RawValue>>,
    #[serde(default)]
    ext: Option<Box<RawValue>>,
    uids: Vec<Box<RawValue>>,
}

/// Stored shape of [`KvUid`], with `ext` kept raw so an invalid one is read as
/// absent. Any other invalid value skips the UID.
#[derive(Deserialize)]
struct StoredUid {
    id: UidValue,
    atype: AgentType,
    #[serde(default)]
    ext: Option<Box<RawValue>>,
    #[serde(default)]
    owner: Option<ProviderId>,
    #[serde(
        default,
        rename = "exp",
        deserialize_with = "optional_exp::deserialize"
    )]
    expiry: Expiry,
    #[serde(default)]
    refresh: Option<Box<RawValue>>,
}

/// Reads one stored EID entry, or `None` when it cannot be read or holds no
/// readable UID.
fn read_eid(raw: &RawValue, skipped: &mut ReadSkips) -> Option<KvEid> {
    let Ok(stored) = serde_json::from_str::<StoredEid>(raw.get()) else {
        skipped.eids += 1;
        return None;
    };
    if stored.uids.is_empty() {
        skipped.eids += 1;
        return None;
    }
    let uids: Vec<KvUid> = stored
        .uids
        .iter()
        .filter_map(|raw| read_uid(raw, skipped))
        .collect();
    if uids.is_empty() {
        return None;
    }
    let fields = EidFields {
        inserter: read_eid_field(stored.inserter.as_deref(), skipped),
        matcher: read_eid_field(stored.matcher.as_deref(), skipped),
        mm: read_optional(stored.mm.as_deref(), skipped),
        ext: read_optional(stored.ext.as_deref(), skipped),
    };
    Some(KvEid::new(fields, uids))
}

/// Reads one stored UID, or `None` when it cannot be read.
fn read_uid(raw: &RawValue, skipped: &mut ReadSkips) -> Option<KvUid> {
    let Ok(stored) = serde_json::from_str::<StoredUid>(raw.get()) else {
        skipped.uids += 1;
        return None;
    };
    Some(KvUid {
        id: stored.id,
        atype: stored.atype,
        ext: read_optional(stored.ext.as_deref(), skipped),
        owner: stored.owner,
        expiry: stored.expiry,
        // An invalid refresh state drops only that state and keeps the UID
        // (§6.3).
        refresh: read_refresh(stored.refresh.as_deref(), skipped),
        derived: None,
    })
}

/// Reads an optional stored value, counting an invalid one and reading it as
/// absent.
fn read_optional<T: de::DeserializeOwned>(
    raw: Option<&RawValue>,
    skipped: &mut ReadSkips,
) -> Option<T> {
    let value = serde_json::from_str(raw?.get()).ok();
    if value.is_none() {
        skipped.fields += 1;
    }
    value
}

/// Reads stored refresh state, reading one whose state provider validation
/// would not store as absent.
fn read_refresh(raw: Option<&RawValue>, skipped: &mut ReadSkips) -> Option<KvRefresh> {
    let refresh: KvRefresh = read_optional(raw, skipped)?;
    if !KvRefresh::is_usable_state(&refresh.state) {
        skipped.fields += 1;
        return None;
    }
    Some(refresh)
}

/// Reads a stored `inserter` or `matcher`, reading one over
/// [`MAX_EID_FIELD_BYTES`] as absent.
fn read_eid_field(raw: Option<&RawValue>, skipped: &mut ReadSkips) -> Option<Box<str>> {
    let value: Box<str> = read_optional(raw, skipped)?;
    if value.len() > MAX_EID_FIELD_BYTES {
        skipped.fields += 1;
        return None;
    }
    Some(value)
}

impl KvPartnerId {
    /// Builds a single-UID record (browser ingest, batch sync, pull sync).
    #[must_use]
    pub fn single(uid: impl Into<String>) -> Self {
        Self {
            uid: uid.into(),
            eids: Vec::new(),
            unreadable: false,
            skipped: ReadSkips::default(),
        }
    }

    /// A record whose stored form could not be read.
    fn unreadable() -> Self {
        Self {
            unreadable: true,
            ..Self::single(String::new())
        }
    }

    /// Builds a provider record, keeping only entries with live UIDs.
    ///
    /// Returns `None` when no live UID remains.
    #[must_use]
    pub fn from_eids(eids: Vec<KvEid>, now: UnixSeconds) -> Option<Self> {
        let mut record = Self {
            eids,
            ..Self::single(String::new())
        };
        record.prune_expired(now);
        (!record.eids.is_empty()).then_some(record)
    }

    /// Full-fidelity provider entries; empty for single-UID records.
    #[must_use]
    pub fn eids(&self) -> &[KvEid] {
        &self.eids
    }

    /// Whether the stored record could not be read, so it holds no usable UID.
    pub(crate) fn is_unreadable(&self) -> bool {
        self.unreadable
    }

    /// Whether this record was written by an identity provider.
    #[must_use]
    pub fn is_provider_written(&self) -> bool {
        !self.eids.is_empty()
    }

    /// Whether a UID `owner` wrote asks it for a refresh by `now`.
    ///
    /// UIDs another provider wrote never make the record refresh-due for
    /// `owner`, so their refresh state is never handed to it.
    #[must_use]
    pub fn refresh_due_for(&self, owner: &ProviderId, now: UnixSeconds) -> bool {
        self.eids
            .iter()
            .flat_map(KvEid::uids)
            .any(|uid| uid.owner() == Some(owner) && uid.refresh_due(now))
    }

    /// Whether this owner has a live UID.
    pub(crate) fn has_live_uid_for(&self, owner: &ProviderId, now: UnixSeconds) -> bool {
        self.eids
            .iter()
            .flat_map(KvEid::uids)
            .any(|uid| uid.owner() == Some(owner) && uid.is_live(now))
    }

    /// Applies `registry`'s provider policy to the UIDs stored for `source`
    /// in a row created at `created`.
    ///
    /// Drops a UID whose recorded owner no longer claims `source`, then
    /// resyncs `uid`. An owned UID stored with no expiry, which only a build
    /// from before every provider UID had one wrote, expires at `created`
    /// plus the source's lifetime, or [`MAX_EXPIRY_SECS`] without one: the
    /// bound validation gives a new UID with no stated expiry. Legacy pulled
    /// UIDs use the pulling partner's lifetime even after `SharedID` refiling.
    /// `created` never moves, and a bound already derived is kept, so
    /// applying the policy again never extends it. The bound is derived, not
    /// stored: it costs the row no stored bytes until a write has room for
    /// every bound its row derives ([`KvEntry::store_derived_expiries`]).
    /// Ownerless UIDs are kept as they are.
    pub(crate) fn apply_provider_policy(
        &mut self,
        source: &str,
        registry: &PartnerRegistry,
        created: UnixSeconds,
    ) {
        self.retain_uids(|uid| registry.uid_owner_configured(source, uid));
        for uid in self.eids.iter_mut().flat_map(|eid| eid.uids.iter_mut()) {
            let unbounded = uid.expiry.is_never() && uid.derived.is_none();
            if let Some(owner) = uid.owner().filter(|_| unbounded) {
                let lifetime_source = owner
                    .as_str()
                    .strip_prefix(PULL_SYNC_PROVIDER_ID_PREFIX)
                    .unwrap_or(source);
                let lifetime = registry
                    .find_by_source_domain(lifetime_source)
                    .and_then(PartnerConfig::uid_lifetime)
                    .map_or(MAX_EXPIRY_SECS, |lifetime| lifetime.as_secs());
                uid.derived = Some(created.saturating_add_secs(lifetime));
            }
        }
    }

    /// Whether any UID holds a lifetime bound the row has not stored yet.
    fn has_derived_expiries(&self) -> bool {
        self.eids
            .iter()
            .flat_map(KvEid::uids)
            .any(|uid| uid.derived.is_some())
    }

    /// Stores every derived lifetime bound as its UID's `exp`.
    pub(crate) fn store_derived_expiries(&mut self) {
        for uid in self.eids.iter_mut().flat_map(|eid| eid.uids.iter_mut()) {
            uid.store_derived_expiry();
        }
    }

    /// Keeps the full-fidelity UIDs `keep` accepts, drops entries left
    /// empty and resyncs `uid`.
    ///
    /// Returns whether anything changed. Single-UID records never change.
    fn retain_uids(&mut self, mut keep: impl FnMut(&KvUid) -> bool) -> bool {
        if self.eids.is_empty() {
            return false;
        }
        let mut changed = false;
        for eid in &mut self.eids {
            let held = eid.uids.len();
            eid.uids.retain(&mut keep);
            changed |= eid.uids.len() != held;
        }
        self.resync() || changed
    }

    /// Drops entries left without UIDs and points `uid` at the first UID
    /// that remains, or empties it.
    ///
    /// Returns whether `uid` changed.
    fn resync(&mut self) -> bool {
        self.eids.retain(|eid| !eid.uids.is_empty());
        let first = self
            .eids
            .first()
            .and_then(|eid| eid.uids.first())
            .map_or("", |uid| uid.id().as_str());
        if self.uid == first {
            return false;
        }
        self.uid = first.to_owned();
        true
    }

    /// Whether the record holds a UID that may be served at `now`.
    #[must_use]
    pub fn has_live_uid(&self, now: UnixSeconds) -> bool {
        if self.eids.is_empty() {
            return !self.uid.is_empty();
        }
        self.eids
            .iter()
            .flat_map(KvEid::uids)
            .any(|uid| uid.is_live(now))
    }

    /// Whether the primary UID matches the submitted value and is still live.
    ///
    /// Without a clock, a provider record holding the value counts as a
    /// match. Replacing it would leave an ownerless single UID with no
    /// expiry, which escapes the owner and lifetime policy.
    pub(crate) fn matches_live_uid(&self, value: &str, now: Option<UnixSeconds>) -> bool {
        self.uid == value
            && (self.eids.is_empty()
                || now.is_none_or(|now| {
                    self.eids
                        .iter()
                        .flat_map(KvEid::uids)
                        .any(|uid| uid.id().as_str() == value && uid.is_live(now))
                }))
    }

    /// Drops expired UIDs and empty entries, then resyncs `uid`.
    ///
    /// Returns whether anything changed. Single-UID records never change.
    pub fn prune_expired(&mut self, now: UnixSeconds) -> bool {
        self.retain_uids(|uid| uid.is_live(now))
    }

    /// Drops entries left without UIDs and resyncs `uid`.
    ///
    /// Returns whether the record was read and still holds a UID within
    /// [`MAX_STORED_UID_LENGTH`].
    fn retain_readable(&mut self) -> bool {
        if self.unreadable {
            return false;
        }
        if self.eids.is_empty() {
            return self.uid.len() <= MAX_STORED_UID_LENGTH;
        }
        self.resync();
        !self.eids.is_empty()
    }

    /// Removes the last UID of the last entry and resyncs `uid`; used by the
    /// write planner's size cap.
    pub(crate) fn drop_last_uid(&mut self) {
        if let Some(eid) = self.eids.last_mut() {
            eid.uids.pop();
        }
        self.resync();
    }
}

/// One stored EID entry with its EID-level fields.
///
/// Stored flat (`{"inserter": .., "uids": [..]}`). Serialization flattens
/// [`EidFields`]; it is read only as part of a [`KvPartnerId`], through
/// [`StoredEid`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct KvEid {
    #[serde(flatten)]
    fields: EidFields,
    uids: Vec<KvUid>,
}

impl KvEid {
    /// Builds an entry from validated parts.
    #[must_use]
    pub fn new(fields: EidFields, uids: Vec<KvUid>) -> Self {
        Self { fields, uids }
    }

    /// EID-level fields.
    #[must_use]
    pub fn fields(&self) -> &EidFields {
        &self.fields
    }

    /// Stored UIDs, live or not.
    #[must_use]
    pub fn uids(&self) -> &[KvUid] {
        &self.uids
    }
}

/// One stored UID with its owner and expiry; read through [`StoredUid`].
///
/// Equality compares the effective expiry, so a lifetime bound counts the
/// same whether the provider policy derived it or the row stored it.
#[derive(Debug, Clone, Serialize)]
pub struct KvUid {
    id: UidValue,
    atype: AgentType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ext: Option<RawJson>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner: Option<ProviderId>,
    #[serde(
        default,
        rename = "exp",
        with = "optional_exp",
        skip_serializing_if = "Expiry::is_never"
    )]
    expiry: Expiry,
    /// Private refresh state; never served, mirrored or forwarded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refresh: Option<KvRefresh>,
    /// The lifetime bound the provider policy derives for an owned UID stored
    /// with no `exp`. It is never serialized, so it costs the row no stored
    /// bytes: the identity graph stores it as `exp` only on a write whose row
    /// has room for every bound it derives, and a read derives it again until
    /// then.
    #[serde(skip)]
    derived: Option<UnixSeconds>,
}

impl PartialEq for KvUid {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.atype == other.atype
            && self.ext == other.ext
            && self.owner == other.owner
            && self.expiry() == other.expiry()
            && self.refresh == other.refresh
    }
}

/// Largest private refresh state a provider may keep with one UID.
pub(crate) const MAX_REFRESH_STATE_BYTES: usize = 2048;

/// Refresh state a provider keeps with one of its UIDs.
///
/// It stays in the row only: outbound EIDs are built from the UID's `id`,
/// `atype` and `ext`, so this state never reaches bidders or cookies.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct KvRefresh {
    /// Provider-defined state, opaque to the framework.
    pub state: String,
    /// When the owning provider should be asked to refresh the UID.
    pub from: UnixSeconds,
}

impl KvRefresh {
    /// Whether a row may hold `state`: 1 to [`MAX_REFRESH_STATE_BYTES`] bytes.
    /// Provider validation and stored-row reads share this rule.
    pub(crate) fn is_usable_state(state: &str) -> bool {
        !state.is_empty() && state.len() <= MAX_REFRESH_STATE_BYTES
    }
}

impl core::fmt::Debug for KvRefresh {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("KvRefresh")
            .field("from", &self.from)
            .finish_non_exhaustive()
    }
}

impl KvUid {
    /// Builds a UID from validated parts.
    #[must_use]
    pub fn new(
        id: UidValue,
        atype: AgentType,
        ext: Option<RawJson>,
        owner: Option<ProviderId>,
        expiry: Expiry,
    ) -> Self {
        Self {
            id,
            atype,
            ext,
            owner,
            expiry,
            refresh: None,
            derived: None,
        }
    }

    /// Attaches the owning provider's private refresh state.
    #[must_use]
    pub fn with_refresh(mut self, refresh: KvRefresh) -> Self {
        self.refresh = Some(refresh);
        self
    }

    /// The owning provider's private refresh state.
    #[must_use]
    pub fn refresh(&self) -> Option<&KvRefresh> {
        self.refresh.as_ref()
    }

    /// Whether the owning provider asked to refresh this live UID by `now`.
    ///
    /// An expired UID is never refresh-due: its source is due anyway, and a
    /// refresh that keeps failing must not outlive the UID.
    #[must_use]
    pub fn refresh_due(&self, now: UnixSeconds) -> bool {
        self.is_live(now)
            && self
                .refresh
                .as_ref()
                .is_some_and(|refresh| refresh.from <= now)
    }

    /// The UID value.
    #[must_use]
    pub fn id(&self) -> &UidValue {
        &self.id
    }

    /// The agent type.
    #[must_use]
    pub fn atype(&self) -> AgentType {
        self.atype
    }

    /// The UID-level `ext`.
    #[must_use]
    pub fn ext(&self) -> Option<&RawJson> {
        self.ext.as_ref()
    }

    /// The provider that wrote this UID.
    #[must_use]
    pub fn owner(&self) -> Option<&ProviderId> {
        self.owner.as_ref()
    }

    /// When the UID stops being served: its stored `exp`, or the lifetime
    /// bound the provider policy derived for it.
    #[must_use]
    pub fn expiry(&self) -> Expiry {
        self.derived.map_or(self.expiry, Expiry::At)
    }

    /// Whether the UID may be served at `now`.
    #[must_use]
    pub fn is_live(&self, now: UnixSeconds) -> bool {
        self.expiry().is_live(now)
    }

    /// Stores a derived lifetime bound as the UID's `exp`.
    fn store_derived_expiry(&mut self) {
        if let Some(bound) = self.derived.take() {
            self.expiry = Expiry::At(bound);
        }
    }
}

/// Publisher property metadata captured when an EC entry is created.
///
/// Earlier schema versions treated `seen_domains` as mutable domain history.
/// To avoid recurring organic-request KV writes, new entries now seed only the
/// creation domain and runtime requests do not append domains. Legacy map-shaped
/// records are accepted on read and reserialized as a domain list on future writes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KvPubProperties {
    /// Apex domain where this EC entry was first created.
    pub origin_domain: String,
    /// Bounded set of publisher apex domains seen for this EC entry.
    ///
    /// New entries include the creation domain only; runtime requests do not
    /// update this set.
    #[serde(
        default,
        deserialize_with = "deserialize_seen_domains",
        skip_serializing_if = "BTreeSet::is_empty"
    )]
    pub seen_domains: BTreeSet<String>,
}

fn deserialize_seen_domains<'de, D>(deserializer: D) -> Result<BTreeSet<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum SeenDomains {
        List(Vec<String>),
        LegacyMap(BTreeMap<String, serde_json::Value>),
    }

    match SeenDomains::deserialize(deserializer)? {
        SeenDomains::List(domains) => Ok(domains.into_iter().collect()),
        SeenDomains::LegacyMap(domains) => Ok(domains.into_keys().collect()),
    }
}

/// Coarse device signals derived from TLS handshake and UA.
///
/// Used by the `/_ts/api/v1/identify` endpoint for cross-suffix propagation decisions
/// and buyer-facing device quality scoring. Written once on
/// [`KvEntry`] creation — never updated after.
///
/// **Privacy:** `ja4_class` (Section 1 only) and `platform_class` are
/// category signals, not unique device identifiers. The full JA4
/// string (Sections 2–3) is never stored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KvDevice {
    /// Mobile signal: `0` = confirmed desktop, `1` = confirmed mobile,
    /// `2` = genuinely unknown (non-standard client).
    /// Derived from UA platform string — no Client Hints required.
    pub is_mobile: u8,
    /// JA4 Section 1 only — browser family class identifier.
    /// e.g. `"t13d1516h2"` = Chrome, `"t13d2013h2"` = Safari.
    /// Never stores the full JA4 string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ja4_class: Option<String>,
    /// Coarse OS family from UA: `"mac"`, `"windows"`, `"ios"`,
    /// `"android"`, `"linux"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform_class: Option<String>,
    /// SHA256 prefix (12 hex chars) of the HTTP/2 SETTINGS string.
    /// Used alongside `ja4_class` for browser confirmation and bot detection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub h2_fp_hash: Option<String>,
    /// `true` = known legitimate browser; `false` = known bot/scraper;
    /// `None` = unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_browser: Option<bool>,
}

/// Network cluster disambiguation data.
///
/// Tracks how many distinct EC entries share the same hash prefix. A high
/// count indicates a shared network (corporate VPN, campus); a low count
/// indicates an individual or household.
///
/// Written only by the `/_ts/api/v1/identify` endpoint when `cluster_size` is
/// missing. Once stored, the value is reused because the EC entry no longer
/// stores a cluster-check timestamp.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KvNetwork {
    /// Number of distinct EC suffixes matching this hash prefix.
    /// `None` = not yet evaluated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cluster_size: Option<u32>,
}

/// Compact metadata stored alongside the KV entry body.
///
/// Kept small so it fits stores that bound metadata, such as Fastly KV at
/// 2048 bytes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KvMetadata {
    /// Mirrors [`KvConsent::ok`] — `false` means tombstone.
    pub ok: bool,
    /// Mirrors [`KvGeo::country`].
    pub country: String,
    /// Mirrors [`KvEntry::v`].
    pub v: u8,
    /// Mirrors [`KvNetwork::cluster_size`]. `None` = not yet evaluated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cluster_size: Option<u32>,
    /// Mirrors [`KvDevice::is_mobile`]. Enables propagation gating without
    /// body read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_mobile: Option<u8>,
    /// Mirrors [`KvDevice::known_browser`]. Buyer-facing quality signal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_browser: Option<bool>,
}

/// Validates a publisher domain before storing it in KV.
///
/// Applies a lightweight hostname-shape check and lowercases ASCII labels so
/// stored values remain bounded and consistent.
#[must_use]
pub(crate) fn validated_stored_domain(domain: &str) -> Option<String> {
    if domain.is_empty() || domain.len() > MAX_STORED_DOMAIN_LENGTH {
        return None;
    }
    if !domain.is_ascii() {
        return None;
    }

    let normalized = domain.trim_end_matches('.').to_ascii_lowercase();
    if normalized.is_empty() || normalized.len() > MAX_STORED_DOMAIN_LENGTH {
        return None;
    }

    let mut labels = normalized.split('.');
    let mut saw_label = false;
    for label in &mut labels {
        saw_label = true;
        if label.is_empty() || label.len() > 63 {
            return None;
        }

        let bytes = label.as_bytes();
        let first = bytes.first().copied().expect("should have non-empty label");
        let last = bytes.last().copied().expect("should have non-empty label");
        if !first.is_ascii_alphanumeric() || !last.is_ascii_alphanumeric() {
            return None;
        }
        if !bytes
            .iter()
            .copied()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return None;
        }
    }

    saw_label.then_some(normalized)
}

impl KvEntry {
    /// Applies `registry`'s provider policy to every stored record
    /// ([`KvPartnerId::apply_provider_policy`]) and drops records left empty.
    ///
    /// The identity graph runs it on every read and write, and the write
    /// planner and admin view on the rows they handle, so no copy of the
    /// policy can disagree with another. Running it again changes nothing.
    pub(crate) fn apply_provider_policy(&mut self, registry: &PartnerRegistry) {
        let created = UnixSeconds::new(self.created);
        for (source, record) in &mut self.ids {
            record.apply_provider_policy(source, registry, created);
        }
        self.ids.retain(|_, record| !record.uid.is_empty());
    }

    /// Whether any UID holds a lifetime bound the row has not stored yet.
    pub(crate) fn has_derived_expiries(&self) -> bool {
        self.ids.values().any(KvPartnerId::has_derived_expiries)
    }

    /// Stores every lifetime bound the provider policy derived as its UID's
    /// `exp`.
    ///
    /// A derived bound is left out of the serialized row, so size checks
    /// never count it and no stored ID is trimmed to make room for it. The
    /// identity graph calls this only for a write whose whole row still fits
    /// with the bounds; otherwise the next read derives the same bounds again.
    pub(crate) fn store_derived_expiries(&mut self) {
        for record in self.ids.values_mut() {
            record.store_derived_expiries();
        }
    }

    /// Removes partner records the read could not use and returns what the
    /// read left out of the row.
    ///
    /// Removes records that could not be read and records holding no UID this
    /// build can serve, so a row written by a build with other limits loads
    /// instead of failing whole. Call it once after deserializing a row.
    pub fn drop_unreadable_ids(&mut self) -> ReadSkips {
        let mut skipped = ReadSkips::default();
        self.ids.retain(|key, record| {
            let held = core::mem::take(&mut record.skipped);
            skipped.eids += held.eids;
            skipped.uids += held.uids;
            skipped.fields += held.fields;
            let kept = record.retain_readable();
            if !kept {
                skipped.removed.push(key.clone());
            }
            kept
        });
        skipped
    }

    /// Creates a new live entry from the current request context.
    ///
    /// `domain` is the publisher's apex domain (e.g. `"example.com"`),
    /// used to initialize the [`KvPubProperties`] origin and first visit.
    #[must_use]
    pub fn new(consent: &ConsentContext, geo: Option<&GeoInfo>, now: u64, domain: &str) -> Self {
        let pub_properties = validated_stored_domain(domain).map(|validated_domain| {
            let mut seen_domains = BTreeSet::new();
            seen_domains.insert(validated_domain.clone());

            KvPubProperties {
                origin_domain: validated_domain,
                seen_domains,
            }
        });

        Self {
            v: SCHEMA_VERSION,
            created: now,
            consent: KvConsent {
                tcf: consent.raw_tc_string.clone(),
                gpp: consent.raw_gpp_string.clone(),
                gpp_sid: consent
                    .raw_gpp_string
                    .as_ref()
                    .and(consent.applicable_sections.clone()),
                ok: true,
                updated: now,
                revival: None,
            },
            geo: KvGeo::from_geo_info(geo),
            pub_properties,
            device: None,
            network: None,
            ids: BTreeMap::new(),
            opt_outs: BTreeMap::new(),
            opt_out_uids: BTreeMap::new(),
            revocations: BTreeMap::new(),
            retry_after: BTreeMap::new(),
        }
    }

    /// Whether a stored retry deadline still suppresses `provider`.
    pub(crate) fn retry_pending(&self, provider: &ProviderId, now: UnixSeconds) -> bool {
        self.retry_after
            .get(provider)
            .is_some_and(|until| *until > now.get())
    }

    /// Forgets retry deadlines at or before `now`.
    pub(crate) fn prune_retry_after(&mut self, now: UnixSeconds) {
        self.retry_after.retain(|_, until| *until > now.get());
    }

    /// Suppresses `provider` until `until`, replacing any earlier deadline.
    pub(crate) fn set_retry_after(&mut self, provider: &ProviderId, until: UnixSeconds) {
        self.retry_after.insert(provider.clone(), until.get());
    }

    /// Forgets `provider`'s retry deadline.
    pub(crate) fn clear_retry_after(&mut self, provider: &ProviderId) {
        self.retry_after.remove(provider);
    }

    /// Whether `provider` opted out and must not be called again by `now`.
    #[must_use]
    pub fn opted_out(&self, provider: &ProviderId, now: UnixSeconds) -> bool {
        self.opt_outs
            .get(provider)
            .is_some_and(|until| *until > now.get())
    }

    /// Remembers an opt-out by `provider` for [`OPT_OUT_MEMORY_SECONDS`],
    /// with the hashes of the UIDs known for it then (at most
    /// [`MAX_OPT_OUT_UID_HASHES`]).
    ///
    /// An opt-out already remembered keeps its end time and hashes, so a
    /// provider skipped because of it is asked again once the time passes,
    /// unless `uid_hashes` holds a UID it did not know. That opt-out is a
    /// newer one, such as one reported after the visitor opted back in with
    /// a renewed UID, so the memory restarts with an end time that always
    /// changes, even within one second, so a lookup dispatched before it is
    /// still discarded. Its hashes go first and the earlier ones follow, at
    /// most [`MAX_OPT_OUT_UID_HASHES`] in all, so the oldest drop first.
    ///
    /// Only the first [`MAX_OPT_OUT_UID_HASHES`] of `uid_hashes` count, as
    /// only they are kept, so a report repeating more UIDs than that is still
    /// a repeat.
    pub fn remember_opt_out(
        &mut self,
        provider: &ProviderId,
        now: UnixSeconds,
        uid_hashes: &[String],
    ) {
        let uid_hashes = &uid_hashes[..uid_hashes.len().min(MAX_OPT_OUT_UID_HASHES)];
        let remembered = self
            .opt_outs
            .get(provider)
            .copied()
            .filter(|until| *until > now.get());
        if remembered.is_some()
            && (uid_hashes.is_empty() || self.repeats_opted_out_uids(provider, uid_hashes))
        {
            return;
        }
        let until = now.saturating_add_secs(OPT_OUT_MEMORY_SECONDS).get();
        self.opt_outs.insert(
            provider.clone(),
            remembered.map_or(until, |previous| until.max(previous.saturating_add(1))),
        );
        // A restarted opt-out still knows the UIDs the earlier one knew, so
        // cookies repeating either identity stay opted out.
        let earlier = if remembered.is_some() {
            self.opt_out_uids.remove(provider).unwrap_or_default()
        } else {
            Vec::new()
        };
        let mut hashes: Vec<String> = Vec::new();
        for hash in uid_hashes.iter().chain(&earlier) {
            if hashes.len() == MAX_OPT_OUT_UID_HASHES {
                break;
            }
            if !hashes.contains(hash) {
                hashes.push(hash.clone());
            }
        }
        if hashes.is_empty() {
            self.opt_out_uids.remove(provider);
        } else {
            self.opt_out_uids.insert(provider.clone(), hashes);
        }
    }

    /// Whether every one of `uid_hashes` was known when `provider`'s
    /// remembered opt-out was recorded, so cookies holding them repeat the
    /// opted-out identity rather than a renewed one.
    ///
    /// An opt-out remembered without hashes knew no UID, so any UID is new.
    #[must_use]
    pub fn repeats_opted_out_uids(&self, provider: &ProviderId, uid_hashes: &[String]) -> bool {
        !uid_hashes.is_empty()
            && self
                .opt_out_uids
                .get(provider)
                .is_some_and(|known| uid_hashes.iter().all(|hash| known.contains(hash)))
    }

    /// Forgets the opt-out remembered for `provider`, if any.
    pub fn forget_opt_out(&mut self, provider: &ProviderId) {
        self.opt_outs.remove(provider);
        self.opt_out_uids.remove(provider);
    }

    /// Forgets opt-outs whose time has passed, and revocations older than
    /// [`REVOCATION_MEMORY_SECONDS`].
    pub fn prune_opt_outs(&mut self, now: UnixSeconds) {
        self.opt_outs.retain(|_, until| *until > now.get());
        let opt_outs = &self.opt_outs;
        self.opt_out_uids
            .retain(|provider, _| opt_outs.contains_key(provider));
        self.revocations
            .retain(|_, at| at.saturating_add(REVOCATION_MEMORY_SECONDS) > now.get());
    }

    /// Records that an opt-out reported by `provider` removed its sources.
    ///
    /// The recorded value always changes, even for two opt-outs within one
    /// second, so a lookup that saw the earlier value is still discarded.
    pub fn record_revocation(&mut self, provider: &ProviderId, now: UnixSeconds) {
        let at = self
            .revocations
            .get(provider)
            .map_or(now.get(), |previous| {
                now.get().max(previous.saturating_add(1))
            });
        self.revocations.insert(provider.clone(), at);
    }

    /// Creates a minimal live entry.
    ///
    /// Used by tests and fixtures that need a valid live entry with one
    /// partner UID and placeholder metadata.
    #[must_use]
    pub fn minimal(partner_id: &str, uid: &str, now: u64) -> Self {
        let mut ids = BTreeMap::new();
        ids.insert(partner_id.to_owned(), KvPartnerId::single(uid.to_owned()));
        Self {
            v: SCHEMA_VERSION,
            created: now,
            consent: KvConsent {
                tcf: None,
                gpp: None,
                gpp_sid: None,
                ok: true,
                updated: now,
                revival: None,
            },
            geo: KvGeo {
                country: "ZZ".to_owned(),
                region: None,
                asn: None,
                dma: None,
            },
            pub_properties: None,
            device: None,
            network: None,
            ids,
            opt_outs: BTreeMap::new(),
            opt_out_uids: BTreeMap::new(),
            revocations: BTreeMap::new(),
            retry_after: BTreeMap::new(),
        }
    }

    /// Creates a withdrawal tombstone entry.
    ///
    /// Sets `consent.ok = false`, clears all partner IDs, and uses a
    /// placeholder geo. The caller should apply a 24-hour TTL when writing.
    ///
    /// **Note:** The original `created` timestamp is intentionally not
    /// preserved — reading the existing entry first would add latency on
    /// the consent-withdrawal hot path, and the tombstone expires in 24h.
    #[must_use]
    pub fn tombstone(now: u64) -> Self {
        Self {
            v: SCHEMA_VERSION,
            created: now,
            consent: KvConsent {
                tcf: None,
                gpp: None,
                gpp_sid: None,
                ok: false,
                updated: now,
                revival: None,
            },
            geo: KvGeo {
                country: "ZZ".to_owned(),
                region: None,
                asn: None,
                dma: None,
            },
            pub_properties: None,
            device: None,
            network: None,
            ids: BTreeMap::new(),
            opt_outs: BTreeMap::new(),
            opt_out_uids: BTreeMap::new(),
            revocations: BTreeMap::new(),
            retry_after: BTreeMap::new(),
        }
    }

    /// Validates a deserialized entry loaded from KV.
    ///
    /// Rejects legacy or corrupt records that exceed the current bounded
    /// storage contract rather than re-serializing them at unbounded size.
    ///
    /// # Errors
    ///
    /// Returns an error string describing the first bounds or shape violation
    /// found in the deserialized record.
    pub fn validate(&self) -> Result<(), String> {
        if self.v != SCHEMA_VERSION {
            return Err(format!(
                "unsupported KV entry schema version {} (expected {})",
                self.v, SCHEMA_VERSION
            ));
        }

        for (partner_id, partner_uid) in &self.ids {
            if partner_uid.unreadable {
                return Err(format!(
                    "partner ID '{partner_id}' could not be read; call drop_unreadable_ids first"
                ));
            }
            if partner_uid.uid.len() > MAX_STORED_UID_LENGTH {
                return Err(format!(
                    "partner ID '{partner_id}' exceeds MAX_STORED_UID_LENGTH ({})",
                    partner_uid.uid.len()
                ));
            }
            let oversized_field = partner_uid.eids().iter().any(|eid| {
                let fields = eid.fields();
                [fields.inserter.as_deref(), fields.matcher.as_deref()]
                    .into_iter()
                    .flatten()
                    .any(|field| field.len() > MAX_EID_FIELD_BYTES)
            });
            if oversized_field {
                return Err(format!(
                    "partner ID '{partner_id}' has an EID inserter or matcher over MAX_EID_FIELD_BYTES"
                ));
            }
            if partner_uid.eids().iter().any(|eid| eid.uids().is_empty()) {
                return Err(format!(
                    "partner ID '{partner_id}' has an EID entry with no UIDs"
                ));
            }
        }

        if let Some(pub_properties) = &self.pub_properties {
            if validated_stored_domain(&pub_properties.origin_domain).as_deref()
                != Some(pub_properties.origin_domain.as_str())
            {
                return Err(format!(
                    "origin_domain '{}' is invalid for stored KV data",
                    pub_properties.origin_domain
                ));
            }

            if pub_properties.seen_domains.len() > MAX_SEEN_DOMAINS {
                return Err(format!(
                    "seen_domains exceeds MAX_SEEN_DOMAINS ({})",
                    pub_properties.seen_domains.len()
                ));
            }

            for domain in &pub_properties.seen_domains {
                if validated_stored_domain(domain).as_deref() != Some(domain.as_str()) {
                    return Err(format!(
                        "seen_domains contains invalid stored domain '{domain}'"
                    ));
                }
            }
        }

        Ok(())
    }
}

impl KvMetadata {
    /// Extracts metadata from a full entry.
    #[must_use]
    pub fn from_entry(entry: &KvEntry) -> Self {
        Self {
            ok: entry.consent.ok,
            country: entry.geo.country.clone(),
            v: entry.v,
            cluster_size: entry.network.as_ref().and_then(|n| n.cluster_size),
            is_mobile: entry.device.as_ref().map(|d| d.is_mobile),
            known_browser: entry.device.as_ref().and_then(|d| d.known_browser),
        }
    }
}

impl KvGeo {
    /// Creates a `KvGeo` from an optional [`GeoInfo`].
    ///
    /// Returns `country: "ZZ"` (unknown) when geo data is unavailable.
    #[must_use]
    pub fn from_geo_info(geo: Option<&GeoInfo>) -> Self {
        match geo {
            Some(info) => {
                let dma = info.metro_code.filter(|code| *code > 0);
                Self {
                    country: info.country.clone(),
                    region: info.region.clone(),
                    asn: info.asn,
                    dma,
                }
            }
            None => Self {
                country: "ZZ".to_owned(),
                region: None,
                asn: None,
                dma: None,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ec::eid_types::{
        AgentType, EidFields, Expiry, MatchMethod, ProviderId, RawJson, UidValue, UnixSeconds,
    };
    use serde_json::json;

    fn sample_consent_context() -> ConsentContext {
        ConsentContext {
            raw_tc_string: Some("CP_test_tc_string".to_owned()),
            raw_gpp_string: Some("DBA_test_gpp".to_owned()),
            applicable_sections: Some(vec![7]),
            ..ConsentContext::default()
        }
    }

    fn sample_geo_info() -> GeoInfo {
        GeoInfo {
            city: Some("San Francisco".to_owned()),
            country: "US".to_owned(),
            continent: Some("NorthAmerica".to_owned()),
            coordinates: Some(crate::platform::GeoCoordinates {
                latitude: 37.7749,
                longitude: -122.4194,
            }),
            metro_code: Some(807),
            region: Some("CA".to_owned()),
            asn: Some(7922),
        }
    }

    #[test]
    fn retry_after_defaults_when_reading_an_older_row() {
        // Arrange: a row from before retry-after existed.
        let mut json = serde_json::to_value(KvEntry::minimal("ids.example.com", "p-1", 1000))
            .expect("should serialize");
        json.as_object_mut()
            .expect("should hold an object")
            .remove("retry_after");
        // Act
        let entry: KvEntry = serde_json::from_value(json).expect("should read older rows");
        // Assert
        assert!(
            serde_json::to_value(&entry)
                .expect("should serialize")
                .get("retry_after")
                .is_none(),
            "should omit empty retry state"
        );
        assert_eq!(
            entry.ids["ids.example.com"].uid, "p-1",
            "should preserve older IDs"
        );
    }

    #[test]
    fn entry_serialization_roundtrip() {
        let geo = sample_geo_info();
        let consent = sample_consent_context();
        let mut entry = KvEntry::new(&consent, Some(&geo), 1_741_824_000, "example.com");
        entry.ids.insert(
            "liveramp".to_owned(),
            KvPartnerId::single("LR_xyz".to_owned()),
        );

        let json = serde_json::to_string(&entry).expect("should serialize KvEntry");
        let deserialized: KvEntry =
            serde_json::from_str(&json).expect("should deserialize KvEntry");

        assert_eq!(deserialized.v, SCHEMA_VERSION);
        assert_eq!(deserialized.created, 1_741_824_000);
        assert_eq!(
            deserialized.consent.tcf.as_deref(),
            Some("CP_test_tc_string")
        );
        assert_eq!(deserialized.consent.gpp.as_deref(), Some("DBA_test_gpp"));
        assert_eq!(
            deserialized.consent.gpp_sid.as_deref(),
            Some(&[7][..]),
            "should store the CMP's applicable GPP sections with the GPP string"
        );
        assert!(deserialized.consent.ok, "should be a live entry");
        assert_eq!(deserialized.geo.country, "US");
        assert_eq!(deserialized.geo.region.as_deref(), Some("CA"));
        assert_eq!(deserialized.geo.asn, Some(7922));
        assert_eq!(deserialized.geo.dma, Some(807));
        assert_eq!(
            deserialized.ids.get("liveramp").map(|p| p.uid.as_str()),
            Some("LR_xyz"),
        );
        assert!(
            !json.contains("last_seen")
                && !json.contains("synced")
                && !json.contains("first")
                && !json.contains("last")
                && !json.contains("cluster_checked")
                && !json.contains("visits"),
            "serialized entry should omit removed timestamp and visit fields: {json}"
        );
        let sparse = serde_json::to_string(&KvEntry::tombstone(1000))
            .expect("should serialize sparse entry");
        for key in [
            "ids",
            "tcf",
            "gpp",
            "gpp_sid",
            "asn",
            "dma",
            "pub_properties",
            "network",
            "device",
        ] {
            assert!(
                !sparse.contains(&format!("\"{key}\"")),
                "sparse row: should omit {key} from JSON"
            );
        }
        let legacy: KvEntry = serde_json::from_value(serde_json::json!({
            "v": 1, "created": 1000, "last_seen": 1000,
            "consent": {"ok": true, "updated": 1000}, "geo": {"country": "US"}
        }))
        .expect("should decode old row without optional fields");
        assert!(
            legacy.pub_properties.is_none(),
            "legacy row: should default publisher properties to None"
        );
        assert!(
            legacy.network.is_none(),
            "legacy row: should default network to None"
        );
        assert!(
            legacy.device.is_none(),
            "legacy row: should default device to None"
        );
    }

    #[test]
    fn a_remembered_opt_out_recognises_only_the_uids_known_then() {
        // Arrange
        let provider = ProviderId::new("example-provider");
        let mut entry = KvEntry::minimal("other.example.com", "other-uid", 1000);
        let held = vec![opt_out_uid_hash("held-id")];

        // Act
        entry.remember_opt_out(&provider, UnixSeconds::new(1000), &held);

        // Assert
        assert!(
            entry.repeats_opted_out_uids(&provider, &held),
            "should recognise a cookie that repeats the opted-out UID"
        );
        assert!(
            !entry.repeats_opted_out_uids(
                &provider,
                &[opt_out_uid_hash("held-id"), opt_out_uid_hash("new-id")]
            ),
            "should not recognise a cookie holding a renewed UID"
        );
        assert!(
            !serde_json::to_string(&entry)
                .expect("should serialize the row")
                .contains("held-id"),
            "should store hashes rather than the opted-out UID"
        );
        let mut lapsed = entry.clone();
        lapsed.prune_opt_outs(UnixSeconds::new(1000 + OPT_OUT_MEMORY_SECONDS));
        entry.forget_opt_out(&provider);
        assert!(
            entry.opt_out_uids.is_empty() && lapsed.opt_out_uids.is_empty(),
            "should drop the hashes with a forgotten or lapsed opt-out"
        );
    }

    #[test]
    fn an_opt_out_reported_for_a_renewed_uid_restarts_the_memory() {
        // Arrange
        let provider = ProviderId::new("example-provider");
        let mut entry = KvEntry::minimal("other.example.com", "other-uid", 1000);
        let held = vec![opt_out_uid_hash("held-id")];
        let renewed = vec![opt_out_uid_hash("renewed-id")];
        entry.remember_opt_out(&provider, UnixSeconds::new(1000), &held);
        let first_until = entry.opt_outs[&provider];

        // Act: the same identity is reported again, then a renewed one in
        // the same second.
        entry.remember_opt_out(&provider, UnixSeconds::new(1000), &held);
        let repeated_until = entry.opt_outs[&provider];
        entry.remember_opt_out(&provider, UnixSeconds::new(1000), &renewed);

        // Assert
        assert_eq!(
            repeated_until, first_until,
            "should keep the end time when the same identity is reported again"
        );
        assert!(
            entry.opt_outs[&provider] > first_until,
            "should record a later end time for a renewed identity, even within one second"
        );
        assert!(
            entry.repeats_opted_out_uids(&provider, &renewed)
                && entry.repeats_opted_out_uids(&provider, &held),
            "should know the UIDs of both the newer and the earlier opt-out"
        );
    }

    #[test]
    fn an_opt_out_reported_again_with_more_uids_than_kept_keeps_its_end_time() {
        // Arrange: the provider knew more UIDs than the row keeps hashes for.
        let provider = ProviderId::new("example-provider");
        let mut entry = KvEntry::minimal("other.example.com", "other-uid", 1000);
        let known: Vec<String> = (0..=MAX_OPT_OUT_UID_HASHES)
            .map(|index| opt_out_uid_hash(&format!("held-id-{index}")))
            .collect();
        entry.remember_opt_out(&provider, UnixSeconds::new(1000), &known);
        let first_until = entry.opt_outs[&provider];
        let first_hashes = entry.opt_out_uids[&provider].clone();

        // Act: the same identity is reported again later.
        entry.remember_opt_out(&provider, UnixSeconds::new(1500), &known);

        // Assert
        assert_eq!(
            entry.opt_outs[&provider], first_until,
            "should not extend the memory for a repeated report of the same UIDs"
        );
        assert_eq!(
            entry.opt_out_uids[&provider], first_hashes,
            "should keep the hashes of the repeated report"
        );
    }

    #[test]
    fn revocations_are_optional_and_round_trip() {
        // Arrange: a row written before revocations existed.
        let old_row = json!({
            "v": 1,
            "created": 1000,
            "consent": { "ok": true, "updated": 1000 },
            "geo": { "country": "ZZ" },
            "opt_outs": { "example-provider": 5000 }
        });

        // Act
        let mut entry: KvEntry =
            serde_json::from_value(old_row).expect("should read a row without revocations");
        let provider = ProviderId::new("example-provider");
        entry.record_revocation(&provider, UnixSeconds::new(2000));
        entry.record_revocation(&provider, UnixSeconds::new(2000));
        let reread: KvEntry =
            serde_json::from_value(serde_json::to_value(&entry).expect("should serialize the row"))
                .expect("should read the row back");

        // Assert
        assert_eq!(
            reread.revocations.get(&provider).copied(),
            Some(2001),
            "should keep a changed revocation for a second opt-out in one second"
        );
        assert_eq!(
            reread.opt_outs.get(&provider).copied(),
            Some(5000),
            "should keep the remembered opt-out"
        );
        let mut pruned = reread;
        pruned.prune_opt_outs(UnixSeconds::new(2001 + REVOCATION_MEMORY_SECONDS));
        assert!(
            pruned.revocations.is_empty(),
            "should forget a revocation after its memory period"
        );
        assert!(
            !serde_json::to_string(&pruned)
                .expect("should serialize the row")
                .contains("revocations"),
            "should omit empty revocations"
        );
    }

    #[test]
    fn legacy_timestamp_fields_deserialize_and_are_omitted_on_reserialize() {
        let json = r#"{
            "v": 1,
            "created": 1000,
            "last_seen": 1200,
            "consent": { "ok": true, "updated": 1000 },
            "geo": { "country": "US" },
            "ids": {
                "liveramp": { "uid": "abc", "synced": 1100 }
            },
            "pub_properties": {
                "origin_domain": "example.com",
                "seen_domains": {
                    "example.com": { "first": 1000, "last": 1200, "visits": 3 }
                }
            },
            "network": {
                "cluster_size": 5,
                "cluster_checked": 1200
            }
        }"#;

        let entry: KvEntry = serde_json::from_str(json)
            .expect("should deserialize legacy entry with removed timestamp fields");

        assert_eq!(entry.created, 1000);
        assert_eq!(entry.consent.updated, 1000);
        assert_eq!(
            entry
                .ids
                .get("liveramp")
                .map(|partner| partner.uid.as_str()),
            Some("abc")
        );
        assert!(
            entry
                .pub_properties
                .as_ref()
                .is_some_and(|props| props.seen_domains.contains("example.com")),
            "should preserve legacy seen domain key"
        );
        assert_eq!(
            entry
                .network
                .as_ref()
                .and_then(|network| network.cluster_size),
            Some(5)
        );

        let reserialized = serde_json::to_string(&entry).expect("should reserialize entry");
        assert!(
            !reserialized.contains("last_seen")
                && !reserialized.contains("synced")
                && !reserialized.contains("first")
                && !reserialized.contains("last")
                && !reserialized.contains("cluster_checked")
                && !reserialized.contains("visits"),
            "reserialized entry should omit removed timestamp and visit fields: {reserialized}"
        );
    }

    #[test]
    fn metadata_roundtrips_enriched_and_legacy_shapes() {
        let legacy = serde_json::json!({"ok": true, "country": "US", "v": 1});
        let minimal = KvMetadata {
            ok: true,
            country: "US".to_owned(),
            v: 1,
            cluster_size: None,
            is_mobile: None,
            known_browser: None,
        };
        let enriched = KvMetadata {
            cluster_size: Some(3),
            is_mobile: Some(1),
            known_browser: Some(true),
            ..minimal.clone()
        };
        for (case, input, cluster, mobile, known) in [
            (
                "sparse roundtrip",
                serde_json::to_value(minimal).expect("should serialize"),
                None,
                None,
                None,
            ),
            (
                "enriched roundtrip",
                serde_json::to_value(enriched).expect("should serialize"),
                Some(3),
                Some(1),
                Some(true),
            ),
            ("legacy shape", legacy, None, None, None),
        ] {
            let meta: KvMetadata = serde_json::from_value(input).expect("should decode metadata");
            assert!(meta.ok, "{case}: should be consented");
            assert_eq!(meta.country, "US", "{case}: should keep country");
            assert_eq!(meta.v, 1, "{case}: should keep version");
            assert_eq!(
                meta.cluster_size, cluster,
                "{case}: should keep optional cluster size"
            );
            assert_eq!(
                meta.is_mobile, mobile,
                "{case}: should keep optional mobile class"
            );
            assert_eq!(
                meta.known_browser, known,
                "{case}: should keep optional browser class"
            );
        }
    }

    #[test]
    fn metadata_fits_in_2048_bytes() {
        // Worst case: all fields populated.
        let meta = KvMetadata {
            ok: false,
            country: "XX".to_owned(),
            v: SCHEMA_VERSION,
            cluster_size: Some(u32::MAX),
            is_mobile: Some(2),
            known_browser: Some(true),
        };
        let json = serde_json::to_string(&meta).expect("should serialize KvMetadata");
        assert!(
            json.len() <= 2048,
            "metadata must fit in Fastly's 2048-byte limit, got {} bytes",
            json.len()
        );
    }

    #[test]
    fn new_entry_initializes_geo_and_only_valid_publisher_properties() {
        let consent = sample_consent_context();
        let geo = sample_geo_info();
        let no_consent = ConsentContext::default();
        for (case, consent, geo, domain, country, stored_domain) in [
            (
                "full geo and valid domain",
                &consent,
                Some(&geo),
                "example.com",
                "US",
                Some("example.com"),
            ),
            (
                "missing geo",
                &no_consent,
                None,
                "example.com",
                "ZZ",
                Some("example.com"),
            ),
            (
                "invalid domain",
                &consent,
                Some(&geo),
                "bad_domain",
                "US",
                None,
            ),
        ] {
            let entry = KvEntry::new(consent, geo, 1000, domain);
            assert_eq!(entry.v, SCHEMA_VERSION, "{case}: should use current schema");
            assert_eq!(
                entry.created, 1000,
                "{case}: should initialize creation time"
            );
            assert_eq!(
                entry.consent.updated, 1000,
                "{case}: should initialize consent update time"
            );
            assert!(entry.consent.ok, "{case}: should be live");
            assert!(
                entry.ids.is_empty(),
                "{case}: should start without partner IDs"
            );
            assert_eq!(
                entry.geo.country, country,
                "{case}: should initialize country"
            );
            if geo.is_none() {
                assert!(
                    entry.geo.region.is_none()
                        && entry.geo.asn.is_none()
                        && entry.geo.dma.is_none(),
                    "{case}: should not invent geo detail"
                );
            }
            if let Some(domain) = stored_domain {
                let props = entry
                    .pub_properties
                    .expect("should have publisher properties");
                assert_eq!(
                    props.origin_domain, domain,
                    "{case}: should initialize origin"
                );
                assert_eq!(
                    props.seen_domains.len(),
                    1,
                    "{case}: should initialize one seen domain"
                );
                assert!(
                    props.seen_domains.contains(domain),
                    "{case}: should include origin domain"
                );
            } else {
                assert!(
                    entry.pub_properties.is_none(),
                    "{case}: should not store invalid publisher properties"
                );
            }
        }
    }

    #[test]
    fn validates_and_normalizes_stored_ascii_hostnames() {
        let long = "a".repeat(MAX_STORED_DOMAIN_LENGTH + 1);
        for (case, domain, expected) in [
            (
                "mixed case and trailing dot",
                "Example.COM.",
                Some("example.com"),
            ),
            ("underscore", "bad_domain", None),
            ("leading hyphen", "-example.com", None),
            ("overlong", long.as_str(), None),
        ] {
            assert_eq!(
                validated_stored_domain(domain).as_deref(),
                expected,
                "{case}: should store only valid normalized hostnames"
            );
        }
    }

    #[test]
    fn validate_rejects_invalid_row_shapes_and_limits() {
        let oversized_uid = {
            let mut entry = KvEntry::tombstone(1000);
            entry.ids.insert(
                "ssp_x".to_owned(),
                KvPartnerId::single("x".repeat(MAX_STORED_UID_LENGTH + 1)),
            );

            entry
        };
        let schema_version = {
            let mut entry = KvEntry::tombstone(1000);
            entry.v = SCHEMA_VERSION + 1;

            entry
        };
        let consent = sample_consent_context();
        let geo = sample_geo_info();
        let domain_count = {
            let mut entry = KvEntry::new(&consent, Some(&geo), 1000, "example.com");
            let pub_properties = entry
                .pub_properties
                .as_mut()
                .expect("should initialize pub_properties");

            for idx in 0..MAX_SEEN_DOMAINS {
                pub_properties
                    .seen_domains
                    .insert(format!("extra-{idx}.example.com"));
            }

            entry
        };
        let invalid_origin = {
            let mut entry = KvEntry::new(&consent, Some(&geo), 1000, "example.com");
            let pub_properties = entry
                .pub_properties
                .as_mut()
                .expect("should initialize pub_properties");
            pub_properties.origin_domain = "bad_domain".to_owned();

            entry
        };
        let empty_eid = {
            let mut entry = KvEntry::minimal("ids.example.com", "v", 1);
            let record = KvPartnerId {
                eids: vec![KvEid::new(EidFields::default(), Vec::new())],
                ..KvPartnerId::single("v")
            };
            entry.ids.insert("ids.example.com".to_owned(), record);

            entry
        };
        let cases = [
            (
                "oversized UID",
                oversized_uid,
                Some("MAX_STORED_UID_LENGTH"),
            ),
            (
                "unsupported schema",
                schema_version,
                Some("unsupported KV entry schema version"),
            ),
            (
                "too many seen domains",
                domain_count,
                Some("MAX_SEEN_DOMAINS"),
            ),
            (
                "invalid origin domain",
                invalid_origin,
                Some("origin_domain"),
            ),
            ("empty provider EID", empty_eid, None),
        ];
        for (case, entry, reason) in cases {
            let Err(error) = entry.validate() else {
                panic!("{case}: should reject invalid row");
            };
            if let Some(reason) = reason {
                assert!(
                    error.contains(reason),
                    "{case}: should describe {reason}, got {error}"
                );
            }
        }
    }

    #[test]
    fn seen_domains_serialize_in_deterministic_key_order() {
        let consent = sample_consent_context();
        let geo = sample_geo_info();
        let mut entry = KvEntry::new(&consent, Some(&geo), 1000, "example.com");
        let pub_properties = entry
            .pub_properties
            .as_mut()
            .expect("should initialize pub_properties");

        pub_properties
            .seen_domains
            .insert("z.example.com".to_owned());
        pub_properties
            .seen_domains
            .insert("a.example.com".to_owned());

        let json = serde_json::to_string(&entry).expect("should serialize KV entry");
        let a_index = json
            .find("a.example.com")
            .expect("should contain a.example.com");
        let z_index = json
            .find("z.example.com")
            .expect("should contain z.example.com");
        assert!(
            a_index < z_index,
            "should serialize seen_domains in lexical key order"
        );
    }

    #[test]
    fn minimal_entry_has_partner_id_and_placeholder_geo() {
        let entry = KvEntry::minimal("ssp_x", "abc123", 1_741_824_000);

        assert_eq!(entry.v, SCHEMA_VERSION);
        assert!(entry.consent.ok, "should be a live entry");
        assert_eq!(entry.geo.country, "ZZ");
        assert!(
            entry.pub_properties.is_none(),
            "minimal entry should have no pub_properties"
        );
        assert_eq!(entry.ids.len(), 1);
        let partner = entry.ids.get("ssp_x").expect("should have ssp_x entry");
        assert_eq!(partner.uid, "abc123");
    }

    #[test]
    fn tombstone_entry_has_correct_shape() {
        let entry = KvEntry::tombstone(1_741_910_400);

        assert_eq!(entry.v, SCHEMA_VERSION);
        assert!(!entry.consent.ok, "should be a tombstone");
        assert!(entry.ids.is_empty(), "tombstone should have no partner IDs");
        assert_eq!(entry.geo.country, "ZZ");
        assert_eq!(entry.consent.updated, 1_741_910_400);
        assert!(
            entry.pub_properties.is_none(),
            "tombstone should have no pub_properties"
        );
    }

    #[test]
    fn projects_live_and_withdrawn_entries_into_metadata() {
        let consent = sample_consent_context();
        let geo = sample_geo_info();
        let mut live = KvEntry::new(&consent, Some(&geo), 1000, "example.com");
        live.network = Some(KvNetwork {
            cluster_size: Some(5),
        });
        live.device = Some(KvDevice {
            is_mobile: 1,
            ja4_class: Some("t13d2013h2".to_owned()),
            platform_class: Some("ios".to_owned()),
            h2_fp_hash: None,
            known_browser: Some(true),
        });

        for (case, entry, ok, cluster, mobile, known) in [
            ("live", live, true, Some(5), Some(1), Some(true)),
            (
                "tombstone",
                KvEntry::tombstone(1000),
                false,
                None,
                None,
                None,
            ),
        ] {
            let meta = KvMetadata::from_entry(&entry);
            assert_eq!(meta.ok, ok, "{case}: should record consent");
            assert_eq!(
                meta.country, entry.geo.country,
                "{case}: should mirror country"
            );
            assert_eq!(meta.v, entry.v, "{case}: should mirror version");
            assert_eq!(
                meta.cluster_size, cluster,
                "{case}: should mirror optional cluster size"
            );
            assert_eq!(
                meta.is_mobile, mobile,
                "{case}: should mirror optional mobile class"
            );
            assert_eq!(
                meta.known_browser, known,
                "{case}: should mirror optional browser class"
            );
        }
    }

    #[test]
    fn geo_preserves_asn_and_dma_and_reads_legacy_geo() {
        let geo = KvGeo {
            country: "US".to_owned(),
            region: Some("CA".to_owned()),
            asn: Some(7922),
            dma: Some(807),
        };
        for (case, value, asn, dma) in [
            (
                "full roundtrip",
                serde_json::to_value(geo).expect("should serialize geo"),
                Some(7922),
                Some(807),
            ),
            (
                "legacy geo",
                serde_json::json!({"country": "US", "region": "CA"}),
                None,
                None,
            ),
        ] {
            let geo: KvGeo = serde_json::from_value(value).expect("should decode geo");
            assert_eq!(geo.country, "US", "{case}: should decode country");
            assert_eq!(
                geo.region.as_deref(),
                Some("CA"),
                "{case}: should decode region"
            );
            assert_eq!(geo.asn, asn, "{case}: should decode optional ASN");
            assert_eq!(geo.dma, dma, "{case}: should decode optional DMA");
        }
    }

    #[test]
    fn pub_properties_roundtrip() {
        let consent = sample_consent_context();
        let geo = sample_geo_info();
        let entry = KvEntry::new(&consent, Some(&geo), 1000, "example.com");

        let json = serde_json::to_string(&entry).expect("should serialize");
        let deserialized: KvEntry = serde_json::from_str(&json).expect("should deserialize");

        let props = deserialized
            .pub_properties
            .expect("should have pub_properties");
        assert_eq!(props.origin_domain, "example.com");
        assert_eq!(props.seen_domains.len(), 1);
        assert!(
            props.seen_domains.contains("example.com"),
            "should have origin domain"
        );
    }

    #[test]
    fn pub_properties_deserializes_new_seen_domains_list_shape() {
        let json = r#"{
            "origin_domain": "example.com",
            "seen_domains": ["example.com"]
        }"#;

        let props: KvPubProperties =
            serde_json::from_str(json).expect("should deserialize new seen_domains list shape");

        assert_eq!(props.origin_domain, "example.com");
        assert_eq!(props.seen_domains.len(), 1);
        assert!(
            props.seen_domains.contains("example.com"),
            "should include listed domain"
        );
    }

    #[test]
    fn network_roundtrips_optional_cluster_size() {
        for (case, cluster_size) in [("populated", Some(3)), ("absent", None)] {
            let value =
                serde_json::to_value(KvNetwork { cluster_size }).expect("should serialize network");
            assert_eq!(
                value
                    .get("cluster_size")
                    .and_then(serde_json::Value::as_u64),
                cluster_size.map(u64::from),
                "{case}: should encode cluster size as a number"
            );
            assert_eq!(
                value.get("cluster_size").is_some(),
                cluster_size.is_some(),
                "{case}: should omit absent field"
            );
            let network: KvNetwork = serde_json::from_value(value).expect("should decode network");
            assert_eq!(
                network.cluster_size, cluster_size,
                "{case}: should preserve optional cluster size"
            );
        }
    }

    #[test]
    fn device_roundtrips_full_and_sparse_signals() {
        for (case, is_mobile, ja4, platform, h2, known) in [
            (
                "populated",
                0,
                Some("t13d1516h2"),
                Some("mac"),
                Some("a3f9d21c8b04"),
                Some(true),
            ),
            ("absent", 2, None, None, None, None),
        ] {
            let device = KvDevice {
                is_mobile,
                ja4_class: ja4.map(str::to_owned),
                platform_class: platform.map(str::to_owned),
                h2_fp_hash: h2.map(str::to_owned),
                known_browser: known,
            };
            let value = serde_json::to_value(&device).expect("should serialize device");
            assert_eq!(
                value.get("ja4_class").is_some(),
                ja4.is_some(),
                "{case}: should omit absent JA4"
            );
            assert_eq!(
                value.get("known_browser").is_some(),
                known.is_some(),
                "{case}: should omit absent browser class"
            );
            let decoded: KvDevice = serde_json::from_value(value).expect("should decode device");
            assert_eq!(decoded, device, "{case}: should preserve exact device data");
        }
    }

    fn provider_uid(id: &str, expiry: Expiry) -> KvUid {
        KvUid::new(
            UidValue::try_from(id).expect("should build uid"),
            AgentType::try_from(1).expect("should build atype"),
            None,
            Some(ProviderId::new("example-provider")),
            expiry,
        )
    }

    #[test]
    fn legacy_partner_id_round_trips_without_eids() {
        let legacy: KvPartnerId = serde_json::from_value(serde_json::json!({ "uid": "abc" }))
            .expect("should read legacy record");
        assert_eq!(legacy, KvPartnerId::single("abc"), "should read legacy uid");
        assert_eq!(
            serde_json::to_value(&legacy).expect("should serialize"),
            serde_json::json!({ "uid": "abc" }),
            "should not add eids to legacy records"
        );
    }

    #[test]
    fn from_eids_sets_uid_to_first_live_uid() {
        let now = UnixSeconds::new(100);
        let eid = KvEid::new(
            EidFields::default(),
            vec![
                provider_uid("expired", Expiry::At(UnixSeconds::new(50))),
                provider_uid("live", Expiry::Never),
            ],
        );
        let record = KvPartnerId::from_eids(vec![eid], now).expect("should keep live uid");
        assert_eq!(record.uid, "live", "should mirror first live uid into uid");
        assert!(record.is_provider_written(), "should mark provider record");
    }

    #[test]
    fn prune_expired_drops_dead_uids_and_resyncs_uid() {
        let eid = KvEid::new(
            EidFields::default(),
            vec![
                provider_uid("first", Expiry::At(UnixSeconds::new(150))),
                provider_uid("second", Expiry::Never),
            ],
        );
        let mut record =
            KvPartnerId::from_eids(vec![eid], UnixSeconds::new(100)).expect("should build");
        assert_eq!(record.uid, "first", "should start on first uid");

        let changed = record.prune_expired(UnixSeconds::new(200));

        assert!(changed, "should report pruning");
        assert_eq!(record.eids()[0].uids().len(), 1, "should drop expired uid");
        assert_eq!(record.uid, "second", "should resync uid");
    }

    #[test]
    fn provider_record_round_trips_expiry_and_eid_level_fields() {
        let ext = serde_json::value::to_raw_value(&serde_json::json!({ "k": 1 }))
            .expect("should encode ext");
        let fields = EidFields {
            inserter: Some("inserter.example.com".into()),
            matcher: Some("matcher.example.com".into()),
            mm: Some(MatchMethod::Authenticated),
            ext: Some(RawJson::try_from(ext.as_ref()).expect("should accept ext")),
        };

        for (case, fields, expiry, expected) in [
            (
                "owner and expiry",
                EidFields::default(),
                Expiry::At(UnixSeconds::new(500)),
                serde_json::json!({"uid": "v", "eids": [{"uids": [{"id": "v", "atype": 1, "owner": "example-provider", "exp": 500}]}]}),
            ),
            (
                "flat fields beside uids",
                fields,
                Expiry::Never,
                serde_json::json!({ "uid": "v", "eids": [{
                "inserter": "inserter.example.com",
                "matcher": "matcher.example.com",
                "mm": 3,
                "ext": { "k": 1 },
                "uids": [{ "id": "v", "atype": 1, "owner": "example-provider" }]
            }] }),
            ),
        ] {
            let eid = KvEid::new(fields, vec![provider_uid("v", expiry)]);
            let record = KvPartnerId::from_eids(vec![eid], UnixSeconds::new(1))
                .expect("should build record");
            let json = serde_json::to_value(&record).expect("should serialize");
            assert_eq!(json, expected, "{case}: should preserve exact wire shape");

            let back: KvPartnerId = serde_json::from_value(json).expect("should deserialize");
            assert_eq!(back, record, "{case}: should round-trip");
        }
    }

    #[test]
    fn validate_accepts_liveramp_sized_uid() {
        let entry = KvEntry::minimal("liveramp.example.com", &"x".repeat(703), 1);
        assert!(
            entry.validate().is_ok(),
            "should accept a 703-byte envelope-sized UID"
        );
    }

    #[test]
    fn drop_unreadable_ids_removes_oversized_single_uid() {
        let mut entry = KvEntry::minimal("ids.example.com", "kept", 1);
        entry.ids.insert(
            "long.example.com".to_owned(),
            KvPartnerId::single("x".repeat(MAX_STORED_UID_LENGTH + 1)),
        );

        let skipped = entry.drop_unreadable_ids();

        assert_eq!(
            skipped,
            ReadSkips {
                removed: vec!["long.example.com".to_owned()],
                ..ReadSkips::default()
            },
            "should count the dropped oversized record"
        );
        assert_eq!(
            entry.ids.keys().collect::<Vec<_>>(),
            vec!["ids.example.com"],
            "should keep the readable record"
        );
        assert!(entry.validate().is_ok(), "should validate after dropping");
    }

    #[test]
    fn deserialize_drops_oversized_provider_uids() {
        let long = "x".repeat(MAX_STORED_UID_LENGTH + 1);
        let json = serde_json::json!({
            "v": SCHEMA_VERSION,
            "created": 1,
            "consent": { "ok": true, "updated": 1 },
            "geo": { "country": "US" },
            "ids": {
                "partial.example.com": { "uid": long, "eids": [
                    { "uids": [{ "id": long, "atype": 1 }] },
                    { "uids": [{ "id": "short", "atype": 1 }] }
                ] },
                "gone.example.com": { "uid": long, "eids": [
                    { "uids": [{ "id": long, "atype": 1 }] }
                ] }
            }
        })
        .to_string();
        let mut entry: KvEntry =
            serde_json::from_str(&json).expect("should parse a row with oversized UIDs");

        let skipped = entry.drop_unreadable_ids();

        assert_eq!(
            skipped,
            ReadSkips {
                removed: vec!["gone.example.com".to_owned()],
                uids: 2,
                ..ReadSkips::default()
            },
            "should count both skipped UIDs and the record left without UIDs"
        );
        let partial = entry
            .ids
            .get("partial.example.com")
            .expect("should keep the record with a readable UID");
        assert_eq!(partial.uid, "short", "should resync uid to the kept UID");
        assert_eq!(partial.eids().len(), 1, "should drop the emptied entry");
        assert!(entry.validate().is_ok(), "should validate after dropping");
    }

    /// A row holding `record` under `bad.example.com` beside a valid
    /// provider record under `good.example.com`.
    fn row_beside_valid_record(record: &serde_json::Value) -> String {
        serde_json::json!({
            "v": SCHEMA_VERSION,
            "created": 1,
            "consent": { "ok": true, "updated": 1 },
            "geo": { "country": "US" },
            "ids": {
                "bad.example.com": record,
                "good.example.com": { "uid": "g", "eids": [{ "mm": 3, "uids": [
                    { "id": "g", "atype": 1, "owner": "example-provider" }
                ] }] }
            }
        })
        .to_string()
    }

    /// Reads `text` as a stored row, as the KV read path does.
    fn read_row(text: &str) -> (KvEntry, ReadSkips) {
        let mut entry: KvEntry = serde_json::from_str(text).expect("should parse the row");
        let skipped = entry.drop_unreadable_ids();
        entry.validate().expect("should validate the row read");
        (entry, skipped)
    }

    fn assert_valid_record_kept(entry: &KvEntry) {
        let good = entry
            .ids
            .get("good.example.com")
            .expect("should keep the valid record");
        assert_eq!(good.uid, "g", "should keep the valid record's UID");
        assert_eq!(
            good.eids()[0].fields().mm,
            Some(MatchMethod::Authenticated),
            "should keep the valid record's fields"
        );
    }

    #[test]
    fn invalid_stored_field_is_read_as_absent() {
        let long = "a".repeat(crate::ec::eid_types::MAX_EID_FIELD_BYTES + 1);
        let big = "x".repeat(crate::ec::eid_types::MAX_EXT_BYTES);
        let uid = serde_json::json!({ "id": "v", "atype": 1 });
        let cases = [
            ("unknown mm", serde_json::json!({ "mm": 6, "uids": [uid] })),
            (
                "non-integer mm",
                serde_json::json!({ "mm": "3", "uids": [uid] }),
            ),
            (
                "oversized EID ext",
                serde_json::json!({ "ext": { "k": big }, "uids": [uid] }),
            ),
            (
                "non-object EID ext",
                serde_json::json!({ "ext": [1], "uids": [uid] }),
            ),
            (
                "oversized inserter",
                serde_json::json!({ "inserter": long, "uids": [uid] }),
            ),
            (
                "oversized matcher",
                serde_json::json!({ "matcher": long, "uids": [uid] }),
            ),
            (
                "non-string inserter",
                serde_json::json!({ "inserter": 7, "uids": [uid] }),
            ),
            (
                "oversized UID ext",
                serde_json::json!({ "uids": [{ "id": "v", "atype": 1, "ext": { "k": big } }] }),
            ),
            (
                "non-object UID ext",
                serde_json::json!({ "uids": [{ "id": "v", "atype": 1, "ext": "text" }] }),
            ),
        ];

        for (name, eid) in cases {
            let (entry, skipped) = read_row(&row_beside_valid_record(
                &serde_json::json!({ "uid": "v", "eids": [eid] }),
            ));

            assert_eq!(
                skipped,
                ReadSkips {
                    fields: 1,
                    ..ReadSkips::default()
                },
                "should count one skipped field for {name}"
            );
            let bad = entry
                .ids
                .get("bad.example.com")
                .unwrap_or_else(|| panic!("should keep the record with {name}"));
            assert_eq!(bad.uid, "v", "should keep the UID beside {name}");
            let eid = &bad.eids()[0];
            assert_eq!(
                eid.fields(),
                &EidFields::default(),
                "should read {name} as absent"
            );
            assert_eq!(eid.uids()[0].ext(), None, "should read {name} as absent");
            assert_valid_record_kept(&entry);
        }
    }

    #[test]
    fn invalid_stored_uid_is_skipped_alone() {
        let kept = serde_json::json!({ "id": "kept", "atype": 1 });
        let cases = [
            ("empty id", serde_json::json!({ "id": " ", "atype": 1 })),
            ("non-string id", serde_json::json!({ "id": 5, "atype": 1 })),
            ("missing atype", serde_json::json!({ "id": "x" })),
            (
                "negative atype",
                serde_json::json!({ "id": "x", "atype": -1 }),
            ),
            (
                "non-string owner",
                serde_json::json!({ "id": "x", "atype": 1, "owner": 2 }),
            ),
            (
                "non-numeric exp",
                serde_json::json!({ "id": "x", "atype": 1, "exp": "soon" }),
            ),
        ];

        for (name, uid) in cases {
            let (entry, skipped) = read_row(&row_beside_valid_record(&serde_json::json!({
                "uid": "x",
                "eids": [{ "uids": [uid, kept] }]
            })));

            assert_eq!(
                skipped,
                ReadSkips {
                    uids: 1,
                    ..ReadSkips::default()
                },
                "should count one skipped UID for {name}"
            );
            let bad = entry
                .ids
                .get("bad.example.com")
                .unwrap_or_else(|| panic!("should keep the record beside {name}"));
            assert_eq!(bad.uid, "kept", "should resync uid past {name}");
            assert_eq!(bad.eids()[0].uids().len(), 1, "should skip only {name}");
            assert_valid_record_kept(&entry);
        }
    }

    #[test]
    fn unreadable_stored_record_is_skipped_alone() {
        let cases = [
            ("non-string uid", serde_json::json!({ "uid": 5 }), 0),
            ("missing uid", serde_json::json!({ "eids": [] }), 0),
            ("non-object record", serde_json::json!("text"), 0),
            (
                "non-array eids",
                serde_json::json!({ "uid": "x", "eids": {} }),
                0,
            ),
            (
                "EID without uids",
                serde_json::json!({ "uid": "x", "eids": [{ "mm": 3 }] }),
                1,
            ),
            (
                "non-object EID",
                serde_json::json!({ "uid": "x", "eids": [5] }),
                1,
            ),
        ];

        for (name, record, eids) in cases {
            let (entry, skipped) = read_row(&row_beside_valid_record(&record));

            assert_eq!(
                skipped,
                ReadSkips {
                    removed: vec!["bad.example.com".to_owned()],
                    eids,
                    ..ReadSkips::default()
                },
                "should count the record skipped for {name}"
            );
            assert!(
                !entry.ids.contains_key("bad.example.com"),
                "should drop the record with {name}"
            );
            assert_valid_record_kept(&entry);
        }
    }

    #[test]
    fn invalid_refresh_state_drops_only_the_refresh() {
        let cases = [
            ("missing from", serde_json::json!({ "state": "s" })),
            ("non-object refresh", serde_json::json!("s")),
        ];

        for (name, refresh) in cases {
            let (entry, skipped) = read_row(&row_beside_valid_record(&serde_json::json!({
                "uid": "x",
                "eids": [{ "uids": [{ "id": "x", "atype": 1, "refresh": refresh }] }]
            })));

            assert_eq!(
                skipped,
                ReadSkips {
                    fields: 1,
                    ..ReadSkips::default()
                },
                "should count one skipped field for {name}"
            );
            let bad = entry
                .ids
                .get("bad.example.com")
                .unwrap_or_else(|| panic!("should keep the record with {name}"));
            let uid = &bad.eids()[0].uids()[0];
            assert_eq!(uid.id().as_str(), "x", "should keep the UID with {name}");
            assert!(
                uid.refresh().is_none(),
                "should drop the refresh with {name}"
            );
            assert_valid_record_kept(&entry);
        }
    }

    #[test]
    fn refresh_state_outside_the_write_limit_is_read_as_absent() {
        let owner = ProviderId::new("example-provider");
        let now = UnixSeconds::new(1000);

        let read = [0, 1, 2048, 2049].map(|len| {
            let (entry, skipped) = read_row(&row_beside_valid_record(&serde_json::json!({
                "uid": "x",
                "eids": [{ "uids": [{
                    "id": "x", "atype": 1, "owner": "example-provider",
                    "refresh": { "state": "s".repeat(len), "from": 1 }
                }] }]
            })));
            assert_valid_record_kept(&entry);
            let record = &entry.ids["bad.example.com"];
            assert!(
                record.has_live_uid(now),
                "should keep the UID with {len}-byte refresh state"
            );
            (len, skipped.fields, record.refresh_due_for(&owner, now))
        });

        assert_eq!(
            read,
            [
                (0, 1, false),
                (1, 0, true),
                (2048, 0, true),
                (2049, 1, false)
            ],
            "should count and drop only empty or oversized refresh state"
        );
    }

    #[test]
    fn invalid_legacy_uid_mirror_keeps_provider_eids() {
        let eids = serde_json::json!([{ "uids": [{ "id": "kept", "atype": 1 }] }]);
        let cases = [
            ("missing uid", serde_json::json!({ "eids": eids })),
            (
                "non-string uid",
                serde_json::json!({ "uid": 5, "eids": eids }),
            ),
        ];

        for (name, record) in cases {
            let (entry, skipped) = read_row(&row_beside_valid_record(&record));

            assert!(skipped.is_empty(), "should skip nothing for {name}");
            let bad = entry
                .ids
                .get("bad.example.com")
                .unwrap_or_else(|| panic!("should keep the provider record with {name}"));
            assert_eq!(bad.uid, "kept", "should rebuild uid from eids with {name}");
            assert!(entry.validate().is_ok(), "should write back with {name}");
            assert_valid_record_kept(&entry);
        }
    }

    #[test]
    fn provider_record_rebuilds_uid_before_cleanup() {
        let record: KvPartnerId = serde_json::from_value(serde_json::json!({
            "eids": [{ "uids": [{ "id": "kept", "atype": 1 }] }]
        }))
        .expect("should read the record");

        assert_eq!(record.uid, "kept", "should derive uid while reading");
    }

    #[test]
    fn eid_with_empty_uids_is_counted() {
        let (entry, skipped) = read_row(&row_beside_valid_record(&serde_json::json!({
            "uid": "x",
            "eids": [{ "uids": [] }, { "uids": [{ "id": "x", "atype": 1 }] }]
        })));

        assert_eq!(
            skipped,
            ReadSkips {
                eids: 1,
                ..ReadSkips::default()
            },
            "should count the EID that arrived with no UIDs"
        );
        let bad = entry
            .ids
            .get("bad.example.com")
            .expect("should keep the record beside the empty EID");
        assert_eq!(bad.eids().len(), 1, "should drop only the empty EID");
        assert_valid_record_kept(&entry);
    }

    #[test]
    fn unreadable_record_fails_validation_until_dropped() {
        let text = row_beside_valid_record(&serde_json::json!({ "uid": 5 }));
        let entry: KvEntry = serde_json::from_str(&text).expect("should parse the row");

        assert!(
            entry.validate().is_err(),
            "should not write back a placeholder for an unreadable record"
        );
    }

    #[test]
    fn row_read_leniently_is_written_without_skipped_values() {
        let text = row_beside_valid_record(&serde_json::json!({
            "uid": "v",
            "eids": [{ "mm": 6, "uids": [
                { "id": "v", "atype": 1 },
                { "id": "x", "atype": -1 }
            ] }]
        }));
        let (mut entry, _) = read_row(&text);

        let written = serde_json::to_value(&entry).expect("should serialize the row");

        assert_eq!(
            written["ids"]["bad.example.com"],
            serde_json::json!({ "uid": "v", "eids": [{ "uids": [{ "id": "v", "atype": 1 }] }] }),
            "should write the record without the skipped field and UID"
        );
        assert!(
            entry.drop_unreadable_ids().is_empty(),
            "should report nothing on a second pass"
        );
    }

    #[test]
    fn validate_rejects_oversized_inserter_and_matcher() {
        let long: Box<str> = "a"
            .repeat(crate::ec::eid_types::MAX_EID_FIELD_BYTES + 1)
            .into();
        let cases = [
            EidFields {
                inserter: Some(long.clone()),
                ..EidFields::default()
            },
            EidFields {
                matcher: Some(long),
                ..EidFields::default()
            },
        ];
        for fields in cases {
            let eid = KvEid::new(fields, vec![provider_uid("v", Expiry::Never)]);
            let record =
                KvPartnerId::from_eids(vec![eid], UnixSeconds::new(1)).expect("should build");
            let mut entry = KvEntry::minimal("ids.example.com", "v", 1);
            entry.ids.insert("ids.example.com".to_owned(), record);

            assert!(
                entry.validate().is_err(),
                "should refuse to write an oversized inserter or matcher"
            );
        }
    }

    #[test]
    fn refresh_is_due_only_while_the_uid_is_live() {
        let uid = KvUid::new(
            UidValue::try_from("p-1").expect("should build uid"),
            AgentType::try_from(1).expect("should build atype"),
            None,
            None,
            Expiry::At(UnixSeconds::new(5000)),
        )
        .with_refresh(KvRefresh {
            state: "refresh-state".to_owned(),
            from: UnixSeconds::new(1000),
        });

        assert!(
            !uid.refresh_due(UnixSeconds::new(999)),
            "should wait for `from`"
        );
        assert!(
            uid.refresh_due(UnixSeconds::new(1000)),
            "should be due at `from`"
        );
        assert!(
            !uid.refresh_due(UnixSeconds::new(5000)),
            "should stop refreshing once the UID expires"
        );
    }

    #[test]
    fn matching_provider_record_is_kept_without_a_clock() {
        // Arrange
        let record: KvPartnerId = serde_json::from_value(json!({
            "uid": "matching-uid",
            "eids": [{"uids": [{
                "id": "matching-uid", "atype": 1, "owner": "example-provider", "exp": 2000
            }]}]
        }))
        .expect("should decode provider record");

        // Act
        let without_clock = record.matches_live_uid("matching-uid", None);
        let while_live = record.matches_live_uid("matching-uid", Some(UnixSeconds::new(1999)));
        let once_expired = record.matches_live_uid("matching-uid", Some(UnixSeconds::new(2000)));
        let other_value = record.matches_live_uid("other-uid", None);

        // Assert
        assert!(
            without_clock,
            "should keep the owned record when expiry cannot be checked"
        );
        assert!(while_live, "should match a live UID");
        assert!(!once_expired, "should replace an expired matching UID");
        assert!(!other_value, "should not match a different value");
    }
}
