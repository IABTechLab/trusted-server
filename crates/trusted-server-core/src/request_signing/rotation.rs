//! Key rotation management for request signing.
//!
//! This module provides functionality for rotating signing keys, managing key
//! lifecycle, and storing keys via platform store primitives through
//! [`RuntimeServices`].

use base64::{Engine as _, engine::general_purpose};
use chrono::Utc;
use ed25519_dalek::SigningKey;
use error_stack::{Report, ResultExt as _};
use jose_jwk::Jwk;
use uuid::Uuid;

use super::{Keypair, read_active_kids};
use crate::error::TrustedServerError;
use crate::platform::{RuntimeServices, StoreId};
use crate::request_signing::JWKS_STORE_NAME;

/// Result of a key rotation operation.
#[derive(Debug, Clone)]
pub struct KeyRotationResult {
    /// Newly generated or supplied key identifier.
    pub new_kid: String,
    /// Previously active key identifier, if one existed.
    pub previous_kid: Option<String>,
    /// Active key identifiers after rotation completes.
    pub active_kids: Vec<String>,
    /// Public JWK associated with the newly active key.
    pub jwk: Jwk,
}

/// Manages signing key lifecycle using platform store primitives.
///
/// Reads use the edge-visible store name ([`super::JWKS_CONFIG_STORE_NAME`]).
/// Writes use the management API store identifiers supplied at construction.
pub struct KeyRotationManager {
    /// Management API store ID for config store writes.
    config_store_id: StoreId,
    /// Management API store ID for secret store writes.
    secret_store_id: StoreId,
}

impl KeyRotationManager {
    /// Creates a new key rotation manager.
    ///
    /// The `config_store_id` and `secret_store_id` are platform management API
    /// identifiers used for write operations. Edge reads use the store names
    /// defined in [`super::JWKS_CONFIG_STORE_NAME`] and
    /// [`crate::request_signing::SIGNING_SECRET_STORE_NAME`].
    #[must_use]
    pub fn new(config_store_id: &str, secret_store_id: &str) -> Self {
        Self {
            config_store_id: StoreId::from(config_store_id),
            secret_store_id: StoreId::from(secret_store_id),
        }
    }

    /// Rotates the signing key by generating a new keypair and storing it.
    ///
    /// # Errors
    ///
    /// Returns an error if key storage or update operations fail.
    pub async fn rotate_key(
        &self,
        services: &RuntimeServices,
        kid: Option<String>,
    ) -> Result<KeyRotationResult, Report<TrustedServerError>> {
        let previous_kid = services
            .config_store()
            .get(&JWKS_STORE_NAME, "current-kid")
            .ok();
        let active_kids = read_active_kids(services).unwrap_or_default();
        let new_kid = match kid {
            Some(kid) => {
                if self.key_exists(services, &kid, &active_kids) {
                    return Err(Report::new(TrustedServerError::Configuration {
                        message: format!("kid '{kid}' already exists; choose a unique kid"),
                    }));
                }
                kid
            }
            None => self.generate_unique_date_based_kid(services, &active_kids),
        };

        let keypair = Keypair::generate();
        let jwk = keypair.get_jwk(new_kid.clone());

        // Step 1: write private key. Nothing to roll back on failure.
        self.store_private_key(services, &new_kid, &keypair.signing_key)
            .await?;

        // Step 2: write public JWK. Roll back the private key on failure so no
        // orphaned key material is left in the secret store.
        if let Err(err) = self.store_public_jwk(services, &new_kid, &jwk).await {
            if let Err(rollback_err) = services
                .secret_store()
                .delete(&self.secret_store_id, &new_kid)
                .await
            {
                log::warn!(
                    "rotate_key: rollback of private key '{new_kid}' failed after JWK write error: {rollback_err:?}"
                );
            }
            return Err(err);
        }

        let mut active_kids = active_kids;
        if !active_kids.iter().any(|kid| kid == &new_kid) {
            active_kids.push(new_kid.clone());
        }

        // Step 3: publish the new kid in active-kids BEFORE flipping current-kid.
        // Roll back both artifacts on failure so the new kid never appears in JWKS
        // without a reachable private key.
        if let Err(err) = self.update_active_kids(services, &active_kids).await {
            if let Err(rollback_err) = services
                .config_store()
                .delete(&self.config_store_id, &new_kid)
                .await
            {
                log::warn!(
                    "rotate_key: rollback of JWK '{new_kid}' failed after active-kids write error: {rollback_err:?}"
                );
            }
            if let Err(rollback_err) = services
                .secret_store()
                .delete(&self.secret_store_id, &new_kid)
                .await
            {
                log::warn!(
                    "rotate_key: rollback of private key '{new_kid}' failed after active-kids write error: {rollback_err:?}"
                );
            }
            return Err(err);
        }

        // Step 4: flip current-kid last. A failure here leaves the old kid still
        // active and the new kid visible in JWKS but unused, which is recoverable.
        self.update_current_kid(services, &new_kid).await?;

        Ok(KeyRotationResult {
            new_kid,
            previous_kid,
            active_kids,
            jwk,
        })
    }

