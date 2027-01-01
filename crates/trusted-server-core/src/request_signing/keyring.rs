//! Operator-owned request-signing keys and their immutable serving projection.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use ed25519_dalek::{SigningKey, VerifyingKey};
use error_stack::{Report, ensure};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    Keypair, generate_date_based_kid, kid_is_creatable, signing::parse_ed25519_signing_key,
};
use crate::error::TrustedServerError;
use crate::platform::{PlatformSecretStore, StoreName};
use crate::settings::Settings;

/// Reserved secret in the default application secret store.
pub const KEYRING_SECRET: &str = "request_signing_keys";
/// Maximum encoded size, including inactive entries.
pub const MAX_KEYRING_BYTES: usize = 4096;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    kid: String,
    active: bool,
    seed: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    version: u8,
    current: String,
    keys: Vec<Entry>,
}

/// Private operator state. Only explicit encoding exposes the secret document.
pub struct SigningKeyring(Document);

/// Serving state keeps only the current private key and active public keys.
pub struct SigningSnapshot {
    pub(super) current: String,
    pub(super) signer: SigningKey,
    pub(super) active: BTreeMap<String, VerifyingKey>,
}

fn invalid(message: &str) -> TrustedServerError {
    TrustedServerError::Configuration {
        message: message.to_owned(),
    }
}

impl SigningKeyring {
    /// Read and validate a version-one secret without quoting input in errors.
    ///
    /// # Errors
    /// Rejects oversized, malformed or inconsistent documents.
    ///
    /// # Examples
    /// ```
    /// use trusted_server_core::request_signing::SigningKeyring;
    /// assert!(SigningKeyring::parse(b"invalid").is_err());
    /// ```
    pub fn parse(bytes: &[u8]) -> Result<Self, Report<TrustedServerError>> {
        ensure!(
            bytes.len() <= MAX_KEYRING_BYTES,
            invalid("signing keyring exceeds 4096 bytes")
        );
        // Serde also deserializes positional arrays into structs. Enforce objects
        // first, then deserialize the original bytes to reject duplicate fields.
        let shape: serde_json::Value = serde_json::from_slice(bytes)
            .map_err(|_| Report::new(invalid("invalid signing keyring document")))?;
        ensure!(
            shape
                .get("keys")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|keys| keys.iter().all(serde_json::Value::is_object)),
            invalid("expected a signing keyring object with key objects")
        );
        let doc: Document = serde_json::from_slice(bytes)
            .map_err(|_| Report::new(invalid("invalid signing keyring document")))?;
        ensure!(
            doc.version == 1,
            invalid("unsupported signing keyring version")
        );
        let mut ids = BTreeSet::new();
        let mut seeds = BTreeSet::new();
        for entry in &doc.keys {
            ensure!(
                kid_is_creatable(&entry.kid) && ids.insert(&entry.kid),
                invalid("invalid or duplicate signing key ID")
            );
            ensure!(
                seeds.insert(&entry.seed),
                invalid("duplicate signing key material")
            );
            parse_ed25519_signing_key(entry.seed.as_bytes())?;
        }
        ensure!(
            doc.keys
                .iter()
                .any(|entry| entry.kid == doc.current && entry.active),
            invalid("signing keyring requires an active current key")
        );
        Ok(Self(doc))
    }

    /// Create the first active key for a new deployment.
    ///
    /// # Errors
    /// Rejects invalid key IDs.
    ///
    /// # Examples
    /// ```
    /// use trusted_server_core::request_signing::SigningKeyring;
    /// let ring = SigningKeyring::initialize(Some("first".to_owned())).expect("should initialize");
    /// assert_eq!(ring.current(), "first");
    /// ```
    pub fn initialize(kid: Option<String>) -> Result<Self, Report<TrustedServerError>> {
        let mut ring = Self(Document {
            version: 1,
            current: String::new(),
            keys: Vec::new(),
        });
        ring.rotate(kid)?;
        Ok(ring)
    }

    /// Return the ID used for new signatures.
    #[must_use]
    pub fn current(&self) -> &str {
        &self.0.current
    }

    /// Add a fresh key and preserve all earlier active keys.
    ///
    /// # Errors
    /// Rejects invalid IDs, IDs still in the keyring, and oversized results.
    ///
    /// # Examples
    /// ```
    /// use trusted_server_core::request_signing::SigningKeyring;
    /// let mut ring = SigningKeyring::initialize(None).expect("should initialize");
    /// ring.rotate(None).expect("should rotate twice in one day");
    /// ```
    pub fn rotate(&mut self, kid: Option<String>) -> Result<(), Report<TrustedServerError>> {
        let exists = |id: &str| self.0.keys.iter().any(|entry| entry.kid == id);
        let kid = kid.unwrap_or_else(|| {
            let date = generate_date_based_kid();
            if exists(&date) {
                format!("{date}-{}", Uuid::new_v4().simple())
            } else {
                date
            }
        });
        ensure!(kid_is_creatable(&kid), invalid("invalid signing key ID"));
        ensure!(!exists(&kid), invalid("signing key ID already exists"));
        self.0.keys.push(Entry {
            kid: kid.clone(),
            active: true,
            seed: STANDARD.encode(Keypair::generate().signing_key.as_bytes()),
        });
        let previous = std::mem::replace(&mut self.0.current, kid);
        // Each future soft retirement expands JSON true to false by one byte.
        let reserve = self
            .0
            .keys
            .iter()
            .filter(|key| key.active && key.kid != self.0.current)
            .count();
        if let Err(error) = self.encode().and_then(|bytes| {
            ensure!(
                bytes.len() + reserve <= MAX_KEYRING_BYTES,
                invalid("signing keyring lacks space to retain retired keys")
            );
            Ok(())
        }) {
            self.0.current = previous;
            self.0.keys.pop();
            return Err(error);
        }
        Ok(())
    }

    /// Retire a previous key, optionally removing its saved material.
    ///
    /// # Errors
    /// Rejects current and unknown IDs.
    ///
    /// # Examples
    /// ```
    /// use trusted_server_core::request_signing::SigningKeyring;
    /// let mut ring = SigningKeyring::initialize(Some("first".to_owned())).expect("should initialize");
    /// assert!(ring.deactivate("first",false).is_err());
    /// ```
    pub fn deactivate(
        &mut self,
        kid: &str,
        delete: bool,
    ) -> Result<(), Report<TrustedServerError>> {
        ensure!(
            kid != self.current(),
            invalid("cannot retire current signing key; rotate first")
        );
        let index = self
            .0
            .keys
            .iter()
            .position(|key| key.kid == kid)
            .ok_or_else(|| Report::new(invalid("unknown signing key ID")))?;
        if delete {
            self.0.keys.remove(index);
        } else if self.0.keys[index].active {
            // JSON false is one byte longer than true. Preserve the original
            // document if retirement would exceed the provider limit.
            self.0.keys[index].active = false;
            if let Err(error) = self.encode() {
                self.0.keys[index].active = true;
                return Err(error);
            }
        }
        Ok(())
    }

    /// Encode private bytes for the operator's secret provider.
    ///
    /// # Errors
    /// Rejects serialization failures and oversized output.
    ///
    /// # Examples
    /// ```
    /// use trusted_server_core::request_signing::SigningKeyring;
    /// let ring = SigningKeyring::initialize(None).expect("should initialize");
    /// assert!(ring.encode().is_ok());
    /// ```
    pub fn encode(&self) -> Result<Vec<u8>, Report<TrustedServerError>> {
        let bytes = serde_json::to_vec(&self.0)
            .map_err(|_| Report::new(invalid("cannot encode signing keyring")))?;
        ensure!(
            bytes.len() <= MAX_KEYRING_BYTES,
            invalid("signing keyring exceeds 4096 bytes")
        );
        Ok(bytes)
    }
}

