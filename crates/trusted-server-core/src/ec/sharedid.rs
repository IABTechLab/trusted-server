//! `SharedID` handled the way Prebid's `SharedID` module defines it.
//!
//! The publisher configures `SharedID` as a managed Prebid User ID module
//! (`sharedId`, or its older name `pubCommonId`). Its `storage.name` names the
//! browser cookie the server reads. Prebid sends the ID under source
//! `pubcid.org` with agent type 1, so the server stores and sends it that way
//! too, and re-files a record still holding it under the legacy `sharedid.org`
//! source on the record's next write. Either `_pubcid_optout` or
//! `_pbjs_id_optout`, with any value, stops the server reading, storing and
//! sending it. The latter also withholds every partner ID from auctions and
//! the browser mirror.
//!
//! When Prebid keeps the `SharedID` in a cookie, a document navigation with EC
//! and EID consent writes the cookie back from the EC record if the request
//! has none or a different value. The read-only EC callback updates the
//! `<name>_cst` companion after the page reports its settled TCF state.
//! When neither the record nor the request has a `SharedID`, the
//! server creates one when generation is enabled, a UUID v4 as Prebid writes,
//! in the navigation's one
//! page-load write: itself, or through the `sharedid` identity provider when
//! one owns the source. Without an enabled `sharedid` provider, creation is
//! always on with cookie storage and has no switch; a provider's `generate`
//! setting (on by default with cookie storage) decides otherwise. Either
//! opt-out cookie, or a navigation whose consent does not allow the
//! EC, expires both cookies. Unlike the EC cookie, which only an explicit
//! withdrawal expires, that includes consent that is merely undecided.
//! A matching record's active enabled-owner opt-out also expires carried
//! managed cookies instead of refreshing their companion.

use std::borrow::Cow;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use edgezero_core::body::Body as EdgeBody;
use http::{HeaderValue, Request, Response, header};
use uuid::Uuid;

use crate::consent::{ConsentContext, allows_eid_persistence};
use crate::cookies::cookie_value_all_fields;
use crate::integrations::prebid::{
    PrebidConsentHashFormat, PrebidManagedUserIdConfig, PrebidUserIdStorageType,
};
use crate::openrtb::Eid;
use crate::settings::Settings;

use super::eid_types::UnixSeconds;
use super::eids::{StoredRecordPolicy, StoredUidPolicy, source_views, stored_record_policy};
use super::kv::{KvIdentityGraph, PartnerIdUpdate};
use super::kv_types::KvEntry;
use super::registry::PartnerRegistry;
use super::{EcContext, EcKvSnapshot, checked_current_timestamp, log_id};

/// Source Prebid sends `SharedID` under, and the one the server stores and
/// sends it under.
pub const SHAREDID_SOURCE: &str = "pubcid.org";

/// Source the server used to store `SharedID` under before it followed
/// Prebid. Records holding it are re-filed under [`SHAREDID_SOURCE`].
pub const LEGACY_SHAREDID_SOURCE: &str = "sharedid.org";

/// `OpenRTB` agent type of `SharedID`: a device-based ID.
pub const SHAREDID_ATYPE: i32 = 1;

/// Cookie Prebid's `SharedID` module reads as the reader's opt-out.
pub const SHAREDID_OPTOUT_COOKIE: &str = "_pubcid_optout";

/// Cookie opting the reader out of every Prebid user ID, regardless of value.
pub const PREBID_USER_ID_OPTOUT_COOKIE: &str = "_pbjs_id_optout";

/// Cookie markers that suppress `SharedID` ingestion, generation and write-back.
pub const SHAREDID_OPTOUT_COOKIES: &[&str] =
    &[SHAREDID_OPTOUT_COOKIE, PREBID_USER_ID_OPTOUT_COOKIE];

/// Cookie the server read before it followed Prebid's `storage.name`, still
/// read when Prebid configures no `SharedID` storage.
pub const LEGACY_SHAREDID_COOKIE: &str = "sharedId";

/// Prebid `userSync.userIds` names of the `SharedID` module.
const SHAREDID_MODULE_NAMES: [&str; 2] = ["sharedId", "pubCommonId"];

/// Suffix of the cookie Prebid stores its consent hash in.
const CONSENT_HASH_COOKIE_SUFFIX: &str = "_cst";

/// Lifetime of the written `SharedID` cookies when Prebid configures no
/// `storage.expires`: one year in seconds.
const SHAREDID_COOKIE_MAX_AGE: u32 = 365 * 24 * 60 * 60;

/// Seconds in one day, the unit of Prebid's `storage.expires`.
const SECONDS_PER_DAY: u32 = 24 * 60 * 60;

/// Where Prebid's configuration says the `SharedID` lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SharedIdStorage {
    /// Prebid stores it in this cookie, possibly with local storage too.
    Cookie {
        /// The cookie's name, Prebid's `storage.name`.
        name: String,
        /// How many days Prebid keeps the cookie, its `storage.expires`,
        /// when configured.
        expires_days: Option<u16>,
    },
    /// Prebid stores it only in local storage, which the server cannot read.
    LocalStorageOnly,
    /// Prebid manages no `SharedID` module with storage settings.
    Unconfigured,
}

impl SharedIdStorage {
    /// Resolves the `SharedID` storage from managed Prebid User ID entries.
    ///
    /// Prebid matches entry names case-insensitively, so any case of
    /// `sharedId` or `pubCommonId` selects the module.
    #[must_use]
    pub fn from_managed_user_ids(entries: &[PrebidManagedUserIdConfig]) -> Self {
        let storage = entries
            .iter()
            .filter(|entry| {
                SHAREDID_MODULE_NAMES
                    .iter()
                    .any(|name| entry.name.eq_ignore_ascii_case(name))
            })
            .find_map(|entry| entry.storage.as_ref());
        match storage {
            None => Self::Unconfigured,
            Some(storage) => match storage.storage_type {
                PrebidUserIdStorageType::Cookie | PrebidUserIdStorageType::CookieAndHtml5 => {
                    Self::Cookie {
                        name: storage.name.clone(),
                        expires_days: storage.expires,
                    }
                }
                PrebidUserIdStorageType::Html5 => Self::LocalStorageOnly,
            },
        }
    }

    /// Returns the cookie the server reads the `SharedID` from.
    ///
    /// That is Prebid's configured cookie, or the legacy `sharedId` cookie
    /// when Prebid configures no `SharedID` storage, and `None` when Prebid
    /// keeps it in local storage only.
    #[must_use]
    pub fn cookie_name(&self) -> Option<&str> {
        match self {
            Self::Cookie { name, .. } => Some(name),
            Self::LocalStorageOnly => None,
            Self::Unconfigured => Some(LEGACY_SHAREDID_COOKIE),
        }
    }

    /// Returns the cookie the server may write the `SharedID` back to: Prebid's
    /// configured cookie, and `None` unless Prebid stores it in a cookie, since
    /// Prebid would not read a server-written value from anywhere else.
    #[must_use]
    pub fn write_back_cookie(&self) -> Option<&str> {
        match self {
            Self::Cookie { name, .. } => Some(name),
            Self::LocalStorageOnly | Self::Unconfigured => None,
        }
    }

    /// Returns the `Max-Age` of the cookies the server writes back: Prebid's
    /// `storage.expires` in seconds when configured, else one year, so a
    /// written cookie never outlives the retention the publisher set.
    #[must_use]
    pub fn write_back_max_age(&self) -> u32 {
        match self {
            Self::Cookie {
                expires_days: Some(days),
                ..
            } => u32::from(*days).saturating_mul(SECONDS_PER_DAY),
            Self::Cookie {
                expires_days: None, ..
            }
            | Self::LocalStorageOnly
            | Self::Unconfigured => SHAREDID_COOKIE_MAX_AGE,
        }
    }
}

/// TCF input reported after the page's Prebid consent handler settles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PrebidTcf {
    /// Prebid has no TCF handler data.
    NoData,
    /// The CMP reported scope, and may have provided a consent string.
    Reported { applies: bool, tc: Option<String> },
}

impl PrebidTcf {
    /// Parses one bounded, hash-only observation for the EC GET callback.
    pub(crate) fn parse(value: &str, max_signal: usize) -> Option<Self> {
        match value {
            "none" => Some(Self::NoData),
            "0" => Some(Self::Reported {
                applies: false,
                tc: None,
            }),
            _ => {
                let (scope, tc) = value.split_once(':')?;
                let applies = match scope {
                    "0" => false,
                    "1" => true,
                    _ => return None,
                };
                if tc.len() > max_signal
                    || ((applies || !tc.is_empty())
                        && crate::consent::tcf::decode_tc_string(tc).is_err())
                {
                    return None;
                }
                Some(Self::Reported {
                    applies,
                    tc: Some(tc.to_owned()),
                })
            }
        }
    }
}

/// The `SharedID` cookies one request carried.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SharedIdRequest {
    value: Option<String>,
    opted_out: bool,
    consent_hash_format: PrebidConsentHashFormat,
    observed_tcf: Option<PrebidTcf>,
    /// The cookie the response may write back to, with the request's value
    /// of its consent-hash companion.
    write_back: Option<WriteBackCookies>,
}

/// The `SharedID` cookie the server writes back, and the request's
/// `<name>_cst` value.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WriteBackCookies {
    name: String,
    consent_hash: Option<String>,
    /// `Max-Age` of both written cookies.
    max_age: u32,
}