    fn key_exists(&self, services: &RuntimeServices, kid: &str, active_kids: &[String]) -> bool {
        active_kids.iter().any(|active_kid| active_kid == kid)
            || services.config_store().get(&JWKS_STORE_NAME, kid).is_ok()
    }

    fn generate_unique_date_based_kid(
        &self,
        services: &RuntimeServices,
        active_kids: &[String],
    ) -> String {
        let base_kid = generate_date_based_kid();
        if !self.key_exists(services, &base_kid, active_kids) {
            return base_kid;
        }

        format!("{base_kid}-{}", Uuid::new_v4().simple())
    }

    async fn store_private_key(
        &self,
        services: &RuntimeServices,
        kid: &str,
        signing_key: &SigningKey,
    ) -> Result<(), Report<TrustedServerError>> {
        // The platform secret-store write interface is string-based, so signing
        // keys are persisted as base64 text. The Fastly adapter applies its own
        // transport-level base64 encoding when calling the management API.
        let key_b64 = general_purpose::STANDARD.encode(signing_key.as_bytes());

        services
            .secret_store()
            .create(&self.secret_store_id, kid, &key_b64)
            .await
            .change_context(TrustedServerError::Configuration {
                message: format!("failed to store private key '{kid}'"),
            })
    }

    async fn store_public_jwk(
        &self,
        services: &RuntimeServices,
        kid: &str,
        jwk: &Jwk,
    ) -> Result<(), Report<TrustedServerError>> {
        let jwk_json = serde_json::to_string(jwk).map_err(|e| {
            Report::new(TrustedServerError::Configuration {
                message: format!("failed to serialize JWK: {e}"),
            })
        })?;

        services
            .config_store()
            .put(&self.config_store_id, kid, &jwk_json)
            .await
            .change_context(TrustedServerError::Configuration {
                message: format!("failed to store public JWK '{kid}'"),
            })
    }

    async fn update_current_kid(
        &self,
        services: &RuntimeServices,
        kid: &str,
    ) -> Result<(), Report<TrustedServerError>> {
        services
            .config_store()
            .put(&self.config_store_id, "current-kid", kid)
            .await
            .change_context(TrustedServerError::Configuration {
                message: "failed to update current-kid".into(),
            })
    }

    async fn update_active_kids(
        &self,
        services: &RuntimeServices,
        active_kids: &[String],
    ) -> Result<(), Report<TrustedServerError>> {
        let active_kids_str = active_kids.join(",");

        services
            .config_store()
            .put(&self.config_store_id, "active-kids", &active_kids_str)
            .await
            .change_context(TrustedServerError::Configuration {
                message: "failed to update active-kids".into(),
            })
    }

