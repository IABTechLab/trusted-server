//! GPP (Global Privacy Platform) string decoder.
//!
//! Thin wrapper around the [`iab_gpp`] crate that maps decoded GPP data into
//! our [`GppConsent`] domain type. The `iab_gpp` crate handles the heavy
//! lifting of GPP v1 string parsing and section decoding; this module:
//!
//! 1. Parses the raw `__gpp` cookie value via [`iab_gpp::v1::GPPString`].
//! 2. Extracts the header-level section IDs.
//! 3. If the EU TCF v2.2 section is present, decodes it via our own
//!    [`super::tcf::decode_tc_string`] (for consistency with standalone
//!    `euconsent-v2` decoding).
//!
//! # Why wrap `iab_gpp`?
//!
//! - Isolates external dependency behind our own types.
//! - Allows fallback/replacement without touching callers.
//! - Maps `iab_gpp` errors into our [`ConsentDecodeError`] hierarchy.
//!
//! # References
//!
//! - [IAB GPP specification](https://github.com/InteractiveAdvertisingBureau/Global-Privacy-Platform)
//! - [`iab_gpp` crate docs](https://docs.rs/iab_gpp)

use error_stack::Report;
use iab_gpp::sections::Section;
use iab_gpp::sections::us_common::{Consent, OptOut};
use iab_gpp::sections::usnat::Core as UsNatCore;

use super::types::{ConsentDecodeError, GppConsent, TcfConsent};

/// Maximum length of a raw GPP string before parsing.
///
/// GPP strings are typically larger than standalone TC strings because they
/// encode multiple sections. This limit prevents malicious cookies from
/// triggering large allocations in the `iab_gpp` parser.
const MAX_GPP_STRING_LEN: usize = 8192;

/// Minimum valid value in `__gpp_sid` (`-1` = no section applies per GPP CMP API).
const MIN_GPP_SID: i32 = -1;

/// Maximum valid value in `__gpp_sid` (upper bound of `u16` section IDs).
const MAX_GPP_SID: i32 = u16::MAX as i32;

/// Maximum number of `applicableSections` entries a posted consent snapshot
/// may carry.
const MAX_POSTED_GPP_SECTIONS: usize = 32;

/// Whether `id` is a valid `applicableSections` entry: a section ID up to
/// 65535, `-1` when no section applies, or the `0` stub value.
#[must_use]
pub(crate) fn is_applicable_gpp_section(id: i32) -> bool {
    (MIN_GPP_SID..=MAX_GPP_SID).contains(&id)
}

/// Whether a GPP string posted by a browser CMP snapshot may replace the
/// request's `__gpp` cookie.
///
/// A posted snapshot replaces authoritative request consent, so the string
/// must be cookie-safe, at most [`MAX_GPP_STRING_LEN`] bytes, and every
/// declared section must decode, the embedded EU TCF string included. Cookie
/// parsing deliberately remains best-effort.
#[must_use]
pub(crate) fn valid_posted_gpp_string(value: &str) -> bool {
    if value.is_empty()
        || value.len() > MAX_GPP_STRING_LEN
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._~=-".contains(&byte))
    {
        return false;
    }
    let Ok(parsed) = iab_gpp::v1::GPPString::parse_str(value) else {
        return false;
    };
    parsed
        .section_ids()
        .all(|id| parsed.decode_section(*id).is_ok())
        && parsed
            .section(iab_gpp::sections::SectionId::TcfEuV2)
            .is_none_or(|tcf| super::tcf::decode_tc_string(tcf).is_ok())
}

/// Whether `applicableSections` posted by a browser CMP snapshot may replace
/// the request's `__gpp_sid` cookie: at most 32 entries, each one accepted by
/// [`is_applicable_gpp_section`].
#[must_use]
pub(crate) fn valid_posted_gpp_sections(sections: &[i32]) -> bool {
    sections.len() <= MAX_POSTED_GPP_SECTIONS
        && sections.iter().all(|&id| is_applicable_gpp_section(id))
}

/// GPP section ID for EU TCF v2.2.
pub(crate) const GPP_SECTION_ID_TCF_EU_V2: u16 = 2;

/// Classification of a CMP's `applicableSections` list (`__gpp_sid` cookie).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GppApplicability {
    /// `[-1]` — CMP explicitly declared that no GPP section applies.
    NoneApplicable,
    /// Absent, `[0]`, or contradictory sentinel-only list — fall back to the
    /// section IDs encoded in the GPP header.
    FallbackToHeader,
    /// One or more explicit positive section IDs (`1..=65535`).
    Explicit(Vec<u16>),
}

/// Classifies parsed `__gpp_sid` entries into governing-section semantics.
#[must_use]
pub(crate) fn classify_applicable_sections(sections: Option<&[i32]>) -> GppApplicability {
    let Some(sections) = sections.filter(|s| !s.is_empty()) else {
        return GppApplicability::FallbackToHeader;
    };

    if sections.iter().all(|&id| id == -1) {
        return GppApplicability::NoneApplicable;
    }

    if sections.iter().all(|&id| id == 0) {
        return GppApplicability::FallbackToHeader;
    }

    let positive: Vec<u16> = sections
        .iter()
        .copied()
        .filter_map(|id| u16::try_from(id).ok().filter(|&v| v > 0))
        .collect();

    if positive.is_empty() {
        // Contradictory sentinel-only mix (e.g. `[-1, 0]`): fall back safely.
        GppApplicability::FallbackToHeader
    } else {
        GppApplicability::Explicit(positive)
    }
}

/// Resolves the effective GPP section IDs forwarded in `regs.gpp_sid`.
///
/// - [`GppApplicability::NoneApplicable`] resolves to `[-1]`.
/// - [`GppApplicability::Explicit`] resolves to the positive CMP section IDs
///   (stray sentinels already dropped by classification).
/// - [`GppApplicability::FallbackToHeader`] resolves to the decoded header
///   section IDs when available, otherwise `None`. The `0` stub value names
///   no section, so it behaves exactly like an absent `__gpp_sid`.
///
/// `header_section_ids` is `None` when `__gpp` is absent, undecodable, or not
/// decoded (proxy mode).
#[must_use]
pub(crate) fn resolve_gpp_section_ids(
    applicability: &GppApplicability,
    header_section_ids: Option<&[u16]>,
) -> Option<Vec<i32>> {
    match applicability {
        GppApplicability::NoneApplicable => Some(vec![-1]),
        GppApplicability::Explicit(ids) => {
            if let Some(header) = header_section_ids
                && !ids.iter().any(|id| header.contains(id))
            {
                log::info!(
                    "__gpp_sid {ids:?} shares no section with __gpp header {header:?}; header GPP signals ignored"
                );
            }
            Some(ids.iter().copied().map(i32::from).collect())
        }
        GppApplicability::FallbackToHeader => {
            header_section_ids.map(|header| header.iter().copied().map(i32::from).collect())
        }
    }
}

