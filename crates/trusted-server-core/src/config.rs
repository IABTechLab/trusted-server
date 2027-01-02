//! Trusted Server typed app-config for the `ts` CLI.
//!
//! This module adapts the existing [`Settings`] shape to `EdgeZero`'s typed
//! blob app-config pipeline. The on-disk TOML remains the normal
//! `trusted-server.toml` structure; the CLI serializes the validated settings
//! as a single [`edgezero_core::blob_envelope::BlobEnvelope`] value through
//! `EdgeZero`'s typed config push path.

use std::borrow::Cow;

use edgezero_core::app_config::{SecretField, SecretKind, SecretPathSegment};
use edgezero_core::config_diagnostics::{ApprovedDiagnostic, ValidationPathSegment};
use error_stack::Report;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use url::{Host, Url};
use validator::{Validate, ValidationError, ValidationErrors};

use crate::ec::provider::validate_enabled_configs;
use crate::ec::registry::{PULL_SYNC_KIND, PULL_SYNC_PROVIDER_ID_PREFIX, PartnerRegistry};
use crate::error::TrustedServerError;
use crate::integrations::{
    adserver_mock::AdServerMockConfig,
    aps::ApsConfig,
    datadome::DataDomeConfig,
    didomi::DidomiIntegrationConfig,
    google_tag_manager::GoogleTagManagerConfig,
    gpt::GptConfig,
    gpt_diagnostics::{GPT_DIAGNOSTICS_INTEGRATION_ID, GptDiagnosticsConfig},
    js_asset_proxy::{JS_ASSET_PROXY_INTEGRATION_ID, JsAssetProxyConfig, JsAssetProxyMode},
    lockr::LockrConfig,
    nextjs::NextJsIntegrationConfig,
    osano::OsanoConfig,
    permutive::PermutiveConfig,
    prebid,
    sourcepoint::SourcepointConfig,
    testlight::TestlightConfig,
};
use crate::redacted::Redacted;
use crate::response_privacy::is_forbidden_operator_response_header;
use crate::settings::{AssetOriginAuth, Ec, IntegrationConfig, IntegrationSettings, Settings};

const DEPLOY_VALIDATION_FIELD: &str = "trusted_server";

// Attach only fixed diagnostics at the validation boundary. The underlying
// report can name arbitrary map keys or include rejected configuration values.
const fn deploy_diagnostic(code: &'static str, explanation: &'static str) -> ApprovedDiagnostic {
    ApprovedDiagnostic {
        path: &[ValidationPathSegment::Field(DEPLOY_VALIDATION_FIELD)],
        code,
        explanation,
    }
}

const DISABLED_TLS_CHECK: ApprovedDiagnostic = deploy_diagnostic(
    "disabled_tls_check",
    "Remove proxy.certificate_check = false. The adapter and platform control certificate verification.",
);
const UNKNOWN_INTEGRATION: ApprovedDiagnostic = deploy_diagnostic(
    "unknown_integration",
    "Unknown integration ID. Check the table names under [integrations].",
);
const INVALID_INTEGRATION: ApprovedDiagnostic = deploy_diagnostic(
    "invalid_integration",
    "Invalid integration configuration. Check field names and settings under [integrations].",
);
const PLACEHOLDER: ApprovedDiagnostic = deploy_diagnostic(
    "deploy_placeholder",
    "Insecure default. Replace template values in [publisher] (including publisher.public_origin) and [request_signing].",
);
pub(crate) const INVALID_IDENTITY_ENDPOINT: ApprovedDiagnostic = deploy_diagnostic(
    "invalid_identity_endpoint",
    "Check proxy.identity_endpoints for invalid origins, paths or duplicate entries.",
);
const INVALID_HASHED_EMAIL_ENDPOINT: ApprovedDiagnostic = deploy_diagnostic(
    "invalid_hashed_email_endpoint",
    "ec.hashed_email.endpoint must be on publisher.domain, one of its subdomains or a host in ec.hashed_email.allowed_hosts, and have no username or password. List the exact host, without a scheme, port or wildcard.",
);
// Field validation raises this one, so it sits at the table's own path.
const INVALID_HASHED_EMAIL_REQUEST: ApprovedDiagnostic = ApprovedDiagnostic {
    path: &[
        ValidationPathSegment::Field("ec"),
        ValidationPathSegment::Field("hashed_email"),
        ValidationPathSegment::Field("__all__"),
    ],
    code: "hashed_email_request",
    explanation: "Check [ec.hashed_email]: body needs method = \"POST\"; header names and fixed values must be valid, and no header may be Cookie, Host, Content-Length or Transfer-Encoding; query names must not be empty or already in endpoint; cookie names must not be empty; host_header must be a host with an optional port, without a scheme or path.",
};

const DEPLOY_VALIDATED_INTEGRATION_IDS: &[&str] = &[
    #[cfg(feature = "test-utils")]
    crate::test_support::async_html_finalization::ID,
    "prebid",
    "aps",
    "adserver_mock",
    "testlight",
    "nextjs",
    "permutive",
    "lockr",
    "didomi",
    "sourcepoint",
    "osano",
    "google_tag_manager",
    "datadome",
    "gpt",
    "gpt_diagnostics",
    JS_ASSET_PROXY_INTEGRATION_ID,
];

/// Typed app-config root used by the `ts` CLI.
///
/// This wrapper preserves the existing [`Settings`] TOML/JSON shape while
/// giving the CLI a single type that implements `EdgeZero`'s app-config metadata
/// traits and Trusted Server deploy-time validation.
#[derive(Debug, Clone)]
pub struct TrustedServerAppConfig {
    settings: Settings,
}

impl TrustedServerAppConfig {
    /// Creates a push-valid app-config wrapper from [`Settings`].
    ///
    /// # Errors
    ///
    /// Returns [`TrustedServerError::Configuration`] when push-safe validation
    /// fails.
    pub fn new(mut settings: Settings) -> Result<Self, Report<TrustedServerError>> {
        settings.publisher.normalize()?;
        let app_config = Self::from_normalized_settings(settings);
        edgezero_core::app_config::validate_excluding_secrets(&app_config).map_err(|errors| {
            Report::new(TrustedServerError::Configuration {
                message: format!("Configuration validation failed: {errors}"),
            })
        })?;
        Ok(app_config)
    }

    fn from_normalized_settings(settings: Settings) -> Self {
        for diagnostic in publisher_origin_diagnostics(&settings.publisher) {
            log::warn!("{diagnostic}");
        }
        Self { settings }
    }

    /// Consumes the wrapper and returns the inner [`Settings`].
    #[must_use]
    pub fn into_settings(self) -> Settings {
        self.settings
    }

    /// Returns the inner [`Settings`].
    #[must_use]
    pub fn settings(&self) -> &Settings {
        &self.settings
    }
}

impl Serialize for TrustedServerAppConfig {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.settings.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for TrustedServerAppConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let mut settings = Settings::deserialize(deserializer)?;
        settings
            .normalize_deserialized()
            .map_err(serde::de::Error::custom)?;
        Ok(Self::from_normalized_settings(settings))
    }
}

fn publisher_origin_diagnostics(publisher: &crate::settings::Publisher) -> Vec<&'static str> {
    let Some(origin) = publisher.public_origin.as_deref() else {
        return vec![
            "publisher.public_origin is unset; generated first-party URLs use https://{publisher.domain}, not the serving page's scheme, host or port. Verify this endpoint before deployment, or configure publisher.public_origin.",
        ];
    };
    // Syntax errors belong to normalization and validation, not advisories.
    let Ok(origin) = Url::parse(origin) else {
        return Vec::new();
    };
    let Some(host) = origin.host() else {
        return Vec::new();
    };
    let host_name = host.to_string().to_ascii_lowercase();
    let domain = publisher.domain.to_ascii_lowercase();
    let in_cookie_scope = host_name == domain
        || host_name
            .strip_suffix(&domain)
            .is_some_and(|prefix| prefix.ends_with('.'));
    let loopback = match host {
        Host::Domain(name) => {
            let name = name.trim_end_matches('.');
            name == "localhost" || name.ends_with(".localhost")
        }
        Host::Ipv4(address) => address.is_loopback(),
        Host::Ipv6(address) => {
            address.is_loopback()
                || address
                    .to_ipv4_mapped()
                    .is_some_and(|address| address.is_loopback())
        }
    };
    let mut diagnostics = Vec::new();
    if !in_cookie_scope {
        diagnostics.push(
            "publisher.public_origin is outside the EC cookie scope derived from publisher.domain; EC cookies are not shared with this host. Verify this endpoint before deployment.",
        );
    }
    if origin.scheme() == "http" && !loopback {
        diagnostics.push(
            "publisher.public_origin uses HTTP on a non-loopback host; first-party URLs do not use encrypted transport. Use HTTPS before deployment unless HTTP is intentional.",
        );
    }
    diagnostics
}

impl Validate for TrustedServerAppConfig {
    fn validate(&self) -> Result<(), ValidationErrors> {
        let mut errors = self.settings.validate().err().unwrap_or_default();
        if let Err(report) = validate_settings_for_deploy(&self.settings) {
            errors.add(DEPLOY_VALIDATION_FIELD, report_to_validation_error(&report));
        }
        if errors.errors().is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

impl edgezero_core::app_config::AppConfigMeta for TrustedServerAppConfig {
    fn validation_diagnostics() -> &'static [ApprovedDiagnostic] {
        &[
            DISABLED_TLS_CHECK,
            UNKNOWN_INTEGRATION,
            INVALID_INTEGRATION,
            PLACEHOLDER,
            INVALID_IDENTITY_ENDPOINT,
            INVALID_HASHED_EMAIL_ENDPOINT,
            INVALID_HASHED_EMAIL_REQUEST,
        ]
    }

    fn secret_fields() -> Vec<SecretField> {
        let field = |path: Vec<SecretPathSegment>, optional| SecretField {
            kind: SecretKind::KeyInDefault,
            optional,
            path,
        };
        let object = |name: &'static str| SecretPathSegment::Field(Cow::Borrowed(name));
        let optional_object =
            |name: &'static str| SecretPathSegment::OptionalField(Cow::Borrowed(name));

        vec![
            field(vec![object("publisher"), object("proxy_secret")], false),
            field(vec![object("ec"), object("passphrase")], false),
            field(
                vec![
                    object("ec"),
                    optional_object("partners"),
                    SecretPathSegment::ArrayEach,
                    object("api_token"),
                ],
                true,
            ),
            field(
                vec![
                    object("ec"),
                    optional_object("partners"),
                    SecretPathSegment::ArrayEach,
                    object("ts_pull_token"),
                ],
                true,
            ),
            field(
                vec![
                    object("ec"),
                    optional_object("identity_providers"),
                    SecretPathSegment::ArrayEach,
                    optional_object("secrets"),
                    object("token"),
                ],
                true,
            ),
            field(
                vec![
                    object("handlers"),
                    SecretPathSegment::ArrayEach,
                    object("password"),
                ],
                false,
            ),
            field(
                vec![
                    optional_object("trusted_client_ip"),
                    object("shared_secret"),
                ],
                false,
            ),
            field(
                vec![
                    optional_object("trusted_forwarder"),
                    object("shared_secret"),
                ],
                false,
            ),
            field(
                vec![optional_object("tinybird"), object("auction_token_secret")],
                true,
            ),
            field(
                vec![
                    optional_object("integrations"),
                    optional_object("datadome"),
                    object("server_side_key_secret_name"),
                ],
                true,
            ),
            field(
                vec![
                    optional_object("integrations"),
                    optional_object("datadome"),
                    optional_object("protection_test_bypass"),
                    object("credential_secret_name"),
                ],
                true,
            ),
            field(
                vec![
                    optional_object("proxy"),
                    optional_object("asset_routes"),
                    SecretPathSegment::ArrayEach,
                    optional_object("auth"),
                    object("access_key_id"),
                ],
                true,
            ),
            field(
                vec![
                    optional_object("proxy"),
                    optional_object("asset_routes"),
                    SecretPathSegment::ArrayEach,
                    optional_object("auth"),
                    object("secret_access_key"),
                ],
                true,
            ),
            field(
                vec![
                    optional_object("proxy"),
                    optional_object("asset_routes"),
                    SecretPathSegment::ArrayEach,
                    optional_object("auth"),
                    object("session_token"),
                ],
                true,
            ),
        ]
    }
}

/// Runs Trusted Server push-time validation for app config.
///
/// Secret fields contain secret-store key names at this stage, so this function
/// deliberately excludes checks that require resolved values. The `EdgeZero` CLI
/// additionally calls [`edgezero_core::app_config::validate_excluding_secrets`]
/// to remove validators attached to those leaves.
///
/// # Errors
///
/// Returns [`TrustedServerError`] when non-secret configuration or a secret key
/// reference is invalid.
pub fn validate_settings_for_deploy(settings: &Settings) -> Result<(), Report<TrustedServerError>> {
    let unknown_ids = unknown_integration_ids(settings);
    if !unknown_ids.is_empty() {
        return Err(Report::new(TrustedServerError::Configuration {
            message: format!(
                "Unknown integration IDs: {}. Known integration IDs: {}",
                unknown_ids.join(", "),
                DEPLOY_VALIDATED_INTEGRATION_IDS.join(", ")
            ),
        })
        .attach_opaque(UNKNOWN_INTEGRATION));
    }
    validate_secret_key_references(settings)?;
    validate_non_secret_deploy_placeholders(settings)
        .map_err(|error| error.attach_opaque(PLACEHOLDER))?;
    reject_disabled_certificate_check(settings)
        .map_err(|error| error.attach_opaque(DISABLED_TLS_CHECK))?;
    reject_origin_readthrough(settings)?;
    reject_origin_url_userinfo(settings)?;
    reject_hashed_email_endpoint_scope(settings)
        .map_err(|error| error.attach_opaque(INVALID_HASHED_EMAIL_ENDPOINT))?;
    reject_forbidden_operator_response_headers(settings)?;
    validate_js_asset_proxy_config(settings)?;
    validate_gpt_diagnostics_config(settings)?;

    let mut structural_settings = settings.clone();
    structural_settings.prepare_runtime()?;
    structural_settings.validate_admin_coverage()?;

    let plan = crate::auction::compile_auction_plan(settings)?;
    validate_enabled_integrations(settings, &plan, false)
        .map_err(|error| error.attach_opaque(INVALID_INTEGRATION))?;
    PartnerRegistry::validate_config_for_deploy(&settings.ec.partners)?;
    // Provider kinds are registered outside core, so `ts config` refuses an
    // enabled provider whose kind is not registered by building it.
    validate_identity_providers(&with_placeholder_partner_tokens(&settings.ec))?;
    Ok(())
}

/// Runs Trusted Server runtime validation after secret references are resolved.
///
/// # Errors
///
/// Returns [`TrustedServerError`] when resolved secrets or runtime-only
/// configuration checks are invalid.
pub fn validate_settings_for_runtime(
    settings: &Settings,
) -> Result<(), Report<TrustedServerError>> {
    crate::proxy_policy::CompiledProxyPolicy::compile(&settings.proxy.identity_endpoints)?;
    warn_ignored_certificate_check(settings);
    warn_ignored_origin_readthrough(settings);
    warn_origin_url_userinfo(settings);
    warn_hashed_email_endpoint_scope(settings);
    for id in unknown_integration_ids(settings) {
        log::warn!(
            "Unknown integration ID '{id}' is ignored; check the integration name or remove its configuration"
        );
    }
    settings.reject_placeholder_secrets()?;
    validate_js_asset_proxy_config(settings)?;
    validate_gpt_diagnostics_config(settings)?;
    settings.validate_admin_handler_passwords()?;
    let plan = crate::auction::compile_auction_plan(settings)?;
    validate_enabled_integrations(settings, &plan, true)?;
    PartnerRegistry::from_ec(&settings.ec).map(|_| ())?;
    validate_identity_providers(&settings.ec)?;
    Ok(())
}

/// Rejects an unsupported setting that does not control certificate verification.
///
/// The adapter and platform determine verification for outbound requests,
/// including partner and identity requests.
///
/// # Errors
///
/// Returns [`TrustedServerError::Configuration`] when the setting is `false`.
fn reject_disabled_certificate_check(
    settings: &Settings,
) -> Result<(), Report<TrustedServerError>> {
    if settings.proxy.certificate_check {
        return Ok(());
    }
    Err(Report::new(TrustedServerError::Configuration {
        message: "proxy.certificate_check = false is not supported; the adapter and platform determine outbound certificate verification, including partner and identity requests"
            .to_owned(),
    }))
}

/// Rejects `creative_opportunities.origin_readthrough_enabled = true`, because origin
/// readthrough is unavailable.
///
/// # Errors
///
/// Returns [`TrustedServerError::Configuration`] when the setting is `true`.
fn reject_origin_readthrough(settings: &Settings) -> Result<(), Report<TrustedServerError>> {
    let enabled = settings
        .creative_opportunities
        .as_ref()
        .is_some_and(|config| config.origin_readthrough_enabled == Some(true));
    if !enabled {
        return Ok(());
    }
    Err(Report::new(TrustedServerError::Configuration {
        message: "creative_opportunities.origin_readthrough_enabled = true is not supported; origin readthrough is unavailable"
            .to_owned(),
    }))
}

/// Rejects a `publisher.origin_url` that carries userinfo.
///
/// The publisher forward refuses such a target, so every publisher request would
/// answer 400. The error never echoes the URL, which holds the credentials.
///
/// # Errors
///
/// Returns [`TrustedServerError::Configuration`] when the URL has a username or password.
fn reject_origin_url_userinfo(settings: &Settings) -> Result<(), Report<TrustedServerError>> {
    if !origin_url_has_userinfo(settings) {
        return Ok(());
    }
    Err(Report::new(TrustedServerError::Configuration {
        message:
            "publisher.origin_url must not contain userinfo; put credentials in a header instead"
                .to_owned(),
    }))
}

/// Whether `publisher.origin_url` carries a username or password.
fn origin_url_has_userinfo(settings: &Settings) -> bool {
    url::Url::parse(&settings.publisher.origin_url)
        .is_ok_and(|url| !url.username().is_empty() || url.password().is_some())
}

/// Rejects an `[ec.hashed_email]` endpoint that would receive the visitor's
/// cookies outside the publisher's cookie scope without being listed in
/// `allowed_hosts`, or that carries userinfo.
///
/// The status call sends the visitor's whole `Cookie` header, which the
/// browser only ever sends to `publisher.domain` and its subdomains. The
/// error never echoes the URL, which may hold credentials.
///
/// # Errors
///
/// Returns [`TrustedServerError::Configuration`] when the endpoint's host is
/// neither in that scope nor listed, or the URL has a username or password.
fn reject_hashed_email_endpoint_scope(
    settings: &Settings,
) -> Result<(), Report<TrustedServerError>> {
    match hashed_email_endpoint_problem(settings) {
        None => Ok(()),
        Some(problem) => Err(Report::new(TrustedServerError::Configuration {
            message: format!("ec.hashed_email.endpoint {problem}"),
        })),
    }
}

/// Why the `[ec.hashed_email]` endpoint must not receive the visitor's
/// cookies, if it must not. An endpoint that does not parse is left to field
/// validation.
fn hashed_email_endpoint_problem(settings: &Settings) -> Option<&'static str> {
    let source = settings.ec.hashed_email.as_ref()?;
    let url = url::Url::parse(&source.endpoint).ok()?;
    if !url.username().is_empty() || url.password().is_some() {
        return Some("must not contain a username or password");
    }
    let host = url.host_str()?.to_ascii_lowercase();
    if source
        .allowed_hosts
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(&host))
    {
        return None;
    }
    let domain = settings.publisher.domain.to_ascii_lowercase();
    let in_cookie_scope = host == domain
        || host
            .strip_suffix(&domain)
            .is_some_and(|prefix| prefix.ends_with('.'));
    (!in_cookie_scope).then_some(
        "must be on publisher.domain, one of its subdomains or a host in allowed_hosts, because it receives the visitor's whole Cookie header",
    )
}

