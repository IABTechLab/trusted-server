//! In-memory partner registry built from `[[ec.partners]]` configuration.
//!
//! Replaces the previous KV-backed partner store with a startup-validated,
//! in-memory registry. `HashMap` indexes provide O(1)
//! lookup by source domain and API key hash.

use std::collections::{HashMap, HashSet};
use std::num::NonZeroU16;
use std::time::Duration;

use error_stack::{Report, ResultExt as _};
use http::HeaderValue;

use crate::consent::jurisdiction::Jurisdiction;
use crate::consent::{ConsentContext, tcf_vendor_consent_denied};
use crate::ec::provider_defaults::KIND_DEFAULTS;
use crate::error::TrustedServerError;
use crate::redacted::Redacted;
use crate::settings::{Ec, EcPartner, UidLifetimeDays};

use super::eid_types::{ProviderId, UnixSeconds};
use super::kv_types::{KvEntry, KvUid};
use super::partner::{hash_api_key, normalize_partner_source_domain};
use super::sharedid::{
    LEGACY_SHAREDID_SOURCE, SHAREDID_SOURCE, canonical_source, is_sharedid_source,
};

/// Provider kind under which pull-sync partners run as identity providers.
pub const PULL_SYNC_KIND: &str = "pull-sync";

/// Prefix of every generated pull-sync provider ID, reserved so a configured
/// provider cannot share an ID with one.
pub const PULL_SYNC_PROVIDER_ID_PREFIX: &str = "pull-sync:";

/// The generated provider ID of the pull-sync partner for `source_domain`.
#[must_use]
pub fn pull_sync_provider_id(source_domain: &str) -> String {
    format!("{PULL_SYNC_PROVIDER_ID_PREFIX}{source_domain}")
}

/// Minimum length for inbound partner Bearer API tokens.
pub const MIN_API_TOKEN_LENGTH: usize = 32;

/// Runtime-ready partner configuration with precomputed API key hash.
#[derive(Debug, Clone)]
pub struct PartnerConfig {
    /// Human-readable partner name.
    pub name: String,
    /// Canonical `OpenRTB` EID source domain and EC KV `ids` key.
    pub source_domain: String,
    /// `OpenRTB` `atype` value.
    pub openrtb_atype: i32,
    /// Whether this partner's UIDs appear in auction `user.eids`.
    pub bidstream_enabled: bool,
    /// Whether this partner's provider-written UIDs are mirrored to the
    /// JS-readable `__Host-ts-eids-mirror` cookie.
    pub mirror_enabled: bool,
    /// SHA-256 hex of the partner's API token, when inbound API access is enabled.
    pub api_key_hash: Option<String>,
    /// Max batch sync API requests per partner per minute.
    pub batch_rate_limit: u32,
    /// Whether server-to-server pull sync is enabled.
    pub pull_sync_enabled: bool,
    /// URL to call for pull sync.
    pub pull_sync_url: Option<String>,
    /// Allowlist of domains TS may call for this partner's pull sync.
    pub pull_sync_allowed_domains: Vec<String>,
    /// Legacy seconds between pull sync refreshes retained for config compatibility.
    ///
    /// Pull sync currently fills missing partner UIDs only, so this value is
    /// not used to refresh existing UIDs.
    pub pull_sync_ttl_sec: u64,
    /// Max pull sync calls per EC hash per partner per hour.
    pub pull_sync_rate_limit: u32,
    /// Outbound bearer token for pull sync requests.
    pub ts_pull_token: Option<Redacted<String>>,
    /// The partner's own TCF vendor ID ([`EcPartner::tcf_vendor_id`]).
    pub tcf_vendor_id: Option<NonZeroU16>,
    /// Whether the partner runs pull sync as an identity provider
    /// ([`EcPartner::runs_pull_sync`]). Browser ingest and batch sync still
    /// fill its source.
    pub runs_pull_sync: bool,
    /// The enabled provider claiming this exact source, if any. Ownership is
    /// unique per exact source; `SharedID` aliases can have distinct owners.
    owner_provider_id: Option<ProviderId>,
    /// TCF vendor IDs of the configured providers, enabled or disabled, that
    /// claim this source. Its UIDs, owned or not, leave the server, and new
    /// browser-supplied ones are stored, only while every one of these vendors
    /// has consent.
    pub owner_tcf_vendor_ids: Vec<NonZeroU16>,
    /// Whether a configured provider, enabled or disabled, excludes this
    /// source where GDPR applies. For a visitor whose jurisdiction is GDPR its
    /// UIDs then never leave the server, and no new browser-supplied one is
    /// stored.
    pub excluded_where_gdpr_applies: bool,
    /// Configured `uid_lifetime_days`, when the partner sets one.
    pub uid_lifetime_days: Option<UidLifetimeDays>,
    /// Whether an enabled provider that writes stable UIDs claims this
    /// source ([`PartnerRegistry::mark_stable_uids`]).
    pub stable_uids: bool,
}

impl PartnerConfig {
    /// How long a UID a provider writes for this source is kept, when the
    /// source has a lifetime of its own.
    ///
    /// The configured `uid_lifetime_days` wins. Without one, a stable source
    /// keeps its UIDs for [`UidLifetimeDays::STABLE`]: a source marked with
    /// [`PartnerRegistry::mark_stable_uids`], or the source of a partner with
    /// a `pull_sync_url` that no enabled provider owns. That holds while pull
    /// sync is turned off too, as its owner stays configured, so the UIDs it
    /// pulled keep their lifetime. A pull-sync UID states no expiry, so it
    /// is kept for this lifetime and pulled again after it. `None` means the
    /// provider's stated expiry applies, up to the 30-day default, which also
    /// bounds a UID with no stated expiry.
    #[must_use]
    pub fn uid_lifetime(&self) -> Option<Duration> {
        let pull_sync_source = self.pull_sync_url.is_some() && self.owner_provider_id.is_none();
        let stable = self.stable_uids || pull_sync_source;
        self.uid_lifetime_days
            .or(stable.then_some(UidLifetimeDays::STABLE))
            .map(UidLifetimeDays::as_duration)
    }

    /// Whether any enabled owner has an active opt-out in this row.
    #[must_use]
    pub(crate) fn owner_opted_out(&self, entry: &KvEntry, now: UnixSeconds) -> bool {
        self.owner_provider_id
            .as_ref()
            .is_some_and(|owner| entry.opted_out(owner, now))
    }

    /// Every TCF vendor that gates this source: the partner's own vendor and
    /// those of the providers that claim the source.
    pub fn gating_tcf_vendor_ids(&self) -> impl Iterator<Item = NonZeroU16> + '_ {
        self.tcf_vendor_id
            .into_iter()
            .chain(self.owner_tcf_vendor_ids.iter().copied())
    }

    /// Whether the effective TCF consent denies any vendor that gates this
    /// source ([`Self::gating_tcf_vendor_ids`]).
    #[must_use]
    pub fn owner_vendor_consent_denied(&self, consent: &ConsentContext) -> bool {
        self.gating_tcf_vendor_ids()
            .any(|vendor| tcf_vendor_consent_denied(consent, vendor))
    }

    /// Whether this source's UIDs are withheld because a provider excludes it
    /// and the visitor's jurisdiction is GDPR.
    #[must_use]
    pub fn excluded_for(&self, consent: &ConsentContext) -> bool {
        self.excluded_where_gdpr_applies && matches!(consent.jurisdiction, Jurisdiction::Gdpr)
    }

    /// Whether consent keeps a browser-supplied UID of this source out of
    /// storage and out of bidder requests: a vendor that gates the source
    /// ([`Self::gating_tcf_vendor_ids`]) is denied consent, or a provider
    /// excludes the source under GDPR.
    #[must_use]
    pub fn withheld_by_consent(&self, consent: &ConsentContext) -> bool {
        self.owner_vendor_consent_denied(consent) || self.excluded_for(consent)
    }
}

/// Configuration for every provider owner, disabled instances included.
/// Duplicate disabled IDs retain all matching vendor gates instead of
/// overwriting the enabled instance's policy.
#[derive(Debug, Clone, Default)]
struct ConfiguredProviders(HashMap<ProviderId, Vec<ConfiguredOwner>>);