impl WriteBackCookies {
    fn consent_hash_cookie_name(&self) -> String {
        format!("{}{CONSENT_HASH_COOKIE_SUFFIX}", self.name)
    }
}

/// Returns whether any Cookie field carries the `SharedID` opt-out marker.
pub(crate) fn sharedid_opted_out<B>(request: &Request<B>) -> bool {
    SHAREDID_OPTOUT_COOKIES
        .iter()
        .any(|name| cookie_value_all_fields(request, name).is_some())
}

/// Returns whether any Cookie field carries Prebid's global user-ID opt-out.
pub(crate) fn prebid_user_ids_opted_out<B>(request: &Request<B>) -> bool {
    cookie_value_all_fields(request, PREBID_USER_ID_OPTOUT_COOKIE).is_some()
}

impl SharedIdRequest {
    /// Reads the `SharedID` cookie named `cookie_name` and the opt-out from
    /// the request.
    ///
    /// Prebid URL-encodes cookie values, so the value is decoded.
    #[must_use]
    pub fn from_request<B>(cookie_name: Option<&str>, req: &Request<B>) -> Self {
        let value = cookie_name
            .and_then(|name| cookie_value_all_fields(req, name))
            .map(|value| decode_cookie_value(value).into_owned())
            .filter(|value| !value.trim().is_empty());
        let opted_out = sharedid_opted_out(req);
        Self {
            value,
            opted_out,
            consent_hash_format: PrebidConsentHashFormat::default(),
            observed_tcf: None,
            write_back: None,
        }
    }

    /// Reads the `SharedID` cookies a navigation may write back: the cookie
    /// `storage` names, its `<name>_cst` companion and the opt-out.
    ///
    /// Without a cookie to write back to, this reads what
    /// [`Self::from_request`] reads.
    #[must_use]
    pub fn for_write_back<B>(storage: &SharedIdStorage, req: &Request<B>) -> Self {
        let mut request = Self::from_request(storage.cookie_name(), req);
        request.write_back = storage.write_back_cookie().map(|name| {
            let mut cookies = WriteBackCookies {
                name: name.to_owned(),
                consent_hash: None,
                max_age: storage.write_back_max_age(),
            };
            cookies.consent_hash =
                cookie_value_all_fields(req, &cookies.consent_hash_cookie_name())
                    .map(|value| decode_cookie_value(value).into_owned());
            cookies
        });
        request
    }

    /// Records CMP input for this read-only callback's hash calculation.
    pub(crate) fn observe_tcf_for_hash(&mut self, observation: PrebidTcf) {
        self.observed_tcf = Some(observation);
    }

    /// Selects the startup-resolved format for this request's companion cookie.
    pub(crate) fn with_consent_hash_format(mut self, format: PrebidConsentHashFormat) -> Self {
        self.consent_hash_format = format;
        self
    }

    /// Returns the `SharedID` cookie value the server may read, or `None`
    /// when the reader opted out.
    #[must_use]
    pub fn readable_value(&self) -> Option<&str> {
        if self.opted_out {
            return None;
        }
        self.value.as_deref()
    }

    /// Returns whether the request carried the `SharedID` cookie, whether or
    /// not the reader opted out.
    #[must_use]
    pub fn has_value(&self) -> bool {
        self.value.is_some()
    }

    /// Returns whether the request carried either `SharedID` opt-out marker.
    #[must_use]
    pub fn opted_out(&self) -> bool {
        self.opted_out
    }
}

#[cfg(test)]
impl SharedIdRequest {
    /// Builds a request carrying only a `SharedID` cookie.
    pub(crate) fn with_value_for_test(value: &str) -> Self {
        Self {
            value: Some(value.to_owned()),
            ..Self::default()
        }
    }

    /// Builds a request carrying a `SharedID` cookie and `_pubcid_optout`.
    pub(crate) fn opted_out_for_test(value: &str) -> Self {
        Self {
            value: Some(value.to_owned()),
            opted_out: true,
            ..Self::default()
        }
    }
}

/// Returns whether `source` carries `SharedID`.
#[must_use]
pub fn is_sharedid_source(source: &str) -> bool {
    source.eq_ignore_ascii_case(SHAREDID_SOURCE)
        || source.eq_ignore_ascii_case(LEGACY_SHAREDID_SOURCE)
}

/// Returns the source the server sends a stored source under:
/// [`SHAREDID_SOURCE`] for either `SharedID` source, else `source` itself.
#[must_use]
pub fn canonical_source(source: &str) -> &str {
    if is_sharedid_source(source) {
        SHAREDID_SOURCE
    } else {
        source
    }
}

/// Rewrites `SharedID` EIDs to [`SHAREDID_SOURCE`] with agent type 1, so a
/// later merge keeps one EID for the same ID from any source.
pub(crate) fn canonicalize_sharedid_eid(eid: &mut Eid) {
    if !is_sharedid_source(&eid.source) {
        return;
    }
    if eid.source != SHAREDID_SOURCE {
        SHAREDID_SOURCE.clone_into(&mut eid.source);
    }
    for uid in &mut eid.uids {
        uid.atype = Some(SHAREDID_ATYPE);
    }
}

/// Drops `SharedID` EIDs from an outbound set when the reader opted out.
#[must_use]
pub(crate) fn strip_opted_out_sharedid_eids(
    eids: Option<Vec<Eid>>,
    opted_out: bool,
) -> Option<Vec<Eid>> {
    if !opted_out {
        return eids;
    }
    eids.map(|eids| {
        eids.into_iter()
            .filter(|eid| !is_sharedid_source(&eid.source))
            .collect()
    })
}

/// Drops `SharedID` record updates read from the request when the reader
/// opted out.
#[must_use]
pub(crate) fn drop_opted_out_sharedid_updates(
    updates: Vec<PartnerIdUpdate>,
    sharedid: &SharedIdRequest,
) -> Vec<PartnerIdUpdate> {
    if !sharedid.opted_out {
        return updates;
    }
    updates
        .into_iter()
        .filter(|update| !is_sharedid_source(&update.partner_id))
        .collect()
}

/// Returns a newly created `SharedID` for the record, when Prebid stores it in
/// a cookie the server writes back, the request carries none and no opt-out,
/// and a partner that no identity provider owns is registered for it.
///
/// The update only fills an empty slot in the navigation's page-load write,
/// so a `SharedID` the record already holds wins. A `sharedid` provider that
/// owns the source creates one itself instead.
pub(crate) fn created_sharedid_update(
    sharedid: &SharedIdRequest,
    registry: &PartnerRegistry,
) -> Option<PartnerIdUpdate> {
    if sharedid.write_back.is_none() || sharedid.value.is_some() || sharedid.opted_out {
        return None;
    }
    let source = sharedid_partner_source(registry)?;
    if registry.is_provider_owned(source) {
        return None;
    }
    Some(PartnerIdUpdate::new(source, Uuid::new_v4().to_string()))
}

/// Moves a `SharedID` the record holds under [`LEGACY_SHAREDID_SOURCE`] to
/// [`SHAREDID_SOURCE`], when a partner is registered for that source.
///
/// A `SharedID` the record already holds under [`SHAREDID_SOURCE`] wins, and
/// the legacy copy is dropped.
pub(crate) fn refile_legacy_sharedid(entry: &mut KvEntry, registry: &PartnerRegistry) {
    if registry.get(SHAREDID_SOURCE).is_none() {
        return;
    }
    let Some(legacy) = entry.ids.remove(LEGACY_SHAREDID_SOURCE) else {
        return;
    };
    entry
        .ids
        .entry(SHAREDID_SOURCE.to_owned())
        .or_insert(legacy);
}

/// Returns the partner source a `SharedID` read from the cookie is filed
/// under: [`SHAREDID_SOURCE`] when a partner is registered for it, else
/// [`LEGACY_SHAREDID_SOURCE`] when only that one is.
pub(crate) fn sharedid_partner_source(registry: &PartnerRegistry) -> Option<&str> {
    [SHAREDID_SOURCE, LEGACY_SHAREDID_SOURCE]
        .into_iter()
        .find_map(|source| registry.get(source))
        .map(|partner| partner.source_domain.as_str())
}

fn decode_cookie_value(value: &str) -> Cow<'_, str> {
    urlencoding::decode(value).unwrap_or(Cow::Borrowed(value))
}

/// What the response does with the `SharedID` cookies.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SharedIdWriteBack {
    /// Leave both cookies alone.
    Unchanged,
    /// Set the stored `SharedID` while the companion waits for the page.
    SetSharedId(String),
    /// Set only the consent-hash companion.
    SetConsentHash,
    /// Expire both cookies.
    ExpireBoth,
}

/// Inputs that decide the `SharedID` write-back for one response.
struct SharedIdDecision<'a> {
    request: &'a SharedIdRequest,
    stored: Option<&'a str>,
    ec_allowed: bool,
    eid_allowed: bool,
    owner_opted_out: bool,
    consent_hash: Option<&'a str>,
}