/// Returns whether a non-empty `regs.gpp_sid` list excludes EU TCF (section 2).
///
/// Prebid Server (PBS-Go `gdpr.GetGDPR`) treats a non-empty `regs.gpp_sid` as
/// authoritative for GDPR applicability and ignores `regs.gdpr` when it lacks
/// section 2, so such a list conflicts with a `regs.gdpr = 1` signal.
#[must_use]
pub(crate) fn gpp_sid_excludes_tcf_eu(gpp_section_ids: Option<&[i32]>) -> bool {
    gpp_section_ids
        .is_some_and(|ids| !ids.is_empty() && !ids.contains(&i32::from(GPP_SECTION_ID_TCF_EU_V2)))
}

/// Decodes a GPP string into a [`GppConsent`] struct using all header sections.
///
/// Parses the raw `__gpp` cookie value, extracts section IDs, and decodes the
/// EU TCF v2.2 and US sections present in the header.
///
/// # Arguments
///
/// * `gpp_string` — the raw GPP string from the `__gpp` cookie.
///
/// # Errors
///
/// - [`ConsentDecodeError::InvalidGppString`] if the string exceeds
///   `MAX_GPP_STRING_LEN` or the `iab_gpp` parser fails.
pub fn decode_gpp_string(gpp_string: &str) -> Result<GppConsent, Report<ConsentDecodeError>> {
    decode_gpp_string_with_applicability(gpp_string, &GppApplicability::FallbackToHeader)
}

/// Decodes a GPP string scoped to the given [`GppApplicability`].
///
/// Always parses the header into [`GppConsent::section_ids`], while gating EU
/// TCF decoding and US opt-out evaluation to only the governing sections.
///
/// # Errors
///
/// - [`ConsentDecodeError::InvalidGppString`] if the string exceeds
///   `MAX_GPP_STRING_LEN` or the `iab_gpp` parser fails.
pub(crate) fn decode_gpp_string_with_applicability(
    gpp_string: &str,
    applicability: &GppApplicability,
) -> Result<GppConsent, Report<ConsentDecodeError>> {
    if gpp_string.len() > MAX_GPP_STRING_LEN {
        return Err(Report::new(ConsentDecodeError::InvalidGppString {
            reason: format!(
                "GPP string too long: {} bytes, max {MAX_GPP_STRING_LEN}",
                gpp_string.len()
            ),
        }));
    }

    let parsed = iab_gpp::v1::GPPString::parse_str(gpp_string).map_err(|e| {
        Report::new(ConsentDecodeError::InvalidGppString {
            reason: format!("{e}"),
        })
    })?;

    let section_ids: Vec<u16> = parsed.section_ids().map(|id| *id as u16).collect();

    let (eu_tcf, us_opt_out) = match applicability {
        GppApplicability::NoneApplicable => (None, None),
        GppApplicability::FallbackToHeader => (
            decode_tcf_from_gpp(&parsed),
            decode_us_opt_out(&parsed, None),
        ),
        GppApplicability::Explicit(ids) => {
            let eu_tcf = if ids.contains(&GPP_SECTION_ID_TCF_EU_V2) {
                decode_tcf_from_gpp(&parsed)
            } else {
                None
            };
            let us_opt_out = decode_us_opt_out(&parsed, Some(ids));
            (eu_tcf, us_opt_out)
        }
    };

    Ok(GppConsent {
        // The GPP header version is always 1 for current spec.
        version: 1,
        section_ids,
        eu_tcf,
        us_opt_out,
    })
}

/// Returns the section IDs listed in a GPP string's header, without decoding
/// any section.
///
/// Proxy mode forwards consent undecoded but still needs the sections the GPP
/// string carries when no `__gpp_sid` cookie names them, as decode mode reads
/// them from the same header. Returns `None` for a string over
/// `MAX_GPP_STRING_LEN` or one whose header does not parse.
#[must_use]
pub fn header_section_ids(gpp_string: &str) -> Option<Vec<u16>> {
    if gpp_string.len() > MAX_GPP_STRING_LEN {
        return None;
    }
    let parsed = iab_gpp::v1::GPPString::parse_str(gpp_string).ok()?;
    Some(parsed.section_ids().map(|id| *id as u16).collect())
}

/// Attempts to decode the EU TCF v2.2 section from a parsed GPP string.
///
/// Uses our own TCF decoder on the raw section string (rather than
/// `iab_gpp`'s TCF decoder) to ensure consistency with standalone
/// `euconsent-v2` decoding.
///
/// Returns `None` if the TCF section is not present or cannot be decoded.
fn decode_tcf_from_gpp(parsed: &iab_gpp::v1::GPPString) -> Option<TcfConsent> {
    // iab_gpp::sections::SectionId::TcfEuV2 corresponds to section ID 2.
    let tcf_section_str = parsed.section(iab_gpp::sections::SectionId::TcfEuV2)?;

    // Delegate to our own TCF decoder for consistency.
    match super::tcf::decode_tc_string(tcf_section_str) {
        Ok(tcf) => Some(tcf),
        Err(e) => {
            log::warn!("GPP contains TCF EU v2 section but decoding failed: {e}");
            None
        }
    }
}

/// GPP section IDs that represent US state/national privacy sections.
///
/// GPP section IDs 7 through 27:
/// 7=UsNat, 8=UsCa, 9=UsVa, 10=UsCo, 11=UsUt, 12=UsCt, 13=UsFl,
/// 14=UsMt, 15=UsOr, 16=UsTx, 17=UsDe, 18=UsIa, 19=UsNe, 20=UsNh,
/// 21=UsNj, 22=UsTn, 23=UsMn, 24=UsMd, 25=UsIn, 26=UsKy, 27=UsRi.
const US_SECTION_ID_RANGE: std::ops::RangeInclusive<u16> = 7..=27;

/// Extracts explicit US refusals across the governing National and state sections.
///
/// Only US sections listed in `applicable_ids` count when it is supplied.
/// A sale, sharing, or targeted-advertising opt-out, a known-child refusal,
/// or an asserted GPC subsection makes the aggregate `Some(true)`. Otherwise,
/// a decodable governing US section yields `Some(false)`, including Not
/// Applicable fields. No decodable governing US section yields `None`.
fn decode_us_opt_out(
    parsed: &iab_gpp::v1::GPPString,
    applicable_ids: Option<&[u16]>,
) -> Option<bool> {
    let mut result = None;

    for us_section_id in parsed.section_ids().filter(|id| {
        let raw_id = **id as u16;
        US_SECTION_ID_RANGE.contains(&raw_id)
            && applicable_ids.is_none_or(|ids| ids.contains(&raw_id))
    }) {
        match parsed.decode_section(*us_section_id) {
            Ok(section) => match us_opt_out_from_section(&section) {
                Some(true) => return Some(true),
                Some(false) => result = Some(false),
                None => {}
            },
            Err(e) => {
                log::warn!("Failed to decode US GPP section {us_section_id}: {e}");
            }
        }
    }

    result
}