#[derive(Debug, Clone)]
struct ConfiguredOwner {
    sources: HashSet<String>,
    vendor: Option<NonZeroU16>,
}

impl ConfiguredProviders {
    /// Adds the configured identity providers, including disabled instances.
    ///
    /// An entry with a reserved pull-sync owner ID is skipped: that owner is
    /// configured only by its partner's `pull_sync_url`, so removing the URL
    /// withholds what it pulled.
    fn register_identity_providers(&mut self, ec: &Ec) {
        for provider in ec
            .identity_providers
            .iter()
            .filter(|provider| !provider.id.starts_with(PULL_SYNC_PROVIDER_ID_PREFIX))
        {
            self.insert(
                ProviderId::new(&provider.id),
                provider.sources.iter().map(String::as_str),
                provider.tcf_vendor_id,
            );
        }
    }

    fn insert<'s>(
        &mut self,
        owner: ProviderId,
        sources: impl IntoIterator<Item = &'s str>,
        vendor: Option<NonZeroU16>,
    ) {
        self.0.entry(owner).or_default().push(ConfiguredOwner {
            sources: sources
                .into_iter()
                .filter_map(|source| normalize_partner_source_domain(source).ok())
                .collect(),
            vendor,
        });
    }

    /// Configured instances of `owner` that claim `source`.
    fn claiming<'a>(
        &'a self,
        owner: &ProviderId,
        source: &'a str,
    ) -> impl Iterator<Item = &'a ConfiguredOwner> {
        self.0
            .get(owner)
            .into_iter()
            .flatten()
            .filter(move |policy| Self::claims(&policy.sources, source))
    }

    /// Whether `uid` may stay stored for `source`: it has no recorded owner,
    /// or a configured instance of its owner still claims `source`.
    fn contains_uid(&self, source: &str, uid: &KvUid) -> bool {
        uid.owner()
            .is_none_or(|owner| self.claiming(owner, source).next().is_some())
    }

    /// Whether `uid` may leave the server for `source`: it may stay stored,
    /// and every configured instance of its owner that claims `source` has
    /// its TCF vendor's consent.
    fn allows(&self, source: &str, uid: &KvUid, consent: &ConsentContext) -> bool {
        self.contains_uid(source, uid)
            && uid.owner().is_none_or(|owner| {
                self.claiming(owner, source).all(|policy| {
                    policy
                        .vendor
                        .is_none_or(|vendor| !tcf_vendor_consent_denied(consent, vendor))
                })
            })
    }

    /// Whether `sources` claims `source`; either `SharedID` source claims both.
    fn claims(sources: &HashSet<String>, source: &str) -> bool {
        sources.contains(source)
            || (is_sharedid_source(source)
                && sources.iter().any(|claimed| is_sharedid_source(claimed)))
    }
}

/// In-memory partner registry with O(1) lookups by source domain and API key hash.
///
/// Built once at startup from `[[ec.partners]]` in `trusted-server.toml`.
/// All validation (source-domain format, duplicate detection, API token
/// uniqueness, pull sync consistency) happens during construction.
#[derive(Debug, Clone)]
pub struct PartnerRegistry {
    by_source_domain: HashMap<String, PartnerConfig>,
    by_api_key_hash: HashMap<String, String>,
    /// Normalized source domains in `[[ec.partners]]` order.
    order: Vec<String>,
    /// Every configured provider owner, disabled ones included.
    providers: ConfiguredProviders,
}

impl PartnerRegistry {
    /// Whether consent keeps a browser-supplied UID for `source` out of
    /// storage, see [`PartnerConfig::withheld_by_consent`]. Either `SharedID`
    /// source also follows the gate of the source it is sent as.
    pub(crate) fn source_withheld_by_consent(
        &self,
        source: &str,
        consent: &ConsentContext,
    ) -> bool {
        [source, canonical_source(source)]
            .into_iter()
            .any(|source| {
                self.get(source)
                    .is_some_and(|partner| partner.withheld_by_consent(consent))
            })
    }

    /// Checks all enabled owners of the emitted source, including `SharedID` aliases.
    pub(crate) fn source_owner_opted_out(
        &self,
        source: &str,
        entry: &KvEntry,
        now: UnixSeconds,
    ) -> bool {
        self.source_owners(source)
            .into_iter()
            .flatten()
            .any(|partner| partner.owner_opted_out(entry, now))
    }

    /// Whether an enabled provider owns the emitted source or its `SharedID` alias.
    pub(crate) fn source_has_enabled_provider_owner(&self, source: &str) -> bool {
        self.source_owners(source)
            .into_iter()
            .flatten()
            .any(|partner| partner.owner_provider_id.is_some())
    }

    /// Latest remembered deadline for an enabled owner of this source or alias.
    pub(crate) fn source_owner_opt_out_until(
        &self,
        source: &str,
        entry: &KvEntry,
    ) -> Option<UnixSeconds> {
        self.source_owners(source)
            .into_iter()
            .flatten()
            .filter_map(|partner| partner.owner_provider_id.as_ref())
            .filter_map(|owner| entry.opt_outs.get(owner).copied())
            .max()
            .map(UnixSeconds::new)
    }

    fn source_owners(&self, source: &str) -> [Option<&PartnerConfig>; 2] {
        // Both stored SharedID spellings emit one canonical bidder namespace.
        // Keep unrelated domains on their existing exact normalized lookup.
        if is_sharedid_source(source.trim().trim_end_matches('.')) {
            [self.get(SHAREDID_SOURCE), self.get(LEGACY_SHAREDID_SOURCE)]
        } else {
            [self.get(source), None]
        }
    }

    /// Validates partner structure without inspecting secret values.
    ///
    /// This is the push-time half of partner validation. API-token length,
    /// placeholder, and collision checks remain in [`Self::from_config`],
    /// after secret references have been resolved.
    ///
    /// # Errors
    ///
    /// Returns [`TrustedServerError::Configuration`] when non-secret partner
    /// structure is invalid.
    pub fn validate_config_for_deploy(
        partners: &[EcPartner],
    ) -> Result<(), Report<TrustedServerError>> {
        let mut source_domains = HashSet::with_capacity(partners.len());
        let mut api_token_key_references = HashMap::with_capacity(partners.len());

        for partner in partners {
            let normalized_source = normalize_partner_source_domain(&partner.source_domain)
                .map_err(|msg| {
                    Report::new(TrustedServerError::Configuration {
                        message: format!("ec.partners: {msg}"),
                    })
                })?;

            if !source_domains.insert(normalized_source.clone()) {
                return Err(Report::new(TrustedServerError::Configuration {
                    message: format!("ec.partners: duplicate source_domain '{normalized_source}'"),
                }));
            }

            if let Some(api_token) = &partner.api_token
                && let Some(previous_source) =
                    api_token_key_references.insert(api_token.expose(), normalized_source.clone())
            {
                return Err(Report::new(TrustedServerError::Configuration {
                    message: format!(
                        "ec.partners: API token key reference is shared by source_domain \
                         '{previous_source}' and '{normalized_source}'"
                    ),
                }));
            }

            validate_rate_limits_values(partner.batch_rate_limit, partner.pull_sync_rate_limit)
                .map_err(|error| {
                    Report::new(TrustedServerError::Configuration {
                        message: format!(
                            "ec.partners: invalid rate limits for '{normalized_source}': {error}"
                        ),
                    })
                })?;

            validate_mirror_requires_bidstream(partner, &normalized_source)?;

            if partner.pull_sync_enabled {
                validate_pull_sync_fields(
                    partner.pull_sync_url.as_deref(),
                    &partner.pull_sync_allowed_domains,
                    partner
                        .ts_pull_token
                        .as_ref()
                        .map(|token| token.expose().as_str()),
                    false,
                )
                .change_context(TrustedServerError::Configuration {
                    message: format!(
                        "ec.partners: pull sync config invalid for '{normalized_source}'"
                    ),
                })?;
            }
        }

        Ok(())
    }