/// Decides the `SharedID` write-back from the request, record and consent.
///
/// A `SharedID` is created in the page-load write, not here.
fn decide_write_back(input: &SharedIdDecision<'_>) -> SharedIdWriteBack {
    let request = input.request;
    let Some(cookies) = &request.write_back else {
        return SharedIdWriteBack::Unchanged;
    };
    if request.opted_out || input.owner_opted_out || !input.ec_allowed {
        if request.value.is_some() || cookies.consent_hash.is_some() {
            return SharedIdWriteBack::ExpireBoth;
        }
        return SharedIdWriteBack::Unchanged;
    }
    if !input.eid_allowed {
        return SharedIdWriteBack::Unchanged;
    }
    if request.observed_tcf.is_some() && request.value.is_none() {
        // A hash-only refresh never creates a SharedID or its record.
        return SharedIdWriteBack::Unchanged;
    }
    match (input.stored, request.value.as_deref()) {
        (Some(stored), browser) if browser != Some(stored) && request.observed_tcf.is_none() => {
            SharedIdWriteBack::SetSharedId(stored.to_owned())
        }
        // Creation in the page-load write failed or was not allowed.
        (None, None) => SharedIdWriteBack::Unchanged,
        _ if input.consent_hash.is_none()
            || cookies.consent_hash.as_deref() == input.consent_hash =>
        {
            SharedIdWriteBack::Unchanged
        }
        _ => SharedIdWriteBack::SetConsentHash,
    }
}

/// Expires managed `SharedID` cookies on any finalized response after denial
/// or opt-out, when the request carried them (S2S design §10, WB-1).
pub(crate) fn expire_sharedid_on_denied_consent(
    settings: &Settings,
    sharedid: &SharedIdRequest,
    response: &mut Response<EdgeBody>,
) {
    let decision = decide_write_back(&SharedIdDecision {
        request: sharedid,
        stored: None,
        ec_allowed: false,
        eid_allowed: false,
        owner_opted_out: false,
        consent_hash: None,
    });
    if decision == SharedIdWriteBack::ExpireBoth {
        expire_sharedid_cookies(settings, sharedid, response);
    }
}

/// Where the managed-cookie policy obtains its time.
#[derive(Clone, Copy)]
pub(crate) enum SharedIdWriteBackTime {
    /// Reuse the finalizer's supplied time, including authoritative failure.
    Finalize(Option<UnixSeconds>),
    /// Read checked time lazily for an EC GET's relevant matching record.
    EcGet,
}

#[derive(Debug, PartialEq, Eq)]
enum WriteBackClock {
    Ready(UnixSeconds),
    NotNeeded,
    Failed,
}

impl SharedIdWriteBackTime {
    fn resolve(
        self,
        entry: Option<&KvEntry>,
        source: &str,
        registry: &PartnerRegistry,
        read_clock: impl FnOnce() -> Option<UnixSeconds>,
    ) -> WriteBackClock {
        match self {
            Self::Finalize(Some(now)) => WriteBackClock::Ready(now),
            Self::Finalize(None) => WriteBackClock::Failed,
            Self::EcGet => {
                let needs_time = entry.is_some_and(|entry| {
                    entry.ids.contains_key(source)
                        || registry
                            .source_owner_opt_out_until(source, entry)
                            .is_some_and(|until| until.get() > 0)
                });
                if !needs_time {
                    return WriteBackClock::NotNeeded;
                }
                read_clock().map_or(WriteBackClock::Failed, WriteBackClock::Ready)
            }
        }
    }
}

/// Writes the `SharedID` cookies back from the EC record on a consented
/// navigation, after the navigation's page-load write.
///
/// Reads the record once when the request has not read it yet, and never
/// writes it. Navigation time is reused and never retried. EC GET reads time
/// only for a matching stored candidate or relevant enabled-owner memory.
/// Without time, no positive cookie is written; known matching owner memory
/// conservatively expires carried managed cookies and their companion.
pub(crate) async fn apply_sharedid_write_back(
    settings: &Settings,
    ec_context: &mut EcContext,
    graph: &KvIdentityGraph,
    registry: &PartnerRegistry,
    sharedid: &SharedIdRequest,
    time: SharedIdWriteBackTime,
    response: &mut Response<EdgeBody>,
) {
    if sharedid.write_back.is_none() {
        return;
    }
    let Some(ec_id) = ec_context.ec_value().map(str::to_owned) else {
        return;
    };
    let Some(source) = sharedid_partner_source(registry).map(str::to_owned) else {
        log::debug!("SharedID: skipping write-back, no SharedID partner is configured");
        return;
    };
    if sharedid.opted_out {
        expire_sharedid_on_denied_consent(settings, sharedid, response);
        return;
    }
    let consent = ec_context.consent();
    let eid_allowed = allows_eid_persistence(consent);
    // Cookie presence alone establishes neither the page's scope nor the absence
    // of a TCF handler. Only a settled observation can produce a companion.
    let consent_hash = sharedid.observed_tcf.as_ref().map(|observation| {
        let tcf = match observation {
            PrebidTcf::NoData => None,
            PrebidTcf::Reported { applies, tc } => Some((*applies, tc.as_deref())),
        };
        hash_with_tcf(consent, sharedid.consent_hash_format, tcf)
    });

    if eid_allowed
        && !sharedid.opted_out
        && matches!(ec_context.kv_snapshot(), EcKvSnapshot::NotRead)
    {
        let snapshot = graph.load_snapshot(&ec_id).await;
        ec_context.set_kv_snapshot(snapshot);
    }
    let entry = ec_context
        .kv_snapshot()
        .entry_for(&ec_id)
        .filter(|entry| entry.consent.ok);
    let (stored, owner_opted_out) = match time.resolve(entry, &source, registry, || {
        checked_current_timestamp().map(UnixSeconds::new)
    }) {
        WriteBackClock::Ready(now) => (
            entry.and_then(|entry| {
                stored_sharedid(entry, &source, registry, ec_context.consent(), now)
            }),
            entry.is_some_and(|entry| registry.source_owner_opted_out(&source, entry, now)),
        ),
        // There is neither a stored candidate nor relevant owner memory.
        WriteBackClock::NotNeeded => (None, false),
        WriteBackClock::Failed => {
            if entry.is_some_and(|entry| {
                registry
                    .source_owner_opt_out_until(&source, entry)
                    .is_some_and(|until| until.get() > 0)
            }) {
                expire_sharedid_on_denied_consent(settings, sharedid, response);
            }
            return;
        }
    };
    let decision = decide_write_back(&SharedIdDecision {
        request: sharedid,
        stored: stored.as_deref(),
        ec_allowed: true,
        eid_allowed,
        owner_opted_out,
        consent_hash: consent_hash.as_deref(),
    });
    if decision != SharedIdWriteBack::ExpireBoth && entry.is_none() {
        log::debug!(
            "SharedID: skipping write-back for '{}' without a live record",
            log_id(&ec_id)
        );
        return;
    }

    // SID-2 and SID-6: the reader keeps the stored SharedID only when it is
    // not opted out and Purpose 4 allows EIDs; it is then set or already
    // matches the browser cookie.
    let kept = match &decision {
        SharedIdWriteBack::SetSharedId(value) => Some(value.clone()),
        SharedIdWriteBack::Unchanged | SharedIdWriteBack::SetConsentHash
            if eid_allowed && !sharedid.opted_out =>
        {
            stored.clone()
        }
        _ => None,
    };
    ec_context.set_kept_sharedid(kept);
    match decision {
        SharedIdWriteBack::Unchanged => {}
        SharedIdWriteBack::ExpireBoth => {
            expire_sharedid_cookies(settings, sharedid, response);
            return;
        }
        SharedIdWriteBack::SetConsentHash => {
            if let Some(hash) = consent_hash.as_deref() {
                set_consent_hash_cookie(settings, sharedid, hash, response);
            }
        }
        SharedIdWriteBack::SetSharedId(value) => {
            set_sharedid_cookie(settings, sharedid, &value, response)
        }
    }
    if consent_hash.is_some() && eid_allowed && sharedid.value.is_some() {
        response
            .headers_mut()
            .insert("x-ts-prebid-hash", HeaderValue::from_static("confirmed"));
    }
}

/// Returns a live `SharedID` eligible under the shared stored-record policy.
fn stored_sharedid(
    entry: &KvEntry,
    source: &str,
    registry: &PartnerRegistry,
    consent: &ConsentContext,
    now: UnixSeconds,
) -> Option<String> {
    let record = entry.ids.get(source)?;
    if stored_record_policy(source, record, entry, registry, now) != StoredRecordPolicy::Eligible {
        return None;
    }
    source_views(
        source,
        record,
        SHAREDID_ATYPE,
        StoredUidPolicy::new(registry, consent, now),
    )
    .flat_map(|view| Eid::from(view).uids)
    .map(|uid| uid.id)
    .next()
}

fn sharedid_set_cookie(settings: &Settings, name: &str, value: &str, max_age: u32) -> String {
    format!(
        "{name}={}; Domain={}; Path=/; Secure; SameSite=Lax; Max-Age={max_age}",
        urlencoding::encode(value),
        settings.publisher.ec_cookie_domain(),
    )
}

fn append_set_cookie(response: &mut Response<EdgeBody>, cookie: &str) {
    match HeaderValue::from_str(cookie) {
        Ok(value) => {
            response.headers_mut().append(header::SET_COOKIE, value);
        }
        Err(err) => log::warn!("SharedID: skipping Set-Cookie with invalid header value: {err}"),
    }
}

