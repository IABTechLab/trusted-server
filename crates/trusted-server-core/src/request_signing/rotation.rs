//! Key rotation management for request signing.
//!
//! This module provides functionality for rotating signing keys, managing key
//! lifecycle, and storing keys via platform store primitives through
//! [`RuntimeServices`].

use std::collections::HashSet;

use base64::{Engine as _, engine::general_purpose};
use chrono::Utc;
use ed25519_dalek::SigningKey;
use error_stack::{Report, ResultExt as _};
use jose_jwk::Jwk;
use uuid::Uuid;

use super::endpoints::{validate_kid, validate_kid_format};
use super::{Keypair, parse_active_kids, read_active_kids};
use crate::error::TrustedServerError;
use crate::platform::{PlatformError, RuntimeServices, StoreId};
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
        if let Some(kid) = &kid {
            validate_kid(kid)?;
        }
        let RotationState {
            current: previous_kid,
            mut active_kids,
        } = read_rotation_state(services)?;
        let generated = kid.is_none();
        let mut new_kid = kid.unwrap_or_else(generate_date_based_kid);
        if key_exists(services, &new_kid, &active_kids)? {
            if !generated {
                return Err(Report::new(TrustedServerError::Configuration {
                    message: format!("kid '{new_kid}' already exists; choose a unique kid"),
                }));
            }
            new_kid = format!("{new_kid}-{}", Uuid::new_v4().simple());
            if key_exists(services, &new_kid, &active_kids)? {
                return Err(Report::new(TrustedServerError::Configuration {
                    message: "generated kid already exists".to_owned(),
                }));
            }
        }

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

        // Step 3: a lost response can mean active-kids already references the new pair.
        // Keep both entries for reconciliation and stop before changing current.
        let uncertain_write = |field: &str| TrustedServerError::Configuration {
            message: format!(
                "could not confirm {field} for attempted kid '{new_kid}'. Check both stores and reconcile before retrying"
            ),
        };
        active_kids.push(new_kid.clone());
        self.update_active_kids(services, &active_kids)
            .await
            .change_context_lazy(|| uncertain_write("active-kids"))?;

        // Step 4: flip current-kid last. A lost response requires reconciliation
        // before retrying, especially when this was the first activation.
        self.update_current_kid(services, &new_kid)
            .await
            .change_context_lazy(|| uncertain_write("current-kid"))?;

        Ok(KeyRotationResult {
            new_kid,
            previous_kid,
            active_kids,
            jwk,
        })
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
    /// Returns an error if `kid` is the current key, if the signing metadata is
    /// unreadable or inconsistent, or if the update fails.
    pub async fn deactivate_key(
        &self,
        services: &RuntimeServices,
        kid: &str,
    ) -> Result<(), Report<TrustedServerError>> {
        self.retire_key(services, kid, false).await.map(|_| ())
    }

    /// Return the accepted active list even before edge reads reflect the write.
    pub(super) async fn retire_key(
        &self,
        services: &RuntimeServices,
        kid: &str,
        delete: bool,
    ) -> Result<Vec<String>, Report<TrustedServerError>> {
        // Legacy identifiers may predate the lowercase-leading creation rule.
        validate_kid_format(kid)?;
        let RotationState {
            current,
            mut active_kids,
        } = read_rotation_state(services)?;
        let Some(current) = current else {
            return Err(Report::new(TrustedServerError::Configuration {
                message: "signing keys are not initialized".to_owned(),
            }));
        };
        if current == kid {
            let operation = if delete { "delete" } else { "deactivate" };
            return Err(Report::new(TrustedServerError::Configuration {
                message: format!(
                    "cannot {operation} '{kid}' because it is the current signing key; rotate first"
                ),
            }));
        }
        active_kids.retain(|key| key != kid);
        self.update_active_kids(services, &active_kids).await?;
        if !delete {
            return Ok(active_kids);
        }

        // Membership is removed first. If either delete fails, retained entries
        // cannot authorize verification. Both deletes accept 404 on retry.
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

        Ok(active_kids)
    }

    /// Delete a key after removing it from the active list.
    ///
    /// # Errors
    /// Returns an error if retirement or either store deletion fails.
    pub async fn delete_key(
        &self,
        services: &RuntimeServices,
        kid: &str,
    ) -> Result<(), Report<TrustedServerError>> {
        self.retire_key(services, kid, true).await.map(|_| ())
    }
}

