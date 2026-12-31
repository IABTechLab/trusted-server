//! Identity provider implementations for Trusted Server.
//!
//! Each provider kind is a module implementing
//! [`trusted_server_core::ec::provider::ProviderKind`]. [`build`] maps a
//! configured `kind` to its implementation; [`build_coordinator`] and
//! [`build_after_response_coordinator`] build the coordinators for enabled
//! providers collected before and after the response.
//!
//! Dependencies point one way: this crate depends on core, and core never
//! depends on it.

mod common;

pub use common::{HashedEmailSettings, LockrSettings};
pub mod connectid;
pub mod criteo;
pub mod id5;
pub mod liveintent;
pub mod liveramp;
pub mod pull_sync;
pub mod sharedid;
pub mod uid2;
pub mod unifiedid;

use std::borrow::Cow;
use std::num::{NonZeroU32, NonZeroUsize};
use std::sync::Arc;
use std::time::Duration;

use error_stack::Report;
use trusted_server_core::config::with_placeholder_partner_tokens;
use trusted_server_core::ec::coordinator::{ProviderCoordinator, RegisteredProvider};
use trusted_server_core::ec::provider::{
    IdentityProvider, ProviderConfigError, ProviderKind as _, build_kind,
};
use trusted_server_core::ec::registry::{PartnerRegistry, pull_sync_provider_id};
use trusted_server_core::ec::sharedid::SharedIdStorage;
use trusted_server_core::error::TrustedServerError;
use trusted_server_core::settings::{
    CollectTiming, Ec, IdentityProviderConfig, ProviderSecrets, Settings,
};

use crate::pull_sync::PullSync;

/// Whether `kind` has a registered implementation.
///
#[must_use]
pub fn is_registered_kind(kind: &str) -> bool {
    matches!(
        kind,
        id5::Id5::KIND
            | liveintent::LiveIntent::KIND
            | liveramp::LiveRamp::KIND
            | connectid::ConnectId::KIND
            | uid2::Uid2::KIND
            | sharedid::SharedId::KIND
            | criteo::Criteo::KIND
            | unifiedid::UnifiedId::KIND
            | PullSync::KIND
    )
}

/// Whether `kind` declares the Lockr capability, so its settings accept a
/// `[ec.identity_providers.settings.lockr]` table.
///
/// A test oracle: the settings of every other kind reject that table as an
/// unknown field when the provider is built, and the tests check this list
/// against that.
#[cfg(test)]
#[must_use]
fn reads_lockr(kind: &str) -> bool {
    matches!(
        kind,
        id5::Id5::KIND | liveramp::LiveRamp::KIND | uid2::Uid2::KIND
    )
}

/// Whether `kind` declares the hashed-email capability, so its settings
/// accept a `[ec.identity_providers.settings.hashed_email]` table.
///
/// A test oracle: the settings of every other kind reject that table as an
/// unknown field when the provider is built, and the tests check this list
/// against that.
#[cfg(test)]
#[must_use]
fn uses_hashed_email(kind: &str) -> bool {
    matches!(kind, id5::Id5::KIND | liveramp::LiveRamp::KIND)
}

/// Whether a provider of `kind` excludes `source` where GDPR applies.
fn excludes_where_gdpr_applies(kind: &str, source: &str) -> bool {
    match kind {
        uid2::Uid2::KIND => uid2::excludes_where_gdpr_applies(source),
        liveintent::LiveIntent::KIND => liveintent::excludes_where_gdpr_applies(source),
        _ => false,
    }
}

/// Whether a provider of `kind` writes stable UIDs: IDs the publisher owns,
/// which no vendor rotates or expires. Their sources keep a UID for 365 days
/// unless the partner sets `uid_lifetime_days`.
fn writes_stable_uids(kind: &str) -> bool {
    kind == sharedid::SharedId::KIND
}

/// Builds the partner registry, marking the sources claimed by enabled
/// configured providers as provider-owned. A pull-sync partner's source is
/// not marked, so browser ingest and batch sync still fill it.
///
/// The sources any configured provider, enabled or disabled, excludes where
/// GDPR applies are marked too, so the UIDs already stored for them are
/// withheld from egress for a GDPR visitor. The sources of an enabled
/// provider whose kind writes stable UIDs are marked stable.
///
/// # Errors
///
/// Returns the same errors as [`PartnerRegistry::from_ec_with_kinds`],
/// including for an enabled provider whose kind is not registered.
pub fn partner_registry(ec: &Ec) -> Result<PartnerRegistry, Report<TrustedServerError>> {
    let mut registry = PartnerRegistry::from_ec_with_kinds(ec, is_registered_kind)?;
    for provider in &ec.identity_providers {
        for source in &provider.sources {
            if excludes_where_gdpr_applies(provider.kind(), source) {
                registry.exclude_where_gdpr_applies(source);
            }
            if provider.enabled && writes_stable_uids(provider.kind()) {
                registry.mark_stable_uids(source);
            }
        }
    }
    Ok(registry)
}

/// Warnings for the partners that set no `tcf_vendor_id`
/// ([`PartnerRegistry::partners_without_tcf_vendor`]), in config order.
///
/// Returns no warnings when the registry cannot be built; config validation
/// reports that failure itself.
#[must_use]
pub fn partner_tcf_vendor_warnings(ec: &Ec) -> Vec<String> {
    let Ok(registry) = partner_registry(&with_placeholder_partner_tokens(ec)) else {
        return Vec::new();
    };
    registry
        .partners_without_tcf_vendor()
        .map(|partner| {
            format!(
                "ec.partners `{}` ({}) sets no tcf_vendor_id, so a reader's TCF \
                 vendor refusal does not withhold it; set it when the partner has a \
                 TCF vendor ID",
                partner.name, partner.source_domain
            )
        })
        .collect()
}

/// Builds the provider for a configured `kind`.
///
/// # Errors
///
/// Returns [`ProviderConfigError::UnknownKind`] for an unregistered kind, or
/// any error from [`trusted_server_core::ec::provider::build_kind`].
pub fn build(
    config: &IdentityProviderConfig,
    secrets: &ProviderSecrets,
) -> Result<Box<dyn IdentityProvider>, Report<ProviderConfigError>> {
    match config.kind() {
        id5::Id5::KIND => build_kind::<id5::Id5>(config, secrets),
        liveintent::LiveIntent::KIND => build_kind::<liveintent::LiveIntent>(config, secrets),
        liveramp::LiveRamp::KIND => build_kind::<liveramp::LiveRamp>(config, secrets),
        connectid::ConnectId::KIND => build_kind::<connectid::ConnectId>(config, secrets),
        uid2::Uid2::KIND => build_kind::<uid2::Uid2>(config, secrets),
        sharedid::SharedId::KIND => build_kind::<sharedid::SharedId>(config, secrets),
        criteo::Criteo::KIND => build_kind::<criteo::Criteo>(config, secrets),
        unifiedid::UnifiedId::KIND => build_kind::<unifiedid::UnifiedId>(config, secrets),
        PullSync::KIND => build_kind::<PullSync>(config, secrets),
        kind => Err(Report::new(ProviderConfigError::UnknownKind)
            .attach(format!("kind `{kind}` is not registered"))),
    }
}

