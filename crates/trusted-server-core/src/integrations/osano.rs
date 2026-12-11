//! Osano integration for client-side consent mirroring.
//!
//! The Rust side of this integration intentionally only provides explicit
//! enablement for the `tsjs-osano` browser module. Osano consent extraction runs
//! in JavaScript because the relevant CMP APIs (`__uspapi`, `__gpp`, and
//! `__tcfapi`) are browser-only.

use error_stack::Report;
use serde::Deserialize;
use validator::Validate;

use crate::error::TrustedServerError;
use crate::settings::{IntegrationConfig, Settings};

use super::IntegrationRegistration;

const OSANO_INTEGRATION_ID: &str = "osano";

/// Configuration for the Osano consent mirror integration.
#[derive(Debug, Clone, Deserialize, Validate)]
#[serde(deny_unknown_fields)]
pub struct OsanoConfig {
    /// Whether the Osano browser consent mirror is enabled.
    #[serde(default)]
    pub enabled: bool,
}

impl IntegrationConfig for OsanoConfig {
    fn is_enabled(&self) -> bool {
        self.enabled
    }
}

/// Register the Osano JS integration when enabled.
///
/// # Errors
///
/// Returns an error when the Osano integration configuration cannot be parsed or
/// fails validation.
pub fn register(
    settings: &Settings,
) -> Result<Option<IntegrationRegistration>, Report<TrustedServerError>> {
    let Some(_config) = settings.integration_config::<OsanoConfig>(OSANO_INTEGRATION_ID)? else {
        return Ok(None);
    };

    Ok(Some(
        IntegrationRegistration::builder(OSANO_INTEGRATION_ID).build(),
    ))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{OsanoConfig, register};
    use crate::test_support::tests::create_test_settings;

    #[test]
    fn registers_js_only_when_enabled() {
        for (case, enabled) in [("disabled", false), ("enabled", true)] {
            let mut settings = create_test_settings();
            settings
                .integrations
                .insert_config("osano", &json!({"enabled": enabled}))
                .expect("should insert Osano config");
            let registration = register(&settings).expect("should parse Osano config");
            assert_eq!(
                registration.is_some(),
                enabled,
                "{case}: should register only when enabled"
            );
            if let Some(registration) = registration {
                assert_eq!(
                    registration.integration_id, "osano",
                    "{case}: should register Osano"
                );
                assert!(
                    registration.proxies.is_empty(),
                    "{case}: should not add Rust proxy routes"
                );
                assert!(
                    registration.head_injectors.is_empty(),
                    "{case}: should not inject HTML from Rust"
                );
            }
        }
    }

    #[test]
    fn config_rejects_unknown_fields() {
        let mut settings = create_test_settings();
        settings
            .integrations
            .insert_config("osano", &json!({ "enabled": true, "typo": true }))
            .expect("should insert osano config");

        let err = settings
            .integration_config::<OsanoConfig>("osano")
            .expect_err("should reject unknown Osano config fields");
        let error_text = format!("{err:?}");

        assert!(
            error_text.contains("typo") || error_text.contains("unknown field"),
            "error should mention the unknown field: {err:?}"
        );
    }
}
