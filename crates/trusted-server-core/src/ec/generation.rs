//! Edge Cookie (EC) ID generation using HMAC.
//!
//! This module generates EC IDs from the client IP address and a configured
//! secret key.

use std::net::IpAddr;

use error_stack::{Report, ResultExt};
use hmac::{Hmac, KeyInit as _, Mac};
use rand::Rng;
use sha2::Sha256;

use crate::error::TrustedServerError;
use crate::settings::Settings;

type HmacSha256 = Hmac<Sha256>;

const ALPHANUMERIC_CHARSET: &[u8] =
    b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

/// Normalizes an IP address for stable EC ID generation.
///
/// For IPv6 addresses, masks to /64 prefix to handle Privacy Extensions
/// where devices rotate their interface identifier (lower 64 bits).
/// The first 4 segments are hex-encoded without separators.
/// IPv4 addresses are returned unchanged.
///
/// # Stability
///
/// The output format is a stable contract — EC hashes stored in KV depend
/// on it. Changing the format would invalidate all existing EC identities.
/// - **IPv4:** decimal-dotted notation (e.g. `"192.168.1.1"`)
/// - **IPv6:** first 4 segments as zero-padded lowercase hex without
///   separators (e.g. `"20010db885a30000"`)
pub(crate) fn normalize_ip(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(ipv4) => ipv4.to_string(),
        IpAddr::V6(ipv6) => {
            let segments = ipv6.segments();
            // Keep only the first 4 segments (64 bits) for /64 prefix.
            // Concatenate as zero-padded hex without separators.
            format!(
                "{:04x}{:04x}{:04x}{:04x}",
                segments[0], segments[1], segments[2], segments[3]
            )
        }
    }
}

/// Generates a random alphanumeric string of the specified length.
///
/// Fastly Compute's `wasm32-wasip1` runtime supplies OS randomness through
/// WASI for `rand::thread_rng`; the CI wasm release build verifies that this
/// entropy path remains available for the EC suffix contract.
fn generate_random_suffix(length: usize) -> String {
    let mut rng = rand::thread_rng();
    (0..length)
        .map(|_| {
            let idx = rng.gen_range(0..ALPHANUMERIC_CHARSET.len());
            ALPHANUMERIC_CHARSET[idx] as char
        })
        .collect()
}

/// Generates a fresh EC ID from a pre-captured client IP string.
///
/// Uses only the client IP (not user-agent or other headers) intentionally:
/// EC IDs are deterministic identifiers (HMAC base plus random suffix),
/// not high-entropy probabilistic identifiers. The random suffix provides
/// per-cookie uniqueness for users behind the same NAT or proxy.
///
/// Creates an HMAC-SHA256-based ID using the configured secret key and
/// the client IP address, then appends a random suffix for additional
/// uniqueness. The resulting format is `{64hex}.{6alnum}`.
///
/// **Important:** `client_ip` must be pre-normalized via [`extract_client_ip`].
/// Raw IPv6 addresses produce different hashes than their normalized /64
/// form, which would create duplicate identity graph entries.
///
/// # Errors
///
/// - [`TrustedServerError::EdgeCookie`] if HMAC generation fails
pub fn generate_ec_id(
    settings: &Settings,
    client_ip: &str,
) -> Result<String, Report<TrustedServerError>> {
    let mut mac = HmacSha256::new_from_slice(settings.ec.passphrase.expose().as_bytes())
        .change_context(TrustedServerError::EdgeCookie {
            message: "Failed to create HMAC instance".to_string(),
        })?;
    mac.update(client_ip.as_bytes());
    let hmac_hash = hex::encode(mac.finalize().into_bytes());

    // Append random 6-character alphanumeric suffix for additional uniqueness.
    let random_suffix = generate_random_suffix(6);
    let ec_id = format!("{hmac_hash}.{random_suffix}");

    log::trace!("Generated fresh EC ID: {}", super::log_id(&ec_id));

    Ok(ec_id)
}

/// Extracts the stable 64-character hex prefix from an EC ID.
///
/// Given an EC ID in `{64hex}.{6alnum}` format, returns the `{64hex}`
/// portion. If the ID does not contain a dot separator, returns the
/// entire string.
#[must_use]
pub fn ec_hash(ec_id: &str) -> &str {
    // Find the dot separator; if absent, return the entire string.
    match ec_id.find('.') {
        Some(pos) => &ec_id[..pos],
        None => ec_id,
    }
}

/// Normalizes an EC ID for use as a KV key by lowercasing the hash prefix.
///
/// `hex::encode` (used in [`generate_ec_id`]) always produces lowercase hex,
/// so internal EC IDs are already lowercase. This normalization is a
/// defense-in-depth measure for EC IDs submitted by external partners
/// (via batch sync) that may use uppercase hex.
#[must_use]
pub fn normalize_ec_id_for_kv(ec_id: &str) -> String {
    let mut parts = ec_id.splitn(2, '.');
    let hash = parts.next().unwrap_or_default();
    let suffix = parts.next().unwrap_or_default();
    format!("{}.{}", hash.to_ascii_lowercase(), suffix)
}