/// One `pull-sync` provider per partner with pull sync enabled, built from the
/// partner's existing fields with no config change.
///
/// Pull sync runs after the response has been sent, so a slow partner never
/// delays the page and a new EC whose row does not exist yet is never pulled.
/// Its hourly rate limit is the partner's `pull_sync_rate_limit`, which
/// partner validation keeps nonzero. The partner's `tcf_vendor_id`, when set,
/// gates every lookup as a provider's does.
pub fn pull_sync_providers(ec: &Ec) -> impl Iterator<Item = IdentityProviderConfig> + '_ {
    ec.partners
        .iter()
        .filter(|partner| partner.runs_pull_sync())
        .filter_map(|partner| {
            let endpoint = partner.pull_sync_url.clone()?;
            let mut config = IdentityProviderConfig::new(
                pull_sync_provider_id(&partner.source_domain),
                PullSync::KIND.to_owned(),
                endpoint,
                partner.pull_sync_allowed_domains.clone(),
                vec![partner.source_domain.clone()],
            );
            config.secrets.token = partner.ts_pull_token.clone();
            config.tcf_vendor_id = partner.tcf_vendor_id;
            config.collect = CollectTiming::AfterResponse;
            config.rate_limit_per_hour = NonZeroU32::new(partner.pull_sync_rate_limit);
            Some(config)
        })
}

/// Builds the coordinator for enabled providers collected before the
/// response (`collect = "page"`, the default).
///
/// Returns `None` when no such provider is enabled.
///
/// # Errors
///
/// Returns [`ProviderConfigError`] when a provider cannot be built or fails
/// the coordinator's configuration checks.
pub fn build_coordinator(
    settings: &Settings,
) -> Result<Option<ProviderCoordinator>, Report<ProviderConfigError>> {
    let partners = partner_registry(&settings.ec)
        .map_err(|report| report.change_context(ProviderConfigError::Invalid))?;
    build_coordinator_with(settings, Arc::new(partners))
}

/// Builds the page-phase coordinator against an already built partner
/// registry.
///
/// # Errors
///
/// Returns [`ProviderConfigError`] when a provider cannot be built or fails
/// the coordinator's configuration checks.
pub fn build_coordinator_with(
    settings: &Settings,
    partners: Arc<PartnerRegistry>,
) -> Result<Option<ProviderCoordinator>, Report<ProviderConfigError>> {
    build_phase_coordinator(
        settings,
        partners,
        CollectTiming::Page,
        Duration::from_millis(settings.ec.identity_budget_ms),
    )
}

/// Builds the coordinator for enabled providers collected after the response
/// has been sent (`collect = "after_response"`), against an already built
/// partner registry.
///
/// Its budget is `identity_after_response_budget_ms`. Returns `None` when no
/// such provider is enabled.
///
/// # Errors
///
/// Returns the same errors as [`build_coordinator_with`].
pub fn build_after_response_coordinator(
    settings: &Settings,
    partners: Arc<PartnerRegistry>,
) -> Result<Option<ProviderCoordinator>, Report<ProviderConfigError>> {
    build_phase_coordinator(
        settings,
        partners,
        CollectTiming::AfterResponse,
        Duration::from_millis(settings.ec.identity_after_response_budget_ms),
    )
}

/// Builds every enabled provider of both collection phases, as the Fastly
/// adapter does at startup, so a provider-specific setting error is reported
/// before deploy.
///
/// On Fastly such an error prevents application startup, so deploy-time
/// config validation (`ts config push`, `validate` and `diff`) calls this. Partner tokens may still be secret key names at that point;
/// they are replaced with placeholders for the check.
///
/// # Errors
///
/// Returns [`ProviderConfigError`] for the first provider that cannot be
/// built or fails the coordinator's configuration checks.
pub fn validate_providers(settings: &Settings) -> Result<(), Report<ProviderConfigError>> {
    let ec = with_placeholder_partner_tokens(&settings.ec);
    let partners = Arc::new(
        partner_registry(&ec)
            .map_err(|report| report.change_context(ProviderConfigError::Invalid))?,
    );
    build_phase_coordinator(
        settings,
        Arc::clone(&partners),
        CollectTiming::Page,
        Duration::from_millis(settings.ec.identity_budget_ms),
    )?;
    build_phase_coordinator(
        settings,
        partners,
        CollectTiming::AfterResponse,
        Duration::from_millis(settings.ec.identity_after_response_budget_ms),
    )?;
    Ok(())
}

/// Applies Prebid's `SharedID` storage to a `sharedid` provider.
///
/// When Prebid stores the `SharedID` in a cookie, fills `cookie_names` with
/// that cookie and turns `generate` on, unless the provider sets either
/// itself: the server creates a `SharedID` for a reader who has none and
/// writes it back to the cookie. When Prebid keeps the `SharedID` in local
/// storage only, turns `generate` off: Prebid never reads a server-made ID
/// there, so generating one would split the reader's identity.
fn with_prebid_sharedid_cookie<'config>(
    config: &'config IdentityProviderConfig,
    settings: &Settings,
) -> Cow<'config, IdentityProviderConfig> {
    if config.kind() != sharedid::SharedId::KIND {
        return Cow::Borrowed(config);
    }
    match settings.sharedid_storage() {
        SharedIdStorage::Cookie { name: cookie, .. }
            if !config.settings.contains_key(sharedid::COOKIE_NAMES_SETTING)
                || !config.settings.contains_key(sharedid::GENERATE_SETTING) =>
        {
            let mut config = config.clone();
            config
                .settings
                .entry(sharedid::COOKIE_NAMES_SETTING)
                .or_insert_with(|| serde_json::Value::from(vec![cookie]));
            config
                .settings
                .entry(sharedid::GENERATE_SETTING)
                .or_insert(serde_json::Value::Bool(true));
            Cow::Owned(config)
        }
        SharedIdStorage::LocalStorageOnly
            if config.settings.get(sharedid::GENERATE_SETTING)
                == Some(&serde_json::Value::Bool(true)) =>
        {
            log::warn!(
                "Identity providers: `{}` does not generate SharedID because Prebid keeps it in local storage",
                config.id
            );
            let mut config = config.clone();
            config.settings.insert(
                sharedid::GENERATE_SETTING.to_owned(),
                serde_json::Value::Bool(false),
            );
            Cow::Owned(config)
        }
        _ => Cow::Borrowed(config),
    }
}

fn build_phase_coordinator(
    settings: &Settings,
    partners: Arc<PartnerRegistry>,
    timing: CollectTiming,
    budget: Duration,
) -> Result<Option<ProviderCoordinator>, Report<ProviderConfigError>> {
    // Source ownership across both phases is checked when settings load
    // (`config::validate_identity_providers`), so only this phase's providers
    // are built and checked here.
    let configured = settings
        .ec
        .identity_providers
        .iter()
        .filter(|config| config.enabled)
        .cloned();
    let registered = configured
        .chain(pull_sync_providers(&settings.ec))
        .filter(|config| config.collect == timing)
        .map(|config| {
            let config = with_prebid_sharedid_cookie(&config, settings).into_owned();
            build(&config, &config.secrets)
                .map(|provider| RegisteredProvider::new(config, provider))
        })
        .collect::<Result<Vec<_>, Report<ProviderConfigError>>>()?;
    if registered.is_empty() {
        return Ok(None);
    }
    let pull_sync_concurrency = NonZeroUsize::new(settings.ec.pull_sync_concurrency);
    ProviderCoordinator::new(registered, partners, budget)?
        .with_pull_sync_concurrency(pull_sync_concurrency)
        .with_publisher_origin(&settings.publisher)
        .with_hashed_email_source(settings.ec.hashed_email.as_ref())
        .map(Some)
}

