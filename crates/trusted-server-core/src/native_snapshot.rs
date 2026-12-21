//! Settings rules for adapters that serve from an immutable startup snapshot.
//!
//! The native Axum adapter reads its settings once at startup, so it cannot
//! honor settings that need live stores or an EC record store its runtime does
//! not offer. Both the adapter and `ts config push` apply these rules, so a
//! config the adapter would refuse to serve is refused before it is pushed.

use error_stack::Report;

use crate::ec::storage::EcRuntime;
use crate::error::TrustedServerError;
use crate::integrations::datadome::{DataDomeConfig, ProtectionMatcherConfig};
use crate::settings::Settings;

fn unsupported(message: &str) -> Report<TrustedServerError> {
    Report::new(TrustedServerError::Configuration {
        message: message.to_owned(),
    })
}

/// Fails when `settings` cannot be served from a native startup snapshot.
///
/// Rejects a publisher origin that is not an absolute HTTP or HTTPS URI,
/// request signing, `DataDome` CIDR sources read from a Config Store at request
/// time, and an EC storage selection the native runtime does not support.
///
/// # Errors
///
/// Returns [`TrustedServerError::Configuration`] naming the first setting that
/// the native snapshot cannot serve.
pub fn validate_native_snapshot_settings(
    settings: &Settings,
) -> Result<(), Report<TrustedServerError>> {
    let origin = settings
        .publisher
        .origin_url
        .parse::<http::Uri>()
        .map_err(|_| unsupported("publisher.origin_url must be an absolute HTTP or HTTPS URI"))?;
    if !matches!(origin.scheme_str(), Some("http" | "https")) || origin.authority().is_none() {
        return Err(unsupported(
            "publisher.origin_url must be an absolute HTTP or HTTPS URI",
        ));
    }
    if settings
        .request_signing
        .as_ref()
        .is_some_and(|signing| signing.enabled)
    {
        return Err(unsupported(
            "native snapshots do not support request_signing.enabled; disable signing or add declared jwks_store/signing_keys snapshots with KID and key-pair validation before readiness",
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
        ));
    }
    settings.ec.resolve_storage(EcRuntime::Native)?;
    Ok(())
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

    #[test]
    fn accepts_settings_a_snapshot_can_serve() {
        validate_native_snapshot_settings(&settings("")).expect("should accept a plain config");
        validate_native_snapshot_settings(&settings(
            "[ec.storage]\nprovider = \"records\"\nstore = \"ec_records\"",
        ))
        .expect("should accept records storage");
    }

    #[test]
    fn rejects_an_origin_signing_or_cidr_source_a_snapshot_cannot_serve() {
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
    }

    #[test]
    fn rejects_what_a_snapshot_cannot_serve() {
        for (case, extra, expected) in [
            (
                "fastly storage",
                "[ec.storage]\nprovider = \"fastly\"\nstore = \"ec_store\"",
                "ec.storage.provider is unsupported",
            ),
            (
                "legacy ec_store",
                "ec_store = \"legacy_store\"",
                "Fastly-only",
            ),
        ] {
            let error = validate_native_snapshot_settings(&settings(extra))
                .expect_err("should reject the setting");
            assert!(
                error.current_context().to_string().contains(expected),
                "{case}: should name the problem, got: {error:?}"
            );
        }
    }
}
