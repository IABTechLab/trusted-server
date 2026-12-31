//! Server-side identity lookup coordination (spec §8).
//!
//! [`ProviderCoordinator`] owns eligibility, consent, destination checks, a
//! cutoff-bounded fan-out through a [`LookupTransport`], validation and
//! planning of the navigation's single row change. Providers stay pure.

pub mod results;
pub mod transport;
mod validate;

use std::collections::{BTreeMap, HashSet};
use std::num::{NonZeroU16, NonZeroU32, NonZeroUsize};
use std::sync::Arc;
use std::time::Duration;

use error_stack::Report;

use self::results::{
    LookupResults, LookupStatus, OptOutMemory, ProviderLookup, RetryAction, SkipReason,
};
use self::transport::{LookupTransport, ProviderIndex, Tagged, TransportError, TransportResponse};
use self::validate::{ValidatedEntries, ValidationPolicy, validate};
use crate::consent::ConsentContext;
use crate::consent::jurisdiction::Jurisdiction;
use crate::consent::{allows_eid_persistence, tcf_vendor_consent_denied};
use crate::ec::EcKvSnapshot;
use crate::ec::consent::ec_consent_granted;
use crate::ec::eid_types::{
    AgentType, EidFields, Expiry, ProviderId, SourceDomain, UidValue, UnixSeconds,
};
use crate::ec::generation::ec_hash;
use crate::ec::kv_types::{
    KvEid, KvEntry, KvPartnerId, KvUid, MAX_ENTRY_BYTES, MAX_UID_LENGTH, opt_out_uid_hash,
};
use crate::ec::provider::{
    ClientSignals, CookieRead, HashedEmail, IdentityProvider, LookupInput, LookupOutcome,
    OwnedEntries, ProviderConfigError, ProviderEid, ProviderError, ProviderRequest,
    ProviderResponse, RequestCookies, SourceInput, destination_allowed, parse_sources,
    validate_enabled_configs,
};
use crate::ec::rate_limiter::RateLimiter;
use crate::ec::registry::{PULL_SYNC_KIND, PartnerRegistry};
use crate::ec::sharedid::PREBID_USER_ID_OPTOUT_COOKIE;
use crate::ec::write_plan::{member_len, prune_for_write, serialized_len, set_aside_retry_after};

use crate::publisher::host_override_differs;
use crate::settings::{
    HashedEmailHash, HashedEmailHeader, HashedEmailMethod, HashedEmailSource,
    IdentityProviderConfig, Publisher,
};

/// Coordinates server-side identity lookups for one navigation.
///
/// Implementations own eligibility, consent, destination checks, the shared
/// time budget and validation. Providers never see KV, HTTP or the clock,
/// and see cookies only as [`RequestCookies`]. Implementations never write
/// KV: they return validated [`LookupResults`]; the caller plans the row
/// change with [`crate::ec::write_plan::plan_write`] and spends the
/// [`crate::ec::page_load::PageLoadWrite`] permit.
#[allow(async_fn_in_trait)]
pub trait IdentityCoordinator {
    /// Starts lookups for every eligible provider without waiting for them.
    ///
    /// When a provider would use a hashed email, it first awaits the one
    /// publisher status call (spec §8.7), at most its `timeout_ms`. The call
    /// and the lookups share the coordinator's budget: lookups get what the
    /// call left. Callers run this beside the origin fetch, not before it.
    ///
    /// Returns empty pending lookups when no provider is enabled; skipped
    /// providers are recorded and reported by [`Self::collect`].
    async fn dispatch<T: LookupTransport>(
        &self,
        transport: &T,
        lookup: &LookupContext<'_>,
    ) -> PendingLookups<T::Pending>;

    /// Waits for dispatched lookups until all finish or the cutoff passes,
    /// then parses and validates each response.
    ///
    /// Never fails: per-provider failures are recorded in [`LookupResults`].
    async fn collect<T: LookupTransport>(
        &self,
        transport: &T,
        pending: PendingLookups<T::Pending>,
    ) -> LookupResults;
}

/// Request-scoped inputs to [`IdentityCoordinator::dispatch`].
pub struct LookupContext<'a> {
    /// Active EC ID.
    pub ec_id: &'a str,
    /// Row snapshot read before dispatch.
    pub snapshot: &'a EcKvSnapshot,
    /// The row this navigation creates for an EC it minted, which `snapshot`
    /// does not hold yet. Only providers that do not send the EC ID are
    /// dispatched against it.
    pub minted_entry: Option<&'a KvEntry>,
    /// Request consent.
    pub consent: &'a ConsentContext,
    /// Client signals lent to providers.
    pub client: ClientSignals<'a>,
    /// Publisher domain.
    pub publisher_domain: &'a str,
    /// Request cookies, read by providers that use first-party cookies.
    pub cookies: RequestCookies<'a>,
    /// Existing EC rate limiter, used only for `rate_limit_per_hour`.
    pub rate_limiter: &'a dyn RateLimiter,
    /// Request time.
    pub now: UnixSeconds,
}

/// Lookups in flight for one navigation.
///
/// Only the coordinator module can create a non-empty value. `Default`
/// (empty) and `Debug` (counts only) are implemented by hand so they do not
/// require bounds on `Pending`.
pub struct PendingLookups<Pending> {
    /// Requests the transport started together, if any.
    in_flight: Option<Pending>,
    /// How many requests were started.
    started: usize,
    /// EC ID the lookups were dispatched for.
    ec_id: String,
    /// Request time, for validating `exp` and resolving relative expiry.
    now: UnixSeconds,
    /// Providers that finished at dispatch (skipped or failed to send).
    early: Vec<Tagged<LookupStatus>>,
    /// Providers whose IDs were generated at dispatch, validated.
    generated: Vec<Tagged<ProviderLookup>>,
    /// Sources each provider may not collect or keep where GDPR applies.
    excluded: Vec<Tagged<Vec<SourceDomain>>>,
    /// Provider state to hand back with each in-flight request's response.
    contexts: Vec<Tagged<String>>,
    /// Providers whose IDs were read from first-party cookies, validated.
    from_cookies: Vec<Tagged<ProviderLookup>>,
    /// The row's revocations at dispatch, so a result a newer opt-out
    /// superseded is discarded at the write.
    revocations: BTreeMap<ProviderId, u64>,
    /// The end times of the row's remembered opt-outs at dispatch, so a
    /// result a newer remembered opt-out superseded is discarded at the write.
    opt_outs: BTreeMap<ProviderId, u64>,
    /// The row's revival marker at dispatch, so a result dispatched before a
    /// withdrawal the row was since revived from is discarded.
    revival: Option<u64>,
    /// Hashes of the UIDs known for each provider sent a request.
    known_uids: Vec<Tagged<Vec<String>>>,
}

impl<Pending> Default for PendingLookups<Pending> {
    fn default() -> Self {
        Self {
            in_flight: None,
            started: 0,
            ec_id: String::new(),
            now: UnixSeconds::new(0),
            early: Vec::new(),
            generated: Vec::new(),
            excluded: Vec::new(),
            contexts: Vec::new(),
            from_cookies: Vec::new(),
            revocations: BTreeMap::new(),
            opt_outs: BTreeMap::new(),
            revival: None,
            known_uids: Vec::new(),
        }
    }
}

impl<Pending> std::fmt::Debug for PendingLookups<Pending> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingLookups")
            .field("requests", &self.started)
            .field("early", &self.early.len())
            .field("generated", &self.generated.len())
            .field("from_cookies", &self.from_cookies.len())
            .finish_non_exhaustive()
    }
}

impl<Pending> PendingLookups<Pending> {
    /// Whether nothing was dispatched, generated or skipped.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.started == 0
            && self.early.is_empty()
            && self.generated.is_empty()
            && self.from_cookies.is_empty()
    }
}

/// A configured provider handed to [`ProviderCoordinator::new`].
pub struct RegisteredProvider<P> {
    /// The provider's configuration entry.
    pub config: IdentityProviderConfig,
    /// The built provider.
    pub provider: P,
}

impl<P> RegisteredProvider<P> {
    /// Pairs a configuration entry with its built provider.
    #[must_use]
    pub fn new(config: IdentityProviderConfig, provider: P) -> Self {
        Self { config, provider }
    }
}

/// A provider with the operator policy the coordinator applies to it.
struct Registered<P> {
    id: ProviderId,
    policy: ProviderPolicy,
    provider: P,
}

/// Operator policy for one provider, validated when the coordinator is built.
struct ProviderPolicy {
    sources: Box<[SourceDomain]>,
    allowed_domains: Box<[Box<str>]>,
    tcf_vendor_id: Option<NonZeroU16>,
    rate_limit_per_hour: Option<NonZeroU32>,
    /// Whether this is a pull-sync partner, counted against
    /// [`ProviderCoordinator::with_pull_sync_concurrency`].
    pull_sync: bool,
    /// For a pull-sync partner, the bytes reserved for its UID: a record
    /// holding the longest UID pull sync accepts, needing no JSON escaping.
    /// A row without that room is never sent to the partner: the write
    /// planner would drop the UID for size, and the empty source would be
    /// pulled again on every navigation.
    pull_uid_reserve: Option<usize>,
}

/// The production coordinator, built once at startup.
///
/// Generic over the provider type: production uses the boxed default, tests
/// and single-provider builds use a concrete type.
pub struct ProviderCoordinator<P = Box<dyn IdentityProvider>> {
    providers: Box<[Registered<P>]>,
    /// Partner config: `openrtb_atype` for validation.
    partners: Arc<PartnerRegistry>,
    budget: Duration,
    /// Most pull-sync lookups dispatched per navigation; `None` is unlimited.
    pull_sync_concurrency: Option<NonZeroUsize>,
    /// The publisher's hashed-email status endpoint (spec §8.7).
    hashed_email: Option<StatusEndpoint>,
    /// Where a path `[ec.hashed_email]` endpoint is called.
    publisher_origin: Option<PublisherOrigin>,
}

/// The publisher origin and the `Host` page requests send there.
struct PublisherOrigin {
    url: String,
    host_authority: Option<String>,
}

/// The validated `[ec.hashed_email]` endpoint.
struct StatusEndpoint {
    url: url::Url,
    /// `Host` to send instead of the authority of `url`.
    host_authority: Option<String>,
    timeout: Duration,
    method: http::Method,
    body: bytes::Bytes,
    headers: Box<[(http::HeaderName, StatusHeader)]>,
    /// Query parameters appended to `url`; a cookie value may be a session
    /// token, so the resulting URL is never logged.
    query: Box<[(Box<str>, StatusQuery)]>,
    /// Hash applied to a plain email read from the reply.
    hash: Option<HashedEmailHash>,
}

/// A validated query parameter of the status call.
enum StatusQuery {
    Value(Box<str>),
    Cookie(Box<str>),
}

/// A validated extra header of the status call.
enum StatusHeader {
    Value(http::HeaderValue),
    Cookie(Box<str>),
}

/// A provider that passed eligibility, consent, cookie and opt-out checks
/// and still has due sources, before its request is built.
struct Prepared {
    provider: ProviderIndex,
    due: Vec<SourceDomain>,
    /// Due sources that need a hashed email: dropped when none arrives.
    held: Vec<SourceDomain>,
    cookie_uids: Vec<String>,
}

impl<P: IdentityProvider> ProviderCoordinator<P> {
    /// Validates and registers the enabled providers.
    ///
    /// Disabled providers are dropped: they make no requests.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderConfigError::Invalid`] when an enabled provider's
    /// endpoint is not `https` with an allowlisted host, a source has no
    /// partner entry, a source is outside the provider's capabilities, a
    /// source is claimed by two enabled providers, or more than `u16::MAX`
    /// providers are enabled.
    pub fn new(
        registered: Vec<RegisteredProvider<P>>,
        partners: Arc<PartnerRegistry>,
        budget: Duration,
    ) -> Result<Self, Report<ProviderConfigError>> {
        let enabled: Vec<RegisteredProvider<P>> = registered
            .into_iter()
            .filter(|registered| registered.config.enabled)
            .collect();
        if u16::try_from(enabled.len()).is_err() {
            return Err(Report::new(ProviderConfigError::Invalid)
                .attach("too many identity providers are enabled"));
        }
        validate_enabled_configs(
            enabled.iter().map(|registered| &registered.config),
            &partners,
        )?;

        let providers = enabled
            .into_iter()
            .map(Self::register)
            .collect::<Result<Box<[_]>, Report<ProviderConfigError>>>()?;

        Ok(Self {
            providers,
            partners,
            budget,
            pull_sync_concurrency: None,
            hashed_email: None,
            publisher_origin: None,
        })
    }

    /// The order providers are dispatched in: configured providers first,
    /// then pull-sync partners rotated by the hour, so that under
    /// `pull_sync_concurrency` every partner gets a turn, as pull sync did
    /// before it became a provider.
    fn dispatch_order(&self, now: UnixSeconds) -> Vec<usize> {
        let (mut order, mut pull_sync): (Vec<usize>, Vec<usize>) =
            (0..self.providers.len()).partition(|&index| !self.providers[index].policy.pull_sync);
        if !pull_sync.is_empty() {
            let hour = usize::try_from(now.get() / 3600).unwrap_or(0);
            let offset = hour % pull_sync.len();
            pull_sync.rotate_left(offset);
        }
        order.append(&mut pull_sync);
        order
    }

    /// Caps the pull-sync lookups dispatched per navigation
    /// (`ec.pull_sync_concurrency`). Due pull-sync partners past the cap are
    /// skipped (`skipped_concurrency_cap`) and retried on a later navigation.
    #[must_use]
    pub fn with_pull_sync_concurrency(mut self, max: Option<NonZeroUsize>) -> Self {
        self.pull_sync_concurrency = max;
        self
    }

    /// Sets the origin a path `[ec.hashed_email]` endpoint is called on.
    ///
    /// Call it before [`Self::with_hashed_email_source`], which resolves the
    /// endpoint.
    #[must_use]
    pub fn with_publisher_origin(mut self, publisher: &Publisher) -> Self {
        // An override equal to the origin's own authority changes nothing, so
        // it is dropped, as it is for page requests.
        let host_authority = publisher
            .origin_host_header_override
            .clone()
            .filter(|authority| {
                url::Url::parse(&publisher.origin_url)
                    .is_ok_and(|origin| host_override_differs(authority, &origin))
            });
        self.publisher_origin = Some(PublisherOrigin {
            url: publisher.origin_url.clone(),
            host_authority,
        });
        self
    }

    /// Sets the publisher endpoint that returns a signed-in visitor's hashed
    /// email (`[ec.hashed_email]`, spec §8.7).
    ///
    /// # Errors
    ///
    /// Returns [`ProviderConfigError::Invalid`] when `source`'s endpoint is
    /// neither `https` with a host nor a path on the `https` origin set by
    /// [`Self::with_publisher_origin`], when a registered provider reads a hashed
    /// email and `source` is `None`, or when such a provider is registered
    /// and `source`'s `timeout_ms` is not below this coordinator's budget,
    /// which the status call shares with the lookups.
    pub fn with_hashed_email_source(
        mut self,
        source: Option<&HashedEmailSource>,
    ) -> Result<Self, Report<ProviderConfigError>> {
        let Some(source) = source else {
            if let Some(registered) = self
                .providers
                .iter()
                .find(|registered| registered.provider.hashed_email_path().is_some())
            {
                return Err(Report::new(ProviderConfigError::Invalid).attach(format!(
                    "provider `{}` enables hashed_email but [ec.hashed_email] is not configured",
                    registered.id
                )));
            }
            self.hashed_email = None;
            return Ok(self);
        };
        let (url, host_authority) = if source.is_origin_path() {
            self.publisher_origin.as_ref().and_then(|origin| {
                source
                    .origin_endpoint_url(&origin.url)
                    .map(|url| (url, origin.host_authority.clone()))
            })
        } else {
            source.endpoint_url().map(|url| (url, None))
        }
        .ok_or_else(|| {
            Report::new(ProviderConfigError::Invalid).attach(
                "ec.hashed_email.endpoint must be an https URL with a host, \
                 or a path on an https publisher.origin_url",
            )
        })?;
        if let Some(message) = source.request_error() {
            return Err(Report::new(ProviderConfigError::Invalid)
                .attach(format!("ec.hashed_email: {message}")));
        }
        let timeout = Duration::from_millis(source.timeout_ms);
        if timeout >= self.budget
            && let Some(registered) = self
                .providers
                .iter()
                .find(|registered| registered.provider.hashed_email_path().is_some())
        {
            return Err(Report::new(ProviderConfigError::Invalid).attach(format!(
                "ec.hashed_email.timeout_ms ({} ms) must be below the identity budget ({} ms) \
                 that provider `{}` shares with the status call",
                source.timeout_ms,
                self.budget.as_millis(),
                registered.id
            )));
        }
        let invalid_header = |name: &str| {
            Report::new(ProviderConfigError::Invalid)
                .attach(format!("ec.hashed_email: header `{name}` is invalid"))
        };
        let headers = source
            .headers
            .iter()
            .map(|(name, value)| {
                let header_name =
                    http::HeaderName::from_bytes(name.to_ascii_lowercase().as_bytes())
                        .map_err(|_| invalid_header(name))?;
                let value = match value {
                    HashedEmailHeader::Value(value) => {
                        let mut value = http::HeaderValue::from_bytes(value.as_bytes())
                            .map_err(|_| invalid_header(name))?;
                        value.set_sensitive(true);
                        StatusHeader::Value(value)
                    }
                    HashedEmailHeader::Cookie { cookie } => {
                        StatusHeader::Cookie(Box::from(cookie.trim()))
                    }
                };
                Ok((header_name, value))
            })
            .collect::<Result<Box<[_]>, Report<ProviderConfigError>>>()?;
        let body = source
            .body
            .as_ref()
            .map_or_else(bytes::Bytes::new, |body| bytes::Bytes::from(body.clone()));
        let method = match source.method {
            HashedEmailMethod::Get => http::Method::GET,
            HashedEmailMethod::Post => http::Method::POST,
        };
        let query = source
            .query
            .iter()
            .map(|(name, value)| {
                let value = match value {
                    HashedEmailHeader::Value(value) => {
                        StatusQuery::Value(Box::from(value.as_str()))
                    }
                    HashedEmailHeader::Cookie { cookie } => {
                        StatusQuery::Cookie(Box::from(cookie.trim()))
                    }
                };
                (Box::from(name.as_str()), value)
            })
            .collect();
        self.hashed_email = Some(StatusEndpoint {
            url,
            host_authority,
            timeout,
            method,
            body,
            headers,
            query,
            hash: source.hash,
        });
        Ok(self)
    }

    fn register(
        registered: RegisteredProvider<P>,
    ) -> Result<Registered<P>, Report<ProviderConfigError>> {
        let RegisteredProvider { config, provider } = registered;
        let sources = parse_sources(&config)?;
        let capable: HashSet<&SourceDomain> = provider
            .capabilities()
            .sources
            .iter()
            .map(|capability| &capability.source)
            .collect();
        if let Some(source) = sources.iter().find(|source| !capable.contains(source)) {
            return Err(Report::new(ProviderConfigError::Invalid).attach(format!(
                "source `{source}` of provider `{}` is outside its kind's capabilities",
                config.id
            )));
        }
        let id = ProviderId::new(&config.id);
        let pull_sync = config.kind() == PULL_SYNC_KIND;
        let pull_uid_reserve = pull_sync.then(|| {
            sources
                .iter()
                .map(|source| pull_uid_reserve(&id, source))
                .max()
                .unwrap_or(0)
        });
        Ok(Registered {
            id,
            policy: ProviderPolicy {
                sources,
                allowed_domains: config
                    .allowed_domains
                    .iter()
                    .map(|domain| Box::from(domain.as_str()))
                    .collect(),
                tcf_vendor_id: config.tcf_vendor_id,
                rate_limit_per_hour: config.rate_limit_per_hour,
                pull_sync,
                pull_uid_reserve,
            },
            provider,
        })
    }

    /// Whether no provider is enabled.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }

    /// Sources of every provider whose first-party cookies record an
    /// opt-out.
    ///
    /// Read on every request before any identity egress, so an opt-out
    /// applies to the request it arrives on, not only to the navigation write
    /// that later clears the row. Only cookies are read: no lookup is made.
    #[must_use]
    pub fn cookie_opted_out_sources(&self, cookies: RequestCookies<'_>) -> Vec<SourceDomain> {
        self.providers
            .iter()
            .filter(|registered| {
                matches!(
                    Self::read_provider_cookies(registered, cookies),
                    CookieRead::OptedOut
                )
            })
            .flat_map(|registered| registered.policy.sources.iter().cloned())
            .collect()
    }

    /// Reads `registered`'s first-party cookies.
    ///
    /// Prebid's user-ID opt-out cookie, with any value, opts the reader out of
    /// every user-ID module, so it reports an opt-out for every provider
    /// before the provider reads its own cookies.
    fn read_provider_cookies<'cookie>(
        registered: &Registered<P>,
        cookies: RequestCookies<'cookie>,
    ) -> CookieRead<'cookie> {
        if cookies.contains(PREBID_USER_ID_OPTOUT_COOKIE) {
            return CookieRead::OptedOut;
        }
        registered.provider.read_request_cookies(cookies)
    }

    /// Whether `source` holds a UID of this provider whose refresh is due.
    fn refresh_due(
        registered: &Registered<P>,
        entry: Option<&KvEntry>,
        source: &SourceDomain,
        now: UnixSeconds,
    ) -> bool {
        entry
            .and_then(|entry| entry.ids.get(source.as_str()))
            .is_some_and(|record| {
                record.is_provider_written() && record.refresh_due_for(&registered.id, now)
            })
    }

    /// Whether any provider may need after-response processing, ignoring
    /// consent and rate limits, so a caller can skip a row read that cannot
    /// lead to a lookup or a change. `None` (no row known) counts every
    /// source as due.
    ///
    /// A configured provider always counts: dispatch reads its first-party
    /// cookies and applies regional exclusions even when no source is due,
    /// so an opt-out, a changed ID or an opt-back-in is noticed while its
    /// sources hold live UIDs. Only pull sync, which fills missing sources
    /// and reads no cookies, can skip the row read when every source is held
    /// or its retry deadline is live.
    #[must_use]
    pub fn any_due(&self, entry: Option<&KvEntry>, now: UnixSeconds) -> bool {
        self.providers.iter().any(|registered| {
            !registered.policy.pull_sync
                || (!entry.is_some_and(|entry| {
                    entry.opted_out(&registered.id, now) || entry.retry_pending(&registered.id, now)
                }) && !Self::due_sources(registered, entry, now).0.is_empty())
        })
    }

    /// Whether the row holds a live UID that `owner` wrote for `source`.
    fn holds_live_uid(
        entry: Option<&KvEntry>,
        source: &str,
        owner: &ProviderId,
        now: UnixSeconds,
    ) -> bool {
        entry.is_some_and(|entry| {
            entry
                .ids
                .get(source)
                .is_some_and(|record| record.has_live_uid_for(owner, now))
        })
    }

    /// Claimed sources lacking a live UID this provider wrote (another
    /// provider's UID or a browser fallback does not count; for pull sync,
    /// any live UID counts), in source order, and the subset of them that
    /// needs a hashed email (spec §8.7). A refresh-due source never needs
    /// one.
    fn due_sources(
        registered: &Registered<P>,
        entry: Option<&KvEntry>,
        now: UnixSeconds,
    ) -> (Vec<SourceDomain>, Vec<SourceDomain>) {
        let capabilities = registered.provider.capabilities();
        let mut held = Vec::new();
        let mut due = Vec::new();
        let mut pruned = None;
        for source in &registered.policy.sources {
            let record = entry.and_then(|entry| entry.ids.get(source.as_str()));
            // A UID whose provider asked for a refresh makes its source due;
            // the stored refresh state is the lookup's input.
            if record
                .filter(|record| record.is_provider_written())
                .is_some_and(|record| record.refresh_due_for(&registered.id, now))
            {
                due.push(source.clone());
                continue;
            }
            // A pull-sync source counts any live UID, owned or not, as held:
            // like legacy pull sync, it pulls only for sources with no UID, so
            // an ownerless browser, batch or legacy record does not trigger a
            // lookup (and an EC ID send) on every navigation. Sources with no
            // UID stay bounded by the partner's hourly pull rate limit.
            let holds_uid = Self::holds_live_uid(entry, source.as_str(), &registered.id, now)
                || (registered.policy.pull_sync
                    && record.is_some_and(|record| record.has_live_uid(now)));
            if holds_uid {
                continue;
            }
            // A row too full to take the partner's UID is not pulled for: the
            // planner would drop the UID for size, leaving the source empty,
            // so the partner would be called again on every navigation. The
            // row is measured as the planner will see it, after pruning and
            // with retry memory set aside, so expired UIDs and other
            // providers' deadlines never keep the source from being pulled.
            if let (Some(reserve), Some(entry)) = (registered.policy.pull_uid_reserve, entry) {
                let pruned = pruned.get_or_insert_with(|| {
                    let mut row = entry.clone();
                    prune_for_write(&mut row, now);
                    set_aside_retry_after(&mut row);
                    row
                });
                if !has_room_for_pull(pruned, source.as_str(), reserve) {
                    log::debug!(
                        "Identity lookup: provider={} skips '{source}' (row has no room for its UID)",
                        registered.id
                    );
                    continue;
                }
            }
            let needs_input = capabilities
                .sources
                .iter()
                .find(|capability| capability.source == *source)
                .is_some_and(|capability| capability.input != SourceInput::Anonymous);
            if needs_input {
                held.push(source.clone());
            }
            due.push(source.clone());
        }
        (due, held)
    }

    /// Whether a prepared provider would use a hashed email on this
    /// navigation: it reads one and has a due source that is not merely
    /// refresh-due.
    fn wants_hashed_email(
        &self,
        prepared: &Prepared,
        entry: Option<&KvEntry>,
        now: UnixSeconds,
    ) -> bool {
        let registered = &self.providers[prepared.provider.get()];
        registered.provider.hashed_email_path().is_some()
            && prepared
                .due
                .iter()
                .any(|source| !Self::refresh_due(registered, entry, source, now))
    }

    /// Calls the publisher's status endpoint once and returns its JSON body,
    /// or `None` when it gives no usable reply (spec §8.7).
    ///
    /// The call uses the configured method and body and carries the
    /// visitor's whole `Cookie` header and the configured headers; a request
    /// without cookies, or without a cookie a header is taken from, cannot be
    /// signed in, so it makes no call. Neither the body nor any hashed email
    /// is logged.
    async fn hashed_email_status<T: LookupTransport>(
        &self,
        transport: &T,
        cookies: RequestCookies<'_>,
        tag: ProviderIndex,
    ) -> Option<serde_json::Value> {
        let endpoint = self.hashed_email.as_ref()?;
        let cookie_header = cookies.header().trim();
        if cookie_header.is_empty() {
            log::debug!("Identity lookup: hashed email status skipped: no cookies");
            return None;
        }
        let Ok(mut cookie) = http::HeaderValue::from_bytes(cookie_header.as_bytes()) else {
            log::debug!("Identity lookup: hashed email status skipped: invalid Cookie header");
            return None;
        };
        cookie.set_sensitive(true);
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::ACCEPT,
            http::HeaderValue::from_static("application/json"),
        );
        if !endpoint.body.is_empty() {
            headers.insert(
                http::header::CONTENT_TYPE,
                http::HeaderValue::from_static("application/json"),
            );
        }
        headers.insert(http::header::COOKIE, cookie);
        for (name, value) in &endpoint.headers {
            let value = match value {
                StatusHeader::Value(value) => value.clone(),
                StatusHeader::Cookie(cookie_name) => {
                    // Without the cookie the visitor cannot be signed in.
                    let Some(found) = cookies.get(cookie_name) else {
                        log::debug!(
                            "Identity lookup: hashed email status skipped: no `{cookie_name}` cookie"
                        );
                        return None;
                    };
                    let Ok(mut found) = http::HeaderValue::from_bytes(found.as_bytes()) else {
                        log::debug!(
                            "Identity lookup: hashed email status skipped: `{cookie_name}` cookie is not a valid header value"
                        );
                        return None;
                    };
                    found.set_sensitive(true);
                    found
                }
            };
            headers.insert(name.clone(), value);
        }
        let mut url = endpoint.url.clone();
        if !endpoint.query.is_empty() {
            let mut pairs = url.query_pairs_mut();
            for (name, value) in &endpoint.query {
                let value = match value {
                    StatusQuery::Value(value) => value,
                    StatusQuery::Cookie(cookie_name) => {
                        // Without the cookie the visitor cannot be signed in.
                        let Some(found) = cookies.get(cookie_name) else {
                            log::debug!(
                                "Identity lookup: hashed email status skipped: no `{cookie_name}` cookie"
                            );
                            return None;
                        };
                        found
                    }
                };
                pairs.append_pair(name, value);
            }
        }
        let request = ProviderRequest {
            method: endpoint.method.clone(),
            url,
            host_authority: endpoint.host_authority.clone(),
            headers,
            body: endpoint.body.clone(),
            context: None,
        };
        let in_flight = transport.start(
            vec![Tagged {
                provider: tag,
                value: request,
            }],
            endpoint.timeout,
        );
        let response = transport.gather(in_flight).await.into_iter().next()?.value;
        match response {
            Ok(response) if response.status.is_success() => {
                match serde_json::from_slice(&response.body) {
                    Ok(body) => {
                        log::debug!(
                            "Identity lookup: hashed email status status={}",
                            response.status
                        );
                        Some(body)
                    }
                    Err(_) => {
                        log::debug!("Identity lookup: hashed email status reply is not JSON");
                        None
                    }
                }
            }
            Ok(response) => {
                log::debug!(
                    "Identity lookup: hashed email status status={}",
                    response.status
                );
                None
            }
            Err(report) => {
                log::debug!(
                    "Identity lookup: hashed email status failed: {}",
                    report.current_context()
                );
                None
            }
        }
    }

    /// The provider's sources it may not collect or keep for this request:
    /// those it excludes where GDPR applies, when the visitor's jurisdiction
    /// is GDPR. A TCF string alone does not decide this, because some CMPs
    /// set one for every visitor.
    fn excluded_sources(registered: &Registered<P>, consent: &ConsentContext) -> Vec<SourceDomain> {
        if !matches!(consent.jurisdiction, Jurisdiction::Gdpr) {
            return Vec::new();
        }
        registered
            .policy
            .sources
            .iter()
            .filter(|source| registered.provider.excluded_where_gdpr_applies(source))
            .cloned()
            .collect()
    }

    /// Whether every source the provider claims belongs to a partner whose
    /// own `tcf_vendor_id` the effective TCF consent refuses.
    ///
    /// A provider claiming only its own company's source is then the
    /// refused vendor, so its lookup, which discloses the EC, is skipped. A
    /// provider that also resolves other partners' sources still runs: its
    /// own `tcf_vendor_id` governs the lookup, and egress withholds the
    /// refused partners' UIDs.
    fn every_source_partner_vendor_denied(
        &self,
        registered: &Registered<P>,
        consent: &ConsentContext,
    ) -> bool {
        let sources = &registered.policy.sources;
        !sources.is_empty()
            && sources.iter().all(|source| {
                self.partners
                    .get(source.as_str())
                    .and_then(|partner| partner.tcf_vendor_id)
                    .is_some_and(|vendor| tcf_vendor_consent_denied(consent, vendor))
            })
    }

    /// Whether the provider's hourly limit is reached. Limiter errors fail
    /// closed, as pull sync always has: an unknown count skips the lookup.
    ///
    /// The bucket is the EC hash (derived from the client IP), not the full
    /// EC ID, so ECs behind one IP share it and a client that clears cookies
    /// cannot reset it.
    fn rate_limited(registered: &Registered<P>, lookup: &LookupContext<'_>) -> bool {
        let Some(limit) = registered.policy.rate_limit_per_hour else {
            return false;
        };
        let key = format!("identity:{}:{}", registered.id, ec_hash(lookup.ec_id));
        match lookup.rate_limiter.exceeded(&key, limit.get()) {
            Ok(exceeded) => exceeded,
            Err(report) => {
                log::warn!(
                    "Identity lookup: provider={} rate limiter failed, skipping lookup: {report:?}",
                    registered.id
                );
                true
            }
        }
    }

    fn lookup(
        &self,
        provider: ProviderIndex,
        status: LookupStatus,
        entries: ValidatedEntries,
    ) -> ProviderLookup {
        let registered = &self.providers[provider.get()];
        let cleared = if matches!(
            status,
            LookupStatus::OptedOut | LookupStatus::Skipped(SkipReason::Region)
        ) {
            registered.policy.sources.to_vec()
        } else {
            Vec::new()
        };
        ProviderLookup {
            provider: registered.id.clone(),
            status,
            retry: status.retry_action(),
            entries,
            cleared,
            opt_out: OptOutMemory::Unchanged,
        }
    }

    fn interpret(
        &self,
        provider: ProviderIndex,
        response: Result<TransportResponse, Report<TransportError>>,
        context: Option<&str>,
        now: UnixSeconds,
    ) -> ProviderLookup {
        let registered = &self.providers[provider.get()];
        let response = match response {
            Ok(response) => response,
            Err(report) => {
                let status = match report.current_context() {
                    TransportError::Timeout => LookupStatus::Timeout,
                    TransportError::Send | TransportError::BodyTooLarge => {
                        log::debug!(
                            "Identity lookup: provider={} transport failed: {report:?}",
                            registered.id
                        );
                        LookupStatus::TransportFailed
                    }
                };
                return self.lookup(provider, status, Vec::new());
            }
        };
        // Only 404 is a match-free reply for every provider; a 204 reaches
        // the provider, because some vendors use it to report an opt-out.
        if response.status == http::StatusCode::NOT_FOUND {
            return self.lookup(provider, LookupStatus::NoMatch, Vec::new());
        }
        if !response.status.is_success() {
            return self.lookup(
                provider,
                LookupStatus::HttpError(response.status),
                Vec::new(),
            );
        }
        let parsed = registered.provider.parse_response(ProviderResponse {
            status: response.status,
            headers: &response.headers,
            body: &response.body,
            context,
        });
        let eids = match parsed {
            Ok(LookupOutcome::Found(eids)) => eids,
            Ok(LookupOutcome::NoMatch) => {
                return self.lookup(provider, LookupStatus::NoMatch, Vec::new());
            }
            Ok(LookupOutcome::OptedOut) => {
                // Only an opt-out the vendor's server reports is remembered:
                // it spares the vendor further calls. Cookie opt-outs are
                // re-read on every navigation instead.
                return ProviderLookup {
                    opt_out: OptOutMemory::Remember,
                    ..self.lookup(provider, LookupStatus::OptedOut, Vec::new())
                };
            }
            Err(report) => {
                log::debug!(
                    "Identity lookup: provider={} response not parsed: {}",
                    registered.id,
                    report.current_context()
                );
                return self.lookup(provider, LookupStatus::InvalidResponse, Vec::new());
            }
        };
        self.validated(provider, eids, now)
    }

    /// Validates a provider's entries and reports them as one lookup.
    fn validated(
        &self,
        provider: ProviderIndex,
        eids: Vec<ProviderEid<'_>>,
        now: UnixSeconds,
    ) -> ProviderLookup {
        let registered = &self.providers[provider.get()];
        let policy = ValidationPolicy {
            provider: &registered.id,
            claimed: &registered.policy.sources,
            shape: registered.provider.capabilities().shape,
            partners: &self.partners,
            now,
        };
        let (entries, dropped) = validate(eids, &policy);
        let kept = entries
            .iter()
            .flat_map(|(_, eids)| eids)
            .map(|eid| eid.uids().len())
            .sum::<usize>();
        if kept == 0 {
            log::info!(
                "Identity lookup: provider={} dropped every UID ({} drops)",
                registered.id,
                dropped.total()
            );
            return self.lookup(provider, LookupStatus::NoMatch, Vec::new());
        }
        let kept = u16::try_from(kept).unwrap_or(u16::MAX);
        self.lookup(provider, LookupStatus::Found { kept, dropped }, entries)
    }
}