fn set_sharedid_cookie(
    settings: &Settings,
    sharedid: &SharedIdRequest,
    value: &str,
    response: &mut Response<EdgeBody>,
) {
    let Some(cookies) = &sharedid.write_back else {
        return;
    };
    let cookie = sharedid_set_cookie(settings, &cookies.name, value, cookies.max_age);
    append_set_cookie(response, &cookie);
}

fn set_consent_hash_cookie(
    settings: &Settings,
    sharedid: &SharedIdRequest,
    consent_hash: &str,
    response: &mut Response<EdgeBody>,
) {
    let Some(cookies) = &sharedid.write_back else {
        return;
    };
    let cookie = sharedid_set_cookie(
        settings,
        &cookies.consent_hash_cookie_name(),
        consent_hash,
        cookies.max_age,
    );
    append_set_cookie(response, &cookie);
}

fn expire_sharedid_cookies(
    settings: &Settings,
    sharedid: &SharedIdRequest,
    response: &mut Response<EdgeBody>,
) {
    let Some(cookies) = &sharedid.write_back else {
        return;
    };
    append_set_cookie(
        response,
        &sharedid_set_cookie(settings, &cookies.name, "", 0),
    );
    append_set_cookie(
        response,
        &sharedid_set_cookie(settings, &cookies.consent_hash_cookie_name(), "", 0),
    );
}

/// Computes the consent hash Prebid stores in `<name>_cst`.
///
/// Mirrors Prebid's `getConsentHash()`: each consent handler (TCF, US
/// Privacy, GPP, COPPA, in that order) hashes its data with cyrb53, the
/// joined handler hashes are hashed again, and the low 32 bits are written
/// little-endian in base64. The handler data comes from the request's consent
/// cookies, assuming Prebid's TCF, GPP and US Privacy modules read the same
/// strings from the CMP. Prebid hashes the CMP's GPP `applicableSections` as
/// reported, sentinels included, so the GPP part uses
/// [`ConsentContext::applicable_sections`] verbatim and falls back to the
/// header's sections only without `__gpp_sid`.
/// The selected format controls whether TCF includes Additional Consent,
/// whether disabled COPPA contributes literal `0` or the hash of JSON `false`,
/// and what a handler without data contributes; see
/// [`consent_handler_hash`].
fn hash_with_tcf(
    consent: &ConsentContext,
    format: PrebidConsentHashFormat,
    tcf: Option<(bool, Option<&str>)>,
) -> String {
    let gdpr = tcf.map_or_else(
        || serde_json::Value::Null,
        |(scope, tc)| match format {
            PrebidConsentHashFormat::Legacy | PrebidConsentHashFormat::WithCoppa => {
                serde_json::json!([scope, tc])
            }
            PrebidConsentHashFormat::WithAddtlConsent | PrebidConsentHashFormat::WithNullHash => {
                serde_json::json!([scope, tc, consent.raw_ac_string])
            }
        },
    );
    let usp = consent
        .raw_us_privacy
        .as_ref()
        .map_or_else(|| serde_json::Value::Null, |usp| serde_json::json!(usp));
    let gpp = consent.raw_gpp_string.as_ref().map_or_else(
        || serde_json::Value::Null,
        |gpp| {
            let sections = consent
                .applicable_sections
                .as_deref()
                .or(consent.gpp_section_ids.as_deref())
                .unwrap_or_default();
            serde_json::json!([sections, gpp])
        },
    );
    let handlers = [
        consent_handler_hash(&gdpr, format),
        consent_handler_hash(&usp, format),
        consent_handler_hash(&gpp, format),
        match format {
            PrebidConsentHashFormat::Legacy => "0".to_owned(),
            PrebidConsentHashFormat::WithCoppa
            | PrebidConsentHashFormat::WithAddtlConsent
            | PrebidConsentHashFormat::WithNullHash => cyrb53("false").to_string(),
        },
    ];
    encode_consent_hash(cyrb53(&handlers.join(":")))
}

/// Returns one consent handler's contribution to Prebid's combined hash.
///
/// Prebid.js 11.14 through 11.53 resolve a handler without consent data
/// before `userId` first reads its hash. That resolution leaves the cached
/// hash unset, so the combined hash joins an empty string for it. Earlier
/// releases and 11.54 onward hash JSON `null` instead.
fn consent_handler_hash(data: &serde_json::Value, format: PrebidConsentHashFormat) -> String {
    let empty_without_data = matches!(
        format,
        PrebidConsentHashFormat::WithCoppa | PrebidConsentHashFormat::WithAddtlConsent
    );
    if data.is_null() && empty_without_data {
        return String::new();
    }
    cyrb53(&data.to_string()).to_string()
}

fn encode_consent_hash(hash: u64) -> String {
    let mut bytes = Vec::with_capacity(4);
    let mut remaining = hash;
    while remaining > 0 {
        bytes.push((remaining & 0xff) as u8);
        remaining = (remaining & 0xffff_ffff) >> 8;
    }
    BASE64.encode(bytes)
}

