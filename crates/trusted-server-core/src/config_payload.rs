//! Runtime helpers for Trusted Server blob app-config payloads.
//!
//! The `ts` CLI delegates blob construction and config-store writes to
//! `EdgeZero`'s typed config push path. Runtime loading only needs to verify the
//! stored [`edgezero_core::blob_envelope::BlobEnvelope`] and reconstruct
//! [`Settings`] from its data value.

use std::collections::{BTreeMap, BTreeSet};

use edgezero_core::blob_envelope::BlobEnvelope;
use error_stack::Report;

use crate::config::TrustedServerAppConfig;
use crate::error::TrustedServerError;
use crate::platform::{PlatformSecretStore, StoreName};
use crate::secret_resolution::{
    resolve_secret_references, secret_reference_keys, secret_reference_paths,
};
use crate::settings::Settings;

/// Canonical logical secret store used by Trusted Server app-config secrets.
pub const DEFAULT_SECRET_STORE_ID: &str = "trusted_server_secrets";

/// Default logical config-store id, from `[stores.config].default` in `edgezero.toml`.
///
/// Derived at build time so every adapter uses the repository manifest's default.
pub const DEFAULT_CONFIG_STORE_ID: &str = env!("TRUSTED_SERVER_DEFAULT_CONFIG_STORE_ID");

/// Default config-store key containing the Trusted Server app-config blob.
///
/// Intentionally matches the logical store ID: an ordinary `ts config push`
/// writes there unless `--key` selects another key. This constant does not apply
/// runtime overrides; use [`crate::settings_data::config_key`] with the adapter's
/// runtime configuration, or [`crate::settings_data::default_config_key`] for
/// process-environment overrides.
pub const CONFIG_BLOB_KEY: &str = DEFAULT_CONFIG_STORE_ID;

/// Reconstruct runtime [`Settings`] from a serialized config blob envelope.
///
/// Secret references are resolved after envelope verification and before
/// deserialization. The envelope data itself is never mutated or rewritten.
///
/// # Errors
///
/// Returns [`TrustedServerError::Configuration`] when the envelope cannot be
/// parsed, fails integrity verification, secret resolution fails, or resolved
/// settings are invalid.
pub fn settings_from_config_blob(
    envelope_json: &str,
    secret_store: &dyn PlatformSecretStore,
    default_secret_store_name: &StoreName,
) -> Result<Settings, Report<TrustedServerError>> {
    VerifiedConfigBlob::parse(envelope_json)?.into_settings(secret_store, default_secret_store_name)
}

/// Verified app-config with inactive secret references removed.
///
/// Native startup can collect required keys before awaiting providers. Remove
/// this bridge when platform config and secret consumers become asynchronous.
pub struct VerifiedConfigBlob {
    data: serde_json::Value,
}

impl VerifiedConfigBlob {
    /// Verify an envelope and remove references belonging to inactive features.
    ///
    /// # Errors
    /// Returns a configuration error for malformed or tampered envelopes.
    pub fn parse(envelope_json: &str) -> Result<Self, Report<TrustedServerError>> {
        let envelope: BlobEnvelope = serde_json::from_str(envelope_json).map_err(|error| {
            Report::new(TrustedServerError::Configuration {
                message: "failed to parse Trusted Server app-config blob envelope".to_string(),
            })
            .attach(error.to_string())
        })?;
        envelope.verify().map_err(|error| {
            Report::new(TrustedServerError::Configuration {
                message: "Trusted Server app-config blob failed integrity verification".to_string(),
            })
            .attach(error.to_string())
        })?;

        let mut data = envelope.into_data();
        remove_inactive_secret_references(&mut data);
        Ok(Self { data })
    }

    /// Return the distinct required secret keys without consulting a provider.
    ///
    /// # Errors
    /// Returns a configuration error for malformed secret paths or references.
    pub fn required_secret_keys(&self) -> Result<BTreeSet<String>, Report<TrustedServerError>> {
        secret_reference_keys::<TrustedServerAppConfig>(&self.data)
    }

    /// Return each required secret key with the config field paths that use it.
    ///
    /// Name the paths, not the keys, in diagnostics: see
    /// [`secret_reference_paths`].
    ///
    /// # Errors
    /// Returns a configuration error for malformed secret paths or references.
    ///
    /// # Examples
    ///
    /// Inspect field paths without logging reference keys or resolved values.
    ///
    /// ```
    /// use edgezero_core::blob_envelope::BlobEnvelope;
    /// use trusted_server_core::config_payload::VerifiedConfigBlob;
    /// use trusted_server_core::redacted::Redacted;
    /// use trusted_server_core::settings::Settings;
    ///
    /// let mut settings = Settings::default();
    /// settings.publisher.proxy_secret = Redacted::new("example-proxy-reference".to_owned());
    /// settings.ec.passphrase = Redacted::new("example-cookie-reference".to_owned());
    /// for handler in &mut settings.handlers {
    ///     handler.password = Redacted::new("example-handler-reference".to_owned());
    /// }
    /// let envelope = BlobEnvelope::new(
    ///     serde_json::to_value(settings).expect("should serialize fictional references"),
    ///     "2026-01-01T00:00:00Z".to_owned(),
    /// );
    /// let encoded = serde_json::to_string(&envelope).expect("should encode the envelope");
    /// let blob = VerifiedConfigBlob::parse(&encoded).expect("should verify the envelope");
    /// let references = blob.required_secret_references().expect("should collect field paths");
    /// assert!(references.values().flatten().any(|path| path == "publisher.proxy_secret"));
    /// ```
    pub fn required_secret_references(
        &self,
    ) -> Result<BTreeMap<String, BTreeSet<String>>, Report<TrustedServerError>> {
        secret_reference_paths::<TrustedServerAppConfig>(&self.data)
    }