impl<P: IdentityProvider> IdentityCoordinator for ProviderCoordinator<P> {
    async fn dispatch<T: LookupTransport>(
        &self,
        transport: &T,
        lookup: &LookupContext<'_>,
    ) -> PendingLookups<T::Pending> {
        let mut pending = PendingLookups {
            ec_id: lookup.ec_id.to_owned(),
            now: lookup.now,
            ..PendingLookups::default()
        };
        if self.providers.is_empty() {
            return pending;
        }
        // A failed read cannot rule out a withdrawal tombstone, so no provider
        // is contacted.
        let snapshot_failed = matches!(lookup.snapshot, EcKvSnapshot::Failed { .. });
        let stored = lookup.snapshot.entry_for(lookup.ec_id);
        // Missing EC or EID consent, a withdrawal tombstone, an unreadable
        // row (which may hide a tombstone) or no row at all skips every
        // provider that sends the EC ID: a lookup discloses the EC ID before
        // finalize could decline it, and an EC without a row may never be
        // issued. A minted EC's pending row stands in for the stored one for
        // providers that do not send it.
        let has_row = !matches!(lookup.snapshot, EcKvSnapshot::Failed { .. }) && stored.is_some();
        let minted = lookup
            .minted_entry
            .filter(|_| matches!(lookup.snapshot, EcKvSnapshot::Missing { .. }));
        let entry = stored.or(minted);
        pending.revocations = entry
            .map(|entry| entry.revocations.clone())
            .unwrap_or_default();
        pending.opt_outs = entry
            .map(|entry| entry.opt_outs.clone())
            .unwrap_or_default();
        pending.revival = entry.and_then(|entry| entry.consent.revival);
        let consented = ec_consent_granted(lookup.consent)
            && allows_eid_persistence(lookup.consent)
            && entry.is_some_and(|entry| entry.consent.ok);
        let mut requests = Vec::new();
        let mut prepared = Vec::new();
        for index in self.dispatch_order(lookup.now) {
            let registered = &self.providers[index];
            let provider = ProviderIndex::new(index);
            let skip = |reason| Tagged {
                provider,
                value: LookupStatus::Skipped(reason),
            };
            if snapshot_failed {
                pending.early.push(skip(SkipReason::SnapshotUnavailable));
                continue;
            }
            let vendor_denied = registered
                .policy
                .tcf_vendor_id
                .is_some_and(|vendor| tcf_vendor_consent_denied(lookup.consent, vendor))
                || self.every_source_partner_vendor_denied(registered, lookup.consent);
            if !has_row && (minted.is_none() || registered.provider.sends_ec_id()) {
                pending.early.push(skip(SkipReason::NoRow));
                continue;
            }
            if !consented || vendor_denied {
                pending.early.push(skip(SkipReason::Consent));
                continue;
            }
            let excluded = Self::excluded_sources(registered, lookup.consent);
            if !excluded.is_empty() {
                if excluded.len() == registered.policy.sources.len() {
                    pending.early.push(skip(SkipReason::Region));
                    continue;
                }
                pending.excluded.push(Tagged {
                    provider,
                    value: excluded.clone(),
                });
            }
            let remembered_opt_out =
                entry.filter(|entry| entry.opted_out(&registered.id, lookup.now));
            let mut opted_back_in = false;
            let mut cookie_uids = Vec::new();
            let (mut due, mut held) = Self::due_sources(registered, entry, lookup.now);
            let input_blocked = !held.is_empty();
            due.retain(|source| !excluded.contains(source));
            held.retain(|source| due.contains(source));
            // Without a hashed-email endpoint, or for a provider that reads
            // no hashed email, a source that needs one is never looked up.
            if self.hashed_email.is_none() || registered.provider.hashed_email_path().is_none() {
                due.retain(|source| !held.contains(source));
                held.clear();
            }
            // The vendor's own first-party cookies are read on every
            // navigation, so an opt-out or a changed ID is noticed while the
            // sources still hold live UIDs. Their IDs stand in for a lookup.
            match Self::read_provider_cookies(
                registered,
                lookup
                    .cookies
                    .at(lookup.now)
                    .where_gdpr_applies(lookup.consent.gdpr_applies),
            ) {
                CookieRead::OptedOut => {
                    log::debug!(
                        "Identity lookup: provider={} opted out in its cookies",
                        registered.id
                    );
                    pending.early.push(Tagged {
                        provider,
                        value: LookupStatus::OptedOut,
                    });
                    continue;
                }
                CookieRead::Found(eids) => {
                    let mut found = self.validated(provider, eids, lookup.now);
                    // Cookie IDs are no lookup: they neither clear another
                    // source's retry deadline nor record a miss.
                    found.retry = RetryAction::Preserve;
                    cookie_uids = uid_hashes(found.entries.iter().flat_map(|(_, eids)| eids));
                    // Cookies that repeat only UIDs known when the vendor's
                    // server reported the remembered opt-out show no renewed
                    // identity: a server refresh never rewrites them.
                    let repeats_opted_out = remembered_opt_out.is_some_and(|entry| {
                        entry.repeats_opted_out_uids(&registered.id, &cookie_uids)
                    });
                    if repeats_opted_out {
                        log::debug!(
                            "Identity lookup: provider={} cookies repeat the opted-out IDs",
                            registered.id
                        );
                        found.status = LookupStatus::NoMatch;
                    }
                    // A cookie older than a server-side refresh does not
                    // roll the refreshed UID back.
                    if registered.provider.keeps_fresher_stored_uids() {
                        found.entries.retain(|(source, eids)| {
                            !stored_outlives_incoming(entry, source, eids, lookup.now)
                        });
                        recount_found(&mut found);
                    }
                    // A provider whose stored ID wins ignores a cookie for a
                    // source the row already holds a live UID for.
                    if registered.provider.keeps_stored_uids() {
                        found.entries.retain(|(source, _)| {
                            !Self::holds_live_uid(
                                entry,
                                source.as_str(),
                                &registered.id,
                                lookup.now,
                            )
                        });
                        recount_found(&mut found);
                    }
                    if matches!(found.status, LookupStatus::Found { .. }) {
                        // An ID in the vendor's cookies means the visitor
                        // opted back in, so a remembered opt-out is
                        // forgotten.
                        if remembered_opt_out.is_some() {
                            opted_back_in = true;
                            found.opt_out = OptOutMemory::Forget;
                        }
                        // Only the sources the cookies filled are spared a
                        // lookup; the provider's other due sources are
                        // still looked up.
                        // A refresh-due source whose cookie only repeats the
                        // held UID stays due, so its refresh still runs before
                        // the UID expires.
                        due.retain(|source| {
                            found
                                .entries
                                .iter()
                                .find(|(filled, _)| filled == source)
                                .is_none_or(|(_, eids)| {
                                    Self::refresh_due(registered, entry, source, lookup.now)
                                        && holds_same_uids_for(entry, source, eids, lookup.now)
                                })
                        });
                        // A source whose cookie repeats the held UIDs is not
                        // rewritten: its relative expiry would cause a write
                        // on every navigation, and a failed lookup for a
                        // still-due source would replace the held record and
                        // its refresh state.
                        found.entries.retain(|(source, eids)| {
                            !holds_same_uids_for(entry, source, eids, lookup.now)
                        });
                        recount_found(&mut found);
                        if !found.entries.is_empty() || opted_back_in {
                            pending.from_cookies.push(Tagged {
                                provider,
                                value: found,
                            });
                            if due.is_empty() {
                                continue;
                            }
                        }
                    }
                }
                CookieRead::Absent => {}
            }
            // A remembered opt-out keeps the provider from being called until
            // it lapses, unless its cookies hold an ID again. It clears only
            // sources the row still stores, so once they are gone the
            // after-response path skips its re-read.
            if let Some(entry) = remembered_opt_out.filter(|_| !opted_back_in) {
                pending.generated.push(Tagged {
                    provider,
                    value: ProviderLookup {
                        provider: registered.id.clone(),
                        status: LookupStatus::Skipped(SkipReason::OptedOut),
                        retry: RetryAction::Preserve,
                        entries: Vec::new(),
                        cleared: registered
                            .policy
                            .sources
                            .iter()
                            .filter(|source| entry.ids.contains_key(source.as_str()))
                            .cloned()
                            .collect(),
                        opt_out: OptOutMemory::Unchanged,
                    },
                });
                continue;
            }
            // A failed refresh waits even while its stored UID is live.
            if entry.is_some_and(|entry| entry.retry_pending(&registered.id, lookup.now)) {
                pending.early.push(skip(SkipReason::RetryPending));
                continue;
            }
            if due.is_empty() {
                pending.early.push(skip(if input_blocked {
                    SkipReason::Input
                } else {
                    SkipReason::NotDue
                }));
                continue;
            }
            // Cookies may have filled a source that needed a hashed email.
            held.retain(|source| due.contains(source));
            prepared.push(Prepared {
                provider,
                due,
                held,
                cookie_uids,
            });
        }
        // The status endpoint is called at most once, before any lookup is
        // built, and only when a provider would use its answer. Its time
        // comes out of the lookups' budget, so the phase keeps one deadline.
        let (status, spent) = match prepared
            .iter()
            .find(|prepared| self.wants_hashed_email(prepared, entry, lookup.now))
        {
            Some(first) => {
                let started = transport.monotonic_now();
                let status = self
                    .hashed_email_status(transport, lookup.cookies, first.provider)
                    .await;
                (
                    status,
                    transport.monotonic_now().saturating_duration_since(started),
                )
            }
            None => (None, Duration::ZERO),
        };
        let mut pull_sync_dispatched = 0_usize;
        for Prepared {
            provider,
            mut due,
            held,
            cookie_uids,
        } in prepared
        {
            let registered = &self.providers[provider.get()];
            let skip = |reason| Tagged {
                provider,
                value: LookupStatus::Skipped(reason),
            };
            let hashed_email = registered
                .provider
                .hashed_email_path()
                .zip(status.as_ref())
                .and_then(|(path, body)| path.find(body))
                .and_then(|value| {
                    let hash = self.hashed_email.as_ref().and_then(|endpoint| endpoint.hash);
                    let Some(value) = value.as_str() else {
                        // A present non-string value is an endpoint problem
                        // worth naming when hashing; the value is not logged.
                        if hash == Some(HashedEmailHash::Sha256) {
                            log::warn!(
                                "Identity lookup: provider={} ignores the status endpoint's value at its hashed email path: it is not a string",
                                registered.id
                            );
                        }
                        return None;
                    };
                    let hashed_email = match hash {
                        None => HashedEmail::new(value),
                        Some(HashedEmailHash::Sha256) => HashedEmail::from_plain_email(value),
                    };
                    if hashed_email.is_none() {
                        let problem = match hash {
                            None => "it is empty, too long, or holds @ or whitespace",
                            Some(HashedEmailHash::Sha256) => "it is too long or not an email",
                        };
                        log::warn!(
                            "Identity lookup: provider={} ignores the status endpoint's value at its hashed email path: {problem}",
                            registered.id
                        );
                    }
                    hashed_email
                });
            if hashed_email.is_none() && !held.is_empty() {
                due.retain(|source| !held.contains(source));
                if due.is_empty() {
                    pending.early.push(skip(SkipReason::Input));
                    continue;
                }
            }
            if registered.policy.pull_sync
                && self
                    .pull_sync_concurrency
                    .is_some_and(|max| pull_sync_dispatched >= max.get())
            {
                pending.early.push(skip(SkipReason::ConcurrencyCap));
                continue;
            }
            let input = LookupInput {
                ec_id: lookup.ec_id,
                consent: lookup.consent,
                client: lookup.client,
                publisher_domain: lookup.publisher_domain,
                due_sources: &due,
                current: OwnedEntries::new(entry, &registered.policy.sources, &registered.id),
                cookies: lookup
                    .cookies
                    .at(lookup.now)
                    .where_gdpr_applies(lookup.consent.gdpr_applies),
                now: lookup.now,
                hashed_email: hashed_email.as_ref(),
            };
            if let Some(mut eids) = registered.provider.generate(&input) {
                // Only a due source without a live UID may take a generated
                // ID: a refresh-due source keeps its UID and goes to lookup.
                eids.retain(|eid| {
                    SourceDomain::try_from(eid.source.as_ref()).is_ok_and(|source| {
                        due.contains(&source)
                            && !Self::holds_live_uid(
                                entry,
                                source.as_str(),
                                &registered.id,
                                lookup.now,
                            )
                    })
                });
                if !eids.is_empty() {
                    pending.generated.push(Tagged {
                        provider,
                        value: self.validated(provider, eids, lookup.now),
                    });
                    continue;
                }
            }
            // The request is built before the rate limit is checked, so a
            // provider that makes no lookup spends none of its budget.
            let mut request = match registered.provider.build_request(&input) {
                Ok(request) => request,
                // A kind that only reads cookies, or a request missing an
                // input the kind needs, is routine: it is no failure.
                Err(report) if matches!(report.current_context(), ProviderError::NoLookup) => {
                    log::debug!(
                        "Identity lookup: provider={} makes no lookup for this request",
                        registered.id
                    );
                    pending.early.push(skip(SkipReason::NoLookup));
                    continue;
                }
                Err(report) => {
                    log::warn!(
                        "Identity lookup: provider={} request not built: {}",
                        registered.id,
                        report.current_context()
                    );
                    pending.early.push(Tagged {
                        provider,
                        value: LookupStatus::RequestFailed,
                    });
                    continue;
                }
            };
            if Self::rate_limited(registered, lookup) {
                pending.early.push(skip(SkipReason::RateLimited));
                continue;
            }
            if !destination_allowed(&request.url, &registered.policy.allowed_domains) {
                pending.early.push(skip(SkipReason::Destination));
                continue;
            }
            if let Some(value) = request.context.take() {
                pending.contexts.push(Tagged { provider, value });
            }
            pull_sync_dispatched += usize::from(registered.policy.pull_sync);
            pending.known_uids.push(Tagged {
                provider,
                value: known_uid_hashes(entry, &registered.policy.sources, cookie_uids),
            });
            requests.push(Tagged {
                provider,
                value: request,
            });
        }
        // Every request is built before any leaves, and all leave together
        // under one cutoff.
        if !requests.is_empty() {
            pending.started = requests.len();
            pending.in_flight = Some(transport.start(requests, self.budget.saturating_sub(spent)));
        }
        pending
    }

    async fn collect<T: LookupTransport>(
        &self,
        transport: &T,
        pending: PendingLookups<T::Pending>,
    ) -> LookupResults {
        let PendingLookups {
            in_flight,
            started: _,
            ec_id,
            now,
            early,
            generated,
            excluded,
            contexts,
            from_cookies,
            revocations,
            opt_outs,
            revival,
            known_uids,
        } = pending;
        let responses = match in_flight {
            Some(in_flight) => transport.gather(in_flight).await,
            None => Vec::new(),
        };
        let mut slots: Vec<Option<ProviderLookup>> =
            (0..self.providers.len()).map(|_| None).collect();
        for Tagged { provider, value } in early {
            slots[provider.get()] = Some(self.lookup(provider, value, Vec::new()));
        }
        // A provider's later lookup or generated result is merged into its
        // cookie result.
        let mut filled: Vec<Option<ProviderLookup>> =
            (0..self.providers.len()).map(|_| None).collect();
        for Tagged { provider, value } in from_cookies.into_iter().chain(generated) {
            let slot = &mut filled[provider.get()];
            *slot = Some(match slot.take() {
                Some(earlier) => merge_lookups(earlier, value),
                None => value,
            });
        }
        for Tagged { provider, value } in responses {
            let context = contexts
                .iter()
                .find(|tagged| tagged.provider == provider)
                .map(|tagged| tagged.value.as_str());
            let mut later = self.interpret(provider, value, context, now);
            // The lookup's own IDs are filtered before cookie IDs join them,
            // so a reply holding only excluded IDs still counts as a miss.
            if let Some(sources) = excluded.iter().find(|tagged| tagged.provider == provider) {
                exclude_sources(&mut later, &sources.value);
            }
            let slot = &mut filled[provider.get()];
            *slot = Some(match slot.take() {
                Some(earlier) => merge_lookups(earlier, later),
                None => later,
            });
        }
        // A cookie result joins its provider's early outcome, so a request
        // that failed to build or a live retry deadline still decides retry
        // memory.
        for (slot, value) in slots.iter_mut().zip(filled) {
            if let Some(value) = value {
                *slot = Some(match slot.take() {
                    Some(early) => merge_lookups(value, early),
                    None => value,
                });
            }
        }
        for Tagged { provider, value } in excluded {
            if let Some(lookup) = slots[provider.get()].as_mut() {
                exclude_sources(lookup, &value);
            }
        }
        let lookups: Vec<ProviderLookup> = slots.into_iter().flatten().collect();
        for lookup in &lookups {
            log_outcome(lookup);
        }
        let known_uids = known_uids
            .into_iter()
            .map(|Tagged { provider, value }| (self.providers[provider.get()].id.clone(), value))
            .collect();
        let mut results = LookupResults::new(&ec_id, lookups)
            .dispatched_with(revocations)
            .dispatched_with_opt_outs(opt_outs)
            .dispatched_for_revival(revival);
        results.set_known_uids(known_uids);
        results.set_keeps_fresher_stored_uids(
            self.providers
                .iter()
                .filter(|registered| registered.provider.keeps_fresher_stored_uids())
                .map(|registered| registered.id.clone())
                .collect(),
        );
        results
    }
}

/// Bytes a pull-sync partner's record for `source` adds to a row when it
/// holds the longest UID pull sync accepts and that UID needs no escaping.
///
/// Measures the record pull sync stores for the longest UID it accepts
/// ([`MAX_UID_LENGTH`] bytes needing no JSON escaping), with the widest agent
/// type and the widest expiry.
fn pull_uid_reserve(owner: &ProviderId, source: &SourceDomain) -> usize {
    let uid = UidValue::try_from("x".repeat(MAX_UID_LENGTH))
        .expect("should accept a UID at the pull-sync length limit");
    let atype = AgentType::try_from(i32::MAX).expect("should accept a non-negative agent type");
    // Every pulled UID is stored with an expiry; the widest one takes the most bytes.
    let expiry = Expiry::At(UnixSeconds::new(u64::MAX));
    let stored = KvUid::new(uid, atype, None, Some(owner.clone()), expiry);
    KvPartnerId::from_eids(
        vec![KvEid::new(EidFields::default(), vec![stored])],
        UnixSeconds::new(0),
    )
    .map_or(usize::MAX, |record| member_len(source.as_str(), &record))
}

/// Bytes the first `ids` member adds beyond [`member_len`]: an empty map is
/// not serialized, so the first insertion writes `,"ids":{}` around the
/// member, which has no separating comma.
const FIRST_IDS_MEMBER_BYTES: usize = r#","ids":{}"#.len() - 1;

/// Whether the write planner would keep a pulled UID for `source` that adds
/// at most `reserve` bytes to `pruned`, the row after
/// [`prune_for_write`] with its retry memory set aside by
/// [`set_aside_retry_after`], since the planner sizes UIDs without it.
///
/// A row already over [`MAX_ENTRY_BYTES`] was written before the cap; the
/// planner drops its largest other records so the pulled UID lands, so it
/// has room.
fn has_room_for_pull(pruned: &KvEntry, source: &str, reserve: usize) -> bool {
    let len = serialized_len(pruned);
    if len > MAX_ENTRY_BYTES {
        return true;
    }
    // The pulled record replaces the source's current one.
    let without_len = if pruned.ids.contains_key(source) {
        let mut row = pruned.clone();
        row.ids.remove(source);
        serialized_len(&row)
    } else {
        len
    };
    let first_member = pruned.ids.keys().all(|key| key == source);
    let added = if first_member {
        reserve.saturating_add(FIRST_IDS_MEMBER_BYTES)
    } else {
        reserve
    };
    without_len.saturating_add(added) <= MAX_ENTRY_BYTES
}

/// Hashes of the UIDs in `eids`, without duplicates.
fn uid_hashes<'eid>(eids: impl Iterator<Item = &'eid KvEid>) -> Vec<String> {
    let mut hashes = Vec::new();
    for uid in eids.flat_map(KvEid::uids) {
        let hash = opt_out_uid_hash(uid.id().as_str());
        if !hashes.contains(&hash) {
            hashes.push(hash);
        }
    }
    hashes
}

/// Hashes of the UIDs known for a provider at dispatch: those its cookies
/// held and those the row stores for its sources.
fn known_uid_hashes(
    entry: Option<&KvEntry>,
    sources: &[SourceDomain],
    mut hashes: Vec<String>,
) -> Vec<String> {
    let records = sources
        .iter()
        .filter_map(|source| entry.and_then(|entry| entry.ids.get(source.as_str())));
    for record in records {
        let stored = if record.is_provider_written() {
            uid_hashes(record.eids().iter())
        } else if record.uid.is_empty() {
            Vec::new()
        } else {
            vec![opt_out_uid_hash(&record.uid)]
        };
        for hash in stored {
            if !hashes.contains(&hash) {
                hashes.push(hash);
            }
        }
    }
    hashes
}

/// Drops `sources` from a provider's result and removes them from the row.
fn exclude_sources(lookup: &mut ProviderLookup, sources: &[SourceDomain]) {
    lookup
        .entries
        .retain(|(source, _)| !sources.contains(source));
    recount_found(lookup);
    for source in sources {
        if !lookup.cleared.contains(source) {
            lookup.cleared.push(source.clone());
        }
    }
}

