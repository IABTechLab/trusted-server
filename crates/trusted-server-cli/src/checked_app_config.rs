//! The app-config types that `ts config push`, `validate` and `diff` check.
//!
//! [`TrustedServerAppConfig`] validation lives in core, which cannot build
//! identity providers because the provider crate depends on core. On Fastly
//! and Axum, a provider that fails to build prevents application startup, so
//! [`CheckedAppConfig`] adds [`validate_providers`] to the config checks: a
//! provider-specific setting error then fails the command before deploy.
//!
//! `push` and `diff` name a target adapter, and [`adapter_support`] decides
//! what they check beyond that. Fastly supports both EC identity providers
//! and auction mTLS. Axum supports EC identity providers and Cloudflare
//! supports auction mTLS. Spin supports neither. The `validate` command
//! stays adapter-agnostic.

use std::borrow::Cow;

use edgezero_core::app_config::{AppConfigMeta, SecretField};
use error_stack::{AttachmentKind, FrameKind, Report};
use serde::{Deserialize, Serialize};
use trusted_server_core::auction::compile_auction_plan;
use trusted_server_core::auction::plan::reject_auction_mtls;
use trusted_server_core::config::TrustedServerAppConfig;
use trusted_server_core::ec::provider::{ProviderConfigError, reject_enabled_providers};
use trusted_server_core::settings::Settings;
use trusted_server_identity_providers::validate_providers;
use validator::{Validate, ValidationError, ValidationErrors};

/// Field that identity-provider build errors are reported under.
const PROVIDER_VALIDATION_FIELD: &str = "identity_providers";

/// Field that unsupported auction-provider `mtls` errors are reported under.
const AUCTION_MTLS_VALIDATION_FIELD: &str = "auction_providers";

/// [`TrustedServerAppConfig`] whose validation also builds every enabled
/// identity provider.
#[derive(Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct CheckedAppConfig(TrustedServerAppConfig);

impl CheckedAppConfig {
    fn settings(&self) -> &Settings {
        self.0.settings()
    }
}