    /// Builds a registry from the config-defined partner list.
    ///
    /// # Errors
    ///
    /// Returns [`TrustedServerError::Configuration`] if any partner has an
    /// invalid source domain, duplicate source domain, duplicate API token hash,
    /// or invalid pull sync configuration.
    pub fn from_config(partners: &[EcPartner]) -> Result<Self, Report<TrustedServerError>> {
        let mut by_source_domain = HashMap::with_capacity(partners.len());
        let mut by_api_key_hash = HashMap::with_capacity(partners.len());
        let mut order = Vec::with_capacity(partners.len());
        let mut providers = ConfiguredProviders::default();

        for partner in partners {
            let normalized_source = normalize_partner_source_domain(&partner.source_domain)
                .map_err(|msg| {
                    Report::new(TrustedServerError::Configuration {
                        message: format!("ec.partners: {msg}"),
                    })
                })?;

            if by_source_domain.contains_key(&normalized_source) {
                return Err(Report::new(TrustedServerError::Configuration {
                    message: format!("ec.partners: duplicate source_domain '{normalized_source}'"),
                }));
            }

            let api_key_hash = if let Some(api_token) = &partner.api_token {
                validate_api_token(&normalized_source, api_token.expose())?;

                let api_key_hash = hash_api_key(api_token.expose());
                if by_api_key_hash.contains_key(&api_key_hash) {
                    return Err(Report::new(TrustedServerError::Configuration {
                        message: format!(
                            "ec.partners: source_domain '{normalized_source}' has an API token that collides \
                             with another partner's token hash"
                        ),
                    }));
                }
                Some(api_key_hash)
            } else {
                None
            };

            validate_mirror_requires_bidstream(partner, &normalized_source)?;

            let config = build_partner_config(partner, &normalized_source, api_key_hash.as_deref());

            validate_rate_limits(&config).change_context(TrustedServerError::Configuration {
                message: format!(
                    "ec.partners: invalid rate limits for '{}'",
                    config.source_domain
                ),
            })?;

            if config.pull_sync_enabled {
                validate_pull_sync(&config).change_context(TrustedServerError::Configuration {
                    message: format!(
                        "ec.partners: pull sync config invalid for '{}'",
                        config.source_domain
                    ),
                })?;
            }

            if let Some(api_key_hash) = api_key_hash {
                by_api_key_hash.insert(api_key_hash, normalized_source.clone());
            }
            // A disabled pull-sync owner stays configured while its URL remains.
            // Its ID retains the configured spelling used by the provider. The
            // partner's own vendor gates what it pulled, also once a UID is
            // refiled under the other `SharedID` alias.
            if config.pull_sync_url.is_some() {
                providers.insert(
                    ProviderId::new(&pull_sync_provider_id(&partner.source_domain)),
                    [normalized_source.as_str()],
                    config.tcf_vendor_id,
                );
            }
            order.push(normalized_source.clone());
            by_source_domain.insert(normalized_source, config);
        }

        Ok(Self {
            by_source_domain,
            by_api_key_hash,
            order,
            providers,
        })
    }

    /// Builds the registry from `[ec]` settings without provider ownership.
    ///
    /// For adapters with no identity-provider implementations, which refuse
    /// to start with an enabled provider: no source is provider-owned, so
    /// browser-supplied IDs are ingested for every source. Use
    /// [`Self::from_ec_with_kinds`] where kinds are known.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::from_config`].
    pub fn from_ec(ec: &Ec) -> Result<Self, Report<TrustedServerError>> {
        let mut registry = Self::from_config(&ec.partners)?;
        registry.providers.register_identity_providers(ec);
        registry.keep_default_vendor_gates();
        Ok(registry)
    }

    /// Gates every known kind's default sources behind that vendor's TCF
    /// consent, whether or not the kind is configured, so browser ingest
    /// stores IDs for them, and bidders receive IDs batch sync wrote, on GDPR
    /// traffic only with the vendor's consent.
    fn keep_default_vendor_gates(&mut self) {
        for defaults in KIND_DEFAULTS {
            for source in defaults.sources {
                self.keep_vendor_gate(source, defaults.tcf_vendor_id());
            }
        }
    }

    /// Builds the registry from `[ec]` settings and marks every source claimed
    /// by an enabled identity provider whose kind is registered as
    /// provider-owned.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::from_config`], and
    /// [`TrustedServerError::Configuration`] for an enabled provider whose
    /// kind is not registered: it could never run, and its sources would
    /// silently go back to browser ingest.
    pub fn from_ec_with_kinds(
        ec: &Ec,
        is_registered_kind: impl Fn(&str) -> bool,
    ) -> Result<Self, Report<TrustedServerError>> {
        let mut registry = Self::from_ec(ec)?;
        for provider in ec.identity_providers.iter().filter(|p| p.enabled) {
            if !is_registered_kind(provider.kind()) {
                return Err(Report::new(TrustedServerError::Configuration {
                    message: format!(
                        "identity provider `{}` has kind `{}`, which this build does not include",
                        provider.id,
                        provider.kind()
                    ),
                }));
            }
            for source in &provider.sources {
                registry.mark_provider_owned(
                    source,
                    ProviderId::new(&provider.id),
                    provider.tcf_vendor_id,
                );
            }
        }
        // A disabled provider's sources go back to browser ingest, which still
        // needs that vendor's consent to store, and its stored UIDs stay behind
        // the same consent.
        for provider in ec.identity_providers.iter().filter(|p| !p.enabled) {
            for source in &provider.sources {
                registry.keep_vendor_gate(source, provider.tcf_vendor_id);
            }
        }
        Ok(registry)
    }

    /// Returns an empty registry (no partners configured).
    #[must_use]
    pub fn empty() -> Self {
        Self {
            by_source_domain: HashMap::new(),
            by_api_key_hash: HashMap::new(),
            order: Vec::new(),
            providers: ConfiguredProviders::default(),
        }
    }

    /// Whether `uid` may stay stored for `source`: it has no recorded owner,
    /// or a configured provider, enabled or disabled, with that ID still
    /// claims `source`.
    pub(crate) fn uid_owner_configured(&self, source: &str, uid: &KvUid) -> bool {
        self.providers.contains_uid(source, uid)
    }

    /// Whether a stored UID's recorded owner is still configured for its
    /// source and permits egress.
    ///
    /// This layers on the source's aggregate vendor gates, which each caller
    /// applies first: an owned UID must also pass its own owner's configured
    /// claim and TCF vendor consent. Ownerless legacy UIDs pass here.
    pub(crate) fn uid_allowed(&self, source: &str, uid: &KvUid, consent: &ConsentContext) -> bool {
        self.providers.allows(source, uid, consent)
    }

