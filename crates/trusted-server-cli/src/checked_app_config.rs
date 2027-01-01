//! The app-config types that `ts config push`, `validate` and `diff` check.
//!
//! [`TrustedServerAppConfig`] validation lives in core, which cannot build
//! identity providers because the provider crate depends on core. On Fastly
//! and Axum, a provider that fails to build prevents application startup, so
//! [`CheckedAppConfig`] adds [`validate_providers`] to the config checks: a
//! provider-specific setting error then fails the command before deploy.
//!
//! `push` and `diff` name a target adapter, and [`adapter_support`] decides
//! what they check beyond that. Only the Fastly adapter presents client
//! certificates, so for every other adapter [`NoMtlsAppConfig`] also rejects
//! auction providers that set `mtls`. Cloudflare and Spin run no identity
//! providers either, so for them [`ProviderlessAppConfig`] also rejects every
//! enabled provider. Axum serves from an immutable startup snapshot, so for it
//! [`AxumAppConfig`] also applies the snapshot and EC storage rules the
//! adapter checks at startup. `validate` names no adapter and stays adapter-agnostic:
//! it accepts both.

use std::borrow::Cow;
use std::sync::LazyLock;

use edgezero_core::app_config::{AppConfigMeta, SecretField};
use edgezero_core::config_diagnostics::ApprovedDiagnostic;
use error_stack::{AttachmentKind, FrameKind, Report};
use serde::{Deserialize, Serialize};
use trusted_server_core::auction::compile_auction_plan;
use trusted_server_core::auction::plan::reject_auction_mtls;
use trusted_server_core::config::TrustedServerAppConfig;
use trusted_server_core::ec::provider::{ProviderConfigError, reject_enabled_providers};
use trusted_server_core::native_snapshot::{
    NATIVE_SNAPSHOT_DIAGNOSTICS, NATIVE_SNAPSHOT_VALIDATION_FIELD,
    validate_native_snapshot_settings,
};
use trusted_server_core::settings::Settings;
use trusted_server_identity_providers::{partner_tcf_vendor_warnings, validate_providers};
use validator::{Validate, ValidationError, ValidationErrors};

/// Field that identity-provider build errors are reported under.
const PROVIDER_VALIDATION_FIELD: &str = "identity_providers";

/// Field that unsupported auction-provider `mtls` errors are reported under.
const AUCTION_MTLS_VALIDATION_FIELD: &str = "auction_providers";

/// The core diagnostics plus [`NATIVE_SNAPSHOT_DIAGNOSTICS`]. `EdgeZero` prints only
/// approved diagnostics, never a validation error's own message.
static AXUM_DIAGNOSTICS: LazyLock<Vec<ApprovedDiagnostic>> = LazyLock::new(|| {
    let mut diagnostics = NoMtlsAppConfig::validation_diagnostics().to_vec();
    diagnostics.extend(NATIVE_SNAPSHOT_DIAGNOSTICS);
    diagnostics
});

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
        for warning in partner_tcf_vendor_warnings(&self.settings().ec) {
            log::warn!("{warning}");
        }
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
    fn validation_diagnostics() -> &'static [ApprovedDiagnostic] {
        TrustedServerAppConfig::validation_diagnostics()
    }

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
    /// Axum: runs identity providers, presents no client certificates and
    /// serves from an immutable startup snapshot: [`AxumAppConfig`].
    Axum,
    /// Runs neither: [`ProviderlessAppConfig`].
    Neither,
}

