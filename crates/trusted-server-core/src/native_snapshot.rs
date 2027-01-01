//! Settings rules for adapters that serve from an immutable startup snapshot.
//!
//! The native Axum adapter reads its settings once at startup, so it cannot
//! honor settings that need live stores or an EC record store its runtime does
//! not offer. Both the adapter and `ts config push` apply these rules, so a
//! config the adapter would refuse to serve is refused before it is pushed.

use edgezero_core::config_diagnostics::{ApprovedDiagnostic, ValidationPathSegment};
use error_stack::Report;

use crate::ec::storage::{EcRuntime, EcStorageSelection};
use crate::error::TrustedServerError;
use crate::integrations::datadome::{DataDomeConfig, ProtectionMatcherConfig};
use crate::settings::Settings;

/// Logical ID of the only EC record store the native Axum adapter declares.
///
/// The adapter prepares stores before it reads the app config, so an
/// `ec.storage.store` naming any other store can never be bound.
pub const NATIVE_EC_RECORD_STORE_ID: &str = "trusted_server_kv";

/// Field that `ts config push` and `diff` report snapshot rejections under.
pub const NATIVE_SNAPSHOT_VALIDATION_FIELD: &str = "native_snapshot";

const fn snapshot_diagnostic(code: &'static str, explanation: &'static str) -> ApprovedDiagnostic {
    ApprovedDiagnostic {
        path: &[ValidationPathSegment::Field(
            NATIVE_SNAPSHOT_VALIDATION_FIELD,
        )],
        code,
        explanation,
    }
}

const ORIGIN_URL: ApprovedDiagnostic = snapshot_diagnostic(
    "native_snapshot_origin_url",
    "Axum refuses this config at startup. Use an absolute HTTP or HTTPS publisher.origin_url.",
);
const REQUEST_SIGNING: ApprovedDiagnostic = snapshot_diagnostic(
    "native_snapshot_request_signing",
    "Axum refuses this config at startup. Disable request_signing.enabled.",
);
const DATADOME_CIDR_SOURCES: ApprovedDiagnostic = snapshot_diagnostic(
    "native_snapshot_datadome_cidr_sources",
    "Axum refuses this config at startup. Replace DataDome Config Store CIDR sources with inline protection_excluded_ip_cidrs or ip_cidr rules, or disable them.",
);
const EC_STORAGE: ApprovedDiagnostic = snapshot_diagnostic(
    "native_snapshot_ec_storage",
    "Axum refuses this config at startup. Set ec.storage to provider = \"records\" with store = \"trusted_server_kv\", or remove it. Replace the legacy ec.ec_store.",
);

/// One fixed operator explanation for each rule that
/// [`validate_native_snapshot_settings`] applies.
pub const NATIVE_SNAPSHOT_DIAGNOSTICS: [ApprovedDiagnostic; 4] = [
    ORIGIN_URL,
    REQUEST_SIGNING,
    DATADOME_CIDR_SOURCES,
    EC_STORAGE,
];

fn unsupported(message: &str, diagnostic: ApprovedDiagnostic) -> Report<TrustedServerError> {
    Report::new(TrustedServerError::Configuration {
        message: message.to_owned(),
    })
    .attach_opaque(diagnostic)
}