/// Prebid's cyrb53 string hash over UTF-16 code units.
fn cyrb53(input: &str) -> u64 {
    let mut h1: u32 = 0xdead_beef;
    let mut h2: u32 = 0x41c6_ce57;
    for unit in input.encode_utf16() {
        let unit = u32::from(unit);
        h1 = (h1 ^ unit).wrapping_mul(2_654_435_761);
        h2 = (h2 ^ unit).wrapping_mul(1_597_334_677);
    }
    h1 = (h1 ^ (h1 >> 16)).wrapping_mul(2_246_822_507)
        ^ (h2 ^ (h2 >> 13)).wrapping_mul(3_266_489_909);
    h2 = (h2 ^ (h2 >> 16)).wrapping_mul(2_246_822_507)
        ^ (h1 ^ (h1 >> 13)).wrapping_mul(3_266_489_909);
    (u64::from(h2 & 0x001f_ffff) << 32) | u64::from(h1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consent::jurisdiction::Jurisdiction;
    use crate::consent::{
        ConsentPipelineInput, RawConsentSignals, build_consent_context, build_context_from_signals,
    };
    use crate::consent_config::{ConsentConfig, ConsentMode};
    use crate::cookies::parse_cookies_to_jar;
    use crate::ec::eid_types::{AgentType, EidFields, Expiry, ProviderId, UidValue};
    use crate::ec::kv_types::{KvEid, KvUid};
    use crate::integrations::prebid::PrebidManagedUserIdStorage;
    use crate::openrtb::Uid;
    use crate::settings::EcPartner;
    use crate::test_support::tests::create_test_settings;

    use super::super::kv_types::KvPartnerId;

    fn managed(
        name: &str,
        storage: Option<(PrebidUserIdStorageType, &str)>,
    ) -> PrebidManagedUserIdConfig {
        PrebidManagedUserIdConfig {
            name: name.to_owned(),
            params: serde_json::Map::new(),
            storage: storage.map(|(storage_type, cookie)| PrebidManagedUserIdStorage {
                storage_type,
                name: cookie.to_owned(),
                expires: None,
                refresh_in_seconds: None,
            }),
        }
    }

    fn partner(source: &str) -> EcPartner {
        serde_json::from_value(serde_json::json!({
            "name": source,
            "source_domain": source,
            "bidstream_enabled": true,
        }))
        .expect("should build test partner")
    }

    fn registry(sources: &[&str]) -> PartnerRegistry {
        let partners: Vec<_> = sources.iter().map(|source| partner(source)).collect();
        PartnerRegistry::from_config(&partners).expect("should build test registry")
    }

    fn live_entry() -> KvEntry {
        let mut entry = KvEntry::tombstone(1000);
        entry.consent.ok = true;
        entry
    }

    fn request(cookies: &str) -> Request<()> {
        Request::builder()
            .header(http::header::COOKIE, cookies)
            .body(())
            .expect("should build request")
    }

    const EXAMPLE_TC_STRING: &str = "CPXxRfAPXxRfAAfKABENB-CgAAAAAAAAAAYgAAAAAAAA";
    const STORED_ID: &str = "11111111-2222-4333-8444-555555555555";
    const OTHER_ID: &str = "66666666-7777-4888-9999-aaaaaaaaaaaa";
    const CONSENT_HASH: &str = "znv0HA==";

    fn prebid_consent_hash(consent: &ConsentContext, format: PrebidConsentHashFormat) -> String {
        hash_with_tcf(
            consent,
            format,
            consent
                .raw_tc_string
                .as_deref()
                .map(|tc| (consent.gdpr_applies, Some(tc))),
        )
    }

    fn write_back_request(cookies: &str) -> SharedIdRequest {
        SharedIdRequest::for_write_back(
            &SharedIdStorage::Cookie {
                name: "_pubcid".to_owned(),
                expires_days: None,
            },
            &request(cookies),
        )
    }

    fn decide(
        request: &SharedIdRequest,
        stored: Option<&str>,
        ec_allowed: bool,
        eid_allowed: bool,
    ) -> SharedIdWriteBack {
        decide_write_back(&SharedIdDecision {
            request,
            stored,
            ec_allowed,
            eid_allowed,
            owner_opted_out: false,
            consent_hash: Some(CONSENT_HASH),
        })
    }

    #[test]
    fn cyrb53_matches_prebid_vectors() {
        assert_eq!(
            cyrb53(""),
            3_338_908_027_751_811,
            "should hash the empty string"
        );
        assert_eq!(cyrb53("abc"), 5_059_922_895_146_125, "should hash `abc`");
    }

    #[test]
    fn consent_hash_matches_prebid_without_consent_data() {
        assert_eq!(
            prebid_consent_hash(
                &ConsentContext::default(),
                PrebidConsentHashFormat::default()
            ),
            CONSENT_HASH,
            "should match Prebid's hash with no consent data"
        );
    }

    #[test]
    fn consent_hash_matches_prebid_for_each_consent_string() {
        let cases = [
            (
                ConsentContext {
                    raw_tc_string: Some(EXAMPLE_TC_STRING.to_owned()),
                    gdpr_applies: true,
                    ..ConsentContext::default()
                },
                "FpjVEA==",
                "TCF",
            ),
            (
                ConsentContext {
                    raw_us_privacy: Some("1YNN".to_owned()),
                    ..ConsentContext::default()
                },
                "32Bazg==",
                "US Privacy",
            ),
            (
                ConsentContext {
                    raw_gpp_string: Some(format!("DBABMA~{EXAMPLE_TC_STRING}")),
                    gpp_section_ids: Some(vec![7]),
                    ..ConsentContext::default()
                },
                "gX2afg==",
                "GPP",
            ),
        ];

        for (consent, expected, label) in cases {
            assert_eq!(
                prebid_consent_hash(&consent, PrebidConsentHashFormat::default()),
                expected,
                "should match Prebid's hash for {label}"
            );
        }
    }

    #[test]
    fn consent_hash_uses_the_cmps_applicable_sections() {
        let gpp_string = format!("DBABMA~{EXAMPLE_TC_STRING}");
        let cases = [
            (Some("0"), "8yh/FQ==", "[0] with a decodable header"),
            (Some("-1"), "/iN0/Q==", "no applicable section"),
            (Some("-1,7"), "8HpQbw==", "a sentinel mixed with a section"),
            (Some("7,2"), "IaAWZA==", "two sections in the CMP's order"),
            (None, "/lGVqw==", "no __gpp_sid, header section 2"),
        ];

        for (gpp_sid, expected, label) in cases {
            let consent = build_context_from_signals(&RawConsentSignals {
                raw_gpp_string: Some(gpp_string.clone()),
                raw_gpp_sid: gpp_sid.map(str::to_owned),
                ..RawConsentSignals::default()
            });

            assert_eq!(
                prebid_consent_hash(&consent, PrebidConsentHashFormat::default()),
                expected,
                "should match Prebid's hash for {label}"
            );
        }
    }

    #[test]
    fn consent_hash_formats_match_tagged_prebid() {
        // Prebid.js 11.14 through 11.53 contribute an empty string for each
        // handler without data, so these vectors differ from 11.54 onward
        // even where the handler inputs are identical.
        for (format, expected_tcf, expected_empty) in [
            (PrebidConsentHashFormat::Legacy, "FpjVEA==", "znv0HA=="),
            (PrebidConsentHashFormat::WithCoppa, "S0Rasw==", "166wsg=="),
            (
                PrebidConsentHashFormat::WithAddtlConsent,
                "kH3xXg==",
                "166wsg==",
            ),
            (
                PrebidConsentHashFormat::WithNullHash,
                "rW19lA==",
                "WqQzgg==",
            ),
        ] {
            let consent = ConsentContext {
                raw_tc_string: Some(EXAMPLE_TC_STRING.to_owned()),
                gdpr_applies: true,
                ..ConsentContext::default()
            };
            assert_eq!(
                prebid_consent_hash(&consent, format),
                expected_tcf,
                "should match tagged Prebid TCF hashing for {format:?}"
            );
            assert_eq!(
                prebid_consent_hash(&ConsentContext::default(), format),
                expected_empty,
                "should match tagged Prebid without a TCF handler for {format:?}"
            );
        }
    }

    #[test]
    fn consent_hash_formats_preserve_raw_gpp_sections() {
        for (sections, expected) in [
            (vec![0], ["fTQ4RA==", "cnUHuw==", "AsdswQ==", "bI8SRQ=="]),
            (vec![-1], ["iJXWuA==", "8UabPg==", "8fPaBA==", "uf4Djg=="]),
            (
                vec![-1, 7],
                ["K+fw0w==", "FtqRSQ==", "201OCw==", "rUI9Kg=="],
            ),
        ] {
            let consent = ConsentContext {
                raw_tc_string: Some(EXAMPLE_TC_STRING.to_owned()),
                gdpr_applies: true,
                raw_gpp_string: Some(format!("DBABMA~{EXAMPLE_TC_STRING}")),
                applicable_sections: Some(sections),
                gpp_section_ids: Some(vec![2]),
                ..ConsentContext::default()
            };
            for (format, expected) in [
                PrebidConsentHashFormat::Legacy,
                PrebidConsentHashFormat::WithCoppa,
                PrebidConsentHashFormat::WithAddtlConsent,
                PrebidConsentHashFormat::WithNullHash,
            ]
            .into_iter()
            .zip(expected)
            {
                assert_eq!(
                    prebid_consent_hash(&consent, format),
                    expected,
                    "should hash CMP sections verbatim for {format:?}"
                );
            }
        }
    }

    #[test]
    fn proxy_mode_consent_hash_matches_decode_mode_without_gpp_sid() {
        // Arrange
        let gpp_string = format!("DBABMA~{EXAMPLE_TC_STRING}");
        let jar = parse_cookies_to_jar(&format!("__gpp={gpp_string}"));
        let request = Request::builder()
            .body(EdgeBody::empty())
            .expect("should build request");
        let config = ConsentConfig {
            mode: ConsentMode::Proxy,
            ..ConsentConfig::default()
        };

        // Act
        let consent = build_consent_context(&ConsentPipelineInput {
            jar: Some(&jar),
            req: &request,
            config: &config,
            geo: None,
        });

        // Assert
        assert_eq!(
            prebid_consent_hash(&consent, PrebidConsentHashFormat::default()),
            "/lGVqw==",
            "should hash the GPP header's sections, as Prebid sees the same CMP"
        );
    }

    #[test]
    fn write_back_reads_the_cookie_and_its_decoded_companion() {
        let read = write_back_request(&format!("_pubcid={STORED_ID}; _pubcid_cst=znv0HA%3D%3D"));

        assert_eq!(
            read.readable_value(),
            Some(STORED_ID),
            "should read the cookie"
        );
        assert_eq!(
            read.write_back
                .as_ref()
                .and_then(|cookies| cookies.consent_hash.as_deref()),
            Some(CONSENT_HASH),
            "should URL-decode the companion"
        );
    }

    #[test]
    fn only_cookie_storage_writes_back() {
        for storage in [
            SharedIdStorage::LocalStorageOnly,
            SharedIdStorage::Unconfigured,
        ] {
            let read = SharedIdRequest::for_write_back(&storage, &request("other=1"));

            assert_eq!(
                decide(&read, Some(STORED_ID), true, true),
                SharedIdWriteBack::Unchanged,
                "should not write back with {storage:?}"
            );
        }
    }

    #[test]
    fn record_present_and_cookie_absent_sets_both_from_the_record() {
        assert_eq!(
            decide(&write_back_request("other=1"), Some(STORED_ID), true, true),
            SharedIdWriteBack::SetSharedId(STORED_ID.to_owned()),
            "should set the stored value"
        );
    }

    #[tokio::test]
    async fn write_back_applies_stored_provider_policy() {
        for (owned, provider_written, opted_out, expected) in [
            (false, false, false, true),
            (true, true, false, true),
            (true, false, false, false),
            (true, true, true, false),
        ] {
            let mut settings = create_test_settings();
            settings.ec.partners = vec![partner(SHAREDID_SOURCE)];
            settings.ec.identity_providers = if owned {
                vec![
                    serde_json::from_value(serde_json::json!({
                        "id": "sharedid", "kind": "sharedid", "sources": [SHAREDID_SOURCE]
                    }))
                    .expect("should configure the SharedID owner"),
                ]
            } else {
                Vec::new()
            };
            let registry = PartnerRegistry::from_ec_with_kinds(&settings.ec, |_| true)
                .expect("should build the provider policy");
            let mut entry = live_entry();
            let record = if provider_written {
                KvPartnerId::from_eids(
                    vec![KvEid::new(
                        EidFields::default(),
                        vec![KvUid::new(
                            UidValue::try_from(STORED_ID).expect("should build valid stored UUID"),
                            AgentType::try_from(SHAREDID_ATYPE).expect("should build agent type"),
                            None,
                            Some(ProviderId::new("sharedid")),
                            Expiry::Never,
                        )],
                    )],
                    UnixSeconds::new(1000),
                )
                .expect("should build live provider record")
            } else {
                KvPartnerId::single(STORED_ID)
            };
            entry.ids.insert(SHAREDID_SOURCE.to_owned(), record);
            if opted_out {
                entry.opt_outs.insert(ProviderId::new("sharedid"), u64::MAX);
            }
            let ec_id = format!("{}.write1", "a".repeat(64));
            let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let graph =
                KvIdentityGraph::counting("sharedid-write-back", std::sync::Arc::clone(&reads));
            graph
                .create(&ec_id, &entry)
                .await
                .expect("should seed the record");
            let mut context = EcContext::new_for_test(
                Some(ec_id.clone()),
                ConsentContext {
                    jurisdiction: Jurisdiction::NonRegulated,
                    ..ConsentContext::default()
                },
            );
            context.set_kv_snapshot(EcKvSnapshot::Present {
                ec_id: ec_id.clone(),
                entry: Box::new(entry.clone()),
                generation: None,
            });
            let mut response = Response::new(EdgeBody::empty());

            apply_sharedid_write_back(
                &settings,
                &mut context,
                &graph,
                &registry,
                &write_back_request("other=1"),
                SharedIdWriteBackTime::Finalize(Some(UnixSeconds::new(1000))),
                &mut response,
            )
            .await;

            assert_eq!(
                reads.load(std::sync::atomic::Ordering::Relaxed),
                0,
                "should reuse the matching snapshot without another KV read"
            );
            let reissued = response
                .headers()
                .get_all("set-cookie")
                .iter()
                .filter_map(|value| value.to_str().ok())
                .any(|value| value.starts_with(&format!("_pubcid={STORED_ID};")));
            assert_eq!(
                reissued, expected,
                "should enforce stored eligibility for owned={owned}, provider_written={provider_written}, opted_out={opted_out}"
            );
            let (after, _) = graph
                .get(&ec_id)
                .await
                .expect("should read the preserved row")
                .expect("should retain the row");
            assert_eq!(
                after, entry,
                "should not delete or rewrite the identity row"
            );
        }
    }

    #[test]
    fn write_back_time_preserves_authoritative_failure_and_lazy_get_reads() {
        let mut settings = create_test_settings();
        settings.ec.partners = vec![partner(SHAREDID_SOURCE)];
        settings.ec.identity_providers = vec![
            serde_json::from_value(serde_json::json!({
                "id":"sharedid", "kind":"sharedid", "sources":[SHAREDID_SOURCE]
            }))
            .expect("should configure enabled owner"),
        ];
        let registry = PartnerRegistry::from_ec_with_kinds(&settings.ec, |_| true)
            .expect("should build enabled owner registry");
        settings.ec.identity_providers[0].enabled = false;
        let disabled = PartnerRegistry::from_ec_with_kinds(&settings.ec, |_| true)
            .expect("should build disabled owner registry");
        let empty = live_entry();
        let mut remembered = empty.clone();
        remembered.opt_outs.insert(ProviderId::new("sharedid"), 100);
        let mut unknown = empty.clone();
        unknown.opt_outs.insert(ProviderId::new("unknown"), 100);
        let mut zero = empty.clone();
        zero.opt_outs.insert(ProviderId::new("sharedid"), 0);
        let mut stored = empty.clone();
        stored
            .ids
            .insert(SHAREDID_SOURCE.to_owned(), KvPartnerId::single(STORED_ID));
        for (label, mode, row, partners, clock, expected, reads) in [
            (
                "supplied time",
                SharedIdWriteBackTime::Finalize(Some(UnixSeconds::new(10))),
                Some(&remembered),
                &registry,
                None,
                WriteBackClock::Ready(UnixSeconds::new(10)),
                0,
            ),
            (
                "failed navigation",
                SharedIdWriteBackTime::Finalize(None),
                Some(&remembered),
                &registry,
                Some(UnixSeconds::new(10)),
                WriteBackClock::Failed,
                0,
            ),
            (
                "missing matching row",
                SharedIdWriteBackTime::EcGet,
                None,
                &registry,
                Some(UnixSeconds::new(10)),
                WriteBackClock::NotNeeded,
                0,
            ),
            (
                "empty row",
                SharedIdWriteBackTime::EcGet,
                Some(&empty),
                &registry,
                Some(UnixSeconds::new(10)),
                WriteBackClock::NotNeeded,
                0,
            ),
            (
                "unknown owner memory",
                SharedIdWriteBackTime::EcGet,
                Some(&unknown),
                &registry,
                Some(UnixSeconds::new(10)),
                WriteBackClock::NotNeeded,
                0,
            ),
            (
                "disabled owner memory",
                SharedIdWriteBackTime::EcGet,
                Some(&remembered),
                &disabled,
                Some(UnixSeconds::new(10)),
                WriteBackClock::NotNeeded,
                0,
            ),
            (
                "zero memory",
                SharedIdWriteBackTime::EcGet,
                Some(&zero),
                &registry,
                Some(UnixSeconds::new(10)),
                WriteBackClock::NotNeeded,
                0,
            ),
            (
                "remembered GET",
                SharedIdWriteBackTime::EcGet,
                Some(&remembered),
                &registry,
                Some(UnixSeconds::new(10)),
                WriteBackClock::Ready(UnixSeconds::new(10)),
                1,
            ),
            (
                "stored candidate GET",
                SharedIdWriteBackTime::EcGet,
                Some(&stored),
                &registry,
                Some(UnixSeconds::new(10)),
                WriteBackClock::Ready(UnixSeconds::new(10)),
                1,
            ),
            (
                "failed relevant GET",
                SharedIdWriteBackTime::EcGet,
                Some(&remembered),
                &registry,
                None,
                WriteBackClock::Failed,
                1,
            ),
        ] {
            let calls = std::cell::Cell::new(0);
            let result = mode.resolve(row, SHAREDID_SOURCE, partners, || {
                calls.set(calls.get() + 1);
                clock
            });
            assert_eq!(result, expected, "should resolve {label}");
            assert_eq!(
                calls.get(),
                reads,
                "should keep clock reads scoped for {label}"
            );
        }
    }

    #[tokio::test]
    async fn remembered_write_back_manages_only_configured_carried_cookies() {
        for (case, cookies, expires) in [
            (
                "active",
                "managed=11111111-1111-4111-8111-111111111111; managed_cst=old; _pubcid=unrelated; unrelated=keep",
                true,
            ),
            ("companion only", "managed_cst=old; _pubcid=unrelated", true),
            (
                "supplied active",
                "managed=11111111-1111-4111-8111-111111111111; managed_cst=old",
                true,
            ),
            (
                "deadline equality",
                "managed=11111111-1111-4111-8111-111111111111; managed_cst=old",
                false,
            ),
            (
                "clock failed remembered",
                "managed=11111111-1111-4111-8111-111111111111; managed_cst=old; _pubcid=unrelated",
                true,
            ),
            (
                "clock failed unknown owner",
                "managed=11111111-1111-4111-8111-111111111111; managed_cst=old",
                false,
            ),
            (
                "clock failed disabled owner",
                "managed=11111111-1111-4111-8111-111111111111; managed_cst=old",
                false,
            ),
            (
                "clock failed mismatched row",
                "managed=11111111-1111-4111-8111-111111111111; managed_cst=old",
                false,
            ),
            (
                "unrelated cookies",
                "_pubcid=unrelated; _sharedid=unrelated; unrelated=keep",
                false,
            ),
            (
                "unknown owner",
                "managed=11111111-1111-4111-8111-111111111111; managed_cst=old",
                false,
            ),
            (
                "disabled owner",
                "managed=11111111-1111-4111-8111-111111111111; managed_cst=old",
                false,
            ),
            (
                "expired memory",
                "managed=11111111-1111-4111-8111-111111111111; managed_cst=old",
                false,
            ),
            (
                "mismatched row",
                "managed=11111111-1111-4111-8111-111111111111; managed_cst=old",
                false,
            ),
            (
                "failed read",
                "managed=11111111-1111-4111-8111-111111111111; managed_cst=old",
                false,
            ),
        ] {
            let mut settings = create_test_settings();
            settings.ec.partners = vec![partner(SHAREDID_SOURCE)];
            settings.ec.identity_providers=vec![serde_json::from_value(serde_json::json!({
                "id":"sharedid","kind":"sharedid","sources":[SHAREDID_SOURCE],"enabled":!case.contains("disabled owner")
            })).expect("should configure owner")];
            let registry = PartnerRegistry::from_ec_with_kinds(&settings.ec, |_| true)
                .expect("should build registry");
            let mut row = live_entry();
            row.opt_outs.insert(
                ProviderId::new(if case.contains("unknown owner") {
                    "unknown"
                } else {
                    "sharedid"
                }),
                match case {
                    "expired memory" => 0,
                    "deadline equality" => 1000,
                    "supplied active" => 1001,
                    "clock failed remembered" => 1,
                    _ => u64::MAX,
                },
            );
            let ec_id = format!("{}.carown", "a".repeat(64));
            let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let graph =
                KvIdentityGraph::counting("carried-cookie-policy", std::sync::Arc::clone(&reads));
            graph
                .create(&ec_id, &row)
                .await
                .expect("should seed memory without a stored UID");
            let snapshot = if case == "failed read" {
                EcKvSnapshot::Failed {
                    ec_id: ec_id.clone(),
                }
            } else {
                EcKvSnapshot::Present {
                    ec_id: if case.contains("mismatched row") {
                        format!("{}.other1", "b".repeat(64))
                    } else {
                        ec_id.clone()
                    },
                    entry: Box::new(row),
                    generation: None,
                }
            };
            let mut context = EcContext::new_for_test(
                Some(ec_id),
                ConsentContext {
                    jurisdiction: Jurisdiction::NonRegulated,
                    ..ConsentContext::default()
                },
            );
            context.set_kv_snapshot(snapshot);
            let mut request = SharedIdRequest::for_write_back(
                &SharedIdStorage::Cookie {
                    name: "managed".to_owned(),
                    expires_days: None,
                },
                &request(cookies),
            );
            request.observe_tcf_for_hash(PrebidTcf::NoData);
            let mut response = Response::new(EdgeBody::empty());

            apply_sharedid_write_back(
                &settings,
                &mut context,
                &graph,
                &registry,
                &request,
                SharedIdWriteBackTime::Finalize(
                    (!case.starts_with("clock failed")).then_some(UnixSeconds::new(1000)),
                ),
                &mut response,
            )
            .await;

            let values: Vec<_> = response
                .headers()
                .get_all("set-cookie")
                .iter()
                .filter_map(|value| value.to_str().ok())
                .collect();
            if case.starts_with("clock failed") {
                assert!(
                    values.iter().all(|value| value.contains("Max-Age=0")),
                    "should never issue positive cookies without navigation time for {case}"
                );
            }
            if case == "deadline equality" {
                assert!(
                    values
                        .iter()
                        .any(|value| value.starts_with("managed_cst=")
                            && !value.contains("Max-Age=0")),
                    "should preserve positive writeback at the supplied exact deadline"
                );
            }
            let expired: Vec<_> = values
                .iter()
                .filter(|value| value.contains("Max-Age=0"))
                .collect();
            assert_eq!(
                !expired.is_empty(),
                expires,
                "should apply only authoritative memory for {case}"
            );
            if expires {
                assert_eq!(
                    values.len(),
                    2,
                    "should expire just the managed pair for {case}"
                );
                assert!(
                    values.iter().all(|value| value.contains("Max-Age=0")),
                    "should never positively refresh the companion for {case}"
                );
            }
            assert!(values.iter().all(|value|value.starts_with("managed=")||value.starts_with("managed_cst=")),"should not mutate unrelated publisher/provider cookies for {case}");
            assert_eq!(
                reads.load(std::sync::atomic::Ordering::Relaxed),
                0,
                "should not read KV again for {case}"
            );
        }
    }

    #[test]
    fn nothing_stored_sets_nothing() {
        assert_eq!(
            decide(&write_back_request("other=1"), None, true, true),
            SharedIdWriteBack::Unchanged,
            "should leave creation to the sharedid provider"
        );
    }

    #[test]
    fn equal_cookie_with_consistent_companion_is_unchanged() {
        let request =
            write_back_request(&format!("_pubcid={STORED_ID}; _pubcid_cst={CONSENT_HASH}"));

        assert_eq!(
            decide(&request, Some(STORED_ID), true, true),
            SharedIdWriteBack::Unchanged,
            "should set nothing"
        );
    }

    #[test]
    fn equal_cookie_with_missing_or_different_companion_sets_only_the_companion() {
        for cookies in [
            format!("_pubcid={STORED_ID}"),
            format!("_pubcid={STORED_ID}; _pubcid_cst=AAAAAA%3D%3D"),
        ] {
            assert_eq!(
                decide(&write_back_request(&cookies), Some(STORED_ID), true, true),
                SharedIdWriteBack::SetConsentHash,
                "should re-set only the companion for `{cookies}`"
            );
        }
    }

    #[test]
    fn denied_ec_consent_or_opt_out_expires_both() {
        let present = format!("_pubcid={STORED_ID}; _pubcid_cst={CONSENT_HASH}");

        assert_eq!(
            decide(&write_back_request(&present), Some(STORED_ID), false, false),
            SharedIdWriteBack::ExpireBoth,
            "Purpose 1 denied"
        );
        assert_eq!(
            decide(
                &write_back_request(&format!("{present}; _pubcid_optout=1")),
                Some(STORED_ID),
                true,
                true
            ),
            SharedIdWriteBack::ExpireBoth,
            "opted out"
        );
    }

    #[test]
    fn denied_ec_consent_without_cookies_sets_nothing() {
        assert_eq!(
            decide(&write_back_request("other=1"), None, false, false),
            SharedIdWriteBack::Unchanged,
            "nothing to expire"
        );
    }

    #[test]
    fn denied_eid_consent_leaves_the_browser_cookie_alone() {
        for cookies in ["other=1".to_owned(), format!("_pubcid={OTHER_ID}")] {
            assert_eq!(
                decide(&write_back_request(&cookies), Some(STORED_ID), true, false),
                SharedIdWriteBack::Unchanged,
                "Purpose 4 denied should set nothing for `{cookies}`"
            );
        }
    }

    #[test]
    fn stored_value_wins_over_a_different_cookie() {
        let request =
            write_back_request(&format!("_pubcid={OTHER_ID}; _pubcid_cst={CONSENT_HASH}"));

        assert_eq!(
            decide(&request, Some(STORED_ID), true, true),
            SharedIdWriteBack::SetSharedId(STORED_ID.to_owned()),
            "should restore the stored value"
        );
    }

    #[test]
    fn storage_reads_the_configured_cookie() {
        for storage_type in [
            PrebidUserIdStorageType::Cookie,
            PrebidUserIdStorageType::CookieAndHtml5,
        ] {
            let storage = SharedIdStorage::from_managed_user_ids(&[managed(
                "SHAREDID",
                Some((storage_type, "_pubcid")),
            )]);

            assert_eq!(
                storage.cookie_name(),
                Some("_pubcid"),
                "should read the cookie Prebid writes for {storage_type:?}"
            );
        }
    }

    fn settings_with_sharedid_storage(storage: &serde_json::Value) -> crate::settings::Settings {
        let mut settings = crate::test_support::tests::create_test_settings();
        settings
            .integrations
            .insert_config(
                "prebid",
                &serde_json::json!({
                    "enabled": true,
                    "external_bundle_url": "https://assets.example/prebid/trusted-prebid.js",
                    "bundle": { "modules": { "bidder": ["exampleBidderBidAdapter"] } },
                    "managed_user_ids": [{ "name": "sharedId", "storage": storage }],
                }),
            )
            .expect("should configure Prebid");
        settings
    }

    fn written_max_ages(storage: &serde_json::Value) -> Vec<String> {
        let settings = settings_with_sharedid_storage(storage);
        let sharedid =
            SharedIdRequest::for_write_back(&settings.sharedid_storage(), &request("other=1"));
        let mut response = Response::new(EdgeBody::empty());

        set_sharedid_cookie(&settings, &sharedid, STORED_ID, &mut response);
        set_consent_hash_cookie(&settings, &sharedid, CONSENT_HASH, &mut response);

        response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .filter_map(|cookie| cookie.split("Max-Age=").nth(1))
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn write_back_keeps_the_configured_prebid_cookie_lifetime() {
        assert_eq!(
            written_max_ages(
                &serde_json::json!({ "type": "cookie", "name": "_pubcid", "expires": 30 })
            ),
            vec!["2592000", "2592000"],
            "should write both cookies for the 30 days Prebid storage.expires configures"
        );
        assert_eq!(
            written_max_ages(&serde_json::json!({ "type": "cookie", "name": "_pubcid" })),
            vec!["31536000", "31536000"],
            "should keep one year when Prebid sets no storage.expires"
        );
    }

    #[test]
    fn settings_resolve_the_prebid_sharedid_cookie() {
        let settings = settings_with_sharedid_storage(
            &serde_json::json!({ "type": "cookie", "name": "_pubcid" }),
        );

        assert_eq!(
            settings.sharedid_storage().cookie_name(),
            Some("_pubcid"),
            "should read the cookie named by Prebid's storage.name"
        );
    }

    #[test]
    fn settings_without_prebid_keep_the_legacy_cookie() {
        let settings = crate::test_support::tests::create_test_settings();

        assert_eq!(
            settings.sharedid_storage().cookie_name(),
            Some(LEGACY_SHAREDID_COOKIE),
            "should keep reading the legacy cookie without Prebid storage"
        );
    }

    #[test]
    fn prepare_runtime_rejects_the_sharedid_cookie_as_a_template_cache_key() {
        let mut settings = settings_with_sharedid_storage(
            &serde_json::json!({ "type": "cookie", "name": "_pubcid" }),
        );
        let co: crate::creative_opportunities::CreativeOpportunitiesConfig =
            serde_json::from_value(serde_json::json!({
                "gam_network_id": "99999",
                "template_cache_key_cookies": ["_pubcid"],
            }))
            .expect("should build creative opportunities config");
        settings.creative_opportunities = Some(co);

        let error = settings
            .prepare_runtime()
            .expect_err("should reject keying the template cache on the SharedID cookie");

        assert!(
            format!("{error:?}").contains("_pubcid"),
            "should name the SharedID cookie: {error:?}"
        );
    }

    #[test]
    fn storage_reads_the_legacy_module_name() {
        let storage = SharedIdStorage::from_managed_user_ids(&[managed(
            "pubCommonId",
            Some((PrebidUserIdStorageType::Cookie, "_sharedid")),
        )]);

        assert_eq!(
            storage.cookie_name(),
            Some("_sharedid"),
            "should accept Prebid's older module name"
        );
    }

    #[test]
    fn local_storage_only_reads_no_cookie() {
        let storage = SharedIdStorage::from_managed_user_ids(&[managed(
            "sharedId",
            Some((PrebidUserIdStorageType::Html5, "_pubcid")),
        )]);

        assert_eq!(
            storage.cookie_name(),
            None,
            "should read no cookie when Prebid keeps SharedID in local storage"
        );
    }

    #[test]
    fn unconfigured_storage_reads_the_legacy_cookie() {
        for entries in [
            vec![],
            vec![managed("sharedId", None)],
            vec![managed(
                "id5Id",
                Some((PrebidUserIdStorageType::Cookie, "id5")),
            )],
        ] {
            let storage = SharedIdStorage::from_managed_user_ids(&entries);

            assert_eq!(
                storage,
                SharedIdStorage::Unconfigured,
                "should be unconfigured without SharedID storage"
            );
            assert_eq!(
                storage.cookie_name(),
                Some(LEGACY_SHAREDID_COOKIE),
                "should keep reading the legacy cookie"
            );
        }
    }

    #[test]
    fn request_reads_only_the_named_cookie() {
        let req = request("sharedId=legacy; _pubcid=11111111-2222-4333-8444-555555555555");

        let read = SharedIdRequest::from_request(Some("_pubcid"), &req);

        assert_eq!(
            read.readable_value(),
            Some("11111111-2222-4333-8444-555555555555"),
            "should read the configured cookie and ignore `sharedId`"
        );
    }

    #[test]
    fn request_decodes_the_cookie_value() {
        let req = request("_pubcid=a%2Db");

        let read = SharedIdRequest::from_request(Some("_pubcid"), &req);

        assert_eq!(
            read.readable_value(),
            Some("a-b"),
            "should URL-decode the value"
        );
    }

    #[test]
    fn split_cookie_fields_preserve_sharedid_optout_and_write_back_presence() {
        let mut req = request("unrelated=present");
        req.headers_mut().append(
            header::COOKIE,
            HeaderValue::from_static("_pubcid=held; _pubcid_cst=hash"),
        );
        req.headers_mut()
            .append(header::COOKIE, HeaderValue::from_static("_pubcid_optout=1"));
        let read = SharedIdRequest::from_request(Some("_pubcid"), &req);
        assert!(
            read.opted_out(),
            "should honor optout in a later Cookie field"
        );
        assert!(
            read.has_value(),
            "should recognize held cookie in another field for expiry"
        );
        assert_eq!(
            read.readable_value(),
            None,
            "should withhold opted-out SharedID"
        );
        let write_back = SharedIdRequest::for_write_back(
            &SharedIdStorage::Cookie {
                name: "_pubcid".to_owned(),
                expires_days: None,
            },
            &req,
        );
        assert_eq!(
            write_back
                .write_back
                .as_ref()
                .and_then(|cookies| cookies.consent_hash.as_deref()),
            Some("hash"),
            "should retain companion from a later cookie field"
        );
        assert_eq!(
            decide(&write_back, Some(STORED_ID), true, true),
            SharedIdWriteBack::ExpireBoth,
            "should expire both held cookies after the split-field optout"
        );
    }

    #[test]
    fn prebid_user_id_optout_suppresses_sharedid_for_any_cookie_value() {
        for value in ["1", "yes", "0", ""] {
            let mut req = request("_pubcid=example-id");
            req.headers_mut().append(
                header::COOKIE,
                HeaderValue::from_str(&format!("_pbjs_id_optout={value}"))
                    .expect("should build opt-out cookie"),
            );
            let read = SharedIdRequest::from_request(Some("_pubcid"), &req);
            assert!(read.opted_out(), "should honor any opt-out value: {value}");
            assert_eq!(read.readable_value(), None, "should withhold SharedID");
        }
    }

    #[test]
    fn opted_out_request_reads_no_value() {
        let req = request("_pubcid=example-id; _pubcid_optout=1");

        let read = SharedIdRequest::from_request(Some("_pubcid"), &req);

        assert!(read.opted_out(), "should report the opt-out");
        assert_eq!(
            read.readable_value(),
            None,
            "should read no value after an opt-out"
        );
    }

    #[test]
    fn request_without_a_cookie_name_reads_only_the_opt_out() {
        let req = request("sharedId=example-id; _pubcid_optout=1");

        let read = SharedIdRequest::from_request(None, &req);

        assert_eq!(read.readable_value(), None, "should read no value");
        assert!(read.opted_out(), "should still report the opt-out");
    }

    #[test]
    fn canonicalize_moves_legacy_source_to_pubcid_with_atype_one() {
        for source in ["sharedid.org", "PUBCID.ORG"] {
            let mut eid = Eid::new(
                source,
                vec![Uid {
                    id: "example-id".to_owned(),
                    atype: Some(3),
                    ext: None,
                }],
            );

            canonicalize_sharedid_eid(&mut eid);

            assert_eq!(
                eid.source, SHAREDID_SOURCE,
                "should send `{source}` as pubcid.org"
            );
            assert_eq!(
                eid.uids[0].atype,
                Some(SHAREDID_ATYPE),
                "should send atype 1"
            );
        }
    }

    #[test]
    fn canonicalize_leaves_other_sources_alone() {
        let mut eid = Eid::new(
            "id5-sync.com",
            vec![Uid {
                id: "example-id".to_owned(),
                atype: Some(3),
                ext: None,
            }],
        );

        canonicalize_sharedid_eid(&mut eid);

        assert_eq!(eid.source, "id5-sync.com", "should keep the source");
        assert_eq!(eid.uids[0].atype, Some(3), "should keep the atype");
    }

    #[test]
    fn strip_drops_sharedid_sources_only_after_an_opt_out() {
        let eids = vec![
            Eid::new("pubcid.org", Vec::new()),
            Eid::new("sharedid.org", Vec::new()),
            Eid::new("id5-sync.com", Vec::new()),
        ];

        let kept =
            strip_opted_out_sharedid_eids(Some(eids.clone()), false).expect("should keep the EIDs");
        let stripped =
            strip_opted_out_sharedid_eids(Some(eids), true).expect("should keep the other EIDs");

        assert_eq!(kept.len(), 3, "should keep every EID without an opt-out");
        assert_eq!(
            stripped
                .iter()
                .map(|eid| eid.source.as_str())
                .collect::<Vec<_>>(),
            vec!["id5-sync.com"],
            "should drop both SharedID sources after an opt-out"
        );
    }

    #[test]
    fn drop_removes_sharedid_updates_after_an_opt_out() {
        let updates = vec![
            PartnerIdUpdate::new("pubcid.org", "example-id"),
            PartnerIdUpdate::new("id5-sync.com", "other-id"),
        ];

        let kept = drop_opted_out_sharedid_updates(
            updates.clone(),
            &SharedIdRequest::with_value_for_test("example-id"),
        );
        let dropped = drop_opted_out_sharedid_updates(
            updates,
            &SharedIdRequest::opted_out_for_test("example-id"),
        );

        assert_eq!(kept.len(), 2, "should keep every update without an opt-out");
        assert_eq!(
            dropped,
            vec![PartnerIdUpdate::new("id5-sync.com", "other-id")],
            "should drop the SharedID update after an opt-out"
        );
    }

    #[test]
    fn refile_moves_a_legacy_sharedid_to_pubcid() {
        let mut entry = live_entry();
        entry.ids.insert(
            LEGACY_SHAREDID_SOURCE.to_owned(),
            KvPartnerId::single("legacy-id"),
        );

        refile_legacy_sharedid(&mut entry, &registry(&[SHAREDID_SOURCE]));

        assert!(
            !entry.ids.contains_key(LEGACY_SHAREDID_SOURCE),
            "should remove the legacy source"
        );
        assert_eq!(
            entry.ids.get(SHAREDID_SOURCE).map(|id| id.uid.as_str()),
            Some("legacy-id"),
            "should file the ID under pubcid.org"
        );
    }

    #[test]
    fn refile_keeps_the_stored_pubcid_value() {
        let mut entry = live_entry();
        entry.ids.insert(
            LEGACY_SHAREDID_SOURCE.to_owned(),
            KvPartnerId::single("legacy-id"),
        );
        entry
            .ids
            .insert(SHAREDID_SOURCE.to_owned(), KvPartnerId::single("stored-id"));

        refile_legacy_sharedid(&mut entry, &registry(&[SHAREDID_SOURCE]));

        assert_eq!(entry.ids.len(), 1, "should keep one SharedID");
        assert_eq!(
            entry.ids.get(SHAREDID_SOURCE).map(|id| id.uid.as_str()),
            Some("stored-id"),
            "should keep the value already under pubcid.org"
        );
    }

    #[test]
    fn refile_waits_for_a_pubcid_partner() {
        let mut entry = live_entry();
        entry.ids.insert(
            LEGACY_SHAREDID_SOURCE.to_owned(),
            KvPartnerId::single("legacy-id"),
        );

        refile_legacy_sharedid(&mut entry, &registry(&[LEGACY_SHAREDID_SOURCE]));

        assert!(
            entry.ids.contains_key(LEGACY_SHAREDID_SOURCE),
            "should keep the legacy source while no pubcid.org partner is registered"
        );
    }

    #[test]
    fn partner_source_prefers_pubcid() {
        assert_eq!(
            sharedid_partner_source(&registry(&[LEGACY_SHAREDID_SOURCE, SHAREDID_SOURCE])),
            Some(SHAREDID_SOURCE),
            "should file under pubcid.org when both are registered"
        );
        assert_eq!(
            sharedid_partner_source(&registry(&[LEGACY_SHAREDID_SOURCE])),
            Some(LEGACY_SHAREDID_SOURCE),
            "should keep filing under sharedid.org when only it is registered"
        );
        assert_eq!(
            sharedid_partner_source(&registry(&["id5-sync.com"])),
            None,
            "should file nowhere without a SharedID partner"
        );
    }
}