/// What the named target adapter runs.
///
/// Fastly runs identity providers and presents auction client certificates.
/// Axum runs the shared identity coordinators but refuses to start with an
/// auction provider that sets `mtls`, a setting its startup snapshot cannot
/// serve, or EC storage its runtime does not support. Cloudflare, Spin and any other adapter
/// refuse to start with an enabled identity provider or with an `mtls`
/// auction provider.
pub(crate) fn adapter_support(adapter: &str) -> AdapterSupport {
    // Match EdgeZero's case-insensitive adapter lookup. A mixed-case target
    // must not bypass its adapter's publication checks.
    match adapter {
        name if name.eq_ignore_ascii_case("fastly") => AdapterSupport::ProvidersAndMtls,
        name if name.eq_ignore_ascii_case("axum") => AdapterSupport::Axum,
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

impl NoMtlsAppConfig {
    fn settings(&self) -> &Settings {
        self.0.settings()
    }
}

impl Validate for NoMtlsAppConfig {
    fn validate(&self) -> Result<(), ValidationErrors> {
        let mut errors = self.0.validate().err().unwrap_or_default();
        // A plan that fails to compile is already reported by the core checks.
        if let Ok(plan) = compile_auction_plan(self.settings())
            && let Err(report) = reject_auction_mtls(&plan, "target")
        {
            let mut error = ValidationError::new("trusted_server_adapter_auction_mtls");
            error.message = Some(Cow::Owned(report.current_context().to_string()));
            errors.add(AUCTION_MTLS_VALIDATION_FIELD, error);
        }
        if errors.errors().is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

impl AppConfigMeta for NoMtlsAppConfig {
    fn validation_diagnostics() -> &'static [ApprovedDiagnostic] {
        TrustedServerAppConfig::validation_diagnostics()
    }

    fn secret_fields() -> Vec<SecretField> {
        CheckedAppConfig::secret_fields()
    }
}

/// [`NoMtlsAppConfig`] for the Axum adapter: validation also applies the
/// snapshot and EC storage rules that Axum checks at startup, so `ts config
/// push` and `diff` fail before deploying a config that would leave the next
/// start answering 503.
///
/// The rules sit in their own wrapper because [`ProviderlessAppConfig`] nests
/// [`NoMtlsAppConfig`], and Cloudflare and Spin must not inherit them.
#[derive(Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct AxumAppConfig(NoMtlsAppConfig);

impl Validate for AxumAppConfig {
    fn validate(&self) -> Result<(), ValidationErrors> {
        let mut errors = self.0.validate().err().unwrap_or_default();
        if let Err(report) = validate_native_snapshot_settings(self.0.settings()) {
            let mut error = ValidationError::new(
                report
                    .downcast_ref::<ApprovedDiagnostic>()
                    .map_or("trusted_server_adapter_native_snapshot", |diagnostic| {
                        diagnostic.code
                    }),
            );
            error.message = Some(Cow::Owned(report.current_context().to_string()));
            errors.add(NATIVE_SNAPSHOT_VALIDATION_FIELD, error);
        }
        if errors.errors().is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

impl AppConfigMeta for AxumAppConfig {
    fn validation_diagnostics() -> &'static [ApprovedDiagnostic] {
        &AXUM_DIAGNOSTICS
    }

    fn secret_fields() -> Vec<SecretField> {
        NoMtlsAppConfig::secret_fields()
    }
}

/// [`NoMtlsAppConfig`] for a target adapter that also runs no identity
/// providers: validation also rejects every enabled provider, so `ts config
/// push` and `diff` fail before deploying a config the adapter would refuse.
#[derive(Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct ProviderlessAppConfig(NoMtlsAppConfig);

impl Validate for ProviderlessAppConfig {
    fn validate(&self) -> Result<(), ValidationErrors> {
        let mut errors = self.0.validate().err().unwrap_or_default();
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

impl AppConfigMeta for ProviderlessAppConfig {
    fn validation_diagnostics() -> &'static [ApprovedDiagnostic] {
        TrustedServerAppConfig::validation_diagnostics()
    }

    fn secret_fields() -> Vec<SecretField> {
        NoMtlsAppConfig::secret_fields()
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
    use edgezero_core::config_diagnostics::ValidationReport;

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
    fn target_errors(adapter: &str, config: &str, case: &str) -> Option<ValidationErrors> {
        match adapter_support(adapter) {
            AdapterSupport::ProvidersAndMtls => validate_as::<CheckedAppConfig>(config, case),
            AdapterSupport::Axum => validate_as::<AxumAppConfig>(config, case),
            AdapterSupport::Neither => validate_as::<ProviderlessAppConfig>(config, case),
        }
    }

    fn validate_as<T: Validate + serde::de::DeserializeOwned>(
        config: &str,
        case: &str,
    ) -> Option<ValidationErrors> {
        toml::from_str::<T>(config)
            .unwrap_or_else(|error| panic!("{case}: should parse app config: {error}"))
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
        let mtls_config = with_mtls_auction_provider();
        let provider_config = liveramp_config(LIVERAMP_LOOKUP, HASHED_EMAIL_ENDPOINT);

        for (adapter, expected) in [
            ("fastly", AdapterSupport::ProvidersAndMtls),
            ("Fastly", AdapterSupport::ProvidersAndMtls),
            ("axum", AdapterSupport::Axum),
            ("Axum", AdapterSupport::Axum),
            ("cloudflare", AdapterSupport::Neither),
            ("spin", AdapterSupport::Neither),
        ] {
            assert_eq!(
                adapter_support(adapter),
                expected,
                "{adapter}: should map adapter support"
            );

            let errors = target_errors(adapter, &mtls_config, &format!("{adapter} mTLS"));
            let mtls_message = field_message(errors.as_ref(), AUCTION_MTLS_VALIDATION_FIELD);
            if expected == AdapterSupport::ProvidersAndMtls {
                assert_eq!(
                    mtls_message, None,
                    "{adapter}: should leave mTLS to the adapter"
                );
                assert_eq!(
                    field_message(errors.as_ref(), PROVIDER_VALIDATION_FIELD),
                    None,
                    "{adapter}: should report no identity-provider error for mTLS input"
                );
            } else {
                let message = mtls_message
                    .unwrap_or_else(|| panic!("{adapter}: should reject the mTLS provider"));
                assert!(
                    message.contains("example-mtls")
                        && message.contains("target adapter cannot present client certificates"),
                    "{adapter}: should name the mTLS provider, got: {message}"
                );
            }

            let errors = target_errors(adapter, &provider_config, &format!("{adapter} LiveRamp"));
            let provider_message = field_message(errors.as_ref(), PROVIDER_VALIDATION_FIELD);
            if expected == AdapterSupport::Neither {
                let message = provider_message
                    .unwrap_or_else(|| panic!("{adapter}: should reject the enabled provider"));
                assert!(
                    message.contains("liveramp")
                        && message.contains("does not run identity providers"),
                    "{adapter}: should name the enabled provider, got: {message}"
                );
            } else {
                assert_eq!(
                    provider_message, None,
                    "{adapter}: should leave the provider to the adapter"
                );
            }
        }
    }

    #[test]
    fn reports_no_provider_error_for_supported_configs() {
        let provider_config = liveramp_config(LIVERAMP_LOOKUP, HASHED_EMAIL_ENDPOINT);
        for (case, adapter, config) in [
            ("providerless example", "spin", EXAMPLE_CONFIG),
            ("checked example", "fastly", EXAMPLE_CONFIG),
            (
                "complete LiveRamp lookup",
                "fastly",
                provider_config.as_str(),
            ),
        ] {
            let errors = target_errors(adapter, config, case);
            assert_eq!(
                field_message(errors.as_ref(), PROVIDER_VALIDATION_FIELD),
                None,
                "{case}: should report no provider error"
            );
        }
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

    /// The example config with its `[ec.storage]` body replaced.
    fn with_ec_storage(storage: &str) -> String {
        let example_storage = "[ec.storage]\nstore = \"trusted_server_kv\"";
        assert!(
            EXAMPLE_CONFIG.contains(example_storage),
            "should find the example's EC storage section"
        );
        EXAMPLE_CONFIG.replace(example_storage, &format!("[ec.storage]\n{storage}"))
    }

    #[test]
    fn axum_rejects_a_fastly_ec_storage_provider_that_other_targets_leave_alone() {
        let config = with_ec_storage("provider = \"fastly\"\nstore = \"ec_store\"");

        let errors = target_errors("axum", &config, "axum fastly storage");
        let message = field_message(errors.as_ref(), NATIVE_SNAPSHOT_VALIDATION_FIELD)
            .expect("should reject Fastly EC storage for Axum");
        assert!(
            message.contains("ec.storage.provider is unsupported"),
            "should name the storage provider, got: {message}"
        );

        for adapter in ["fastly", "cloudflare", "spin"] {
            let errors = target_errors(adapter, &config, adapter);
            assert_eq!(
                field_message(errors.as_ref(), NATIVE_SNAPSHOT_VALIDATION_FIELD),
                None,
                "{adapter}: should not apply the Axum snapshot rules"
            );
        }
    }

    #[test]
    fn axum_rejects_settings_its_startup_snapshot_cannot_serve() {
        let config = format!(
            "{EXAMPLE_CONFIG}\n[request_signing]\nenabled = true\n\
             config_store_id = \"example-config\"\nsecret_store_id = \"example-secrets\"\n"
        );

        let errors = target_errors("axum", &config, "axum signing");
        let message = field_message(errors.as_ref(), NATIVE_SNAPSHOT_VALIDATION_FIELD)
            .expect("should reject request signing for Axum");
        assert!(
            message.contains("request_signing.enabled"),
            "should name the unsupported setting, got: {message}"
        );
        for adapter in ["cloudflare", "spin"] {
            let errors = target_errors(adapter, &config, adapter);
            assert_eq!(
                field_message(errors.as_ref(), NATIVE_SNAPSHOT_VALIDATION_FIELD),
                None,
                "{adapter}: should not apply the Axum snapshot rules"
            );
        }
    }

    #[test]
    fn axum_accepts_records_storage_and_the_provider_less_shorthand() {
        for storage in [
            "provider = \"records\"\nstore = \"trusted_server_kv\"",
            "store = \"ec_store\"",
        ] {
            let config = with_ec_storage(storage);
            let errors = target_errors("axum", &config, storage);
            assert_eq!(
                field_message(errors.as_ref(), NATIVE_SNAPSHOT_VALIDATION_FIELD),
                None,
                "should accept `{storage}` for Axum"
            );
        }
    }

    #[test]
    fn axum_rejects_a_record_store_its_runtime_does_not_declare() {
        let config = with_ec_storage("provider = \"records\"\nstore = \"undeclared-identity\"");

        let errors = target_errors("axum", &config, "axum undeclared records");

        let message = field_message(errors.as_ref(), NATIVE_SNAPSHOT_VALIDATION_FIELD)
            .expect("should reject an undeclared record store for Axum");
        assert!(
            message.contains("ec.storage.store"),
            "should name the storage setting, got: {message}"
        );
    }

    /// The operator message `ts config push` and `diff` print for `T`.
    fn operator_message<T>(config: &str) -> String
    where
        T: Validate + AppConfigMeta + serde::de::DeserializeOwned,
    {
        let errors = validate_as::<T>(config, "diagnostics").expect("should fail validation");
        ValidationReport::from_errors(&errors, T::validation_diagnostics()).operator_message()
    }

    #[test]
    fn axum_rejection_points_at_the_rule_that_failed() {
        let bad_origin = {
            let example_origin = "origin_url = \"https://origin.example.com\"";
            assert!(
                EXAMPLE_CONFIG.contains(example_origin),
                "should find the example's origin URL"
            );
            EXAMPLE_CONFIG.replace(example_origin, "origin_url = \"ftp://origin.example.com\"")
        };
        let signing = format!(
            "{EXAMPLE_CONFIG}\n[request_signing]\nenabled = true\n\
             config_store_id = \"example-config\"\nsecret_store_id = \"example-secrets\"\n"
        );
        let storage = with_ec_storage("provider = \"fastly\"\nstore = \"ec_store\"");
        let settings = [
            "publisher.origin_url",
            "request_signing.enabled",
            "ec.storage",
        ];

        for (config, failed) in [
            (bad_origin, "publisher.origin_url"),
            (signing, "request_signing.enabled"),
            (storage, "ec.storage"),
        ] {
            let message = operator_message::<AxumAppConfig>(&config);
            // Skip the core diagnostics, which the example's placeholders cause.
            let snapshot = message
                .split("; ")
                .find(|part| part.starts_with(NATIVE_SNAPSHOT_VALIDATION_FIELD))
                .unwrap_or_else(|| panic!("{failed}: should explain the rejection: {message}"));
            for setting in settings {
                assert_eq!(
                    snapshot.contains(setting),
                    setting == failed,
                    "{failed}: should name only the failed setting, got: {snapshot}"
                );
            }
        }
    }

    #[test]
    fn every_wrapper_keeps_the_approved_core_diagnostics() {
        for (case, message) in [
            (
                "checked",
                operator_message::<CheckedAppConfig>(EXAMPLE_CONFIG),
            ),
            (
                "no mTLS",
                operator_message::<NoMtlsAppConfig>(EXAMPLE_CONFIG),
            ),
            ("Axum", operator_message::<AxumAppConfig>(EXAMPLE_CONFIG)),
            (
                "providerless",
                operator_message::<ProviderlessAppConfig>(EXAMPLE_CONFIG),
            ),
        ] {
            assert!(
                message.contains("[deploy_placeholder]: Insecure default."),
                "{case}: should explain the placeholder error, got: {message}"
            );
        }
    }
}