    /// Configures `owner` as a provider that claims `sources` and gates them
    /// behind `tcf_vendor_id`, without marking the sources provider-owned,
    /// as a disabled provider does.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_stored_owner(
        mut self,
        owner: &str,
        sources: &[&str],
        tcf_vendor_id: Option<u16>,
    ) -> Self {
        self.providers.insert(
            ProviderId::new(owner),
            sources.iter().copied(),
            tcf_vendor_id.and_then(NonZeroU16::new),
        );
        self
    }

    /// Looks up a partner by canonical source domain.
    #[must_use]
    pub fn get(&self, source_domain: &str) -> Option<&PartnerConfig> {
        let normalized = normalize_partner_source_domain(source_domain).ok()?;
        self.by_source_domain.get(&normalized)
    }

    /// Looks up a partner by the SHA-256 hex hash of their API token.
    #[must_use]
    pub fn find_by_api_key_hash(&self, hash: &str) -> Option<&PartnerConfig> {
        let source_domain = self.by_api_key_hash.get(hash)?;
        self.by_source_domain.get(source_domain)
    }

    /// Looks up a partner by their `source_domain`.
    #[must_use]
    pub fn find_by_source_domain(&self, domain: &str) -> Option<&PartnerConfig> {
        self.get(domain)
    }

    /// Marks `source` as owned by an enabled identity provider, registering
    /// the owner for stored UIDs and recording its TCF vendor ID, if any.
    ///
    /// Returns `false` when the source has no `[[ec.partners]]` entry.
    ///
    /// # Examples
    ///
    /// ```
    /// use trusted_server_core::ec::eid_types::ProviderId;
    /// use trusted_server_core::ec::registry::PartnerRegistry;
    /// use trusted_server_core::settings::EcPartner;
    ///
    /// let partner: EcPartner = serde_json::from_value(serde_json::json!({
    ///     "name": "Example identity provider",
    ///     "source_domain": "ids.example.com",
    ///     "bidstream_enabled": true,
    /// }))
    /// .expect("should deserialize example partner");
    /// let mut registry = PartnerRegistry::from_config(&[partner])
    ///     .expect("should build example partner registry");
    /// assert!(
    ///     registry.mark_provider_owned(
    ///         "ids.example.com",
    ///         ProviderId::new("example-provider"),
    ///         None,
    ///     ),
    ///     "should mark the configured source with its typed owner"
    /// );
    /// ```
    pub fn mark_provider_owned(
        &mut self,
        source: &str,
        owner: ProviderId,
        tcf_vendor_id: Option<NonZeroU16>,
    ) -> bool {
        let Ok(normalized) = normalize_partner_source_domain(source) else {
            return false;
        };
        match self.by_source_domain.get_mut(&normalized) {
            Some(partner) => {
                // Full EC construction already registered this owner's exact
                // source and vendor. Manual registration must do so as well.
                if !self.providers.claiming(&owner, &normalized).any(|policy| {
                    policy.sources.contains(&normalized) && policy.vendor == tcf_vendor_id
                }) {
                    self.providers
                        .insert(owner.clone(), [normalized.as_str()], tcf_vendor_id);
                }
                partner.owner_provider_id = Some(owner);
                partner.owner_tcf_vendor_ids.extend(tcf_vendor_id);
                true
            }
            None => false,
        }
    }

    /// Adds a disabled provider's TCF vendor ID to the gate for `source`, even
    /// when an enabled provider now owns it, so storage and egress still check
    /// that vendor's consent.
    fn keep_vendor_gate(&mut self, source: &str, tcf_vendor_id: Option<NonZeroU16>) {
        let Ok(normalized) = normalize_partner_source_domain(source) else {
            return;
        };
        if let Some(partner) = self.by_source_domain.get_mut(&normalized) {
            partner.owner_tcf_vendor_ids.extend(tcf_vendor_id);
        }
    }

    /// Marks `source` as excluded where GDPR applies, so for a visitor whose
    /// jurisdiction is GDPR its stored UIDs are withheld from egress and new
    /// browser-supplied ones are not stored.
    ///
    /// Returns `false` when the source has no `[[ec.partners]]` entry.
    pub fn exclude_where_gdpr_applies(&mut self, source: &str) -> bool {
        let Ok(normalized) = normalize_partner_source_domain(source) else {
            return false;
        };
        match self.by_source_domain.get_mut(&normalized) {
            Some(partner) => {
                partner.excluded_where_gdpr_applies = true;
                true
            }
            None => false,
        }
    }

    /// Marks the UIDs written for `source` as stable, so they are kept for
    /// [`UidLifetimeDays::STABLE`] unless the partner sets
    /// `uid_lifetime_days`.
    ///
    /// Returns `false` when the source has no `[[ec.partners]]` entry.
    pub fn mark_stable_uids(&mut self, source: &str) -> bool {
        let Ok(normalized) = normalize_partner_source_domain(source) else {
            return false;
        };
        match self.by_source_domain.get_mut(&normalized) {
            Some(partner) => {
                partner.stable_uids = true;
                true
            }
            None => false,
        }
    }

    /// Whether an enabled identity provider owns `source`.
    #[must_use]
    pub fn is_provider_owned(&self, source: &str) -> bool {
        self.find_by_source_domain(source)
            .is_some_and(|partner| partner.owner_provider_id.is_some())
    }

    /// Partners in `[[ec.partners]]` order.
    pub fn in_config_order(&self) -> impl Iterator<Item = &PartnerConfig> {
        self.order
            .iter()
            .filter_map(|source| self.by_source_domain.get(source))
    }

    /// Partners, in `[[ec.partners]]` order, that set no `tcf_vendor_id` and
    /// are therefore not withheld for a TCF vendor refusal everywhere.
    ///
    /// A partner whose source a provider's vendor already gates is left out,
    /// unless it runs pull sync: pull sync checks only the partner's own
    /// vendor. So is a `SharedID` source: the publisher's own first-party ID
    /// has no vendor to consent to. A source withheld wherever GDPR applies
    /// still counts: that withholds only its UIDs, from egress and browser
    /// ingest, while identify and pull sync still give the partner the EC and
    /// batch sync still accepts its mappings.
    pub fn partners_without_tcf_vendor(&self) -> impl Iterator<Item = &PartnerConfig> {
        self.in_config_order().filter(|partner| {
            partner.tcf_vendor_id.is_none()
                && !is_sharedid_source(&partner.source_domain)
                && (partner.owner_tcf_vendor_ids.is_empty() || partner.runs_pull_sync)
        })
    }

    /// Returns an iterator over all configured partners.
    ///
    /// Iteration order is unspecified; callers that need determinism should
    /// sort by source domain before consuming the results.
    pub fn all(&self) -> impl Iterator<Item = &PartnerConfig> {
        self.by_source_domain.values()
    }

    /// Returns the number of configured partners.
    #[must_use]
    pub fn len(&self) -> usize {
        self.by_source_domain.len()
    }

    /// Returns `true` if no partners are configured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.by_source_domain.is_empty()
    }
}

fn validate_api_token(
    source_domain: &str,
    api_token: &str,
) -> Result<(), Report<TrustedServerError>> {
    if api_token.trim().is_empty() {
        return Err(Report::new(TrustedServerError::Configuration {
            message: format!(
                "ec.partners: source_domain '{source_domain}' api_token must not be empty"
            ),
        }));
    }

    if api_token.len() < MIN_API_TOKEN_LENGTH {
        return Err(Report::new(TrustedServerError::Configuration {
            message: format!(
                "ec.partners: source_domain '{source_domain}' api_token must be at least {MIN_API_TOKEN_LENGTH} bytes"
            ),
        }));
    }

    Ok(())
}

fn build_partner_config(
    partner: &EcPartner,
    normalized_source: &str,
    api_key_hash: Option<&str>,
) -> PartnerConfig {
    PartnerConfig {
        name: partner.name.clone(),
        source_domain: normalized_source.to_owned(),
        openrtb_atype: partner.openrtb_atype,
        bidstream_enabled: partner.bidstream_enabled,
        mirror_enabled: partner.mirror_enabled,
        api_key_hash: api_key_hash.map(ToOwned::to_owned),
        batch_rate_limit: partner.batch_rate_limit,
        pull_sync_enabled: partner.pull_sync_enabled,
        pull_sync_url: partner.pull_sync_url.clone(),
        pull_sync_allowed_domains: partner.pull_sync_allowed_domains.clone(),
        pull_sync_ttl_sec: partner.pull_sync_ttl_sec,
        pull_sync_rate_limit: partner.pull_sync_rate_limit,
        ts_pull_token: partner.ts_pull_token.clone(),
        tcf_vendor_id: partner.tcf_vendor_id,
        runs_pull_sync: partner.runs_pull_sync(),
        owner_provider_id: None,
        owner_tcf_vendor_ids: Vec::new(),
        excluded_where_gdpr_applies: false,
        uid_lifetime_days: partner.uid_lifetime_days,
        stable_uids: false,
    }
}

/// Rejects `mirror_enabled` without `bidstream_enabled`: the mirror only
/// carries bidstream UIDs, so the flag alone would silently do nothing.
fn validate_mirror_requires_bidstream(
    partner: &EcPartner,
    normalized_source: &str,
) -> Result<(), Report<TrustedServerError>> {
    if partner.mirror_enabled && !partner.bidstream_enabled {
        return Err(Report::new(TrustedServerError::Configuration {
            message: format!(
                "ec.partners: '{normalized_source}' sets mirror_enabled without bidstream_enabled"
            ),
        }));
    }
    Ok(())
}

fn validate_rate_limits(config: &PartnerConfig) -> Result<(), Report<TrustedServerError>> {
    validate_rate_limits_values(config.batch_rate_limit, config.pull_sync_rate_limit).map_err(
        |message| {
            Report::new(TrustedServerError::Configuration {
                message: message.to_owned(),
            })
        },
    )
}