/// Warns that a live `[ec.hashed_email]` endpoint receives cookies it should not.
///
/// A config that predates the rejection keeps loading, and its status call
/// still carries the visitor's cookies there. The warning never echoes the
/// URL.
fn warn_hashed_email_endpoint_scope(settings: &Settings) {
    if let Some(problem) = hashed_email_endpoint_problem(settings) {
        log::warn!("ec.hashed_email.endpoint {problem}; correct it and push the config again");
    }
}

/// Warns that a live `publisher.origin_url` with userinfo fails every publisher request.
///
/// A config that predates the rejection keeps loading, but the publisher
/// forward refuses such a target, so each publisher request answers 400. The
/// warning never echoes the URL, which holds the credentials.
fn warn_origin_url_userinfo(settings: &Settings) {
    if origin_url_has_userinfo(settings) {
        log::warn!(
            "publisher.origin_url contains userinfo, so every publisher request answers 400; put the credentials in a header and push the config again"
        );
    }
}

/// Rejects operator `response_headers` entries that Trusted Server never sends:
/// `Trailer`, `Content-Length`, and the hop-by-hop fields.
///
/// Response egress owns message framing, so such an entry would fail the
/// response or silently change it. Runtime skips one with a warning instead.
///
/// # Errors
///
/// Returns [`TrustedServerError::Configuration`] naming every such entry.
fn reject_forbidden_operator_response_headers(
    settings: &Settings,
) -> Result<(), Report<TrustedServerError>> {
    let mut names: Vec<String> = settings
        .response_headers
        .keys()
        .filter(|name| is_forbidden_operator_response_header(name))
        .map(|name| format!("`{name}`"))
        .collect();
    if names.is_empty() {
        return Ok(());
    }
    names.sort_unstable();
    Err(Report::new(TrustedServerError::Configuration {
        message: format!(
            "response_headers must not set {}; framing and hop-by-hop fields belong to response egress",
            names.join(", ")
        ),
    }))
}

/// Warns that a live `proxy.certificate_check = false` is ignored.
///
/// A config that predates the rejection keeps serving. The adapter and platform
/// determine outbound certificate verification, independently of this setting.
fn warn_ignored_certificate_check(settings: &Settings) {
    if !settings.proxy.certificate_check {
        log::warn!(
            "proxy.certificate_check = false is ignored; the adapter and platform determine outbound certificate verification, including partner and identity requests. Remove the setting before the next config push"
        );
    }
}

/// Warns that a live `creative_opportunities.origin_readthrough_enabled = true` is ignored.
///
/// Origin readthrough is unavailable: the publisher origin is always fetched
/// with the ad-stack bypass or the platform default cache policy, as if the
/// setting were `false`. A config that predates the rejection keeps serving.
fn warn_ignored_origin_readthrough(settings: &Settings) {
    if settings
        .creative_opportunities
        .as_ref()
        .is_some_and(|config| config.origin_readthrough_enabled == Some(true))
    {
        log::warn!(
            "creative_opportunities.origin_readthrough_enabled = true is ignored; origin readthrough is unavailable. Remove the setting before the next config push"
        );
    }
}

fn unknown_integration_ids(settings: &Settings) -> Vec<&str> {
    let mut ids = settings
        .integrations
        .keys()
        .map(String::as_str)
        .filter(|id| !DEPLOY_VALIDATED_INTEGRATION_IDS.contains(id))
        .collect::<Vec<_>>();
    ids.sort_unstable();
    ids
}

fn validate_gpt_diagnostics_config(settings: &Settings) -> Result<(), Report<TrustedServerError>> {
    let Some(raw_config) = settings.integrations.get(GPT_DIAGNOSTICS_INTEGRATION_ID) else {
        return Ok(());
    };
    // Validate this dependency even when the normal integration lookup skips
    // disabled integrations, including the default when enabled is omitted.
    let config: GptDiagnosticsConfig = serde_json::from_value(raw_config.clone())
        .map_err(|error| IntegrationSettings::parse_error(GPT_DIAGNOSTICS_INTEGRATION_ID, error))?;
    config.validate().map_err(|error| {
        Report::new(TrustedServerError::Configuration {
            message: format!(
                "integration startup failed for `{GPT_DIAGNOSTICS_INTEGRATION_ID}`: {error}"
            ),
        })
    })
}

/// Returns a copy of `ec` whose partner tokens are unique placeholders.
///
/// Deploy validation runs before secret references are resolved, so partner
/// tokens still hold secret key names that would fail the runtime length
/// check when the partner registry is built.
#[must_use]
pub fn with_placeholder_partner_tokens(ec: &Ec) -> Ec {
    let mut ec = ec.clone();
    for (index, partner) in ec.partners.iter_mut().enumerate() {
        if partner.api_token.is_some() {
            partner.api_token = Some(Redacted::new(format!("{index:0>64}")));
        }
        if partner.ts_pull_token.is_some() {
            partner.ts_pull_token = Some(Redacted::new(format!("{index:1>64}")));
        }
    }
    ec
}

/// Checks the identity-provider rules core owns.
///
/// Unknown kinds and capability checks need the provider crate; the adapter
/// builds the coordinators at startup and fails to start on either.
fn validate_identity_providers(ec: &Ec) -> Result<(), Report<TrustedServerError>> {
    if ec.identity_providers.is_empty() {
        return Ok(());
    }
    // Pull-sync providers come only from partner config, which carries the
    // pull token and rate limit; configuring the kind directly bypasses both.
    if let Some(config) = ec
        .identity_providers
        .iter()
        .find(|config| config.kind() == PULL_SYNC_KIND)
    {
        return Err(Report::new(TrustedServerError::Configuration {
            message: format!(
                "ec.identity_providers: provider `{}` uses kind `{PULL_SYNC_KIND}`; configure pull sync on its [[ec.partners]] entry instead",
                config.id
            ),
        }));
    }
    // Generated pull-sync provider IDs share this prefix; an enabled provider
    // using it could collide with one and share its opt-out and rate-limit
    // state.
    if let Some(config) = ec
        .identity_providers
        .iter()
        .find(|config| config.enabled && config.id.starts_with(PULL_SYNC_PROVIDER_ID_PREFIX))
    {
        return Err(Report::new(TrustedServerError::Configuration {
            message: format!(
                "ec.identity_providers: provider ID `{}` uses the reserved prefix `{PULL_SYNC_PROVIDER_ID_PREFIX}` of generated pull-sync providers",
                config.id
            ),
        }));
    }
    let partners = PartnerRegistry::from_ec(ec)?;
    validate_enabled_configs(&ec.identity_providers, &partners).map_err(|report| {
        let detail = report
            .frames()
            .filter_map(|frame| frame.downcast_ref::<String>())
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("; ");
        report.change_context(TrustedServerError::Configuration {
            message: format!("ec.identity_providers: {detail}"),
        })
    })?;
    // Pull-sync partners run as providers too; a source claimed by both would
    // fail the coordinator build at startup.
    for config in ec.identity_providers.iter().filter(|config| config.enabled) {
        if let Some(source) = config.sources.iter().find(|source| {
            partners
                .find_by_source_domain(source)
                .is_some_and(|partner| partner.runs_pull_sync)
        }) {
            return Err(Report::new(TrustedServerError::Configuration {
                message: format!(
                    "ec.identity_providers: source `{source}` of provider `{}` is also claimed by a pull-sync partner",
                    config.id
                ),
            }));
        }
    }
    Ok(())
}

fn validate_js_asset_proxy_config(settings: &Settings) -> Result<(), Report<TrustedServerError>> {
    let Some(raw_config) = settings.integrations.get(JS_ASSET_PROXY_INTEGRATION_ID) else {
        return Ok(());
    };

    let config: JsAssetProxyConfig = serde_json::from_value(raw_config.clone())
        .map_err(|error| IntegrationSettings::parse_error(JS_ASSET_PROXY_INTEGRATION_ID, error))?;
    config.validate().map_err(|error| {
        Report::new(TrustedServerError::Configuration {
            message: format!(
                "integration startup failed for `{JS_ASSET_PROXY_INTEGRATION_ID}`: {error}"
            ),
        })
    })?;
    validate_js_asset_proxy_prebid_overlap(settings, &config)
}

/// Rejects `enabled` JS assets that Prebid's script interception would remove.
///
/// Prebid removes publisher Prebid.js tags to keep a single Prebid instance next
/// to the managed bundle. JS Asset Proxy decides first and its replacement is
/// terminal, so an `enabled` asset for such a URL would load a second Prebid.js
/// copy. Every conflicting asset is reported in one error.
fn validate_js_asset_proxy_prebid_overlap(
    settings: &Settings,
    config: &JsAssetProxyConfig,
) -> Result<(), Report<TrustedServerError>> {
    if !config.enabled {
        return Ok(());
    }
    let Some(prebid_config) =
        settings.integration_config::<prebid::PrebidIntegrationConfig>("prebid")?
    else {
        return Ok(());
    };
    let conflicts: Vec<String> = config
        .assets
        .iter()
        .filter(|asset| {
            asset.proxy == JsAssetProxyMode::Enabled
                && prebid_config.matches_script_url(&asset.origin_url)
        })
        .map(|asset| format!("`{}` (origin_url `{}`)", asset.path, asset.origin_url))
        .collect();
    if conflicts.is_empty() {
        return Ok(());
    }
    Err(Report::new(TrustedServerError::Configuration {
        message: format!(
            "integration startup failed for `{JS_ASSET_PROXY_INTEGRATION_ID}`: assets {} have proxy = \"enabled\" in [[integrations.js_asset_proxy.assets]], but [integrations.prebid] script_patterns intercept those URLs to prevent duplicate Prebid instances; set proxy = \"disabled\" to keep Prebid's interception, set proxy = \"blocked\" to remove the script, or remove the matching pattern from [integrations.prebid] script_patterns (not recommended; may duplicate the managed bundle)",
            conflicts.join(", ")
        ),
    }))
}