/// Builds provider coordinators shared by serving adapters.
///
/// # Errors
///
/// Returns a configuration error when an enabled provider cannot be constructed.
pub fn identity_providers(
    settings: &Settings,
) -> Result<trusted_server_core::ec::app::IdentityProviders, Report<TrustedServerError>> {
    let partners = Arc::new(partner_registry(&settings.ec)?);
    let page = build_coordinator_with(settings, Arc::clone(&partners))
        .map_err(|error| {
            error.change_context(TrustedServerError::Configuration {
                message: "identity provider configuration is invalid".to_owned(),
            })
        })?
        .map(Arc::new);
    let after_response = build_after_response_coordinator(settings, Arc::clone(&partners))
        .map_err(|error| {
            error.change_context(TrustedServerError::Configuration {
                message: "identity provider configuration is invalid".to_owned(),
            })
        })?
        .map(Arc::new);
    Ok(trusted_server_core::ec::app::IdentityProviders {
        partners,
        page,
        after_response,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use std::num::NonZeroU32;

    use std::num::NonZeroU16;
    use trusted_server_core::consent::ConsentContext;
    use trusted_server_core::ec::eid_types::{
        AgentType, EidFields, Expiry, ProviderId, SourceDomain, UidValue, UnixSeconds,
    };
    use trusted_server_core::ec::kv_types::{KvEid, KvEntry, KvPartnerId, KvUid};
    use trusted_server_core::ec::provider::validate_enabled_configs;
    use trusted_server_core::ec::provider_defaults::{KindDefaults, defaults_for};
    use trusted_server_core::settings::{EcPartner, IdentityProviderConfig};

    const SETTINGS_BASE: &str = r#"
        [[handlers]]
        path = "^/_ts/admin"
        username = "admin"
        password = "example-admin-password"

        [publisher]
        domain = "www.example.com"
        cookie_domain = ".example.com"
        origin_url = "https://origin.example.com"
        proxy_secret = "example-proxy-secret"

        [ec]
        passphrase = "example-passphrase-32-bytes-minimum"
    "#;

    fn settings_with(ec_tables: &str) -> Settings {
        Settings::from_toml(&format!("{SETTINGS_BASE}\n{ec_tables}"))
            .expect("should parse test settings")
    }

    fn kind_defaults(kind: &str) -> &'static KindDefaults {
        defaults_for(kind).expect("should have defaults for the kind")
    }

    const SHORT_FORM: &str = r#"
        [[ec.identity_providers]]
        kind = "sharedid"

        [[ec.identity_providers]]
        kind = "id5"
        [ec.identity_providers.settings]
        partner_id = 1234

        [[ec.identity_providers]]
        kind = "criteo"
    "#;

    /// The long form of [`SHORT_FORM`], written out from the defaults table.
    fn long_form() -> String {
        let mut toml = String::new();
        for kind in ["sharedid", "id5", "criteo"] {
            let defaults = kind_defaults(kind);
            for source in defaults.sources {
                toml.push_str(&format!(
                    "[[ec.partners]]\nname = {:?}\nsource_domain = {source:?}\nopenrtb_atype = {}\nbidstream_enabled = true\n\n",
                    defaults.partner_name, defaults.openrtb_atype
                ));
            }
        }
        for kind in ["sharedid", "id5", "criteo"] {
            let defaults = kind_defaults(kind);
            toml.push_str(&format!(
                "[[ec.identity_providers]]\nid = {kind:?}\nkind = {kind:?}\nallowed_domains = {:?}\nsources = {:?}\n",
                defaults.allowed_domains, defaults.sources
            ));
            if let Some(endpoint) = defaults.endpoint {
                toml.push_str(&format!("endpoint = {endpoint:?}\n"));
            }
            if let Some(id) = defaults.tcf_vendor_id {
                toml.push_str(&format!("tcf_vendor_id = {id}\n"));
            }
            if kind == "id5" {
                toml.push_str("[ec.identity_providers.settings]\npartner_id = 1234\n");
            }
            toml.push('\n');
        }
        toml
    }

    fn provider_summary(ec: &Ec) -> Vec<serde_json::Value> {
        ec.identity_providers
            .iter()
            .map(|config| {
                json!({
                    "id": config.id,
                    "kind": config.kind(),
                    "enabled": config.enabled,
                    "endpoint": config.endpoint,
                    "allowed_domains": config.allowed_domains,
                    "sources": config.sources,
                    "tcf_vendor_id": config.tcf_vendor_id,
                })
            })
            .collect()
    }

    fn partner_summary(ec: &Ec) -> Vec<serde_json::Value> {
        let mut partners = ec
            .partners
            .iter()
            .map(|partner| {
                json!({
                    "name": partner.name,
                    "source_domain": partner.source_domain,
                    "openrtb_atype": partner.openrtb_atype,
                    "bidstream_enabled": partner.bidstream_enabled,
                })
            })
            .collect::<Vec<_>>();
        partners.sort_by_key(|partner| partner["source_domain"].to_string());
        partners
    }

    #[test]
    fn short_form_resolves_like_the_long_form() {
        let short = settings_with(SHORT_FORM);
        let long = settings_with(&long_form());

        assert_eq!(
            provider_summary(&short.ec),
            provider_summary(&long.ec),
            "should resolve to the same providers"
        );
        assert_eq!(
            partner_summary(&short.ec),
            partner_summary(&long.ec),
            "should generate the same partner entries"
        );
        validate_providers(&short).expect("should validate the short form");
        assert!(
            build_coordinator(&short)
                .expect("should build the coordinator")
                .is_some(),
            "should run the listed kinds"
        );

        let json = serde_json::to_value(&short.ec).expect("should serialize ec");
        let mut reparsed: Ec = serde_json::from_value(json).expect("should parse ec");
        reparsed.apply_provider_defaults();

        assert_eq!(
            partner_summary(&reparsed),
            partner_summary(&short.ec),
            "should not generate partners twice"
        );
    }

    #[test]
    fn bare_liveramp_entry_reads_its_envelope_under_liveramp_com() {
        let settings = settings_with("[[ec.identity_providers]]\nkind = \"liveramp\"\n");

        validate_providers(&settings).expect("should validate a bare liveramp entry");
        assert_eq!(
            provider_summary(&settings.ec),
            vec![json!({
                "id": "liveramp",
                "kind": "liveramp",
                "enabled": true,
                "endpoint": null,
                "allowed_domains": [],
                "sources": ["liveramp.com"],
                "tcf_vendor_id": 97,
            })],
            "should default the source and vendor and leave the envelope lookup off"
        );
        assert_eq!(
            partner_summary(&settings.ec),
            vec![json!({
                "name": "LiveRamp",
                "source_domain": "liveramp.com",
                "openrtb_atype": 3,
                "bidstream_enabled": true,
            })],
            "should generate the liveramp.com partner"
        );
        assert!(
            build_coordinator(&settings)
                .expect("should build the coordinator")
                .is_some(),
            "should run the bare liveramp entry"
        );
    }

    #[test]
    fn unlisted_kinds_do_not_run() {
        let settings = settings_with(
            r#"
            [[ec.identity_providers]]
            kind = "criteo"
            "#,
        );

        let ids = settings
            .ec
            .identity_providers
            .iter()
            .map(|config| config.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["criteo"], "should list only the written kind");
        assert_eq!(
            settings.ec.partners.len(),
            kind_defaults("criteo").sources.len(),
            "should generate partners only for the listed kind"
        );
    }

    #[test]
    fn written_values_win_over_defaults() {
        let settings = settings_with(
            r#"
            [[ec.partners]]
            name = "Criteo written"
            source_domain = "criteo.example.com"
            bidstream_enabled = false

            [[ec.partners]]
            name = "ID5 written"
            source_domain = "id5.example.com"
            bidstream_enabled = true

            [[ec.identity_providers]]
            kind = "criteo"
            sources = ["criteo.example.com"]
            tcf_vendor_id = 9999

            [[ec.identity_providers]]
            id = "id5-custom"
            kind = "id5"
            endpoint = "https://id5.example.com/gs/v2"
            allowed_domains = ["id5.example.com"]
            sources = ["id5.example.com"]
            [ec.identity_providers.settings]
            partner_id = 1234

            [[ec.identity_providers]]
            kind = "sharedid"
            enabled = false
            "#,
        );

        let criteo = &settings.ec.identity_providers[0];
        assert_eq!(
            criteo.sources,
            ["criteo.example.com"],
            "should keep written sources"
        );
        assert_eq!(
            criteo.tcf_vendor_id.map(NonZeroU16::get),
            Some(9999),
            "should keep written vendor ID"
        );
        let id5 = &settings.ec.identity_providers[1];
        assert_eq!(id5.id, "id5-custom", "should keep written id");
        assert_eq!(
            id5.endpoint.as_deref(),
            Some("https://id5.example.com/gs/v2"),
            "should keep written endpoint"
        );
        assert_eq!(
            id5.tcf_vendor_id,
            kind_defaults("id5").tcf_vendor_id(),
            "should default the unwritten vendor ID"
        );
        assert_eq!(
            partner_summary(&settings.ec),
            [
                json!({ "name": "Criteo written", "source_domain": "criteo.example.com", "openrtb_atype": 3, "bidstream_enabled": false }),
                json!({ "name": "ID5 written", "source_domain": "id5.example.com", "openrtb_atype": 3, "bidstream_enabled": true }),
            ],
            "should generate no partner for written sources or a disabled kind"
        );
        validate_providers(&settings).expect("should validate");
        let enabled = settings
            .ec
            .identity_providers
            .iter()
            .filter(|config| config.enabled)
            .map(|config| config.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            enabled,
            ["criteo", "id5-custom"],
            "should switch off the disabled kind"
        );

        // A written partner for a default source also suppresses generated partners.
        let settings = settings_with(&format!(
            r#"
            [[ec.partners]]
            name = "Criteo written"
            source_domain = {:?}
            bidstream_enabled = false

            [[ec.identity_providers]]
            kind = "criteo"
            "#,
            kind_defaults("criteo").sources[0]
        ));

        assert_eq!(
            settings.ec.partners.len(),
            1,
            "should not generate a duplicate partner"
        );
        assert_eq!(
            settings.ec.partners[0].name, "Criteo written",
            "should keep the written partner"
        );
        assert!(
            !settings.ec.partners[0].bidstream_enabled,
            "should keep written fields"
        );
    }

    #[test]
    fn id5_without_partner_id_fails_validation_naming_the_field() {
        let settings = settings_with(
            r#"
            [[ec.identity_providers]]
            kind = "id5"
            "#,
        );

        let error = validate_providers(&settings).expect_err("should require partner_id");
        assert!(
            format!("{error:?}").contains("partner_id"),
            "should name the missing field: {error:?}"
        );
        assert!(
            identity_providers(&settings).is_err(),
            "should fail startup without partner_id"
        );
    }

    #[test]
    fn default_sources_are_gated_by_vendor_consent_whether_or_not_listed() {
        let criteo = kind_defaults("criteo");
        let id5 = kind_defaults("id5");
        let settings = settings_with(&format!(
            r#"
            [[ec.partners]]
            name = "Criteo browser ingest"
            source_domain = {:?}
            bidstream_enabled = true

            [[ec.identity_providers]]
            kind = "id5"
            [ec.identity_providers.settings]
            partner_id = 1234
            "#,
            criteo.sources[0]
        ));

        let registry = partner_registry(&settings.ec).expect("should build registry");
        let unlisted = registry
            .get(criteo.sources[0])
            .expect("should have the partner");
        assert!(
            unlisted
                .owner_tcf_vendor_ids
                .contains(&criteo.tcf_vendor_id().expect("should have vendor")),
            "should gate the unlisted kind's source behind its vendor"
        );
        let listed = registry
            .get(id5.sources[0])
            .expect("should have the partner");
        assert!(
            listed
                .owner_tcf_vendor_ids
                .contains(&id5.tcf_vendor_id().expect("should have vendor")),
            "should gate the listed kind's source behind its vendor"
        );
    }

    #[test]
    fn every_registered_kind_has_defaults() {
        for defaults in trusted_server_core::ec::provider_defaults::KIND_DEFAULTS {
            assert!(
                is_registered_kind(defaults.kind),
                "should register defaulted kind `{}`",
                defaults.kind
            );
        }
        for kind in [
            id5::Id5::KIND,
            liveintent::LiveIntent::KIND,
            liveramp::LiveRamp::KIND,
            connectid::ConnectId::KIND,
            uid2::Uid2::KIND,
            sharedid::SharedId::KIND,
            criteo::Criteo::KIND,
            unifiedid::UnifiedId::KIND,
        ] {
            assert!(
                trusted_server_core::ec::provider_defaults::defaults_for(kind).is_some(),
                "should have a defaults table for `{kind}`"
            );
        }
    }

    fn partners_for(settings: &Settings) -> Arc<PartnerRegistry> {
        Arc::new(partner_registry(&settings.ec).expect("should build partner registry"))
    }

    fn create_test_settings() -> Settings {
        Settings::from_toml(
            r#"
            [[handlers]]
            path = "^/_ts/admin"
            username = "admin"
            password = "example-admin-password"

            [publisher]
            domain = "www.example.com"
            cookie_domain = ".example.com"
            origin_url = "https://origin.example.com"
            proxy_secret = "example-proxy-secret"

            [ec]
            passphrase = "example-passphrase-32-bytes-minimum"
            "#,
        )
        .expect("should parse test settings")
    }

    #[test]
    fn only_lockr_capable_kinds_accept_lockr_settings() {
        for (kind, endpoint, sources, settings) in [
            (
                "id5",
                Some("https://id5.example.com/gs/v2"),
                json!(["id5.example.com"]),
                json!({ "partner_id": 1234 }),
            ),
            (
                "liveintent",
                Some("https://li.example.com/idex"),
                json!(["liveintent.com"]),
                json!({ "resolve": ["nonId"] }),
            ),
            ("liveramp", None, json!(["liveramp.example.com"]), json!({})),
            (
                "connectid",
                None,
                json!(["connectid.example.com"]),
                json!({}),
            ),
            ("uid2", None, json!(["uid2.example.com"]), json!({})),
            ("sharedid", None, json!(["sharedid.example.com"]), json!({})),
            ("criteo", None, json!(["criteo.example.com"]), json!({})),
            (
                "unifiedid",
                None,
                json!(["unifiedid.example.com"]),
                json!({}),
            ),
        ] {
            let mut settings = settings;
            settings["lockr"] = json!({ "enabled": true });
            let config: IdentityProviderConfig = serde_json::from_value(json!({
                "id": kind,
                "kind": kind,
                "endpoint": endpoint,
                "allowed_domains": ["id5.example.com", "li.example.com"],
                "sources": sources,
                "settings": settings,
            }))
            .expect("should parse provider config");

            let built = build(&config, &ProviderSecrets::default());

            assert_eq!(
                built.is_ok(),
                reads_lockr(kind),
                "should accept lockr settings only for capable kind {kind}"
            );
        }
    }

    #[test]
    fn no_provider_sends_the_ec_id() {
        for (kind, endpoint, sources, settings) in [
            (
                "id5",
                Some("https://id5.example.com/gs/v2"),
                json!(["id5.example.com"]),
                json!({ "partner_id": 1234 }),
            ),
            (
                "liveintent",
                Some("https://li.example.com/idex"),
                json!(["liveintent.com"]),
                json!({ "resolve": ["nonId"] }),
            ),
            ("liveramp", None, json!(["liveramp.example.com"]), json!({})),
            (
                "liveramp",
                Some("https://lr.example.com/api/identity/v2/envelope"),
                json!(["liveramp.example.com"]),
                json!({
                    "placement_id": 1,
                    "hashed_email": { "enabled": true, "path": ".liveramp" },
                }),
            ),
            (
                "connectid",
                None,
                json!(["connectid.example.com"]),
                json!({}),
            ),
            ("uid2", None, json!(["uid2.example.com"]), json!({})),
            ("sharedid", None, json!(["sharedid.example.com"]), json!({})),
            ("criteo", None, json!(["criteo.example.com"]), json!({})),
            (
                "unifiedid",
                None,
                json!(["unifiedid.example.com"]),
                json!({}),
            ),
        ] {
            let has_endpoint = endpoint.is_some();
            let config: IdentityProviderConfig = serde_json::from_value(json!({
                "id": kind,
                "kind": kind,
                "endpoint": endpoint,
                "allowed_domains": ["id5.example.com", "li.example.com", "lr.example.com"],
                "sources": sources,
                "settings": settings,
            }))
            .expect("should parse provider config");

            let built = build(&config, &ProviderSecrets::default())
                .unwrap_or_else(|error| panic!("should build {kind}: {error:?}"));

            assert!(
                !built.sends_ec_id(),
                "should not send the EC ID, checked {kind} (endpoint: {has_endpoint})"
            );
        }
    }

    #[test]
    fn enabled_lockr_rejects_an_empty_cookie_list() {
        let config: IdentityProviderConfig = serde_json::from_value(json!({
            "id": "uid2",
            "kind": "uid2",
            "sources": ["uid2.example.com"],
            "settings": { "lockr": { "enabled": true, "cookie_names": [] } },
        }))
        .expect("should parse provider config");

        let error = build(&config, &ProviderSecrets::default())
            .err()
            .expect("should reject an empty lockr cookie list");

        assert!(
            matches!(error.current_context(), ProviderConfigError::Invalid),
            "should report invalid config"
        );
    }

    #[test]
    fn unknown_kind_is_rejected() {
        let config: IdentityProviderConfig = toml::from_str(
            "id = \"p\"\nkind = \"missing\"\nendpoint = \"https://ids.example.com/\"\nallowed_domains = [\"ids.example.com\"]",
        )
        .expect("should parse");

        let error = build(&config, &ProviderSecrets::default())
            .err()
            .expect("should reject unknown kind");

        assert!(
            matches!(error.current_context(), ProviderConfigError::UnknownKind),
            "should report unknown kind"
        );
    }

    #[test]
    fn no_enabled_provider_builds_no_coordinator() {
        let mut settings = create_test_settings();
        settings.ec.identity_providers = vec![
            toml::from_str(
                "id = \"p\"\nkind = \"missing\"\nenabled = false\nendpoint = \"https://ids.example.com/\"",
            )
            .expect("should parse"),
        ];

        let coordinator = build_coordinator(&settings).expect("should skip disabled providers");

        assert!(coordinator.is_none(), "should build no coordinator");
    }

    #[test]
    fn pull_sync_partner_runs_after_the_response() {
        let mut settings = create_test_settings();
        settings.ec.partners = vec![
            toml::from_str(
                r#"
                name = "Pull partner"
                source_domain = "partner.example.com"
                pull_sync_enabled = true
                pull_sync_url = "https://sync.example.com/pull"
                pull_sync_allowed_domains = ["sync.example.com"]
                ts_pull_token = "example-pull-token-32-bytes-minimum"
                "#,
            )
            .expect("should parse partner"),
        ];

        let page = build_coordinator(&settings).expect("should build page providers");
        let partners = Arc::new(partner_registry(&settings.ec).expect("should build partners"));
        let after_response = build_after_response_coordinator(&settings, partners)
            .expect("should build pull-sync providers")
            .expect("should build an after-response coordinator");

        assert!(
            page.is_none(),
            "should not run pull sync before the response"
        );
        assert!(
            !after_response.is_empty(),
            "should run pull sync after the response"
        );
    }

    /// Whether `registry` serves a UID that `owner` stored for `source`.
    fn serves_owned_uid(registry: &PartnerRegistry, owner: &str, source: &SourceDomain) -> bool {
        let now = UnixSeconds::new(1_000);
        let uid = KvUid::new(
            UidValue::try_from("pulled-uid").expect("should build uid"),
            AgentType::try_from(1).expect("should build atype"),
            None,
            Some(ProviderId::new(owner)),
            Expiry::At(UnixSeconds::new(2_000)),
        );
        let record = KvPartnerId::from_eids(vec![KvEid::new(EidFields::default(), vec![uid])], now)
            .expect("should keep the live UID");
        let consent = ConsentContext::default();
        let mut entry = KvEntry::new(&consent, None, now.get(), "www.example.com");
        entry.ids.insert(source.as_str().to_owned(), record);
        entry.live_eids(registry, &consent, now).next().is_some()
    }

    #[test]
    fn partner_registry_configures_the_owner_each_pull_sync_provider_records() {
        // Arrange: pull sync records its provider ID, which keeps the
        // partner's mixed-case spelling, as the owner of every UID it stores
        // under the normalized source. Loading the settings validates them.
        let settings = settings_with(
            r#"
            [[ec.partners]]
            name = "Pull partner"
            source_domain = "Partner.Example.COM"
            bidstream_enabled = true
            pull_sync_enabled = true
            pull_sync_url = "https://sync.example.com/pull"
            pull_sync_allowed_domains = ["sync.example.com"]
            ts_pull_token = "example-pull-token-32-bytes-minimum"
            "#,
        );
        let registry = partner_registry(&settings.ec).expect("should build partners");

        // Act
        let providers = pull_sync_providers(&settings.ec).collect::<Vec<_>>();
        let coordinator = build_after_response_coordinator(
            &settings,
            Arc::new(partner_registry(&settings.ec).expect("should build partners")),
        )
        .expect("should build the pull-sync provider");

        // Assert
        assert!(
            coordinator.is_some_and(|coordinator| !coordinator.is_empty()),
            "should run the mixed-case partner's pull sync after the response"
        );
        assert_eq!(providers.len(), 1, "should build one pull-sync provider");
        for provider in &providers {
            let [source] = provider.sources.as_slice() else {
                panic!("should claim exactly one source");
            };
            let source = SourceDomain::try_from(source.as_str()).expect("should parse source");
            assert!(
                serves_owned_uid(&registry, &provider.id, &source),
                "should configure `{}` as an owner of `{source}`",
                provider.id
            );
        }
        // Pin the stored spelling, so a shared change to how both sides build
        // the owner ID cannot strand owners that rows already hold.
        assert_eq!(
            providers[0].id, "pull-sync:Partner.Example.COM",
            "should keep the configured spelling in the generated owner ID"
        );
        let normalized =
            SourceDomain::try_from("partner.example.com").expect("should parse source");
        assert!(
            serves_owned_uid(&registry, "pull-sync:Partner.Example.COM", &normalized),
            "should serve a stored mixed-case owner under the normalized source"
        );
        let other = SourceDomain::try_from("partner.example.com").expect("should parse source");
        assert!(
            !serves_owned_uid(
                &registry,
                &pull_sync_provider_id("other.example.com"),
                &other
            ),
            "should withhold a UID whose owner the registry does not configure"
        );
    }

    fn pull_partner(extra: &str) -> EcPartner {
        toml::from_str(&format!(
            r#"
            name = "Pull partner"
            source_domain = "partner.example.com"
            pull_sync_enabled = true
            pull_sync_url = "https://sync.example.com/pull"
            pull_sync_allowed_domains = ["sync.example.com"]
            ts_pull_token = "example-pull-token-32-bytes-minimum"
            {extra}
            "#
        ))
        .expect("should parse partner")
    }

    #[test]
    fn pull_sync_provider_carries_the_partner_vendor() {
        let mut settings = create_test_settings();
        settings.ec.partners = vec![pull_partner("tcf_vendor_id = 755")];
        let mut unset = create_test_settings();
        unset.ec.partners = vec![pull_partner("")];

        let provider = pull_sync_providers(&settings.ec)
            .next()
            .expect("should build the pull-sync provider");
        let without = pull_sync_providers(&unset.ec)
            .next()
            .expect("should build the pull-sync provider");

        assert_eq!(
            provider.tcf_vendor_id.map(NonZeroU16::get),
            Some(755),
            "should gate pull sync on the partner's vendor"
        );
        assert!(
            without.tcf_vendor_id.is_none(),
            "should leave pull sync ungated without a partner vendor"
        );
    }

    #[test]
    fn pull_partner_with_a_vendor_validates_and_builds() {
        let mut settings = create_test_settings();
        settings.ec.partners = vec![pull_partner("tcf_vendor_id = 755")];

        validate_providers(&settings).expect("should accept a pull partner with a vendor");
        let partners = Arc::new(partner_registry(&settings.ec).expect("should build partners"));
        let after_response = build_after_response_coordinator(&settings, partners)
            .expect("should build the pull-sync provider")
            .expect("should build an after-response coordinator");

        assert!(
            !after_response.is_empty(),
            "should run the vendor-gated pull partner after the response"
        );
    }

    #[test]
    fn partner_tcf_vendor_warnings_name_partners_without_a_vendor() {
        let mut settings = create_test_settings();
        settings.ec.partners = vec![
            pull_partner(""),
            toml::from_str(
                "name = \"Vendor partner\"\nsource_domain = \"vendor.example.com\"\ntcf_vendor_id = 7",
            )
            .expect("should parse partner"),
        ];

        let warnings = partner_tcf_vendor_warnings(&settings.ec);

        assert_eq!(warnings.len(), 1, "should warn once: {warnings:?}");
        assert!(
            warnings[0].contains("Pull partner") && warnings[0].contains("partner.example.com"),
            "should name the partner without a vendor: {warnings:?}"
        );
    }

    #[test]
    fn enabled_unknown_kind_fails_runtime_and_deploy_validation() {
        for (case, deploy, id, source) in [
            ("runtime build", false, "p", "ids.example.com"),
            ("deploy validation", true, "missing", "criteo.com"),
        ] {
            let mut settings = if deploy {
                settings_with_cookie_providers("page", "page")
            } else {
                create_test_settings()
            };
            settings.ec.identity_providers.push(
                toml::from_str(&format!("id = {id:?}\nkind = \"missing\"\nendpoint = \"https://ids.example.com/\"\nsources = [{source:?}]"))
                    .unwrap_or_else(|error| {
                        panic!("{case}: should parse unregistered provider: {error:?}")
                    }),
            );

            let result = if deploy {
                validate_providers(&settings)
            } else {
                build_coordinator(&settings).map(|_| ())
            };
            let Err(error) = result else {
                panic!("{case}: should reject enabled provider whose kind is missing");
            };

            assert!(
                matches!(error.current_context(), ProviderConfigError::Invalid),
                "{case}: should classify configuration error"
            );
            assert!(error.frames().filter_map(|frame| frame.downcast_ref::<TrustedServerError>()).any(|cause| matches!(
                cause, TrustedServerError::Configuration { message }
                if message.contains(&format!("`{id}`")) && message.contains("kind `missing`") && message.contains("which this build does not include")
            )), "{case}: should name provider and unregistered kind: {error:?}");
        }
    }

    fn settings_with_cookie_providers(sharedid_collect: &str, criteo_collect: &str) -> Settings {
        let mut settings = create_test_settings();
        settings.ec.partners = ["pubcid.org", "criteo.com"]
            .iter()
            .map(|source| {
                toml::from_str(&format!(
                    "name = \"{source}\"\nsource_domain = \"{source}\"\nbidstream_enabled = true"
                ))
                .expect("should parse partner")
            })
            .collect();
        settings.ec.identity_providers = vec![
            toml::from_str(&format!(
                "id = \"sharedid\"\nkind = \"sharedid\"\nsources = [\"pubcid.org\"]\ncollect = \"{sharedid_collect}\""
            ))
            .expect("should parse sharedid"),
            toml::from_str(&format!(
                "id = \"criteo\"\nkind = \"criteo\"\nsources = [\"criteo.com\"]\ncollect = \"{criteo_collect}\""
            ))
            .expect("should parse criteo"),
        ];
        settings
    }

    fn with_prebid_sharedid(settings: &mut Settings, storage: &serde_json::Value) {
        settings
            .integrations
            .insert_config(
                "prebid",
                &json!({
                    "enabled": true,
                    "external_bundle_url": "https://assets.example/prebid/trusted-prebid.js",
                    "external_bundle_sha256": "a".repeat(64),
                    "external_bundle_sri": format!("sha384-{}", "A".repeat(64)),
                    "managed_user_ids": [{ "name": "sharedId", "storage": storage }],
                }),
            )
            .expect("should configure Prebid");
    }

    #[test]
    fn sharedid_configuration_respects_prebid_storage_and_explicit_overrides() {
        for (
            case,
            storage,
            generate,
            cookie_names,
            effective_generate,
            effective_names,
            borrowed,
        ) in [
            (
                "cookie defaults",
                Some("cookie"),
                None,
                None,
                Some(true),
                Some("_pubcid"),
                false,
            ),
            (
                "local-storage default",
                Some("html5"),
                None,
                None,
                None,
                None,
                true,
            ),
            (
                "local storage disables generation",
                Some("html5"),
                Some(true),
                None,
                Some(false),
                None,
                false,
            ),
            (
                "explicit generate false",
                Some("cookie"),
                Some(false),
                None,
                Some(false),
                Some("_pubcid"),
                false,
            ),
            (
                "explicit cookie name",
                Some("cookie"),
                None,
                Some("_example_sharedid"),
                Some(true),
                Some("_example_sharedid"),
                false,
            ),
            ("without Prebid", None, None, None, None, None, true),
        ] {
            let mut settings = settings_with_cookie_providers("page", "page");
            if let Some(storage) = storage {
                with_prebid_sharedid(&mut settings, &json!({"type": storage, "name": "_pubcid"}));
            }
            let input = &mut settings.ec.identity_providers[0].settings;
            if let Some(generate) = generate {
                input.insert("generate".to_owned(), json!(generate));
            }
            if let Some(cookie_names) = cookie_names {
                input.insert("cookie_names".to_owned(), json!([cookie_names]));
            }

            let config = with_prebid_sharedid_cookie(&settings.ec.identity_providers[0], &settings);

            assert_eq!(
                matches!(config, Cow::Borrowed(_)),
                borrowed,
                "{case}: should only rewrite when needed"
            );
            assert_eq!(
                config.settings.get("generate"),
                effective_generate.map(|flag| json!(flag)).as_ref(),
                "{case}: should preserve the expected generation policy"
            );
            assert_eq!(
                config.settings.get("cookie_names"),
                effective_names.map(|name| json!([name])).as_ref(),
                "{case}: should preserve the expected cookie names"
            );
        }
    }

    fn liveramp_provider(collect: &str, settings: &str) -> IdentityProviderConfig {
        toml::from_str(&format!(
            "id = \"liveramp\"\nkind = \"liveramp\"\nsources = [\"liveramp.example.com\"]\n\
             endpoint = \"https://envelope.example.com/api/identity/v2/envelope\"\n\
             allowed_domains = [\"envelope.example.com\"]\ncollect = \"{collect}\"\n\
             [settings]\n{settings}"
        ))
        .expect("should parse liveramp")
    }

    /// `LiveRamp` settings for a complete hashed-email envelope lookup.
    const LIVERAMP_LOOKUP: &str =
        "placement_id = 14\nhashed_email = { enabled = true, path = \".liveramp\" }";

    fn settings_with_liveramp(collect: &str, settings: &str) -> Settings {
        let mut configured = settings_with_cookie_providers("page", "page");
        configured.ec.hashed_email = Some(
            toml::from_str("endpoint = \"https://www.example.com/api/user/status\"")
                .expect("should parse the hashed email source"),
        );
        configured.ec.partners.push(
            toml::from_str(
                "name = \"liveramp\"\nsource_domain = \"liveramp.example.com\"\nbidstream_enabled = true",
            )
            .expect("should parse partner"),
        );
        configured
            .ec
            .identity_providers
            .push(liveramp_provider(collect, settings));
        configured
    }

    #[test]
    fn validate_providers_accepts_buildable_providers_in_both_phases() {
        let page = settings_with_liveramp("page", LIVERAMP_LOOKUP);
        let after = settings_with_liveramp("after_response", LIVERAMP_LOOKUP);

        validate_providers(&page).expect("should accept a buildable page provider");
        validate_providers(&after).expect("should accept a buildable after-response provider");
    }

    #[test]
    fn a_hashed_email_path_is_resolved_on_the_publisher_origin() {
        for (origin_url, accepted) in [
            ("https://origin.example.com", true),
            ("http://origin.example.com", false),
        ] {
            let mut settings = settings_with_liveramp("page", LIVERAMP_LOOKUP);
            settings.publisher.origin_url = origin_url.to_owned();
            settings.ec.hashed_email = Some(
                toml::from_str("endpoint = \"/api/user/status\"")
                    .expect("should parse the hashed email source"),
            );

            let result = validate_providers(&settings);

            assert_eq!(
                result.is_ok(),
                accepted,
                "should accept a path only on an https origin ({origin_url}): {result:?}"
            );
        }
    }

    #[test]
    fn validation_rejects_incomplete_hashed_email_provider_configuration() {
        for phase in ["page", "after_response"] {
            for (case, provider_settings, missing_endpoint) in [
                ("incomplete provider", "placement_id = 14", false),
                ("missing status endpoint", LIVERAMP_LOOKUP, true),
            ] {
                let mut settings = settings_with_liveramp(phase, provider_settings);
                if missing_endpoint {
                    settings.ec.hashed_email = None;
                }

                let Err(error) = validate_providers(&settings) else {
                    panic!("{phase}/{case}: should reject incomplete provider");
                };
                assert!(
                    matches!(error.current_context(), ProviderConfigError::Invalid),
                    "{phase}/{case}: should report invalid provider config"
                );
                if missing_endpoint {
                    assert!(
                        error
                            .frames()
                            .filter_map(|frame| frame.downcast_ref::<String>())
                            .any(|msg| msg.contains("[ec.hashed_email] is not configured")),
                        "{phase}/{case}: should name the missing status endpoint"
                    );
                }
            }
        }
    }

    #[test]
    fn only_hashed_email_capable_kinds_accept_hashed_email_settings() {
        for (kind, endpoint, sources, settings) in [
            (
                "id5",
                Some("https://id5.example.com/gs/v2"),
                json!(["id5.example.com"]),
                json!({ "partner_id": 1234 }),
            ),
            (
                "liveintent",
                Some("https://li.example.com/idex"),
                json!(["liveintent.com"]),
                json!({ "resolve": ["nonId"] }),
            ),
            (
                "liveramp",
                Some("https://lr.example.com/api/identity/v2/envelope"),
                json!(["liveramp.example.com"]),
                json!({ "placement_id": 1 }),
            ),
            (
                "connectid",
                None,
                json!(["connectid.example.com"]),
                json!({}),
            ),
            ("uid2", None, json!(["uid2.example.com"]), json!({})),
            ("sharedid", None, json!(["sharedid.example.com"]), json!({})),
            ("criteo", None, json!(["criteo.example.com"]), json!({})),
            (
                "unifiedid",
                None,
                json!(["unifiedid.example.com"]),
                json!({}),
            ),
        ] {
            let mut settings = settings;
            settings["hashed_email"] = json!({ "enabled": true, "path": ".hash" });
            let config: IdentityProviderConfig = serde_json::from_value(json!({
                "id": kind,
                "kind": kind,
                "endpoint": endpoint,
                "allowed_domains": ["id5.example.com", "li.example.com", "lr.example.com"],
                "sources": sources,
                "settings": settings,
            }))
            .expect("should parse provider config");

            let built = build(&config, &ProviderSecrets::default());

            assert_eq!(
                built.is_ok(),
                uses_hashed_email(kind),
                "should accept hashed_email settings only for capable kind {kind}"
            );
            if let Ok(provider) = built {
                assert!(
                    provider.hashed_email_path().is_some(),
                    "should expose the path for {kind}"
                );
            }
        }
    }

    #[test]
    fn validate_providers_accepts_partner_tokens_that_are_still_key_names() {
        let mut settings = settings_with_cookie_providers("page", "page");
        settings.ec.partners[0] = toml::from_str(
            "name = \"pubcid.org\"\nsource_domain = \"pubcid.org\"\nbidstream_enabled = true\napi_token = \"partner_token_key\"",
        )
        .expect("should parse partner with a token key name");

        validate_providers(&settings).expect("should not resolve partner token key names");
    }

    #[test]
    fn parses_an_optional_hourly_rate_limit() {
        let limited: IdentityProviderConfig = toml::from_str(
            "id = \"sharedid\"\nkind = \"sharedid\"\nsources = [\"pubcid.org\"]\nrate_limit_per_hour = 2",
        )
        .expect("should parse a rate limit");
        let zero = toml::from_str::<IdentityProviderConfig>(
            "id = \"sharedid\"\nkind = \"sharedid\"\nsources = [\"pubcid.org\"]\nrate_limit_per_hour = 0",
        );

        assert_eq!(
            limited.rate_limit_per_hour.map(NonZeroU32::get),
            Some(2),
            "should keep the hourly limit"
        );
        assert!(zero.is_err(), "should reject a zero limit");
        let settings = settings_with_cookie_providers("page", "page");
        assert!(
            settings.ec.identity_providers[0]
                .rate_limit_per_hour
                .is_none(),
            "should leave the limit unset by default"
        );
    }

    #[test]
    fn builds_provider_coordinators_only_for_selected_collection_phases() {
        let mut default = settings_with_cookie_providers("page", "page");
        default.ec.identity_providers = vec![
            toml::from_str("id = \"sharedid\"\nkind = \"sharedid\"\nsources = [\"pubcid.org\"]")
                .expect("should parse default sharedid"),
        ];
        for (case, settings, page, after) in [
            ("default phase", default, true, false),
            (
                "split phases",
                settings_with_cookie_providers("page", "after_response"),
                true,
                true,
            ),
            (
                "only after response",
                settings_with_cookie_providers("after_response", "after_response"),
                false,
                true,
            ),
        ] {
            let page_result = build_coordinator(&settings)
                .unwrap_or_else(|error| panic!("{case}: should build page coordinator: {error:?}"));
            let after_result = build_after_response_coordinator(&settings, partners_for(&settings))
                .unwrap_or_else(|error| {
                    panic!("{case}: should build after-response coordinator: {error:?}")
                });
            assert_eq!(
                page_result.is_some(),
                page,
                "{case}: should build page coordinator only for its phase"
            );
            assert_eq!(
                after_result.is_some(),
                after,
                "{case}: should build after-response coordinator only for its phase"
            );
            assert!(
                page_result.is_none_or(|coordinator| !coordinator.is_empty()),
                "{case}: should hold at least one page provider when built"
            );
            assert!(
                after_result.is_none_or(|coordinator| !coordinator.is_empty()),
                "{case}: should hold at least one after-response provider when built"
            );
        }
    }

    #[test]
    fn rejects_a_source_claimed_in_both_phases() {
        let mut settings = settings_with_cookie_providers("page", "after_response");
        settings.ec.identity_providers[1] = toml::from_str(
            "id = \"sharedid-late\"\nkind = \"sharedid\"\nsources = [\"pubcid.org\"]\ncollect = \"after_response\"",
        )
        .expect("should parse second sharedid");

        let partners = partner_registry(&settings.ec).expect("should build partner registry");

        let result = validate_enabled_configs(&settings.ec.identity_providers, &partners);

        assert!(
            result.is_err(),
            "should reject a source claimed by providers in different phases"
        );
    }

    #[test]
    fn partner_registry_marks_uid2_sources_excluded_where_gdpr_applies() {
        for (case, uid2_source, standalone) in [
            (
                "default sources with disabled UID2 provider",
                "uidapi.com",
                true,
            ),
            ("normalized LiveIntent UID2 source", "UIDAPI.COM.", false),
        ] {
            let mut settings = settings_with_cookie_providers("page", "page");
            for source in ["uidapi.com", "liveintent.example.com"] {
                settings.ec.partners.push(
                    toml::from_str(&format!(
                        "name = {source:?}\nsource_domain = {source:?}\nbidstream_enabled = true"
                    ))
                    .unwrap_or_else(|error| panic!("{case}: should parse partner: {error:?}")),
                );
            }
            if standalone {
                settings.ec.identity_providers.push(toml::from_str(
                    "id = \"uid2\"\nkind = \"uid2\"\nenabled = false\nsources = [\"uidapi.com\"]",
                ).unwrap_or_else(|error| panic!("{case}: should parse UID2: {error:?}")));
            }
            let sources = if standalone {
                format!("[\"liveintent.example.com\", {uid2_source:?}]")
            } else {
                format!("[{uid2_source:?}]")
            };
            settings.ec.identity_providers.push(toml::from_str(&format!(
                "id = \"liveintent\"\nkind = \"liveintent\"\nenabled = false\nsources = {sources}",
            )).unwrap_or_else(|error| panic!("{case}: should parse LiveIntent: {error:?}")));

            let registry = partner_registry(&settings.ec)
                .unwrap_or_else(|error| panic!("{case}: should build partner registry: {error:?}"));

            for (source, excluded) in [
                ("uidapi.com", true),
                ("liveintent.example.com", false),
                ("pubcid.org", false),
            ] {
                assert_eq!(
                    registry
                        .get(source)
                        .unwrap_or_else(|| panic!(
                            "{case}: should have configured partner {source}"
                        ))
                        .excluded_where_gdpr_applies,
                    excluded,
                    "{case}: should apply GDPR exclusion only to UID2 source {source}"
                );
            }
        }
    }

    #[test]
    fn partner_registry_honors_configured_and_provider_default_uid_lifetimes() {
        for (case, enabled, override_lifetime, source, days) in [
            ("enabled SharedID", true, false, "pubcid.org", Some(365)),
            ("vendor expiry", true, false, "criteo.com", None),
            ("disabled SharedID", false, false, "pubcid.org", None),
            ("publisher override", true, true, "pubcid.org", Some(30)),
        ] {
            let mut settings = settings_with_cookie_providers("page", "page");
            settings.ec.identity_providers[0].enabled = enabled;
            if override_lifetime {
                settings.ec.partners[0] = toml::from_str(
                    "name = \"pubcid.org\"\nsource_domain = \"pubcid.org\"\nbidstream_enabled = true\nuid_lifetime_days = 30",
                ).unwrap_or_else(|error| {
                    panic!("{case}: should parse partner lifetime override: {error:?}")
                });
            }

            let registry = partner_registry(&settings.ec)
                .unwrap_or_else(|error| panic!("{case}: should build partner registry: {error:?}"));

            let expected = days.map(|days| Duration::from_secs(days * 24 * 60 * 60));
            assert_eq!(
                registry
                    .get(source)
                    .unwrap_or_else(|| panic!("{case}: should register partner {source}"))
                    .uid_lifetime(),
                expected,
                "{case}: should choose the expected lifetime override"
            );
        }
    }

    #[test]
    fn rejects_an_unknown_collect_timing() {
        toml::from_str::<IdentityProviderConfig>(
            "id = \"sharedid\"\nkind = \"sharedid\"\ncollect = \"later\"",
        )
        .expect_err("should reject an unknown `collect` value");
    }
}
