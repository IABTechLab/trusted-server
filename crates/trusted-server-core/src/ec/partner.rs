//! Partner validation helpers and API key hashing.
//!
//! Provides source-domain normalization for EC partner configuration and
//! API key hashing. The partner registry is in [`super::registry`].

use sha2::{Digest as _, Sha256};

/// Maximum allowed length for partner source domains.
const MAX_SOURCE_DOMAIN_LENGTH: usize = 255;

/// Normalizes a partner source domain for use as the canonical EC partner key.
///
/// The returned value is lowercase ASCII with any trailing dot removed. It is
/// suitable for matching `OpenRTB` EID `source` values and for use as the EC KV
/// `ids` map key.
///
/// # Errors
///
/// Returns a descriptive error when the value is not a plain hostname.
pub fn normalize_partner_source_domain(source_domain: &str) -> Result<String, String> {
    let trimmed = source_domain.trim();
    if trimmed.is_empty() {
        return Err("source_domain must not be empty".to_owned());
    }
    if trimmed != source_domain {
        return Err(format!(
            "source_domain must not contain leading or trailing whitespace, got: '{source_domain}'"
        ));
    }
    if trimmed.len() > MAX_SOURCE_DOMAIN_LENGTH {
        return Err(format!(
            "source_domain exceeds {MAX_SOURCE_DOMAIN_LENGTH} bytes, got: '{source_domain}'"
        ));
    }
    if !trimmed.is_ascii() {
        return Err(format!(
            "source_domain must be ASCII, got: '{source_domain}'"
        ));
    }
    if trimmed.contains("://") || trimmed.contains('/') || trimmed.contains(':') {
        return Err(format!(
            "source_domain must be a hostname without scheme, path, or port, got: '{source_domain}'"
        ));
    }

    let normalized = trimmed.trim_end_matches('.').to_ascii_lowercase();
    if normalized.is_empty() || normalized.len() > MAX_SOURCE_DOMAIN_LENGTH {
        return Err(format!("source_domain is invalid, got: '{source_domain}'"));
    }

    let mut saw_label = false;
    for label in normalized.split('.') {
        saw_label = true;
        if label.is_empty() || label.len() > 63 {
            return Err(format!(
                "source_domain has invalid label, got: '{source_domain}'"
            ));
        }

        let bytes = label.as_bytes();
        let Some(first) = bytes.first().copied() else {
            return Err(format!(
                "source_domain has invalid label, got: '{source_domain}'"
            ));
        };
        let Some(last) = bytes.last().copied() else {
            return Err(format!(
                "source_domain has invalid label, got: '{source_domain}'"
            ));
        };
        if !first.is_ascii_alphanumeric() || !last.is_ascii_alphanumeric() {
            return Err(format!(
                "source_domain has invalid label, got: '{source_domain}'"
            ));
        }
        if !bytes
            .iter()
            .copied()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return Err(format!(
                "source_domain has invalid label, got: '{source_domain}'"
            ));
        }
    }

    if !saw_label {
        return Err(format!("source_domain is invalid, got: '{source_domain}'"));
    }

    Ok(normalized)
}

/// Computes the SHA-256 hex digest of an API key.
#[must_use]
pub fn hash_api_key(api_key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(api_key.as_bytes());
    hex::encode(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_only_valid_partner_source_domains() {
        let invalid = [
            "",
            " ssp.example.com",
            "ssp.example.com ",
            "https://ssp.example.com",
            "ssp.example.com/path",
            "ssp.example.com:443",
            "bad_domain.example.com",
            "-bad.example.com",
            "bad-.example.com",
            "bad..example.com",
        ];
        for (domain, expected) in std::iter::once(("SSP.Example.Com.", Some("ssp.example.com")))
            .chain(invalid.into_iter().map(|domain| (domain, None)))
        {
            let result = normalize_partner_source_domain(domain);
            assert_eq!(
                result.as_deref().ok(),
                expected,
                "{domain:?}: should normalize valid bare domains only"
            );
        }
    }

    #[test]
    fn hash_api_key_produces_stable_distinct_digests() {
        assert_eq!(
            hash_api_key("test-key"),
            "62af8704764faf8ea82fc61ce9c4c3908b6cb97d463a634e9e587d7c885db0ef",
            "should produce the expected 64-character hex digest"
        );
        assert_eq!(
            hash_api_key("same-key"),
            hash_api_key("same-key"),
            "should produce the same hash for the same input"
        );
        assert_ne!(
            hash_api_key("key1"),
            hash_api_key("key2"),
            "should produce different hashes for different inputs"
        );
    }
}