fn validate_enabled_integrations(
    settings: &Settings,
    plan: &crate::auction::AuctionPlan,
    resolved_secrets: bool,
) -> Result<(), Report<TrustedServerError>> {
    validate_prebid(settings, plan)?;
    validate_integration::<ApsConfig>(settings, "aps")?;
    validate_integration::<AdServerMockConfig>(settings, "adserver_mock")?;
    #[cfg(feature = "test-utils")]
    validate_integration::<crate::test_support::async_html_finalization::FixtureConfig>(
        settings,
        crate::test_support::async_html_finalization::ID,
    )?;
    validate_integration::<TestlightConfig>(settings, "testlight")?;
    validate_integration::<NextJsIntegrationConfig>(settings, "nextjs")?;
    validate_integration::<PermutiveConfig>(settings, "permutive")?;
    validate_integration::<LockrConfig>(settings, "lockr")?;
    validate_integration::<DidomiIntegrationConfig>(settings, "didomi")?;
    validate_integration::<SourcepointConfig>(settings, "sourcepoint")?;
    validate_integration::<OsanoConfig>(settings, "osano")?;
    validate_integration::<GoogleTagManagerConfig>(settings, "google_tag_manager")?;
    if let Some(config) = settings.integration_config::<DataDomeConfig>("datadome")? {
        if resolved_secrets {
            crate::integrations::datadome::DataDomeIntegration::validate_config_for_startup(
                config,
            )?;
        } else {
            crate::integrations::datadome::DataDomeIntegration::validate_config_for_deploy(config)?;
        }
    }
    validate_integration::<GptConfig>(settings, "gpt")?;
    validate_integration::<GptDiagnosticsConfig>(settings, "gpt_diagnostics")?;

    Ok(())
}

fn validate_prebid(
    settings: &Settings,
    plan: &crate::auction::AuctionPlan,
) -> Result<(), Report<TrustedServerError>> {
    let Some(config) = settings.integration_config::<prebid::PrebidIntegrationConfig>("prebid")?
    else {
        return Ok(());
    };
    prebid::validate_browser_config_for_startup(&config, &settings.proxy.allowed_domains)?;
    prebid::validate_browser_bidder_ownership(&config, plan)
}

fn validate_integration<T>(
    settings: &Settings,
    integration_id: &str,
) -> Result<bool, Report<TrustedServerError>>
where
    T: IntegrationConfig,
{
    settings
        .integration_config::<T>(integration_id)
        .map(|config| config.is_some())
}

fn validate_non_secret_deploy_placeholders(
    settings: &Settings,
) -> Result<(), Report<TrustedServerError>> {
    let mut insecure_fields = Vec::new();

    if crate::settings::Publisher::is_placeholder_domain(&settings.publisher.domain) {
        insecure_fields.push("publisher.domain");
    }
    if crate::settings::Publisher::is_placeholder_cookie_domain(&settings.publisher.cookie_domain) {
        insecure_fields.push("publisher.cookie_domain");
    }
    if crate::settings::Publisher::is_placeholder_origin_url(&settings.publisher.origin_url) {
        insecure_fields.push("publisher.origin_url");
    }
    if settings
        .publisher
        .public_origin
        .as_deref()
        .is_some_and(crate::settings::Publisher::is_placeholder_public_origin)
    {
        insecure_fields.push("publisher.public_origin");
    }
    if let Some(request_signing) = &settings.request_signing {
        if crate::settings::RequestSigning::is_unusable_store_id(&request_signing.config_store_id) {
            insecure_fields.push("request_signing.config_store_id");
        }
        if crate::settings::RequestSigning::is_unusable_store_id(&request_signing.secret_store_id) {
            insecure_fields.push("request_signing.secret_store_id");
        }
    }

    if insecure_fields.is_empty() {
        return Ok(());
    }

    Err(Report::new(TrustedServerError::InsecureDefault {
        field: insecure_fields.join(", "),
    }))
}

fn validate_secret_key_references(settings: &Settings) -> Result<(), Report<TrustedServerError>> {
    validate_secret_key_reference(
        "publisher.proxy_secret",
        settings.publisher.proxy_secret.expose(),
    )?;
    validate_secret_key_reference("ec.passphrase", settings.ec.passphrase.expose())?;

    for (index, partner) in settings.ec.partners.iter().enumerate() {
        if let Some(token) = &partner.api_token {
            validate_secret_key_reference(
                &format!("ec.partners[{index}].api_token"),
                token.expose(),
            )?;
        }
        if let Some(token) = &partner.ts_pull_token {
            validate_secret_key_reference(
                &format!("ec.partners[{index}].ts_pull_token"),
                token.expose(),
            )?;
        }
    }

    for (index, provider) in settings.ec.identity_providers.iter().enumerate() {
        if let Some(token) = &provider.secrets.token {
            validate_secret_key_reference(
                &format!("ec.identity_providers[{index}].secrets.token"),
                token.expose(),
            )?;
        }
    }

    for (index, handler) in settings.handlers.iter().enumerate() {
        validate_secret_key_reference(
            &format!("handlers[{index}].password"),
            handler.password.expose(),
        )?;
    }

    if let Some(trusted_client_ip) = &settings.trusted_client_ip {
        validate_secret_key_reference(
            "trusted_client_ip.shared_secret",
            trusted_client_ip.shared_secret.expose(),
        )?;
    }

    if let Some(trusted_forwarder) = &settings.trusted_forwarder {
        validate_secret_key_reference(
            "trusted_forwarder.shared_secret",
            trusted_forwarder.shared_secret.expose(),
        )?;
    }

    if settings.tinybird.enabled {
        let token = settings
            .tinybird
            .auction_token_secret
            .as_ref()
            .ok_or_else(|| missing_secret_key_reference("tinybird.auction_token_secret"))?;
        validate_secret_key_reference("tinybird.auction_token_secret", token.expose())?;
    }

    if let Some(datadome) = settings.integration_config::<DataDomeConfig>("datadome")? {
        if datadome.enable_protection {
            let key = datadome
                .server_side_key_secret_name
                .as_ref()
                .ok_or_else(|| {
                    missing_secret_key_reference(
                        "integrations.datadome.server_side_key_secret_name",
                    )
                })?;
            validate_secret_key_reference(
                "integrations.datadome.server_side_key_secret_name",
                key.expose(),
            )?;
        }
        if let Some(bypass) = datadome
            .protection_test_bypass
            .as_ref()
            .filter(|bypass| bypass.enabled)
        {
            let credential = bypass.credential_secret_name.as_ref().ok_or_else(|| {
                missing_secret_key_reference(
                    "integrations.datadome.protection_test_bypass.credential_secret_name",
                )
            })?;
            validate_secret_key_reference(
                "integrations.datadome.protection_test_bypass.credential_secret_name",
                credential.expose(),
            )?;
        }
    }

    for (index, route) in settings.proxy.asset_routes.iter().enumerate() {
        let Some(AssetOriginAuth::S3SigV4(auth)) = route.auth.as_ref() else {
            continue;
        };
        validate_secret_key_reference(
            &format!("proxy.asset_routes[{index}].auth.access_key_id"),
            auth.access_key_id.expose(),
        )?;
        validate_secret_key_reference(
            &format!("proxy.asset_routes[{index}].auth.secret_access_key"),
            auth.secret_access_key.expose(),
        )?;
        if let Some(token) = &auth.session_token {
            validate_secret_key_reference(
                &format!("proxy.asset_routes[{index}].auth.session_token"),
                token.expose(),
            )?;
        }
    }

    Ok(())
}

fn validate_secret_key_reference(
    path: &str,
    key_name: &str,
) -> Result<(), Report<TrustedServerError>> {
    if key_name.trim().is_empty() {
        return Err(missing_secret_key_reference(path));
    }
    Ok(())
}

fn missing_secret_key_reference(path: &str) -> Report<TrustedServerError> {
    Report::new(TrustedServerError::Configuration {
        message: format!("secret key reference at `{path}` must not be empty"),
    })
}