    /// Enforce finite JSON structure limits before traversing secret metadata.
    ///
    /// # Errors
    /// Returns a configuration error when depth or node count exceeds the limits.
    pub fn check_structure(
        &self,
        max_depth: u32,
        max_nodes: u32,
    ) -> Result<(), Report<TrustedServerError>> {
        let mut pending = vec![(&self.data, 1_u32)];
        let mut nodes = 0_u32;
        while let Some((value, depth)) = pending.pop() {
            nodes = nodes.saturating_add(1);
            if depth > max_depth || nodes > max_nodes {
                return Err(Report::new(TrustedServerError::Configuration {
                    message: "Trusted Server app-config exceeds JSON structure limits".to_owned(),
                }));
            }
            match value {
                serde_json::Value::Array(items) => {
                    pending.extend(items.iter().map(|item| (item, depth + 1)))
                }
                serde_json::Value::Object(items) => {
                    pending.extend(items.values().map(|item| (item, depth + 1)))
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Resolve references from a finite store and validate runtime settings.
    ///
    /// # Errors
    /// Returns a configuration error for missing secrets or invalid resolved settings.
    pub fn into_settings(
        mut self,
        secret_store: &dyn PlatformSecretStore,
        default_secret_store_name: &StoreName,
    ) -> Result<Settings, Report<TrustedServerError>> {
        resolve_secret_references::<TrustedServerAppConfig>(
            &mut self.data,
            secret_store,
            default_secret_store_name,
        )?;
        let settings = Settings::from_json_value(self.data)?;
        crate::config::validate_settings_for_runtime(&settings)?;
        Ok(settings)
    }
}

fn remove_inactive_secret_references(data: &mut serde_json::Value) {
    if data
        .pointer("/tinybird/enabled")
        .and_then(serde_json::Value::as_bool)
        != Some(true)
        && let Some(tinybird) = data
            .get_mut("tinybird")
            .and_then(serde_json::Value::as_object_mut)
    {
        tinybird.remove("auction_token_secret");
        tinybird.remove("access_token_secret");
    }

    if let Some(partners) = data
        .pointer_mut("/ec/partners")
        .and_then(serde_json::Value::as_array_mut)
    {
        for partner in partners {
            let Some(partner) = partner.as_object_mut() else {
                continue;
            };
            if !json_bool_or_string_is_true(partner.get("pull_sync_enabled")) {
                partner.remove("ts_pull_token");
            }
        }
    }

    if let Some(providers) = data
        .pointer_mut("/ec/identity_providers")
        .and_then(serde_json::Value::as_array_mut)
    {
        for provider in providers {
            let Some(provider) = provider.as_object_mut() else {
                continue;
            };
            // `enabled` defaults to true, so only an explicit false disables.
            let disabled = provider
                .get("enabled")
                .is_some_and(|enabled| !json_bool_or_string_is_true(Some(enabled)));
            if disabled
                && let Some(secrets) = provider
                    .get_mut("secrets")
                    .and_then(serde_json::Value::as_object_mut)
            {
                secrets.remove("token");
            }
        }
    }

    let Some(datadome) = data
        .pointer_mut("/integrations/datadome")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return;
    };
    let integration_enabled =
        datadome.get("enabled").and_then(serde_json::Value::as_bool) == Some(true);
    let protection_enabled = integration_enabled
        && datadome
            .get("enable_protection")
            .and_then(serde_json::Value::as_bool)
            == Some(true);
    if !protection_enabled {
        datadome.remove("server_side_key_secret_name");
    }

    let bypass_enabled = protection_enabled
        && datadome
            .get("protection_test_bypass")
            .and_then(serde_json::Value::as_object)
            .and_then(|bypass| bypass.get("enabled"))
            .and_then(serde_json::Value::as_bool)
            == Some(true);
    if !bypass_enabled
        && let Some(bypass) = datadome
            .get_mut("protection_test_bypass")
            .and_then(serde_json::Value::as_object_mut)
    {
        bypass.remove("credential_secret_name");
    }
}

fn json_bool_or_string_is_true(value: Option<&serde_json::Value>) -> bool {
    matches!(value, Some(serde_json::Value::Bool(true)))
        || matches!(value, Some(serde_json::Value::String(value)) if value == "true")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integrations::didomi::DidomiIntegrationConfig;
    use crate::platform::{PlatformError, StoreId};
    use crate::redacted::Redacted;
    use crate::settings::{
        AssetOriginAuth, EcPartner, ProxyAssetRoute, S3SigV4AuthConfig, TrustedClientIpConfig,
    };
    use crate::test_support::tests::crate_test_settings_str;

    fn test_settings() -> Settings {
        let mut settings =
            Settings::from_toml(&crate_test_settings_str()).expect("should parse test settings");
        settings.proxy.allowed_domains = vec!["*.example".to_owned(), "*.example.com".to_owned()];
        settings
    }

    #[test]
    fn execution_selection_blob_preserves_remote_and_refuses_internal() {
        for execution in ["remote", "auctioneer"] {
            let mut data =
                serde_json::to_value(test_settings()).expect("should serialize test settings");
            data["auction"]["providers"] = serde_json::json!({"pbs-main": {
                "execution": execution, "protocol": "openrtb-2.6",
                "profile": "prebid-server", "endpoint": "https://prebid.example.com/auction"
            }});
            let envelope = BlobEnvelope::new(data, "2026-01-01T00:00:00Z".to_owned());
            let encoded = serde_json::to_string(&envelope)
                .expect("should encode an integrity-valid envelope");
            let result = settings_from_config_blob(
                &encoded,
                &EchoSecretStore,
                &StoreName::from("ts_secrets"),
            );
            if execution == "remote" {
                let settings =
                    result.expect("should load explicit remote execution from a verified blob");
                let serialized = serde_json::to_value(settings).expect("should serialize settings");
                assert!(
                    serialized["auction"]["providers"]["pbs-main"]
                        .get("execution")
                        .is_none(),
                    "should normalize remote execution through the real blob extraction path"
                );
            } else {
                let error = result
                    .expect_err("should reject unavailable internal execution in a verified blob");
                assert!(
                    format!("{error:?}").contains("AuctioneerUnavailable"),
                    "should preserve the engine-unavailable diagnostic through blob extraction: {error:?}"
                );
            }
        }
    }

    #[cfg(feature = "auctioneer")]
    #[derive(Default)]
    struct AuctioneerSecretSpy(std::sync::Mutex<Vec<String>>);

    #[cfg(feature = "auctioneer")]
    #[async_trait::async_trait(?Send)]
    impl PlatformSecretStore for AuctioneerSecretSpy {
        fn get_bytes(
            &self,
            store: &StoreName,
            key: &str,
        ) -> Result<Vec<u8>, Report<PlatformError>> {
            self.0
                .lock()
                .expect("should lock secret reads")
                .push(key.to_owned());
            EchoSecretStore.get_bytes(store, key)
        }

        async fn create(
            &self,
            store: &StoreId,
            name: &str,
            value: &str,
        ) -> Result<(), Report<PlatformError>> {
            EchoSecretStore.create(store, name, value).await
        }

        async fn delete(&self, store: &StoreId, name: &str) -> Result<(), Report<PlatformError>> {
            EchoSecretStore.delete(store, name).await
        }
    }

    #[cfg(feature = "auctioneer")]
    #[test]
    fn auctioneer_config_blob_keeps_bidder_credentials_deferred() {
        let mut original = test_settings();
        original.publisher.proxy_secret = Redacted::new("unit-test-proxy-secret".to_owned());
        let mut data = serde_json::to_value(&original).expect("should encode host settings");
        data["auctioneer"] = serde_json::json!({
            "schema_version": 1,
            "bidders": {"example-bidder": {
                "implementation": "rubicon",
                "settings": {"region": "na", "credentials_secret": "example-auctioneer-credential"}
            }}
        });
        let envelope = BlobEnvelope::new(data, "2026-01-01T00:00:00Z".to_owned());
        let encoded =
            serde_json::to_string(&envelope).expect("should encode integrity-valid envelope");
        let store = AuctioneerSecretSpy::default();
        let settings = settings_from_config_blob(&encoded, &store, &StoreName::from("ts_secrets"))
            .expect("should load staged policy through the real blob path");
        let reads = store.0.lock().expect("should inspect secret reads");
        assert!(
            reads.iter().any(|key| key == "unit-test-proxy-secret"),
            "should exercise the eager host secret resolver as a positive control"
        );
        assert!(
            !reads
                .iter()
                .any(|key| key == "example-auctioneer-credential"),
            "should keep bidder credentials out of eager resolution"
        );
        let reconstructed =
            serde_json::to_value(settings).expect("should serialize reconstructed policy");
        assert_eq!(
            reconstructed["auctioneer"]["bidders"]["example-bidder"]["settings"]["credentials_secret"],
            "example-auctioneer-credential",
            "should preserve the deferred reference in shared settings"
        );
    }

    struct EchoSecretStore;

    #[async_trait::async_trait(?Send)]
    impl PlatformSecretStore for EchoSecretStore {
        fn get_bytes(
            &self,
            _store_name: &StoreName,
            key: &str,
        ) -> Result<Vec<u8>, Report<PlatformError>> {
            let value = match key {
                "placeholder_proxy" => "change-me-proxy-secret",
                "unit-test-proxy-secret" => "unit-test-proxy-secret-32-bytes-ok",
                _ => key,
            };
            Ok(value.as_bytes().to_vec())
        }

        async fn create(
            &self,
            _store_id: &StoreId,
            _name: &str,
            _value: &str,
        ) -> Result<(), Report<PlatformError>> {
            Ok(())
        }

        async fn delete(
            &self,
            _store_id: &StoreId,
            _name: &str,
        ) -> Result<(), Report<PlatformError>> {
            Ok(())
        }
    }

    struct UnifiedSecretStore;

    #[async_trait::async_trait(?Send)]
    impl PlatformSecretStore for UnifiedSecretStore {
        fn get_bytes(
            &self,
            store_name: &StoreName,
            key: &str,
        ) -> Result<Vec<u8>, Report<PlatformError>> {
            if store_name.as_ref() != "ts_secrets" || key.starts_with("unused-") {
                return Err(Report::new(PlatformError::SecretStore));
            }
            let value = match key {
                "unit-test-proxy-secret" => "unit-test-proxy-secret-32-bytes-ok",
                "tinybird-token-key" => "resolved-tinybird-token",
                "datadome-server-key" => "resolved-datadome-server-key",
                "datadome-bypass-key" => "resolved-datadome-bypass-credential-32-bytes",
                "access_key_id" | "s3-access-key" => "AKIAIOSFODNN7EXAMPLE",
                "secret_access_key" | "s3-secret-key" => "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
                "s3-session-key" => "resolved-session-token",
                "partner-api-token-key" => "resolved-partner-api-token-32-bytes-ok",
                "partner-pull-token-key" => "resolved-partner-pull-token-32-bytes-ok",
                "provider-token-key" => "resolved-provider-token",
                "trusted-client-ip-key" => "resolved-trusted-client-ip-secret-32-bytes",
                "trusted-forwarder-key" => "resolved-trusted-forwarder-secret-32-bytes",
                _ => key,
            };
            Ok(value.as_bytes().to_vec())
        }

        async fn create(
            &self,
            _store_id: &StoreId,
            _name: &str,
            _value: &str,
        ) -> Result<(), Report<PlatformError>> {
            Ok(())
        }

        async fn delete(
            &self,
            _store_id: &StoreId,
            _name: &str,
        ) -> Result<(), Report<PlatformError>> {
            Ok(())
        }
    }

    fn partner_with_pull_sync(enabled: bool, token_key: &str) -> EcPartner {
        let mut value = serde_json::json!({
            "name": "Example Partner",
            "source_domain": "partner.example.com",
            "api_token": "partner-api-token-key",
            "pull_sync_enabled": enabled,
            "ts_pull_token": token_key,
        });
        if enabled {
            value["pull_sync_url"] =
                serde_json::Value::String("https://partner.example.com/sync".to_string());
            value["pull_sync_allowed_domains"] = serde_json::json!(["partner.example.com"]);
        }
        serde_json::from_value(value).expect("should build pull-sync partner")
    }

    fn envelope_json(settings: &Settings) -> String {
        let data = serde_json::to_value(settings).expect("should serialize settings to JSON");
        let envelope = BlobEnvelope::new(data, "2026-01-01T00:00:00Z".to_string());
        serde_json::to_string(&envelope).expect("should serialize envelope")
    }

    fn load_settings(envelope_json: &str) -> Result<Settings, Report<TrustedServerError>> {
        settings_from_config_blob(
            envelope_json,
            &EchoSecretStore,
            &StoreName::from("trusted_server_secrets"),
        )
    }

    fn settings_with_browser_bidder_overlap(auction_enabled: bool) -> Settings {
        let mut settings = test_settings();
        settings.proxy.allowed_domains = vec!["*.example".to_string()];
        settings.auction.enabled = auction_enabled;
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
            .integration_config::<crate::integrations::prebid::PrebidIntegrationConfig>("prebid")
            .expect("should parse Prebid config")
            .expect("should have enabled Prebid config");
        prebid.client_side_bidders = vec!["exampleBidder".to_string()];
        settings
            .integrations
            .insert_config("prebid", &prebid)
            .expect("should replace Prebid config");
        settings
    }

    #[test]
    fn payload_round_trips_through_blob_envelope() {
        let original = test_settings();
        let reconstructed =
            load_settings(&envelope_json(&original)).expect("should reconstruct settings");

        assert_eq!(
            reconstructed.publisher.domain, original.publisher.domain,
            "should preserve publisher domain"
        );
        assert_eq!(
            reconstructed.ec.pull_sync_concurrency, original.ec.pull_sync_concurrency,
            "should preserve numeric fields"
        );
        assert_eq!(
            reconstructed.handlers.len(),
            original.handlers.len(),
            "should preserve arrays"
        );
    }

    #[test]
    fn legacy_blob_without_public_origin_uses_domain_fallback() {
        let mut original = test_settings();
        original.publisher.public_origin = Some("https://ads.example.com:8443".to_string());
        let mut data = serde_json::to_value(&original).expect("should serialize settings to JSON");
        data["publisher"]
            .as_object_mut()
            .expect("should serialize publisher as an object")
            .remove("public_origin");
        let envelope = BlobEnvelope::new(data, "2026-01-01T00:00:00Z".to_string());
        let json = serde_json::to_string(&envelope).expect("should serialize legacy envelope");

        let reconstructed =
            load_settings(&json).expect("should reconstruct settings without public_origin");
        assert_eq!(
            reconstructed.publisher.effective_public_origin(),
            format!("https://{}", original.publisher.domain),
            "should fall back to the publisher domain"
        );
    }

    #[test]
    fn didomi_geo_query_parameters_survive_blob_round_trip() {
        let mut original = test_settings();
        original
            .integrations
            .insert_config(
                "didomi",
                &DidomiIntegrationConfig {
                    enabled: true,
                    geo_query_parameters: true,
                    proxy_path: None,
                    sdk_origin: "https://sdk.example.com".to_string(),
                    api_origin: "https://api.example.com".to_string(),
                },
            )
            .expect("should insert Didomi configuration");

        let reconstructed =
            load_settings(&envelope_json(&original)).expect("should reconstruct settings");
        let config = reconstructed
            .integration_config::<DidomiIntegrationConfig>("didomi")
            .expect("should read Didomi configuration")
            .expect("should enable Didomi");

        assert!(
            config.geo_query_parameters,
            "should preserve Didomi geo opt-in"
        );
    }

    #[test]
    fn resolves_identity_provider_token_from_the_mapped_default_store() {
        let mut original = test_settings();
        original.ec.partners.push(
            serde_json::from_value(serde_json::json!({
                "name": "ids", "source_domain": "ids.example.com"
            }))
            .expect("should build partner"),
        );
        original.ec.identity_providers.push(
            serde_json::from_value(serde_json::json!({
                "id": "example-provider",
                "kind": "example-kind",
                "endpoint": "https://ids.example.com/v1/lookup",
                "allowed_domains": ["ids.example.com"],
                "sources": ["ids.example.com"],
                "secrets": { "token": "provider-token-key" },
            }))
            .expect("should build provider config"),
        );

        let reconstructed = settings_from_config_blob(
            &envelope_json(&original),
            &UnifiedSecretStore,
            &StoreName::from("ts_secrets"),
        )
        .expect("should resolve the provider token");

        assert_eq!(
            reconstructed.ec.identity_providers[0]
                .secrets
                .token
                .as_ref()
                .map(Redacted::expose)
                .map(String::as_str),
            Some("resolved-provider-token"),
            "should resolve the provider token key"
        );
    }

    #[test]
    fn resolves_all_static_credentials_from_the_mapped_default_store() {
        let mut original = test_settings();
        original.tinybird.enabled = true;
        original.tinybird.api_host = "api.example.com".to_string();
        original.tinybird.auction_token_secret =
            Some(Redacted::new("tinybird-token-key".to_string()));
        original
            .integrations
            .insert_config(
                "datadome",
                &serde_json::json!({
                    "enabled": true,
                    "enable_protection": true,
                    "server_side_key_secret_name": "datadome-server-key",
                    "protection_test_bypass": {
                        "enabled": true,
                        "credential_secret_name": "datadome-bypass-key",
                    },
                }),
            )
            .expect("should configure DataDome references");
        let mut route = ProxyAssetRoute::new(
            "/assets/",
            "https://examplebucket.s3.us-east-1.amazonaws.com",
        );
        route.auth = Some(AssetOriginAuth::S3SigV4(S3SigV4AuthConfig {
            region: "us-east-1".to_string(),
            secret_store: Some("legacy-s3-store".to_string()),
            access_key_id: Redacted::new("s3-access-key".to_string()),
            secret_access_key: Redacted::new("s3-secret-key".to_string()),
            session_token: Some(Redacted::new("s3-session-key".to_string())),
            origin_query: None,
        }));
        original.proxy.asset_routes.push(route);
        original
            .ec
            .partners
            .push(partner_with_pull_sync(true, "partner-pull-token-key"));

        let reconstructed = settings_from_config_blob(
            &envelope_json(&original),
            &UnifiedSecretStore,
            &StoreName::from("ts_secrets"),
        )
        .expect("should resolve every static credential from the mapped store");

        assert_eq!(
            reconstructed
                .tinybird
                .auction_token_secret
                .as_ref()
                .map(Redacted::expose)
                .map(String::as_str),
            Some("resolved-tinybird-token")
        );
        let datadome = reconstructed
            .integration_config::<crate::integrations::datadome::DataDomeConfig>("datadome")
            .expect("should parse DataDome config")
            .expect("should enable DataDome");
        assert_eq!(
            datadome
                .server_side_key_secret_name
                .as_ref()
                .map(Redacted::expose)
                .map(String::as_str),
            Some("resolved-datadome-server-key")
        );
        let bypass = datadome
            .protection_test_bypass
            .as_ref()
            .expect("should configure bypass");
        assert_eq!(
            bypass
                .credential_secret_name
                .as_ref()
                .map(Redacted::expose)
                .map(String::as_str),
            Some("resolved-datadome-bypass-credential-32-bytes")
        );
        let auth = reconstructed.proxy.asset_routes[0]
            .auth
            .as_ref()
            .expect("should preserve S3 auth");
        let AssetOriginAuth::S3SigV4(auth) = auth;
        assert_eq!(auth.access_key_id.expose(), "AKIAIOSFODNN7EXAMPLE");
        assert_eq!(
            auth.secret_access_key.expose(),
            "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY"
        );
        assert_eq!(
            auth.session_token
                .as_ref()
                .map(Redacted::expose)
                .map(String::as_str),
            Some("resolved-session-token")
        );
        assert!(auth.secret_store.is_none());
        assert_eq!(
            reconstructed.ec.partners[0]
                .api_token
                .as_ref()
                .map(Redacted::expose)
                .map(String::as_str),
            Some("resolved-partner-api-token-32-bytes-ok")
        );
        assert_eq!(
            reconstructed.ec.partners[0]
                .ts_pull_token
                .as_ref()
                .map(Redacted::expose)
                .map(String::as_str),
            Some("resolved-partner-pull-token-32-bytes-ok")
        );
    }

    #[test]
    fn trusted_forwarder_resolves_shared_secret_from_default_store() {
        let mut value =
            serde_json::to_value(test_settings()).expect("should serialize test settings");
        value["trusted_forwarder"] = serde_json::json!({"auth_header": "x-ts-forwarder-auth", "shared_secret": "trusted-forwarder-key"});
        let original =
            serde_json::from_value(value).expect("should deserialize the secret key reference");
        let settings = settings_from_config_blob(
            &envelope_json(&original),
            &UnifiedSecretStore,
            &StoreName::from("ts_secrets"),
        )
        .expect("should resolve the trusted forwarder shared secret");
        let value = serde_json::to_value(settings).expect("should serialize resolved settings");
        assert_eq!(
            value["trusted_forwarder"]["shared_secret"],
            "resolved-trusted-forwarder-secret-32-bytes",
            "should resolve the forwarder secret reference"
        );
    }

    #[test]
    fn trusted_forwarder_missing_shared_secret_fails_resolution_without_leaking_key() {
        let mut value =
            serde_json::to_value(test_settings()).expect("should serialize test settings");
        value["trusted_forwarder"] = serde_json::json!({"auth_header": "x-ts-forwarder-auth", "shared_secret": "unused-trusted-forwarder-key"});
        let original =
            serde_json::from_value(value).expect("should deserialize the secret key reference");
        let error = settings_from_config_blob(
            &envelope_json(&original),
            &UnifiedSecretStore,
            &StoreName::from("ts_secrets"),
        )
        .expect_err("should reject a missing forwarder shared secret");
        let message = format!("{error:?}");
        assert!(
            message.contains("trusted_forwarder.shared_secret"),
            "should name the unresolved secret field: {message}"
        );
        assert!(
            !message.contains("unused-trusted-forwarder-key"),
            "should not expose the key reference: {message}"
        );
    }

    #[test]
    fn resolves_trusted_client_ip_shared_secret_from_default_store() {
        let mut original = test_settings();
        original.trusted_client_ip = Some(TrustedClientIpConfig {
            ip_header: "x-ts-client-ip".to_owned(),
            auth_header: "x-ts-client-ip-auth".to_owned(),
            shared_secret: Redacted::new("trusted-client-ip-key".to_owned()),
        });

        let reconstructed = settings_from_config_blob(
            &envelope_json(&original),
            &UnifiedSecretStore,
            &StoreName::from("ts_secrets"),
        )
        .expect("should resolve the trusted client IP shared secret");

        assert_eq!(
            reconstructed
                .trusted_client_ip
                .as_ref()
                .expect("should retain trusted client IP configuration")
                .shared_secret
                .expose(),
            "resolved-trusted-client-ip-secret-32-bytes",
            "should replace the key reference with the resolved shared secret"
        );
    }

    #[test]
    fn missing_trusted_client_ip_shared_secret_fails_resolution() {
        let mut original = test_settings();
        original.trusted_client_ip = Some(TrustedClientIpConfig {
            ip_header: "x-ts-client-ip".to_owned(),
            auth_header: "x-ts-client-ip-auth".to_owned(),
            shared_secret: Redacted::new("unused-trusted-client-ip-key".to_owned()),
        });

        let error = settings_from_config_blob(
            &envelope_json(&original),
            &UnifiedSecretStore,
            &StoreName::from("ts_secrets"),
        )
        .expect_err("should reject a missing trusted client IP shared secret");
        let message = error.to_string();

        assert!(
            message.contains("trusted_client_ip.shared_secret"),
            "should identify the unresolved secret field: {error:?}"
        );
        assert!(
            !message.contains("unused-trusted-client-ip-key"),
            "should not expose the secret key reference: {error:?}"
        );
    }

    #[test]
    fn omitted_s3_secret_references_resolve_default_store_keys() {
        let mut original = test_settings();
        let mut route = ProxyAssetRoute::new(
            "/default-s3/",
            "https://examplebucket.s3.us-east-1.amazonaws.com",
        );
        route.auth = Some(AssetOriginAuth::S3SigV4(
            toml::from_str("region = \"us-east-1\"").expect("should apply S3 secret defaults"),
        ));
        original.proxy.asset_routes.push(route);

        let reconstructed = settings_from_config_blob(
            &envelope_json(&original),
            &UnifiedSecretStore,
            &StoreName::from("ts_secrets"),
        )
        .expect("should resolve default S3 secret keys");

        let AssetOriginAuth::S3SigV4(auth) = reconstructed.proxy.asset_routes[0]
            .auth
            .as_ref()
            .expect("should preserve S3 auth");
        assert_eq!(auth.access_key_id.expose(), "AKIAIOSFODNN7EXAMPLE");
        assert_eq!(
            auth.secret_access_key.expose(),
            "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY"
        );
    }

    #[test]
    fn partner_without_api_token_loads_without_secret_resolution() {
        let mut original = test_settings();
        let partner = serde_json::from_value(serde_json::json!({
            "name": "Example Partner",
            "source_domain": "partner.example.com",
            "bidstream_enabled": true,
        }))
        .expect("should build partner without API token");
        original.ec.partners.push(partner);

        let reconstructed = settings_from_config_blob(
            &envelope_json(&original),
            &UnifiedSecretStore,
            &StoreName::from("ts_secrets"),
        )
        .expect("should load partner without resolving an API token");

        assert!(
            reconstructed.ec.partners[0].api_token.is_none(),
            "should preserve omitted API token"
        );
    }

    #[test]
    fn string_true_pull_sync_flag_retains_and_resolves_its_token() {
        let mut original = test_settings();
        original
            .ec
            .partners
            .push(partner_with_pull_sync(true, "partner-pull-token-key"));
        let mut data = serde_json::to_value(original).expect("should serialize settings");
        data["ec"]["partners"][0]["pull_sync_enabled"] =
            serde_json::Value::String("true".to_owned());
        let envelope = BlobEnvelope::new(data, "2026-01-01T00:00:00Z".to_owned());
        let envelope_json = serde_json::to_string(&envelope).expect("should serialize envelope");

        let reconstructed = settings_from_config_blob(
            &envelope_json,
            &UnifiedSecretStore,
            &StoreName::from("ts_secrets"),
        )
        .expect("should resolve a pull token enabled by a string boolean");

        assert_eq!(
            reconstructed.ec.partners[0]
                .ts_pull_token
                .as_ref()
                .map(Redacted::expose)
                .map(String::as_str),
            Some("resolved-partner-pull-token-32-bytes-ok"),
            "should retain and resolve the active pull token"
        );
    }

    #[test]
    fn string_false_pull_sync_flag_removes_a_stale_token() {
        let mut original = test_settings();
        original
            .ec
            .partners
            .push(partner_with_pull_sync(false, "unused-partner-pull-token"));
        let mut data = serde_json::to_value(original).expect("should serialize settings");
        data["ec"]["partners"][0]["pull_sync_enabled"] =
            serde_json::Value::String("false".to_owned());
        let envelope = BlobEnvelope::new(data, "2026-01-01T00:00:00Z".to_owned());
        let envelope_json = serde_json::to_string(&envelope).expect("should serialize envelope");

        let reconstructed = settings_from_config_blob(
            &envelope_json,
            &UnifiedSecretStore,
            &StoreName::from("ts_secrets"),
        )
        .expect("should skip a pull token disabled by a string boolean");

        assert!(
            reconstructed.ec.partners[0].ts_pull_token.is_none(),
            "should remove the inactive pull token"
        );
    }

    #[test]
    fn active_partner_pull_sync_fails_when_its_token_is_missing() {
        let mut original = test_settings();
        original
            .ec
            .partners
            .push(partner_with_pull_sync(true, "unused-partner-pull-token"));

        let error = settings_from_config_blob(
            &envelope_json(&original),
            &UnifiedSecretStore,
            &StoreName::from("ts_secrets"),
        )
        .expect_err("should reject a missing active pull-sync token");

        assert!(error.to_string().contains("ec.partners[0].ts_pull_token"));
    }

    #[test]
    fn inactive_optional_features_do_not_resolve_stale_secret_references() {
        let mut original = test_settings();
        original.tinybird.auction_token_secret =
            Some(Redacted::new("unused-tinybird-key".to_string()));
        original
            .integrations
            .insert_config(
                "datadome",
                &serde_json::json!({
                    "enabled": true,
                    "enable_protection": false,
                    "server_side_key_secret_name": "unused-datadome-key",
                    "protection_test_bypass": {
                        "enabled": false,
                        "credential_secret_name": "unused-bypass-key",
                    },
                }),
            )
            .expect("should configure inactive references");
        original
            .ec
            .partners
            .push(partner_with_pull_sync(false, "unused-partner-pull-token"));
        original.ec.identity_providers.push(
            toml::from_str(
                "id = \"example-provider\"\nkind = \"example-kind\"\nenabled = false\nendpoint = \"https://ids.example.com/lookup\"\nallowed_domains = [\"ids.example.com\"]\nsources = [\"ids.example.com\"]\nsecrets = { token = \"unused-provider-token\" }",
            )
            .expect("should parse disabled provider"),
        );

        let blob = VerifiedConfigBlob::parse(&envelope_json(&original))
            .expect("should verify before collecting required references");
        let keys = blob
            .required_secret_keys()
            .expect("should collect active secret keys");
        assert!(keys.contains("partner-api-token-key"));
        assert!(
            !keys.iter().any(|key| key.starts_with("unused-")),
            "should remove inactive references before awaiting a provider"
        );
        let reconstructed = blob
            .into_settings(&UnifiedSecretStore, &StoreName::from("ts_secrets"))
            .expect("should skip inactive optional feature references");

        assert!(
            reconstructed.ec.identity_providers[0]
                .secrets
                .token
                .is_none(),
            "should not resolve a disabled provider's token"
        );
        assert!(reconstructed.tinybird.auction_token_secret.is_none());
        assert!(reconstructed.ec.partners[0].ts_pull_token.is_none());
        let datadome = reconstructed
            .integration_config::<crate::integrations::datadome::DataDomeConfig>("datadome")
            .expect("should parse inactive DataDome config")
            .expect("client-side DataDome remains enabled");
        assert!(datadome.server_side_key_secret_name.is_none());
        assert!(
            datadome
                .protection_test_bypass
                .as_ref()
                .is_some_and(|bypass| bypass.credential_secret_name.is_none())
        );
    }

    #[test]
    fn omitted_datadome_enabled_does_not_resolve_stale_protection_references() {
        let mut original = test_settings();
        original
            .integrations
            .insert_config(
                "datadome",
                &serde_json::json!({
                    "enable_protection": true,
                    "server_side_key_secret_name": "unused-datadome-key",
                    "protection_test_bypass": {
                        "enabled": true,
                        "credential_secret_name": "unused-bypass-key",
                    },
                }),
            )
            .expect("should configure disabled DataDome references");

        let reconstructed = settings_from_config_blob(
            &envelope_json(&original),
            &UnifiedSecretStore,
            &StoreName::from("ts_secrets"),
        )
        .expect("should skip stale DataDome protection references");

        assert!(
            reconstructed
                .integration_config::<crate::integrations::datadome::DataDomeConfig>("datadome")
                .expect("should parse disabled DataDome config")
                .is_none()
        );
    }

    #[test]
    fn legacy_blob_without_rewrite_creatives_preserves_rewriting() {
        let data =
            serde_json::to_value(test_settings()).expect("should serialize settings to JSON");
        let auction = data
            .get("auction")
            .and_then(serde_json::Value::as_object)
            .expect("should serialize auction settings as an object");
        assert!(
            !auction.contains_key("rewrite_creatives"),
            "should omit the default rewrite setting from the payload"
        );
        let envelope = BlobEnvelope::new(data, "2026-01-01T00:00:00Z".to_string());
        let envelope_json = serde_json::to_string(&envelope).expect("should serialize envelope");

        let reconstructed =
            load_settings(&envelope_json).expect("should reconstruct legacy settings");

        assert!(
            reconstructed.auction.rewrite_creatives,
            "should enable creative rewriting for legacy blobs"
        );
    }

    #[test]
    fn legacy_blob_without_rewrite_include_domains_loads_with_empty_list() {
        let data =
            serde_json::to_value(test_settings()).expect("should serialize settings to JSON");
        let rewrite = data
            .get("rewrite")
            .and_then(serde_json::Value::as_object)
            .expect("should serialize rewrite settings as an object");
        assert!(
            !rewrite.contains_key("include_domains"),
            "should omit the default include list from the payload"
        );

        let reconstructed = load_settings(&envelope_json(&test_settings()))
            .expect("should reconstruct settings without include_domains");

        assert!(
            reconstructed.rewrite.include_domains.is_empty(),
            "should load an empty include list from a blob without the key"
        );
    }

    #[test]
    fn rewrite_include_domains_survive_blob_round_trip() {
        let mut original = test_settings();
        original.rewrite.include_domains = vec!["*.cdn.example.com".to_owned()];

        let reconstructed = load_settings(&envelope_json(&original))
            .expect("should reconstruct settings with include_domains");

        assert_eq!(
            reconstructed.rewrite.include_domains,
            vec!["*.cdn.example.com".to_owned()],
            "should preserve the configured include list"
        );
    }

    #[test]
    fn disabled_rewrite_creatives_survives_blob_round_trip() {
        let mut original = test_settings();
        original.auction.rewrite_creatives = false;

        let reconstructed = load_settings(&envelope_json(&original))
            .expect("should reconstruct disabled rewriting");

        assert!(
            !reconstructed.auction.rewrite_creatives,
            "should preserve the explicit rewrite opt-out"
        );
    }

    #[test]
    fn legacy_blob_without_rewrite_clicks_follows_rewrite_creatives() {
        for rewrite_creatives in [true, false] {
            let mut original = test_settings();
            original.auction.rewrite_creatives = rewrite_creatives;
            let data = serde_json::to_value(&original).expect("should serialize settings to JSON");
            assert!(
                data["auction"].get("rewrite_clicks").is_none(),
                "should omit unset rewrite_clicks from the payload"
            );

            let reconstructed = load_settings(&envelope_json(&original))
                .expect("should reconstruct settings without rewrite_clicks");

            assert_eq!(
                reconstructed.auction.rewrite_clicks, None,
                "should load a blob without rewrite_clicks as unset"
            );
            assert_eq!(
                reconstructed.auction.rewrites_auction_clicks(),
                rewrite_creatives,
                "should follow rewrite_creatives = {rewrite_creatives} when unset"
            );
        }
    }

    #[test]
    fn explicit_rewrite_clicks_survives_blob_round_trip() {
        for (rewrite_creatives, rewrite_clicks) in [(true, false), (false, true)] {
            let mut original = test_settings();
            original.auction.rewrite_creatives = rewrite_creatives;
            original.auction.rewrite_clicks = Some(rewrite_clicks);

            let reconstructed = load_settings(&envelope_json(&original))
                .expect("should reconstruct explicit rewrite_clicks");

            assert_eq!(
                reconstructed.auction.rewrite_clicks,
                Some(rewrite_clicks),
                "should preserve rewrite_clicks = {rewrite_clicks} with rewrite_creatives = {rewrite_creatives}"
            );
        }
    }

    #[test]
    fn strings_that_look_like_json_scalars_round_trip_as_strings() {
        let mut original = test_settings();
        original.publisher.proxy_secret =
            Redacted::new("12345678901234567890123456789012".to_string());
        original.ec.passphrase = Redacted::new("12345678901234567890123456789012".to_string());
        original.handlers[0].password = Redacted::new("true".to_string());

        let reconstructed =
            load_settings(&envelope_json(&original)).expect("should reconstruct settings");

        assert_eq!(
            reconstructed.publisher.proxy_secret.expose(),
            original.publisher.proxy_secret.expose(),
            "numeric-looking proxy secret should remain a string"
        );
        assert_eq!(
            reconstructed.ec.passphrase.expose(),
            original.ec.passphrase.expose(),
            "numeric-looking passphrase should remain a string"
        );
        assert_eq!(
            reconstructed.handlers[0].password.expose(),
            original.handlers[0].password.expose(),
            "boolean-looking handler password should remain a string"
        );
    }

    #[test]
    fn runtime_validation_accepts_short_resolved_proxy_secret() {
        let mut settings = test_settings();
        settings.publisher.proxy_secret = Redacted::new("short_proxy".to_owned());

        let reconstructed = load_settings(&envelope_json(&settings))
            .expect("should accept an existing short proxy secret");

        assert_eq!(
            reconstructed.publisher.proxy_secret.expose(),
            "short_proxy",
            "should preserve the resolved proxy secret"
        );
    }

    #[test]
    fn runtime_blob_rejects_enabled_browser_bidder_ownership_conflict() {
        let original = settings_with_browser_bidder_overlap(true);
        let error = load_settings(&envelope_json(&original))
            .expect_err("should reject enabled browser bidder ownership conflict");

        assert!(error.to_string().contains("exampleBidder"));
        assert!(
            error
                .to_string()
                .contains("both client-side and server-side")
        );
    }

    #[test]
    fn runtime_validation_rejects_short_resolved_passphrase() {
        let mut settings = test_settings();
        settings.ec.passphrase = Redacted::new("short_key".to_owned());

        let err = load_settings(&envelope_json(&settings))
            .expect_err("should reject a short resolved passphrase");

        assert!(
            err.to_string().contains("short_passphrase") || err.to_string().contains("validation"),
            "error should indicate runtime validation: {err:?}"
        );
        assert!(
            !err.to_string().contains("short_key"),
            "error should not expose the secret value"
        );
    }

    #[test]
    fn placeholder_rejection_happens_after_secret_resolution() {
        let mut settings = test_settings();
        settings.publisher.proxy_secret = Redacted::new("placeholder_proxy".to_owned());

        let err = load_settings(&envelope_json(&settings))
            .expect_err("should reject a placeholder resolved from the secret store");

        assert!(
            err.to_string().contains("Insecure default"),
            "error should identify the insecure default: {err:?}"
        );
        assert!(
            !err.to_string().contains("change-me-proxy-secret"),
            "error should not expose the resolved secret value"
        );
    }

    #[test]
    fn runtime_blob_accepts_disabled_browser_bidder_ownership_overlap() {
        let original = settings_with_browser_bidder_overlap(false);

        load_settings(&envelope_json(&original))
            .expect("runtime should accept disabled browser bidder ownership overlap");
    }

    #[test]
    fn live_blob_with_operator_framing_headers_still_loads() {
        // Push rejects these entries, but a blob pushed before the rejection
        // still has to load. The response-header helper skips them when it serves.
        for (name, value) in [
            ("connection", "keep-alive,"),
            ("connection", ""),
            ("trailer", "expires"),
        ] {
            let mut settings = test_settings();
            settings
                .response_headers
                .insert(name.to_owned(), value.to_owned());

            let loaded = load_settings(&envelope_json(&settings))
                .expect("should keep loading a live config that predates the rejection");

            assert_eq!(
                loaded.response_headers.get(name).map(String::as_str),
                Some(value),
                "should keep the {name} entry for the response-header helper to skip"
            );
        }
    }

    #[test]
    fn verified_blob_enforces_structure_limits_before_key_collection() {
        let blob = VerifiedConfigBlob::parse(&envelope_json(&test_settings()))
            .expect("should verify valid envelope");
        blob.check_structure(64, 8192)
            .expect("should accept bounded fixture structure");
        assert!(
            blob.check_structure(1, 8192).is_err(),
            "should reject excessive depth"
        );
        assert!(
            blob.check_structure(64, 1).is_err(),
            "should reject excessive node count"
        );
    }

    #[test]
    fn tampered_blob_hash_is_rejected() {
        let mut envelope: BlobEnvelope =
            serde_json::from_str(&envelope_json(&test_settings())).expect("should parse envelope");
        envelope.sha256 = "ff".repeat(32);
        let tampered =
            serde_json::to_string(&envelope).expect("should serialize tampered envelope");

        let err = load_settings(&tampered).expect_err("should reject hash mismatch");

        assert!(
            err.to_string().contains("integrity verification"),
            "error should mention integrity verification"
        );
    }
}