/// Checks whether a string is a valid 64-character hex EC hash prefix.
///
/// Used by batch sync, finalize, and other modules that handle the
/// `{64hex}` portion of an EC ID independently. Accepts both uppercase
/// and lowercase hex; callers that require a specific case should
/// normalize before comparison.
#[must_use]
pub fn is_valid_ec_hash(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Checks whether a string matches the expected EC ID format.
///
/// The format is `{64hex}.{6alnum}` where the first part is a 64-character
/// **lowercase** hex string and the second part is a 6-character alphanumeric
/// string. Only lowercase hex is accepted; callers must normalize before
/// validation to prevent duplicate KV keys from case-variant EC IDs. The HMAC
/// prefix is lowercase because it comes from `hex::encode`; the random suffix
/// allows mixed-case alphanumeric characters by construction.
#[must_use]
pub fn is_valid_ec_id(value: &str) -> bool {
    let mut parts = value.split('.');
    let Some(hmac_part) = parts.next() else {
        return false;
    };
    let Some(suffix_part) = parts.next() else {
        return false;
    };

    // Must have exactly two segments.
    if parts.next().is_some() {
        return false;
    }

    hmac_part.len() == 64
        && suffix_part.len() == 6
        && hmac_part
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && suffix_part.bytes().all(|b| b.is_ascii_alphanumeric())
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::test_support::tests::create_test_settings;

    #[test]
    fn normalizes_ipv4_and_the_ipv6_network_prefix() {
        for (ip, expected) in [
            ("192.168.1.100", "192.168.1.100"),
            ("2001:db8:85a3:0:8a2e:370:7334:1234", "20010db885a30000"),
            ("2001:db8:abcd:1:1111:2222:3333:4444", "20010db8abcd0001"),
            ("2001:db8:abcd:1:aaaa:bbbb:cccc:dddd", "20010db8abcd0001"),
        ] {
            assert_eq!(
                normalize_ip(ip.parse().expect("should parse IP")),
                expected,
                "{ip}: should normalize to the expected address prefix"
            );
        }
    }

    #[test]
    fn generate_same_ip_produces_consistent_hash_prefix() {
        let settings = create_test_settings();
        let first = generate_ec_id(&settings, "192.168.1.1").expect("should generate first EC ID");
        let second =
            generate_ec_id(&settings, "192.168.1.1").expect("should generate second EC ID");
        let other_ip =
            generate_ec_id(&settings, "192.168.1.2").expect("should generate another IP's EC ID");

        for (case, id) in [("first", &first), ("second", &second)] {
            assert!(
                is_valid_ec_id(id),
                "{case}: should generate a 64-hex digest and six-character suffix, got {id}"
            );
        }
        assert_ne!(
            ec_hash(&first),
            ec_hash(&other_ip),
            "should derive the HMAC prefix from the client IP"
        );
        assert_eq!(
            ec_hash(&first),
            ec_hash(&second),
            "same IP and passphrase should produce the same HMAC prefix"
        );
        assert_ne!(
            first, second,
            "random suffix should differ between generated EC IDs"
        );
    }

    #[test]
    fn ec_hash_extracts_prefix() {
        let digest = "a".repeat(64);
        for (id, expected) in [
            (format!("{digest}.Ab12z9"), digest.as_str()),
            ("nodot".to_owned(), "nodot"),
        ] {
            assert_eq!(
                ec_hash(&id),
                expected,
                "{id}: should extract the prefix or return the whole ID"
            );
        }
    }

    #[test]
    fn ec_hash_requires_exactly_64_hex_characters() {
        for (case, digest, valid) in [
            ("lowercase", "a".repeat(64), true),
            ("all hexadecimal digits", "0123456789abcdef".repeat(4), true),
            ("uppercase", "A".repeat(64), true),
            ("short", "a".repeat(63), false),
            ("long", "a".repeat(65), false),
            ("empty", String::new(), false),
            ("nonhex", format!("g{}", "a".repeat(63)), false),
        ] {
            assert_eq!(
                is_valid_ec_hash(&digest),
                valid,
                "{case}: should validate the EC hash"
            );
        }
    }

    #[test]
    fn ec_id_requires_a_hash_and_one_alphanumeric_suffix() {
        let digest = "a".repeat(64);
        for (case, id, valid) in [
            ("valid", format!("{digest}.Ab12z9"), true),
            ("missing suffix", digest.clone(), false),
            (
                "nonhex digest",
                format!("{}g.Ab12z9", "a".repeat(63)),
                false,
            ),
            ("nonalphanumeric suffix", format!("{digest}.ab-129"), false),
            ("extra segment", format!("{digest}.Ab12z9.zz"), false),
        ] {
            assert_eq!(
                is_valid_ec_id(&id),
                valid,
                "{case}: should validate the EC ID"
            );
        }
    }
}