fn report_to_validation_error(report: &Report<TrustedServerError>) -> ValidationError {
    let code = report
        .downcast_ref::<ApprovedDiagnostic>()
        .map_or("trusted_server_deploy_validation", |diagnostic| {
            diagnostic.code
        });
    let mut error = ValidationError::new(code);
    error.message = Some(Cow::Owned(report.to_string()));
    error
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::auction_config_types::{NotificationConfig, ProviderConfig, RoutingMode};
    use crate::redacted::Redacted;
    use crate::settings::{ProxyAssetRoute, S3SigV4AuthConfig, TrustedClientIpConfig};
    use crate::test_support::logging::LogCapture;
    use crate::test_support::tests::crate_test_settings_str;
    use edgezero_core::app_config::AppConfigMeta;
    use edgezero_core::blob_envelope::BlobEnvelope;

    #[test]
    fn typed_config_checks_ec_cookie_lifetime() {
        for days in [1, 30, 365, 400] {
            let toml =
                crate_test_settings_str().replace("[ec]", &format!("[ec]\nmax_age_days = {days}"));
            let mut config: TrustedServerAppConfig =
                toml::from_str(&toml).expect("should decode valid lifetime for config push");
            config.settings.proxy.allowed_domains = valid_settings().proxy.allowed_domains;
            TrustedServerAppConfig::new(config.into_settings())
                .expect("should validate lifetime for config push");
        }
        let settings =
            Settings::from_toml(&crate_test_settings_str()).expect("should parse settings");
        for invalid in [
            serde_json::json!(0),
            serde_json::json!(401),
            serde_json::json!("30"),
            serde_json::json!(1.5),
            serde_json::json!(true),
        ] {
            let mut value = serde_json::to_value(&settings).expect("should serialize settings");
            value["ec"]["max_age_days"] = invalid;
            let error = serde_json::from_value::<TrustedServerAppConfig>(value)
                .expect_err("should reject invalid lifetime before config push");
            assert!(
                error.to_string().contains("ec.max_age_days"),
                "should identify lifetime field: {error}"
            );
        }
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    #[allow(dead_code)]
    struct LegacyCreativeOpportunitiesConfig {
        gam_network_id: String,
        #[serde(default)]
        auction_timeout_ms: Option<u32>,
        #[serde(default)]
        price_granularity: serde_json::Value,
        #[serde(default)]
        slot: Vec<serde_json::Value>,
    }

    fn app_config_with_creative_opportunities(
        gam_unit_path: Option<&str>,
    ) -> TrustedServerAppConfig {
        let mut toml = crate_test_settings_str();
        toml.push_str(
            r#"

[creative_opportunities]
gam_network_id = "99999"

[[creative_opportunities.slot]]
id = "example-slot"
page_patterns = ["/*"]
formats = [{ width = 300, height = 250 }]
"#,
        );
        if let Some(gam_unit_path) = gam_unit_path {
            toml.push_str(&format!("gam_unit_path = {gam_unit_path:?}\n"));
        }

        let mut app_config: TrustedServerAppConfig =
            toml::from_str(&toml).expect("should deserialize app config wrapper");
        app_config.settings.proxy.allowed_domains =
            vec!["*.example".to_owned(), "*.example.com".to_owned()];
        app_config
    }

    fn serialized_creative_opportunities(gam_unit_path: Option<&str>) -> serde_json::Value {
        serde_json::to_value(app_config_with_creative_opportunities(gam_unit_path))
            .expect("should serialize app config wrapper")
            .get("creative_opportunities")
            .cloned()
            .expect("should contain creative opportunities")
    }

    fn valid_settings() -> Settings {
        let mut settings =
            Settings::from_toml(&crate_test_settings_str()).expect("should parse test settings");
        settings.proxy.allowed_domains = vec!["*.example".to_string(), "*.example.com".to_string()];
        settings
    }

    #[test]
    fn public_origin_diagnostics_use_ec_domain_and_dns_boundaries() {
        let mut publisher = valid_settings().publisher;
        publisher.domain = "PuBlIsHeR.ExAmPlE".to_owned();
        publisher.cookie_domain = ".foreign.example".to_owned();
        for (origin, outside_scope) in [
            ("https://publisher.example", false),
            ("https://ADS.PUBLISHER.EXAMPLE:8443", false),
            ("https://nested.ads.publisher.example", false),
            ("https://publisher.example.", true),
            ("https://ads.publisher.example.", true),
            ("https://notpublisher.example", true),
            ("https://publisher.example.foreign.example", true),
            ("https://foreign.example", true),
        ] {
            publisher.public_origin = Some(origin.to_owned());
            let diagnostics = publisher_origin_diagnostics(&publisher);
            assert_eq!(
                diagnostics.len(),
                usize::from(outside_scope),
                "should classify {origin} against publisher.domain, not cookie_domain"
            );
            assert!(
                diagnostics
                    .iter()
                    .all(|message| message.contains("outside the EC cookie scope"))
            );
        }
    }

    #[test]
    fn public_origin_transport_diagnostics_distinguish_loopback_hosts() {
        let mut publisher = valid_settings().publisher;
        publisher.domain = "localhost".to_owned();
        for (scheme, host, transport_warning, scope_warning) in [
            ("http", "localhost", false, false),
            ("http", "LOCALHOST", false, false),
            ("http", "localhost.", false, true),
            ("http", "app.localhost", false, false),
            ("http", "127.0.0.1", false, true),
            ("http", "127.2.3.4", false, true),
            ("http", "127.1", false, true),
            ("http", "[::1]", false, true),
            ("http", "[0:0:0:0:0:0:0:1]", false, true),
            ("http", "[::ffff:127.0.0.1]", false, true),
            ("http", "0.0.0.0", true, true),
            ("http", "192.0.2.1", true, true),
            ("http", "[::ffff:192.0.2.1]", true, true),
            ("http", "[2001:db8::1]", true, true),
            ("http", "notlocalhost", true, true),
            ("http", "localhost.foreign.example", true, true),
            ("https", "foreign.example", false, true),
        ] {
            let origin = format!("{scheme}://{host}:7676");
            publisher.public_origin = Some(origin.clone());
            let diagnostics = publisher_origin_diagnostics(&publisher);
            assert_eq!(
                diagnostics
                    .iter()
                    .any(|message| message.contains("HTTP on a non-loopback host")),
                transport_warning,
                "should classify transport for {origin}"
            );
            assert_eq!(
                diagnostics
                    .iter()
                    .any(|message| message.contains("outside the EC cookie scope")),
                scope_warning,
                "should retain the localhost/IP scope mismatch for {origin}"
            );
        }
    }

    #[test]
    fn public_origin_diagnostics_emit_once_per_boundary_and_validation_is_silent() {
        let capture = crate::test_support::logging::LogCapture::start();
        for (origin, expected_warnings) in [
            (None, 1),
            (Some("HTTP://FOREIGN.EXAMPLE:8080"), 2),
            (Some("HTTPS://ADS.PUBLISHER.EXAMPLE:443"), 0),
            (Some("HTTPS://PUBLISHER.EXAMPLE.:443"), 1),
        ] {
            let mut settings = valid_settings();
            settings.publisher.domain = "publisher.example".to_owned();
            settings.publisher.public_origin = origin.map(str::to_owned);
            let constructed = TrustedServerAppConfig::new(settings)
                .expect("should construct config with advisory-only origin diagnostics");
            let warnings = capture.take_all();
            assert_eq!(warnings.len(), expected_warnings);
            assert!(
                warnings.iter().all(|warning| {
                    warning.level == log::Level::Warn
                        && warning.target == module_path!().trim_end_matches("::tests")
                        && !warning.message.contains("FOREIGN")
                        && !warning.message.contains("foreign.example")
                }),
                "should log only static diagnostic messages"
            );
            let data = serde_json::to_value(&constructed).expect("should serialize config");
            let expected_hash =
                BlobEnvelope::new(data.clone(), "2026-01-01T00:00:00Z".to_owned()).sha256;
            let deserialized: TrustedServerAppConfig = serde_json::from_value(data.clone())
                .expect("should deserialize config with advisory-only origin diagnostics");
            assert_eq!(
                capture.take_warnings().len(),
                warnings.len(),
                "should emit once on deserialization too"
            );
            for config in [&constructed, &deserialized] {
                for _ in 0..3 {
                    edgezero_core::app_config::validate_excluding_secrets(config)
                        .expect("should retain successful push-safe validation");
                    let _ = config.validate();
                }
                let serialized = serde_json::to_value(config).expect("should serialize config");
                assert_eq!(serialized, data, "should not serialize diagnostic state");
                assert_eq!(
                    BlobEnvelope::new(serialized, "2026-01-01T00:00:00Z".to_owned()).sha256,
                    expected_hash,
                    "should preserve envelope hashes across validation"
                );
            }
            assert!(
                capture.take_all().is_empty(),
                "should not log during repeated validation"
            );
        }
    }

    #[test]
    fn app_config_normalizes_public_origin_before_serializing() {
        for origin in [
            "https:creative.example.com",
            "HTTPS://CREATIVE.EXAMPLE.COM:443",
        ] {
            let mut settings = valid_settings();
            settings.publisher.public_origin = Some(origin.to_owned());
            let constructed = TrustedServerAppConfig::new(settings)
                .expect("should normalize the public origin in constructed config");
            let mut data =
                serde_json::to_value(&constructed).expect("should serialize constructed config");
            assert_eq!(
                data["publisher"]["public_origin"], "https://creative.example.com",
                "should serialize a normalized origin from the constructor"
            );

            data["publisher"]["public_origin"] = serde_json::json!(origin);
            let deserialized: TrustedServerAppConfig = serde_json::from_value(data)
                .expect("should normalize the public origin in deserialized config");
            assert_eq!(
                deserialized.settings().publisher.effective_public_origin(),
                "https://creative.example.com",
                "should normalize the public origin on both config boundaries"
            );
        }
    }

    #[test]
    fn settings_collections_produce_stable_envelope_hashes_across_parses() {
        let mut source = serde_json::to_value(valid_settings()).expect("should serialize settings");
        source["response_headers"] = serde_json::json!({"x-example-b": "b", "x-example-a": "a"});
        source["image_optimizer"] = serde_json::json!({"profile_sets": {
            "secondary": {"profiles": {"default": "width=200", "small": "width=100"}},
            "primary": {"profiles": {"default": "width=400", "small": "width=200"}}
        }});
        source["auction"]["allowed_context_keys"] = serde_json::json!([
            "zeta", "alpha", "gamma", "beta", "epsilon", "delta", "alpha"
        ]);
        source["auction"]["providers"] = serde_json::json!({
            "secondary": {
                "protocol": "openrtb-2.6", "endpoint": "https://secondary.example.com/auction",
                "notifications": {"suppress_seats": ["seat-b", "seat-a"]},
                "profile_config": {"second": 2, "first": 1}
            },
            "primary": {
                "protocol": "openrtb-2.6", "endpoint": "https://primary.example.com/auction",
                "notifications": {"suppress_seats": ["seat-b", "seat-a"]},
                "profile_config": {"second": 2, "first": 1}
            }
        });
        source["auction"]["bidders"] = serde_json::json!({
            "bidder-b": {"provider": "secondary"}, "bidder-a": {"provider": "primary"}
        });
        source["creative_opportunities"] = serde_json::json!({
            "gam_network_id": "99999",
            "slot": [{
                "id": "example-slot", "page_patterns": ["/*"],
                "formats": [{"width": 300, "height": 250}],
                "targeting": {"section": "example", "category": "news"},
                "providers": {"prebid": {"bidders": {
                    "bidder-b": {"placement": "b", "account": "example"},
                    "bidder-a": {"placement": "a", "account": "example"}
                }}}
            }]
        });
        // The base fixture also has two integrations with multiple config entries.
        // Exercise fresh hash seeds on every parse, including nested maps.
        let parse = || {
            serde_json::from_value::<TrustedServerAppConfig>(source.clone())
                .expect("should parse collection-rich settings")
        };
        let serialize = |config: &TrustedServerAppConfig| {
            serde_json::to_value(config).expect("should serialize typed config")
        };
        let first = serialize(&parse());
        let expected_sha = BlobEnvelope::new(first, "2026-01-01T00:00:00Z".to_owned()).sha256;
        for _ in 0..32 {
            let value = serialize(&parse());
            assert_eq!(
                value["auction"]["allowed_context_keys"],
                serde_json::json!(["alpha", "beta", "delta", "epsilon", "gamma", "zeta"]),
                "should sort and deduplicate allowlist keys"
            );
            assert_eq!(
                BlobEnvelope::new(value, "2026-01-01T00:00:00Z".to_owned()).sha256,
                expected_sha,
                "should produce one envelope hash for equal settings"
            );
        }
    }

    fn insert_aps_provider(settings: &mut Settings, account_id: &str) {
        settings.auction.providers.insert(
            "aps-main".parse().expect("should parse APS provider ID"),
            ProviderConfig {
                allow_insecure_http: false,
                mtls: false,
                protocol: "openrtb-2.6".to_string(),
                profile: "aps".to_string(),
                endpoint: "https://aps.example.com/e/pb/bid".to_string(),
                timeout_ms: None,
                routing: RoutingMode::AllEligible,
                notifications: NotificationConfig::default(),
                profile_config: serde_json::json!({ "account_id": account_id }),
            },
        );
    }

    /// Source-controlled operator-facing config template.
    const EXAMPLE_TEMPLATE: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../trusted-server.example.toml"
    ));

    /// Returns the template with required secret-store key references replaced
    /// by resolved test values, so direct [`Settings`] parsing can exercise the
    /// optional blocks this module uncomments.
    fn template_with_resolved_required_secrets() -> String {
        EXAMPLE_TEMPLATE
            .replace(
                "password = \"handler_password\"",
                "password = \"unit-test-resolved-handler-password-0001\"",
            )
            .replace(
                "proxy_secret = \"publisher_proxy_secret\"",
                "proxy_secret = \"unit-test-resolved-publisher-proxy-secret-0001\"",
            )
            .replace(
                "passphrase = \"ec_passphrase\"",
                "passphrase = \"unit-test-resolved-ec-passphrase-secret-0001\"",
            )
    }

    /// Uncomments the contiguous `#`-prefixed block that begins at the line
    /// `# {header}`, leaving the rest of the template untouched. Stops at the
    /// first line that is not a comment (a blank line ends the block).
    fn uncomment_block(template: &str, header: &str) -> String {
        let header_line = format!("# {header}");
        let mut out = Vec::new();
        let mut uncommenting = false;

        for line in template.lines() {
            if line == header_line {
                uncommenting = true;
            } else if uncommenting && !line.trim_start().starts_with('#') {
                uncommenting = false;
            }

            if uncommenting {
                let bare = line
                    .strip_prefix("# ")
                    .or_else(|| line.strip_prefix('#'))
                    .unwrap_or(line);
                out.push(bare.to_owned());
            } else {
                out.push(line.to_owned());
            }
        }

        out.join("\n")
    }

    /// Every documented block should be push-ready: uncommenting it and setting
    /// the shown values must parse and pass field validation. Blocks that ship
    /// a deliberately-invalid non-secret placeholder (GTM `container_id` and
    /// `request_signing` store ids) are excluded.
    #[test]
    fn documented_integration_blocks_validate_when_uncommented() {
        let base = template_with_resolved_required_secrets();

        for (header, id) in [
            ("[integrations.permutive]", "permutive"),
            ("[integrations.lockr]", "lockr"),
            ("[integrations.sourcepoint]", "sourcepoint"),
        ] {
            let toml = uncomment_block(&base, header);
            let settings = Settings::from_toml(&toml)
                .unwrap_or_else(|err| panic!("uncommented {header} should parse: {err:?}"));

            match id {
                "permutive" => assert!(
                    settings
                        .integration_config::<PermutiveConfig>(id)
                        .unwrap_or_else(|err| panic!("{header} should validate: {err:?}"))
                        .is_some(),
                    "{header} should resolve to an enabled, valid config"
                ),
                "lockr" => assert!(
                    settings
                        .integration_config::<LockrConfig>(id)
                        .unwrap_or_else(|err| panic!("{header} should validate: {err:?}"))
                        .is_some(),
                    "{header} should resolve to an enabled, valid config"
                ),
                "sourcepoint" => assert!(
                    settings
                        .integration_config::<SourcepointConfig>(id)
                        .unwrap_or_else(|err| panic!("{header} should validate: {err:?}"))
                        .is_some(),
                    "{header} should resolve to an enabled, valid config"
                ),
                other => panic!("unhandled integration id {other}"),
            }
        }
    }

    /// The `[tinybird]` block is top-level and validated at parse time, so
    /// uncommenting it with the documented `api_host` must parse cleanly.
    #[test]
    fn documented_tinybird_block_validates_when_uncommented() {
        let toml = uncomment_block(&template_with_resolved_required_secrets(), "[tinybird]");
        let settings = Settings::from_toml(&toml)
            .expect("uncommented [tinybird] with documented api_host should parse and validate");
        assert!(
            settings.tinybird.enabled && !settings.tinybird.api_host.is_empty(),
            "tinybird should be enabled with a non-empty api_host"
        );
    }

    #[test]
    fn wrapper_serializes_as_settings_shape() {
        let settings = valid_settings();
        let app_config =
            TrustedServerAppConfig::new(settings.clone()).expect("should build app config wrapper");

        let settings_value = serde_json::to_value(&settings).expect("should serialize settings");
        let wrapper_value =
            serde_json::to_value(&app_config).expect("should serialize app config wrapper");

        assert_eq!(
            wrapper_value, settings_value,
            "should preserve settings JSON shape"
        );

        let toml = crate_test_settings_str();
        let app_config: TrustedServerAppConfig =
            toml::from_str(&toml).expect("should deserialize app config wrapper");

        assert_eq!(
            app_config.settings().publisher.domain,
            "test-publisher.com",
            "should load publisher settings"
        );
    }

    #[test]
    fn app_config_image_optimizer_rejects_trimmed_key_collisions() {
        for (section, first, second) in [
            (
                r#"
                [image_optimizer.profile_sets.default_images]
                default_profile = "medium"
                [image_optimizer.profile_sets.default_images.profiles]
                medium = "width=100"
                " medium" = "width=200"
                "#,
                "medium",
                " medium",
            ),
            (
                r#"
                [image_optimizer.profile_sets.default_images.profiles]
                default = "width=100"
                [image_optimizer.profile_sets." default_images".profiles]
                default = "width=200"
                "#,
                "default_images",
                " default_images",
            ),
        ] {
            let toml = crate_test_settings_str() + section;
            let raw: Settings =
                toml::from_str(&toml).expect("should deserialize unnormalized settings");
            let value = serde_json::to_value(raw).expect("should serialize unnormalized settings");
            let toml_error = toml::from_str::<TrustedServerAppConfig>(&toml)
                .expect_err("should reject colliding app-config keys");
            let json_error = serde_json::from_value::<TrustedServerAppConfig>(value)
                .expect_err("should reject colliding app-config keys");

            for message in [toml_error.to_string(), json_error.to_string()] {
                for expected in [
                    "image_optimizer.profile_sets",
                    "default_images",
                    "collide after trimming",
                    &format!("{first:?}"),
                    &format!("{second:?}"),
                ] {
                    assert!(
                        message.contains(expected),
                        "should preserve collision context with {expected:?}: {message}"
                    );
                }
            }
        }
    }

    #[test]
    fn app_config_image_optimizer_normalizes_non_colliding_keys() {
        let toml = crate_test_settings_str()
            + r#"
            [image_optimizer.profile_sets." default_images "]
            default_profile = " medium "
            [image_optimizer.profile_sets." default_images ".profiles]
            " medium " = " width=100 "
            "#;
        let app_config: TrustedServerAppConfig =
            toml::from_str(&toml).expect("should deserialize non-colliding app config");
        let profile_set = &app_config.settings().image_optimizer.profile_sets["default_images"];
        assert_eq!(
            profile_set.default_profile, "medium",
            "should trim the default profile reference"
        );
        assert_eq!(
            profile_set.profiles["medium"], "width=100",
            "should trim profile keys and values"
        );
    }

    #[test]
    fn push_validation_accepts_secret_key_names() {
        let mut settings = valid_settings();
        settings.publisher.proxy_secret = Redacted::new("publisher_proxy".to_owned());
        settings.ec.passphrase = Redacted::new("ec_key".to_owned());
        settings.handlers[0].password = Redacted::new("handler_password".to_owned());
        settings.handlers[1].password = Redacted::new("admin_password".to_owned());
        let app_config = TrustedServerAppConfig::new(settings)
            .expect("should validate key names without values");

        let serialized =
            serde_json::to_string(&app_config).expect("should serialize key-name-only app config");
        assert!(serialized.contains("publisher_proxy"));
        assert!(!serialized.contains("unit-test-proxy-secret"));
    }

    #[test]
    fn secret_metadata_lists_all_secret_paths_and_optionality() {
        let fields = TrustedServerAppConfig::secret_fields();
        let paths = fields
            .iter()
            .map(|field| (field.dotted_path(), field.optional))
            .collect::<Vec<_>>();

        assert_eq!(
            paths,
            vec![
                ("publisher.proxy_secret".to_owned(), false),
                ("ec.passphrase".to_owned(), false),
                ("ec.partners[*].api_token".to_owned(), true),
                ("ec.partners[*].ts_pull_token".to_owned(), true),
                ("ec.identity_providers[*].secrets.token".to_owned(), true,),
                ("handlers[*].password".to_owned(), false),
                ("trusted_client_ip.shared_secret".to_owned(), false),
                ("trusted_forwarder.shared_secret".to_owned(), false),
                ("tinybird.auction_token_secret".to_owned(), true),
                (
                    "integrations.datadome.server_side_key_secret_name".to_owned(),
                    true,
                ),
                (
                    "integrations.datadome.protection_test_bypass.credential_secret_name"
                        .to_owned(),
                    true,
                ),
                ("proxy.asset_routes[*].auth.access_key_id".to_owned(), true),
                (
                    "proxy.asset_routes[*].auth.secret_access_key".to_owned(),
                    true,
                ),
                ("proxy.asset_routes[*].auth.session_token".to_owned(), true),
            ],
            "should expose the native EdgeZero secret metadata contract"
        );
        assert!(
            fields.iter().all(|field| matches!(
                field.kind,
                edgezero_core::app_config::SecretKind::KeyInDefault
            )),
            "all Trusted Server app secrets should use the default secret store"
        );
    }

    #[test]
    fn partner_secret_metadata_makes_the_defaulted_array_optional() {
        let fields = TrustedServerAppConfig::secret_fields();

        for field in fields.iter().filter(|field| {
            matches!(
                field.dotted_path().as_str(),
                "ec.partners[*].api_token" | "ec.partners[*].ts_pull_token"
            )
        }) {
            assert!(matches!(
                &field.path[1],
                SecretPathSegment::OptionalField(name) if name == "partners"
            ));
        }
    }

    #[test]
    fn omitted_s3_secret_references_materialize_as_defaults() {
        let auth: S3SigV4AuthConfig =
            toml::from_str("region = \"us-east-1\"").expect("should apply S3 secret defaults");

        assert_eq!(auth.access_key_id.expose(), "access_key_id");
        assert_eq!(auth.secret_access_key.expose(), "secret_access_key");

        let serialized = serde_json::to_value(auth).expect("should serialize S3 auth");
        assert_eq!(serialized["access_key_id"], "access_key_id");
        assert_eq!(serialized["secret_access_key"], "secret_access_key");
    }

    #[test]
    fn legacy_static_secret_store_selectors_are_accepted_but_not_serialized() {
        let mut settings = valid_settings();
        settings.tinybird.secret_store = Some("legacy-tinybird-store".to_string());
        settings
            .integrations
            .insert_config(
                "datadome",
                &serde_json::json!({
                    "enabled": true,
                    "server_side_key_secret_store": "legacy-datadome-store",
                    "protection_test_bypass": {
                        "enabled": false,
                        "credential_secret_store": "legacy-bypass-store",
                    },
                }),
            )
            .expect("should insert legacy DataDome selectors");
        let mut route = ProxyAssetRoute::new(
            "/assets/",
            "https://examplebucket.s3.us-east-1.amazonaws.com",
        );
        route.auth = Some(AssetOriginAuth::S3SigV4(S3SigV4AuthConfig {
            region: "us-east-1".to_string(),
            secret_store: Some("legacy-s3-store".to_string()),
            access_key_id: Redacted::new("s3-access-key".to_string()),
            secret_access_key: Redacted::new("s3-secret-key".to_string()),
            session_token: None,
            origin_query: None,
        }));
        settings.proxy.asset_routes.push(route);

        settings
            .normalize_deserialized()
            .expect("should normalize settings without key collisions");
        let serialized = serde_json::to_string(&settings).expect("should serialize settings");

        for legacy_store in [
            "legacy-tinybird-store",
            "legacy-datadome-store",
            "legacy-bypass-store",
            "legacy-s3-store",
        ] {
            assert!(
                !serialized.contains(legacy_store),
                "serialized config should omit deprecated selector {legacy_store}"
            );
        }
    }

    #[test]
    fn settings_debug_redacts_resolved_static_credentials() {
        let mut settings = valid_settings();
        settings.tinybird.auction_token_secret =
            Some(Redacted::new("resolved-tinybird-secret".to_string()));
        settings
            .integrations
            .insert_config(
                "datadome",
                &serde_json::json!({
                    "enabled": true,
                    "server_side_key_secret_name": "resolved-datadome-secret",
                }),
            )
            .expect("should insert resolved DataDome config");

        let debug = format!("{settings:?}");

        assert!(!debug.contains("resolved-tinybird-secret"));
        assert!(!debug.contains("resolved-datadome-secret"));
        assert!(debug.contains("datadome"));
    }

    #[test]
    fn app_config_deserialization_does_not_finalize_runtime_templates() {
        let creative_opportunities =
            serialized_creative_opportunities(Some("/{network_id}/example"));
        let slot = creative_opportunities["slot"][0]
            .as_object()
            .expect("should serialize creative opportunity slot");

        assert!(
            slot.contains_key("gam_unit_path"),
            "push deserialization should preserve the operator config field"
        );
        assert!(
            !slot.contains_key("section_segment"),
            "push deserialization should not add runtime-only compiled fields"
        );
    }

    #[test]
    fn wrapper_rejects_legacy_auction_provider_list_with_migration_guidance() {
        let toml = format!(
            "{}\n[auction]\nproviders = [\"prebid\"]\n",
            crate_test_settings_str()
        );

        let error = toml::from_str::<TrustedServerAppConfig>(&toml)
            .expect_err("should reject the removed auction provider list schema");
        let rendered = error.to_string();
        assert!(
            rendered.contains("auction.providers"),
            "should identify the removed field: {rendered}"
        );
        assert!(
            rendered.contains("CHANGELOG.md"),
            "should direct operators to migration guidance: {rendered}"
        );
    }

    #[test]
    fn static_gam_unit_template_is_accepted_by_legacy_schema() {
        let creative_opportunities = serialized_creative_opportunities(Some("/99999/example/home"));

        serde_json::from_value::<LegacyCreativeOpportunitiesConfig>(creative_opportunities)
            .expect("should accept static GAM unit template");
    }

    #[test]
    fn absent_gam_unit_template_is_accepted_by_legacy_schema() {
        let creative_opportunities = serialized_creative_opportunities(None);

        assert!(
            creative_opportunities.get("enabled").is_none(),
            "default template switch should be omitted for legacy binaries"
        );
        serde_json::from_value::<LegacyCreativeOpportunitiesConfig>(creative_opportunities)
            .expect("should accept absent GAM unit template");
    }

    #[test]
    fn disabled_creative_opportunities_flag_is_rejected_by_legacy_schema() {
        let mut toml = crate_test_settings_str();
        toml.push_str(
            r#"

[creative_opportunities]
enabled = false
gam_network_id = "99999"
"#,
        );
        let app_config: TrustedServerAppConfig =
            toml::from_str(&toml).expect("should deserialize app config wrapper");
        let creative_opportunities = serde_json::to_value(app_config)
            .expect("should serialize app config wrapper")
            .get("creative_opportunities")
            .cloned()
            .expect("should contain creative opportunities");

        serde_json::from_value::<LegacyCreativeOpportunitiesConfig>(creative_opportunities)
            .expect_err("legacy binaries should reject an explicit disabled switch");
    }

    #[test]
    fn app_config_new_rejects_empty_secret_key_reference() {
        let mut settings = valid_settings();
        settings.publisher.proxy_secret = Redacted::new(String::new());

        let err = TrustedServerAppConfig::new(settings)
            .expect_err("should reject an empty secret key reference");

        assert!(
            err.to_string().contains("publisher.proxy_secret"),
            "error should identify the empty secret reference: {err:?}"
        );
    }

    #[test]
    fn trusted_forwarder_deploy_accepts_short_secret_key_reference() {
        let mut value =
            serde_json::to_value(valid_settings()).expect("should serialize test settings");
        value["trusted_forwarder"] = serde_json::json!({"auth_header": "x-ts-forwarder-auth", "shared_secret": "forwarder_key"});
        let settings =
            serde_json::from_value(value).expect("should deserialize secret key references");
        TrustedServerAppConfig::new(settings)
            .expect("should validate the key name rather than a resolved value");
    }

    #[test]
    fn trusted_forwarder_deploy_rejects_header_conflicts_with_short_secret_references() {
        for (auth_header, client_ip_is_configured, expected) in [
            (
                "X-Forwarded-Host",
                false,
                "reserved_trusted_forwarder_auth_header",
            ),
            (
                "X-TS-DataDome-Bypass",
                false,
                "reserved_trusted_forwarder_auth_header",
            ),
            (
                "X-TS-Client-IP-Auth",
                true,
                "colliding_trusted_forwarder_client_ip_header",
            ),
        ] {
            let mut value =
                serde_json::to_value(valid_settings()).expect("should serialize test settings");
            value["trusted_forwarder"] =
                serde_json::json!({"auth_header": auth_header, "shared_secret": "forwarder_key"});
            if client_ip_is_configured {
                value["trusted_client_ip"] = serde_json::json!({"ip_header": "x-ts-client-ip", "auth_header": "x-ts-client-ip-auth", "shared_secret": "client_ip_key"});
            }
            let settings =
                serde_json::from_value(value).expect("should deserialize secret key references");
            let error = TrustedServerAppConfig::new(settings)
                .expect_err("should validate headers even with unresolved references");
            assert!(
                format!("{error:?}").contains(expected),
                "{auth_header}: should identify the header conflict as {expected}"
            );
        }
    }

    #[test]
    fn trusted_forwarder_deploy_rejects_empty_secret_key_reference() {
        let mut value =
            serde_json::to_value(valid_settings()).expect("should serialize test settings");
        value["trusted_forwarder"] =
            serde_json::json!({"auth_header": "x-ts-forwarder-auth", "shared_secret": " "});
        let settings =
            serde_json::from_value(value).expect("should deserialize secret key references");
        let error = TrustedServerAppConfig::new(settings)
            .expect_err("should reject an empty forwarder key reference");
        assert!(
            format!("{error:?}").contains("trusted_forwarder.shared_secret"),
            "should name the invalid key reference field"
        );
    }

    #[test]
    fn app_config_new_accepts_trusted_client_ip_secret_key_reference() {
        let mut settings = valid_settings();
        settings.trusted_client_ip = Some(TrustedClientIpConfig {
            ip_header: "x-ts-client-ip".to_owned(),
            auth_header: "x-ts-client-ip-auth".to_owned(),
            shared_secret: Redacted::new("trusted_client_ip_shared_secret".to_owned()),
        });

        TrustedServerAppConfig::new(settings)
            .expect("should validate the shared-secret key name without treating it as the value");
    }

    #[test]
    fn app_config_new_rejects_whitespace_secret_key_reference() {
        let mut settings = valid_settings();
        settings.publisher.proxy_secret = Redacted::new(" \t ".to_owned());

        let err = TrustedServerAppConfig::new(settings)
            .expect_err("should reject a whitespace-only secret key reference");

        assert!(
            err.to_string().contains("publisher.proxy_secret"),
            "error should identify the whitespace-only secret reference: {err:?}"
        );
    }

    #[test]
    fn app_config_new_rejects_invalid_non_secret_settings() {
        let mut settings = valid_settings();
        settings.publisher.domain = "invalid/domain".to_owned();

        let err = TrustedServerAppConfig::new(settings)
            .expect_err("should reject invalid publisher domain before creating an app config");

        assert!(
            err.to_string().contains("invalid_publisher_domain"),
            "error should identify the structural validation failure: {err:?}"
        );
    }

    fn settings_with_identity_provider(provider: serde_json::Value) -> Settings {
        let mut settings = valid_settings();
        settings.ec.partners = vec![
            serde_json::from_value(serde_json::json!({
                "name": "ids", "source_domain": "ids.example.com"
            }))
            .expect("should build partner"),
        ];
        let mut config = serde_json::json!({
            "id": "example-provider",
            "kind": "example-kind",
            "endpoint": "https://ids.example.com/v1/lookup",
            "allowed_domains": ["ids.example.com"],
            "sources": ["ids.example.com"],
        });
        if let (Some(base), serde_json::Value::Object(overrides)) =
            (config.as_object_mut(), provider)
        {
            base.extend(overrides);
        }
        settings.ec.identity_providers =
            vec![serde_json::from_value(config).expect("should build provider config")];
        settings
    }

    #[test]
    fn runtime_validation_accepts_valid_identity_provider() {
        let settings = settings_with_identity_provider(serde_json::json!({}));

        validate_settings_for_runtime(&settings).expect("should accept valid identity provider");
    }

    #[test]
    fn deploy_validates_provider_settings_without_resolving_the_partner_token() {
        for (label, config, token) in [
            ("enabled provider", serde_json::json!({}), None),
            (
                "disabled provider with unresolved token",
                serde_json::json!({"enabled": false}),
                Some("example_partner_api_token"),
            ),
        ] {
            let mut settings = settings_with_identity_provider(config);
            settings.ec.partners[0].api_token = token.map(|token| Redacted::new(token.to_owned()));
            validate_settings_for_deploy(&settings).unwrap_or_else(|error| {
                panic!(
                    "{label}: should validate without consulting the provider crate or resolving the partner token: {error:?}"
                )
            });
        }
    }

    #[test]
    fn runtime_validation_rejects_provider_endpoint_outside_allowlist() {
        let settings = settings_with_identity_provider(serde_json::json!({
            "endpoint": "https://other.example.com/v1/lookup"
        }));

        let err = validate_settings_for_runtime(&settings)
            .expect_err("should reject endpoint outside allowlist");

        assert!(
            err.to_string().contains("allowed_domains"),
            "should explain the allowlist rule: {err:?}"
        );
    }

    #[test]
    fn runtime_validation_rejects_source_claimed_by_provider_and_pull_sync() {
        let mut settings = settings_with_identity_provider(serde_json::json!({}));
        settings.ec.partners = vec![
            serde_json::from_value(serde_json::json!({
                "name": "ids",
                "source_domain": "ids.example.com",
                "pull_sync_enabled": true,
                "pull_sync_url": "https://sync.example.com/pull",
                "pull_sync_allowed_domains": ["sync.example.com"],
                "ts_pull_token": "example-pull-token-32-bytes-minimum",
            }))
            .expect("should build partner"),
        ];

        let err = validate_settings_for_runtime(&settings)
            .expect_err("should reject a source claimed twice");

        assert!(
            err.to_string().contains("pull-sync partner"),
            "should explain the double claim: {err:?}"
        );
    }

    #[test]
    fn runtime_validation_accepts_disabled_provider_sharing_a_pull_sync_source() {
        let mut settings = settings_with_identity_provider(serde_json::json!({ "enabled": false }));
        settings.ec.partners = vec![
            serde_json::from_value(serde_json::json!({
                "name": "ids",
                "source_domain": "ids.example.com",
                "pull_sync_enabled": true,
                "pull_sync_url": "https://sync.example.com/pull",
                "pull_sync_allowed_domains": ["sync.example.com"],
                "ts_pull_token": "example-pull-token-32-bytes-minimum",
            }))
            .expect("should build partner"),
        ];

        validate_settings_for_runtime(&settings)
            .expect("should accept a disabled provider sharing a pull-sync source");
    }

    #[test]
    fn runtime_validation_rejects_a_pull_token_invalid_in_a_header() {
        let mut settings = settings_with_identity_provider(serde_json::json!({ "enabled": false }));
        settings.ec.partners = vec![
            serde_json::from_value(serde_json::json!({
                "name": "ids",
                "source_domain": "ids.example.com",
                "pull_sync_enabled": true,
                "pull_sync_url": "https://sync.example.com/pull",
                "pull_sync_allowed_domains": ["sync.example.com"],
                "ts_pull_token": "example-pull-token\n32-bytes-minimum",
            }))
            .expect("should build partner"),
        ];

        let err = validate_settings_for_runtime(&settings)
            .expect_err("should reject a pull token that cannot form a header");

        assert!(
            format!("{err:?}").contains("Authorization header"),
            "should name the Authorization header problem: {err:?}"
        );
    }

    #[test]
    fn runtime_validation_rejects_a_directly_configured_pull_sync_provider() {
        let settings = settings_with_identity_provider(serde_json::json!({
            "kind": PULL_SYNC_KIND,
        }));

        let err = validate_settings_for_runtime(&settings)
            .expect_err("should reject the pull-sync kind in identity providers");

        assert!(
            err.to_string().contains("[[ec.partners]]"),
            "should point to partner config: {err:?}"
        );
    }

    #[test]
    fn pull_sync_namespace_is_reserved_for_active_provider_ids() {
        let active = settings_with_identity_provider(
            serde_json::json!({"id": "pull-sync:partner.example.com"}),
        );
        for (label, result) in [
            ("runtime", validate_settings_for_runtime(&active)),
            ("deploy", validate_settings_for_deploy(&active)),
        ] {
            let error = result.expect_err("should reject a provider ID in the generated namespace");
            assert!(
                error.to_string().contains("reserved prefix"),
                "{label}: should identify the reserved prefix: {error:?}"
            );
        }
        let disabled = settings_with_identity_provider(
            serde_json::json!({"id": "pull-sync:partner.example.com", "enabled": false}),
        );
        validate_settings_for_runtime(&disabled)
            .expect("should accept a disabled provider that never runs");
    }

    #[test]
    fn runtime_validation_accepts_a_distinct_provider_id_beside_pull_sync() {
        let mut settings = settings_with_identity_provider(serde_json::json!({
            "id": "pull-sync-lookup",
        }));
        settings.ec.partners.push(
            serde_json::from_value(serde_json::json!({
                "name": "partner",
                "source_domain": "partner.example.com",
                "pull_sync_enabled": true,
                "pull_sync_url": "https://sync.example.com/pull",
                "pull_sync_allowed_domains": ["sync.example.com"],
                "ts_pull_token": "example-pull-token-32-bytes-minimum",
            }))
            .expect("should build partner"),
        );

        validate_settings_for_runtime(&settings)
            .expect("should accept a provider ID outside the pull-sync namespace");
    }

    #[test]
    fn runtime_validation_rejects_provider_source_without_partner() {
        let settings = settings_with_identity_provider(serde_json::json!({
            "sources": ["unknown.example.com"]
        }));

        let err = validate_settings_for_runtime(&settings)
            .expect_err("should reject source without partner");

        assert!(
            err.to_string().contains("[[ec.partners]]"),
            "should explain the partner rule: {err:?}"
        );
    }

    #[test]
    fn runtime_validation_rejects_source_claimed_by_two_providers() {
        let mut settings = settings_with_identity_provider(serde_json::json!({}));
        let mut second = settings.ec.identity_providers[0].clone();
        second.id = "second-provider".to_owned();
        settings.ec.identity_providers.push(second);

        let err = validate_settings_for_runtime(&settings)
            .expect_err("should reject double-claimed source");

        assert!(
            err.to_string()
                .contains("claimed by another enabled provider"),
            "should explain the claim rule: {err:?}"
        );
    }

    #[test]
    fn deploy_validation_rejects_empty_provider_token_reference() {
        let settings = settings_with_identity_provider(serde_json::json!({
            "secrets": { "token": " " }
        }));

        let err = validate_settings_for_deploy(&settings)
            .expect_err("should reject empty provider token reference");

        assert!(
            err.to_string()
                .contains("ec.identity_providers[0].secrets.token"),
            "should identify the provider token reference: {err:?}"
        );
    }

    #[test]
    fn app_config_keeps_provider_token_key_reference() {
        let settings = settings_with_identity_provider(serde_json::json!({
            "enabled": false,
            "secrets": { "token": "example_provider_token" }
        }));

        let app_config =
            TrustedServerAppConfig::new(settings).expect("should validate provider token key name");

        let serialized = serde_json::to_string(&app_config).expect("should serialize app config");
        assert!(
            serialized.contains("example_provider_token"),
            "should keep the provider token key reference"
        );
    }

    #[test]
    fn trace_config_requires_enabled_on_both_validation_paths() {
        for raw in [
            serde_json::json!({"enabled": false, "trace_page_enabled": true}),
            serde_json::json!({"trace_page_enabled": true}),
        ] {
            let mut settings = valid_settings();
            settings
                .integrations
                .insert_config("gpt_diagnostics", &raw)
                .expect("should insert trace configuration");

            for validation in [validate_settings_for_deploy, validate_settings_for_runtime] {
                let error = validation(&settings)
                    .expect_err("should reject trace without enabled diagnostics");
                assert!(
                    format!("{error:?}").contains("trace_page_enabled requires enabled = true"),
                    "should identify the trace configuration dependency: {error:?}"
                );
            }
        }
    }

    #[test]
    fn trace_config_accepts_valid_flags_and_rejects_disabled_unknown_fields() {
        for raw in [
            serde_json::json!({}),
            serde_json::json!({"enabled": true, "trace_page_enabled": true}),
            serde_json::json!({"enabled": true, "trace_page_enabled": false}),
            serde_json::json!({"enabled": false, "trace_page_enabled": false}),
            serde_json::json!({"trace_page_enabled": false}),
            serde_json::json!({"enabled": true}),
        ] {
            let mut settings = valid_settings();
            settings
                .integrations
                .insert_config("gpt_diagnostics", &raw)
                .expect("should insert valid trace configuration");
            validate_settings_for_deploy(&settings)
                .expect("should accept valid trace configuration at deployment");
            validate_settings_for_runtime(&settings)
                .expect("should accept valid trace configuration at runtime");
        }

        for (raw, expected) in [
            (
                serde_json::json!({"enabled": false, "trace_page_enabeld": false}),
                "unknown field",
            ),
            (
                serde_json::json!({"trace_page_enabeld": false}),
                "unknown field",
            ),
            (
                serde_json::json!({"enabled": false, "trace_page_enabled": "false"}),
                "boolean",
            ),
        ] {
            let mut settings = valid_settings();
            settings
                .integrations
                .insert_config("gpt_diagnostics", &raw)
                .expect("should insert invalid trace configuration");
            for validation in [validate_settings_for_deploy, validate_settings_for_runtime] {
                let error = validation(&settings)
                    .expect_err("should reject invalid disabled trace configuration");
                assert!(
                    format!("{error:?}").contains(expected),
                    "should identify the configuration schema error"
                );
            }
        }
    }

    #[test]
    fn runtime_validation_rejects_placeholders() {
        let settings = Settings::from_toml(
            r#"
[publisher]
domain = "example.com"
cookie_domain = ".example.com"
origin_url = "https://origin.example.com"
proxy_secret = "change-me-proxy-secret"

[ec]
passphrase = "production-secret-key-32-bytes-min"

[[handlers]]
path = "^/_ts/admin"
username = "admin"
password = "production-admin-password-32-bytes"
"#,
        )
        .expect("should parse placeholder settings before runtime validation");

        let err = validate_settings_for_runtime(&settings)
            .expect_err("should reject placeholder secrets at runtime");

        assert!(
            err.to_string().contains("Insecure default"),
            "error should mention insecure default"
        );
    }

    #[test]
    fn certificate_check_is_rejected_at_deploy_and_ignored_at_runtime() {
        let mut settings = valid_settings();
        let capture = LogCapture::start();
        validate_settings_for_runtime(&settings)
            .expect("should accept the default certificate check at runtime");
        assert!(
            !capture
                .take_all()
                .iter()
                .any(|warning| warning.message.contains("proxy.certificate_check")),
            "should not warn when certificate_check keeps its default"
        );

        settings.proxy.certificate_check = false;

        let error = validate_settings_for_deploy(&settings)
            .expect_err("should reject certificate_check = false at deploy");
        let diagnostic = format!("{error:?}");
        assert!(
            diagnostic.contains("proxy.certificate_check")
                && diagnostic.contains("adapter and platform")
                && !diagnostic.contains("always verified"),
            "should name the rejected setting and actual verification authority: {error:?}"
        );
        let error = TrustedServerAppConfig::new(settings.clone())
            .expect_err("should reject certificate_check = false on validate and push");
        let diagnostic = error.to_string();
        assert!(
            diagnostic.contains("proxy.certificate_check")
                && diagnostic.contains("adapter and platform")
                && !diagnostic.contains("always verified"),
            "should explain verification authority on validate and push: {error:?}"
        );

        validate_settings_for_runtime(&settings)
            .expect("should keep serving a config that sets certificate_check = false");

        let warnings = capture.take_warnings();
        assert!(
            warnings.iter().any(|warning| {
                warning.message.contains("proxy.certificate_check")
                    && warning.message.contains("ignored")
                    && warning.message.contains("adapter and platform")
                    && !warning.message.contains("always verified")
            }),
            "should warn that the setting is ignored and identify verification authority"
        );
    }

    #[test]
    fn runtime_keeps_loading_operator_framing_headers() {
        // Deploy validation rejects these entries, but a live config pushed
        // before the rejection still has to load. The response-header helper
        // skips them when it serves.
        for (name, value) in [
            ("connection", "keep-alive,"),
            ("connection", ""),
            ("trailer", "expires"),
        ] {
            let mut settings = valid_settings();
            settings
                .response_headers
                .insert(name.to_owned(), value.to_owned());

            validate_settings_for_runtime(&settings)
                .expect("should keep loading a live config that predates the rejection");
        }
    }

    #[test]
    fn origin_url_with_userinfo_is_rejected_at_deploy_and_warned_at_runtime() {
        for origin_url in [
            "https://example-user@origin.test-publisher.example.com",
            "https://example-user:example-pass@origin.test-publisher.example.com",
        ] {
            let mut settings = valid_settings();
            settings.publisher.origin_url = origin_url.to_owned();

            let error = validate_settings_for_deploy(&settings)
                .expect_err("should reject an origin URL with userinfo at deploy");
            assert!(
                format!("{error:?}").contains("publisher.origin_url"),
                "should name the rejected setting: {error:?}"
            );
            assert!(
                !format!("{error:?}").contains("example-pass"),
                "should never echo the credentials: {error:?}"
            );
            let error = TrustedServerAppConfig::new(settings.clone())
                .expect_err("should reject an origin URL with userinfo on validate and push");
            assert!(
                error.to_string().contains("publisher.origin_url"),
                "should name the rejected setting on validate and push: {error:?}"
            );

            if origin_url.contains("example-pass") {
                let capture = LogCapture::start();

                validate_settings_for_runtime(&settings)
                    .expect("should keep loading a live config whose origin URL has userinfo");

                let records = capture.take_all();
                let userinfo: Vec<_> = records
                    .iter()
                    .filter(|record| record.message.contains("publisher.origin_url"))
                    .collect();
                assert!(
                    matches!(
                        userinfo.as_slice(),
                        [record] if record.level == log::Level::Warn
                            && record.message.contains("answers 400")
                    ),
                    "should warn once that every publisher request answers 400"
                );
                assert!(
                    records.iter().all(|record| {
                        !record.message.contains("example-user")
                            && !record.message.contains("example-pass")
                    }),
                    "should never echo the credentials"
                );
            }
        }
    }

    fn with_hashed_email_endpoint(endpoint: &str) -> Settings {
        let mut settings = valid_settings();
        settings.publisher.domain = "publisher.example.com".to_owned();
        settings.publisher.cookie_domain = ".publisher.example.com".to_owned();
        settings.ec.hashed_email = Some(
            serde_json::from_value(serde_json::json!({ "endpoint": endpoint }))
                .expect("should parse the hashed-email source"),
        );
        settings
    }

    #[test]
    fn hashed_email_endpoint_validation_preserves_cookie_scope() {
        for endpoint in [
            "https://publisher.example.com/api/user/status",
            "https://www.publisher.example.com/api/user/status",
            "https://ACCOUNTS.Publisher.Example.com/status",
        ] {
            validate_settings_for_deploy(&with_hashed_email_endpoint(endpoint))
                .expect("should accept an endpoint the visitor's cookies are scoped to");
        }

        for endpoint in [
            "https://status.vendor.example/check",
            "https://publisher.example.com.vendor.example/check",
            "https://evilpublisher.example.com/check",
            "https://example-user:example-pass@www.publisher.example.com/status",
        ] {
            let error = validate_settings_for_deploy(&with_hashed_email_endpoint(endpoint))
                .expect_err("should reject an endpoint that would receive cookies it should not");
            assert!(
                format!("{error:?}").contains("ec.hashed_email.endpoint"),
                "should name the rejected setting: {error:?}"
            );
            assert!(
                !format!("{error:?}").contains("example-pass"),
                "should never echo the credentials: {error:?}"
            );
        }

        let settings = with_hashed_email_endpoint("https://status.vendor.example/check");
        let capture = LogCapture::start();

        validate_settings_for_runtime(&settings)
            .expect("should keep loading a live config that predates the rejection");

        let records = capture.take_all();
        let warnings: Vec<_> = records
            .iter()
            .filter(|record| record.message.contains("ec.hashed_email.endpoint"))
            .collect();
        assert!(
            matches!(warnings.as_slice(), [record] if record.level == log::Level::Warn),
            "should warn once about the out-of-scope endpoint"
        );
    }

    #[test]
    fn hashed_email_endpoint_outside_publisher_domain_needs_allowed_hosts() {
        let with_allowed = |endpoint: &str, allowed_hosts: &[&str]| {
            let mut settings = with_hashed_email_endpoint(endpoint);
            if let Some(source) = settings.ec.hashed_email.as_mut() {
                source.allowed_hosts = allowed_hosts
                    .iter()
                    .map(|host| (*host).to_owned())
                    .collect();
            }
            settings
        };

        for (endpoint, allowed_host) in [
            (
                "https://Profiles.Vendor.Example/check",
                "profiles.vendor.example",
            ),
            (
                "https://profiles.vendor.example:8443/check",
                "Profiles.Vendor.Example",
            ),
            ("https://[::1]/check", "[::1]"),
            ("https://bücher.example/check", "xn--bcher-kva.example"),
        ] {
            let settings = with_allowed(endpoint, &[allowed_host]);
            let capture = LogCapture::start();

            validate_settings_for_deploy(&settings)
                .expect("should accept an endpoint on an allowed host");
            validate_settings_for_runtime(&settings)
                .expect("should start with an endpoint on an allowed host");

            assert!(
                !capture
                    .take_all()
                    .iter()
                    .any(|record| record.message.contains("ec.hashed_email.endpoint")),
                "should not warn about the allowed host {allowed_host}"
            );
        }

        for (endpoint, allowed_hosts) in [
            ("https://profiles.vendor.example/check", &[][..]),
            (
                "https://other.vendor.example/check",
                &["profiles.vendor.example"][..],
            ),
            (
                "https://a.profiles.vendor.example/check",
                &["profiles.vendor.example"][..],
            ),
            (
                "https://profiles.vendor.example/check",
                &[
                    "profiles.vendor.example:443",
                    "https://profiles.vendor.example",
                    "*.vendor.example",
                    "*",
                    "",
                ][..],
            ),
            ("https://[::1]/check", &["::1"][..]),
            ("https://bücher.example/check", &["bücher.example"][..]),
            (
                "https://example-user:example-pass@profiles.vendor.example/check",
                &["profiles.vendor.example"][..],
            ),
        ] {
            let error = validate_settings_for_deploy(&with_allowed(endpoint, allowed_hosts))
                .expect_err("should reject an endpoint that is neither in scope nor allowed");
            assert!(
                format!("{error:?}").contains("ec.hashed_email.endpoint"),
                "should name the rejected setting for {allowed_hosts:?}: {error:?}"
            );
        }
    }

    #[test]
    fn origin_readthrough_is_rejected_at_deploy_and_ignored_at_runtime() {
        let mut settings = valid_settings();
        let capture = LogCapture::start();
        validate_settings_for_runtime(&settings)
            .expect("should accept a config without origin readthrough at runtime");
        assert!(
            !capture
                .take_all()
                .iter()
                .any(|record| record.message.contains("origin_readthrough_enabled")),
            "should not warn when origin readthrough is unset"
        );

        let readthrough = |enabled: bool| {
            serde_json::from_value::<crate::creative_opportunities::CreativeOpportunitiesConfig>(
                serde_json::json!({
                    "gam_network_id": "12345",
                    "origin_readthrough_enabled": enabled,
                }),
            )
            .expect("should build a creative opportunities config")
        };
        settings.creative_opportunities = Some(readthrough(false));
        validate_settings_for_deploy(&settings)
            .expect("should accept origin readthrough explicitly disabled");

        settings.creative_opportunities = Some(readthrough(true));

        let error = validate_settings_for_deploy(&settings)
            .expect_err("should reject origin readthrough at deploy");
        assert!(
            format!("{error:?}").contains("creative_opportunities.origin_readthrough_enabled"),
            "should name the rejected setting: {error:?}"
        );
        let error = TrustedServerAppConfig::new(settings.clone())
            .expect_err("should reject origin readthrough on validate and push");
        assert!(
            error
                .to_string()
                .contains("creative_opportunities.origin_readthrough_enabled"),
            "should name the rejected setting on validate and push: {error:?}"
        );

        validate_settings_for_runtime(&settings)
            .expect("should keep serving a config that enables origin readthrough");

        let warnings = capture.take_warnings();
        assert!(
            warnings.iter().any(|warning| {
                warning
                    .message
                    .contains("creative_opportunities.origin_readthrough_enabled")
                    && warning.message.contains("ignored")
            }),
            "should warn that origin readthrough is ignored"
        );
    }

    #[test]
    fn validate_rejects_operator_trailer_and_connection_entries() {
        let mut settings = valid_settings();
        settings
            .response_headers
            .insert("x-example".to_owned(), "example-value".to_owned());
        validate_settings_for_deploy(&settings)
            .expect("should accept an operator header that is not a framing field");

        for name in [
            "Trailer",
            "Content-Length",
            "Connection",
            "Keep-Alive",
            "TE",
            "Transfer-Encoding",
            "Upgrade",
            "Proxy-Connection",
            "Proxy-Authenticate",
            "Proxy-Authorization",
            "HTTP2-Settings",
        ] {
            let mut settings = valid_settings();
            settings
                .response_headers
                .insert(name.to_owned(), "example-value".to_owned());

            let quoted = format!("`{name}`");
            let error = validate_settings_for_deploy(&settings)
                .expect_err("should reject an operator framing or hop-by-hop header at deploy");
            assert!(
                format!("{error:?}").contains(&quoted),
                "should name the rejected header {name}: {error:?}"
            );
            let error = TrustedServerAppConfig::new(settings)
                .expect_err("should reject an operator framing or hop-by-hop header on push");
            assert!(
                error.to_string().contains(&quoted),
                "should name the rejected header {name} on validate and push: {error:?}"
            );
        }
    }

    #[test]
    fn deploy_validation_rejects_example_publisher_hosts() {
        let mut settings = valid_settings();
        settings.publisher.domain = "example.com".to_string();
        settings.publisher.cookie_domain = ".example.com".to_string();
        settings.publisher.origin_url = "https://origin.example.com".to_string();

        let err = validate_settings_for_deploy(&settings)
            .expect_err("should reject unedited example publisher hosts");
        let text = format!("{err:?}");

        assert!(
            text.contains("publisher.domain")
                && text.contains("publisher.cookie_domain")
                && text.contains("publisher.origin_url"),
            "should flag all three example publisher placeholders: {err:?}"
        );
    }

    #[test]
    fn deploy_and_runtime_validation_reject_remaining_public_origin_placeholder() {
        let template = include_str!("../../../trusted-server.example.toml")
            .replace("domain = \"example.com\"", "domain = \"publisher.example\"")
            .replace(
                "cookie_domain = \".example.com\"",
                "cookie_domain = \".publisher.example\"",
            )
            .replace(
                "https://origin.example.com",
                "https://origin.publisher.example",
            )
            .replace(
                "passphrase = \"ec_passphrase\"",
                "passphrase = \"test-passphrase-at-least-32-bytes-long\"",
            );
        let settings = Settings::from_toml(&template).expect(
            "should load the template after replacing the three existing host placeholders",
        );

        for result in [
            validate_non_secret_deploy_placeholders(&settings),
            settings.reject_placeholder_secrets(),
        ] {
            let err = result.expect_err("should still reject the public origin placeholder");
            let TrustedServerError::InsecureDefault { field } = err.current_context() else {
                panic!("should report insecure defaults: {err:?}");
            };
            assert!(
                field
                    .split(", ")
                    .any(|field| field == "publisher.public_origin"),
                "should identify the remaining public origin placeholder: {field}"
            );
            assert!(
                !field.split(", ").any(|field| matches!(
                    field,
                    "publisher.domain" | "publisher.cookie_domain" | "publisher.origin_url"
                )),
                "should no longer flag the three edited fields: {field}"
            );
        }
    }

    #[test]
    fn app_config_public_origin_errors_include_the_reason() {
        for (origin, reason) in [
            (
                "https://creative.example.com/",
                "public_origin must not include a trailing slash",
            ),
            (
                "https://creative.example.com/path",
                "public_origin_has_path",
            ),
            (
                "https://creative.example.com:0",
                "public_origin_has_invalid_port",
            ),
        ] {
            let mut data =
                serde_json::to_value(valid_settings()).expect("should serialize settings");
            data["publisher"]["public_origin"] = serde_json::json!(origin);
            let err = serde_json::from_value::<TrustedServerAppConfig>(data)
                .expect_err("should reject the invalid public origin");
            let message = err.to_string();
            assert!(
                message.contains("publisher.public_origin") && message.contains(reason),
                "should explain the public origin error: {message}"
            );
        }
    }

    #[test]
    fn key_management_requires_usable_store_ids_even_when_signing_is_disabled() {
        // Rotate and deactivate routes read the store IDs even when signing is disabled.
        for (label, enabled, config_id, secret_id) in [
            (
                "enabled with placeholders",
                true,
                "<management-config-store-id>",
                "<management-secret-store-id>",
            ),
            (
                "disabled with placeholders",
                false,
                "<management-config-store-id>",
                "<management-secret-store-id>",
            ),
            ("blank IDs", true, "", "   "),
            (
                "padded IDs",
                false,
                " management-config-store ",
                "management-secret-store ",
            ),
        ] {
            let mut settings = valid_settings();
            settings.request_signing = Some(crate::settings::RequestSigning {
                enabled,
                config_store_id: config_id.to_owned(),
                secret_store_id: secret_id.to_owned(),
            });
            let error = validate_settings_for_deploy(&settings)
                .expect_err("should reject unusable signing store IDs");
            let message = format!("{error:?}");
            for field in [
                "request_signing.config_store_id",
                "request_signing.secret_store_id",
            ] {
                assert!(
                    message.contains(field),
                    "{label}: should identify {field}: {error:?}"
                );
            }
        }
    }

    #[test]
    fn deploy_validation_rejects_aps_account_ids_only_if_blank_after_trimming() {
        for (label, account_id, expected_error) in [
            ("empty", "", true),
            ("whitespace only", "   ", true),
            ("padded", "  example-account  ", false),
        ] {
            let mut settings = valid_settings();
            insert_aps_provider(&mut settings, account_id);
            match validate_settings_for_deploy(&settings) {
                Ok(_) => assert!(!expected_error, "{label}: should reject a blank account ID"),
                Err(error) => assert!(
                    expected_error && format!("{error:?}").contains("account_id"),
                    "{label}: should only reject an empty trimmed ID, got {error:?}"
                ),
            }
        }
    }

    /// Integrations that default to disabled do not validate inactive fields.
    #[test]
    fn deploy_validation_skips_field_validation_for_integrations_with_omitted_enabled() {
        let mut settings = valid_settings();
        settings
            .integrations
            .insert_config(
                "adserver_mock",
                &serde_json::json!({ "endpoint": "not-a-valid-url" }),
            )
            .expect("should insert adserver_mock config");

        validate_settings_for_deploy(&settings).expect(
            "should skip field validation for integrations that resolve to disabled via default",
        );
    }

    #[test]
    fn deploy_validation_rejects_retired_aps_fields_when_explicitly_disabled() {
        let mut settings = valid_settings();
        settings
            .integrations
            .insert_config(
                "aps",
                &serde_json::json!({
                    "enabled": false,
                    "endpoint": "https://aps.example.com/e/pb/bid"
                }),
            )
            .expect("should insert disabled APS config with a retired field");

        let error = validate_settings_for_deploy(&settings)
            .expect_err("should reject retired APS server fields when explicitly disabled");
        let rendered = format!("{error:?}");
        assert!(
            rendered.contains("Integration 'aps' configuration could not be parsed"),
            "should identify the APS configuration: {rendered}"
        );
        assert!(
            rendered.contains("endpoint"),
            "should identify the retired APS field: {rendered}"
        );
    }

    #[test]
    fn prepass_integration_parse_errors_hide_invalid_values() {
        for (id, config) in [
            (
                GPT_DIAGNOSTICS_INTEGRATION_ID,
                serde_json::json!({ "enabled": "fictional-private-value" }),
            ),
            (
                JS_ASSET_PROXY_INTEGRATION_ID,
                serde_json::json!({
                    "enabled": true,
                    "cache_ttl_seconds": "fictional-private-value"
                }),
            ),
        ] {
            for validate in [validate_settings_for_deploy, validate_settings_for_runtime] {
                let mut settings = valid_settings();
                settings.integrations.insert(id.to_owned(), config.clone());

                let message = validate(&settings)
                    .expect_err("should reject an invalid pre-pass integration value")
                    .to_string();
                assert!(
                    message.contains(&format!(
                        "Integration '{id}' configuration could not be parsed"
                    )),
                    "should name the integration: {message}"
                );
                assert!(
                    !message.contains("fictional-private-value"),
                    "should not echo invalid values in the outer error message: {message}"
                );
            }
        }
    }

    #[test]
    fn prepass_integration_parse_errors_name_unknown_fields() {
        for id in [
            GPT_DIAGNOSTICS_INTEGRATION_ID,
            JS_ASSET_PROXY_INTEGRATION_ID,
        ] {
            let mut settings = valid_settings();
            settings.integrations.insert(
                id.to_owned(),
                serde_json::json!({ "enabled": false, "made_up_key": true }),
            );

            let message = validate_settings_for_deploy(&settings)
                .expect_err("should reject an unknown pre-pass integration field")
                .to_string();
            assert!(
                message.contains(&format!(
                    "Integration '{id}' configuration could not be parsed: unknown field `made_up_key`"
                )),
                "should name the integration and the unknown field: {message}"
            );
        }
    }

    #[test]
    fn deploy_validation_rejects_external_prebid_bundle_without_proxy_allowed_domains() {
        let mut settings = valid_settings();
        settings.proxy.allowed_domains.clear();

        let err = validate_settings_for_deploy(&settings)
            .expect_err("should reject external Prebid bundle without proxy allowlist");

        assert!(
            err.to_string().contains("proxy.allowed_domains"),
            "error should mention proxy.allowed_domains: {err:?}"
        );
    }

    #[test]
    fn validate_rejects_invalid_enabled_js_asset_proxy_config() {
        let mut settings = valid_settings();
        settings.integrations.insert(
            "js_asset_proxy".to_string(),
            serde_json::json!({ "enabled": true }),
        );

        let err = validate_settings_for_deploy(&settings)
            .expect_err("should reject invalid JS asset proxy config");
        let message = err.to_string();
        assert!(
            message.contains("js_asset_proxy"),
            "error should mention JS asset proxy validation"
        );
        assert!(
            message.contains("empty_assets") || message.contains("assets"),
            "error should mention the missing assets"
        );
    }

    fn settings_with_prebid_script_asset(mode: &str) -> Settings {
        // `valid_settings` enables `[integrations.prebid]` with the default
        // `script_patterns`, which match `/prebid.min.js`.
        let mut settings = valid_settings();
        settings
            .integrations
            .insert_config(
                JS_ASSET_PROXY_INTEGRATION_ID,
                &serde_json::json!({
                    "enabled": true,
                    "assets": [{
                        "path": "/assets/vendor-pb.js",
                        "origin_url": "https://cdn.example.com/prebid.min.js",
                        "proxy": mode
                    }]
                }),
            )
            .expect("should insert JS asset proxy config");
        settings
    }

    #[test]
    fn validation_rejects_enabled_js_asset_intercepted_by_prebid() {
        let settings = settings_with_prebid_script_asset("enabled");

        for result in [
            validate_settings_for_deploy(&settings),
            validate_settings_for_runtime(&settings),
        ] {
            let message = result
                .expect_err("should reject enabled asset intercepted by Prebid")
                .to_string();
            assert!(
                message.contains("[[integrations.js_asset_proxy.assets]]")
                    && message.contains("[integrations.prebid]"),
                "error should name both tables: {message}"
            );
            assert!(
                message.contains("/assets/vendor-pb.js"),
                "error should name the conflicting asset: {message}"
            );
        }
    }

    #[test]
    fn validation_accepts_disabled_and_blocked_js_assets_intercepted_by_prebid() {
        for mode in ["disabled", "blocked"] {
            let settings = settings_with_prebid_script_asset(mode);

            validate_settings_for_deploy(&settings)
                .expect("should accept non-enabled asset intercepted by Prebid");
        }
    }

    #[test]
    fn validation_accepts_enabled_prebid_script_asset_when_prebid_disabled() {
        let mut settings = settings_with_prebid_script_asset("enabled");
        settings
            .integrations
            .insert_config("prebid", &serde_json::json!({ "enabled": false }))
            .expect("should insert disabled prebid config");

        validate_settings_for_deploy(&settings)
            .expect("should accept enabled asset when Prebid interception is off");
    }

    #[test]
    fn validation_accepts_enabled_prebid_script_asset_when_js_asset_proxy_disabled() {
        let mut settings = valid_settings();
        settings
            .integrations
            .insert_config(
                JS_ASSET_PROXY_INTEGRATION_ID,
                &serde_json::json!({
                    "enabled": false,
                    "assets": [{
                        "path": "/assets/vendor-pb.js",
                        "origin_url": "https://cdn.example.com/prebid.min.js",
                        "proxy": "enabled"
                    }]
                }),
            )
            .expect("should insert disabled JS asset proxy config");

        validate_settings_for_deploy(&settings)
            .expect("should accept a staged enabled asset while JS asset proxy is disabled");
    }

    #[test]
    fn validation_reports_every_enabled_js_asset_intercepted_by_prebid() {
        let mut settings = valid_settings();
        settings
            .integrations
            .insert_config(
                JS_ASSET_PROXY_INTEGRATION_ID,
                &serde_json::json!({
                    "enabled": true,
                    "assets": [
                        {
                            "path": "/assets/vendor-pb.js",
                            "origin_url": "https://cdn.example.com/prebid.js",
                            "proxy": "enabled"
                        },
                        {
                            "path": "/assets/vendor-pb-min.js",
                            "origin_url": "https://cdn.example.com/prebid.min.js",
                            "proxy": "enabled"
                        }
                    ]
                }),
            )
            .expect("should insert JS asset proxy config");

        let message = validate_settings_for_deploy(&settings)
            .expect_err("should reject enabled assets intercepted by Prebid")
            .to_string();

        assert!(
            message.contains("/assets/vendor-pb.js")
                && message.contains("/assets/vendor-pb-min.js"),
            "error should name every conflicting asset: {message}"
        );
    }

    #[test]
    fn deploy_validation_requires_external_bundle_url_for_enabled_prebid() {
        let mut settings = valid_settings();
        settings
            .integrations
            .insert_config(
                "prebid",
                &serde_json::json!({
                    "enabled": true
                }),
            )
            .expect("should insert enabled Prebid config");

        let error = validate_settings_for_deploy(&settings)
            .expect_err("should require enabled Prebid external bundle URL");
        assert!(error.to_string().contains("external_bundle_url"));
    }

    #[test]
    fn prebid_bidder_ownership_only_conflicts_while_server_auction_is_active() {
        let mut settings = valid_settings();
        settings.auction.enabled = true;
        settings.auction.providers = crate::auction::AuctionConfig::legacy_provider_map(&["pbs"]);
        settings.auction.bidders.insert(
            "exampleBidder"
                .parse()
                .expect("should parse server-side bidder"),
            crate::auction::BidderRouteConfig {
                provider: "pbs".parse().expect("should parse provider"),
            },
        );
        let mut prebid = settings
            .integration_config::<prebid::PrebidIntegrationConfig>("prebid")
            .expect("should parse Prebid config")
            .expect("should have enabled Prebid config");
        prebid.client_side_bidders = vec!["exampleBidder".to_string()];
        settings
            .integrations
            .insert_config("prebid", &prebid)
            .expect("should replace Prebid config");
        let result = validate_settings_for_deploy(&settings)
            .expect_err("should reject conflicting browser bidder ownership");
        let message = result.to_string();
        assert!(
            message.contains("exampleBidder"),
            "active: should name the conflicted bidder"
        );
        assert!(
            message.contains("both client-side and server-side"),
            "active: should identify the competing bidder owners"
        );

        settings.auction.enabled = false;
        validate_settings_for_deploy(&settings).expect("should accept dormant overlap");
    }

    #[test]
    fn deploy_validation_requires_prebid_artifact_integrity() {
        for field in ["external_bundle_sha256", "external_bundle_sri"] {
            let mut settings = valid_settings();
            let mut prebid = serde_json::json!({
                "external_bundle_url": "https://assets.example/prebid/trusted-prebid.js",
                "external_bundle_sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "external_bundle_sri": "sha384-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            });
            prebid
                .as_object_mut()
                .expect("should have Prebid config")
                .remove(field);
            settings
                .integrations
                .insert_config("prebid", &prebid)
                .expect("should insert Prebid config");
            let error = validate_settings_for_deploy(&settings)
                .expect_err("should require both digest values");
            assert!(
                error.to_string().contains(field),
                "should name missing field {field}"
            );
        }
    }

    #[test]
    fn unknown_integration_id_is_rejected_at_deploy_and_warned_at_runtime() {
        let mut settings = valid_settings();
        settings
            .integrations
            .insert("prebdi".to_owned(), serde_json::json!({ "enabled": false }));

        let error = validate_settings_for_deploy(&settings)
            .expect_err("should reject an unknown integration ID even when disabled");
        let message = error.to_string();
        assert!(
            message.contains("prebdi"),
            "should name the unknown ID: {message}"
        );
        for id in DEPLOY_VALIDATED_INTEGRATION_IDS {
            assert!(message.contains(id), "should list known ID {id}: {message}");
        }

        settings
            .integrations
            .insert("prebdi".to_owned(), serde_json::json!({ "enabled": true }));
        let capture = crate::test_support::logging::LogCapture::start();

        validate_settings_for_runtime(&settings)
            .expect("should keep starting with an unknown stored integration ID");

        let warnings = capture.take_warnings();
        assert!(
            warnings
                .iter()
                .any(|warning| warning.message.contains("prebdi")),
            "should warn about the ignored unknown ID"
        );
    }

    #[test]
    fn deploy_validation_rejects_unknown_integration_fields() {
        let cases = [
            (
                "adserver_mock",
                serde_json::json!({ "endpoint": "https://mediator.example.com/mediate" }),
            ),
            ("aps", serde_json::json!({})),
            ("datadome", serde_json::json!({})),
            ("didomi", serde_json::json!({})),
            (
                "google_tag_manager",
                serde_json::json!({ "container_id": "GTM-ABC1234" }),
            ),
            ("gpt", serde_json::json!({})),
            ("gpt_diagnostics", serde_json::json!({})),
            (
                "js_asset_proxy",
                serde_json::json!({ "assets": [{ "path": "/assets/vendor.js", "origin_url": "https://cdn.example.com/vendor.js" }] }),
            ),
            ("lockr", serde_json::json!({ "app_id": "example-app" })),
            ("nextjs", serde_json::json!({})),
            ("osano", serde_json::json!({})),
            (
                "permutive",
                serde_json::json!({ "organization_id": "example", "workspace_id": "example" }),
            ),
            (
                "prebid",
                serde_json::json!({
                    "external_bundle_url": "https://cdn.example.com/prebid.js",
                    "external_bundle_sha256": "0".repeat(64),
                    "external_bundle_sri": format!("sha384-{}", "A".repeat(64)),
                }),
            ),
            ("sourcepoint", serde_json::json!({})),
            (
                "testlight",
                serde_json::json!({ "endpoint": "https://testlight.example.com/auction" }),
            ),
        ];
        let mut accepted = Vec::new();
        for (id, base) in cases {
            for enabled in [true, false] {
                let mut config = base.clone();
                config["enabled"] = serde_json::json!(enabled);
                let mut settings = valid_settings();
                settings.integrations.insert(id.to_owned(), config.clone());
                validate_settings_for_deploy(&settings)
                    .unwrap_or_else(|error| panic!("should accept baseline {id}: {error:?}"));

                config["made_up_key"] = serde_json::json!("x");
                settings.integrations.insert(id.to_owned(), config);
                match validate_settings_for_deploy(&settings) {
                    Ok(()) => accepted.push(format!("{id} (enabled = {enabled})")),
                    Err(error) => {
                        let message = error.to_string();
                        assert!(
                            message.contains("made_up_key"),
                            "should name unknown field for {id}: {message}"
                        );
                        assert!(
                            message.contains(id),
                            "should name integration {id}: {message}"
                        );
                    }
                }
            }
        }
        assert!(
            accepted.is_empty(),
            "should reject unknown fields in all integrations: {accepted:?}"
        );

        for id in DEPLOY_VALIDATED_INTEGRATION_IDS {
            let mut settings = valid_settings();
            settings
                .integrations
                .insert((*id).to_owned(), serde_json::json!({ "enabled": false }));
            validate_settings_for_deploy(&settings)
                .unwrap_or_else(|error| panic!("should accept minimal disabled {id}: {error:?}"));

            settings.integrations.insert(
                (*id).to_owned(),
                serde_json::json!({ "enabled": false, "made_up_key": true }),
            );
            let error = validate_settings_for_deploy(&settings)
                .expect_err("should reject unknown fields even with missing enabled-only fields");
            assert!(
                error.to_string().contains("made_up_key"),
                "should name unknown field for {id}: {error:?}"
            );
        }
    }

    #[test]
    fn deploy_validation_preserves_open_integration_payload_maps_and_aliases() {
        let mut settings = valid_settings();
        settings.integrations.insert(
            "adserver_mock".to_owned(),
            serde_json::json!({
                "enabled": true,
                "endpoint": "https://mediator.example.com/mediate",
                "context_query_params": { "example_context": "example_query" }
            }),
        );
        settings.integrations.insert(
            "datadome".to_owned(),
            serde_json::json!({
                "enabled": true,
                "client_side_configuration": { "example_option": { "custom_key": true } }
            }),
        );
        settings.integrations.insert(
            "prebid".to_owned(),
            serde_json::json!({
                "enabled": true,
                "external_bundle_url": "https://cdn.example.com/prebid.js",
                "external_bundle_sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "external_bundle_sri": "sha384-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
                "managed_user_ids": [{ "name": "sharedId", "params": { "example_option": true } }]
            }),
        );
        settings.integrations.insert(
            "lockr".to_owned(),
            serde_json::json!({
                "enabled": true, "app_id": "example-app", "rewrite_sdk_host": false
            }),
        );

        validate_settings_for_deploy(&settings)
            .expect("should accept open payload maps and explicit compatibility fields");
    }

    #[test]
    fn deploy_validation_covers_registered_integration_builders() {
        let validated_ids: HashSet<&'static str> =
            DEPLOY_VALIDATED_INTEGRATION_IDS.iter().copied().collect();
        let missing_ids = crate::integrations::registered_builder_ids()
            .filter(|id| !validated_ids.contains(id))
            .collect::<Vec<_>>();

        assert!(
            missing_ids.is_empty(),
            "deploy validation should cover all registered integration builders: {missing_ids:?}"
        );
    }

    #[test]
    fn deploy_validation_rejects_invalid_osano_config() {
        let mut settings = valid_settings();
        settings
            .integrations
            .insert_config(
                "osano",
                &serde_json::json!({ "enabled": true, "typo": true }),
            )
            .expect("should insert Osano config");

        let err = validate_settings_for_deploy(&settings)
            .expect_err("should reject invalid Osano config during deploy validation");
        let error_text = format!("{err:?}");

        assert!(
            error_text.contains("osano") || error_text.contains("typo"),
            "error should mention Osano or the invalid field: {err:?}"
        );
    }

    #[test]
    fn deploy_validation_rejects_invalid_datadome_test_bypass() {
        for (enable_protection, name, expected_message) in [
            (false, "datadome_test_bypass", "requires enable_protection"),
            (true, "", "credential_secret_name"),
        ] {
            let mut settings = valid_settings();
            settings
                .integrations
                .insert_config(
                    "datadome",
                    &serde_json::json!({
                        "enabled": true,
                        "enable_protection": enable_protection,
                        "server_side_key_secret_name": "datadome_server_side_key",
                        "protection_test_bypass": {
                            "enabled": true,
                            "credential_secret_name": name,
                        },
                    }),
                )
                .expect("should insert DataDome config");

            let err = validate_settings_for_deploy(&settings)
                .expect_err("should reject invalid DataDome test bypass");
            assert!(
                format!("{err:?}").contains(expected_message),
                "error should mention the invalid bypass setting: {err:?}"
            );
        }
    }

    #[test]
    fn validate_rejects_invalid_disabled_js_asset_proxy_assets() {
        let mut settings = valid_settings();
        settings.integrations.insert(
            JS_ASSET_PROXY_INTEGRATION_ID.to_string(),
            serde_json::json!({
                "enabled": false,
                "assets": [{
                    "path": "bad path",
                    "origin_url": "not-a-url",
                    "proxy": "disabled"
                }]
            }),
        );

        let err = validate_settings_for_deploy(&settings)
            .expect_err("should reject invalid disabled asset inventory");
        let message = err.to_string();
        assert!(
            message.contains(JS_ASSET_PROXY_INTEGRATION_ID),
            "error should mention JS asset proxy validation"
        );
        assert!(
            message.contains("path") || message.contains("origin_url"),
            "error should mention the invalid asset fields"
        );
    }

    #[test]
    fn validate_trait_reports_deploy_errors() {
        let mut settings = valid_settings();
        settings.auction.enabled = true;
        settings.auction.providers =
            crate::auction::AuctionConfig::legacy_provider_map(&["missing-provider"]);
        settings
            .auction
            .providers
            .values_mut()
            .next()
            .expect("should have provider")
            .protocol = "unsupported".to_string();
        let app_config = TrustedServerAppConfig { settings };

        let err = app_config
            .validate()
            .expect_err("should reject invalid auction provider");

        assert!(
            err.to_string().contains("missing-provider"),
            "validation error should mention invalid provider"
        );
    }
}