/// Merges a provider's cookie result with its later lookup or generated
/// result for the sources the cookies did not fill.
///
/// An opt-out wins; otherwise the found entries of both are kept, and a
/// later result that found nothing leaves the cookie result.
fn merge_lookups(earlier: ProviderLookup, later: ProviderLookup) -> ProviderLookup {
    // A server opt-out is remembered over anything; otherwise the cookies'
    // opt-back-in is kept.
    let opt_out = match (earlier.opt_out, later.opt_out) {
        (_, OptOutMemory::Remember) => OptOutMemory::Remember,
        (OptOutMemory::Forget, _) => OptOutMemory::Forget,
        (_, memory) => memory,
    };
    ProviderLookup {
        opt_out,
        ..merge_entries(earlier, later)
    }
}

/// Merges the statuses, entries and retry actions of [`merge_lookups`].
///
/// Found cookie IDs survive a later miss, failure or skip, which still
/// decides the provider's retry deadline.
fn merge_entries(mut earlier: ProviderLookup, later: ProviderLookup) -> ProviderLookup {
    let LookupStatus::Found { dropped, .. } = later.status else {
        return if matches!(
            later.status,
            LookupStatus::OptedOut | LookupStatus::Skipped(SkipReason::OptedOut)
        ) || !matches!(earlier.status, LookupStatus::Found { .. })
        {
            later
        } else {
            earlier.retry = later.retry;
            earlier
        };
    };
    if !matches!(earlier.status, LookupStatus::Found { .. }) {
        return later;
    }
    let mut entries = later.entries;
    for (source, eids) in earlier.entries {
        if entries.iter().all(|(held, _)| *held != source) {
            entries.push((source, eids));
        }
    }
    let merged = entries
        .iter()
        .flat_map(|(_, eids)| eids)
        .map(|eid| eid.uids().len())
        .sum::<usize>();
    ProviderLookup {
        status: LookupStatus::Found {
            kept: u16::try_from(merged).unwrap_or(u16::MAX),
            dropped,
        },
        entries,
        ..later
    }
}

/// Recounts the UIDs a found result keeps after some of its entries were
/// dropped; a result left with none becomes `NoMatch`.
///
/// A lookup success left with no IDs records the miss, while a result that
/// preserves the deadline keeps preserving it.
fn recount_found(lookup: &mut ProviderLookup) {
    if let LookupStatus::Found { kept, .. } = &mut lookup.status {
        let remaining = lookup
            .entries
            .iter()
            .flat_map(|(_, eids)| eids)
            .map(|eid| eid.uids().len())
            .sum::<usize>();
        *kept = u16::try_from(remaining).unwrap_or(u16::MAX);
        if remaining == 0 {
            lookup.status = LookupStatus::NoMatch;
            if lookup.retry == RetryAction::Clear {
                lookup.retry = RetryAction::NoMatch;
            }
        }
    }
}

/// Whether the row holds a live UID for `source` whose absolute expiry is
/// later than that of every UID in `eids`, so the cookie or lookup result is
/// older than the stored record. A stored UID that never expires sets no
/// expiry to compare, so it does not protect itself.
pub(super) fn stored_outlives_incoming(
    entry: Option<&KvEntry>,
    source: &SourceDomain,
    eids: &[KvEid],
    now: UnixSeconds,
) -> bool {
    let Some(record) = entry.and_then(|entry| entry.ids.get(source.as_str())) else {
        return false;
    };
    let owner = eids
        .iter()
        .flat_map(KvEid::uids)
        .next()
        .and_then(KvUid::owner);
    let Some(stored_until) = record
        .eids()
        .iter()
        .flat_map(KvEid::uids)
        .filter(|uid| uid.owner() == owner && uid.is_live(now))
        .filter_map(|uid| match uid.expiry() {
            Expiry::At(at) => Some(at),
            Expiry::Never => None,
        })
        .max()
    else {
        return false;
    };
    eids.iter()
        .flat_map(KvEid::uids)
        .all(|uid| match uid.expiry() {
            Expiry::At(at) => at < stored_until,
            Expiry::Never => false,
        })
}

/// Whether the row holds exactly the live UIDs in `eids` for `source`.
///
/// UIDs are compared by owner, ID, agent type, `ext` and their EID-level fields;
/// only expiry and refresh state are ignored, so a cookie that changes any
/// stored field is still written.
fn holds_same_uids_for(
    entry: Option<&KvEntry>,
    source: &SourceDomain,
    eids: &[KvEid],
    now: UnixSeconds,
) -> bool {
    let Some(record) = entry.and_then(|entry| entry.ids.get(source.as_str())) else {
        return false;
    };
    let held: Vec<(&EidFields, &KvUid)> = record
        .eids()
        .iter()
        .flat_map(|eid| eid.uids().iter().map(move |uid| (eid.fields(), uid)))
        .filter(|(_, uid)| uid.is_live(now))
        .collect();
    let read: Vec<(&EidFields, &KvUid)> = eids
        .iter()
        .flat_map(|eid| eid.uids().iter().map(move |uid| (eid.fields(), uid)))
        .collect();
    let same = |(left_fields, left): &(&EidFields, &KvUid),
                (right_fields, right): &(&EidFields, &KvUid)| {
        left_fields == right_fields
            && left.id() == right.id()
            && left.owner() == right.owner()
            && left.atype() == right.atype()
            && left.ext() == right.ext()
    };
    held.len() == read.len()
        && read
            .iter()
            .all(|read_uid| held.iter().any(|held_uid| same(held_uid, read_uid)))
        && held
            .iter()
            .all(|held_uid| read.iter().any(|read_uid| same(held_uid, read_uid)))
}

