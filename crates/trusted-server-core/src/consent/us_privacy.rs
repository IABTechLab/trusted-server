//! US Privacy string decoder.
//!
//! Parses the legacy 4-character IAB US Privacy string (CCPA format).
//!
//! # Format
//!
//! The string is exactly 4 characters: `VNOL` where:
//! - **V** (version): always `1`
//! - **N** (notice): `Y` = given, `N` = not given, `-` = N/A
//! - **O** (opt-out of sale): `Y` = opted out, `N` = not opted out, `-` = N/A
//! - **L** (LSPA covered): `Y` = yes, `N` = no, `-` = N/A
//!
//! # References
//!
//! - [IAB US Privacy String specification](https://github.com/InteractiveAdvertisingBureau/USPrivacy/blob/master/CCPA/US%20Privacy%20String.md)

use error_stack::{Report, ResultExt as _};

use super::types::{ConsentDecodeError, PrivacyFlag, UsPrivacy};

/// Decodes a US Privacy string into a [`UsPrivacy`] struct.
///
/// # Errors
///
/// - [`ConsentDecodeError::InvalidUsPrivacy`] if the string is not exactly
///   4 characters, has an unsupported version, or contains invalid flag values.
pub fn decode_us_privacy(s: &str) -> Result<UsPrivacy, Report<ConsentDecodeError>> {
    let chars: Vec<char> = s.chars().collect();

    if chars.len() != 4 {
        return Err(Report::new(ConsentDecodeError::InvalidUsPrivacy {
            reason: format!("expected 4 characters, got {}", chars.len()),
        }));
    }

    let version = match chars[0] {
        '1' => 1_u8,
        other => {
            return Err(Report::new(ConsentDecodeError::InvalidUsPrivacy {
                reason: format!("unsupported version '{other}', expected '1'"),
            }));
        }
    };

    let notice_given =
        parse_flag(chars[1]).change_context(ConsentDecodeError::InvalidUsPrivacy {
            reason: format!("invalid notice flag '{}'", chars[1]),
        })?;

    let opt_out_sale =
        parse_flag(chars[2]).change_context(ConsentDecodeError::InvalidUsPrivacy {
            reason: format!("invalid opt-out flag '{}'", chars[2]),
        })?;

    let lspa_covered =
        parse_flag(chars[3]).change_context(ConsentDecodeError::InvalidUsPrivacy {
            reason: format!("invalid LSPA flag '{}'", chars[3]),
        })?;

    Ok(UsPrivacy {
        version,
        notice_given,
        opt_out_sale,
        lspa_covered,
    })
}

/// Parses a single US Privacy flag character.
fn parse_flag(c: char) -> Result<PrivacyFlag, Report<ConsentDecodeError>> {
    match c {
        'Y' | 'y' => Ok(PrivacyFlag::Yes),
        'N' | 'n' => Ok(PrivacyFlag::No),
        '-' => Ok(PrivacyFlag::NotApplicable),
        other => Err(Report::new(ConsentDecodeError::InvalidUsPrivacy {
            reason: format!("invalid flag character '{other}'"),
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_flag_combinations() {
        for (input, flags) in [
            ("1YNN", (PrivacyFlag::Yes, PrivacyFlag::No, PrivacyFlag::No)),
            (
                "1YYY",
                (PrivacyFlag::Yes, PrivacyFlag::Yes, PrivacyFlag::Yes),
            ),
            (
                "1---",
                (
                    PrivacyFlag::NotApplicable,
                    PrivacyFlag::NotApplicable,
                    PrivacyFlag::NotApplicable,
                ),
            ),
            ("1NYN", (PrivacyFlag::No, PrivacyFlag::Yes, PrivacyFlag::No)),
            ("1ynn", (PrivacyFlag::Yes, PrivacyFlag::No, PrivacyFlag::No)),
        ] {
            let result = decode_us_privacy(input).unwrap_or_else(|error| {
                panic!("{input}: should decode valid US Privacy string: {error:?}")
            });
            assert_eq!(result.version, 1, "{input}: should decode version");
            assert_eq!(
                (
                    result.notice_given,
                    result.opt_out_sale,
                    result.lspa_covered
                ),
                flags,
                "{input}: should decode notice, sale opt-out, and LSPA flags"
            );
        }
    }

    #[test]
    fn roundtrips_through_display() {
        for input in ["1YNN", "1YN-"] {
            let result = decode_us_privacy(input)
                .unwrap_or_else(|error| panic!("{input}: should decode: {error:?}"));
            assert_eq!(
                result.to_string(),
                input,
                "{input}: should roundtrip through Display"
            );
        }
        for (flag, expected) in [
            (PrivacyFlag::Yes, "Y"),
            (PrivacyFlag::No, "N"),
            (PrivacyFlag::NotApplicable, "-"),
        ] {
            assert_eq!(
                flag.to_string(),
                expected,
                "{flag:?}: should encode a single flag"
            );
        }
    }

    #[test]
    fn rejects_invalid_us_privacy_strings() {
        for (case, input) in [
            ("too short", "1YN"),
            ("too long", "1YNNN"),
            ("empty", ""),
            ("unsupported version", "2YNN"),
            ("invalid flag", "1XNN"),
        ] {
            let Err(error) = decode_us_privacy(input) else {
                panic!("{case}: should reject invalid US Privacy string");
            };
            assert!(
                matches!(
                    error.current_context(),
                    ConsentDecodeError::InvalidUsPrivacy { .. }
                ),
                "{case}: should report an invalid US Privacy string"
            );
        }
    }
}