fn validate_rate_limits_values(
    batch_rate_limit: u32,
    pull_sync_rate_limit: u32,
) -> Result<(), &'static str> {
    if batch_rate_limit == 0 {
        return Err("batch_rate_limit must be greater than 0");
    }

    if pull_sync_rate_limit == 0 {
        return Err("pull_sync_rate_limit must be greater than 0");
    }

    Ok(())
}

fn validate_pull_sync(config: &PartnerConfig) -> Result<(), Report<TrustedServerError>> {
    validate_pull_sync_fields(
        config.pull_sync_url.as_deref(),
        &config.pull_sync_allowed_domains,
        config
            .ts_pull_token
            .as_ref()
            .map(|token| token.expose().as_str()),
        true,
    )
}

fn validate_pull_sync_fields(
    url: Option<&str>,
    allowed_domains: &[String],
    token_value: Option<&str>,
    require_nonempty_token: bool,
) -> Result<(), Report<TrustedServerError>> {
    let url_str = url.unwrap_or("");
    if url_str.is_empty() {
        return Err(Report::new(TrustedServerError::Configuration {
            message: "pull_sync_url is required when pull_sync_enabled is true".to_owned(),
        }));
    }

    if token_value.is_none() {
        return Err(Report::new(TrustedServerError::Configuration {
            message: "ts_pull_token is required when pull_sync_enabled is true".to_owned(),
        }));
    }

    let parsed = url::Url::parse(url_str).map_err(|e| {
        Report::new(TrustedServerError::Configuration {
            message: format!("pull_sync_url is not a valid URL: {e}"),
        })
    })?;

    if parsed.scheme() != "https" {
        return Err(Report::new(TrustedServerError::Configuration {
            message: format!(
                "pull_sync_url must use HTTPS, got scheme '{}'",
                parsed.scheme()
            ),
        }));
    }

    let host = parsed
        .host_str()
        .ok_or_else(|| {
            Report::new(TrustedServerError::Configuration {
                message: "pull_sync_url has no hostname".to_owned(),
            })
        })?
        .trim_end_matches('.')
        .to_ascii_lowercase();

    let domain_match = allowed_domains.iter().any(|d| {
        let normalized = d.trim_end_matches('.').to_ascii_lowercase();
        host == normalized
    });

    if !domain_match {
        return Err(Report::new(TrustedServerError::Configuration {
            message: format!("pull_sync_url hostname '{host}' not in pull_sync_allowed_domains"),
        }));
    }

    if require_nonempty_token && token_value.is_some_and(|value| value.trim().is_empty()) {
        return Err(Report::new(TrustedServerError::Configuration {
            message: "ts_pull_token must not be empty when pull sync is enabled".to_owned(),
        }));
    }

    // The resolved token is sent as `Authorization: Bearer <token>`; one that
    // is not a valid header value would fail every provider build at startup.
    if require_nonempty_token
        && token_value
            .is_some_and(|value| HeaderValue::try_from(format!("Bearer {value}")).is_err())
    {
        return Err(Report::new(TrustedServerError::Configuration {
            message: "ts_pull_token must be valid in an HTTP Authorization header".to_owned(),
        }));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ec::eid_types::{AgentType, Expiry, UidValue};
    use crate::redacted::Redacted;

    #[test]
    fn source_withheld_by_consent_follows_the_vendor_gate_and_the_sharedid_alias() {
        let partners: Vec<EcPartner> = ["ids.example.com", SHAREDID_SOURCE]
            .iter()
            .map(|source| {
                serde_json::from_value(serde_json::json!({
                    "name": source, "source_domain": source, "bidstream_enabled": true
                }))
                .expect("should build partner")
            })
            .collect();
        let mut registry = PartnerRegistry::from_config(&partners).expect("should build registry");
        registry.keep_vendor_gate("ids.example.com", NonZeroU16::new(42));
        registry.keep_vendor_gate(SHAREDID_SOURCE, NonZeroU16::new(42));
        let denied = crate::test_support::tests::consent_granting_vendors(vec![1]);
        let granted = crate::test_support::tests::consent_granting_vendors(vec![42]);

        for source in ["ids.example.com", SHAREDID_SOURCE, LEGACY_SHAREDID_SOURCE] {
            assert!(
                registry.source_withheld_by_consent(source, &denied),
                "{source}: should withhold without the vendor's consent"
            );
            assert!(
                !registry.source_withheld_by_consent(source, &granted),
                "{source}: should store with the vendor's consent"
            );
        }
        assert!(
            !registry.source_withheld_by_consent("unregistered.example.com", &denied),
            "should not withhold a source no partner registers"
        );
    }

    fn valid_api_token(label: &str) -> String {
        format!("{label}-api-token-32-bytes-minimum")
    }

    fn make_partner(source_domain: &str, api_token: &str) -> EcPartner {
        EcPartner {
            name: format!("Partner {source_domain}"),
            source_domain: source_domain.to_owned(),
            openrtb_atype: EcPartner::default_openrtb_atype(),
            bidstream_enabled: false,
            mirror_enabled: false,
            uid_lifetime_days: None,
            api_token: Some(Redacted::new(api_token.to_owned())),
            batch_rate_limit: EcPartner::default_batch_rate_limit(),
            pull_sync_enabled: false,
            pull_sync_url: None,
            pull_sync_allowed_domains: vec![],
            pull_sync_ttl_sec: EcPartner::default_pull_sync_ttl_sec(),
            pull_sync_rate_limit: EcPartner::default_pull_sync_rate_limit(),
            ts_pull_token: None,
            tcf_vendor_id: None,
        }
    }

    #[test]
    fn partner_vendor_gates_its_source_without_a_provider() {
        let mut partner = make_partner("ssp.example.com", &valid_api_token("ssp-partner"));
        partner.tcf_vendor_id = NonZeroU16::new(9999);
        let registry = PartnerRegistry::from_config(&[partner]).expect("should build registry");
        let config = registry
            .get("ssp.example.com")
            .expect("should find partner");

        assert!(
            config.owner_vendor_consent_denied(
                &crate::test_support::tests::consent_granting_vendors(vec![1])
            ),
            "should deny the source while the partner's vendor lacks consent"
        );
        assert!(
            !config.owner_vendor_consent_denied(
                &crate::test_support::tests::consent_granting_vendors(vec![9999])
            ),
            "should allow the source once the partner's vendor has consent"
        );
    }

    #[test]
    fn partners_without_tcf_vendor_skip_gated_sources_unless_they_pull() {
        // Arrange: `vendor` sets its own ID; `owned` is gated by a provider's
        // vendor; `pull` is gated too but pulls; `bare` has no gate at all;
        // `first_party` has its UIDs withheld wherever GDPR applies, but its
        // partner still receives the EC; the two `SharedID` sources have no
        // vendor to set.
        let mut vendor = make_partner("vendor.example.com", &valid_api_token("vendor-partner"));
        vendor.tcf_vendor_id = NonZeroU16::new(7);
        let owned = make_partner("owned.example.com", &valid_api_token("owned-partner"));
        let mut pull = make_partner("pull.example.com", &valid_api_token("pulling-partner"));
        pull.pull_sync_enabled = true;
        pull.pull_sync_url = Some("https://sync.example.com/pull".to_owned());
        pull.pull_sync_allowed_domains = vec!["sync.example.com".to_owned()];
        pull.ts_pull_token = Some(Redacted::new("example-pull-token".to_owned()));
        let bare = make_partner("bare.example.com", &valid_api_token("bare-partner"));
        let first_party = make_partner("first.example.com", &valid_api_token("first-partner"));
        let sharedid = make_partner(SHAREDID_SOURCE, &valid_api_token("sharedid-partner"));
        let legacy_sharedid = make_partner(
            LEGACY_SHAREDID_SOURCE,
            &valid_api_token("legacy-sharedid-partner"),
        );
        let mut registry = PartnerRegistry::from_config(&[
            vendor,
            owned,
            pull,
            bare,
            first_party,
            sharedid,
            legacy_sharedid,
        ])
        .expect("should build");
        registry.keep_vendor_gate("owned.example.com", NonZeroU16::new(42));
        registry.keep_vendor_gate("pull.example.com", NonZeroU16::new(42));
        registry.exclude_where_gdpr_applies("first.example.com");

        // Act
        let flagged: Vec<&str> = registry
            .partners_without_tcf_vendor()
            .map(|partner| partner.source_domain.as_str())
            .collect();

        // Assert
        assert_eq!(
            flagged,
            vec!["pull.example.com", "bare.example.com", "first.example.com"],
            "should flag only partners that a vendor refusal does not fully withhold"
        );
    }

    #[test]
    fn from_ec_marks_enabled_provider_sources_only() {
        let mut ec = crate::test_support::tests::create_test_settings().ec;
        let mut pull = make_partner("pull.example.com", &valid_api_token("pull-partner"));
        pull.pull_sync_enabled = true;
        pull.pull_sync_url = Some("https://sync.example.com/pull".to_owned());
        pull.pull_sync_allowed_domains = vec!["sync.example.com".to_owned()];
        pull.ts_pull_token = Some(Redacted::new("example-pull-token".to_owned()));
        ec.partners = vec![
            make_partner("ids.example.com", &valid_api_token("ids-partner")),
            make_partner("other.example.com", &valid_api_token("other-partner")),
            pull,
        ];
        ec.identity_providers = vec![
            toml::from_str(
                "id = \"a\"\nkind = \"k\"\nendpoint = \"https://ids.example.com/\"\nsources = [\"ids.example.com\"]",
            )
            .expect("should parse enabled provider"),
            toml::from_str(
                "id = \"b\"\nkind = \"k\"\nenabled = false\ntcf_vendor_id = 42\nendpoint = \"https://ids.example.com/\"\nsources = [\"other.example.com\"]",
            )
            .expect("should parse disabled provider"),
        ];

        let registry =
            PartnerRegistry::from_ec_with_kinds(&ec, |kind| kind == "k" || kind == PULL_SYNC_KIND)
                .expect("should build registry");

        assert!(
            registry.is_provider_owned("ids.example.com"),
            "should mark enabled provider source"
        );
        assert!(
            !registry.is_provider_owned("other.example.com"),
            "should not mark disabled provider source"
        );
        assert_eq!(
            registry
                .get("other.example.com")
                .map(|partner| partner.owner_tcf_vendor_ids.clone()),
            Some(vec![NonZeroU16::new(42).expect("should be non-zero")]),
            "should keep the disabled provider's vendor consent gate"
        );
        assert!(
            !registry.is_provider_owned("pull.example.com"),
            "should keep browser and batch ingest for a source owned only by pull sync"
        );
        assert!(
            registry
                .get("pull.example.com")
                .is_some_and(|partner| partner.runs_pull_sync),
            "should record that the partner runs pull sync"
        );
        assert!(
            !registry
                .get("ids.example.com")
                .is_some_and(|partner| partner.runs_pull_sync),
            "should not record pull sync for a partner without it"
        );
    }

    #[test]
    fn from_ec_with_kinds_keeps_a_disabled_providers_gate_on_a_reassigned_source() {
        // Arrange: provider `old` (vendor 42) is disabled and its source is now
        // claimed by enabled provider `new` (vendor 7, consented).
        let mut ec = crate::test_support::tests::create_test_settings().ec;
        ec.partners = vec![make_partner(
            "ids.example.com",
            &valid_api_token("ids-partner"),
        )];
        ec.identity_providers = vec![
            toml::from_str(
                "id = \"new\"\nkind = \"k\"\ntcf_vendor_id = 7\nendpoint = \"https://ids.example.com/\"\nsources = [\"ids.example.com\"]",
            )
            .expect("should parse enabled provider"),
            toml::from_str(
                "id = \"old\"\nkind = \"k\"\nenabled = false\ntcf_vendor_id = 42\nendpoint = \"https://ids.example.com/\"\nsources = [\"ids.example.com\"]",
            )
            .expect("should parse disabled provider"),
        ];
        let consent = ConsentContext {
            gdpr_applies: true,
            tcf: Some(crate::consent::types::TcfConsent {
                version: 2,
                cmp_id: 1,
                cmp_version: 1,
                consent_screen: 0,
                consent_language: "EN".to_owned(),
                vendor_list_version: 1,
                tcf_policy_version: 4,
                created_ds: 0,
                last_updated_ds: 0,
                purpose_consents: vec![true; 24],
                purpose_legitimate_interests: vec![false; 24],
                vendor_consents: vec![7],
                vendor_legitimate_interests: Vec::new(),
                special_feature_opt_ins: vec![false; 12],
            }),
            ..ConsentContext::default()
        };

        // Act
        let registry = PartnerRegistry::from_ec_with_kinds(&ec, |kind| kind == "k")
            .expect("should build registry");
        let partner = registry
            .get("ids.example.com")
            .expect("should find the partner");

        // Assert
        assert!(
            partner.owner_provider_id.is_some(),
            "should stay owned by the enabled provider"
        );
        assert!(
            partner.owner_vendor_consent_denied(&consent),
            "should withhold the source while the disabled provider's vendor lacks consent"
        );
        let mut entry = KvEntry::tombstone(1);
        for owner in ["old", "unknown"] {
            entry.remember_opt_out(&ProviderId::new(owner), UnixSeconds::new(100), &[]);
        }
        assert!(
            !partner.owner_opted_out(&entry, UnixSeconds::new(100)),
            "should ignore disabled and unknown providers' opt-outs"
        );
        entry.remember_opt_out(&ProviderId::new("new"), UnixSeconds::new(100), &[]);
        assert!(
            partner.owner_opted_out(&entry, UnixSeconds::new(100)),
            "should honor the enabled owner's opt-out"
        );
    }

    #[test]
    fn owner_opt_out_honors_distinct_enabled_sharedid_alias_owners() {
        let mut ec = crate::test_support::tests::create_test_settings().ec;
        ec.partners = [SHAREDID_SOURCE, LEGACY_SHAREDID_SOURCE]
            .map(|source| make_partner(source, &valid_api_token(source)))
            .to_vec();
        ec.identity_providers = [
            ("first", SHAREDID_SOURCE),
            ("second", LEGACY_SHAREDID_SOURCE),
        ]
        .map(|(id, source)| {
            toml::from_str(&format!(
                "id = \"{id}\"\nkind = \"k\"\nsources = [\"{source}\"]"
            ))
            .expect("should parse provider")
        })
        .to_vec();
        let registry =
            PartnerRegistry::from_ec_with_kinds(&ec, |_| true).expect("should build registry");
        crate::ec::provider::validate_enabled_configs(&ec.identity_providers, &registry)
            .expect("should admit distinct exact sources through startup ownership validation");
        for (source, owner) in [
            (SHAREDID_SOURCE, "first"),
            (LEGACY_SHAREDID_SOURCE, "second"),
        ] {
            assert_eq!(
                registry
                    .get(source)
                    .expect("should find source")
                    .owner_provider_id,
                Some(ProviderId::new(owner)),
                "should retain one owner per exact source"
            );
        }
        for owner in ["first", "second"] {
            let mut entry = KvEntry::tombstone(1);
            entry.opt_outs.insert(ProviderId::new(owner), 101);
            for source in [
                SHAREDID_SOURCE,
                LEGACY_SHAREDID_SOURCE,
                "PUBCID.ORG.",
                "SHAREDID.ORG.",
            ] {
                assert!(
                    registry.source_owner_opted_out(source, &entry, UnixSeconds::new(100)),
                    "should honor either alias owner's active opt-out for {source}"
                );
                assert!(
                    !registry.source_owner_opted_out(source, &entry, UnixSeconds::new(101)),
                    "should restore eligibility at the exact expiry for {source}"
                );
            }
        }
    }

    #[test]
    fn from_ec_with_kinds_rejects_an_unregistered_kind() {
        let mut ec = crate::test_support::tests::create_test_settings().ec;
        ec.partners = vec![make_partner(
            "ids.example.com",
            &valid_api_token("ids-partner"),
        )];
        ec.identity_providers = vec![
            toml::from_str(
                "id = \"a\"\nkind = \"missing\"\nendpoint = \"https://ids.example.com/\"\nsources = [\"ids.example.com\"]",
            )
            .expect("should parse enabled provider"),
        ];

        let error = PartnerRegistry::from_ec_with_kinds(&ec, |kind| kind == "k")
            .expect_err("should reject an enabled provider with an unregistered kind");
        let plain = PartnerRegistry::from_ec(&ec).expect("should build registry");

        assert!(
            matches!(
                error.current_context(),
                TrustedServerError::Configuration { .. }
            ),
            "should report a configuration error"
        );
        assert!(
            !plain.is_provider_owned("ids.example.com"),
            "should not claim sources without provider implementations"
        );
    }

    #[test]
    fn in_config_order_preserves_partner_order() {
        let partners = vec![
            make_partner("c.example.com", &valid_api_token("token-c")),
            make_partner("a.example.com", &valid_api_token("token-a")),
            make_partner("b.example.com", &valid_api_token("token-b")),
        ];
        let registry = PartnerRegistry::from_config(&partners).expect("should build registry");

        let order: Vec<&str> = registry
            .in_config_order()
            .map(|partner| partner.source_domain.as_str())
            .collect();

        assert_eq!(
            order,
            ["c.example.com", "a.example.com", "b.example.com"],
            "should keep config order"
        );
    }

    #[test]
    fn empty_config_builds_empty_registry() {
        let registry = PartnerRegistry::from_config(&[]).expect("should build empty registry");
        assert!(registry.is_empty(), "should have no partners");
    }

    #[test]
    fn lookup_by_source_domain_normalizes_configuration_and_query() {
        for (configured, query) in [
            ("ssp.example.com", "ssp.example.com"),
            ("SSP.Example.Com.", "ssp.example.com"),
            ("ssp.example.com", "SSP.Example.Com."),
        ] {
            let partners = [make_partner(configured, &valid_api_token("token-a"))];
            let registry = PartnerRegistry::from_config(&partners).expect("should build registry");
            let found = registry.find_by_source_domain(query);
            assert_eq!(
                found.map(|partner| partner.source_domain.as_str()),
                Some("ssp.example.com"),
                "{configured}/{query}: should find partner by normalized source domain"
            );
        }
    }

    #[test]
    fn api_index_includes_only_partners_with_a_token() {
        let token = valid_api_token("my-secret");
        let hash = hash_api_key(&token);
        for (case, has_token) in [("token configured", true), ("token omitted", false)] {
            let mut partner = make_partner("ssp.example.com", &token);
            if !has_token {
                partner.api_token = None;
            }
            let registry = PartnerRegistry::from_config(&[partner]).expect("should build registry");

            let source = registry
                .find_by_source_domain("ssp.example.com")
                .expect("should find both partners by source");
            assert_eq!(
                source.api_key_hash.is_some(),
                has_token,
                "{case}: should hash only a configured token"
            );
            assert_eq!(
                registry
                    .find_by_api_key_hash(&hash)
                    .map(|partner| partner.source_domain.as_str()),
                has_token.then_some("ssp.example.com"),
                "{case}: should authenticate only configured credentials"
            );
        }
    }

    #[test]
    fn duplicate_source_domain_is_rejected_after_normalization() {
        let partners = vec![
            make_partner("same.com", &valid_api_token("token-a")),
            make_partner("SAME.com.", &valid_api_token("token-b")),
        ];
        let result = PartnerRegistry::from_config(&partners);
        assert!(result.is_err(), "should reject duplicate source domain");
    }

    #[test]
    fn deploy_validation_rejects_duplicate_api_token_key_references() {
        let shared_key = "partner_api_token";
        let partners = vec![
            make_partner("first.example.com", shared_key),
            make_partner("second.example.com", shared_key),
        ];

        let error = PartnerRegistry::validate_config_for_deploy(&partners)
            .expect_err("should reject duplicate API token key references");
        let message = error.to_string();

        assert!(message.contains("first.example.com"));
        assert!(message.contains("second.example.com"));

        let mut first = make_partner("first.example.com", "first_partner_api_token");
        first.pull_sync_enabled = true;
        first.pull_sync_url = Some("https://first.example.com/sync".to_owned());
        first.pull_sync_allowed_domains = vec!["first.example.com".to_owned()];
        first.ts_pull_token = Some(Redacted::new("shared_pull_token".to_owned()));

        let mut second = make_partner("second.example.com", "second_partner_api_token");
        second.pull_sync_enabled = true;
        second.pull_sync_url = Some("https://second.example.com/sync".to_owned());
        second.pull_sync_allowed_domains = vec!["second.example.com".to_owned()];
        second.ts_pull_token = Some(Redacted::new("shared_pull_token".to_owned()));

        PartnerRegistry::validate_config_for_deploy(&[first, second])
            .expect("should allow distinct API token and shared pull-token key references");
    }

    #[test]
    fn invalid_source_domain_is_rejected() {
        let partners = vec![make_partner(
            "https://ssp.example.com",
            &valid_api_token("token-a"),
        )];
        let result = PartnerRegistry::from_config(&partners);
        assert!(result.is_err(), "should reject invalid source domain");
    }

    #[test]
    fn from_config_rejects_a_pull_token_invalid_in_a_header() {
        let mut pull_partner = make_partner("pull.example.com", &valid_api_token("token-p"));
        pull_partner.pull_sync_enabled = true;
        pull_partner.pull_sync_url = Some("https://pull.example.com/sync".to_owned());
        pull_partner.pull_sync_allowed_domains = vec!["pull.example.com".to_owned()];
        pull_partner.ts_pull_token = Some(Redacted::new("example\ntoken".to_owned()));

        let error = PartnerRegistry::from_config(std::slice::from_ref(&pull_partner))
            .expect_err("should reject a pull token that is not a valid header value");
        assert!(
            error
                .frames()
                .filter_map(|frame| frame.downcast_ref::<TrustedServerError>())
                .any(
                    |cause| matches!(cause, TrustedServerError::Configuration { message }
                    if message.contains("Authorization header"))
                ),
            "should name the header problem"
        );

        pull_partner.pull_sync_enabled = false;
        PartnerRegistry::from_config(&[pull_partner])
            .expect("should not validate the pull token of a partner without pull sync");
    }

    #[test]
    fn uid_lifetime_prefers_config_then_the_stable_default() {
        // Arrange
        let day = Duration::from_secs(24 * 60 * 60);
        let mut pull_partner = make_partner("pull.example.com", &valid_api_token("token-p"));
        pull_partner.pull_sync_enabled = true;
        pull_partner.pull_sync_url = Some("https://pull.example.com/sync".to_owned());
        pull_partner.pull_sync_allowed_domains = vec!["pull.example.com".to_owned()];
        pull_partner.ts_pull_token = Some(Redacted::new("outbound-token".to_owned()));
        let mut configured = make_partner("configured.example.com", &valid_api_token("token-c"));
        configured.uid_lifetime_days =
            Some(UidLifetimeDays::try_from(90).expect("should accept 90 days"));
        let partners = vec![
            make_partner("plain.example.com", &valid_api_token("token-a")),
            make_partner("owned.example.com", &valid_api_token("token-o")),
            pull_partner,
            configured,
        ];
        let mut registry = PartnerRegistry::from_config(&partners).expect("should build registry");

        // Act
        let marked = registry.mark_stable_uids("OWNED.example.com");
        let marked_configured = registry.mark_stable_uids("configured.example.com");
        let marked_unknown = registry.mark_stable_uids("unknown.example.com");

        // Assert
        let lifetime = |source: &str| {
            registry
                .get(source)
                .expect("should register the partner")
                .uid_lifetime()
        };
        assert!(marked, "should mark a configured source");
        assert!(
            marked_configured,
            "should mark a source that sets a lifetime"
        );
        assert!(!marked_unknown, "should report a source with no partner");
        assert_eq!(
            lifetime("plain.example.com"),
            None,
            "should leave an ordinary source on its provider's expiry"
        );
        assert_eq!(
            lifetime("owned.example.com"),
            Some(365 * day),
            "should keep a marked source's UIDs for 365 days"
        );
        assert_eq!(
            lifetime("pull.example.com"),
            Some(365 * day),
            "should treat a pull-sync partner's UIDs as stable"
        );
        assert_eq!(
            lifetime("configured.example.com"),
            Some(90 * day),
            "should prefer the configured lifetime over the stable default"
        );

        // A vendor provider that claims a pull-sync partner's source sets its
        // own expiries.
        registry.mark_provider_owned(
            "pull.example.com",
            ProviderId::new("example-provider"),
            None,
        );
        assert_eq!(
            registry
                .get("pull.example.com")
                .expect("should register the partner")
                .uid_lifetime(),
            None,
            "should not treat a provider-owned pull-sync source as stable"
        );
    }

    fn owned_uid(id: &str, owner: ProviderId) -> KvUid {
        KvUid::new(
            UidValue::try_from(id).expect("should build UID"),
            AgentType::try_from(1).expect("should build agent type"),
            None,
            Some(owner),
            Expiry::At(UnixSeconds::new(5000)),
        )
    }

    #[test]
    fn manually_marked_provider_owner_can_serve_its_stored_uid() {
        // Arrange
        let source = "ids.example.com";
        let partner = make_partner(source, &valid_api_token("example-partner"));
        let mut registry = PartnerRegistry::from_config(&[partner]).expect("should build registry");
        let owner = ProviderId::new("example-provider");
        let uid = owned_uid("provider-uid", owner.clone());

        // Act
        let marked = registry.mark_provider_owned(source, owner, None);

        // Assert
        assert!(marked, "should mark registered source");
        assert!(
            registry.is_provider_owned(source),
            "should block browser ingest"
        );
        assert!(
            registry.uid_owner_configured(source, &uid),
            "should retain the marked owner's UID"
        );
        assert!(
            registry.uid_allowed(source, &uid, &ConsentContext::default()),
            "should permit egress with the recorded owner"
        );
    }

    #[test]
    fn only_a_partners_pull_sync_url_configures_its_reserved_owner() {
        let source = "pull.example.com";
        let owner = pull_sync_provider_id(source);
        let uid = owned_uid("pulled-uid", ProviderId::new(&owner));
        for (keeps_url, configured) in [(true, true), (false, false)] {
            // Arrange: a disabled provider entry reuses the partner's reserved
            // pull-sync owner ID and source.
            let mut partner = make_partner(source, &valid_api_token("pull-partner"));
            if keeps_url {
                partner.pull_sync_url = Some("https://sync.example.com/pull".to_owned());
                partner.pull_sync_allowed_domains = vec!["sync.example.com".to_owned()];
                partner.ts_pull_token = Some(Redacted::new("example-pull-token".to_owned()));
            }
            let mut ec = crate::test_support::tests::create_test_settings().ec;
            ec.partners = vec![partner];
            ec.identity_providers = vec![
                toml::from_str(&format!(
                    "id = \"{owner}\"\nkind = \"k\"\nenabled = false\nendpoint = \"https://ids.example.com/\"\nsources = [\"{source}\"]"
                ))
                .expect("should parse disabled provider"),
            ];

            // Act
            let registry = PartnerRegistry::from_ec_with_kinds(&ec, |kind| kind == "k")
                .expect("should build registry");

            // Assert
            assert_eq!(
                registry.uid_owner_configured(source, &uid),
                configured,
                "should configure the pulled UID's owner only while the partner keeps its URL \
                 (keeps_url = {keeps_url})"
            );
        }
    }

    #[test]
    fn pull_sync_partner_keeps_its_token_without_an_api_token() {
        let mut pull_partner = make_partner("pull.example.com", &valid_api_token("token-p"));
        pull_partner.api_token = None;
        pull_partner.pull_sync_enabled = true;
        pull_partner.pull_sync_url = Some("https://pull.example.com/sync".to_owned());
        pull_partner.pull_sync_allowed_domains = vec!["pull.example.com".to_owned()];
        pull_partner.ts_pull_token = Some(Redacted::new("outbound-token".to_owned()));

        let partners = vec![
            make_partner("nopull.example.com", &valid_api_token("token-np")),
            pull_partner,
        ];
        let registry = PartnerRegistry::from_config(&partners).expect("should build registry");

        let pull_partner = registry
            .get("pull.example.com")
            .expect("should register the pull-sync partner");
        assert!(
            pull_partner.pull_sync_enabled,
            "should keep pull sync enabled"
        );
        assert!(
            pull_partner.api_key_hash.is_none(),
            "should allow pull sync without an inbound API token"
        );
        assert_eq!(
            pull_partner
                .ts_pull_token
                .as_ref()
                .expect("should keep pull token")
                .expose(),
            "outbound-token",
            "should preserve the token without unwrapping it in the registry"
        );
    }

    #[test]
    fn partner_debug_output_redacts_pull_token() {
        let mut partner = make_partner("pull.example.com", &valid_api_token("token-p"));
        partner.pull_sync_enabled = true;
        partner.pull_sync_url = Some("https://pull.example.com/sync".to_owned());
        partner.pull_sync_allowed_domains = vec!["pull.example.com".to_owned()];
        partner.ts_pull_token = Some(Redacted::new("outbound-token".to_owned()));

        let registry = PartnerRegistry::from_config(&[partner]).expect("should build registry");
        let configured = registry
            .get("pull.example.com")
            .expect("should find configured partner");

        let debug_output = format!("{configured:?}");
        assert!(
            !debug_output.contains("outbound-token"),
            "should not expose the pull token in debug output"
        );
        assert!(
            debug_output.contains("[REDACTED]"),
            "should render the pull token through Redacted debug output"
        );
    }

    #[test]
    fn api_token_must_meet_the_minimum_nonblank_length() {
        let minimum = "x".repeat(MIN_API_TOKEN_LENGTH);
        for (case, token, accepted) in [
            ("blank", "   ", false),
            ("short", "short-token", false),
            ("minimum", minimum.as_str(), true),
        ] {
            let result = PartnerRegistry::from_config(&[make_partner("ssp.example.com", token)]);
            assert_eq!(
                result.is_ok(),
                accepted,
                "{case}: should validate token length"
            );
            if let Ok(registry) = result {
                assert!(
                    registry.get("ssp.example.com").is_some(),
                    "{case}: should register partner"
                );
            }
        }
    }

    #[test]
    fn mirror_configuration_requires_bidstream_at_deploy_and_runtime() {
        for (case, bidstream) in [("bidstream enabled", true), ("bidstream disabled", false)] {
            let mut partner = make_partner("ids.example.com", &valid_api_token("token-m"));
            partner.mirror_enabled = true;
            partner.bidstream_enabled = bidstream;
            let partners = [partner];

            for (phase, result) in [
                (
                    "startup",
                    PartnerRegistry::from_config(&partners).map(|_| ()),
                ),
                (
                    "deploy",
                    PartnerRegistry::validate_config_for_deploy(&partners),
                ),
            ] {
                assert_eq!(
                    result.is_ok(),
                    bidstream,
                    "{case}/{phase}: should accept mirroring only for bidstream"
                );
                if let Err(error) = result {
                    assert!(
                        matches!(error.current_context(), TrustedServerError::Configuration { message }
                        if message.contains("mirror_enabled without bidstream_enabled")),
                        "{case}/{phase}: should identify the exact configuration conflict"
                    );
                }
            }
        }
    }

    #[test]
    fn registry_rejects_zero_batch_and_pull_rate_limits() {
        let mut batch = make_partner("ssp.example.com", &valid_api_token("token-a"));
        batch.batch_rate_limit = 0;
        let mut pull = make_partner("pull.example.com", &valid_api_token("token-p"));
        pull.pull_sync_enabled = true;
        pull.pull_sync_url = Some("https://pull.example.com/sync".to_owned());
        pull.pull_sync_allowed_domains = vec!["pull.example.com".to_owned()];
        pull.pull_sync_rate_limit = 0;
        pull.ts_pull_token = Some(Redacted::new("outbound-token".to_owned()));

        for (case, partner) in [("batch_rate_limit", batch), ("pull_sync_rate_limit", pull)] {
            assert!(
                PartnerRegistry::from_config(&[partner]).is_err(),
                "{case}: should reject zero"
            );
        }
    }
}
