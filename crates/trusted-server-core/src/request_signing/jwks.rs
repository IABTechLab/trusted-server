//! JSON Web Key Set (JWKS) management.
//!
//! This module provides functionality for generating, storing, and retrieving
//! Ed25519 keypairs in JWK format for request signing.

use ed25519_dalek::{SigningKey, VerifyingKey};
use error_stack::{Report, ResultExt as _};
use jose_jwk::{
    Jwk, Key, Okp, OkpCurves, Parameters,
    jose_jwa::{Algorithm, Signing},
};
use rand::rngs::OsRng;

use crate::error::TrustedServerError;
use crate::platform::RuntimeServices;
use crate::request_signing::{JWKS_STORE_NAME, read_active_kids};

/// An Ed25519 keypair used for request signing.
pub struct Keypair {
    pub signing_key: SigningKey,
    pub verifying_key: VerifyingKey,
}

impl Keypair {
    /// Generate a new random Ed25519 keypair.
    #[must_use]
    pub fn generate() -> Self {
        let mut csprng = OsRng;

        let signing_key = SigningKey::generate(&mut csprng);
        let verifying_key = signing_key.verifying_key();

        Self {
            signing_key,
            verifying_key,
        }
    }

    /// Produce a public JWK from the verifying key, tagged with the given `kid`.
    #[must_use]
    pub fn get_jwk(&self, kid: String) -> Jwk {
        public_jwk(&self.verifying_key, kid)
    }
}

fn public_jwk(key: &VerifyingKey, kid: String) -> Jwk {
    let public_key_bytes = key.as_bytes();

    let okp = Okp {
        crv: OkpCurves::Ed25519,
        x: public_key_bytes.to_vec().into(),
        d: None,
    };

    Jwk {
        key: Key::Okp(okp),
        prm: Parameters {
            kid: Some(kid),
            alg: Some(Algorithm::Signing(Signing::EdDsa)),
            ..Default::default()
        },
    }
}

/// Retrieves active JSON Web Keys from the config store.
///
/// Reads the `active-kids` entry from the platform config store, then fetches
/// each referenced JWK and assembles a JWKS JSON document.
///
/// # Errors
///
/// Returns [`TrustedServerError::Configuration`] if the config store is
/// unavailable, the `active-kids` key is missing, or any referenced JWK entry
/// cannot be read. The underlying [`crate::platform::PlatformError`] is
/// preserved as context in the error chain.
pub fn get_active_jwks(services: &RuntimeServices) -> Result<String, Report<TrustedServerError>> {
    if let Some(snapshot) = &services.signing_snapshot {
        let keys: Vec<_> = snapshot
            .active
            .iter()
            .map(|(kid, key)| public_jwk(key, kid.clone()))
            .collect();
        return Ok(serde_json::json!({"keys":keys}).to_string());
    }
    let active_kids = read_active_kids(services)?;
    let mut jwks = Vec::new();
    for kid in active_kids {
        let jwk = services
            .config_store()
            .get(&JWKS_STORE_NAME, &kid)
            .change_context(TrustedServerError::Configuration {
                message: format!("failed to get JWK for kid: {kid}"),
            })?;
        let mut public: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&jwk)
            .map_err(|_| {
                Report::new(TrustedServerError::Configuration {
                    message: "invalid stored signing JWK".to_owned(),
                })
            })?;
        public.retain(|field, _| {
            matches!(
                field.as_str(),
                "kty" | "crv" | "x" | "kid" | "alg" | "use" | "key_ops"
            )
        });
        jwks.push(public);
    }

    Ok(serde_json::json!({"keys":jwks}).to_string())
}

#[cfg(test)]
mod tests {
    use crate::platform::test_support::HashMapConfigStore;
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use ed25519_dalek::{Signer as _, Verifier as _};
    use error_stack::Report;
    use std::collections::HashMap;

    use crate::platform::{
        PlatformConfigStore, PlatformError, StoreId, StoreName,
        test_support::build_services_with_config,
    };

    use super::*;

    // ---------------------------------------------------------------------------
    // Test doubles
    // ---------------------------------------------------------------------------

    struct FailingConfigStore;

    #[async_trait::async_trait(?Send)]
    impl PlatformConfigStore for FailingConfigStore {
        fn get(
            &self,
            _store_name: &StoreName,
            _key: &str,
        ) -> Result<String, Report<PlatformError>> {
            Err(Report::new(PlatformError::ConfigStore))
        }

        async fn put(
            &self,
            _store_id: &StoreId,
            _key: &str,
            _value: &str,
        ) -> Result<(), Report<PlatformError>> {
            Err(Report::new(PlatformError::ConfigStore))
        }

        async fn delete(
            &self,
            _store_id: &StoreId,
            _key: &str,
        ) -> Result<(), Report<PlatformError>> {
            Err(Report::new(PlatformError::ConfigStore))
        }
    }

    // ---------------------------------------------------------------------------
    // Tests
    // ---------------------------------------------------------------------------

    #[test]
    fn legacy_discovery_only_forwards_public_fields() {
        let key = Keypair::generate().get_jwk("first".to_owned());
        let public = serde_json::to_value(key).expect("should encode JWK");
        let mut stored = public.clone();
        stored["d"] = serde_json::json!("private");
        stored["seed"] = serde_json::json!("private");
        let services = build_services_with_config(HashMapConfigStore::new(HashMap::from([
            ("active-kids".to_owned(), "first".to_owned()),
            ("first".to_owned(), stored.to_string()),
        ])));
        let discovery: serde_json::Value =
            serde_json::from_str(&get_active_jwks(&services).expect("should discover"))
                .expect("should parse");
        assert_eq!(
            discovery,
            serde_json::json!({"keys":[public]}),
            "should remove private and unrelated fields"
        );
    }

    #[test]
    fn get_active_jwks_fails_with_configuration_error_when_store_unavailable() {
        let services = build_services_with_config(FailingConfigStore);
        let result = get_active_jwks(&services);

        assert!(
            result.is_err(),
            "should fail when config store is unavailable"
        );
        let err = result.expect_err("should be an error");
        assert!(
            err.contains::<TrustedServerError>(),
            "should surface as TrustedServerError"
        );
        assert!(
            err.contains::<PlatformError>(),
            "should preserve platform error context in the error chain"
        );
    }

    #[test]
    fn published_jwk_matches_the_generated_signing_key() {
        let keypair = Keypair::generate();
        let jwk = keypair.get_jwk("test-kid".to_owned());
        let published = serde_json::to_value(jwk).expect("should serialize public JWK");

        assert_eq!(
            published["kid"], "test-kid",
            "should publish the requested kid"
        );
        assert_eq!(published["alg"], "EdDSA", "should publish the algorithm");
        assert_eq!(published["kty"], "OKP", "should publish an OKP key");
        assert_eq!(
            published["crv"], "Ed25519",
            "should publish the Ed25519 curve"
        );
        assert!(
            published.get("d").is_none(),
            "should omit the private key component"
        );

        let public_bytes: [u8; 32] = URL_SAFE_NO_PAD
            .decode(published["x"].as_str().expect("should publish x as text"))
            .expect("should decode the public key")
            .try_into()
            .expect("should publish a 32-byte Ed25519 public key");
        let verifying_key =
            VerifyingKey::from_bytes(&public_bytes).expect("should publish a valid Ed25519 key");
        let message = b"test message";
        let signature = keypair.signing_key.sign(message);
        assert!(
            verifying_key.verify(message, &signature).is_ok(),
            "should verify a signature made by the corresponding generated private key"
        );
    }
}