fn us_opt_out_from_section(section: &Section) -> Option<bool> {
    // Keep this match in sync with new US-state variants added by `iab_gpp`.
    let opted_out = match section {
        Section::UsNat(section) => match &section.core {
            UsNatCore::V1(core) => {
                let children = &core.known_child_sensitive_data_consents;
                any_us_opt_out(
                    &[
                        &core.sale_opt_out,
                        &core.sharing_opt_out,
                        &core.targeted_advertising_opt_out,
                    ],
                    &[&children.from_13_to_16, &children.under_13],
                    section.gpc,
                )
            }
            UsNatCore::V2(core) => {
                let children = &core.known_child_sensitive_data_consents;
                any_us_opt_out(
                    &[
                        &core.sale_opt_out,
                        &core.sharing_opt_out,
                        &core.targeted_advertising_opt_out,
                    ],
                    &[
                        &children.process_sensitive_data_from_13_to_16,
                        &children.process_sensitive_data_under_13,
                        &children.process_personal_data_from_16_to_17,
                    ],
                    section.gpc,
                )
            }
            _ => return None,
        },
        Section::UsCa(section) => {
            let core = &section.core;
            let children = &core.known_child_sensitive_data_consents;
            any_us_opt_out(
                &[&core.sale_opt_out, &core.sharing_opt_out],
                &[
                    &children.sell_personal_information,
                    &children.share_personal_information,
                ],
                section.gpc,
            )
        }
        Section::UsVa(section) => {
            let core = &section.core;
            let children = &core.known_child_sensitive_data_consents;
            any_us_opt_out(
                &[&core.sale_opt_out, &core.targeted_advertising_opt_out],
                &[children],
                None,
            )
        }
        Section::UsCo(section) => {
            let core = &section.core;
            let children = &core.known_child_sensitive_data_consents;
            any_us_opt_out(
                &[&core.sale_opt_out, &core.targeted_advertising_opt_out],
                &[children],
                section.gpc,
            )
        }
        Section::UsUt(section) => {
            let core = &section.core;
            let children = &core.known_child_sensitive_data_consents;
            any_us_opt_out(
                &[&core.sale_opt_out, &core.targeted_advertising_opt_out],
                &[children],
                None,
            )
        }
        Section::UsCt(section) => {
            let core = &section.core;
            let children = &core.known_child_sensitive_data_consents;
            any_us_opt_out(
                &[&core.sale_opt_out, &core.targeted_advertising_opt_out],
                &[
                    &children.process_sensitive_data_from_known_child,
                    &children.sell_personal_data_from_13_to_16,
                    &children.process_personal_data_from_13_to_16,
                ],
                section.gpc,
            )
        }
        Section::UsFl(section) => {
            let core = &section.core;
            let children = &core.known_child_sensitive_data_consents;
            any_us_opt_out(
                &[&core.sale_opt_out, &core.targeted_advertising_opt_out],
                &[
                    &children.under_13,
                    &children.from_13_to_16,
                    &children.from_16_to_18,
                ],
                None,
            )
        }
        Section::UsMt(section) => {
            let core = &section.core;
            let children = &core.known_child_sensitive_data_consents;
            any_us_opt_out(
                &[&core.sale_opt_out, &core.targeted_advertising_opt_out],
                &[
                    &children.process_sensitive_data_from_known_child,
                    &children.sell_personal_data_from_13_to_16,
                    &children.process_personal_data_from_13_to_16,
                ],
                section.gpc,
            )
        }
        Section::UsOr(section) => {
            let core = &section.core;
            let children = &core.known_child_sensitive_data_consents;
            any_us_opt_out(
                &[&core.sale_opt_out, &core.targeted_advertising_opt_out],
                &[
                    &children.process_sensitive_data_from_known_child,
                    &children.sell_personal_data_from_13_to_16,
                    &children.process_personal_data_from_13_to_16,
                ],
                section.gpc,
            )
        }
        Section::UsTx(section) => {
            let core = &section.core;
            let children = &core.known_child_sensitive_data_consents;
            any_us_opt_out(
                &[&core.sale_opt_out, &core.targeted_advertising_opt_out],
                &[children],
                section.gpc,
            )
        }
        Section::UsDe(section) => {
            let core = &section.core;
            let children = &core.known_child_sensitive_data_consents;
            any_us_opt_out(
                &[&core.sale_opt_out, &core.targeted_advertising_opt_out],
                &[
                    &children.process_sensitive_data_from_known_child,
                    &children.sell_personal_data_from_13_to_16,
                    &children.process_personal_data_from_13_to_16,
                    &children.sell_personal_data_from_16_to_18,
                    &children.process_personal_data_from_16_to_18,
                ],
                section.gpc,
            )
        }
        Section::UsIa(section) => {
            let core = &section.core;
            let children = &core.known_child_sensitive_data_consents;
            any_us_opt_out(
                &[&core.sale_opt_out, &core.targeted_advertising_opt_out],
                &[children],
                section.gpc,
            )
        }
        Section::UsNe(section) => {
            let core = &section.core;
            let children = &core.known_child_sensitive_data_consents;
            any_us_opt_out(
                &[&core.sale_opt_out, &core.targeted_advertising_opt_out],
                &[children],
                section.gpc,
            )
        }
        Section::UsNh(section) => {
            let core = &section.core;
            let children = &core.known_child_sensitive_data_consents;
            any_us_opt_out(
                &[&core.sale_opt_out, &core.targeted_advertising_opt_out],
                &[
                    &children.process_sensitive_data_from_known_child,
                    &children.sell_personal_data_from_13_to_16,
                    &children.process_personal_data_from_13_to_16,
                ],
                section.gpc,
            )
        }
        Section::UsNj(section) => {
            let core = &section.core;
            let children = &core.known_child_sensitive_data_consents;
            any_us_opt_out(
                &[&core.sale_opt_out, &core.targeted_advertising_opt_out],
                &[
                    &children.process_sensitive_data_from_known_child,
                    &children.sell_personal_data_from_13_to_16,
                    &children.process_personal_data_from_13_to_16,
                    &children.sell_personal_data_from_16_to_17,
                    &children.process_personal_data_from_16_to_17,
                ],
                section.gpc,
            )
        }
        Section::UsTn(section) => {
            let core = &section.core;
            let children = &core.known_child_sensitive_data_consents;
            any_us_opt_out(
                &[&core.sale_opt_out, &core.targeted_advertising_opt_out],
                &[children],
                section.gpc,
            )
        }
        Section::UsMn(section) => {
            let core = &section.core;
            let children = &core.known_child_sensitive_data_consents;
            any_us_opt_out(
                &[&core.sale_opt_out, &core.targeted_advertising_opt_out],
                &[children],
                section.gpc,
            )
        }
        Section::UsMd(section) => {
            let core = &section.core;
            any_us_opt_out(
                &[&core.sale_opt_out, &core.targeted_advertising_opt_out],
                &[],
                section.gpc,
            )
        }
        Section::UsIn(section) => {
            let core = &section.core;
            any_us_opt_out(
                &[&core.sale_opt_out, &core.targeted_advertising_opt_out],
                &[&core.known_child_sensitive_data_consents],
                None,
            )
        }
        Section::UsKy(section) => {
            let core = &section.core;
            any_us_opt_out(
                &[&core.sale_opt_out, &core.targeted_advertising_opt_out],
                &[&core.known_child_sensitive_data_consents],
                None,
            )
        }
        Section::UsRi(section) => {
            let core = &section.core;
            any_us_opt_out(
                &[&core.sale_opt_out, &core.targeted_advertising_opt_out],
                &[&core.known_child_sensitive_data_consents],
                None,
            )
        }
        _ => return None,
    };

    Some(opted_out)
}

