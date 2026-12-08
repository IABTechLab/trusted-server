//! Discovery endpoint for trusted-server.
//!
//! This module provides a standardized discovery mechanism similar to the IAB's
//! Data Subject Rights framework. The `.well-known/trusted-server.json` endpoint
//! allows partners to discover JWKS keys for signature verification.

use serde::Serialize;

/// Main discovery document returned by `.well-known/trusted-server.json`
#[derive(Debug, Serialize)]
pub struct TrustedServerDiscovery {
    /// Version of the discovery document format
    pub version: String,

    /// JSON Web Key Set containing public keys for signature verification
    pub jwks: serde_json::Value,
}

impl TrustedServerDiscovery {
    /// Creates a new discovery document with the given JWKS
    #[must_use]
    pub fn new(jwks_value: serde_json::Value) -> Self {
        Self {
            version: "1.0".to_owned(),
            jwks: jwks_value,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn discovery_serializes_version_and_jwks() {
        let jwks =
            json!({"keys": [{"kty": "OKP", "kid": "test-key", "crv": "Ed25519", "x": "test_key"}]});
        let discovery = TrustedServerDiscovery::new(jwks.clone());
        assert_eq!(
            discovery.version, "1.0",
            "should build a version 1.0 discovery document"
        );
        assert!(
            discovery.jwks.is_object(),
            "should own the JWKS as a JSON object"
        );

        let serialized =
            serde_json::to_string(&discovery).expect("should serialize discovery document");
        let parsed: serde_json::Value =
            serde_json::from_str(&serialized).expect("should parse emitted JSON");
        assert_eq!(parsed["version"], "1.0", "should publish version 1.0");
        assert_eq!(
            parsed["jwks"], jwks,
            "should publish the keys array with the supplied key ID"
        );
        assert!(
            parsed.get("endpoints").is_none(),
            "should not publish an endpoints field"
        );
    }
}