fn lookup(
    services: &RuntimeServices,
    key: &str,
) -> Result<Option<String>, Report<TrustedServerError>> {
    match services.config_store().get(&JWKS_STORE_NAME, key) {
        Ok(value) => Ok(Some(value)),
        Err(error) if matches!(error.current_context(), PlatformError::ConfigEntryMissing) => {
            Ok(None)
        }
        Err(error) => Err(error.change_context(TrustedServerError::Configuration {
            message: format!("failed to read signing config entry '{key}'"),
        })),
    }
}

fn key_exists(
    services: &RuntimeServices,
    kid: &str,
    active: &[String],
) -> Result<bool, Report<TrustedServerError>> {
    Ok(active.iter().any(|key| key == kid) || lookup(services, kid)?.is_some())
}

#[derive(Default)]
struct RotationState {
    current: Option<String>,
    active_kids: Vec<String>,
}

fn read_rotation_state(
    services: &RuntimeServices,
) -> Result<RotationState, Report<TrustedServerError>> {
    match (
        lookup(services, "current-kid")?,
        lookup(services, "active-kids")?,
    ) {
        (None, None) => return Ok(RotationState::default()),
        (Some(current), Some(raw)) => {
            let active_kids = parse_active_kids(&raw);
            let mut seen = HashSet::new();
            if active_kids.contains(&current)
                && active_kids.len() == raw.split(',').count()
                && active_kids
                    .iter()
                    .all(|kid| validate_kid_format(kid).is_ok() && seen.insert(kid))
            {
                return Ok(RotationState {
                    current: Some(current),
                    active_kids,
                });
            }
        }
        _ => {}
    }
    Err(Report::new(TrustedServerError::Configuration {
        message:
            "inconsistent signing metadata; reconcile current-kid and active-kids before writing"
                .to_owned(),
    }))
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

    use crate::request_signing::handle_rotate_key;
    use crate::test_support::tests::create_test_settings;
    use edgezero_core::body::Body;
    use error_stack::Report;
    use http::{Request, StatusCode};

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
                .ok_or_else(|| Report::new(PlatformError::ConfigEntryMissing))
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
    async fn rotation_preserves_previous_active_order() {
        let config = SpyConfigStore::new(HashMap::from([
            ("current-kid".to_owned(), "kid-b".to_owned()),
            ("active-kids".to_owned(), "kid-a, kid-b".to_owned()),
        ]));
        let services = build_services_with_config_and_secret(config, SpySecretStore::new());
        let manager = KeyRotationManager::new("cfg-id", "sec-id");
        let rotation = manager
            .rotate_key(&services, Some("kid-c".to_owned()))
            .await
            .expect("should rotate key");
        assert_eq!(
            rotation.previous_kid.as_deref(),
            Some("kid-b"),
            "should report previous current key"
        );
        assert_eq!(
            rotation.active_kids,
            ["kid-a", "kid-b", "kid-c"],
            "should append the new key"
        );
        assert_eq!(
            manager
                .list_active_keys(&services)
                .expect("should read active keys"),
            rotation.active_kids,
            "should publish the active set"
        );
    }

    #[tokio::test]
    async fn inconsistent_metadata_blocks_rotation_and_retirement() {
        for (current, active) in [
            (None, Some("key-a")),
            (Some("key-a"), None),
            (Some("key-a"), Some("key-b")),
            (Some("key-a"), Some("key-a,key-a")),
            (Some("key-a"), Some("key-a,active-kids")),
        ] {
            let mut data = HashMap::new();
            if let Some(current) = current {
                data.insert("current-kid".to_owned(), current.to_owned());
            }
            if let Some(active) = active {
                data.insert("active-kids".to_owned(), active.to_owned());
            }
            let config = SpyConfigStore::new(data);
            let secret = SpySecretStore::new();
            let services = build_services_with_config_and_secret(config.clone(), secret.clone());
            let manager = KeyRotationManager::new("cfg-id", "sec-id");
            let _ = manager
                .rotate_key(&services, Some("key-c".to_owned()))
                .await
                .expect_err("should reject inconsistent metadata");
            let _ = manager
                .delete_key(&services, "key-c")
                .await
                .expect_err("should refuse deletion");
            assert!(
                config.puts().is_empty() && secret.creates().is_empty(),
                "should not publish keys"
            );
            assert!(
                config.deletes().is_empty() && secret.deletes().is_empty(),
                "should not remove keys"
            );
        }
    }

    #[tokio::test]
    async fn reserved_kids_are_never_key_entries() {
        let config = SpyConfigStore::new(HashMap::from([
            ("current-kid".to_owned(), "key-a".to_owned()),
            ("active-kids".to_owned(), "key-a".to_owned()),
        ]));
        let services = build_services_with_config_and_secret(config.clone(), SpySecretStore::new());
        let manager = KeyRotationManager::new("cfg-id", "sec-id");
        for kid in ["current-kid", "active-kids"] {
            assert!(
                !crate::request_signing::kid_is_creatable(kid),
                "should reserve {kid}"
            );
            let _ = manager
                .delete_key(&services, kid)
                .await
                .expect_err("should protect metadata from deletion");
            let _ = manager
                .deactivate_key(&services, kid)
                .await
                .expect_err("should protect metadata from deactivation");
        }
        assert!(
            config.puts().is_empty() && config.deletes().is_empty(),
            "should preserve metadata"
        );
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
        data.insert("current-kid".to_owned(), "only-key".to_owned());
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
    async fn uncertain_activation_reports_the_generated_kid_without_claiming_success() {
        let settings = create_test_settings();
        for (writes, field) in [(1, "active-kids"), (2, "current-kid")] {
            let config = SpyConfigStore::with_put_failure_after(writes);
            let services =
                build_services_with_config_and_secret(config.clone(), SpySecretStore::new());
            let request = Request::post("/_ts/admin/keys/rotate")
                .body(Body::empty())
                .expect("should build automatic rotation request");

            let response = handle_rotate_key(&settings, &services, request)
                .await
                .expect("should return a rotation response");

            assert_eq!(
                response.status(),
                StatusCode::INTERNAL_SERVER_ERROR,
                "should report uncertain activation"
            );
            let bytes = response
                .into_body()
                .into_bytes()
                .expect("should have response bytes");
            let body: serde_json::Value =
                serde_json::from_slice(&bytes).expect("should return JSON");
            assert_eq!(body["success"], false, "should not claim success");
            assert_eq!(body["new_kid"], "", "should not claim a new current key");
            let attempted = &config.puts()[0].1;
            let error = body["error"].as_str().expect("should explain recovery");
            assert!(
                error.contains(&format!("{field} for attempted kid '{attempted}'"))
                    && error.contains("reconcile before retrying"),
                "should identify the stored pair and advise reconciliation"
            );
        }
    }

    #[tokio::test]
    async fn rotation_rolls_back_the_secret_only_before_active_list_publication() {
        let rollback_secret = [("sec-id".to_owned(), "rollback-kid".to_owned())];
        let rows = [
            (
                "private key create",
                SpyConfigStore::new(HashMap::new()),
                SpySecretStore::with_create_failure_after(0),
                &[][..],
            ),
            (
                "public JWK write",
                SpyConfigStore::with_put_failure_after(0),
                SpySecretStore::new(),
                &rollback_secret[..],
            ),
            (
                "active list write",
                SpyConfigStore::with_put_failure_after(1),
                SpySecretStore::new(),
                &[][..],
            ),
        ];
        for (label, config, secret, expected_secret_deletes) in rows {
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
            assert!(
                config.deletes().is_empty(),
                "{label}: should preserve published JWKs"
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
        data.insert("current-kid".to_owned(), "kid-b".to_owned());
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