    /// Lists all active key IDs.
    ///
    /// # Errors
    ///
    /// Returns an error if the active keys cannot be retrieved from the config store.
    pub fn list_active_keys(
        &self,
        services: &RuntimeServices,
    ) -> Result<Vec<String>, Report<TrustedServerError>> {
        read_active_kids(services)
    }

    /// Deactivates a key by removing it from the active keys list.
    ///
    /// # Errors
    ///
    /// Returns an error if this would deactivate the last active key, or if the update fails.
    pub async fn deactivate_key(
        &self,
        services: &RuntimeServices,
        kid: &str,
    ) -> Result<(), Report<TrustedServerError>> {
        self.ensure_not_current_key(services, kid, "deactivate")?;

        let mut active_kids = self.list_active_keys(services)?;
        active_kids.retain(|k| k != kid);

        if active_kids.is_empty() {
            return Err(Report::new(TrustedServerError::Configuration {
                message: "cannot deactivate the last active key".into(),
            }));
        }

        self.update_active_kids(services, &active_kids).await
    }

    /// Deletes a key by deactivating it and removing it from storage.
    ///
    /// # Errors
    ///
    /// Returns an error if deactivation fails or if the key cannot be deleted from storage.
    pub async fn delete_key(
        &self,
        services: &RuntimeServices,
        kid: &str,
    ) -> Result<(), Report<TrustedServerError>> {
        self.ensure_not_current_key(services, kid, "delete")?;
        self.deactivate_key(services, kid).await?;

        // Delete the private key first. A failure here leaves the JWK in the
        // config store but no private key — the key is verifiable but cannot
        // sign, which is safer than orphaned key material with no JWK. Both
        // deletes treat 404 as success so retries converge after partial failures.
        services
            .secret_store()
            .delete(&self.secret_store_id, kid)
            .await
            .change_context(TrustedServerError::Configuration {
                message: "failed to delete signing key from secret store".into(),
            })?;

        services
            .config_store()
            .delete(&self.config_store_id, kid)
            .await
            .change_context(TrustedServerError::Configuration {
                message: "failed to delete JWK from config store".into(),
            })?;

        Ok(())
    }

    fn ensure_not_current_key(
        &self,
        services: &RuntimeServices,
        kid: &str,
        operation: &str,
    ) -> Result<(), Report<TrustedServerError>> {
        if services
            .config_store()
            .get(&JWKS_STORE_NAME, "current-kid")
            .is_ok_and(|current| current == kid)
        {
            return Err(Report::new(TrustedServerError::Configuration {
                message: format!(
                    "cannot {operation} '{kid}' because it is the current signing key; rotate first"
                ),
            }));
        }

        Ok(())
    }
}