/// Fails when `settings` cannot be served from a native startup snapshot.
///
/// Returns the EC record store to bind, or `None` when the settings leave EC
/// storage off.
///
/// Rejects a publisher origin that is not an absolute HTTP or HTTPS URI,
/// request signing, `DataDome` CIDR sources read from a Config Store at request
/// time, an EC storage provider the native runtime does not support, and a
/// record store other than [`NATIVE_EC_RECORD_STORE_ID`].
///
/// # Errors
///
/// Returns [`TrustedServerError::Configuration`] naming the first setting that
/// the native snapshot cannot serve. The report carries the failed rule's entry
/// from [`NATIVE_SNAPSHOT_DIAGNOSTICS`], except when the `DataDome` settings do
/// not parse, which the integration checks report.
pub fn validate_native_snapshot_settings(
    settings: &Settings,
) -> Result<Option<&'static str>, Report<TrustedServerError>> {
    let origin = settings
        .publisher
        .origin_url
        .parse::<http::Uri>()
        .map_err(|_| {
            unsupported(
                "publisher.origin_url must be an absolute HTTP or HTTPS URI",
                ORIGIN_URL,
            )
        })?;
    if !matches!(origin.scheme_str(), Some("http" | "https")) || origin.authority().is_none() {
        return Err(unsupported(
            "publisher.origin_url must be an absolute HTTP or HTTPS URI",
            ORIGIN_URL,
        ));
    }
    if settings
        .request_signing
        .as_ref()
        .is_some_and(|signing| signing.enabled)
    {
        return Err(unsupported(
            "native snapshots do not support request_signing.enabled; disable signing or add declared jwks_store/signing_keys snapshots with KID and key-pair validation before readiness",
            REQUEST_SIGNING,
        ));
    }
    if let Some(datadome) = settings
        .integrations
        .get_typed::<DataDomeConfig>("datadome")?
        && datadome.enable_protection
        && (!datadome.protection_excluded_ip_cidr_sources.is_empty()
            || datadome.protection_exclusion_rules.iter().any(|rule| {
                rule.enabled && matches!(rule.matcher, ProtectionMatcherConfig::IpCidrSource { .. })
            }))
    {
        return Err(unsupported(
            "native snapshots do not support DataDome dynamic Config Store CIDR sources; use inline protection_excluded_ip_cidrs/ip_cidr rules or disable those sources before starting",
            DATADOME_CIDR_SOURCES,
        ));
    }
    let storage = settings
        .ec
        .resolve_storage(EcRuntime::Native)
        .map_err(|error| error.attach_opaque(EC_STORAGE))?;
    match storage {
        None => Ok(None),
        Some(EcStorageSelection::Records(NATIVE_EC_RECORD_STORE_ID)) => {
            Ok(Some(NATIVE_EC_RECORD_STORE_ID))
        }
        Some(EcStorageSelection::Records(_)) => Err(unsupported(
            &format!(
                "ec.storage.store must be `{NATIVE_EC_RECORD_STORE_ID}`, the only EC record store the native adapter declares"
            ),
            EC_STORAGE,
        )),
        Some(EcStorageSelection::Fastly(_)) => Err(unsupported(
            "Fastly EC storage is unsupported by the native adapter",
            EC_STORAGE,
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(extra: &str) -> Settings {
        Settings::from_toml(&format!(
            r#"
            [[handlers]]
            path = "^/_ts/admin"
            username = "admin"
            password = "fixture-admin-password"
            [publisher]
            domain = "publisher.example.com"
            cookie_domain = ".publisher.example.com"
            origin_url = "https://origin.example.com"
            proxy_secret = "fixture-proxy-secret-32-bytes-minimum"
            [ec]
            passphrase = "fixture-passphrase-32-bytes-minimum"
            {extra}
        "#
        ))
        .expect("should parse snapshot fixture")
    }

    fn diagnostic_code(error: &Report<TrustedServerError>) -> Option<&'static str> {
        error
            .downcast_ref::<ApprovedDiagnostic>()
            .map(|diagnostic| diagnostic.code)
    }

    #[test]
    fn accepts_settings_a_snapshot_can_serve() {
        for (case, extra, expected) in [
            ("no EC storage", "", None),
            (
                "provider-less shorthand",
                "[ec.storage]\nstore = \"trusted_server_kv\"",
                None,
            ),
            (
                "declared record store",
                "[ec.storage]\nprovider = \"records\"\nstore = \"trusted_server_kv\"",
                Some(NATIVE_EC_RECORD_STORE_ID),
            ),
        ] {
            let store = validate_native_snapshot_settings(&settings(extra))
                .unwrap_or_else(|error| panic!("{case}: should accept the config: {error:?}"));
            assert_eq!(store, expected, "{case}: should select the store to bind");
        }
    }

    #[test]
    fn rejects_an_origin_or_signing_a_snapshot_cannot_serve() {
        let mut bad_origin = settings("");
        bad_origin.publisher.origin_url = "ftp://origin.example.com".to_owned();
        let error = validate_native_snapshot_settings(&bad_origin)
            .expect_err("should reject a non-HTTP origin");
        assert!(
            error
                .current_context()
                .to_string()
                .contains("publisher.origin_url"),
            "should name the origin setting, got: {error:?}"
        );
        assert_eq!(
            diagnostic_code(&error),
            Some(ORIGIN_URL.code),
            "should identify the origin rule"
        );

        let mut signing = settings("");
        signing.request_signing = Some(crate::settings::RequestSigning {
            enabled: true,
            config_store_id: "example-config".to_owned(),
            secret_store_id: "example-secrets".to_owned(),
        });
        let error =
            validate_native_snapshot_settings(&signing).expect_err("should reject request signing");
        assert!(
            error
                .current_context()
                .to_string()
                .contains("request_signing.enabled"),
            "should name request signing, got: {error:?}"
        );
        assert_eq!(
            diagnostic_code(&error),
            Some(REQUEST_SIGNING.code),
            "should identify the signing rule"
        );
    }

    #[test]
    fn rejects_what_a_snapshot_cannot_serve() {
        for (case, extra, expected, diagnostic) in [
            (
                "fastly storage",
                "[ec.storage]\nprovider = \"fastly\"\nstore = \"ec_store\"",
                "ec.storage.provider is unsupported",
                EC_STORAGE,
            ),
            (
                "legacy ec_store",
                "ec_store = \"legacy_store\"",
                "Fastly-only",
                EC_STORAGE,
            ),
            (
                "undeclared record store",
                "[ec.storage]\nprovider = \"records\"\nstore = \"undeclared-identity\"",
                "ec.storage.store",
                EC_STORAGE,
            ),
            (
                "DataDome CIDR source",
                "[integrations.datadome]\nenabled = true\nenable_protection = true\n\
                 server_side_key_secret_name = \"fixture-datadome-key\"\n\
                 protection_excluded_ip_cidr_sources = [{ config_store = \"extra-store\", key = \"cidrs\" }]",
                "Config Store CIDR sources",
                DATADOME_CIDR_SOURCES,
            ),
        ] {
            let error = validate_native_snapshot_settings(&settings(extra))
                .expect_err("should reject the setting");
            assert!(
                error.current_context().to_string().contains(expected),
                "{case}: should name the problem, got: {error:?}"
            );
            assert_eq!(
                diagnostic_code(&error),
                Some(diagnostic.code),
                "{case}: should identify the failed rule"
            );
        }
    }
}