fn log_outcome(lookup: &ProviderLookup) {
    let (kept, dropped) = match lookup.status {
        LookupStatus::Found { kept, dropped } => (kept, dropped.total()),
        _ => (0, 0),
    };
    if let LookupStatus::HttpError(status) = lookup.status {
        log::info!(
            "Identity lookup: provider={} outcome={} status={status}",
            lookup.provider,
            lookup.status.metric_name()
        );
        return;
    }
    log::info!(
        "Identity lookup: provider={} outcome={} kept={kept} dropped={dropped}",
        lookup.provider,
        lookup.status.metric_name()
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consent::types::TcfConsent;
    use crate::ec::after_response::{AfterResponseOutcome, commit_after_response_lookups};
    use crate::ec::coordinator::results::DropCounts;
    use crate::ec::coordinator::transport::OutboundLookupTransport;
    use crate::ec::current_timestamp;
    use crate::ec::eid_types::{AgentType, EidFields, Expiry, MAX_EXPIRY_SECS, UidValue};
    use crate::ec::kv::KvIdentityGraph;
    use crate::ec::kv_types::{KvEid, KvPartnerId, KvRefresh, KvUid};
    use crate::ec::page_load::{AfterResponseWrite, NavigationPermit, RowChange};
    use crate::ec::provider::{
        EidLevelFields, EidShape, ProviderCapabilities, ProviderEid, ProviderError, ProviderExpiry,
        ProviderRequest, ProviderUid, SourceCapability,
    };
    use crate::ec::write_plan::{WritePlanInput, plan_write};
    use crate::error::TrustedServerError;
    use crate::settings::EcPartner;
    use crate::test_support::logging::{LogCapture, RecordCapture};
    use crate::test_support::scripted_client::{ScriptedHttpClient, ScriptedReply, TestClock};
    use edgezero_core::error::EdgeError;
    use std::borrow::Cow;
    use std::cell::{Cell, RefCell};
    use std::num::NonZeroUsize;

    const EC_ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.ABC123";

    type Reply = fn() -> Result<TransportResponse, Report<TransportError>>;

    /// Context the echo provider sets on its request and expects back.
    const ECHO_CONTEXT: &str = "echo-context";

    /// Echoes the response body as one UID; when the cookie name is set, also
    /// reads that cookie as one UID.
    struct EchoProvider(ProviderCapabilities, Option<&'static str>);

    impl IdentityProvider for EchoProvider {
        fn capabilities(&self) -> &ProviderCapabilities {
            &self.0
        }

        fn build_request(
            &self,
            lookup: &LookupInput<'_>,
        ) -> Result<ProviderRequest, Report<ProviderError>> {
            Ok(ProviderRequest {
                method: http::Method::GET,
                url: url::Url::parse(&format!(
                    "https://ids.example.com/lookup?due={}",
                    lookup.due_sources.len()
                ))
                .expect("should parse"),
                host_authority: None,
                headers: http::HeaderMap::new(),
                body: bytes::Bytes::new(),
                context: Some(ECHO_CONTEXT.to_owned()),
            })
        }

        fn parse_response<'body>(
            &self,
            response: ProviderResponse<'body>,
        ) -> Result<LookupOutcome<'body>, Report<ProviderError>> {
            if response.context != Some(ECHO_CONTEXT) {
                return Err(Report::new(ProviderError::InvalidResponse));
            }
            // Like LiveRamp, the echo vendor reports an opt-out with a 204.
            if response.status == http::StatusCode::NO_CONTENT {
                return Ok(LookupOutcome::OptedOut);
            }
            let id = std::str::from_utf8(response.body)
                .map_err(|_| Report::new(ProviderError::InvalidResponse))?;
            if id == "optout" {
                return Ok(LookupOutcome::OptedOut);
            }
            Ok(LookupOutcome::Found(vec![ProviderEid {
                source: Cow::Borrowed("ids.example.com"),
                inserter: None,
                matcher: None,
                mm: None,
                ext: None,
                uids: vec![ProviderUid {
                    id: Cow::Borrowed(id),
                    atype: None,
                    ext: None,
                    expiry: ProviderExpiry::Unspecified,
                    refresh: None,
                }],
            }]))
        }

        fn read_request_cookies<'cookie>(
            &self,
            cookies: RequestCookies<'cookie>,
        ) -> CookieRead<'cookie> {
            let Some(id) = self.1.and_then(|name| cookies.get(name)) else {
                return CookieRead::Absent;
            };
            if id == "optout" {
                return CookieRead::OptedOut;
            }
            CookieRead::Found(vec![ProviderEid {
                source: Cow::Borrowed("ids.example.com"),
                inserter: None,
                matcher: None,
                mm: None,
                ext: None,
                uids: vec![ProviderUid {
                    id: Cow::Borrowed(id),
                    atype: None,
                    ext: None,
                    expiry: ProviderExpiry::At(UnixSeconds::new(5000)),
                    refresh: None,
                }],
            }])
        }
    }

    /// The hashed-email status endpoint the tests configure.
    const STATUS_URL: &str = "https://status.example.com/user";

    /// Whether `url` is [`STATUS_URL`], with or without a query.
    fn is_status_url(url: &url::Url) -> bool {
        url.as_str().split('?').next() == Some(STATUS_URL)
    }

    /// Answers every request with a canned result, recording the URLs sent.
    /// Requests to [`STATUS_URL`] get the status reply instead.
    struct CannedTransport {
        reply: Reply,
        status: Reply,
        sent: RefCell<Vec<String>>,
        /// The `Cookie` header and cutoff of each status call.
        status_calls: RefCell<Vec<(Option<String>, Duration)>>,
        /// The `Host` override of each status call.
        status_hosts: RefCell<Vec<Option<String>>>,
        /// The method, headers and body of each status call.
        status_requests: RefCell<Vec<(http::Method, http::HeaderMap, bytes::Bytes)>>,
        /// The cutoff of each lookup batch.
        lookup_budgets: RefCell<Vec<Duration>>,
        /// How long the status reply takes to arrive on the transport clock.
        status_delay: Duration,
        now: Cell<web_time::Instant>,
    }

    impl CannedTransport {
        fn new(reply: Reply) -> Self {
            Self::with_status(reply, not_found_reply)
        }

        fn with_status(reply: Reply, status: Reply) -> Self {
            Self {
                reply,
                status,
                sent: RefCell::default(),
                status_calls: RefCell::default(),
                status_hosts: RefCell::default(),
                status_requests: RefCell::default(),
                lookup_budgets: RefCell::default(),
                status_delay: Duration::ZERO,
                now: Cell::new(web_time::Instant::now()),
            }
        }
    }

    impl LookupTransport for CannedTransport {
        type Pending = Vec<(ProviderIndex, bool)>;

        fn monotonic_now(&self) -> web_time::Instant {
            self.now.get()
        }

        fn start(
            &self,
            requests: Vec<Tagged<ProviderRequest>>,
            budget: Duration,
        ) -> Vec<(ProviderIndex, bool)> {
            if requests
                .first()
                .is_some_and(|request| !is_status_url(&request.value.url))
            {
                self.lookup_budgets.borrow_mut().push(budget);
            }
            requests
                .into_iter()
                .map(|Tagged { provider, value }| {
                    let is_status = is_status_url(&value.url);
                    if is_status {
                        let cookie = value
                            .headers
                            .get(http::header::COOKIE)
                            .and_then(|cookie| cookie.to_str().ok())
                            .map(str::to_owned);
                        self.status_calls.borrow_mut().push((cookie, budget));
                        self.status_hosts
                            .borrow_mut()
                            .push(value.host_authority.clone());
                        self.status_requests.borrow_mut().push((
                            value.method.clone(),
                            value.headers.clone(),
                            value.body.clone(),
                        ));
                    }
                    self.sent.borrow_mut().push(value.url.to_string());
                    (provider, is_status)
                })
                .collect()
        }

        async fn gather(
            &self,
            pending: Vec<(ProviderIndex, bool)>,
        ) -> Vec<Tagged<Result<TransportResponse, Report<TransportError>>>> {
            pending
                .into_iter()
                .map(|(provider, is_status)| Tagged {
                    provider,
                    value: if is_status {
                        self.now.set(self.now.get() + self.status_delay);
                        (self.status)()
                    } else {
                        (self.reply)()
                    },
                })
                .collect()
        }
    }

    struct Limiter(bool);

    impl RateLimiter for Limiter {
        fn exceeded(
            &self,
            _key: &str,
            _hourly_limit: u32,
        ) -> Result<bool, Report<TrustedServerError>> {
            Ok(self.0)
        }
    }

    fn reply(status: http::StatusCode, body: &'static [u8]) -> TransportResponse {
        TransportResponse {
            status,
            headers: http::HeaderMap::new(),
            body: bytes::Bytes::from_static(body),
        }
    }

    fn ok_reply() -> Result<TransportResponse, Report<TransportError>> {
        Ok(reply(http::StatusCode::OK, b"p-1"))
    }

    fn timeout_reply() -> Result<TransportResponse, Report<TransportError>> {
        Err(Report::new(TransportError::Timeout))
    }

    fn not_found_reply() -> Result<TransportResponse, Report<TransportError>> {
        Ok(reply(http::StatusCode::NOT_FOUND, b""))
    }

    fn server_error_reply() -> Result<TransportResponse, Report<TransportError>> {
        Ok(reply(http::StatusCode::BAD_GATEWAY, b""))
    }

    fn invalid_reply() -> Result<TransportResponse, Report<TransportError>> {
        Ok(reply(http::StatusCode::OK, b"\xff"))
    }

    fn partners() -> Arc<PartnerRegistry> {
        let partner: EcPartner = serde_json::from_value(serde_json::json!({
            "name": "ids", "source_domain": "ids.example.com", "bidstream_enabled": true
        }))
        .expect("should build partner");
        Arc::new(PartnerRegistry::from_config(&[partner]).expect("should build registry"))
    }

    fn provider_config(extra: &str) -> IdentityProviderConfig {
        toml::from_str(&format!(
            "id = \"example-provider\"\nkind = \"echo\"\nendpoint = \"https://ids.example.com/lookup\"\nallowed_domains = [\"ids.example.com\"]\nsources = [\"ids.example.com\"]\n{extra}"
        ))
        .expect("should parse config")
    }

    fn echo_provider(input: SourceInput) -> EchoProvider {
        cookie_provider(input, None)
    }

    fn cookie_provider(input: SourceInput, cookie: Option<&'static str>) -> EchoProvider {
        EchoProvider(
            ProviderCapabilities {
                sources: Box::new([SourceCapability {
                    source: SourceDomain::try_from("ids.example.com").expect("should parse"),
                    input,
                }]),
                shape: EidShape {
                    max_eids: NonZeroUsize::new(4).expect("should be non-zero"),
                    max_uids_per_eid: NonZeroUsize::new(4).expect("should be non-zero"),
                    eid_level_fields: EidLevelFields::Preserved,
                },
            },
            cookie,
        )
    }

    fn coordinator_with<P: IdentityProvider>(
        registered: RegisteredProvider<P>,
    ) -> ProviderCoordinator<P> {
        ProviderCoordinator::new(vec![registered], partners(), Duration::from_millis(200))
            .expect("should build coordinator")
    }

    fn coordinator(extra: &str) -> ProviderCoordinator<EchoProvider> {
        coordinator_with(RegisteredProvider::new(
            provider_config(extra),
            echo_provider(SourceInput::Anonymous),
        ))
    }

    fn granting() -> ConsentContext {
        ConsentContext {
            jurisdiction: Jurisdiction::NonRegulated,
            ..Default::default()
        }
    }

    fn missing() -> EcKvSnapshot {
        EcKvSnapshot::Missing {
            ec_id: EC_ID.to_owned(),
        }
    }

    /// A consented row with no IDs yet.
    fn live_row() -> EcKvSnapshot {
        let mut entry = crate::ec::kv_types::KvEntry::tombstone(1000);
        entry.consent.ok = true;
        EcKvSnapshot::Present {
            ec_id: EC_ID.to_owned(),
            entry: Box::new(entry),
            generation: Some(1),
        }
    }

    async fn run_with<P: IdentityProvider>(
        coordinator: &ProviderCoordinator<P>,
        transport: &CannedTransport,
        snapshot: &EcKvSnapshot,
        consent: &ConsentContext,
        limiter: &dyn RateLimiter,
    ) -> LookupResults {
        run_with_cookies(
            coordinator,
            transport,
            snapshot,
            consent,
            limiter,
            "vendor_id=c-1",
        )
        .await
    }

    async fn run_with_cookies<P: IdentityProvider>(
        coordinator: &ProviderCoordinator<P>,
        transport: &CannedTransport,
        snapshot: &EcKvSnapshot,
        consent: &ConsentContext,
        limiter: &dyn RateLimiter,
        cookies: &str,
    ) -> LookupResults {
        run_with_cookies_at(
            coordinator,
            transport,
            snapshot,
            consent,
            limiter,
            cookies,
            UnixSeconds::new(1000),
        )
        .await
    }

    async fn run_with_cookies_at<P: IdentityProvider>(
        coordinator: &ProviderCoordinator<P>,
        transport: &CannedTransport,
        snapshot: &EcKvSnapshot,
        consent: &ConsentContext,
        limiter: &dyn RateLimiter,
        cookies: &str,
        now: UnixSeconds,
    ) -> LookupResults {
        let context = LookupContext {
            ec_id: EC_ID,
            snapshot,
            minted_entry: None,
            consent,
            client: ClientSignals {
                ip: None,
                user_agent: None,
                referer: None,
                accept_language: None,
            },
            publisher_domain: "www.example.com",
            cookies: RequestCookies::new(cookies),
            rate_limiter: limiter,
            now,
        };
        let pending = coordinator.dispatch(transport, &context).await;
        coordinator.collect(transport, pending).await
    }

    async fn run<P: IdentityProvider>(
        coordinator: &ProviderCoordinator<P>,
        transport: &CannedTransport,
        snapshot: &EcKvSnapshot,
        consent: &ConsentContext,
    ) -> LookupResults {
        run_with(coordinator, transport, snapshot, consent, &Limiter(false)).await
    }

    fn only_status(results: &LookupResults) -> LookupStatus {
        results
            .iter()
            .next()
            .expect("should report the provider")
            .status
    }

    /// Reads back `entry` from a store seeded with it.
    async fn seeded_snapshot(entry: &KvEntry) -> EcKvSnapshot {
        let graph = KvIdentityGraph::in_memory("coord");
        graph.create(EC_ID, entry).await.expect("should seed");
        graph.load_snapshot(EC_ID).await
    }

    fn retry_navigation(
        coordinator: &ProviderCoordinator<EchoProvider>,
        transport: &OutboundLookupTransport,
        clock: &TestClock,
        snapshot: &EcKvSnapshot,
        now: UnixSeconds,
    ) -> LookupResults {
        let context = LookupContext {
            ec_id: EC_ID,
            snapshot,
            minted_entry: None,
            cookies: RequestCookies::new(""),
            consent: &granting(),
            client: ClientSignals {
                ip: None,
                user_agent: None,
                referer: None,
                accept_language: None,
            },
            publisher_domain: "www.example.com",
            rate_limiter: &Limiter(false),
            now,
        };
        clock.drive(async {
            let pending = coordinator.dispatch(transport, &context).await;
            coordinator.collect(transport, pending).await
        })
    }

    fn assert_retry_suppression(script: ScriptedReply, expected: LookupStatus, seconds: u64) {
        // Arrange: use the same fake clock and outbound client as the transport tests.
        let clock = TestClock::new();
        let started = clock.monotonic_clock().now();
        let client = ScriptedHttpClient::new(&clock);
        client.respond_to(
            http::Method::GET,
            "https://ids.example.com/lookup?due=1",
            script,
        );
        client.respond_to(
            http::Method::GET,
            "https://ids.example.com/lookup?due=1",
            ScriptedReply::status(http::StatusCode::OK).body(&b"p-1"[..]),
        );
        let transport = OutboundLookupTransport::new(&client.http_client());
        let coordinator = coordinator("");
        let graph = KvIdentityGraph::in_memory("retry");
        let initial = live_row();
        clock
            .drive(graph.create(EC_ID, initial.entry_for(EC_ID).expect("should hold a row")))
            .expect("should seed row");
        let snapshot = clock.drive(graph.load_snapshot(EC_ID));
        let now = UnixSeconds::new(1000);

        // Act: collect and persist the first navigation's lookup.
        let results = retry_navigation(&coordinator, &transport, &clock, &snapshot, now);
        assert_eq!(
            only_status(&results),
            expected,
            "should exercise the intended outcome"
        );
        let change = plan_write(&WritePlanInput {
            ec_id: EC_ID,
            snapshot: &snapshot,
            new_entry: None,
            browser_ingest: &[],
            lookups: &results,
            registry: &partners(),
            now,
            consent_refresh: None,
        })
        .expect("should persist retry-after even without any IDs");
        let permit = NavigationPermit::for_test()
            .confirm(http::StatusCode::OK)
            .expect("should permit a document write");
        let entry = clock
            .drive(graph.commit_page_load(permit, EC_ID, change))
            .expect("should persist the retry-after");
        let json = serde_json::to_value(&entry).expect("should serialize row");
        assert_eq!(
            json["retry_after"]["example-provider"],
            1000 + seconds,
            "should use the approved duration for this outcome"
        );
        let snapshot = clock.drive(graph.load_snapshot(EC_ID));

        // Assert: even the last second before expiry makes no vendor call or write.
        let elapsed = clock
            .monotonic_clock()
            .now()
            .saturating_duration_since(started);
        clock.advance(Duration::from_secs(seconds - 1).saturating_sub(elapsed));
        let skipped = retry_navigation(
            &coordinator,
            &transport,
            &clock,
            &snapshot,
            UnixSeconds::new(1000 + seconds - 1),
        );
        assert_eq!(
            only_status(&skipped).metric_name(),
            "skipped_retry_after",
            "should distinguish backoff from healthy stored IDs"
        );
        assert_eq!(
            only_status(&skipped),
            LookupStatus::Skipped(SkipReason::RetryPending),
            "should suppress the next navigation while retry-after is live"
        );
        assert_eq!(
            client.requests().len(),
            1,
            "should make only the first vendor call"
        );
        assert!(
            plan_write(&WritePlanInput {
                ec_id: EC_ID,
                snapshot: &snapshot,
                new_entry: None,
                browser_ingest: &[],
                lookups: &skipped,
                registry: &partners(),
                now: UnixSeconds::new(1000 + seconds - 1),
                consent_refresh: None,
            })
            .is_none(),
            "should not renew retry-after from a cached skip"
        );

        // Act: at the exact deadline the source is due and the provider succeeds.
        clock.advance(Duration::from_secs(1));
        let found = retry_navigation(
            &coordinator,
            &transport,
            &clock,
            &snapshot,
            UnixSeconds::new(1000 + seconds),
        );
        assert!(
            matches!(only_status(&found), LookupStatus::Found { .. }),
            "should call the provider again at expiry"
        );
        assert_eq!(client.requests().len(), 2, "should call again after expiry");
        // Plan a second before the deadline, so pruning cannot drop it and
        // only the success can clear it.
        let Some(RowChange::Update { entry, .. }) = plan_write(&WritePlanInput {
            ec_id: EC_ID,
            snapshot: &snapshot,
            new_entry: None,
            browser_ingest: &[],
            lookups: &found,
            registry: &partners(),
            now: UnixSeconds::new(1000 + seconds - 1),
            consent_refresh: None,
        }) else {
            panic!("should plan the successful update")
        };
        assert_eq!(
            entry.ids["ids.example.com"].uid, "p-1",
            "should keep the successful result"
        );
        assert!(
            serde_json::to_value(entry)
                .expect("should serialize")
                .get("retry_after")
                .is_none(),
            "should clear retry-after after success"
        );
    }

    #[test]
    fn no_match_retry_after_suppresses_404_until_expiry() {
        assert_retry_suppression(
            ScriptedReply::status(http::StatusCode::NOT_FOUND),
            LookupStatus::NoMatch,
            60 * 60,
        );
    }

    #[test]
    fn error_retry_after_suppresses_http_transport_and_parse_failures_until_expiry() {
        assert_retry_suppression(
            ScriptedReply::status(http::StatusCode::BAD_GATEWAY),
            LookupStatus::HttpError(http::StatusCode::BAD_GATEWAY),
            5 * 60,
        );
        assert_retry_suppression(
            ScriptedReply::error(EdgeError::bad_request("example failure")),
            LookupStatus::TransportFailed,
            5 * 60,
        );
        assert_retry_suppression(
            ScriptedReply::status(http::StatusCode::OK).body(&b"\xff"[..]),
            LookupStatus::InvalidResponse,
            5 * 60,
        );
    }

    #[test]
    fn timeout_retry_after_suppresses_the_provider_until_expiry() {
        assert_retry_suppression(
            ScriptedReply::status(http::StatusCode::OK).after(Duration::from_secs(1)),
            LookupStatus::Timeout,
            5 * 60,
        );
    }

    #[tokio::test]
    async fn retry_after_suppresses_a_due_refresh_only_for_its_provider() {
        let coordinator = coordinator("");
        let mut snapshot = snapshot_holding(refreshable_record(900)).await;
        let EcKvSnapshot::Present { entry, .. } = &mut snapshot else {
            panic!("should hold a row");
        };
        // An unrelated provider's backoff must not suppress this refresh.
        entry
            .retry_after
            .insert(ProviderId::new("other-provider"), 2000);
        let transport = CannedTransport::new(ok_reply);
        assert!(
            matches!(
                only_status(&run(&coordinator, &transport, &snapshot, &granting()).await),
                LookupStatus::Found { .. }
            ),
            "should refresh despite another provider's retry"
        );
        let EcKvSnapshot::Present { entry, .. } = &mut snapshot else {
            panic!("should hold a row");
        };
        entry
            .retry_after
            .insert(ProviderId::new("example-provider"), 1001);
        let results = run(&coordinator, &transport, &snapshot, &granting()).await;
        assert_eq!(
            only_status(&results),
            LookupStatus::Skipped(SkipReason::RetryPending),
            "should suppress even a refresh-due live UID"
        );
        assert_eq!(
            transport.sent.borrow().len(),
            1,
            "should send only the unblocked refresh"
        );
    }

    #[test]
    fn after_response_retry_after_suppresses_the_next_navigation() {
        let clock = TestClock::new();
        let client = ScriptedHttpClient::new(&clock);
        client.respond_to(
            http::Method::GET,
            "https://ids.example.com/lookup?due=1",
            ScriptedReply::status(http::StatusCode::NOT_FOUND),
        );
        let transport = OutboundLookupTransport::new(&client.http_client());
        let coordinator = coordinator("");
        let graph = KvIdentityGraph::in_memory("after-response-retry-navigation");
        let initial = live_row();
        clock
            .drive(graph.create(EC_ID, initial.entry_for(EC_ID).expect("should hold row")))
            .expect("should seed row");
        let snapshot = clock.drive(graph.load_snapshot(EC_ID));
        let now = UnixSeconds::new(current_timestamp());
        let results = retry_navigation(&coordinator, &transport, &clock, &snapshot, now);
        assert_eq!(
            only_status(&results),
            LookupStatus::NoMatch,
            "should exercise a real miss"
        );
        let outcome = clock.drive(commit_after_response_lookups(
            &graph,
            AfterResponseWrite::for_test(),
            &partners(),
            EC_ID,
            &results,
        ));
        assert_eq!(
            outcome,
            AfterResponseOutcome::Written,
            "should persist retry memory in the follow-up write"
        );
        let snapshot = clock.drive(graph.load_snapshot(EC_ID));
        let results = retry_navigation(&coordinator, &transport, &clock, &snapshot, now);
        assert_eq!(
            only_status(&results),
            LookupStatus::Skipped(SkipReason::RetryPending),
            "should suppress a later navigation after an after-response miss"
        );
        assert_eq!(
            client.requests().len(),
            1,
            "should make one vendor call across both navigations"
        );
    }

    #[tokio::test]
    async fn due_source_is_looked_up_and_validated() {
        let coordinator = coordinator("");
        let transport = CannedTransport::new(ok_reply);

        let results = run(&coordinator, &transport, &live_row(), &granting()).await;

        let lookup = results.iter().next().expect("should report the provider");
        assert!(
            matches!(lookup.status, LookupStatus::Found { kept: 1, .. }),
            "should keep one UID"
        );
        assert_eq!(
            lookup.entries[0].1[0].uids()[0]
                .owner()
                .map(ProviderId::as_str),
            Some("example-provider"),
            "should record the owner"
        );
        assert_eq!(transport.sent.borrow().len(), 1, "should send one request");
    }

    #[tokio::test]
    async fn ec_without_a_row_is_not_sent_to_vendors() {
        // Arrange: a well-formed `ts-ec` cookie whose row does not exist.
        let coordinator = coordinator("");
        let transport = CannedTransport::new(ok_reply);

        // Act
        let results = run(&coordinator, &transport, &missing(), &granting()).await;

        // Assert
        assert_eq!(
            results
                .iter()
                .next()
                .expect("should report the provider")
                .status,
            LookupStatus::Skipped(SkipReason::NoRow),
            "should skip a provider for an EC with no row"
        );
        assert!(transport.sent.borrow().is_empty(), "should send nothing");
    }

    /// An echo provider whose request does not carry the EC ID.
    struct NoEcIdProvider(EchoProvider);

    impl IdentityProvider for NoEcIdProvider {
        fn capabilities(&self) -> &ProviderCapabilities {
            self.0.capabilities()
        }

        fn build_request(
            &self,
            lookup: &LookupInput<'_>,
        ) -> Result<ProviderRequest, Report<ProviderError>> {
            self.0.build_request(lookup)
        }

        fn parse_response<'body>(
            &self,
            response: ProviderResponse<'body>,
        ) -> Result<LookupOutcome<'body>, Report<ProviderError>> {
            self.0.parse_response(response)
        }

        fn sends_ec_id(&self) -> bool {
            false
        }
    }

    /// The pending row of an EC minted on this navigation.
    fn minted_entry(consent_ok: bool) -> KvEntry {
        let mut entry = KvEntry::tombstone(1000);
        entry.consent.ok = consent_ok;
        entry
    }

    async fn run_minted<P: IdentityProvider>(
        coordinator: &ProviderCoordinator<P>,
        transport: &CannedTransport,
        minted: &KvEntry,
    ) -> LookupResults {
        let snapshot = missing();
        let consent = granting();
        let limiter = Limiter(false);
        let context = LookupContext {
            ec_id: EC_ID,
            snapshot: &snapshot,
            minted_entry: Some(minted),
            cookies: RequestCookies::new(""),
            consent: &consent,
            client: ClientSignals {
                ip: None,
                user_agent: None,
                referer: None,
                accept_language: None,
            },
            publisher_domain: "www.example.com",
            rate_limiter: &limiter,
            now: UnixSeconds::new(1000),
        };
        let pending = coordinator.dispatch(transport, &context).await;
        coordinator.collect(transport, pending).await
    }

    fn no_ec_id_coordinator() -> ProviderCoordinator<NoEcIdProvider> {
        ProviderCoordinator::new(
            vec![RegisteredProvider::new(
                provider_config(""),
                NoEcIdProvider(echo_provider(SourceInput::Anonymous)),
            )],
            partners(),
            Duration::from_millis(200),
        )
        .expect("should build coordinator")
    }

    #[tokio::test]
    async fn minted_ec_dispatch_checks_row_consent_and_disclosure() {
        for (case, sends_ec, consent, skip, sent) in [
            ("EC-free lookup with consent", false, true, None, 1),
            (
                "EC-bearing lookup with consent",
                true,
                true,
                Some(SkipReason::NoRow),
                0,
            ),
            (
                "EC-free lookup without consent",
                false,
                false,
                Some(SkipReason::Consent),
                0,
            ),
        ] {
            let transport = CannedTransport::new(ok_reply);
            let entry = minted_entry(consent);

            let results = if sends_ec {
                run_minted(&coordinator(""), &transport, &entry).await
            } else {
                run_minted(&no_ec_id_coordinator(), &transport, &entry).await
            };

            let status = only_status(&results);
            if let Some(skip) = skip {
                assert_eq!(status, LookupStatus::Skipped(skip), "{case}: should skip");
            } else {
                assert!(
                    matches!(status, LookupStatus::Found { kept: 1, .. }),
                    "{case}: should keep one UID"
                );
            }
            assert_eq!(
                transport.sent.borrow().len(),
                sent,
                "{case}: should send only permitted requests"
            );
        }
    }

    /// A record holding `id` as validation stores a UID with no stated
    /// expiry at time 1000.
    fn provider_record(id: &str) -> KvPartnerId {
        let uid = KvUid::new(
            UidValue::try_from(id).expect("should build uid"),
            AgentType::try_from(3).expect("should build atype"),
            None,
            Some(ProviderId::new("example-provider")),
            Expiry::At(UnixSeconds::new(1000 + MAX_EXPIRY_SECS)),
        );
        KvPartnerId::from_eids(
            vec![KvEid::new(EidFields::default(), vec![uid])],
            UnixSeconds::new(1000),
        )
        .expect("should build provider record")
    }

    #[tokio::test]
    async fn browser_fallback_does_not_satisfy_provider_refresh() {
        let coordinator = coordinator("");
        for (case, id, due) in [
            ("browser fallback", KvPartnerId::single("fallback"), true),
            ("live provider UID", provider_record("p-1"), false),
        ] {
            let transport = CannedTransport::new(ok_reply);
            let mut entry = KvEntry::tombstone(1000);
            entry.consent.ok = true;
            entry.ids.insert("ids.example.com".to_owned(), id);

            let results = run(
                &coordinator,
                &transport,
                &seeded_snapshot(&entry).await,
                &granting(),
            )
            .await;

            let status = only_status(&results);
            if due {
                assert!(
                    matches!(status, LookupStatus::Found { .. }),
                    "{case}: should refresh"
                );
            } else {
                assert_eq!(
                    status,
                    LookupStatus::Skipped(SkipReason::NotDue),
                    "{case}: should skip"
                );
            }
            assert_eq!(
                transport.sent.borrow().len(),
                usize::from(due),
                "{case}: should send only when due"
            );
        }
    }

    fn pull_sync_pair(max: Option<NonZeroUsize>) -> ProviderCoordinator<EchoProvider> {
        let sources = ["a.example.com", "b.example.com"];
        let partners: Vec<EcPartner> = sources
            .iter()
            .map(|source| {
                serde_json::from_value(serde_json::json!({
                    "name": source, "source_domain": source
                }))
                .expect("should build partner")
            })
            .collect();
        let registered = sources
            .iter()
            .map(|source| {
                let config: IdentityProviderConfig = toml::from_str(&format!(
                    "id = \"pull-sync:{source}\"\nkind = \"{PULL_SYNC_KIND}\"\nendpoint = \"https://ids.example.com/lookup\"\nallowed_domains = [\"ids.example.com\"]\nsources = [\"{source}\"]"
                ))
                .expect("should parse config");
                let mut provider = echo_provider(SourceInput::Anonymous);
                provider.0.sources = Box::new([SourceCapability {
                    source: SourceDomain::try_from(*source).expect("should parse"),
                    input: SourceInput::Anonymous,
                }]);
                RegisteredProvider::new(config, provider)
            })
            .collect();
        ProviderCoordinator::new(
            registered,
            Arc::new(PartnerRegistry::from_config(&partners).expect("should build registry")),
            Duration::from_millis(200),
        )
        .expect("should build coordinator")
        .with_pull_sync_concurrency(max)
    }

    #[test]
    fn any_due_is_false_only_when_every_source_is_held_or_in_backoff() {
        let coordinator = pull_sync_pair(None);
        let now = UnixSeconds::new(1000);
        let mut entry = KvEntry::tombstone(1000);
        entry.consent.ok = true;
        entry
            .ids
            .insert("a.example.com".to_owned(), KvPartnerId::single("held-a"));

        assert!(
            coordinator.any_due(None, now),
            "should count every source as due without a known row"
        );
        assert!(
            coordinator.any_due(Some(&entry), now),
            "should report the source that is still missing"
        );
        entry
            .retry_after
            .insert(ProviderId::new("pull-sync:b.example.com"), 2000);
        assert!(
            !coordinator.any_due(Some(&entry), now),
            "should report nothing due while the missing source's provider is in backoff"
        );
        assert!(
            coordinator.any_due(Some(&entry), UnixSeconds::new(2000)),
            "should report the missing source again at its retry deadline"
        );
        entry.retry_after.clear();
        entry
            .ids
            .insert("b.example.com".to_owned(), KvPartnerId::single("held-b"));
        assert!(
            !coordinator.any_due(Some(&entry), now),
            "should report nothing due once every pull-sync source is held"
        );
    }

    #[tokio::test]
    async fn pull_sync_applies_optional_cap_and_rotates_first_slot() {
        for (case, cap, count) in [
            ("one slot", NonZeroUsize::new(1), 1),
            ("unlimited", None, 2),
        ] {
            let coordinator = pull_sync_pair(cap);
            let transport = CannedTransport::new(not_found_reply);

            let results = run(&coordinator, &transport, &live_row(), &granting()).await;

            assert_eq!(
                transport.sent.borrow().len(),
                count,
                "{case}: should send up to the configured cap"
            );
            if cap.is_some() {
                let statuses: Vec<_> = results.iter().map(|lookup| lookup.status).collect();
                assert_eq!(
                    statuses[1],
                    LookupStatus::Skipped(SkipReason::ConcurrencyCap),
                    "{case}: should skip the second lookup"
                );
                assert_eq!(
                    statuses[1].metric_name(),
                    "skipped_concurrency_cap",
                    "{case}: should distinguish cap from rate limit"
                );
                let first = coordinator.dispatch_order(UnixSeconds::new(0));
                let next = coordinator.dispatch_order(UnixSeconds::new(3600));
                assert_ne!(
                    first.first(),
                    next.first(),
                    "{case}: should rotate the first slot by hour"
                );
                let mut sorted = next;
                sorted.sort_unstable();
                assert_eq!(
                    sorted,
                    vec![0, 1],
                    "{case}: should keep both providers eligible for ordering"
                );
            }
        }
    }

    #[tokio::test]
    async fn pull_sync_holds_ownerless_uids_without_repulling() {
        let coordinator = pull_sync_pair(None);
        let transport = CannedTransport::new(not_found_reply);
        let mut entry = KvEntry::tombstone(1000);
        entry.consent.ok = true;
        entry
            .ids
            .insert("a.example.com".to_owned(), KvPartnerId::single("legacy"));
        let snapshot = seeded_snapshot(&entry).await;

        for _ in 0..2 {
            run(&coordinator, &transport, &snapshot, &granting()).await;
        }

        assert_eq!(
            transport.sent.borrow().len(),
            2,
            "should look up only the empty source, once per navigation, after a no-match"
        );
        assert!(
            transport
                .sent
                .borrow()
                .iter()
                .all(|url| url.ends_with("due=1")),
            "should never include the ownerless source"
        );
    }

    #[tokio::test]
    async fn pull_sync_drops_oversized_uid() {
        let coordinator = single_pull_sync_coordinator();
        let transport = CannedTransport::new(|| {
            Ok(TransportResponse {
                status: http::StatusCode::OK,
                headers: http::HeaderMap::new(),
                body: bytes::Bytes::from(
                    "x".repeat(crate::ec::kv_types::MAX_STORED_UID_LENGTH + 1),
                ),
            })
        });

        let results = run(&coordinator, &transport, &live_row(), &granting()).await;

        let lookup = results.iter().next().expect("should report the provider");
        assert_eq!(
            lookup.status,
            LookupStatus::NoMatch,
            "should treat a pull with only an oversized UID as no match"
        );
        assert!(lookup.entries.is_empty(), "should store no oversized UID");
    }

    fn single_pull_sync_coordinator() -> ProviderCoordinator<EchoProvider> {
        let config: IdentityProviderConfig = toml::from_str(&format!(
            "id = \"pull-sync:ids.example.com\"\nkind = \"{PULL_SYNC_KIND}\"\nendpoint = \"https://ids.example.com/lookup\"\nallowed_domains = [\"ids.example.com\"]\nsources = [\"ids.example.com\"]"
        ))
        .expect("should parse config");
        coordinator_with(RegisteredProvider::new(
            config,
            echo_provider(SourceInput::Anonymous),
        ))
    }

    #[tokio::test]
    async fn unspecified_pull_sync_uid_is_due_again_at_its_bounded_expiry() {
        // Arrange: the partner returns a UID with no expiry at time 1000.
        let coordinator = single_pull_sync_coordinator();
        let transport = CannedTransport::new(ok_reply);
        let results = run(&coordinator, &transport, &live_row(), &granting()).await;
        let (_, eids) = results
            .iter()
            .next()
            .and_then(|lookup| lookup.entries.first().cloned())
            .expect("should return the pulled UID");
        let mut entry = KvEntry::tombstone(1000);
        entry.consent.ok = true;
        entry.ids.insert(
            "ids.example.com".to_owned(),
            KvPartnerId::from_eids(eids, UnixSeconds::new(1000)).expect("should hold the UID"),
        );
        let deadline = 1000 + 30 * 24 * 60 * 60;

        // Act
        let due_before = coordinator.any_due(Some(&entry), UnixSeconds::new(deadline - 1));
        let due_at = coordinator.any_due(Some(&entry), UnixSeconds::new(deadline));

        // Assert
        assert!(
            !due_before,
            "should hold the pulled UID until the 30-day bound"
        );
        assert!(due_at, "should pull the source again once the bound passes");
    }

    #[tokio::test]
    async fn pull_uid_reserve_covers_the_longest_pulled_uid() {
        // Arrange
        let coordinator = single_pull_sync_coordinator();
        let reserve = coordinator.providers[0]
            .policy
            .pull_uid_reserve
            .expect("should reserve room for a pull-sync partner");
        let transport = CannedTransport::new(|| {
            Ok(TransportResponse {
                status: http::StatusCode::OK,
                headers: http::HeaderMap::new(),
                body: bytes::Bytes::from("x".repeat(MAX_UID_LENGTH)),
            })
        });

        // Act
        let results = run(&coordinator, &transport, &live_row(), &granting()).await;

        // Assert
        let lookup = results.iter().next().expect("should report the provider");
        let (source, eids) = lookup
            .entries
            .first()
            .cloned()
            .expect("should return the pulled UID");
        let record =
            KvPartnerId::from_eids(eids, UnixSeconds::new(1000)).expect("should hold a live UID");
        assert!(
            member_len(source.as_str(), &record) <= reserve,
            "should reserve at least the bytes the longest pulled UID adds to the row"
        );
    }

    #[tokio::test]
    async fn pull_sync_capacity_checks_distinguish_full_expired_and_legacy_rows() {
        let coordinator = single_pull_sync_coordinator();
        let reserve = coordinator.providers[0]
            .policy
            .pull_uid_reserve
            .expect("should reserve room for a pull-sync partner");
        let mut entry = KvEntry::tombstone(1000);
        entry.consent.ok = true;
        let mut filler = 0;
        while serialized_len(&entry) + reserve <= MAX_ENTRY_BYTES {
            entry.ids.insert(
                format!("filler-{filler}.example.com"),
                KvPartnerId::single("f".repeat(256)),
            );
            filler += 1;
        }
        assert!(
            serialized_len(&entry) <= MAX_ENTRY_BYTES,
            "should build a row within the size cap"
        );

        let expired = full_row(Expiry::At(UnixSeconds::new(500)), reserve, false);
        let legacy = full_row(Expiry::Never, reserve, true);
        assert!(
            serialized_len(&expired) + reserve > MAX_ENTRY_BYTES,
            "expired row should be full before pruning"
        );
        assert!(
            serialized_len(&legacy) > MAX_ENTRY_BYTES,
            "pre-cap row should already be over the limit"
        );

        for (case, entry, over_cap, runs, eligible) in [
            ("row full of live UIDs", entry, false, 2, false),
            ("expired UIDs make room", expired, false, 1, true),
            ("legacy over-cap row", legacy, true, 1, true),
        ] {
            let snapshot = if over_cap {
                EcKvSnapshot::Present {
                    ec_id: EC_ID.to_owned(),
                    entry: Box::new(entry.clone()),
                    generation: Some(1),
                }
            } else {
                seeded_snapshot(&entry).await
            };
            let transport = CannedTransport::new(ok_reply);
            for navigation in 0..runs {
                let results = run(&coordinator, &transport, &snapshot, &granting()).await;
                let status = only_status(&results);
                if eligible {
                    assert!(
                        matches!(status, LookupStatus::Found { kept: 1, .. }),
                        "{case}/{navigation}: should retain pulled UID"
                    );
                } else {
                    assert_eq!(
                        status,
                        LookupStatus::Skipped(SkipReason::NotDue),
                        "{case}/{navigation}: should not recall full row"
                    );
                }
            }
            assert_eq!(
                transport.sent.borrow().len(),
                if eligible { runs } else { 0 },
                "{case}: should send only eligible lookups"
            );
            if !over_cap {
                assert_eq!(
                    coordinator.any_due(Some(&entry), UnixSeconds::new(1000)),
                    eligible,
                    "{case}: caller should skip only a full live row"
                );
            }
        }
    }

    /// A consented row filled with `filler` records until one more pulled
    /// UID would pass the cap, or, with `over_cap`, past the cap itself.
    fn full_row(filler_expiry: Expiry, reserve: usize, over_cap: bool) -> KvEntry {
        let mut entry = KvEntry::tombstone(1000);
        entry.consent.ok = true;
        let limit = if over_cap {
            MAX_ENTRY_BYTES
        } else {
            MAX_ENTRY_BYTES - reserve
        };
        let mut filler = 0;
        while serialized_len(&entry) <= limit {
            let uid = UidValue::try_from("f".repeat(256)).expect("should accept the filler UID");
            let stored = KvUid::new(
                uid,
                AgentType::try_from(1).expect("should accept the agent type"),
                None,
                None,
                filler_expiry,
            );
            let record = KvPartnerId::from_eids(
                vec![KvEid::new(EidFields::default(), vec![stored])],
                UnixSeconds::new(0),
            )
            .expect("should hold a live filler UID");
            entry
                .ids
                .insert(format!("filler-{filler}.example.com"), record);
            filler += 1;
        }
        if !over_cap {
            let last = format!("filler-{}.example.com", filler - 1);
            entry.ids.remove(&last);
            while serialized_len(&entry) + reserve <= MAX_ENTRY_BYTES {
                entry.ids.insert(
                    format!("pad-{filler}.example.com"),
                    KvPartnerId::single("p"),
                );
                filler += 1;
            }
        }
        entry
    }

    #[test]
    fn has_room_for_pull_counts_the_first_ids_member() {
        // Arrange
        let source = SourceDomain::try_from("ids.example.com").expect("should parse source");
        let reserve = pull_uid_reserve(&ProviderId::new("pull-sync:ids.example.com"), &source);
        let mut entry = KvEntry::tombstone(1000);
        entry.consent.ok = true;
        let uid = UidValue::try_from("x".repeat(MAX_UID_LENGTH)).expect("should accept the UID");
        let stored = KvUid::new(
            uid,
            AgentType::try_from(i32::MAX).expect("should accept the agent type"),
            None,
            Some(ProviderId::new("pull-sync:ids.example.com")),
            Expiry::At(UnixSeconds::new(u64::MAX)),
        );
        let record = KvPartnerId::from_eids(
            vec![KvEid::new(EidFields::default(), vec![stored])],
            UnixSeconds::new(0),
        )
        .expect("should hold a live UID");
        let mut filled = entry.clone();
        filled.ids.insert(source.as_str().to_owned(), record);

        // Act
        let added = serialized_len(&filled) - serialized_len(&entry);

        // Assert
        assert_eq!(
            added,
            reserve + FIRST_IDS_MEMBER_BYTES,
            "should count the bytes the first ids member adds"
        );
        let mut padded = entry;
        let pad = MAX_ENTRY_BYTES - reserve - serialized_len(&padded);
        padded.geo.country.push_str(&"d".repeat(pad));
        assert_eq!(
            serialized_len(&padded) + reserve,
            MAX_ENTRY_BYTES,
            "should leave exactly the reserve free"
        );
        assert!(
            !has_room_for_pull(&padded, source.as_str(), reserve),
            "should reject a row with exactly the reserve and an empty ids map"
        );
    }

    /// A pull-sync coordinator whose partner's default `atype` is the widest
    /// the reserve allows for, so a pulled 512-byte UID fills the reserve
    /// exactly.
    fn widest_pull_sync_coordinator() -> ProviderCoordinator<EchoProvider> {
        let config: IdentityProviderConfig = toml::from_str(&format!(
            "id = \"pull-sync:ids.example.com\"\nkind = \"{PULL_SYNC_KIND}\"\nendpoint = \"https://ids.example.com/lookup\"\nallowed_domains = [\"ids.example.com\"]\nsources = [\"ids.example.com\"]"
        ))
        .expect("should parse config");
        let partner: EcPartner = serde_json::from_value(serde_json::json!({
            "name": "ids", "source_domain": "ids.example.com", "bidstream_enabled": true,
            "openrtb_atype": i32::MAX
        }))
        .expect("should build partner");
        ProviderCoordinator::new(
            vec![RegisteredProvider::new(
                config,
                echo_provider(SourceInput::Anonymous),
            )],
            Arc::new(PartnerRegistry::from_config(&[partner]).expect("should build registry")),
            Duration::from_millis(200),
        )
        .expect("should build coordinator")
    }

    /// A consented row with exactly `free` bytes left under the cap, holding
    /// one other partner's record when `with_other`.
    fn row_with_free_bytes(free: usize, with_other: bool) -> KvEntry {
        let mut entry = KvEntry::tombstone(1000);
        entry.consent.ok = true;
        if with_other {
            entry
                .ids
                .insert("other.example.com".to_owned(), KvPartnerId::single("o"));
        }
        let pad = MAX_ENTRY_BYTES - free - serialized_len(&entry);
        entry.geo.country.push_str(&"d".repeat(pad));
        entry
    }

    #[tokio::test]
    async fn pull_gate_agrees_with_the_planner_at_the_reserve_boundary() {
        // Arrange
        let coordinator = widest_pull_sync_coordinator();
        let reserve = coordinator.providers[0]
            .policy
            .pull_uid_reserve
            .expect("should reserve room for a pull-sync partner");
        let cases = [
            ("exact reserve", reserve, true, true),
            ("one byte short", reserve - 1, true, false),
            (
                "exact reserve, first ids member",
                reserve + FIRST_IDS_MEMBER_BYTES,
                false,
                true,
            ),
            (
                "one byte short, first ids member",
                reserve + FIRST_IDS_MEMBER_BYTES - 1,
                false,
                false,
            ),
        ];
        for (label, free, with_other, pulls) in cases {
            let snapshot = seeded_snapshot(&row_with_free_bytes(free, with_other)).await;
            let transport = CannedTransport::new(|| {
                Ok(TransportResponse {
                    status: http::StatusCode::OK,
                    headers: http::HeaderMap::new(),
                    body: bytes::Bytes::from("x".repeat(MAX_UID_LENGTH)),
                })
            });

            // Act
            let results = run(&coordinator, &transport, &snapshot, &granting()).await;
            let change = planned_change(&snapshot, &results);

            // Assert
            if pulls {
                assert_eq!(transport.sent.borrow().len(), 1, "should pull with {label}");
                let Some(crate::ec::page_load::RowChange::Update { entry, .. }) = change else {
                    panic!("should plan an update with {label}, got {change:?}");
                };
                assert_eq!(
                    entry
                        .ids
                        .get("ids.example.com")
                        .map(|record| record.uid.len()),
                    Some(MAX_UID_LENGTH),
                    "should keep the pulled UID with {label}"
                );
                assert!(
                    serialized_len(&entry) <= MAX_ENTRY_BYTES,
                    "should keep the row within the cap with {label}"
                );
            } else {
                assert!(
                    transport.sent.borrow().is_empty(),
                    "should not pull with {label}"
                );
                assert_eq!(
                    only_status(&results),
                    LookupStatus::Skipped(SkipReason::NotDue),
                    "should report the source as not due with {label}"
                );
            }
        }
    }

    #[tokio::test]
    async fn another_providers_deadline_never_takes_a_pulled_uids_room() {
        // Arrange: exactly the reserve is free once another provider's
        // deadline, which yields to any UID, is set aside.
        let coordinator = widest_pull_sync_coordinator();
        let reserve = coordinator.providers[0]
            .policy
            .pull_uid_reserve
            .expect("should reserve room for a pull-sync partner");
        let mut entry = row_with_free_bytes(reserve, true);
        let provider = ProviderId::new("other-provider");
        entry.retry_after.insert(provider.clone(), 6000);
        assert!(
            serialized_len(&entry) + reserve > MAX_ENTRY_BYTES,
            "should leave less than the reserve beside the deadline"
        );
        let snapshot = seeded_snapshot(&entry).await;
        let transport = CannedTransport::new(|| {
            Ok(TransportResponse {
                status: http::StatusCode::OK,
                headers: http::HeaderMap::new(),
                body: bytes::Bytes::from("x".repeat(MAX_UID_LENGTH)),
            })
        });

        // Act
        let due = coordinator.any_due(Some(&entry), UnixSeconds::new(1000));
        let results = run(&coordinator, &transport, &snapshot, &granting()).await;
        let change = planned_change(&snapshot, &results);

        // Assert
        assert!(due, "should not let the caller skip the row read");
        assert_eq!(transport.sent.borrow().len(), 1, "should pull the source");
        let Some(crate::ec::page_load::RowChange::Update { entry, .. }) = change else {
            panic!("should plan an update, got {change:?}");
        };
        assert_eq!(
            entry
                .ids
                .get("ids.example.com")
                .map(|record| record.uid.len()),
            Some(MAX_UID_LENGTH),
            "should keep the pulled UID"
        );
        assert!(
            !entry.retry_after.contains_key(&provider),
            "should drop the deadline that no longer fits beside the pulled UID"
        );
        assert!(
            serialized_len(&entry) <= MAX_ENTRY_BYTES,
            "should keep the row within the cap"
        );
    }

    #[tokio::test]
    async fn missing_consent_or_unavailable_rows_skip_lookups() {
        let coordinator = coordinator("");
        let granted_row = {
            let mut entry = KvEntry::tombstone(1000);
            entry.consent.ok = true;
            seeded_snapshot(&entry).await
        };
        let tombstone = seeded_snapshot(&KvEntry::tombstone(1000)).await;
        let cases = [
            (
                "GPC opt-out in a US state",
                granted_row.clone(),
                SkipReason::Consent,
                ConsentContext {
                    jurisdiction: Jurisdiction::UsState("CA".to_owned()),
                    gpc: true,
                    ..Default::default()
                },
            ),
            (
                "unknown jurisdiction",
                granted_row.clone(),
                SkipReason::Consent,
                ConsentContext {
                    jurisdiction: Jurisdiction::Unknown,
                    ..Default::default()
                },
            ),
            (
                "GDPR without a TC string",
                granted_row.clone(),
                SkipReason::Consent,
                ConsentContext {
                    jurisdiction: Jurisdiction::Gdpr,
                    ..Default::default()
                },
            ),
            ("tombstone", tombstone, SkipReason::Consent, granting()),
            (
                "failed read",
                EcKvSnapshot::Failed {
                    ec_id: EC_ID.to_owned(),
                },
                SkipReason::SnapshotUnavailable,
                granting(),
            ),
        ];

        for (label, snapshot, reason, consent) in cases {
            let transport = CannedTransport::new(ok_reply);
            let results = run(&coordinator, &transport, &snapshot, &consent).await;

            assert_eq!(
                only_status(&results),
                LookupStatus::Skipped(reason),
                "should skip for {label}"
            );
            assert!(
                transport.sent.borrow().is_empty(),
                "should send nothing for {label}"
            );
        }
    }

    fn tcf_consent(vendor_consents: Vec<u16>) -> ConsentContext {
        let mut purposes = vec![false; 24];
        purposes[0] = true;
        purposes[3] = true;
        ConsentContext {
            jurisdiction: Jurisdiction::Gdpr,
            gdpr_applies: true,
            tcf: Some(TcfConsent {
                version: 2,
                cmp_id: 1,
                cmp_version: 1,
                consent_screen: 0,
                consent_language: "EN".to_owned(),
                vendor_list_version: 1,
                tcf_policy_version: 4,
                created_ds: 0,
                last_updated_ds: 0,
                purpose_consents: purposes,
                purpose_legitimate_interests: vec![false; 24],
                vendor_consents,
                vendor_legitimate_interests: Vec::new(),
                special_feature_opt_ins: vec![false; 12],
            }),
            ..ConsentContext::default()
        }
    }

    #[tokio::test]
    async fn provider_lookup_requires_vendor_consent_only_with_tcf() {
        let coordinator = coordinator("tcf_vendor_id = 9999");
        for (case, consent, allowed) in [
            ("outside GDPR without TCF", granting(), true),
            (
                "TCF without provider vendor grant",
                tcf_consent(vec![1]),
                false,
            ),
            (
                "TCF with provider vendor grant",
                tcf_consent(vec![9999]),
                true,
            ),
        ] {
            let transport = CannedTransport::new(ok_reply);
            let results = run(&coordinator, &transport, &live_row(), &consent).await;
            let status = only_status(&results);
            if allowed {
                assert!(
                    matches!(status, LookupStatus::Found { .. }),
                    "{case}: should look up"
                );
            } else {
                assert_eq!(
                    status,
                    LookupStatus::Skipped(SkipReason::Consent),
                    "{case}: should skip for consent"
                );
            }
            assert_eq!(
                transport.sent.borrow().len(),
                usize::from(allowed),
                "{case}: should send only when allowed"
            );
        }
    }

    /// A registry whose partners for `sources` carry the given vendor IDs.
    fn partners_with_vendors(sources: &[(&str, Option<u16>)]) -> Arc<PartnerRegistry> {
        let partners: Vec<EcPartner> = sources
            .iter()
            .map(|(source, vendor)| {
                serde_json::from_value(serde_json::json!({
                    "name": source, "source_domain": source, "bidstream_enabled": true,
                    "tcf_vendor_id": vendor,
                }))
                .expect("should build partner")
            })
            .collect();
        Arc::new(PartnerRegistry::from_config(&partners).expect("should build registry"))
    }

    #[tokio::test]
    async fn a_refused_partner_vendor_skips_its_only_source_provider() {
        // Arrange: the provider sets no vendor; the partner for its only
        // source does.
        let coordinator = ProviderCoordinator::new(
            vec![RegisteredProvider::new(
                provider_config(""),
                echo_provider(SourceInput::Anonymous),
            )],
            partners_with_vendors(&[("ids.example.com", Some(9999))]),
            Duration::from_millis(200),
        )
        .expect("should build coordinator");
        let refused = CannedTransport::new(ok_reply);
        let granted = CannedTransport::new(ok_reply);

        // Act
        let refused_results = run(&coordinator, &refused, &live_row(), &tcf_consent(vec![1])).await;
        let granted_results = run(
            &coordinator,
            &granted,
            &live_row(),
            &tcf_consent(vec![9999]),
        )
        .await;

        // Assert
        assert_eq!(
            only_status(&refused_results),
            LookupStatus::Skipped(SkipReason::Consent),
            "should skip while the partner's vendor is refused"
        );
        assert!(refused.sent.borrow().is_empty(), "should send nothing");
        assert!(
            matches!(only_status(&granted_results), LookupStatus::Found { .. }),
            "should look up once the partner's vendor has consent"
        );
    }

    #[tokio::test]
    async fn a_provider_still_runs_while_one_of_its_partner_vendors_is_refused() {
        // Arrange: only the first of the provider's two sources has a
        // partner vendor, and the reader refuses it.
        let mut provider = cookie_provider(SourceInput::Anonymous, None);
        provider.0.sources = Box::new([
            SourceCapability {
                source: SourceDomain::try_from("ids.example.com").expect("should parse"),
                input: SourceInput::Anonymous,
            },
            SourceCapability {
                source: SourceDomain::try_from(SECOND_SOURCE).expect("should parse"),
                input: SourceInput::Anonymous,
            },
        ]);
        let config: IdentityProviderConfig = toml::from_str(&format!(
            "id = \"example-provider\"\nkind = \"echo\"\nendpoint = \"https://ids.example.com/lookup\"\nallowed_domains = [\"ids.example.com\"]\nsources = [\"ids.example.com\", \"{SECOND_SOURCE}\"]\n"
        ))
        .expect("should parse config");
        let coordinator = ProviderCoordinator::new(
            vec![RegisteredProvider::new(config, TwoSourceProvider(provider))],
            partners_with_vendors(&[("ids.example.com", Some(9999)), (SECOND_SOURCE, None)]),
            Duration::from_millis(200),
        )
        .expect("should build coordinator");
        let transport = CannedTransport::new(ok_reply);

        // Act
        let results = run(&coordinator, &transport, &live_row(), &tcf_consent(vec![1])).await;

        // Assert
        assert_ne!(
            only_status(&results),
            LookupStatus::Skipped(SkipReason::Consent),
            "should not skip a provider whose other source has no refused vendor"
        );
        assert!(
            !transport.sent.borrow().is_empty(),
            "should still send the lookup"
        );
    }

    /// An echo provider whose IDs are not offered where GDPR applies.
    struct OutsideGdprProvider(EchoProvider);

    impl IdentityProvider for OutsideGdprProvider {
        fn capabilities(&self) -> &ProviderCapabilities {
            self.0.capabilities()
        }

        fn build_request(
            &self,
            lookup: &LookupInput<'_>,
        ) -> Result<ProviderRequest, Report<ProviderError>> {
            self.0.build_request(lookup)
        }

        fn parse_response<'body>(
            &self,
            response: ProviderResponse<'body>,
        ) -> Result<LookupOutcome<'body>, Report<ProviderError>> {
            self.0.parse_response(response)
        }

        fn read_request_cookies<'cookie>(
            &self,
            cookies: RequestCookies<'cookie>,
        ) -> CookieRead<'cookie> {
            self.0.read_request_cookies(cookies)
        }

        fn excluded_where_gdpr_applies(&self, _source: &SourceDomain) -> bool {
            true
        }
    }

    #[tokio::test]
    async fn provider_exclusion_depends_on_region_not_tcf_alone() {
        let coordinator = ProviderCoordinator::new(
            vec![RegisteredProvider::new(
                provider_config(""),
                OutsideGdprProvider(cookie_provider(SourceInput::Anonymous, Some("vendor_id"))),
            )],
            partners(),
            Duration::from_millis(200),
        )
        .expect("should build coordinator");

        for (case, consent, allowed) in [
            ("GDPR region", tcf_consent(vec![]), false),
            ("outside GDPR with no TCF", granting(), true),
            (
                "US geo with TCF",
                ConsentContext {
                    jurisdiction: Jurisdiction::UsState("CA".to_owned()),
                    ..tcf_consent(vec![])
                },
                true,
            ),
        ] {
            let transport = CannedTransport::new(ok_reply);
            let results = run(&coordinator, &transport, &live_row(), &consent).await;
            let lookup = results.iter().next().expect("should report provider");
            if allowed {
                assert!(
                    matches!(lookup.status, LookupStatus::Found { .. }),
                    "{case}: should read available UID"
                );
            } else {
                assert_eq!(
                    lookup.status,
                    LookupStatus::Skipped(SkipReason::Region),
                    "{case}: should skip callbacks and lookup"
                );
                assert_eq!(
                    lookup.cleared,
                    [SourceDomain::try_from("ids.example.com").expect("should parse")],
                    "{case}: should remove the stored UIDs"
                );
            }
        }
    }

    #[tokio::test]
    async fn hashed_email_sources_are_skipped_for_input() {
        let coordinator = coordinator_with(RegisteredProvider::new(
            provider_config(""),
            echo_provider(SourceInput::HashedEmail),
        ));
        let transport = CannedTransport::new(ok_reply);

        let results = run(&coordinator, &transport, &live_row(), &granting()).await;

        assert_eq!(
            only_status(&results),
            LookupStatus::Skipped(SkipReason::Input),
            "should skip sources needing hashed email"
        );
    }

    /// An echo provider that reads a hashed email at `.hem` and sends the
    /// value it got as the `hem` query parameter.
    struct HashedEmailProvider(EchoProvider, Option<crate::ec::provider::HashedEmailPath>);

    impl IdentityProvider for HashedEmailProvider {
        fn capabilities(&self) -> &ProviderCapabilities {
            self.0.capabilities()
        }

        fn build_request(
            &self,
            lookup: &LookupInput<'_>,
        ) -> Result<ProviderRequest, Report<ProviderError>> {
            let mut request = self.0.build_request(lookup)?;
            request.url.query_pairs_mut().append_pair(
                "hem",
                lookup.hashed_email.map_or("none", HashedEmail::as_str),
            );
            Ok(request)
        }

        fn parse_response<'body>(
            &self,
            response: ProviderResponse<'body>,
        ) -> Result<LookupOutcome<'body>, Report<ProviderError>> {
            self.0.parse_response(response)
        }

        fn hashed_email_path(&self) -> Option<&crate::ec::provider::HashedEmailPath> {
            self.1.as_ref()
        }
    }

    fn hashed_email_provider(input: SourceInput, path: &str) -> HashedEmailProvider {
        HashedEmailProvider(
            echo_provider(input),
            Some(crate::ec::provider::HashedEmailPath::parse(path).expect("should parse the path")),
        )
    }

    fn status_source() -> HashedEmailSource {
        HashedEmailSource {
            endpoint: STATUS_URL.to_owned(),
            timeout_ms: 150,
            method: HashedEmailMethod::Get,
            body: None,
            headers: BTreeMap::new(),
            query: BTreeMap::new(),
            hash: None,
        }
    }

    /// A `POST` status call whose `x-session` header comes from the
    /// `session` cookie, as a publisher's profile endpoint may require.
    fn post_status_source() -> HashedEmailSource {
        HashedEmailSource {
            method: HashedEmailMethod::Post,
            body: Some("{}".to_owned()),
            headers: BTreeMap::from([
                (
                    "X-Session".to_owned(),
                    HashedEmailHeader::Cookie {
                        cookie: "session".to_owned(),
                    },
                ),
                (
                    "x-requested-with".to_owned(),
                    HashedEmailHeader::Value("XMLHttpRequest".to_owned()),
                ),
            ]),
            ..status_source()
        }
    }

    fn hashed_email_coordinator(input: SourceInput) -> ProviderCoordinator<HashedEmailProvider> {
        coordinator_with(RegisteredProvider::new(
            provider_config(""),
            hashed_email_provider(input, ".hem"),
        ))
        .with_hashed_email_source(Some(&status_source()))
        .expect("should accept the status endpoint")
    }

    fn status_reply() -> Result<TransportResponse, Report<TransportError>> {
        Ok(reply(
            http::StatusCode::OK,
            br#"{"hem":"h-1","other":"h-2"}"#,
        ))
    }

    fn status_without_path() -> Result<TransportResponse, Report<TransportError>> {
        Ok(reply(http::StatusCode::OK, br#"{"signed_in":false}"#))
    }

    fn status_not_json() -> Result<TransportResponse, Report<TransportError>> {
        Ok(reply(http::StatusCode::OK, b"<html>"))
    }

    fn status_unauthorized() -> Result<TransportResponse, Report<TransportError>> {
        Ok(reply(http::StatusCode::UNAUTHORIZED, br#"{"hem":"h-1"}"#))
    }

    fn status_empty_value() -> Result<TransportResponse, Report<TransportError>> {
        Ok(reply(http::StatusCode::OK, br#"{"hem":""}"#))
    }

    const LOOKUP_WITH_HEM: &str = "https://ids.example.com/lookup?due=1&hem=h-1";
    const LOOKUP_WITHOUT_HEM: &str = "https://ids.example.com/lookup?due=1&hem=none";

    #[tokio::test]
    async fn a_status_hashed_email_makes_a_hashed_email_source_due() {
        // Arrange
        let coordinator = hashed_email_coordinator(SourceInput::HashedEmail);
        let transport = CannedTransport::with_status(ok_reply, status_reply);

        // Act
        let results = run_with_cookies(
            &coordinator,
            &transport,
            &live_row(),
            &granting(),
            &Limiter(false),
            "session=s-1; other=o-1",
        )
        .await;

        // Assert
        assert!(
            matches!(only_status(&results), LookupStatus::Found { .. }),
            "should look up the source with the hashed email"
        );
        assert_eq!(
            *transport.sent.borrow(),
            vec![STATUS_URL.to_owned(), LOOKUP_WITH_HEM.to_owned()],
            "should call the status endpoint first, then look up with its value"
        );
        assert_eq!(
            *transport.status_calls.borrow(),
            vec![(
                Some("session=s-1; other=o-1".to_owned()),
                Duration::from_millis(150)
            )],
            "should forward the whole Cookie header with the status timeout"
        );
    }

    #[tokio::test]
    async fn a_path_endpoint_is_called_on_the_publisher_origin() {
        for (case, host_override, expected_host) in [
            ("own host", None, None),
            (
                "equivalent override",
                Some("status.example.com:443".to_owned()),
                None,
            ),
            (
                "other host",
                Some("www.publisher.example".to_owned()),
                Some("www.publisher.example".to_owned()),
            ),
        ] {
            // Arrange
            let publisher = Publisher {
                origin_url: "https://status.example.com".to_owned(),
                origin_host_header_override: host_override,
                ..Publisher::default()
            };
            let source = HashedEmailSource {
                endpoint: "/user".to_owned(),
                ..status_source()
            };
            let coordinator = coordinator_with(RegisteredProvider::new(
                provider_config(""),
                hashed_email_provider(SourceInput::HashedEmail, ".hem"),
            ))
            .with_publisher_origin(&publisher)
            .with_hashed_email_source(Some(&source))
            .expect("should accept a path on the publisher origin");
            let transport = CannedTransport::with_status(ok_reply, status_reply);

            // Act
            run_with_cookies(
                &coordinator,
                &transport,
                &live_row(),
                &granting(),
                &Limiter(false),
                "session=s-1",
            )
            .await;

            // Assert
            assert_eq!(
                *transport.sent.borrow(),
                vec![
                    "https://status.example.com/user".to_owned(),
                    LOOKUP_WITH_HEM.to_owned()
                ],
                "should call the path on the origin ({case})"
            );
            assert_eq!(
                *transport.status_hosts.borrow(),
                vec![expected_host],
                "should send the Host page requests send ({case})"
            );
        }
    }

    #[test]
    fn a_path_endpoint_needs_an_https_publisher_origin() {
        let with_endpoint = |endpoint: &str, origin_url: Option<&str>| {
            let coordinator = coordinator_with(RegisteredProvider::new(
                provider_config(""),
                hashed_email_provider(SourceInput::HashedEmail, ".hem"),
            ));
            let coordinator = match origin_url {
                Some(origin_url) => coordinator.with_publisher_origin(&Publisher {
                    origin_url: origin_url.to_owned(),
                    ..Publisher::default()
                }),
                None => coordinator,
            };
            coordinator.with_hashed_email_source(Some(&HashedEmailSource {
                endpoint: endpoint.to_owned(),
                ..status_source()
            }))
        };

        for (endpoint, origin_url) in [
            ("/user", None),
            ("/user", Some("http://status.example.com")),
            (
                "//other.example.com/user",
                Some("https://status.example.com"),
            ),
        ] {
            let error = with_endpoint(endpoint, origin_url)
                .err()
                .expect("should reject a path that cannot reach the https origin");
            assert!(
                format!("{error:?}").contains("ec.hashed_email.endpoint"),
                "should name the setting for {endpoint} on {origin_url:?}: {error:?}"
            );
        }
    }

    fn post_hashed_email_coordinator() -> ProviderCoordinator<HashedEmailProvider> {
        coordinator_with(RegisteredProvider::new(
            provider_config(""),
            hashed_email_provider(SourceInput::HashedEmail, ".hem"),
        ))
        .with_hashed_email_source(Some(&post_status_source()))
        .expect("should accept a POST status endpoint")
    }

    #[tokio::test]
    async fn status_call_uses_configured_method_headers_and_body() {
        for (case, coordinator, cookies, expected) in [
            (
                "GET default",
                hashed_email_coordinator(SourceInput::HashedEmail),
                "session=s-1",
                http::Method::GET,
            ),
            (
                "POST configured",
                post_hashed_email_coordinator(),
                "session=\"s-1|abc\"; other=o-1",
                http::Method::POST,
            ),
        ] {
            let transport = CannedTransport::with_status(ok_reply, status_reply);
            let results = run_with_cookies(
                &coordinator,
                &transport,
                &live_row(),
                &granting(),
                &Limiter(false),
                cookies,
            )
            .await;

            assert!(
                matches!(only_status(&results), LookupStatus::Found { .. }),
                "{case}: should look up with the hashed email"
            );
            let requests = transport.status_requests.borrow();
            let [(method, headers, body)] = requests.as_slice() else {
                panic!(
                    "{case}: should make one status call, made {}",
                    requests.len()
                );
            };
            assert_eq!(*method, expected, "{case}: should send configured method");
            if *method == http::Method::POST {
                assert_eq!(
                    body.as_ref(),
                    b"{}",
                    "{case}: should send the configured body"
                );
                let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
                assert_eq!(
                    header("x-session"),
                    Some("s-1|abc"),
                    "{case}: should send the unquoted session cookie as x-session"
                );
                assert!(
                    headers
                        .get("x-session")
                        .is_some_and(http::HeaderValue::is_sensitive),
                    "{case}: should mark the cookie value sensitive"
                );
                assert_eq!(
                    header("x-requested-with"),
                    Some("XMLHttpRequest"),
                    "{case}: should send the fixed header"
                );
                assert_eq!(
                    header("content-type"),
                    Some("application/json"),
                    "{case}: should send the body as JSON"
                );
                assert_eq!(
                    header("cookie"),
                    Some("session=\"s-1|abc\"; other=o-1"),
                    "{case}: should still forward the whole Cookie header"
                );
            } else {
                assert!(body.is_empty(), "{case}: should not send a body");
                assert!(
                    headers.get(http::header::CONTENT_TYPE).is_none(),
                    "{case}: should not send a content type without body"
                );
            }
        }
    }

    #[tokio::test]
    async fn status_call_forwards_non_ascii_cookie_octets() {
        // Arrange
        let coordinator = post_hashed_email_coordinator();
        let transport = CannedTransport::with_status(ok_reply, status_reply);
        let cookies = "session=s-ü; label=Zürich";

        // Act
        let results = run_with_cookies(
            &coordinator,
            &transport,
            &live_row(),
            &granting(),
            &Limiter(false),
            cookies,
        )
        .await;

        // Assert
        assert!(
            matches!(only_status(&results), LookupStatus::Found { .. }),
            "should look up with the hashed email"
        );
        let requests = transport.status_requests.borrow();
        let [(_, headers, _)] = requests.as_slice() else {
            panic!("should make one status call, made {}", requests.len());
        };
        assert_eq!(
            headers
                .get(http::header::COOKIE)
                .map(http::HeaderValue::as_bytes),
            Some(cookies.as_bytes()),
            "should forward the UTF-8 Cookie header octets"
        );
        assert_eq!(
            headers.get("x-session").map(http::HeaderValue::as_bytes),
            Some("s-ü".as_bytes()),
            "should send the UTF-8 session cookie value"
        );
    }

    /// A `GET` status call whose `sid` query parameter comes from the `sid`
    /// cookie, with a fixed `v` parameter, as a publisher's ad-identity
    /// endpoint may require.
    fn query_hashed_email_coordinator() -> ProviderCoordinator<HashedEmailProvider> {
        let source = HashedEmailSource {
            query: BTreeMap::from([
                (
                    "sid".to_owned(),
                    HashedEmailHeader::Cookie {
                        cookie: "sid".to_owned(),
                    },
                ),
                ("v".to_owned(), HashedEmailHeader::Value("2".to_owned())),
            ]),
            ..status_source()
        };
        coordinator_with(RegisteredProvider::new(
            provider_config(""),
            hashed_email_provider(SourceInput::HashedEmail, ".hem"),
        ))
        .with_hashed_email_source(Some(&source))
        .expect("should accept a status endpoint with query parameters")
    }

    #[tokio::test]
    async fn a_status_call_sends_query_parameters_from_a_cookie_and_fixed_values() {
        // Arrange
        let coordinator = query_hashed_email_coordinator();
        let transport = CannedTransport::with_status(ok_reply, status_reply);
        let capture = RecordCapture::start();

        // Act
        let results = run_with_cookies(
            &coordinator,
            &transport,
            &live_row(),
            &granting(),
            &Limiter(false),
            "sid=\"s 1|abc\"; other=o-1",
        )
        .await;

        // Assert
        assert!(
            matches!(only_status(&results), LookupStatus::Found { .. }),
            "should look up the source with the hashed email"
        );
        assert_eq!(
            *transport.sent.borrow(),
            vec![
                format!("{STATUS_URL}?sid=s+1%7Cabc&v=2"),
                LOOKUP_WITH_HEM.to_owned()
            ],
            "should append the unquoted cookie and the fixed value, form-encoded"
        );
        let records = capture.take();
        assert!(
            records
                .iter()
                .any(|record| record.message.contains("hashed email status")),
            "should capture the status call's debug records: {records:?}"
        );
        assert!(
            records
                .iter()
                .all(|record| !record.message.contains("s 1|abc")
                    && !record.message.contains("s+1%7Cabc")
                    && !record.message.contains(STATUS_URL)),
            "should never log the status URL or the session cookie in its query: {records:?}"
        );
    }

    #[tokio::test]
    async fn a_status_call_needing_a_missing_query_cookie_is_not_made() {
        // Arrange
        let coordinator = query_hashed_email_coordinator();
        let transport = CannedTransport::with_status(ok_reply, status_reply);

        // Act
        let results = run_with_cookies(
            &coordinator,
            &transport,
            &live_row(),
            &granting(),
            &Limiter(false),
            "other=o-1",
        )
        .await;

        // Assert
        assert_eq!(
            only_status(&results),
            LookupStatus::Skipped(SkipReason::Input),
            "should skip the source needing a hashed email"
        );
        assert!(transport.sent.borrow().is_empty(), "should send nothing");
    }

    fn plain_email_coordinator() -> ProviderCoordinator<HashedEmailProvider> {
        let source = HashedEmailSource {
            hash: Some(HashedEmailHash::Sha256),
            ..status_source()
        };
        coordinator_with(RegisteredProvider::new(
            provider_config(""),
            hashed_email_provider(SourceInput::HashedEmail, ".email"),
        ))
        .with_hashed_email_source(Some(&source))
        .expect("should accept a status endpoint returning a plain email")
    }

    fn status_plain_email() -> Result<TransportResponse, Report<TransportError>> {
        Ok(reply(
            http::StatusCode::OK,
            br#"{"email":" Visitor@Example.COM "}"#,
        ))
    }

    fn status_not_an_email() -> Result<TransportResponse, Report<TransportError>> {
        Ok(reply(
            http::StatusCode::OK,
            br#"{"email":"0123456789abcdef"}"#,
        ))
    }

    #[tokio::test]
    async fn a_plain_email_is_normalised_and_hashed_before_the_lookup() {
        // Arrange
        let coordinator = plain_email_coordinator();
        let transport = CannedTransport::with_status(ok_reply, status_plain_email);

        // Act
        let results = run_with_cookies(
            &coordinator,
            &transport,
            &live_row(),
            &granting(),
            &Limiter(false),
            "session=s-1",
        )
        .await;

        // Assert
        assert!(
            matches!(only_status(&results), LookupStatus::Found { .. }),
            "should look up the source with the hashed email"
        );
        let sent = transport.sent.borrow();
        assert_eq!(
            sent.get(1).map(String::as_str),
            Some(
                "https://ids.example.com/lookup?due=1&hem=\
                 01a57457d5887a322fbfbefe0e99c7dc86826610c9fee7e6b122b5e79e7726d1"
            ),
            "should send the SHA-256 of the trimmed, lowercased email, never the email"
        );
    }

    #[tokio::test]
    async fn a_value_that_is_not_an_email_gives_no_hashed_email_when_hashing() {
        // Arrange
        let coordinator = plain_email_coordinator();
        let transport = CannedTransport::with_status(ok_reply, status_not_an_email);
        let capture = LogCapture::start();

        // Act
        let results = run_with_cookies(
            &coordinator,
            &transport,
            &live_row(),
            &granting(),
            &Limiter(false),
            "session=s-1",
        )
        .await;

        // Assert
        assert_eq!(
            only_status(&results),
            LookupStatus::Skipped(SkipReason::Input),
            "should skip the source when the value is not an email"
        );
        let warnings = capture.take_warnings();
        let [warning] = warnings.as_slice() else {
            panic!("should warn once, warned {} times", warnings.len());
        };
        assert!(
            warning.message.contains("provider=example-provider")
                && warning.message.contains("not an email"),
            "should name the provider and the problem: {}",
            warning.message
        );
        assert!(
            !warning.message.contains("0123456789abcdef"),
            "should not log the returned value: {}",
            warning.message
        );
    }

    fn status_email_object() -> Result<TransportResponse, Report<TransportError>> {
        Ok(reply(
            http::StatusCode::OK,
            br#"{"email":{"address":"visitor@example.com"}}"#,
        ))
    }

    #[tokio::test]
    async fn a_non_string_email_warns_without_the_value_when_hashing() {
        // Arrange
        let coordinator = plain_email_coordinator();
        let transport = CannedTransport::with_status(ok_reply, status_email_object);
        let capture = LogCapture::start();

        // Act
        let results = run_with_cookies(
            &coordinator,
            &transport,
            &live_row(),
            &granting(),
            &Limiter(false),
            "session=s-1",
        )
        .await;

        // Assert
        assert_eq!(
            only_status(&results),
            LookupStatus::Skipped(SkipReason::Input),
            "should skip the source when the value is not a string"
        );
        let warnings = capture.take_warnings();
        assert_eq!(warnings.len(), 1, "should warn once");
        let message = &warnings[0].message;
        assert!(
            message.contains("provider=example-provider") && message.contains("it is not a string"),
            "should name the provider and the problem: {message}"
        );
        assert!(
            !message.contains("visitor@example.com"),
            "should not log the returned value: {message}"
        );
    }

    fn status_hashed_email_object() -> Result<TransportResponse, Report<TransportError>> {
        Ok(reply(http::StatusCode::OK, br#"{"hem":{"value":"h-1"}}"#))
    }

    #[tokio::test]
    async fn a_non_string_hashed_email_is_absent_without_a_warning_when_not_hashing() {
        // Arrange
        let coordinator = hashed_email_coordinator(SourceInput::HashedEmail);
        let transport = CannedTransport::with_status(ok_reply, status_hashed_email_object);
        let capture = LogCapture::start();

        // Act
        let results = run_with_cookies(
            &coordinator,
            &transport,
            &live_row(),
            &granting(),
            &Limiter(false),
            "session=s-1",
        )
        .await;

        // Assert
        assert_eq!(
            only_status(&results),
            LookupStatus::Skipped(SkipReason::Input),
            "should treat the non-string value as no hashed email"
        );
        let warnings = capture.take_warnings();
        assert!(
            warnings.is_empty(),
            "should not warn without `hash`: {:?}",
            warnings
                .iter()
                .map(|warning| warning.message.as_str())
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn no_usable_status_reply_skips_a_hashed_email_source_for_input() {
        for status in [
            status_without_path as Reply,
            status_not_json,
            status_unauthorized,
            status_empty_value,
            timeout_reply,
            server_error_reply,
        ] {
            let coordinator = hashed_email_coordinator(SourceInput::HashedEmail);
            let transport = CannedTransport::with_status(ok_reply, status);

            let results = run_with_cookies(
                &coordinator,
                &transport,
                &live_row(),
                &granting(),
                &Limiter(false),
                "session=s-1",
            )
            .await;

            assert_eq!(
                only_status(&results),
                LookupStatus::Skipped(SkipReason::Input),
                "should skip the source without a hashed email"
            );
            assert_eq!(
                *transport.sent.borrow(),
                vec![STATUS_URL.to_owned()],
                "should make only the status call"
            );
        }
    }

    #[tokio::test]
    async fn status_lookup_requires_credentials_eligible_sources_and_consent() {
        let standard = hashed_email_coordinator(SourceInput::HashedEmail);
        let post = post_hashed_email_coordinator();
        let no_path = coordinator_with(RegisteredProvider::new(
            provider_config(""),
            echo_provider(SourceInput::HashedEmail),
        ))
        .with_hashed_email_source(Some(&status_source()))
        .expect("should accept the status endpoint");

        let granted = granting();
        let denied = ConsentContext {
            jurisdiction: Jurisdiction::Gdpr,
            gdpr_applies: true,
            ..Default::default()
        };
        for (case, coordinator, row, consent, cookies, skip, sent) in [
            (
                "no cookies",
                &standard,
                live_row(),
                &granted,
                "",
                Some(SkipReason::Input),
                &[][..],
            ),
            (
                "missing required session cookie",
                &post,
                live_row(),
                &granted,
                "other=o-1",
                Some(SkipReason::Input),
                &[],
            ),
            (
                "due refresh",
                &standard,
                snapshot_holding(refreshable_record(900)).await,
                &granted,
                "session=s-1",
                None,
                &[LOOKUP_WITHOUT_HEM],
            ),
            (
                "held source is not due",
                &standard,
                snapshot_holding(refreshable_record(4000)).await,
                &granted,
                "session=s-1",
                Some(SkipReason::NotDue),
                &[],
            ),
            (
                "consent denied",
                &standard,
                live_row(),
                &denied,
                "session=s-1",
                Some(SkipReason::Consent),
                &[],
            ),
        ] {
            let transport = CannedTransport::with_status(ok_reply, status_reply);
            let results = run_with_cookies(
                coordinator,
                &transport,
                &row,
                consent,
                &Limiter(false),
                cookies,
            )
            .await;
            let status = only_status(&results);
            if let Some(skip) = skip {
                assert_eq!(
                    status,
                    LookupStatus::Skipped(skip),
                    "{case}: should skip for the expected reason"
                );
            } else {
                assert!(
                    matches!(status, LookupStatus::Found { .. }),
                    "{case}: should refresh a due UID"
                );
            }
            assert!(
                transport.status_requests.borrow().is_empty(),
                "{case}: should make no status call"
            );
            assert_eq!(
                transport.sent.borrow().as_slice(),
                sent,
                "{case}: should send only the eligible lookup"
            );
        }
        let transport = CannedTransport::with_status(ok_reply, status_reply);
        let results = run_with_cookies(
            &no_path,
            &transport,
            &live_row(),
            &granted,
            &Limiter(false),
            "session=s-1",
        )
        .await;
        assert_eq!(
            only_status(&results),
            LookupStatus::Skipped(SkipReason::Input),
            "no path: should skip for missing input"
        );
        assert!(
            transport.sent.borrow().is_empty(),
            "no path: should send nothing"
        );
    }

    #[tokio::test]
    async fn an_anonymous_source_is_looked_up_with_or_without_a_hashed_email() {
        for (status, expected) in [
            (status_reply as Reply, LOOKUP_WITH_HEM),
            (status_unauthorized, LOOKUP_WITHOUT_HEM),
        ] {
            let coordinator = hashed_email_coordinator(SourceInput::Anonymous);
            let transport = CannedTransport::with_status(ok_reply, status);

            let results = run_with_cookies(
                &coordinator,
                &transport,
                &live_row(),
                &granting(),
                &Limiter(false),
                "session=s-1",
            )
            .await;

            assert!(
                matches!(only_status(&results), LookupStatus::Found { .. }),
                "should look up the anonymous source"
            );
            assert_eq!(
                *transport.sent.borrow(),
                vec![STATUS_URL.to_owned(), expected.to_owned()],
                "should add the hashed email only when there is one"
            );
        }
    }

    #[tokio::test]
    async fn two_providers_share_one_status_call_and_read_their_own_paths() {
        // Arrange
        let partner = |source: &str| -> EcPartner {
            serde_json::from_value(serde_json::json!({
                "name": source, "source_domain": source, "bidstream_enabled": true
            }))
            .expect("should build partner")
        };
        let partners = Arc::new(
            PartnerRegistry::from_config(&[
                partner("ids.example.com"),
                partner("other.example.com"),
            ])
            .expect("should build registry"),
        );
        let mut second = echo_provider(SourceInput::HashedEmail);
        second.0.sources = Box::new([SourceCapability {
            source: SourceDomain::try_from("other.example.com").expect("should parse"),
            input: SourceInput::HashedEmail,
        }]);
        let second_config: IdentityProviderConfig = toml::from_str(
            "id = \"second-provider\"\nkind = \"echo\"\nendpoint = \"https://ids.example.com/lookup\"\nallowed_domains = [\"ids.example.com\"]\nsources = [\"other.example.com\"]",
        )
        .expect("should parse config");
        let coordinator = ProviderCoordinator::new(
            vec![
                RegisteredProvider::new(
                    provider_config(""),
                    hashed_email_provider(SourceInput::HashedEmail, ".hem"),
                ),
                RegisteredProvider::new(
                    second_config,
                    HashedEmailProvider(
                        second,
                        Some(
                            crate::ec::provider::HashedEmailPath::parse(".other")
                                .expect("should parse the path"),
                        ),
                    ),
                ),
            ],
            partners,
            Duration::from_millis(200),
        )
        .expect("should build coordinator")
        .with_hashed_email_source(Some(&status_source()))
        .expect("should accept the status endpoint");
        let transport = CannedTransport::with_status(ok_reply, status_reply);

        // Act
        run_with_cookies(
            &coordinator,
            &transport,
            &live_row(),
            &granting(),
            &Limiter(false),
            "session=s-1",
        )
        .await;

        // Assert
        assert_eq!(
            *transport.sent.borrow(),
            vec![
                STATUS_URL.to_owned(),
                LOOKUP_WITH_HEM.to_owned(),
                "https://ids.example.com/lookup?due=1&hem=h-2".to_owned(),
            ],
            "should call the status endpoint once and give each provider its own value"
        );
    }

    #[test]
    fn hashed_email_source_settings_are_checked() {
        let with_path = || {
            coordinator_with(RegisteredProvider::new(
                provider_config(""),
                hashed_email_provider(SourceInput::HashedEmail, ".hem"),
            ))
        };

        let missing = with_path()
            .with_hashed_email_source(None)
            .err()
            .expect("should reject a provider path without the status endpoint");
        let insecure = with_path()
            .with_hashed_email_source(Some(&HashedEmailSource {
                endpoint: "http://status.example.com/user".to_owned(),
                ..status_source()
            }))
            .err()
            .expect("should reject a non-https status endpoint");

        assert!(
            format!("{missing:?}").contains("[ec.hashed_email] is not configured"),
            "should name the missing endpoint: {missing:?}"
        );
        assert!(
            matches!(insecure.current_context(), ProviderConfigError::Invalid),
            "should report invalid config"
        );
        let get_with_body = with_path()
            .with_hashed_email_source(Some(&HashedEmailSource {
                body: Some("{}".to_owned()),
                ..status_source()
            }))
            .err()
            .expect("should reject a body without POST");
        assert!(
            format!("{get_with_body:?}").contains("body is only sent with method"),
            "should explain the rejected body: {get_with_body:?}"
        );
        coordinator("")
            .with_hashed_email_source(None)
            .expect("should accept no endpoint when no provider reads one");
    }

    #[test]
    fn hashed_email_query_parameters_are_checked() {
        let with_path = || {
            coordinator_with(RegisteredProvider::new(
                provider_config(""),
                hashed_email_provider(SourceInput::HashedEmail, ".hem"),
            ))
        };
        let rejected = |endpoint: &str, name: &str, value: HashedEmailHeader| {
            let source = HashedEmailSource {
                endpoint: endpoint.to_owned(),
                query: BTreeMap::from([(name.to_owned(), value)]),
                ..status_source()
            };
            let error = with_path()
                .with_hashed_email_source(Some(&source))
                .err()
                .expect("should reject the query parameter");
            format!("{error:?}")
        };
        let cookie = |name: &str| HashedEmailHeader::Cookie {
            cookie: name.to_owned(),
        };

        let empty_name = rejected(STATUS_URL, "", cookie("sid"));
        let duplicate = rejected(
            "https://status.example.com/user?sid=1",
            "sid",
            cookie("sid"),
        );
        let empty_cookie = rejected(STATUS_URL, "sid", cookie(" "));

        assert!(
            empty_name.contains("empty parameter name"),
            "should reject an empty name: {empty_name}"
        );
        assert!(
            duplicate.contains("already in the endpoint"),
            "should reject a parameter the endpoint carries: {duplicate}"
        );
        assert!(
            empty_cookie.contains("names an empty cookie"),
            "should reject an empty cookie name: {empty_cookie}"
        );
    }

    #[test]
    fn the_status_timeout_must_leave_room_in_the_budget() {
        for (case, needs_status, timeout_ms, allowed) in [
            ("within budget", true, 199, true),
            ("equal to budget", true, 200, false),
            ("over budget", true, 201, false),
            ("status unused", false, 200, true),
        ] {
            let source = HashedEmailSource {
                timeout_ms,
                ..status_source()
            };
            let result = if needs_status {
                coordinator_with(RegisteredProvider::new(
                    provider_config(""),
                    hashed_email_provider(SourceInput::HashedEmail, ".hem"),
                ))
                .with_hashed_email_source(Some(&source))
                .map(|_| ())
            } else {
                coordinator("")
                    .with_hashed_email_source(Some(&source))
                    .map(|_| ())
            };
            assert_eq!(
                result.is_ok(),
                allowed,
                "{case}: should reserve time for lookups when status is used"
            );
            if let Err(error) = result {
                assert!(
                    matches!(error.current_context(), ProviderConfigError::Invalid),
                    "{case}: should report invalid config"
                );
                assert!(
                    error
                        .frames()
                        .filter_map(|frame| frame.downcast_ref::<String>())
                        .any(|message| message
                            .contains("must be below the identity budget (200 ms)")),
                    "{case}: should identify the shared budget"
                );
            }
        }
    }

    #[tokio::test]
    async fn lookup_budget_excludes_only_time_spent_on_status() {
        let status = hashed_email_coordinator(SourceInput::HashedEmail);
        let no_status = coordinator_with(RegisteredProvider::new(
            provider_config(""),
            echo_provider(SourceInput::Anonymous),
        ))
        .with_hashed_email_source(Some(&status_source()))
        .expect("should accept status endpoint");

        for (case, calls, remaining) in [
            ("status replied after 60 ms", 1, Duration::from_millis(140)),
            ("no status call", 0, Duration::from_millis(200)),
        ] {
            let transport = CannedTransport {
                status_delay: Duration::from_millis(60),
                ..CannedTransport::with_status(ok_reply, status_reply)
            };
            if calls == 0 {
                run_with_cookies(
                    &no_status,
                    &transport,
                    &live_row(),
                    &granting(),
                    &Limiter(false),
                    "session=s-1",
                )
                .await;
            } else {
                run_with_cookies(
                    &status,
                    &transport,
                    &live_row(),
                    &granting(),
                    &Limiter(false),
                    "session=s-1",
                )
                .await;
            }

            assert_eq!(
                transport.status_calls.borrow().len(),
                calls,
                "{case}: should make the expected status calls"
            );
            assert_eq!(
                transport.lookup_budgets.borrow().as_slice(),
                &[remaining],
                "{case}: should dispatch one batch with the remaining budget"
            );
        }
    }

    #[tokio::test]
    async fn rate_limited_provider_is_skipped() {
        let coordinator = coordinator_with(RegisteredProvider::new(
            provider_config("rate_limit_per_hour = 1"),
            echo_provider(SourceInput::Anonymous),
        ));
        for (case, limiter) in [
            ("rate exceeded", &Limiter(true) as &dyn RateLimiter),
            ("limiter unavailable", &FailingLimiter),
        ] {
            let transport = CannedTransport::new(ok_reply);
            let results =
                run_with(&coordinator, &transport, &live_row(), &granting(), limiter).await;

            assert_eq!(
                only_status(&results),
                LookupStatus::Skipped(SkipReason::RateLimited),
                "{case}: should skip lookup"
            );
            assert!(
                transport.sent.borrow().is_empty(),
                "{case}: should send nothing"
            );
        }
    }

    struct FailingLimiter;

    impl RateLimiter for FailingLimiter {
        fn exceeded(
            &self,
            _key: &str,
            _hourly_limit: u32,
        ) -> Result<bool, Report<TrustedServerError>> {
            Err(Report::new(TrustedServerError::KvStore {
                store_name: "example-counter".to_owned(),
                message: "unavailable".to_owned(),
            }))
        }
    }

    #[tokio::test]
    async fn built_url_outside_allowlist_is_rejected() {
        let coordinator = coordinator("");
        // The echo provider builds its URL on the configured host; narrow the
        // policy afterwards so the built URL falls outside the allowlist.
        let coordinator = ProviderCoordinator {
            providers: coordinator
                .providers
                .into_vec()
                .into_iter()
                .map(|mut registered| {
                    registered.policy.allowed_domains = Box::new([Box::from("other.example.com")]);
                    registered
                })
                .collect(),
            ..coordinator
        };
        let transport = CannedTransport::new(ok_reply);

        let results = run(&coordinator, &transport, &live_row(), &granting()).await;

        assert_eq!(
            only_status(&results),
            LookupStatus::Skipped(SkipReason::Destination),
            "should reject the destination"
        );
        assert!(transport.sent.borrow().is_empty(), "should send nothing");
    }

    #[tokio::test]
    async fn transport_and_http_outcomes_map_to_statuses() {
        let cases: [(Reply, LookupStatus); 4] = [
            (timeout_reply, LookupStatus::Timeout),
            (not_found_reply, LookupStatus::NoMatch),
            (
                server_error_reply,
                LookupStatus::HttpError(http::StatusCode::BAD_GATEWAY),
            ),
            (invalid_reply, LookupStatus::InvalidResponse),
        ];
        for (reply, expected) in cases {
            let coordinator = coordinator("");
            let transport = CannedTransport::new(reply);

            let results = run(&coordinator, &transport, &live_row(), &granting()).await;

            let lookup = results.iter().next().expect("should report");
            assert_eq!(lookup.status, expected, "should map the outcome");
            assert!(lookup.entries.is_empty(), "should carry no entries");
        }
    }

    #[tokio::test]
    async fn first_party_cookie_fills_only_usable_and_changed_sources() {
        let cookie = cookie_coordinator();
        let missing_cookie = coordinator_with(RegisteredProvider::new(
            provider_config(""),
            cookie_provider(SourceInput::Anonymous, Some("absent")),
        ));
        let partial = two_source_coordinator(|provider| provider);
        for (case, snapshot, missing, parts, kept, sent, uid) in [
            (
                "cookie fills empty source",
                live_row(),
                false,
                false,
                Some(1),
                0,
                Some("c-1"),
            ),
            (
                "cookie replaces held UID",
                held_snapshot("p-1").await,
                false,
                false,
                Some(1),
                0,
                Some("c-1"),
            ),
            (
                "same cookie keeps held UID",
                held_snapshot("c-1").await,
                false,
                false,
                None,
                0,
                None,
            ),
            (
                "missing provider cookie",
                live_row(),
                true,
                false,
                Some(1),
                1,
                None,
            ),
            (
                "cookie fills only one of two sources",
                live_row(),
                false,
                true,
                Some(2),
                1,
                None,
            ),
        ] {
            let transport = CannedTransport::new(ok_reply);
            let results = if parts {
                run(&partial, &transport, &snapshot, &granting()).await
            } else {
                run(
                    if missing { &missing_cookie } else { &cookie },
                    &transport,
                    &snapshot,
                    &granting(),
                )
                .await
            };
            let lookup = results.iter().next().expect("should report provider");

            if let Some(kept) = kept {
                assert!(
                    matches!(lookup.status, LookupStatus::Found { kept: count, .. } if count == kept),
                    "{case}: should keep the expected UIDs"
                );
            } else {
                assert_eq!(
                    lookup.status,
                    LookupStatus::Skipped(SkipReason::NotDue),
                    "{case}: should not rewrite"
                );
            }
            assert_eq!(
                transport.sent.borrow().len(),
                sent,
                "{case}: should skip only unnecessary calls"
            );
            if let Some(uid) = uid {
                assert_eq!(
                    lookup.entries[0].1[0].uids()[0].id().as_str(),
                    uid,
                    "{case}: should keep cookie UID"
                );
            }
            if parts {
                assert_eq!(
                    transport.sent.borrow().as_slice(),
                    ["https://ids.example.com/lookup?due=1"],
                    "{case}: should look up only the unfilled source"
                );
                let mut sources: Vec<_> = lookup
                    .entries
                    .iter()
                    .map(|(source, _)| source.as_str())
                    .collect();
                sources.sort_unstable();
                assert_eq!(
                    sources,
                    ["ids-b.example.com", "ids.example.com"],
                    "{case}: should store both sources"
                );
            }
        }
    }

    fn cookie_coordinator() -> ProviderCoordinator<EchoProvider> {
        coordinator_with(RegisteredProvider::new(
            provider_config(""),
            cookie_provider(SourceInput::Anonymous, Some("vendor_id")),
        ))
    }

    async fn held_snapshot(id: &str) -> EcKvSnapshot {
        let mut entry = KvEntry::tombstone(1000);
        entry.consent.ok = true;
        entry
            .ids
            .insert("ids.example.com".to_owned(), provider_record(id));
        seeded_snapshot(&entry).await
    }

    #[test]
    fn cookie_opted_out_sources_lists_only_providers_whose_cookies_opt_out() {
        // Arrange
        let coordinator = cookie_coordinator();

        // Act
        let opted_out =
            coordinator.cookie_opted_out_sources(RequestCookies::new("other=1; vendor_id=optout"));
        let holding_id = coordinator.cookie_opted_out_sources(RequestCookies::new("vendor_id=c-1"));
        let without_cookie = coordinator.cookie_opted_out_sources(RequestCookies::new(""));

        // Assert
        assert_eq!(
            opted_out,
            [SourceDomain::try_from("ids.example.com").expect("should parse")],
            "should list the sources of the provider whose cookies opt out"
        );
        assert!(
            holding_id.is_empty() && without_cookie.is_empty(),
            "should list nothing when the cookies hold an ID or are absent"
        );
    }

    #[tokio::test]
    async fn cookie_opt_out_skips_the_lookup_and_clears_the_sources() {
        let coordinator = cookie_coordinator();
        let transport = CannedTransport::new(ok_reply);

        for snapshot in [live_row(), held_snapshot("p-1").await] {
            let results = run_with_cookies(
                &coordinator,
                &transport,
                &snapshot,
                &granting(),
                &Limiter(false),
                "vendor_id=optout",
            )
            .await;

            let lookup = results.iter().next().expect("should report the provider");
            assert_eq!(
                lookup.status,
                LookupStatus::OptedOut,
                "should skip for the opt-out"
            );
            assert_eq!(
                lookup.cleared,
                [SourceDomain::try_from("ids.example.com").expect("should parse")],
                "should clear the provider's sources"
            );
        }
        assert!(transport.sent.borrow().is_empty(), "should send no lookup");
    }

    #[tokio::test]
    async fn prebid_user_id_optout_opts_out_every_provider() {
        let ids = [SourceDomain::try_from("ids.example.com").expect("should parse")];
        for cookie in [Some("vendor_id"), None] {
            let coordinator = coordinator_with(RegisteredProvider::new(
                provider_config(""),
                cookie_provider(SourceInput::Anonymous, cookie),
            ));
            let transport = CannedTransport::new(ok_reply);
            for value in ["1", ""] {
                let cookies = format!("vendor_id=c-1; _pbjs_id_optout={value}");

                assert_eq!(
                    coordinator.cookie_opted_out_sources(RequestCookies::new(&cookies)),
                    ids,
                    "should withhold every provider's sources: {cookie:?} {value:?}"
                );
                let results = run_with_cookies(
                    &coordinator,
                    &transport,
                    &held_snapshot("p-1").await,
                    &granting(),
                    &Limiter(false),
                    &cookies,
                )
                .await;
                let lookup = results.iter().next().expect("should report the provider");
                assert_eq!(
                    lookup.status,
                    LookupStatus::OptedOut,
                    "should skip the lookup and the vendor cookie: {cookie:?} {value:?}"
                );
                assert_eq!(lookup.cleared, ids, "should clear the provider's sources");
            }
            assert!(transport.sent.borrow().is_empty(), "should send no lookup");
        }
    }

    #[test]
    fn any_due_counts_a_configured_provider_whose_sources_are_held() {
        let coordinator = cookie_coordinator();
        let now = UnixSeconds::new(1000);
        let mut entry = KvEntry::tombstone(1000);
        entry.consent.ok = true;
        entry
            .ids
            .insert("ids.example.com".to_owned(), provider_record("p-1"));

        assert!(
            coordinator.any_due(Some(&entry), now),
            "should dispatch so the provider's cookies can report an opt-out"
        );
    }

    #[tokio::test]
    async fn cookie_is_not_read_without_consent() {
        let coordinator = coordinator_with(RegisteredProvider::new(
            provider_config("tcf_vendor_id = 9999"),
            cookie_provider(SourceInput::Anonymous, Some("vendor_id")),
        ));
        let transport = CannedTransport::new(ok_reply);

        let results = run(&coordinator, &transport, &live_row(), &tcf_consent(vec![])).await;

        assert_eq!(
            only_status(&results),
            LookupStatus::Skipped(SkipReason::Consent),
            "should skip for consent"
        );
    }

    #[test]
    fn disabled_provider_is_not_registered() {
        let coordinator = coordinator("enabled = false");

        assert!(coordinator.is_empty(), "should drop disabled providers");
    }

    #[test]
    fn endpoint_outside_allowlist_is_rejected_at_build() {
        let mut config = provider_config("");
        config.endpoint = Some("https://other.example.com/".to_owned());

        let error = ProviderCoordinator::new(
            vec![RegisteredProvider::new(
                config,
                echo_provider(SourceInput::Anonymous),
            )],
            partners(),
            Duration::from_millis(200),
        )
        .err()
        .expect("should reject endpoint");

        assert!(
            matches!(error.current_context(), ProviderConfigError::Invalid),
            "should report invalid config"
        );
    }

    #[test]
    fn source_outside_capabilities_is_rejected_at_build() {
        let provider = EchoProvider(
            ProviderCapabilities {
                sources: Box::new([]),
                ..echo_provider(SourceInput::Anonymous).0
            },
            None,
        );

        let error = ProviderCoordinator::new(
            vec![RegisteredProvider::new(provider_config(""), provider)],
            partners(),
            Duration::from_millis(200),
        )
        .err()
        .expect("should reject source outside capabilities");

        assert!(
            matches!(error.current_context(), ProviderConfigError::Invalid),
            "should report invalid config"
        );
    }

    fn refreshable_record(from: u64) -> KvPartnerId {
        refreshable_record_owned_by("example-provider", from)
    }

    fn refreshable_record_owned_by(owner: &str, from: u64) -> KvPartnerId {
        let uid = KvUid::new(
            UidValue::try_from("p-1").expect("should build uid"),
            AgentType::try_from(3).expect("should build atype"),
            None,
            Some(ProviderId::new(owner)),
            Expiry::At(UnixSeconds::new(5000)),
        )
        .with_refresh(KvRefresh {
            state: "refresh-state".to_owned(),
            from: UnixSeconds::new(from),
        });
        KvPartnerId::from_eids(
            vec![KvEid::new(EidFields::default(), vec![uid])],
            UnixSeconds::new(1000),
        )
        .expect("should build provider record")
    }

    async fn snapshot_holding(record: KvPartnerId) -> EcKvSnapshot {
        let mut entry = KvEntry::tombstone(1000);
        entry.consent.ok = true;
        entry.ids.insert("ids.example.com".to_owned(), record);
        seeded_snapshot(&entry).await
    }

    struct InspectCurrent {
        echo: EchoProvider,
        expected_entries: usize,
    }

    impl IdentityProvider for InspectCurrent {
        fn capabilities(&self) -> &ProviderCapabilities {
            self.echo.capabilities()
        }

        fn build_request(
            &self,
            lookup: &LookupInput<'_>,
        ) -> Result<ProviderRequest, Report<ProviderError>> {
            assert_eq!(
                lookup.current.iter().count(),
                self.expected_entries,
                "should expose only entries written by this provider"
            );
            self.echo.build_request(lookup)
        }

        fn parse_response<'body>(
            &self,
            response: ProviderResponse<'body>,
        ) -> Result<LookupOutcome<'body>, Report<ProviderError>> {
            self.echo.parse_response(response)
        }
    }

    fn inspecting_coordinator(expected_entries: usize) -> ProviderCoordinator<InspectCurrent> {
        coordinator_with(RegisteredProvider::new(
            provider_config(""),
            InspectCurrent {
                echo: echo_provider(SourceInput::Anonymous),
                expected_entries,
            },
        ))
    }

    #[tokio::test]
    async fn due_refresh_includes_the_providers_own_entry() {
        let coordinator = inspecting_coordinator(1);
        let transport = CannedTransport::new(ok_reply);
        let snapshot = snapshot_holding(refreshable_record(900)).await;

        let results = run(&coordinator, &transport, &snapshot, &granting()).await;

        assert!(
            matches!(only_status(&results), LookupStatus::Found { .. }),
            "should refresh the current owner's UID"
        );
    }

    #[tokio::test]
    async fn refresh_due_time_and_new_cookie_determine_outgoing_lookup() {
        let plain = coordinator("");
        let cookies = cookie_coordinator();
        for (case, coordinator, refresh_at, header, skip, sent) in [
            ("refresh due", &plain, 900, "vendor_id=c-1", false, 1),
            ("refresh in future", &plain, 2000, "vendor_id=c-1", true, 0),
            (
                "due refresh despite same cookie UID",
                &cookies,
                900,
                "vendor_id=p-1",
                false,
                1,
            ),
            (
                "new cookie UID replaces refresh",
                &cookies,
                900,
                "vendor_id=c-2",
                false,
                0,
            ),
        ] {
            let transport = CannedTransport::new(ok_reply);
            let snapshot = snapshot_holding(refreshable_record(refresh_at)).await;

            let results = run_with_cookies(
                coordinator,
                &transport,
                &snapshot,
                &granting(),
                &Limiter(false),
                header,
            )
            .await;

            if skip {
                assert_eq!(
                    only_status(&results),
                    LookupStatus::Skipped(SkipReason::NotDue),
                    "{case}: should keep held UID"
                );
            } else {
                assert!(
                    matches!(only_status(&results), LookupStatus::Found { .. }),
                    "{case}: should find eligible UID"
                );
            }
            assert_eq!(
                transport.sent.borrow().len(),
                sent,
                "{case}: should send only required refresh calls"
            );
        }
    }

    fn found_lookup(source: &str, id: &str) -> ProviderLookup {
        let uid = KvUid::new(
            UidValue::try_from(id).expect("should build uid"),
            AgentType::try_from(1).expect("should build atype"),
            None,
            Some(ProviderId::new("example-provider")),
            Expiry::Never,
        );
        ProviderLookup {
            provider: ProviderId::new("example-provider"),
            status: LookupStatus::Found {
                kept: 1,
                dropped: DropCounts::default(),
            },
            retry: RetryAction::Clear,
            entries: vec![(
                SourceDomain::try_from(source).expect("should build source"),
                vec![KvEid::new(EidFields::default(), vec![uid])],
            )],
            cleared: Vec::new(),
            opt_out: OptOutMemory::Unchanged,
        }
    }

    fn status_lookup(status: LookupStatus) -> ProviderLookup {
        ProviderLookup {
            provider: ProviderId::new("example-provider"),
            status,
            retry: status.retry_action(),
            entries: Vec::new(),
            cleared: Vec::new(),
            opt_out: OptOutMemory::Unchanged,
        }
    }

    #[test]
    fn merges_cookie_and_lookup_results_unless_lookup_opts_out() {
        for (case, lookup, kept) in [
            ("timeout", status_lookup(LookupStatus::Timeout), Some(1)),
            (
                "HTTP failure",
                status_lookup(LookupStatus::HttpError(http::StatusCode::BAD_GATEWAY)),
                Some(1),
            ),
            (
                "different source found",
                found_lookup("b.example.com", "l-1"),
                Some(2),
            ),
            (
                "explicit opt-out",
                status_lookup(LookupStatus::OptedOut),
                None,
            ),
        ] {
            let merged = merge_lookups(found_lookup("a.example.com", "c-1"), lookup);
            if let Some(expected) = kept {
                assert!(
                    matches!(merged.status, LookupStatus::Found { kept, .. } if kept == expected),
                    "{case}: should report kept UIDs"
                );
                assert_eq!(
                    merged.entries.len(),
                    usize::from(expected),
                    "{case}: should keep each eligible source"
                );
            } else {
                assert_eq!(
                    merged.status,
                    LookupStatus::OptedOut,
                    "{case}: should honor lookup refusal"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_cookie_id_clears_a_remembered_opt_out() {
        // Arrange: the opt-out is remembered for 29 more days, and the
        // vendor's cookie holds an ID again.
        let coordinator = cookie_coordinator();
        let mut entry = KvEntry::tombstone(1000);
        entry.consent.ok = true;
        entry.opt_outs.insert(
            ProviderId::new("example-provider"),
            1000 + 29 * 24 * 60 * 60,
        );
        let transport = CannedTransport::new(ok_reply);

        // Act
        let results = run_with_cookies(
            &coordinator,
            &transport,
            &seeded_snapshot(&entry).await,
            &granting(),
            &Limiter(false),
            "vendor_id=c-1",
        )
        .await;

        // Assert
        let lookup = results.iter().next().expect("should report the provider");
        assert!(
            matches!(lookup.status, LookupStatus::Found { kept: 1, .. }),
            "should store the cookie ID despite the remembered opt-out"
        );
        assert_eq!(
            lookup.opt_out,
            OptOutMemory::Forget,
            "should forget the remembered opt-out"
        );
        assert!(transport.sent.borrow().is_empty(), "should send nothing");
    }

    #[tokio::test]
    async fn an_unchanged_cookie_keeps_a_server_opt_out_until_a_renewed_id_arrives() {
        // Arrange: the held UID's refresh is due and the cookie repeats it;
        // the vendor's server answers the refresh with an opt-out.
        let coordinator = coordinator_with(RegisteredProvider::new(
            provider_config(""),
            cookie_provider(SourceInput::Anonymous, Some("vendor_id")),
        ));
        let provider = ProviderId::new("example-provider");
        let first_snapshot = snapshot_holding(refreshable_record(900)).await;
        let first = run_with_cookies(
            &coordinator,
            &CannedTransport::new(optout_reply),
            &first_snapshot,
            &granting(),
            &Limiter(false),
            "vendor_id=p-1",
        )
        .await;
        let Some(crate::ec::page_load::RowChange::Update { entry, .. }) =
            planned_change(&first_snapshot, &first)
        else {
            panic!("should plan the opt-out write")
        };
        assert!(
            entry.opted_out(&provider, UnixSeconds::new(1000))
                && !entry.ids.contains_key("ids.example.com"),
            "should remember the server opt-out and clear the source"
        );
        let second_snapshot = seeded_snapshot(&entry).await;

        // Act: the next navigation sends the same cookie, then a later one a
        // renewed ID.
        let unchanged_transport = CannedTransport::new(ok_reply);
        let unchanged = run_with_cookies(
            &coordinator,
            &unchanged_transport,
            &second_snapshot,
            &granting(),
            &Limiter(false),
            "vendor_id=p-1",
        )
        .await;
        let renewed = run_with_cookies(
            &coordinator,
            &CannedTransport::new(ok_reply),
            &second_snapshot,
            &granting(),
            &Limiter(false),
            "vendor_id=c-renewed",
        )
        .await;

        // Assert
        let unchanged_lookup = unchanged.iter().next().expect("should report the provider");
        assert_eq!(
            unchanged_lookup.status,
            LookupStatus::Skipped(SkipReason::OptedOut),
            "should keep skipping the provider for an unchanged cookie"
        );
        assert_eq!(
            unchanged_lookup.opt_out,
            OptOutMemory::Unchanged,
            "should not forget the server opt-out for an unchanged cookie"
        );
        assert!(
            planned_change(&second_snapshot, &unchanged).is_none(),
            "should neither restore the opted-out UID nor write"
        );
        assert!(
            unchanged_transport.sent.borrow().is_empty(),
            "should not call the opted-out provider"
        );
        let renewed_lookup = renewed.iter().next().expect("should report the provider");
        assert_eq!(
            renewed_lookup.opt_out,
            OptOutMemory::Forget,
            "should forget the opt-out for a renewed cookie ID"
        );
        let Some(crate::ec::page_load::RowChange::Update { entry, .. }) =
            planned_change(&second_snapshot, &renewed)
        else {
            panic!("should plan the opt-back-in write")
        };
        assert_eq!(
            entry.ids["ids.example.com"].uid, "c-renewed",
            "should store the renewed cookie ID"
        );
        assert!(
            !entry.opted_out(&provider, UnixSeconds::new(1000)) && entry.opt_out_uids.is_empty(),
            "should forget the opt-out and its UID hashes"
        );
    }

    #[tokio::test]
    async fn only_a_vendor_server_opt_out_is_remembered() {
        let cookie_only = cookie_coordinator();
        let cookie = run_with_cookies(
            &cookie_only,
            &CannedTransport::new(ok_reply),
            &live_row(),
            &granting(),
            &Limiter(false),
            "vendor_id=optout",
        )
        .await;
        let server = run(
            &coordinator(""),
            &CannedTransport::new(optout_reply),
            &live_row(),
            &granting(),
        )
        .await;

        let memory = |results: &LookupResults| {
            results
                .iter()
                .next()
                .expect("should report the provider")
                .opt_out
        };
        assert_eq!(
            memory(&cookie),
            OptOutMemory::Unchanged,
            "should not remember a cookie opt-out"
        );
        assert_eq!(
            memory(&server),
            OptOutMemory::Remember,
            "should remember a vendor server's opt-out"
        );
    }

    #[tokio::test]
    async fn remembered_opt_out_skips_the_provider_until_it_lapses() {
        // Arrange
        let coordinator = coordinator("");
        let provider = ProviderId::new("example-provider");
        let mut entry = KvEntry::tombstone(1000);
        entry.consent.ok = true;
        entry.opt_outs.insert(provider.clone(), 1001);
        let transport = CannedTransport::new(ok_reply);

        // Act
        let results = run(
            &coordinator,
            &transport,
            &seeded_snapshot(&entry).await,
            &granting(),
        )
        .await;

        // Assert
        assert_eq!(
            only_status(&results),
            LookupStatus::Skipped(SkipReason::OptedOut),
            "should skip a provider whose opt-out is remembered"
        );
        assert!(
            transport.sent.borrow().is_empty(),
            "should not call a provider the visitor opted out of"
        );
        assert!(
            results
                .iter()
                .next()
                .expect("should report the provider")
                .cleared
                .is_empty(),
            "should clear nothing when the row stores none of its sources"
        );

        // Arrange: a UID for a claimed source is still stored.
        let mut stored = entry.clone();
        stored
            .ids
            .insert("ids.example.com".to_owned(), KvPartnerId::single("p-1"));

        // Act
        let results = run(
            &coordinator,
            &transport,
            &seeded_snapshot(&stored).await,
            &granting(),
        )
        .await;

        // Assert
        assert_eq!(
            results
                .iter()
                .next()
                .expect("should report the provider")
                .cleared,
            [SourceDomain::try_from("ids.example.com").expect("should parse")],
            "should clear the claimed source the row still stores"
        );

        // Arrange: the opt-out lapsed.
        entry.opt_outs.insert(provider, 1000);

        // Act
        let results = run(
            &coordinator,
            &transport,
            &seeded_snapshot(&entry).await,
            &granting(),
        )
        .await;

        // Assert
        assert!(
            matches!(only_status(&results), LookupStatus::Found { .. }),
            "should call the provider again once the opt-out lapses"
        );
    }

    #[tokio::test]
    async fn another_providers_refresh_state_is_never_handed_over() {
        // Arrange: a live UID with due refresh state written by a provider that
        // no longer owns the source.
        let coordinator = inspecting_coordinator(0);
        let transport = CannedTransport::new(ok_reply);

        // Act
        let results = run(
            &coordinator,
            &transport,
            &snapshot_holding(refreshable_record_owned_by("former-provider", 900)).await,
            &granting(),
        )
        .await;

        // Assert
        assert!(
            matches!(only_status(&results), LookupStatus::Found { .. }),
            "should make a fresh lookup for the new owner"
        );
        assert_eq!(
            transport.sent.borrow().len(),
            1,
            "should send one fresh lookup for the new owner"
        );
    }

    fn optout_reply() -> Result<TransportResponse, Report<TransportError>> {
        Ok(reply(http::StatusCode::OK, b"optout"))
    }

    #[tokio::test]
    async fn results_carry_the_revocations_the_dispatch_saw() {
        // Arrange
        let coordinator = coordinator("");
        let transport = CannedTransport::new(ok_reply);
        let provider = ProviderId::new("example-provider");
        let mut entry = KvEntry::tombstone(1000);
        entry.consent.ok = true;
        entry.revocations.insert(provider.clone(), 900);

        // Act
        let results = run(
            &coordinator,
            &transport,
            &seeded_snapshot(&entry).await,
            &granting(),
        )
        .await;

        // Assert
        assert_eq!(
            results.revocation_at_dispatch(&provider),
            Some(900),
            "should hand the dispatch's revocations to the write"
        );
    }

    #[tokio::test]
    async fn results_carry_the_opt_outs_the_dispatch_saw() {
        // Arrange
        let coordinator = coordinator("");
        let transport = CannedTransport::new(ok_reply);
        let provider = ProviderId::new("example-provider");
        let mut entry = KvEntry::tombstone(1000);
        entry.consent.ok = true;
        entry.opt_outs.insert(provider.clone(), 1000 + 60);

        // Act
        let results = run(
            &coordinator,
            &transport,
            &seeded_snapshot(&entry).await,
            &granting(),
        )
        .await;

        // Assert
        assert_eq!(
            results.opt_out_at_dispatch(&provider),
            Some(1000 + 60),
            "should hand the dispatch's remembered opt-outs to the write"
        );
    }

    #[tokio::test]
    async fn results_carry_the_revival_the_dispatch_saw() {
        // Arrange
        let coordinator = coordinator("");
        let transport = CannedTransport::new(ok_reply);
        let mut entry = KvEntry::tombstone(1000);
        entry.consent.ok = true;
        entry.consent.revival = Some(7);

        // Act
        let results = run(
            &coordinator,
            &transport,
            &seeded_snapshot(&entry).await,
            &granting(),
        )
        .await;

        // Assert
        assert!(
            results.dispatched_against(Some(7)),
            "should accept the row the dispatch read"
        );
        for revival in [Some(8), None] {
            assert!(
                !results.dispatched_against(revival),
                "should reject a row revived since dispatch ({revival:?})"
            );
        }
    }

    #[tokio::test]
    async fn an_opted_out_reply_clears_the_sources() {
        let coordinator = coordinator("");
        let transport = CannedTransport::new(optout_reply);

        let results = run(&coordinator, &transport, &live_row(), &granting()).await;

        let lookup = results.iter().next().expect("should report the provider");
        assert_eq!(
            lookup.status,
            LookupStatus::OptedOut,
            "should report the opt-out"
        );
        assert_eq!(
            lookup.cleared,
            [SourceDomain::try_from("ids.example.com").expect("should parse")],
            "should clear the provider's sources"
        );
    }

    fn no_content_reply() -> Result<TransportResponse, Report<TransportError>> {
        Ok(reply(http::StatusCode::NO_CONTENT, b""))
    }

    #[tokio::test]
    async fn a_204_reply_reaches_the_provider() {
        let coordinator = coordinator("");
        let transport = CannedTransport::new(no_content_reply);

        let results = run(&coordinator, &transport, &live_row(), &granting()).await;

        let lookup = results.iter().next().expect("should report the provider");
        assert_eq!(
            lookup.status,
            LookupStatus::OptedOut,
            "should report the opt-out the provider reads from a 204"
        );
        assert_eq!(
            lookup.cleared,
            [SourceDomain::try_from("ids.example.com").expect("should parse")],
            "should clear the provider's sources"
        );
    }

    #[tokio::test]
    async fn a_404_reply_is_no_match_without_parsing() {
        let coordinator = coordinator("");
        let transport = CannedTransport::new(not_found_reply);

        let results = run(&coordinator, &transport, &live_row(), &granting()).await;

        assert_eq!(
            only_status(&results),
            LookupStatus::NoMatch,
            "should report a 404 as no match"
        );
    }

    /// An echo provider whose request can never be built.
    struct UnbuildableProvider(EchoProvider);

    impl IdentityProvider for UnbuildableProvider {
        fn capabilities(&self) -> &ProviderCapabilities {
            self.0.capabilities()
        }

        fn build_request(
            &self,
            _lookup: &LookupInput<'_>,
        ) -> Result<ProviderRequest, Report<ProviderError>> {
            Err(Report::new(ProviderError::Request))
        }

        fn parse_response<'body>(
            &self,
            response: ProviderResponse<'body>,
        ) -> Result<LookupOutcome<'body>, Report<ProviderError>> {
            self.0.parse_response(response)
        }
    }

    #[tokio::test]
    async fn a_request_the_provider_cannot_build_is_reported_as_a_failure() {
        let coordinator = ProviderCoordinator::new(
            vec![RegisteredProvider::new(
                provider_config(""),
                UnbuildableProvider(echo_provider(SourceInput::Anonymous)),
            )],
            partners(),
            Duration::from_millis(200),
        )
        .expect("should build coordinator");
        let transport = CannedTransport::new(ok_reply);

        let results = run(&coordinator, &transport, &live_row(), &granting()).await;

        assert_eq!(
            only_status(&results),
            LookupStatus::RequestFailed,
            "should report a provider bug instead of a skip"
        );
    }

    /// An echo provider that generates its ID for the given source instead of
    /// looking it up.
    struct GeneratingProvider(EchoProvider, &'static str);

    impl IdentityProvider for GeneratingProvider {
        fn capabilities(&self) -> &ProviderCapabilities {
            self.0.capabilities()
        }

        fn build_request(
            &self,
            lookup: &LookupInput<'_>,
        ) -> Result<ProviderRequest, Report<ProviderError>> {
            self.0.build_request(lookup)
        }

        fn parse_response<'body>(
            &self,
            response: ProviderResponse<'body>,
        ) -> Result<LookupOutcome<'body>, Report<ProviderError>> {
            self.0.parse_response(response)
        }

        fn generate(&self, _lookup: &LookupInput<'_>) -> Option<Vec<ProviderEid<'static>>> {
            Some(vec![ProviderEid {
                source: Cow::Borrowed(self.1),
                inserter: None,
                matcher: None,
                mm: None,
                ext: None,
                uids: vec![ProviderUid {
                    id: Cow::Borrowed("generated-1"),
                    atype: None,
                    ext: None,
                    expiry: ProviderExpiry::Unspecified,
                    refresh: None,
                }],
            }])
        }
    }

    fn generating_coordinator_for(source: &'static str) -> ProviderCoordinator<GeneratingProvider> {
        ProviderCoordinator::new(
            vec![RegisteredProvider::new(
                provider_config(""),
                GeneratingProvider(echo_provider(SourceInput::Anonymous), source),
            )],
            partners(),
            Duration::from_millis(200),
        )
        .expect("should build coordinator")
    }

    #[tokio::test]
    async fn generated_id_is_used_only_for_a_due_unheld_source() {
        for (case, source, snapshot, generated, refresh) in [
            (
                "empty due source",
                "ids.example.com",
                live_row(),
                true,
                false,
            ),
            (
                "normalized source",
                "IDS.example.com",
                live_row(),
                true,
                false,
            ),
            (
                "refresh due on live UID",
                "ids.example.com",
                snapshot_holding(refreshable_record(900)).await,
                false,
                true,
            ),
            (
                "held live UID",
                "ids.example.com",
                snapshot_holding(provider_record("p-1")).await,
                false,
                false,
            ),
        ] {
            let coordinator = generating_coordinator_for(source);
            let transport = CannedTransport::new(ok_reply);

            let results = run(&coordinator, &transport, &snapshot, &granting()).await;

            let lookup = results.iter().next().expect("should report provider");
            let ids: Vec<_> = lookup
                .entries
                .iter()
                .flat_map(|(_, eids)| eids)
                .flat_map(KvEid::uids)
                .map(|uid| uid.id().as_str())
                .collect();
            if generated {
                assert!(
                    matches!(lookup.status, LookupStatus::Found { kept: 1, .. }),
                    "{case}: should keep generated ID"
                );
                assert_eq!(ids, ["generated-1"], "{case}: should store generated ID");
            } else if refresh {
                assert!(
                    !ids.contains(&"generated-1"),
                    "{case}: should not regenerate held UID"
                );
            } else {
                assert_eq!(
                    lookup.status,
                    LookupStatus::Skipped(SkipReason::NotDue),
                    "{case}: should keep held UID"
                );
            }
            assert_eq!(
                transport.sent.borrow().len(),
                usize::from(refresh),
                "{case}: should send only a required refresh"
            );
        }
    }

    /// An echo provider that makes no lookup.
    struct NoLookupProvider(EchoProvider);

    impl IdentityProvider for NoLookupProvider {
        fn capabilities(&self) -> &ProviderCapabilities {
            self.0.capabilities()
        }

        fn build_request(
            &self,
            _lookup: &LookupInput<'_>,
        ) -> Result<ProviderRequest, Report<ProviderError>> {
            Err(Report::new(ProviderError::NoLookup))
        }

        fn parse_response<'body>(
            &self,
            response: ProviderResponse<'body>,
        ) -> Result<LookupOutcome<'body>, Report<ProviderError>> {
            self.0.parse_response(response)
        }
    }

    /// A limiter that counts the checks it is asked for.
    #[derive(Default)]
    struct CountingLimiter(Cell<u32>);

    impl RateLimiter for CountingLimiter {
        fn exceeded(
            &self,
            _key: &str,
            _hourly_limit: u32,
        ) -> Result<bool, Report<TrustedServerError>> {
            self.0.set(self.0.get() + 1);
            Ok(false)
        }
    }

    #[tokio::test]
    async fn a_provider_making_no_lookup_spends_no_rate_limit() {
        let coordinator = ProviderCoordinator::new(
            vec![RegisteredProvider::new(
                provider_config("rate_limit_per_hour = 1"),
                NoLookupProvider(echo_provider(SourceInput::Anonymous)),
            )],
            partners(),
            Duration::from_millis(200),
        )
        .expect("should build coordinator");
        let transport = CannedTransport::new(ok_reply);
        let limiter = CountingLimiter::default();

        let results = run_with(&coordinator, &transport, &live_row(), &granting(), &limiter).await;

        assert_eq!(
            only_status(&results),
            LookupStatus::Skipped(SkipReason::NoLookup),
            "should skip a provider that makes no lookup rather than report a failure"
        );
        assert_eq!(limiter.0.get(), 0, "should not check the rate limit");
    }

    const SECOND_SOURCE: &str = "ids-b.example.com";

    /// A two-source provider: its cookie fills the first source and its
    /// lookup the second.
    struct TwoSourceProvider(EchoProvider);

    impl IdentityProvider for TwoSourceProvider {
        fn capabilities(&self) -> &ProviderCapabilities {
            self.0.capabilities()
        }

        fn build_request(
            &self,
            lookup: &LookupInput<'_>,
        ) -> Result<ProviderRequest, Report<ProviderError>> {
            self.0.build_request(lookup)
        }

        fn parse_response<'body>(
            &self,
            response: ProviderResponse<'body>,
        ) -> Result<LookupOutcome<'body>, Report<ProviderError>> {
            let mut outcome = self.0.parse_response(response)?;
            if let LookupOutcome::Found(eids) = &mut outcome {
                for eid in eids {
                    eid.source = Cow::Borrowed(SECOND_SOURCE);
                }
            }
            Ok(outcome)
        }

        fn read_request_cookies<'cookie>(
            &self,
            cookies: RequestCookies<'cookie>,
        ) -> CookieRead<'cookie> {
            self.0.read_request_cookies(cookies)
        }
    }

    fn two_source_coordinator<P: IdentityProvider>(
        wrap: impl FnOnce(TwoSourceProvider) -> P,
    ) -> ProviderCoordinator<P> {
        sources_coordinator(&["ids.example.com", SECOND_SOURCE], wrap)
    }

    /// A cookie provider claiming `sources`, each a partner.
    fn sources_coordinator<P: IdentityProvider>(
        sources: &[&str],
        wrap: impl FnOnce(TwoSourceProvider) -> P,
    ) -> ProviderCoordinator<P> {
        let mut provider = cookie_provider(SourceInput::Anonymous, Some("vendor_id"));
        provider.0.sources = sources
            .iter()
            .map(|source| SourceCapability {
                source: SourceDomain::try_from(*source).expect("should parse"),
                input: SourceInput::Anonymous,
            })
            .collect();
        let config: IdentityProviderConfig = toml::from_str(&format!(
            "id = \"example-provider\"\nkind = \"echo\"\nendpoint = \"https://ids.example.com/lookup\"\nallowed_domains = [\"ids.example.com\"]\nsources = {sources:?}\nrate_limit_per_hour = 1\n"
        ))
        .expect("should parse config");
        let partners: Vec<EcPartner> = sources
            .iter()
            .map(|source| {
                serde_json::from_value(serde_json::json!({
                    "name": source, "source_domain": source, "bidstream_enabled": true
                }))
                .expect("should build partner")
            })
            .collect();
        ProviderCoordinator::new(
            vec![RegisteredProvider::new(
                config,
                wrap(TwoSourceProvider(provider)),
            )],
            Arc::new(PartnerRegistry::from_config(&partners).expect("should build registry")),
            Duration::from_millis(200),
        )
        .expect("should build coordinator")
    }

    #[tokio::test]
    async fn a_server_opt_out_after_an_opt_back_in_supersedes_an_earlier_opt_back_in() {
        // Arrange: the provider's opt-out is remembered, and two navigations
        // dispatch against that row with a renewed cookie ID. The cookie
        // fills the first source and the vendor is asked for the second.
        // The first navigation's vendor reply finds an ID; the second's,
        // newer, reports the visitor opted out again.
        let coordinator = two_source_coordinator(|provider| provider);
        let provider = ProviderId::new("example-provider");
        let mut row = KvEntry::tombstone(1000);
        row.consent.ok = true;
        row.opt_outs
            .insert(provider.clone(), 1000 + 29 * 24 * 60 * 60);
        let dispatched = seeded_snapshot(&row).await;
        let opted_back_in = run_with_cookies(
            &coordinator,
            &CannedTransport::new(ok_reply),
            &dispatched,
            &granting(),
            &Limiter(false),
            "vendor_id=c-renewed",
        )
        .await;
        let opted_out_again = run_with_cookies(
            &coordinator,
            &CannedTransport::new(optout_reply),
            &dispatched,
            &granting(),
            &Limiter(false),
            "vendor_id=c-renewed",
        )
        .await;
        assert_eq!(
            opted_back_in
                .iter()
                .next()
                .expect("should report the provider")
                .opt_out,
            OptOutMemory::Forget,
            "should dispatch an opt-back-in"
        );

        // Act: the newer opt-out is written first, then the opt-back-in
        // dispatched before it.
        let Some(crate::ec::page_load::RowChange::Update { entry, .. }) =
            planned_change(&dispatched, &opted_out_again)
        else {
            panic!("should record the newer server opt-out")
        };
        let after_opt_out = seeded_snapshot(&entry).await;
        let stale = planned_change(&after_opt_out, &opted_back_in);
        let next_transport = CannedTransport::new(ok_reply);
        let next = run_with_cookies(
            &coordinator,
            &next_transport,
            &after_opt_out,
            &granting(),
            &Limiter(false),
            "vendor_id=c-renewed",
        )
        .await;

        // Assert
        assert!(
            stale.is_none(),
            "should not let an opt-back-in dispatched before the newer opt-out erase it"
        );
        assert!(
            entry.opted_out(&provider, UnixSeconds::new(1000))
                && !entry.ids.contains_key("ids.example.com")
                && !entry.ids.contains_key(SECOND_SOURCE),
            "should keep the newer opt-out and store no UID"
        );
        assert_eq!(
            only_status(&next),
            LookupStatus::Skipped(SkipReason::OptedOut),
            "should treat the cookie ID the newer opt-out knew as opted out"
        );
        assert!(
            next_transport.sent.borrow().is_empty(),
            "should not call the vendor again for the opted-out cookie ID"
        );
    }

    /// Plans the row change a navigation's results make, as finalize does.
    fn planned_change(
        snapshot: &EcKvSnapshot,
        results: &LookupResults,
    ) -> Option<crate::ec::page_load::RowChange> {
        planned_change_at(snapshot, results, UnixSeconds::new(1000))
    }

    fn planned_change_at(
        snapshot: &EcKvSnapshot,
        results: &LookupResults,
        now: UnixSeconds,
    ) -> Option<crate::ec::page_load::RowChange> {
        let partners: Vec<EcPartner> = ["ids.example.com", SECOND_SOURCE]
            .into_iter()
            .map(|source| {
                serde_json::from_value(serde_json::json!({
                    "name": source, "source_domain": source, "bidstream_enabled": true
                }))
                .expect("should build partner")
            })
            .collect();
        let registry = PartnerRegistry::from_config(&partners)
            .expect("should build registry")
            .with_stored_owner(
                "example-provider",
                &["ids.example.com", SECOND_SOURCE],
                None,
            );
        crate::ec::write_plan::plan_write(&crate::ec::write_plan::WritePlanInput {
            ec_id: EC_ID,
            snapshot,
            new_entry: None,
            browser_ingest: &[],
            lookups: results,
            registry: &registry,
            now,
            consent_refresh: None,
        })
    }

    /// Asserts that `results` leave the row's IDs as stored: an attempted
    /// lookup plans an update that records only its retry deadline,
    /// `retry_seconds` after the navigation, and a skip plans no write.
    fn assert_keeps_stored_ids(
        snapshot: &EcKvSnapshot,
        results: &LookupResults,
        retry_seconds: Option<u64>,
        context: &str,
    ) {
        let stored = snapshot.entry_for(EC_ID).expect("should hold a row");
        match (retry_seconds, planned_change(snapshot, results)) {
            (Some(seconds), Some(RowChange::Update { entry, .. })) => {
                assert_eq!(
                    entry.ids, stored.ids,
                    "should keep the stored IDs for {context}"
                );
                assert_eq!(
                    entry.retry_after.get(&ProviderId::new("example-provider")),
                    Some(&(1000 + seconds)),
                    "should record the retry deadline for {context}"
                );
            }
            (None, None) => {}
            (_, other) => {
                panic!("should plan a retry-only update or none for {context}: {other:?}")
            }
        }
    }

    /// Outcomes of a lookup that stores nothing, with a label for messages,
    /// whether the rate limit skips the lookup, and the retry interval an
    /// attempted lookup records.
    fn failed_outcomes() -> [(&'static str, Reply, bool, Option<u64>); 5] {
        [
            ("404", not_found_reply, false, Some(60 * 60)),
            ("timeout", timeout_reply, false, Some(5 * 60)),
            ("502", server_error_reply, false, Some(5 * 60)),
            ("invalid", invalid_reply, false, Some(5 * 60)),
            ("rate-limited", ok_reply, true, None),
        ]
    }

    struct CookieRequestFailure(TwoSourceProvider);

    impl IdentityProvider for CookieRequestFailure {
        fn capabilities(&self) -> &ProviderCapabilities {
            self.0.capabilities()
        }

        fn build_request(
            &self,
            _lookup: &LookupInput<'_>,
        ) -> Result<ProviderRequest, Report<ProviderError>> {
            Err(Report::new(ProviderError::Request))
        }

        fn parse_response<'body>(
            &self,
            response: ProviderResponse<'body>,
        ) -> Result<LookupOutcome<'body>, Report<ProviderError>> {
            self.0.parse_response(response)
        }

        fn read_request_cookies<'cookie>(
            &self,
            cookies: RequestCookies<'cookie>,
        ) -> CookieRead<'cookie> {
            self.0.read_request_cookies(cookies)
        }
    }

    #[tokio::test]
    async fn cookie_kept_with_request_build_failure_records_short_retry() {
        // Arrange
        let coordinator = two_source_coordinator(CookieRequestFailure);
        let transport = CannedTransport::new(ok_reply);
        let snapshot = live_row();

        // Act
        let results = run(&coordinator, &transport, &snapshot, &granting()).await;

        // Assert
        let Some(RowChange::Update { entry, .. }) = planned_change(&snapshot, &results) else {
            panic!("should save the cookie and retry deadline");
        };
        assert_eq!(
            entry.ids["ids.example.com"].uid, "c-1",
            "should retain cookie source"
        );
        assert!(
            transport.sent.borrow().is_empty(),
            "should not send a request that failed to build"
        );
        assert_eq!(
            entry.retry_after.get(&ProviderId::new("example-provider")),
            Some(&1300),
            "should retain request failure retry interval alongside cookie IDs"
        );
    }

    #[tokio::test]
    async fn cookie_ids_and_failed_lookup_keep_retry_memory_until_its_deadline() {
        for (reply, seconds) in [
            (not_found_reply as Reply, 60 * 60),
            (timeout_reply, 5 * 60),
            (server_error_reply, 5 * 60),
        ] {
            // Arrange
            let coordinator = two_source_coordinator(|provider| provider);
            let transport = CannedTransport::new(reply);
            let snapshot = live_row();
            let provider = ProviderId::new("example-provider");
            let deadline = 1000 + seconds;

            // Act
            let results = run(&coordinator, &transport, &snapshot, &granting()).await;

            // Assert
            let Some(RowChange::Update { entry, .. }) = planned_change(&snapshot, &results) else {
                panic!("should save the cookie ID and retry deadline");
            };
            assert_eq!(
                transport.sent.borrow().len(),
                1,
                "should attempt the unfilled source"
            );
            assert_eq!(
                entry.ids["ids.example.com"].uid, "c-1",
                "should retain the cookie ID"
            );
            assert_eq!(
                entry.retry_after.get(&provider),
                Some(&deadline),
                "should retain the actual lookup's retry interval"
            );
            let mut snapshot = EcKvSnapshot::Present {
                ec_id: EC_ID.to_owned(),
                entry: Box::new(entry),
                generation: Some(2),
            };

            for cookie in ["vendor_id=c-2", "vendor_id=c-3"] {
                // Act: a changed cookie arrives while the deadline is live.
                let transport = CannedTransport::new(ok_reply);
                let results = run_with_cookies_at(
                    &coordinator,
                    &transport,
                    &snapshot,
                    &granting(),
                    &Limiter(false),
                    cookie,
                    UnixSeconds::new(1001),
                )
                .await;

                // Assert
                assert!(
                    transport.sent.borrow().is_empty(),
                    "should suppress the unfilled source before its deadline"
                );
                let Some(RowChange::Update { entry, .. }) =
                    planned_change_at(&snapshot, &results, UnixSeconds::new(1001))
                else {
                    panic!("should save the changed cookie ID");
                };
                assert_eq!(
                    entry.retry_after.get(&provider),
                    Some(&deadline),
                    "should not clear or renew the deadline for cookie-only success"
                );
                snapshot = EcKvSnapshot::Present {
                    ec_id: EC_ID.to_owned(),
                    entry: Box::new(entry),
                    generation: Some(3),
                };
            }

            // Act: at the deadline the unfilled source is looked up again.
            let transport = CannedTransport::new(ok_reply);
            let now = UnixSeconds::new(deadline);
            let results = run_with_cookies_at(
                &coordinator,
                &transport,
                &snapshot,
                &granting(),
                &Limiter(false),
                "vendor_id=c-3",
                now,
            )
            .await;

            // Assert
            assert_eq!(
                transport.sent.borrow().len(),
                1,
                "should retry at the exact deadline"
            );
            // Plan a second before the deadline, so pruning cannot drop it
            // and only the success can clear it.
            let Some(RowChange::Update { entry, .. }) =
                planned_change_at(&snapshot, &results, UnixSeconds::new(deadline - 1))
            else {
                panic!("should save the successful lookup");
            };
            assert!(
                entry.ids.contains_key(SECOND_SOURCE),
                "should retain the successful lookup's ID"
            );
            assert!(
                !entry.retry_after.contains_key(&provider),
                "should clear retry memory after lookup success"
            );
        }
    }

    /// A consented row holding `retry_after` for the provider until 2000,
    /// and a live provider UID for each of `held` sources.
    async fn row_in_backoff(held: &[(&str, &str)]) -> EcKvSnapshot {
        let mut entry = KvEntry::tombstone(1000);
        entry.consent.ok = true;
        for (source, id) in held {
            entry.ids.insert((*source).to_owned(), provider_record(id));
        }
        entry
            .retry_after
            .insert(ProviderId::new("example-provider"), 2000);
        seeded_snapshot(&entry).await
    }

    #[tokio::test]
    async fn a_changed_cookie_during_retry_backoff_keeps_the_deadline() {
        // Arrange: the second source is due, but the provider is in backoff.
        let coordinator = two_source_coordinator(|provider| provider);
        let transport = CannedTransport::new(ok_reply);
        let snapshot = row_in_backoff(&[]).await;

        // Act
        let results = run(&coordinator, &transport, &snapshot, &granting()).await;

        // Assert
        assert!(
            transport.sent.borrow().is_empty(),
            "should not look up the due source during backoff"
        );
        let lookup = results.iter().next().expect("should report the provider");
        assert!(
            matches!(lookup.status, LookupStatus::Found { kept: 1, .. }),
            "should keep the cookie ID: {:?}",
            lookup.status
        );
        assert_eq!(
            lookup.retry,
            RetryAction::Preserve,
            "should leave the deadline of the skipped lookup alone"
        );
        let Some(RowChange::Update { entry, .. }) = planned_change(&snapshot, &results) else {
            panic!("should store the cookie ID");
        };
        assert_eq!(
            entry.ids["ids.example.com"].uid, "c-1",
            "should store the cookie ID"
        );
        assert_eq!(
            entry.retry_after.get(&ProviderId::new("example-provider")),
            Some(&2000),
            "should keep the live deadline"
        );
    }

    #[tokio::test]
    async fn a_cookie_only_update_keeps_the_deadline() {
        // Arrange: every source is held, so the changed cookie is the only result.
        let coordinator = cookie_coordinator();
        let transport = CannedTransport::new(ok_reply);
        let snapshot = row_in_backoff(&[("ids.example.com", "p-1")]).await;

        // Act
        let results = run(&coordinator, &transport, &snapshot, &granting()).await;

        // Assert
        assert!(transport.sent.borrow().is_empty(), "should send no lookup");
        let Some(RowChange::Update { entry, .. }) = planned_change(&snapshot, &results) else {
            panic!("should store the changed cookie ID");
        };
        assert_eq!(
            entry.ids["ids.example.com"].uid, "c-1",
            "should store the changed cookie ID"
        );
        assert_eq!(
            entry.retry_after.get(&ProviderId::new("example-provider")),
            Some(&2000),
            "should not clear the deadline for a cookie-only update"
        );
    }

    #[tokio::test]
    async fn an_unchanged_cookie_is_not_rewritten_while_another_source_is_due() {
        // Arrange: the row holds the cookie's UID; the second source is due.
        let coordinator = two_source_coordinator(|provider| provider);
        let snapshot = held_snapshot("c-1").await;

        for (label, reply, limited, retry_seconds) in failed_outcomes() {
            for cookies in ["vendor_id=c-1", ""] {
                let transport = CannedTransport::new(reply);

                // Act
                let results = run_with_cookies(
                    &coordinator,
                    &transport,
                    &snapshot,
                    &granting(),
                    &Limiter(limited),
                    cookies,
                )
                .await;

                // Assert
                assert_keeps_stored_ids(
                    &snapshot,
                    &results,
                    retry_seconds,
                    &format!("{label} with cookies `{cookies}`"),
                );
            }
        }
    }

    #[tokio::test]
    async fn a_dispatch_over_a_fully_held_row_plans_no_write() {
        // Arrange: every source holds a live UID, yet `any_due` still
        // dispatches the configured provider so it can read its cookies.
        let coordinator = cookie_coordinator();
        let snapshot = held_snapshot("c-1").await;
        assert!(
            coordinator.any_due(snapshot.entry_for(EC_ID), UnixSeconds::new(1000)),
            "should dispatch the configured provider"
        );

        for cookies in ["vendor_id=c-1", ""] {
            let transport = CannedTransport::new(ok_reply);

            // Act
            let results = run_with_cookies(
                &coordinator,
                &transport,
                &snapshot,
                &granting(),
                &Limiter(false),
                cookies,
            )
            .await;

            // Assert
            assert!(
                planned_change(&snapshot, &results).is_none(),
                "should plan no write with cookies `{cookies}`: {:?}",
                only_status(&results)
            );
            assert!(
                transport.sent.borrow().is_empty(),
                "should send no lookup with cookies `{cookies}`"
            );
        }
    }

    #[tokio::test]
    async fn a_failed_refresh_keeps_the_held_refresh_state() {
        // Arrange: the held UID's refresh is due and the cookie repeats it.
        let coordinator = coordinator_with(RegisteredProvider::new(
            provider_config("rate_limit_per_hour = 1"),
            cookie_provider(SourceInput::Anonymous, Some("vendor_id")),
        ));
        let snapshot = snapshot_holding(refreshable_record(900)).await;

        for (label, reply, limited, retry_seconds) in failed_outcomes() {
            for cookies in ["vendor_id=p-1", ""] {
                let transport = CannedTransport::new(reply);

                // Act
                let results = run_with_cookies(
                    &coordinator,
                    &transport,
                    &snapshot,
                    &granting(),
                    &Limiter(limited),
                    cookies,
                )
                .await;

                // Assert
                let lookup = results.iter().next().expect("should report the provider");
                assert!(
                    lookup.entries.is_empty(),
                    "should not replace the held record after {label}: {:?}",
                    lookup.status
                );
                assert_keeps_stored_ids(
                    &snapshot,
                    &results,
                    retry_seconds,
                    &format!("{label} with cookies `{cookies}`"),
                );
            }
        }
    }

    /// A cookie provider that keeps a stored UID outliving the cookie's.
    struct RefreshingCookieProvider(EchoProvider);

    impl IdentityProvider for RefreshingCookieProvider {
        fn capabilities(&self) -> &ProviderCapabilities {
            self.0.capabilities()
        }

        fn build_request(
            &self,
            lookup: &LookupInput<'_>,
        ) -> Result<ProviderRequest, Report<ProviderError>> {
            self.0.build_request(lookup)
        }

        fn parse_response<'body>(
            &self,
            response: ProviderResponse<'body>,
        ) -> Result<LookupOutcome<'body>, Report<ProviderError>> {
            self.0.parse_response(response)
        }

        fn read_request_cookies<'cookie>(
            &self,
            cookies: RequestCookies<'cookie>,
        ) -> CookieRead<'cookie> {
            self.0.read_request_cookies(cookies)
        }

        fn keeps_fresher_stored_uids(&self) -> bool {
            true
        }
    }

    fn record_until(id: &str, until: u64) -> KvPartnerId {
        let uid = KvUid::new(
            UidValue::try_from(id).expect("should build uid"),
            AgentType::try_from(3).expect("should build atype"),
            None,
            Some(ProviderId::new("example-provider")),
            Expiry::At(UnixSeconds::new(until)),
        );
        KvPartnerId::from_eids(
            vec![KvEid::new(EidFields::default(), vec![uid])],
            UnixSeconds::new(1000),
        )
        .expect("should build provider record")
    }

    #[tokio::test(flavor = "current_thread")]
    async fn refreshing_cookie_replaces_only_a_shorter_lived_stored_uid() {
        let coordinator = coordinator_with(RegisteredProvider::new(
            provider_config(""),
            RefreshingCookieProvider(cookie_provider(SourceInput::Anonymous, Some("vendor_id"))),
        ));
        // The incoming UID expires at 5000.
        for (case, stored_expiry, replace) in [
            ("stored UID lives longer", 6000, false),
            ("cookie UID lives longer", 4000, true),
        ] {
            let transport = CannedTransport::new(ok_reply);
            let snapshot = snapshot_holding(record_until("p-2", stored_expiry)).await;

            let results = run(&coordinator, &transport, &snapshot, &granting()).await;

            let status = only_status(&results);
            if replace {
                assert!(
                    matches!(status, LookupStatus::Found { kept: 1, .. }),
                    "{case}: should accept the cookie UID, got {status:?}"
                );
            } else {
                assert_eq!(
                    status,
                    LookupStatus::Skipped(SkipReason::NotDue),
                    "{case}: should keep refreshed UID"
                );
            }
            assert!(
                transport.sent.borrow().is_empty(),
                "{case}: should resolve locally"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn collected_results_keep_a_fresher_uid_stored_after_dispatch() {
        // Arrange: dispatch reads a row whose UID expires before the cookie's
        // (5000), so the cookie UID is collected. A newer request then stores
        // a UID that outlives it before this navigation's write is planned.
        let refreshing = coordinator_with(RegisteredProvider::new(
            provider_config(""),
            RefreshingCookieProvider(cookie_provider(SourceInput::Anonymous, Some("vendor_id"))),
        ));
        let plain = cookie_coordinator();
        let dispatched = snapshot_holding(record_until("p-2", 4000)).await;
        let refreshed = snapshot_holding(record_until("fresh", 6000)).await;
        let transport = CannedTransport::new(ok_reply);

        // Act
        let kept = run(&refreshing, &transport, &dispatched, &granting()).await;
        let replaced = run(&plain, &transport, &dispatched, &granting()).await;

        // Assert
        for (case, results) in [("with the rule", &kept), ("without the rule", &replaced)] {
            let status = only_status(results);
            assert!(
                matches!(status, LookupStatus::Found { kept: 1, .. }),
                "{case}: should collect the cookie UID, got {status:?}"
            );
        }
        assert!(
            planned_change(&refreshed, &kept).is_none(),
            "should keep the UID the newer request stored over the collected cookie UID"
        );
        let Some(crate::ec::page_load::RowChange::Update { entry, .. }) =
            planned_change(&refreshed, &replaced)
        else {
            panic!("should write the cookie UID of a provider without the rule");
        };
        assert_eq!(
            entry.ids["ids.example.com"].uid, "c-1",
            "should replace the stored UID for a provider without the rule"
        );
    }

    /// A cookie provider whose live stored UID wins over any cookie UID.
    struct StoredWinsCookieProvider(EchoProvider);

    impl IdentityProvider for StoredWinsCookieProvider {
        fn capabilities(&self) -> &ProviderCapabilities {
            self.0.capabilities()
        }

        fn build_request(
            &self,
            lookup: &LookupInput<'_>,
        ) -> Result<ProviderRequest, Report<ProviderError>> {
            self.0.build_request(lookup)
        }

        fn parse_response<'body>(
            &self,
            response: ProviderResponse<'body>,
        ) -> Result<LookupOutcome<'body>, Report<ProviderError>> {
            self.0.parse_response(response)
        }

        fn read_request_cookies<'cookie>(
            &self,
            cookies: RequestCookies<'cookie>,
        ) -> CookieRead<'cookie> {
            self.0.read_request_cookies(cookies)
        }

        fn keeps_stored_uids(&self) -> bool {
            true
        }
    }

    #[tokio::test]
    async fn legacy_single_yields_to_a_provider_cookie_without_generation() {
        // This provider has no generator, as SharedID with generate=false.
        let coordinator = coordinator_with(RegisteredProvider::new(
            provider_config(""),
            StoredWinsCookieProvider(cookie_provider(SourceInput::Anonymous, Some("vendor_id"))),
        ));
        let legacy = "11111111-1111-4111-8111-111111111111";
        let incoming = "22222222-2222-4222-8222-222222222222";
        let snapshot = snapshot_holding(KvPartnerId::single(legacy)).await;
        let transport = CannedTransport::new(timeout_reply);

        let results = run_with_cookies(
            &coordinator,
            &transport,
            &snapshot,
            &granting(),
            &Limiter(false),
            &format!("vendor_id={incoming}"),
        )
        .await;

        let ids: Vec<_> = results
            .iter()
            .flat_map(|lookup| &lookup.entries)
            .flat_map(|(_, eids)| eids)
            .flat_map(KvEid::uids)
            .map(|uid| uid.id().as_str())
            .collect();
        assert_eq!(
            ids,
            [incoming],
            "should replace the expired legacy single from the provider cookie"
        );
        assert!(
            transport.sent.borrow().is_empty(),
            "should use the cookie without an outbound lookup"
        );
        assert!(
            planned_change(&snapshot, &results).is_some(),
            "should plan the provider-written replacement"
        );
    }

    #[tokio::test]
    async fn a_different_cookie_does_not_replace_a_stored_uid_that_wins() {
        // Arrange: the row holds a live UID that outlives the cookie's.
        let coordinator = coordinator_with(RegisteredProvider::new(
            provider_config(""),
            StoredWinsCookieProvider(cookie_provider(SourceInput::Anonymous, Some("vendor_id"))),
        ));
        let transport = CannedTransport::new(ok_reply);

        // Act
        let results = run(
            &coordinator,
            &transport,
            &snapshot_holding(record_until("stored-id", 4000)).await,
            &granting(),
        )
        .await;

        // Assert
        assert!(
            !matches!(only_status(&results), LookupStatus::Found { .. }),
            "should keep the stored UID over a different cookie: {:?}",
            only_status(&results)
        );
    }

    #[tokio::test]
    async fn a_cookie_changing_only_the_agent_type_is_rewritten() {
        let coordinator = cookie_coordinator();
        let transport = CannedTransport::new(ok_reply);
        let uid = KvUid::new(
            UidValue::try_from("c-1").expect("should build uid"),
            AgentType::try_from(1).expect("should build atype"),
            None,
            Some(ProviderId::new("example-provider")),
            Expiry::Never,
        );
        let record = KvPartnerId::from_eids(
            vec![KvEid::new(EidFields::default(), vec![uid])],
            UnixSeconds::new(1000),
        )
        .expect("should build provider record");

        let results = run(
            &coordinator,
            &transport,
            &snapshot_holding(record).await,
            &granting(),
        )
        .await;

        assert!(
            matches!(only_status(&results), LookupStatus::Found { kept: 1, .. }),
            "should store a cookie UID whose agent type changed"
        );
    }

    /// A two-source provider whose cookie source is excluded where GDPR
    /// applies.
    struct CookieSourceExcluded(TwoSourceProvider);

    impl IdentityProvider for CookieSourceExcluded {
        fn capabilities(&self) -> &ProviderCapabilities {
            self.0.capabilities()
        }

        fn build_request(
            &self,
            lookup: &LookupInput<'_>,
        ) -> Result<ProviderRequest, Report<ProviderError>> {
            self.0.build_request(lookup)
        }

        fn parse_response<'body>(
            &self,
            response: ProviderResponse<'body>,
        ) -> Result<LookupOutcome<'body>, Report<ProviderError>> {
            self.0.parse_response(response)
        }

        fn read_request_cookies<'cookie>(
            &self,
            cookies: RequestCookies<'cookie>,
        ) -> CookieRead<'cookie> {
            self.0.read_request_cookies(cookies)
        }

        fn excluded_where_gdpr_applies(&self, source: &SourceDomain) -> bool {
            source.as_str() == "ids.example.com"
        }
    }

    /// A two-source provider whose cookies hold nothing and whose reply
    /// names only the source excluded where GDPR applies.
    struct ReplyNamesExcludedSource(TwoSourceProvider);

    impl IdentityProvider for ReplyNamesExcludedSource {
        fn capabilities(&self) -> &ProviderCapabilities {
            self.0.capabilities()
        }

        fn build_request(
            &self,
            lookup: &LookupInput<'_>,
        ) -> Result<ProviderRequest, Report<ProviderError>> {
            self.0.build_request(lookup)
        }

        fn parse_response<'body>(
            &self,
            response: ProviderResponse<'body>,
        ) -> Result<LookupOutcome<'body>, Report<ProviderError>> {
            self.0.0.parse_response(response)
        }

        fn read_request_cookies<'cookie>(
            &self,
            _cookies: RequestCookies<'cookie>,
        ) -> CookieRead<'cookie> {
            CookieRead::Absent
        }

        fn excluded_where_gdpr_applies(&self, source: &SourceDomain) -> bool {
            source.as_str() == "ids.example.com"
        }
    }

    #[tokio::test]
    async fn a_lookup_finding_only_excluded_ids_records_the_one_hour_miss() {
        // Arrange
        let coordinator = two_source_coordinator(ReplyNamesExcludedSource);
        let transport = CannedTransport::new(ok_reply);
        let snapshot = live_row();

        // Act
        let results = run(&coordinator, &transport, &snapshot, &tcf_consent(vec![])).await;

        // Assert
        assert_eq!(
            transport.sent.borrow().len(),
            1,
            "should look up the source that is not excluded"
        );
        let lookup = results.iter().next().expect("should report the provider");
        assert_eq!(
            lookup.status,
            LookupStatus::NoMatch,
            "should count a reply of excluded IDs as a miss"
        );
        assert_eq!(
            lookup.retry,
            RetryAction::NoMatch,
            "should schedule the miss interval, not clear the deadline"
        );
        let Some(RowChange::Update { entry, .. }) = planned_change(&snapshot, &results) else {
            panic!("should persist the miss");
        };
        assert_eq!(
            entry.retry_after.get(&ProviderId::new("example-provider")),
            Some(&(1000 + 60 * 60)),
            "should record the one-hour miss interval"
        );
    }

    #[tokio::test]
    async fn filtering_cookie_ids_preserves_the_failed_lookups_retry_interval() {
        for reply in [timeout_reply as Reply, server_error_reply] {
            // Arrange
            let coordinator = two_source_coordinator(CookieSourceExcluded);
            let transport = CannedTransport::new(reply);
            let snapshot = live_row();

            // Act
            let results = run(&coordinator, &transport, &snapshot, &tcf_consent(vec![])).await;

            // Assert
            let lookup = results.iter().next().expect("should report the provider");
            assert!(
                lookup.entries.is_empty(),
                "should filter the excluded cookie source"
            );
            assert_eq!(
                lookup.status,
                LookupStatus::NoMatch,
                "should recount the filtered IDs"
            );
            let Some(RowChange::Update { entry, .. }) = planned_change(&snapshot, &results) else {
                panic!("should persist the failed lookup's retry deadline");
            };
            assert_eq!(
                entry.retry_after.get(&ProviderId::new("example-provider")),
                Some(&1300),
                "should retain five minutes rather than converting failure to a one-hour miss"
            );
        }
    }

    #[tokio::test]
    async fn excluded_cookie_ids_alone_record_no_retry_deadline() {
        // Arrange: the cookie fills only the excluded source, and the other
        // source holds a live UID, so no lookup is made.
        let coordinator = two_source_coordinator(CookieSourceExcluded);
        let transport = CannedTransport::new(ok_reply);
        let mut entry = KvEntry::tombstone(1000);
        entry.consent.ok = true;
        entry
            .ids
            .insert(SECOND_SOURCE.to_owned(), provider_record("p-2"));
        let snapshot = seeded_snapshot(&entry).await;

        // Act
        let results = run(&coordinator, &transport, &snapshot, &tcf_consent(vec![])).await;

        // Assert
        assert!(transport.sent.borrow().is_empty(), "should send no lookup");
        let lookup = results.iter().next().expect("should report the provider");
        assert_eq!(
            lookup.retry,
            RetryAction::Preserve,
            "should not treat filtered cookie IDs as a lookup miss"
        );
        assert!(
            planned_change(&snapshot, &results).is_none(),
            "should plan no write for a cookie-only result that exclusion empties"
        );
    }

    const THIRD_SOURCE: &str = "ids-c.example.com";

    /// A three-source provider whose cookie fills the first source and whose
    /// lookup reply names only the third, which is excluded where GDPR
    /// applies.
    struct ReplyNamesExcludedThirdSource(TwoSourceProvider);

    impl IdentityProvider for ReplyNamesExcludedThirdSource {
        fn capabilities(&self) -> &ProviderCapabilities {
            self.0.capabilities()
        }

        fn build_request(
            &self,
            lookup: &LookupInput<'_>,
        ) -> Result<ProviderRequest, Report<ProviderError>> {
            self.0.build_request(lookup)
        }

        fn parse_response<'body>(
            &self,
            response: ProviderResponse<'body>,
        ) -> Result<LookupOutcome<'body>, Report<ProviderError>> {
            let mut outcome = self.0.0.parse_response(response)?;
            if let LookupOutcome::Found(eids) = &mut outcome {
                for eid in eids {
                    eid.source = Cow::Borrowed(THIRD_SOURCE);
                }
            }
            Ok(outcome)
        }

        fn read_request_cookies<'cookie>(
            &self,
            cookies: RequestCookies<'cookie>,
        ) -> CookieRead<'cookie> {
            self.0.read_request_cookies(cookies)
        }

        fn excluded_where_gdpr_applies(&self, source: &SourceDomain) -> bool {
            source.as_str() == THIRD_SOURCE
        }
    }

    #[tokio::test]
    async fn cookie_ids_do_not_hide_a_lookup_that_found_only_excluded_ids() {
        // Arrange: the cookie fills the first source and the second is
        // looked up, but the reply names only the excluded third.
        let coordinator = sources_coordinator(
            &["ids.example.com", SECOND_SOURCE, THIRD_SOURCE],
            ReplyNamesExcludedThirdSource,
        );
        let transport = CannedTransport::new(ok_reply);
        let snapshot = live_row();

        // Act
        let results = run(&coordinator, &transport, &snapshot, &tcf_consent(vec![])).await;

        // Assert
        assert_eq!(
            *transport.sent.borrow(),
            ["https://ids.example.com/lookup?due=1"],
            "should look up only the second source"
        );
        let lookup = results.iter().next().expect("should report the provider");
        assert!(
            matches!(lookup.status, LookupStatus::Found { kept: 1, .. }),
            "should keep the cookie ID: {:?}",
            lookup.status
        );
        assert_eq!(
            lookup.retry,
            RetryAction::NoMatch,
            "should record the lookup's miss beside the cookie ID"
        );
        let Some(RowChange::Update { entry, .. }) = planned_change(&snapshot, &results) else {
            panic!("should store the cookie ID and the miss");
        };
        assert_eq!(
            entry.ids["ids.example.com"].uid, "c-1",
            "should store the cookie ID"
        );
        assert!(
            !entry.ids.contains_key(THIRD_SOURCE),
            "should not store the excluded source"
        );
        assert_eq!(
            entry.retry_after.get(&ProviderId::new("example-provider")),
            Some(&(1000 + 60 * 60)),
            "should record the one-hour miss interval"
        );
    }

    #[tokio::test]
    async fn an_excluded_source_is_neither_collected_nor_kept_where_gdpr_applies() {
        // Arrange
        let coordinator = two_source_coordinator(CookieSourceExcluded);
        let transport = CannedTransport::new(ok_reply);

        // Act
        let results = run(&coordinator, &transport, &live_row(), &tcf_consent(vec![])).await;

        // Assert
        let lookup = results.iter().next().expect("should report the provider");
        let sources: Vec<&str> = lookup
            .entries
            .iter()
            .map(|(source, _)| source.as_str())
            .collect();
        assert_eq!(
            sources,
            [SECOND_SOURCE],
            "should keep only the source that is not excluded"
        );
        assert_eq!(
            lookup.cleared,
            [SourceDomain::try_from("ids.example.com").expect("should parse")],
            "should remove the excluded source from the row"
        );
    }

    #[tokio::test]
    async fn renamed_owner_is_due_without_receiving_the_previous_owners_uid() {
        // Arrange: the row holds a live UID of the provider's former ID.
        let coordinator = inspecting_coordinator(0);
        let transport = CannedTransport::new(ok_reply);
        let snapshot = snapshot_holding(refreshable_record_owned_by("old-provider", 2000)).await;

        // Act
        let results = run(&coordinator, &transport, &snapshot, &granting()).await;

        // Assert
        assert!(
            matches!(only_status(&results), LookupStatus::Found { .. }),
            "should look up the new owner despite the old owner's live UID"
        );
        assert_eq!(
            transport.sent.borrow().len(),
            1,
            "should contact the new provider"
        );
    }

    #[tokio::test]
    async fn renamed_generated_provider_does_not_inherit_the_old_uid() {
        // Arrange
        let coordinator = generating_coordinator_for("ids.example.com");
        let transport = CannedTransport::new(ok_reply);

        // Act
        let results = run(
            &coordinator,
            &transport,
            &snapshot_holding(refreshable_record_owned_by("old-provider", 2000)).await,
            &granting(),
        )
        .await;

        // Assert
        let lookup = results
            .iter()
            .next()
            .expect("should have a generation result");
        assert!(
            matches!(lookup.status, LookupStatus::Found { .. }),
            "should generate for the renamed owner"
        );
        assert_eq!(
            lookup.entries[0].1[0].uids()[0].id().as_str(),
            "generated-1",
            "should issue a new UID instead of inheriting the old one"
        );
        assert!(
            transport.sent.borrow().is_empty(),
            "should generate without a network lookup"
        );
    }

    #[tokio::test]
    async fn same_cookie_value_is_acquired_again_when_its_owner_changes() {
        // Arrange: the row holds the cookie's value under the former owner.
        let coordinator = cookie_coordinator();
        let record: KvPartnerId = serde_json::from_value(serde_json::json!({
            "uid": "c-1",
            "eids": [{"uids": [{
                "id": "c-1",
                "atype": EcPartner::default_openrtb_atype(),
                "owner": "old-provider",
                "exp": 5000
            }]}]
        }))
        .expect("should build the old owner's record");
        let transport = CannedTransport::new(ok_reply);

        // Act
        let results = run_with_cookies(
            &coordinator,
            &transport,
            &snapshot_holding(record).await,
            &granting(),
            &Limiter(false),
            "vendor_id=c-1",
        )
        .await;

        // Assert
        let lookup = results
            .iter()
            .next()
            .expect("should acquire the cookie UID");
        assert!(
            matches!(lookup.status, LookupStatus::Found { .. }),
            "should acquire for the new owner"
        );
        assert_eq!(
            lookup.entries[0].1[0].uids()[0].owner(),
            Some(&ProviderId::new("example-provider")),
            "should record the new owner"
        );
        assert!(
            transport.sent.borrow().is_empty(),
            "should use the new owner's cookie without a needless lookup"
        );
    }

    #[tokio::test]
    async fn another_owners_later_expiry_does_not_suppress_the_new_cookie() {
        // Arrange: the former owner's stored UID outlives the new cookie.
        let snapshot = snapshot_holding(refreshable_record_owned_by("old-provider", 2000)).await;
        let uid = KvUid::new(
            UidValue::try_from("new-uid").expect("should build UID"),
            AgentType::try_from(1).expect("should build atype"),
            None,
            Some(ProviderId::new("example-provider")),
            Expiry::At(UnixSeconds::new(2000)),
        );
        let eids = vec![KvEid::new(EidFields::default(), vec![uid])];

        // Act
        let outlives = stored_outlives_incoming(
            snapshot.entry_for(EC_ID),
            &SourceDomain::try_from("ids.example.com").expect("should build source"),
            &eids,
            UnixSeconds::new(1000),
        );

        // Assert
        assert!(
            !outlives,
            "should not compare cookie age against a different owner"
        );
    }
}