impl Validate for CheckedAppConfig {
    fn validate(&self) -> Result<(), ValidationErrors> {
        let mut errors = self.0.validate().err().unwrap_or_default();
        if let Err(report) = validate_providers(self.settings()) {
            let mut error = ValidationError::new("trusted_server_identity_providers");
            error.message = Some(Cow::Owned(provider_error_message(&report)));
            errors.add(PROVIDER_VALIDATION_FIELD, error);
        }
        if errors.errors().is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

impl AppConfigMeta for CheckedAppConfig {
    fn secret_fields() -> Vec<SecretField> {
        TrustedServerAppConfig::secret_fields()
    }
}

/// What a target adapter runs, which decides the config type that
/// `ts config push` and `diff` check for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AdapterSupport {
    /// Runs identity providers and presents auction client certificates:
    /// [`CheckedAppConfig`].
    ProvidersAndMtls,
    /// Runs identity providers but presents no client certificates:
    /// [`NoMtlsAppConfig`].
    ProvidersOnly,
    /// Presents auction client certificates without running identity providers.
    /// Uses [`MtlsOnlyAppConfig`].
    MtlsOnly,
    /// Runs neither: [`ProviderlessAppConfig`].
    Neither,
}

/// What the named target adapter runs.
pub(crate) fn adapter_support(adapter: &str) -> AdapterSupport {
    match adapter.to_ascii_lowercase().as_str() {
        "fastly" => AdapterSupport::ProvidersAndMtls,
        "axum" => AdapterSupport::ProvidersOnly,
        "cloudflare" => AdapterSupport::MtlsOnly,
        _ => AdapterSupport::Neither,
    }
}

/// [`CheckedAppConfig`] for a target adapter that cannot present client
/// certificates: validation also rejects every auction provider that sets
/// `mtls`, so `ts config push` and `diff` fail before deploying a config the
/// adapter would refuse.
#[derive(Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct NoMtlsAppConfig(CheckedAppConfig);

// A plan that fails to compile is already reported by the core checks.
fn validate_no_mtls(settings: &Settings, errors: &mut ValidationErrors) {
    if let Ok(plan) = compile_auction_plan(settings)
        && let Err(report) = reject_auction_mtls(&plan, "target")
    {
        let mut error = ValidationError::new("trusted_server_adapter_auction_mtls");
        error.message = Some(Cow::Owned(report.current_context().to_string()));
        errors.add(AUCTION_MTLS_VALIDATION_FIELD, error);
    }
}

impl Validate for NoMtlsAppConfig {
    fn validate(&self) -> Result<(), ValidationErrors> {
        let mut errors = self.0.validate().err().unwrap_or_default();
        validate_no_mtls(self.0.settings(), &mut errors);
        if errors.errors().is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

impl AppConfigMeta for NoMtlsAppConfig {
    fn secret_fields() -> Vec<SecretField> {
        CheckedAppConfig::secret_fields()
    }
}

/// Config for an adapter without EC identity providers.
///
/// Validation always rejects enabled EC identity providers. When `MTLS` is
/// `false`, validation also rejects auction providers that set `mtls = true`.
/// When `MTLS` is `true`, those providers still have to meet the core
/// HTTPS requirement. Both `ts config push` and `ts config diff` use these checks.
#[derive(Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct ProviderlessAppConfig<const MTLS: bool = false>(CheckedAppConfig);

pub(crate) type MtlsOnlyAppConfig = ProviderlessAppConfig<true>;

impl<const MTLS: bool> Validate for ProviderlessAppConfig<MTLS> {
    fn validate(&self) -> Result<(), ValidationErrors> {
        let mut errors = self.0.validate().err().unwrap_or_default();
        if !MTLS {
            validate_no_mtls(self.0.settings(), &mut errors);
        }
        if let Err(report) = reject_enabled_providers(&self.0.settings().ec, "target") {
            let mut error = ValidationError::new("trusted_server_adapter_providers");
            error.message = Some(Cow::Owned(report.current_context().to_string()));
            errors.add(PROVIDER_VALIDATION_FIELD, error);
        }
        if errors.errors().is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

impl<const MTLS: bool> AppConfigMeta for ProviderlessAppConfig<MTLS> {
    fn secret_fields() -> Vec<SecretField> {
        CheckedAppConfig::secret_fields()
    }
}

/// Joins the report's context with every printable attachment and underlying
/// error, which name the failing provider and setting (for example the
/// settings parser's `unknown field` error).
fn provider_error_message(report: &Report<ProviderConfigError>) -> String {
    let mut details: Vec<String> = Vec::new();
    for frame in report.frames() {
        let detail = match frame.kind() {
            FrameKind::Attachment(AttachmentKind::Printable(printable)) => printable.to_string(),
            FrameKind::Context(context) if !frame.is::<ProviderConfigError>() => {
                context.to_string()
            }
            _ => continue,
        };
        if !details.contains(&detail) {
            details.push(detail);
        }
    }
    if details.is_empty() {
        report.current_context().to_string()
    } else {
        format!("{}: {}", report.current_context(), details.join("; "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE_CONFIG: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../trusted-server.example.toml"
    ));

    /// `LiveRamp` settings for a complete hashed-email envelope lookup.
    const LIVERAMP_LOOKUP: &str =
        "placement_id = 14\nhashed_email = { enabled = true, path = \".liveramp\" }";

    /// The hashed-email endpoint that a `LiveRamp` lookup needs.
    const HASHED_EMAIL_ENDPOINT: &str =
        "[ec.hashed_email]\nendpoint = \"https://www.example.com/api/user/status\"";

    /// A config with a `LiveRamp` provider and the hashed-email endpoint.
    fn with_liveramp(settings: &str) -> CheckedAppConfig {
        with_liveramp_and(settings, HASHED_EMAIL_ENDPOINT)
    }

    fn with_liveramp_and(settings: &str, extra: &str) -> CheckedAppConfig {
        toml::from_str(&liveramp_config(settings, extra)).expect("should parse app config")
    }

    fn liveramp_config(settings: &str, extra: &str) -> String {
        format!(
            "{EXAMPLE_CONFIG}\n\
             [[ec.partners]]\n\
             name = \"liveramp\"\n\
             source_domain = \"liveramp.example.com\"\n\
             bidstream_enabled = true\n\
             \n\
             [[ec.identity_providers]]\n\
             id = \"liveramp\"\n\
             kind = \"liveramp\"\n\
             endpoint = \"https://envelope.example.com/api/identity/v2/envelope\"\n\
             allowed_domains = [\"envelope.example.com\"]\n\
             sources = [\"liveramp.example.com\"]\n\
             [ec.identity_providers.settings]\n\
             {settings}\n\
             {extra}\n"
        )
    }

    /// The identity-provider validation message, when there is one.
    ///
    /// The example config fails unrelated core checks (placeholder publisher
    /// values, unresolved secrets), so tests look only at this field.
    fn provider_error(config: &CheckedAppConfig) -> Option<String> {
        let errors = config.validate().err()?;
        errors
            .field_errors()
            .get(PROVIDER_VALIDATION_FIELD)
            .and_then(|errors| errors.first())
            .and_then(|error| error.message.as_deref())
            .map(str::to_owned)
    }

    fn adapter_error(config: &ProviderlessAppConfig) -> Option<String> {
        let errors = config.validate().err()?;
        errors
            .field_errors()
            .get(PROVIDER_VALIDATION_FIELD)
            .and_then(|errors| errors.first())
            .and_then(|error| error.message.as_deref())
            .map(str::to_owned)
    }

    /// The example config with one auction provider that sets `mtls`.
    fn with_mtls_auction_provider() -> String {
        format!(
            "{EXAMPLE_CONFIG}\n\
             [auction.providers.example-mtls]\n\
             protocol = \"openrtb-2.6\"\n\
             endpoint = \"https://pbs.example.com/openrtb2/auction\"\n\
             routing = \"all_eligible\"\n\
             mtls = true\n"
        )
    }

    /// Validates `config` with the type that `ts config push` and `diff`
    /// check for `adapter` in `run.rs`.
    fn target_errors(adapter: &str, config: &str) -> Option<ValidationErrors> {
        match adapter_support(adapter) {
            AdapterSupport::ProvidersAndMtls => validate_as::<CheckedAppConfig>(config),
            AdapterSupport::ProvidersOnly => validate_as::<NoMtlsAppConfig>(config),
            AdapterSupport::MtlsOnly => validate_as::<MtlsOnlyAppConfig>(config),
            AdapterSupport::Neither => validate_as::<ProviderlessAppConfig>(config),
        }
    }

    fn validate_as<T: Validate + serde::de::DeserializeOwned>(
        config: &str,
    ) -> Option<ValidationErrors> {
        toml::from_str::<T>(config)
            .expect("should parse app config")
            .validate()
            .err()
    }

    /// The first validation message under `field`, when there is one.
    fn field_message(errors: Option<&ValidationErrors>, field: &str) -> Option<String> {
        errors?
            .field_errors()
            .get(field)
            .and_then(|errors| errors.first())
            .and_then(|error| error.message.as_deref())
            .map(str::to_owned)
    }

    #[test]
    fn adapter_support_follows_the_target_adapter() {
        for (adapter, expected) in [
            ("fastly", AdapterSupport::ProvidersAndMtls),
            ("axum", AdapterSupport::ProvidersOnly),
            ("cloudflare", AdapterSupport::MtlsOnly),
            ("spin", AdapterSupport::Neither),
        ] {
            assert_eq!(
                adapter_support(adapter),
                expected,
                "should map the {adapter} adapter"
            );
        }
    }

    #[test]
    fn axum_target_rejects_an_mtls_auction_provider() {
        let errors = target_errors("axum", &with_mtls_auction_provider());

        let message = field_message(errors.as_ref(), AUCTION_MTLS_VALIDATION_FIELD)
            .expect("should reject the mtls provider for axum");

        assert!(
            message.contains("example-mtls")
                && message.contains("target adapter cannot present client certificates"),
            "should name the mtls provider, got: {message}"
        );
    }

    #[test]
    fn axum_target_accepts_an_enabled_provider() {
        let errors = target_errors(
            "axum",
            &liveramp_config(LIVERAMP_LOOKUP, HASHED_EMAIL_ENDPOINT),
        );

        assert_eq!(
            field_message(errors.as_ref(), PROVIDER_VALIDATION_FIELD),
            None,
            "should leave the provider to the Axum adapter"
        );
    }

    #[test]
    fn fastly_target_accepts_an_mtls_auction_provider() {
        let errors = target_errors("fastly", &with_mtls_auction_provider());

        assert_eq!(
            field_message(errors.as_ref(), AUCTION_MTLS_VALIDATION_FIELD),
            None,
            "should leave mtls to the Fastly adapter"
        );
        assert_eq!(
            field_message(errors.as_ref(), PROVIDER_VALIDATION_FIELD),
            None,
            "should report no identity-provider error"
        );
    }

    #[test]
    fn cloudflare_target_accepts_https_mtls() {
        let errors = target_errors("cloudflare", &with_mtls_auction_provider());

        assert_eq!(
            field_message(errors.as_ref(), AUCTION_MTLS_VALIDATION_FIELD),
            None,
            "should allow auction mTLS on Cloudflare"
        );
    }

    #[test]
    fn cloudflare_and_spin_reject_identity_providers_and_spin_rejects_mtls() {
        for adapter in ["cloudflare", "spin"] {
            let mtls_errors = target_errors(adapter, &with_mtls_auction_provider());
            let provider_errors = target_errors(
                adapter,
                &liveramp_config(LIVERAMP_LOOKUP, HASHED_EMAIL_ENDPOINT),
            );

            let mtls_message = field_message(mtls_errors.as_ref(), AUCTION_MTLS_VALIDATION_FIELD);
            let provider_message =
                field_message(provider_errors.as_ref(), PROVIDER_VALIDATION_FIELD)
                    .unwrap_or_else(|| panic!("should reject the enabled provider for {adapter}"));

            if adapter == "spin" {
                assert!(
                    mtls_message.is_some_and(|message| message.contains("example-mtls")
                        && message.contains("target adapter cannot present client certificates")),
                    "should name the mTLS provider rejected by Spin"
                );
            }
            assert!(
                provider_message.contains("liveramp")
                    && provider_message.contains("does not run identity providers"),
                "should name the enabled provider for {adapter}, got: {provider_message}"
            );
        }
    }

    #[test]
    fn providerless_config_accepts_the_example_config() {
        let config: ProviderlessAppConfig =
            toml::from_str(EXAMPLE_CONFIG).expect("should parse the example config");

        assert_eq!(
            adapter_error(&config),
            None,
            "should accept a config without enabled providers"
        );
    }

    #[test]
    fn reports_no_provider_error_for_the_example_config() {
        let config: CheckedAppConfig =
            toml::from_str(EXAMPLE_CONFIG).expect("should parse the example config");

        assert_eq!(
            provider_error(&config),
            None,
            "should build the example config's providers"
        );
    }

    #[test]
    fn reports_no_provider_error_for_a_provider_that_builds() {
        let config = with_liveramp(LIVERAMP_LOOKUP);

        assert_eq!(
            provider_error(&config),
            None,
            "should accept a complete liveramp lookup"
        );
    }

    #[test]
    fn rejects_a_provider_that_cannot_be_built_and_keeps_core_errors() {
        let config = with_liveramp("placement_id = 14");

        let message = provider_error(&config).expect("should report the provider error");
        let errors = config.validate().expect_err("should fail validation");

        assert!(
            message.contains("hashed_email"),
            "should name the missing setting, got: {message}"
        );
        assert!(
            errors.errors().contains_key("trusted_server"),
            "should keep the core validation errors"
        );
    }

    #[test]
    fn rejects_hashed_email_without_the_status_endpoint() {
        let config = with_liveramp_and(LIVERAMP_LOOKUP, "");

        let message = provider_error(&config).expect("should report the provider error");

        assert!(
            message.contains("[ec.hashed_email]"),
            "should name the missing endpoint, got: {message}"
        );
    }

    #[test]
    fn names_the_unknown_setting_in_a_provider_settings_typo() {
        let config = with_liveramp(&format!("{LIVERAMP_LOOKUP}\ncookie_nmes = [\"_lr_env\"]"));

        let message = provider_error(&config).expect("should report the provider error");

        assert!(
            message.contains("cookie_nmes"),
            "should name the unknown setting, got: {message}"
        );
    }
}