/// Generates a date-based key ID in the format `ts-YYYY-MM-DD`.
#[must_use]
pub fn generate_date_based_kid() -> String {
    format!("ts-{}", Utc::now().format("%Y-%m-%d"))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use error_stack::Report;

    use crate::platform::test_support::build_services_with_config_and_secret;
    use crate::platform::{
        PlatformConfigStore, PlatformError, PlatformSecretStore, StoreId, StoreName,
    };

    use super::*;

    // ---------------------------------------------------------------------------
    // Spy stores: record put/create/delete calls, serve preset get values
    // ---------------------------------------------------------------------------

    type OperationLog = Arc<Mutex<Vec<&'static str>>>;

    #[derive(Clone)]
    struct SpyConfigStore {
        inner: Arc<SpyConfigStoreInner>,
        operations: Option<OperationLog>,
    }

    struct SpyConfigStoreInner {
        data: Mutex<HashMap<String, String>>,
        puts: Mutex<Vec<(String, String, String)>>,
        deletes: Mutex<Vec<(String, String)>>,
        /// Fail `put` after this many successful calls. `usize::MAX` means never fail.
        fail_after_n_puts: AtomicUsize,
    }

    impl SpyConfigStore {
        fn new(initial: HashMap<String, String>) -> Self {
            Self {
                operations: None,
                inner: Arc::new(SpyConfigStoreInner {
                    data: Mutex::new(initial),
                    puts: Mutex::new(vec![]),
                    deletes: Mutex::new(vec![]),
                    fail_after_n_puts: AtomicUsize::new(usize::MAX),
                }),
            }
        }

        /// Returns a store whose `put` succeeds for the first `n` calls, then
        /// returns an error. Use `n = 0` to fail immediately.
        fn with_put_failure_after(n: usize) -> Self {
            Self {
                operations: None,
                inner: Arc::new(SpyConfigStoreInner {
                    data: Mutex::new(HashMap::new()),
                    puts: Mutex::new(vec![]),
                    deletes: Mutex::new(vec![]),
                    fail_after_n_puts: AtomicUsize::new(n),
                }),
            }
        }

        fn puts(&self) -> Vec<(String, String, String)> {
            self.inner.puts.lock().expect("should lock puts").clone()
        }

        fn deletes(&self) -> Vec<(String, String)> {
            self.inner
                .deletes
                .lock()
                .expect("should lock deletes")
                .clone()
        }
    }

    #[async_trait::async_trait(?Send)]
    impl PlatformConfigStore for SpyConfigStore {
        fn get(&self, _: &StoreName, key: &str) -> Result<String, Report<PlatformError>> {
            self.inner
                .data
                .lock()
                .expect("should lock data")
                .get(key)
                .cloned()
                .ok_or_else(|| Report::new(PlatformError::ConfigStore))
        }

        async fn put(
            &self,
            store_id: &StoreId,
            key: &str,
            value: &str,
        ) -> Result<(), Report<PlatformError>> {
            let remaining = self.inner.fail_after_n_puts.load(Ordering::SeqCst);
            if remaining == 0 {
                return Err(Report::new(PlatformError::ConfigStore));
            }
            if remaining != usize::MAX {
                self.inner.fail_after_n_puts.fetch_sub(1, Ordering::SeqCst);
            }
            if let Some(operations) = &self.operations {
                operations
                    .lock()
                    .expect("should lock operations")
                    .push("write active kids");
            }
            self.inner.puts.lock().expect("should lock puts").push((
                store_id.to_string(),
                key.to_owned(),
                value.to_owned(),
            ));
            self.inner
                .data
                .lock()
                .expect("should lock data")
                .insert(key.to_owned(), value.to_owned());
            Ok(())
        }

        async fn delete(&self, store_id: &StoreId, key: &str) -> Result<(), Report<PlatformError>> {
            if let Some(operations) = &self.operations {
                operations
                    .lock()
                    .expect("should lock operations")
                    .push("delete public JWK");
            }
            self.inner
                .deletes
                .lock()
                .expect("should lock deletes")
                .push((store_id.to_string(), key.to_owned()));
            self.inner
                .data
                .lock()
                .expect("should lock data")
                .remove(key);
            Ok(())
        }
    }

    #[derive(Clone)]
    struct SpySecretStore {
        inner: Arc<SpySecretStoreInner>,
        operations: Option<OperationLog>,
    }

    struct SpySecretStoreInner {
        creates: Mutex<Vec<(String, String, String)>>,
        deletes: Mutex<Vec<(String, String)>>,
        /// Fail `create` after this many successful calls. `usize::MAX` means never fail.
        fail_after_n_creates: AtomicUsize,
    }

    impl SpySecretStore {
        fn new() -> Self {
            Self {
                operations: None,
                inner: Arc::new(SpySecretStoreInner {
                    creates: Mutex::new(vec![]),
                    deletes: Mutex::new(vec![]),
                    fail_after_n_creates: AtomicUsize::new(usize::MAX),
                }),
            }
        }

        /// Returns a store whose `create` succeeds for the first `n` calls, then
        /// returns an error. Use `n = 0` to fail immediately.
        fn with_create_failure_after(n: usize) -> Self {
            Self {
                operations: None,
                inner: Arc::new(SpySecretStoreInner {
                    creates: Mutex::new(vec![]),
                    deletes: Mutex::new(vec![]),
                    fail_after_n_creates: AtomicUsize::new(n),
                }),
            }
        }

        fn creates(&self) -> Vec<(String, String, String)> {
            self.inner
                .creates
                .lock()
                .expect("should lock creates")
                .clone()
        }

        fn deletes(&self) -> Vec<(String, String)> {
            self.inner
                .deletes
                .lock()
                .expect("should lock deletes")
                .clone()
        }
    }

    #[async_trait::async_trait(?Send)]
    impl PlatformSecretStore for SpySecretStore {
        fn get_bytes(&self, _: &StoreName, _: &str) -> Result<Vec<u8>, Report<PlatformError>> {
            Err(Report::new(PlatformError::SecretStore))
        }

        async fn create(
            &self,
            store_id: &StoreId,
            name: &str,
            value: &str,
        ) -> Result<(), Report<PlatformError>> {
            let remaining = self.inner.fail_after_n_creates.load(Ordering::SeqCst);
            if remaining == 0 {
                return Err(Report::new(PlatformError::SecretStore));
            }
            if remaining != usize::MAX {
                self.inner
                    .fail_after_n_creates
                    .fetch_sub(1, Ordering::SeqCst);
            }
            self.inner
                .creates
                .lock()
                .expect("should lock creates")
                .push((store_id.to_string(), name.to_owned(), value.to_owned()));
            Ok(())
        }

        async fn delete(
            &self,
            store_id: &StoreId,
            name: &str,
        ) -> Result<(), Report<PlatformError>> {
            if let Some(operations) = &self.operations {
                operations
                    .lock()
                    .expect("should lock operations")
                    .push("delete private key");
            }
            self.inner
                .deletes
                .lock()
                .expect("should lock deletes")
                .push((store_id.to_string(), name.to_owned()));
            Ok(())
        }
    }

    // ---------------------------------------------------------------------------
    // Tests
    // ---------------------------------------------------------------------------

    #[test]
    fn generate_date_based_kid_has_correct_format() {
        let kid = generate_date_based_kid();
        let date = kid
            .strip_prefix("ts-")
            .expect("should include the ts- prefix");
        let date = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
            .expect("should include a valid date");
        assert_eq!(
            kid,
            format!("ts-{}", date.format("%Y-%m-%d")),
            "should use the full YYYY-MM-DD spelling"
        );
    }

    #[tokio::test]
    async fn rotate_key_stores_private_key_via_secret_store_create() {
        let config_store = SpyConfigStore::new(HashMap::new());
        let secret_store = SpySecretStore::new();
        let services = build_services_with_config_and_secret(config_store, secret_store);

        let manager = KeyRotationManager::new("cfg-id", "sec-id");
        let result = manager
            .rotate_key(&services, Some("new-kid".to_owned()))
            .await;

        assert!(result.is_ok(), "should succeed when stores accept writes");
        let rotation = result.expect("should produce rotation result");
        assert_eq!(rotation.new_kid, "new-kid", "should use the provided kid");
        assert!(
            rotation.active_kids.contains(&"new-kid".to_owned()),
            "should include new kid in active kids"
        );
    }

    #[tokio::test]
    async fn rotate_key_keeps_only_the_previously_active_kids_and_the_new_kid() {
        for (label, current, active, expected) in [
            (
                "active previous kid",
                "kid-b",
                "kid-a, kid-b",
                &["kid-a", "kid-b", "kid-c"][..],
            ),
            (
                "deactivated previous kid",
                "kid-a",
                "kid-b",
                &["kid-b", "kid-c"][..],
            ),
        ] {
            let config_store = SpyConfigStore::new(HashMap::from([
                ("current-kid".to_owned(), current.to_owned()),
                ("active-kids".to_owned(), active.to_owned()),
            ]));
            let services =
                build_services_with_config_and_secret(config_store, SpySecretStore::new());
            let manager = KeyRotationManager::new("cfg-id", "sec-id");
            let rotation = manager
                .rotate_key(&services, Some("kid-c".to_owned()))
                .await
                .expect("should rotate key");
            assert_eq!(
                rotation.previous_kid.as_deref(),
                Some(current),
                "{label}: should report the previous current key"
            );
            assert_eq!(
                rotation.active_kids, expected,
                "{label}: should append the key without reactivation"
            );
            assert_eq!(
                manager
                    .list_active_keys(&services)
                    .expect("should read active keys"),
                expected,
                "{label}: should store the updated active keys in order"
            );
        }
    }

    #[tokio::test]
    async fn rotate_key_rejects_explicit_kid_that_is_already_active() {
        let mut data = HashMap::new();
        data.insert("current-kid".to_owned(), "kid-b".to_owned());
        data.insert("active-kids".to_owned(), "kid-a,kid-b".to_owned());

        let config_store = SpyConfigStore::new(data);
        let secret_store = SpySecretStore::new();
        let services =
            build_services_with_config_and_secret(config_store.clone(), secret_store.clone());

        let manager = KeyRotationManager::new("cfg-id", "sec-id");
        let result = manager
            .rotate_key(&services, Some("kid-a".to_owned()))
            .await;

        assert!(
            result.is_err(),
            "should reject explicit rotation to an existing kid"
        );
        assert!(
            secret_store.creates().is_empty(),
            "should reject duplicate kids before writing private key material"
        );
        assert!(
            config_store.puts().is_empty(),
            "should reject duplicate kids before writing config store entries"
        );
    }

    #[tokio::test]
    async fn rotate_key_uniquifies_generated_kid_when_date_based_kid_is_active() {
        let base_kid = generate_date_based_kid();
        let mut data = HashMap::new();
        data.insert("current-kid".to_owned(), base_kid.clone());
        data.insert("active-kids".to_owned(), base_kid.clone());

        let config_store = SpyConfigStore::new(data);
        let secret_store = SpySecretStore::new();
        let services = build_services_with_config_and_secret(config_store, secret_store);

        let manager = KeyRotationManager::new("cfg-id", "sec-id");
        let rotation = manager
            .rotate_key(&services, None)
            .await
            .expect("should rotate with a uniquified generated kid");

        assert_ne!(
            rotation.new_kid, base_kid,
            "should not reuse an active date-based kid"
        );
        assert!(
            rotation.new_kid.starts_with(&format!("{base_kid}-")),
            "should preserve the date-based kid prefix for generated collisions"
        );
        assert!(
            rotation.active_kids.contains(&base_kid),
            "should keep the existing kid active"
        );
        assert!(
            rotation.active_kids.contains(&rotation.new_kid),
            "should add the uniquified generated kid"
        );
    }

    #[tokio::test]
    async fn deactivate_key_fails_when_only_one_key_remains() {
        let mut data = HashMap::new();
        data.insert("active-kids".to_owned(), "only-key".to_owned());
        let config_store = SpyConfigStore::new(data);
        let secret_store = SpySecretStore::new();
        let services = build_services_with_config_and_secret(config_store, secret_store);

        let manager = KeyRotationManager::new("cfg-id", "sec-id");
        let result = manager.deactivate_key(&services, "only-key").await;

        assert!(
            result.is_err(),
            "should fail to deactivate the last active key"
        );
    }

    #[tokio::test]
    async fn rotation_rolls_back_only_the_writes_that_succeeded() {
        let rollback_secret = [("sec-id".to_owned(), "rollback-kid".to_owned())];
        let rollback_jwk = [("cfg-id".to_owned(), "rollback-kid".to_owned())];
        let rows = [
            (
                "private key create",
                SpyConfigStore::new(HashMap::new()),
                SpySecretStore::with_create_failure_after(0),
                &[][..],
                &[][..],
            ),
            (
                "public JWK write",
                SpyConfigStore::with_put_failure_after(0),
                SpySecretStore::new(),
                &rollback_secret[..],
                &[][..],
            ),
            (
                "active list write",
                SpyConfigStore::with_put_failure_after(1),
                SpySecretStore::new(),
                &rollback_secret[..],
                &rollback_jwk[..],
            ),
        ];
        for (label, config, secret, expected_secret_deletes, expected_jwk_deletes) in rows {
            let services = build_services_with_config_and_secret(config.clone(), secret.clone());
            let manager = KeyRotationManager::new("cfg-id", "sec-id");
            let result = manager
                .rotate_key(&services, Some("rollback-kid".to_owned()))
                .await;
            assert!(result.is_err(), "{label}: should surface a write failure");
            assert_eq!(
                secret.deletes(),
                expected_secret_deletes,
                "{label}: should roll back only stored private material"
            );
            assert_eq!(
                config.deletes(),
                expected_jwk_deletes,
                "{label}: should roll back only a stored JWK"
            );
        }
    }

    #[tokio::test]
    async fn current_key_cannot_be_deactivated_or_deleted() {
        for (label, delete) in [("deactivate", false), ("delete", true)] {
            let config = SpyConfigStore::new(HashMap::from([
                ("current-kid".to_owned(), "kid-a".to_owned()),
                ("active-kids".to_owned(), "kid-a,kid-b".to_owned()),
            ]));
            let secret = SpySecretStore::new();
            let services = build_services_with_config_and_secret(config.clone(), secret.clone());
            let manager = KeyRotationManager::new("cfg-id", "sec-id");
            let result = if delete {
                manager.delete_key(&services, "kid-a").await
            } else {
                manager.deactivate_key(&services, "kid-a").await
            };
            assert!(result.is_err(), "{label}: should reject the current key");
            assert!(
                config.puts().is_empty(),
                "{label}: should not change active-kids"
            );
            assert!(
                config.deletes().is_empty(),
                "{label}: should not delete a JWK"
            );
            assert!(
                secret.deletes().is_empty(),
                "{label}: should not delete private material"
            );
        }
    }

    #[tokio::test]
    async fn delete_key_removes_secret_before_jwk() {
        let mut data = HashMap::new();
        data.insert("active-kids".to_owned(), "kid-a, kid-b".to_owned());
        data.insert(
            "kid-a".to_owned(),
            serde_json::json!({"kty": "OKP", "crv": "Ed25519"}).to_string(),
        );

        let operations = Arc::new(Mutex::new(Vec::new()));
        let config_store = SpyConfigStore {
            operations: Some(Arc::clone(&operations)),
            ..SpyConfigStore::new(data)
        };
        let secret_store = SpySecretStore {
            operations: Some(Arc::clone(&operations)),
            ..SpySecretStore::new()
        };
        let services = build_services_with_config_and_secret(config_store, secret_store);

        let manager = KeyRotationManager::new("cfg-id", "sec-id");
        manager
            .delete_key(&services, "kid-a")
            .await
            .expect("should delete key successfully");

        assert_eq!(
            *operations.lock().expect("should lock operations"),
            [
                "write active kids",
                "delete private key",
                "delete public JWK"
            ],
            "should deactivate the key before deleting its private material and public JWK, in order"
        );

        // After deletion, the JWK entry should be gone from the config store.
        let jwk_gone = services
            .config_store()
            .get(&crate::request_signing::JWKS_STORE_NAME, "kid-a");
        assert!(
            jwk_gone.is_err(),
            "should remove JWK from the config store after deletion"
        );
    }
}