impl SigningSnapshot {
    /// Validate a provider secret and discard inactive and superseded private keys.
    ///
    /// # Errors
    /// Rejects invalid keyrings as described by [`SigningKeyring::parse`].
    ///
    /// # Examples
    /// ```
    /// use trusted_server_core::request_signing::SigningSnapshot;
    /// assert!(SigningSnapshot::parse(&[]).is_err());
    /// ```
    pub fn parse(bytes: &[u8]) -> Result<Arc<Self>, Report<TrustedServerError>> {
        let SigningKeyring(doc) = SigningKeyring::parse(bytes)?;
        let mut active = BTreeMap::new();
        let mut signer = None;
        for entry in doc.keys.into_iter().filter(|entry| entry.active) {
            let key = parse_ed25519_signing_key(entry.seed.as_bytes())?;
            if entry.kid == doc.current {
                signer = Some(key.clone());
            }
            active.insert(entry.kid, key.verifying_key());
        }
        let signer = signer.ok_or_else(|| Report::new(invalid("missing current signing key")))?;
        Ok(Arc::new(Self {
            current: doc.current,
            signer,
            active,
        }))
    }

    /// Load the selected Worker or Spin startup secret without legacy fallback.
    ///
    /// # Errors
    /// Returns a sanitized configuration error for missing or invalid state.
    ///
    /// # Examples
    /// ```ignore
    /// let snapshot = SigningSnapshot::load(&settings, &secret_store, &store_name)?;
    /// ```
    pub fn load(
        settings: &Settings,
        store: &dyn PlatformSecretStore,
        name: &StoreName,
    ) -> Result<Option<Arc<Self>>, Report<TrustedServerError>> {
        if !settings
            .request_signing
            .as_ref()
            .is_some_and(|signing| signing.keyring)
        {
            return Ok(None);
        }
        let bytes = store
            .get_bytes(name, KEYRING_SECRET)
            .map_err(|_| Report::new(invalid("missing request_signing_keys secret")))?;
        Self::parse(&bytes).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::test_support::noop_services;
    use crate::request_signing::{RequestSigner, get_active_jwks, verify_signature};
    use serde_json::json;

    #[test]
    fn rejects_inconsistent_keyrings_without_disclosing_input() {
        let seed = STANDARD.encode([7; 32]);
        let entry = json!({"kid":"first","active":true,"seed":seed});
        let valid = json!({"version":1,"current":"first","keys":[entry]});
        let positional = json!([1, "first", [entry]]);
        assert!(
            SigningKeyring::parse(positional.to_string().as_bytes()).is_err(),
            "should reject positional documents"
        );
        for (field, value) in [
            ("keys", json!([["first", true, seed]])),
            ("version", json!(2)),
            ("current", json!("missing")),
            ("extra", json!("unexpected")),
            ("keys", json!([entry, entry])),
            (
                "keys",
                json!([entry,{"kid":"second","active":true,"seed":seed}]),
            ),
            ("keys", json!([{"kid":"first","active":false,"seed":seed}])),
            ("keys", json!([{"kid":"first","active":true,"seed":"bad"}])),
            (
                "keys",
                json!([{"kid":"first","active":true,"seed":STANDARD.encode([1;31])}]),
            ),
        ] {
            let mut doc = valid.clone();
            doc[field] = value;
            let error = SigningSnapshot::parse(doc.to_string().as_bytes())
                .err()
                .expect("should reject inconsistent fields");
            assert!(
                !format!("{error:?}").contains(&seed),
                "should redact secrets"
            );
        }
        let mut bytes = valid.to_string().into_bytes();
        bytes.resize(MAX_KEYRING_BYTES, b' ');
        assert!(
            SigningSnapshot::parse(&bytes).is_ok(),
            "should admit the exact size limit"
        );
        bytes.push(b' ');
        assert!(
            SigningSnapshot::parse(&bytes).is_err(),
            "should reject even one extra byte"
        );
    }

    #[test]
    fn rotation_reserves_space_for_every_soft_retirement() {
        let mut ids = vec!["a".repeat(102)];
        ids.extend((1..19).map(|i| format!("k{i:a<118}")));
        let mut ring = SigningKeyring::initialize(Some(ids[0].clone())).expect("should initialize");
        for id in &ids[1..] {
            ring.rotate(Some(id.clone()))
                .expect("should add previous key");
        }
        let before = ring.encode().expect("should encode");
        assert!(
            ring.rotate(Some("z".repeat(110))).is_err(),
            "should reject a rotation that leaves too little space for retirement"
        );
        assert_eq!(
            ring.encode().expect("should encode"),
            before,
            "should preserve the previous keyring"
        );
        ring.rotate(Some("z".repeat(109)))
            .expect("should accept the exact retirement budget");
        for id in ids {
            ring.deactivate(&id, false)
                .expect("should retire without deleting");
        }
        assert_eq!(
            ring.encode().expect("should encode").len(),
            MAX_KEYRING_BYTES,
            "should fit all retained keys"
        );
    }

    #[test]
    fn reload_preserves_overlap_and_retires_the_old_signature() {
        let mut ring =
            SigningKeyring::initialize(Some("first".to_owned())).expect("should initialize");
        let reload = |ring: &SigningKeyring| {
            let bytes = ring.encode().expect("should encode");
            let snapshot = SigningSnapshot::parse(&bytes).expect("should load");
            noop_services().with_signing_snapshot(Some(&snapshot))
        };
        let first = RequestSigner::from_services(&reload(&ring)).expect("should load first signer");
        let signature = first.sign(b"message").expect("should sign");
        ring.rotate(Some("second".to_owned()))
            .expect("should rotate");
        let overlap = reload(&ring);
        let second = RequestSigner::from_services(&overlap).expect("should load second signer");
        assert_eq!(second.kid, "second", "should select new signer");
        assert!(
            matches!(
                verify_signature(b"message", &signature, "first", &overlap),
                Ok(true)
            ),
            "should accept first signature"
        );
        let current = second
            .sign(b"message")
            .expect("should sign with second key");
        ring.deactivate("first", false).expect("should retire");
        let retired = reload(&ring);
        assert!(
            !matches!(
                verify_signature(b"message", &signature, "first", &retired),
                Ok(true)
            ),
            "should reject retired key"
        );
        assert!(
            matches!(
                verify_signature(b"message", &current, "second", &retired),
                Ok(true)
            ),
            "should still accept current signature"
        );
        let public: serde_json::Value =
            serde_json::from_str(&get_active_jwks(&retired).expect("should discover"))
                .expect("should parse");
        assert_eq!(
            public["keys"].as_array().expect("should have keys").len(),
            1,
            "should publish one key"
        );
        assert_eq!(
            public["keys"][0]["kid"], "second",
            "should publish only current key after retirement"
        );
        assert!(
            public["keys"][0].get("d").is_none(),
            "should omit private data"
        );
    }
}