/// Checks only explicit refusals, preserving Not Applicable handling.
fn any_us_opt_out(opt_outs: &[&OptOut], child_consents: &[&Consent], gpc: Option<bool>) -> bool {
    opt_outs.iter().any(|value| **value == OptOut::OptedOut)
        || child_consents
            .iter()
            .any(|value| **value == Consent::NoConsent)
        || gpc == Some(true)
}

/// Parses a `__gpp_sid` cookie value into a vector of section IDs.
///
/// The cookie is a comma-separated list of integer section IDs in `-1..=65535`,
/// e.g. `"2,6"`, `"-1"` (no section applies), or `"0"` (undetermined).
/// Invalid or out-of-range entries are silently skipped (logged at debug level).
///
/// Returns `None` if the input is empty or contains no valid IDs.
#[must_use]
pub fn parse_gpp_sid_cookie(raw: &str) -> Option<Vec<i32>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let ids: Vec<i32> = trimmed
        .split(',')
        .filter_map(|s| {
            let s = s.trim();
            match s.parse::<i32>() {
                Ok(id) if is_applicable_gpp_section(id) => Some(id),
                _ => {
                    log::debug!("Ignoring invalid __gpp_sid entry: {s:?}");
                    None
                }
            }
        })
        .collect();

    if ids.is_empty() { None } else { Some(ids) }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::consent::jurisdiction::Jurisdiction;
    use crate::consent::types::ConsentContext;
    use crate::consent::{allows_ec_creation, has_explicit_ec_withdrawal};

    // A known-good GPP string with US Privacy section (section ID 6).
    // Header "DBABTA" encodes: version=1, section IDs=[6] (UspV1).
    // Section string: "1YNN" (US Privacy).
    const GPP_USP_ONLY: &str = "DBABTA~1YNN";

    // A GPP string with both TCF EU v2 and US Privacy sections.
    // Header "DBACNY" encodes: version=1, section IDs=[2, 6].
    // First section: TCF EU v2 consent string.
    // Second section: US Privacy string.
    const GPP_TCF_AND_USP: &str = "DBACNY~CPXxRfAPXxRfAAfKABENB-CgAAAAAAAAAAYgAAAAAAAA~1YNN";

    #[test]
    fn header_section_ids_reads_the_header_and_rejects_bad_strings() {
        assert_eq!(
            header_section_ids(GPP_TCF_AND_USP),
            Some(vec![2, 6]),
            "should list the header's sections"
        );
        assert_eq!(
            header_section_ids("not-a-gpp-string"),
            None,
            "should reject a string whose header does not parse"
        );
        assert_eq!(
            header_section_ids(&"D".repeat(MAX_GPP_STRING_LEN + 1)),
            None,
            "should reject a string over the length cap"
        );
    }

    #[test]
    fn decodes_usp_only_gpp_string() {
        let result = decode_gpp_string(GPP_USP_ONLY).expect("should decode USP-only GPP");
        assert_eq!(result.version, 1);
        assert!(!result.section_ids.is_empty(), "should have section IDs");
        assert!(
            result.eu_tcf.is_none(),
            "should not have TCF section in USP-only string"
        );
    }

    #[test]
    fn decodes_gpp_with_tcf_section() {
        let result = decode_gpp_string(GPP_TCF_AND_USP).expect("should decode GPP with TCF");
        assert_eq!(result.version, 1);
        // Section IDs should include 2 (TCF EU v2) and 6 (USP v1).
        assert!(
            result.section_ids.contains(&2),
            "should contain TCF EU v2 section ID (2)"
        );
        // TCF section should be decoded (may or may not succeed depending
        // on whether the section string is a valid base64-encoded TC String).
        // The GPP TCF section format differs from standalone euconsent-v2,
        // so eu_tcf might be None if our decoder can't parse the GPP-encoded
        // TCF format. That's acceptable — we log and continue.
    }

    #[test]
    fn rejects_invalid_gpp_string() {
        let result = decode_gpp_string("totally-invalid");
        assert!(result.is_err(), "should reject invalid GPP string");
    }

    #[test]
    fn rejects_empty_string() {
        let result = decode_gpp_string("");
        assert!(result.is_err(), "should reject empty GPP string");
    }

    #[test]
    fn rejects_oversized_gpp_string() {
        let oversized = "D".repeat(MAX_GPP_STRING_LEN + 1);
        let result = decode_gpp_string(&oversized);
        assert!(
            result.is_err(),
            "should reject GPP string exceeding max length"
        );
    }

    #[test]
    fn parse_gpp_sid_simple() {
        let ids = parse_gpp_sid_cookie("2,6").expect("should parse 2,6");
        assert_eq!(ids, vec![2, 6]);
    }

    #[test]
    fn parse_gpp_sid_single() {
        let ids = parse_gpp_sid_cookie("2").expect("should parse single ID");
        assert_eq!(ids, vec![2]);
    }

    #[test]
    fn parse_gpp_sid_with_whitespace() {
        let ids = parse_gpp_sid_cookie(" 2 , 6 , 8 ").expect("should handle whitespace");
        assert_eq!(ids, vec![2, 6, 8]);
    }

    #[test]
    fn parse_gpp_sid_empty_returns_none() {
        assert!(parse_gpp_sid_cookie("").is_none(), "empty should be None");
        assert!(
            parse_gpp_sid_cookie("  ").is_none(),
            "whitespace should be None"
        );
    }

    #[test]
    fn parse_gpp_sid_skips_invalid_entries() {
        let ids = parse_gpp_sid_cookie("2,abc,6").expect("should skip invalid");
        assert_eq!(ids, vec![2, 6]);
    }

    #[test]
    fn parse_gpp_sid_all_invalid_returns_none() {
        assert!(
            parse_gpp_sid_cookie("abc,def").is_none(),
            "all-invalid should be None"
        );
    }

    #[test]
    fn decodes_us_opt_out_not_opted_out() {
        let result = decode_gpp_string("DBABLA~BVQqAAAAAgA.QA");
        match &result {
            Ok(gpp) => {
                assert_eq!(
                    gpp.us_opt_out,
                    Some(false),
                    "should extract sale_opt_out=false from UsNat section"
                );
            }
            Err(e) => {
                panic!("GPP decode failed: {e}");
            }
        }
    }

    fn encode_fibonacci_integer(mut value: u16) -> String {
        let mut fibs = vec![1_u16];
        let mut next = 2_u16;
        while next <= value {
            fibs.push(next);
            next = if fibs.len() == 1 {
                2
            } else {
                fibs[fibs.len() - 1] + fibs[fibs.len() - 2]
            };
        }

        let mut bits = vec![false; fibs.len()];
        for (idx, fib) in fibs.iter().enumerate().rev() {
            if *fib <= value {
                value -= *fib;
                bits[idx] = true;
            }
        }
        bits.push(true);

        bits.into_iter()
            .map(|bit| if bit { '1' } else { '0' })
            .collect()
    }

    fn bits_to_base64url(mut bits: String) -> String {
        const BASE64_URL: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

        while !bits.len().is_multiple_of(6) {
            bits.push('0');
        }
        bits.as_bytes()
            .chunks(6)
            .map(|chunk| {
                let value = u8::from_str_radix(
                    core::str::from_utf8(chunk).expect("should encode fixture bits as UTF-8"),
                    2,
                )
                .expect("should parse a 6-bit fixture chunk");
                char::from(BASE64_URL[usize::from(value)])
            })
            .collect()
    }

    fn encode_header(section_ids: &[u16]) -> String {
        let mut bits = String::from("000011000001");
        bits.push_str(&format!("{:012b}", section_ids.len()));

        let mut previous = 0_u16;
        for &section_id in section_ids {
            bits.push('0');
            bits.push_str(&encode_fibonacci_integer(section_id - previous));
            previous = section_id;
        }

        bits_to_base64url(bits)
    }

    pub(crate) fn gpp_with_sections(sections: &[(u16, &str)]) -> String {
        let ids = sections.iter().map(|(id, _)| *id).collect::<Vec<_>>();
        let header = encode_header(&ids);
        let section_payloads = sections.iter().map(|(_, raw)| *raw).collect::<Vec<_>>();
        format!("{header}~{}", section_payloads.join("~"))
    }

    #[test]
    fn no_us_section_returns_none() {
        let result = decode_gpp_string(GPP_TCF_AND_USP).expect("should decode GPP");
        assert_eq!(
            result.us_opt_out, None,
            "should return None when no US section is present"
        );
    }

    #[test]
    fn later_us_section_opt_out_overrides_earlier_non_opt_out() {
        let gpp = gpp_with_sections(&[(7, "BVQqAAAAAgA.QA"), (9, "BVVVVVVVVWA.AA")]);

        let result = decode_gpp_string(&gpp).expect("should decode multi-section US GPP");

        assert_eq!(
            result.us_opt_out,
            Some(true),
            "should treat any later decodable opt-out as authoritative"
        );
    }

    #[test]
    fn multiple_us_sections_without_opt_out_return_false() {
        // The previous Virginia fixture denied known-child consent even
        // though its sale field did not opt out. Grant every child field here.
        let national = us_test_section(7, 2, None, 2);
        let virginia = us_test_section(9, 1, None, 2);
        let gpp = gpp_with_sections(&[(7, &national), (9, &virginia)]);

        let result = decode_gpp_string(&gpp).expect("should decode multi-section US GPP");

        assert_eq!(
            result.us_opt_out,
            Some(false),
            "should return false when decodable US sections consistently do not opt out"
        );
    }

    #[test]
    fn valid_opt_out_wins_even_if_another_us_section_is_undecodable() {
        let gpp = gpp_with_sections(&[(7, "BVQqAAAAAgA.QA"), (9, "not-a-valid-usva-section")]);

        let result = decode_gpp_string(&gpp).expect("should decode GPP header with raw sections");

        assert_eq!(
            result.us_opt_out,
            Some(false),
            "should keep a valid non-opt-out signal even when another US section fails to decode"
        );

        let gpp = gpp_with_sections(&[(7, "not-a-valid-usnat-section"), (9, "BVVVVVVVVWA.AA")]);
        let result = decode_gpp_string(&gpp).expect("should decode GPP header with raw sections");

        assert_eq!(
            result.us_opt_out,
            Some(true),
            "should let a valid opt-out win even when another US section fails to decode"
        );
    }

    #[test]
    fn only_undecodable_us_sections_return_none() {
        let gpp = gpp_with_sections(&[(7, "not-a-valid-usnat-section"), (9, "also-invalid")]);

        let result = decode_gpp_string(&gpp).expect("should decode GPP header with raw sections");

        assert_eq!(
            result.us_opt_out, None,
            "should return None when no US section decodes"
        );
    }

    const NATIONAL_V1_CHILDREN: &[&str] = &["from_13_to_16", "under_13"];
    const NATIONAL_V2_CHILDREN: &[&str] = &[
        "process_sensitive_data_from_13_to_16",
        "process_sensitive_data_under_13",
        "process_personal_data_from_16_to_17",
    ];
    const CALIFORNIA_CHILDREN: &[&str] =
        &["sell_personal_information", "share_personal_information"];
    const SINGLE_CHILD_CONSENT: &[&str] = &["known_child_sensitive_data_consents"];
    const STATE_CHILDREN: &[&str] = &[
        "process_sensitive_data_from_known_child",
        "sell_personal_data_from_13_to_16",
        "process_personal_data_from_13_to_16",
    ];
    const FLORIDA_CHILDREN: &[&str] = &["under_13", "from_13_to_16", "from_16_to_18"];
    const DELAWARE_CHILDREN: &[&str] = &[
        "process_sensitive_data_from_known_child",
        "sell_personal_data_from_13_to_16",
        "process_personal_data_from_13_to_16",
        "sell_personal_data_from_16_to_18",
        "process_personal_data_from_16_to_18",
    ];
    const NEW_JERSEY_CHILDREN: &[&str] = &[
        "process_sensitive_data_from_known_child",
        "sell_personal_data_from_13_to_16",
        "process_personal_data_from_13_to_16",
        "sell_personal_data_from_16_to_17",
        "process_personal_data_from_16_to_17",
    ];

    // Core layouts in iab_gpp 0.1.2: sensitive-data field count and named
    // known-child fields, in their encoded order. Each field occupies 2 bits.
    fn us_test_layout(section_id: u16, version: u8) -> (usize, &'static [&'static str]) {
        match (section_id, version) {
            (7, 1) => (12, NATIONAL_V1_CHILDREN),
            (7, 2) => (16, NATIONAL_V2_CHILDREN),
            (8, 1) => (9, CALIFORNIA_CHILDREN),
            (9 | 11 | 16 | 18 | 19 | 22 | 23, 1) => (8, SINGLE_CHILD_CONSENT),
            (10, 1) => (7, SINGLE_CHILD_CONSENT),
            (12 | 14 | 20, 1) => (8, STATE_CHILDREN),
            (13, 1) => (8, FLORIDA_CHILDREN),
            (15, 1) => (11, STATE_CHILDREN),
            (17, 1) => (9, DELAWARE_CHILDREN),
            (21, 1) => (10, NEW_JERSEY_CHILDREN),
            _ => panic!("unsupported test section"),
        }
    }

    fn us_test_opt_out_fields(section_id: u16) -> &'static [&'static str] {
        match section_id {
            7 => &[
                "sale_opt_out",
                "sharing_opt_out",
                "targeted_advertising_opt_out",
            ],
            8 => &["sale_opt_out", "sharing_opt_out"],
            _ => &["sale_opt_out", "targeted_advertising_opt_out"],
        }
    }

    fn us_test_has_gpc(section_id: u16) -> bool {
        !matches!(section_id, 9 | 11 | 13)
    }

    // Encode version (6 bits), notices, opt-outs, sensitive-data fields,
    // known-child fields, any personal/additional consent, then MSPA fields.
    // Value 2 means did-not-opt-out/consent; only the selected field is 1.
    fn us_test_section(
        section_id: u16,
        version: u8,
        refusal: Option<&str>,
        non_refusal: u8,
    ) -> String {
        let (sensitive, children) = us_test_layout(section_id, version);
        let notices = match section_id {
            7 => 6,
            11 | 18 => 4,
            _ => 3,
        };
        let personal = matches!(section_id, 7 | 8 | 13..=17 | 19..=23);
        let opt_outs = us_test_opt_out_fields(section_id);
        let non_refusal = format!("{non_refusal:02b}");
        let mut bits = format!("{version:06b}");
        bits.push_str(&"01".repeat(notices));
        for field in opt_outs {
            bits.push_str(if refusal == Some(field) {
                "01"
            } else {
                &non_refusal
            });
        }
        bits.push_str(&"00".repeat(sensitive));
        for field in children {
            bits.push_str(if refusal == Some(field) {
                "01"
            } else {
                &non_refusal
            });
        }
        // Personal consent granted; MSPA covered, option and provider modes = no.
        if personal {
            bits.push_str("10");
        }
        bits.push_str("101010");
        let encoded = bits_to_base64url(bits);
        // Optional subsection type 01, GPC bit, then padding.
        if us_test_has_gpc(section_id) {
            format!(
                "{encoded}.{}",
                if refusal == Some("gpc") { "YA" } else { "QA" }
            )
        } else {
            encoded
        }
    }

    fn us_test_context(section_id: u16, version: u8, refusal: Option<&str>) -> ConsentContext {
        let section = us_test_section(section_id, version, refusal, 2);
        let raw = gpp_with_sections(&[(section_id, &section)]);
        let parsed = iab_gpp::v1::GPPString::parse_str(&raw).expect("should parse generated GPP");
        let id = *parsed
            .section_ids()
            .next()
            .expect("should contain US section");
        let decoded = parsed
            .decode_section(id)
            .expect("should decode generated US section");
        // Check the selected named field in the dependency's decoded data, so
        // a bit-offset mistake cannot silently test a different refusal.
        if let Some(field) = refusal {
            let expected = match field {
                "gpc" => "gpc: Some(true)".to_owned(),
                "sale_opt_out" | "sharing_opt_out" | "targeted_advertising_opt_out" => {
                    format!("{field}: OptedOut")
                }
                _ => format!("{field}: NoConsent"),
            };
            assert!(
                format!("{decoded:?}").contains(&expected),
                "should decode selected field {expected}"
            );
        }
        ConsentContext {
            jurisdiction: Jurisdiction::UsState("CA".to_owned()),
            gpp: Some(decode_gpp_string(&raw).expect("should decode generated GPP context")),
            ..ConsentContext::default()
        }
    }

    fn assert_us_refusals(section_id: u16, version: u8, fields: &[&str]) {
        let outcomes: Vec<_> = fields
            .iter()
            .map(|field| {
                let context = us_test_context(section_id, version, Some(field));
                (
                    *field,
                    allows_ec_creation(&context),
                    has_explicit_ec_withdrawal(&context),
                )
            })
            .collect();
        assert!(
            outcomes
                .iter()
                .all(|(_, mint, withdraw)| !mint && *withdraw),
            "should block minting and withdraw EC for each field alone: {outcomes:?}"
        );
    }

    #[test]
    fn us_national_v2_each_refusal_blocks_minting_and_withdraws_ec() {
        assert_us_refusals(
            7,
            2,
            &[
                "sale_opt_out",
                "sharing_opt_out",
                "targeted_advertising_opt_out",
                "process_sensitive_data_from_13_to_16",
                "process_sensitive_data_under_13",
                "process_personal_data_from_16_to_17",
                "gpc",
            ],
        );
    }

    #[test]
    fn us_national_v1_each_refusal_blocks_minting_and_withdraws_ec() {
        assert_us_refusals(
            7,
            1,
            &[
                "sale_opt_out",
                "sharing_opt_out",
                "targeted_advertising_opt_out",
                "from_13_to_16",
                "under_13",
                "gpc",
            ],
        );
    }

    #[test]
    fn each_state_refusal_blocks_minting_and_withdraws_ec() {
        for section_id in 8..=23 {
            let (_, children) = us_test_layout(section_id, 1);
            let mut fields = us_test_opt_out_fields(section_id).to_vec();
            fields.extend_from_slice(children);
            if us_test_has_gpc(section_id) {
                fields.push("gpc");
            }
            assert_us_refusals(section_id, 1, &fields);
        }
    }

    #[test]
    fn state_sections_24_to_27_apply_their_reference_consent_signals() {
        // Sale choices use iabgpp-java's header-bearing sections. The other
        // fixtures use iabgpp-es, which emits the core first.
        for (id, state, sale_opt_out, no_sale_opt_out, targeted, child_or_gpc, unrelated) in [
            (
                24,
                "MD",
                "YBAA.AQBA",
                "YBAA.AQCA",
                "BQAQ.QA",
                "BQAA.YA",
                "BQAE.QA",
            ),
            (
                25,
                "IN",
                "ZBAA.AQBA",
                "ZBAA.AQCA",
                "BQAQ.AAA",
                "BQAE.AAA",
                "BQAA.QAA",
            ),
            (
                26,
                "KY",
                "aBAA.AQBA",
                "aBAA.AQCA",
                "BQAQ.AAA",
                "BQAE.AAA",
                "BQAA.QAA",
            ),
            (
                27,
                "RI",
                "bBAA.AQBA",
                "bBAA.AQCA",
                "BQAQ.AAA",
                "BQAE.AAA",
                "BQAA.QAA",
            ),
        ] {
            for (section, refusal) in [
                (sale_opt_out, true),
                (no_sale_opt_out, false),
                (targeted, true),
                (child_or_gpc, true),
                (unrelated, false),
            ] {
                let raw = gpp_with_sections(&[(id, section)]);
                assert!(valid_posted_gpp_string(&raw), "{state}: {section}");
                assert_eq!(header_section_ids(&raw), Some(vec![id]));
                let consent = decode_gpp_string(&raw).expect("should decode reference fixture");
                assert_eq!(consent.us_opt_out, Some(refusal), "{state}: {section}");
                let ctx = ConsentContext {
                    jurisdiction: Jurisdiction::UsState(state.to_owned()),
                    gpp: Some(consent),
                    ..ConsentContext::default()
                };
                assert_eq!(allows_ec_creation(&ctx), !refusal, "{state}: {section}");
                assert_eq!(
                    has_explicit_ec_withdrawal(&ctx),
                    refusal,
                    "{state}: {section}"
                );
            }
        }
    }

    #[test]
    fn maryland_refusal_counts_only_when_its_section_applies() {
        let raw = gpp_with_sections(&[(7, "BVQqAAAAAgA.QA"), (24, "YBAA.AQBA")]);
        for (applicability, expected) in [
            (GppApplicability::Explicit(vec![7]), Some(false)),
            (GppApplicability::Explicit(vec![24]), Some(true)),
            (GppApplicability::FallbackToHeader, Some(true)),
            (GppApplicability::NoneApplicable, None),
        ] {
            let consent = decode_gpp_string_with_applicability(&raw, &applicability)
                .expect("should decode national and Maryland sections");
            assert_eq!(consent.us_opt_out, expected, "{applicability:?}");
        }
    }

    #[test]
    fn california_sharing_alone_blocks_minting_and_withdraws_ec() {
        let context = us_test_context(8, 1, Some("sharing_opt_out"));
        assert_eq!(
            (
                allows_ec_creation(&context),
                has_explicit_ec_withdrawal(&context)
            ),
            (false, true),
            "should block minting and withdraw EC for California sharing alone"
        );
    }

    #[test]
    fn us_no_refusal_allows_minting_without_withdrawal() {
        for section_id in 7..=23 {
            let context = us_test_context(section_id, if section_id == 7 { 2 } else { 1 }, None);
            assert_eq!(
                (
                    allows_ec_creation(&context),
                    has_explicit_ec_withdrawal(&context)
                ),
                (true, false),
                "should allow minting without withdrawal for section {section_id}"
            );
        }
    }

    #[test]
    fn not_applicable_and_invalid_values_keep_existing_non_refusal_behavior() {
        // iab_gpp maps both 0 (Not Applicable) and invalid 3 to NotApplicable.
        // Preserve that behavior for #1698 to change separately.
        for value in [0, 3] {
            let section = us_test_section(7, 2, None, value);
            let raw = gpp_with_sections(&[(7, &section)]);
            let context = ConsentContext {
                jurisdiction: Jurisdiction::UsState("CA".to_owned()),
                gpp: Some(decode_gpp_string(&raw).expect("should decode non-refusal fixture")),
                ..ConsentContext::default()
            };
            assert_eq!(
                (
                    allows_ec_creation(&context),
                    has_explicit_ec_withdrawal(&context)
                ),
                (true, false),
                "should preserve non-refusal behavior for value {value}"
            );
        }
    }

    #[test]
    fn later_sharing_refusal_overrides_national_permission() {
        let national = us_test_section(7, 2, None, 2);
        let california = us_test_section(8, 1, Some("sharing_opt_out"), 2);
        let raw = gpp_with_sections(&[(7, &national), (8, &california)]);
        let decoded = decode_gpp_string(&raw).expect("should decode multi-section GPP");
        assert_eq!(
            decoded.us_opt_out,
            Some(true),
            "should honor later sharing refusal"
        );
    }

    #[test]
    fn parse_gpp_sid_accepts_sentinels_and_rejects_out_of_range() {
        assert_eq!(
            parse_gpp_sid_cookie("-1"),
            Some(vec![-1]),
            "should accept -1 not-applicable sentinel"
        );
        assert_eq!(
            parse_gpp_sid_cookie(" -1 "),
            Some(vec![-1]),
            "should trim whitespace around -1"
        );
        assert_eq!(
            parse_gpp_sid_cookie("0"),
            Some(vec![0]),
            "should accept 0 undetermined sentinel"
        );
        assert_eq!(
            parse_gpp_sid_cookie("65535"),
            Some(vec![65535]),
            "should accept maximum u16 section ID"
        );
        assert_eq!(
            parse_gpp_sid_cookie("-2"),
            None,
            "should reject values below -1"
        );
        assert_eq!(
            parse_gpp_sid_cookie("65536"),
            None,
            "should reject values above 65535"
        );
        assert_eq!(
            parse_gpp_sid_cookie("-2, 7, 65536, 8"),
            Some(vec![7, 8]),
            "should skip out-of-range entries and retain valid IDs"
        );
    }

    #[test]
    fn classify_applicable_sections_handles_sentinels_and_mixed_lists() {
        assert_eq!(
            classify_applicable_sections(None),
            GppApplicability::FallbackToHeader,
            "absent list should fall back to header"
        );
        assert_eq!(
            classify_applicable_sections(Some(&[])),
            GppApplicability::FallbackToHeader,
            "empty list should fall back to header"
        );
        assert_eq!(
            classify_applicable_sections(Some(&[-1])),
            GppApplicability::NoneApplicable,
            "[-1] should signal no section applies"
        );
        assert_eq!(
            classify_applicable_sections(Some(&[0])),
            GppApplicability::FallbackToHeader,
            "[0] should fall back to header"
        );
        assert_eq!(
            classify_applicable_sections(Some(&[7, 8])),
            GppApplicability::Explicit(vec![7, 8]),
            "positive IDs should produce Explicit"
        );
        assert_eq!(
            classify_applicable_sections(Some(&[-1, 7])),
            GppApplicability::Explicit(vec![7]),
            "mixed -1 and positive ID should keep positive ID"
        );
        assert_eq!(
            classify_applicable_sections(Some(&[0, 7])),
            GppApplicability::Explicit(vec![7]),
            "mixed 0 and positive ID should keep positive ID"
        );
        assert_eq!(
            classify_applicable_sections(Some(&[-1, 0])),
            GppApplicability::FallbackToHeader,
            "contradictory sentinel mix should fall back to header"
        );
    }

    #[test]
    fn decode_scoped_to_us_section_skips_header_tcf_and_other_us_sections() {
        let tcf_and_usnat = gpp_with_sections(&[
            (2, "CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
            (7, "BVQqAAAAAgA.QA"),
        ]);

        let us_nat_only = decode_gpp_string_with_applicability(
            &tcf_and_usnat,
            &GppApplicability::Explicit(vec![7]),
        )
        .expect("should decode GPP scoped to section 7");
        assert_eq!(
            us_nat_only.section_ids,
            vec![2, 7],
            "should preserve header section IDs"
        );
        assert!(
            us_nat_only.eu_tcf.is_none(),
            "should skip EU TCF when section 2 is not applicable"
        );
        assert_eq!(
            us_nat_only.us_opt_out,
            Some(false),
            "should evaluate US National section 7"
        );

        let eu_only = decode_gpp_string_with_applicability(
            &tcf_and_usnat,
            &GppApplicability::Explicit(vec![2]),
        )
        .expect("should decode GPP scoped to section 2");
        assert!(
            eu_only.eu_tcf.is_some(),
            "should decode EU TCF when section 2 is applicable"
        );
        assert_eq!(
            eu_only.us_opt_out, None,
            "should skip US sections when only section 2 is applicable"
        );

        let multi_us = gpp_with_sections(&[(7, "BVQqAAAAAgA.QA"), (9, "BVVVVVVVVWA.AA")]);

        let us_nat_ignoring_va =
            decode_gpp_string_with_applicability(&multi_us, &GppApplicability::Explicit(vec![7]))
                .expect("should decode multi-US GPP scoped to section 7");
        assert_eq!(
            us_nat_ignoring_va.us_opt_out,
            Some(false),
            "should evaluate only section 7 and ignore section 9 opt-out"
        );

        let us_va_only =
            decode_gpp_string_with_applicability(&multi_us, &GppApplicability::Explicit(vec![9]))
                .expect("should decode multi-US GPP scoped to section 9");
        assert_eq!(
            us_va_only.us_opt_out,
            Some(true),
            "should evaluate section 9 opt-out when section 9 is applicable"
        );

        let both_us = decode_gpp_string_with_applicability(
            &multi_us,
            &GppApplicability::Explicit(vec![7, 9]),
        )
        .expect("should decode multi-US GPP scoped to sections 7 and 9");
        assert_eq!(
            both_us.us_opt_out,
            Some(true),
            "should aggregate opt-out across all applicable US sections"
        );
    }

    #[test]
    fn decode_with_none_applicable_disables_all_gpp_signals() {
        let gpp = gpp_with_sections(&[
            (2, "CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
            (9, "BVVVVVVVVWA.AA"),
        ]);

        let result = decode_gpp_string_with_applicability(&gpp, &GppApplicability::NoneApplicable)
            .expect("should parse header even when no section applies");

        assert_eq!(
            result.section_ids,
            vec![2, 9],
            "should preserve header section IDs"
        );
        assert!(
            result.eu_tcf.is_none(),
            "should omit EU TCF when applicableSections is [-1]"
        );
        assert_eq!(
            result.us_opt_out, None,
            "should omit US opt-out when applicableSections is [-1]"
        );
    }

    #[test]
    fn decode_with_fallback_evaluates_header_sections() {
        let gpp = gpp_with_sections(&[
            (2, "CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
            (7, "BVQqAAAAAgA.QA"),
        ]);

        let result =
            decode_gpp_string_with_applicability(&gpp, &GppApplicability::FallbackToHeader)
                .expect("should decode GPP using header fallback");

        assert!(
            result.eu_tcf.is_some(),
            "should decode EU TCF on header fallback"
        );
        assert_eq!(
            result.us_opt_out,
            Some(false),
            "should evaluate US section on header fallback"
        );
    }

    #[test]
    fn decode_with_applicable_us_section_absent_from_header_returns_none() {
        let gpp = gpp_with_sections(&[(7, "BVQqAAAAAgA.QA")]);

        let result =
            decode_gpp_string_with_applicability(&gpp, &GppApplicability::Explicit(vec![8]))
                .expect("should decode header cleanly");

        assert_eq!(
            result.us_opt_out, None,
            "should return None when the applicable US section is not in the string"
        );
    }

    #[test]
    fn resolve_gpp_section_ids_without_header_normalizes_cmp_list() {
        for (raw, expected) in [
            (Some(vec![-1]), Some(vec![-1])),
            (Some(vec![0]), None),
            (Some(vec![7]), Some(vec![7])),
            (Some(vec![2, 6]), Some(vec![2, 6])),
            (Some(vec![-1, 7]), Some(vec![7])),
            (Some(vec![0, 7]), Some(vec![7])),
            (Some(vec![-1, 0]), None),
            (None, None),
        ] {
            let applicability = classify_applicable_sections(raw.as_deref());
            assert_eq!(
                resolve_gpp_section_ids(&applicability, None),
                expected,
                "should resolve {raw:?} without a decoded header"
            );
        }
    }

    #[test]
    fn resolve_gpp_section_ids_with_header_prefers_explicit_cmp_list() {
        let header: &[u16] = &[2, 7];
        for (raw, expected) in [
            (Some(vec![-1]), Some(vec![-1])),
            (Some(vec![0]), Some(vec![2, 7])),
            (None, Some(vec![2, 7])),
            (Some(vec![-1, 0]), Some(vec![2, 7])),
            (Some(vec![7]), Some(vec![7])),
            (Some(vec![9]), Some(vec![9])),
        ] {
            let applicability = classify_applicable_sections(raw.as_deref());
            assert_eq!(
                resolve_gpp_section_ids(&applicability, Some(header)),
                expected,
                "should resolve {raw:?} against header {header:?}"
            );
        }
    }

    #[test]
    fn gpp_sid_excludes_tcf_eu_only_for_non_empty_lists_without_section_2() {
        assert!(gpp_sid_excludes_tcf_eu(Some(&[7])), "[7] excludes TCF EU");
        assert!(gpp_sid_excludes_tcf_eu(Some(&[-1])), "[-1] excludes TCF EU");
        assert!(gpp_sid_excludes_tcf_eu(Some(&[0])), "[0] excludes TCF EU");
        assert!(
            !gpp_sid_excludes_tcf_eu(Some(&[2, 7])),
            "[2, 7] includes TCF EU"
        );
        assert!(
            !gpp_sid_excludes_tcf_eu(Some(&[])),
            "empty list is not forwarded as a GPP SID signal"
        );
        assert!(
            !gpp_sid_excludes_tcf_eu(None),
            "absent list has no conflict"
        );
    }
}
