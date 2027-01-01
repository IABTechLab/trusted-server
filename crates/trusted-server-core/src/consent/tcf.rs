//! TCF v2 consent string decoder (core segment only).
//!
//! Decodes the IAB Transparency & Consent Framework v2 consent string from the
//! `euconsent-v2` cookie. Only the core segment (segment type 0) is decoded;
//! publisher restrictions, disclosed vendors, and allowed vendors segments are
//! not yet supported.
//!
//! # Binary format
//!
//! The TC String is a web-safe base64-encoded binary bitfield. The core segment
//! layout (after base64 decoding) is:
//!
//! | Field | Bits | Offset |
//! |-------|------|--------|
//! | Version | 6 | 0 |
//! | Created | 36 | 6 |
//! | `LastUpdated` | 36 | 42 |
//! | `CmpId` | 12 | 78 |
//! | `CmpVersion` | 12 | 90 |
//! | `ConsentScreen` | 6 | 102 |
//! | `ConsentLanguage` | 12 | 108 |
//! | `VendorListVersion` | 12 | 120 |
//! | `TcfPolicyVersion` | 6 | 132 |
//! | `IsServiceSpecific` | 1 | 138 |
//! | `UseNonStandardTexts` | 1 | 139 |
//! | `SpecialFeatureOptIns` | 12 | 140 |
//! | `PurposesConsent` | 24 | 152 |
//! | `PurposesLITransparency` | 24 | 176 |
//! | `PurposeOneTreatment` | 1 | 200 |
//! | `PublisherCC` | 12 | 201 |
//! | `MaxVendorConsentId` | 16 | 213 |
//! | `IsRangeEncoding` | 1 | 229 |
//! | ...vendor consents... | variable | 230 |
//!
//! Segments in a TC String are separated by `.` characters. The first segment
//! is always the core segment; additional segments carry supplementary data.
//!
//! # References
//!
//! - [IAB TCF v2.0 specification](https://github.com/InteractiveAdvertisingBureau/GDPR-Transparency-and-Consent-Framework/blob/master/TCFv2/IAB%20Tech%20Lab%20-%20Consent%20string%20and%20vendor%20list%20formats%20v2.md)

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use error_stack::Report;

use super::types::{ConsentDecodeError, TcfConsent};

/// Maximum length of a raw TC String before decoding.
///
/// Real TC Strings are typically under 1 KB. This limit prevents malicious
/// cookies from triggering large heap allocations during base64 decoding.
const MAX_TC_STRING_LEN: usize = 4096;

/// Maximum vendor ID we will process from a TC String.
///
/// TCF uses 16-bit vendor IDs. This lower limit is Trusted Server's resource
/// cap, not a wire-format restriction. Higher IDs are silently ignored.
const MAX_VENDOR_ID: u16 = 10_000;

/// Decodes a TC String v2 into a [`TcfConsent`] struct.
///
/// Only the core segment is decoded. Additional segments (separated by `.`)
/// are ignored.
///
/// # Errors
///
/// - [`ConsentDecodeError::InvalidTcString`] if the string exceeds
///   `MAX_TC_STRING_LEN`, base64 decoding fails, the version is not 2, or
///   the bitfield is too short.
pub fn decode_tc_string(tc_string: &str) -> Result<TcfConsent, Report<ConsentDecodeError>> {
    if tc_string.len() > MAX_TC_STRING_LEN {
        return Err(Report::new(ConsentDecodeError::InvalidTcString {
            reason: format!(
                "TC string too long: {} bytes, max {MAX_TC_STRING_LEN}",
                tc_string.len()
            ),
        }));
    }

    // TC String may have multiple segments separated by '.'
    // The first segment is always the core segment.
    let core_segment = tc_string.split('.').next().unwrap_or(tc_string);

    let bytes = URL_SAFE_NO_PAD
        .decode(core_segment)
        .or_else(|_| {
            // Some CMPs use standard base64 with padding
            use base64::engine::general_purpose::STANDARD;
            STANDARD.decode(core_segment)
        })
        .map_err(|e| {
            Report::new(ConsentDecodeError::InvalidTcString {
                reason: format!("base64 decode failed: {e}"),
            })
        })?;

    let reader = BitReader::new(&bytes);

    // Minimum size: 230 bits for core fields up to IsRangeEncoding
    if reader.bit_len() < 230 {
        return Err(Report::new(ConsentDecodeError::InvalidTcString {
            reason: format!(
                "bitfield too short: {} bits, need at least 230",
                reader.bit_len()
            ),
        }));
    }

    let version = reader.read_u8(0, 6);
    if version != 2 {
        return Err(Report::new(ConsentDecodeError::InvalidTcString {
            reason: format!("unsupported version {version}, expected 2"),
        }));
    }

    let created_ds = reader.read_u64(6, 36);
    let last_updated_ds = reader.read_u64(42, 36);
    let cmp_id = reader.read_u16(78, 12);
    let cmp_version = reader.read_u16(90, 12);
    let consent_screen = reader.read_u8(102, 6);

    // Consent language: two 6-bit values, each offset by 'A' (65).
    // Valid range is 0–25 (maps to A–Z per ISO 639-1).
    let lang_a = reader.read_u8(108, 6);
    let lang_b = reader.read_u8(114, 6);
    if lang_a > 25 || lang_b > 25 {
        return Err(Report::new(ConsentDecodeError::InvalidTcString {
            reason: format!("invalid consent language values: ({lang_a}, {lang_b}), expected 0-25"),
        }));
    }
    let consent_language = format!("{}{}", char::from(b'A' + lang_a), char::from(b'A' + lang_b));

    let vendor_list_version = reader.read_u16(120, 12);
    let tcf_policy_version = reader.read_u8(132, 6);
    // Skip: IsServiceSpecific (138, 1), UseNonStandardTexts (139, 1)

    let special_feature_opt_ins = reader.read_bool_vec(140, 12);
    let purpose_consents = reader.read_bool_vec(152, 24);
    let purpose_legitimate_interests = reader.read_bool_vec(176, 24);
    // Skip: PurposeOneTreatment (200, 1), PublisherCC (201, 12)

    // Vendor consents
    let vendor_consents = decode_vendor_section(&reader, 213)?;

    // Vendor legitimate interests follow after vendor consents
    let vendor_li_offset = vendor_section_end_offset(&reader, 213)?;
    let vendor_legitimate_interests = if vendor_li_offset + 17 <= reader.bit_len() {
        decode_vendor_section(&reader, vendor_li_offset).unwrap_or_default()
    } else {
        Vec::new()
    };

    Ok(TcfConsent {
        version,
        cmp_id,
        cmp_version,
        consent_screen,
        consent_language,
        vendor_list_version,
        tcf_policy_version,
        created_ds,
        last_updated_ds,
        purpose_consents,
        purpose_legitimate_interests,
        vendor_consents,
        vendor_legitimate_interests,
        special_feature_opt_ins,
    })
}

/// Decodes a vendor section (consents or legitimate interests).
///
/// The section starts with:
/// - `MaxVendorId` (16 bits)
/// - `IsRangeEncoding` (1 bit)
///
/// If bitfield encoding: one bit per vendor up to `MaxVendorId`.
/// If range encoding: `NumEntries` (12 bits), then entries.
fn decode_vendor_section(
    reader: &BitReader<'_>,
    offset: usize,
) -> Result<Vec<u16>, Report<ConsentDecodeError>> {
    if offset + 17 > reader.bit_len() {
        return Ok(Vec::new());
    }

    let raw_max_vendor_id = reader.read_u16(offset, 16);
    let max_vendor_id = raw_max_vendor_id.min(MAX_VENDOR_ID);
    let is_range = reader.read_bool(offset + 16);

    if is_range {
        // Range encoding
        let num_entries_offset = offset + 17;
        if num_entries_offset + 12 > reader.bit_len() {
            return Ok(Vec::new());
        }
        let num_entries = reader.read_u16(num_entries_offset, 12);
        let mut pos = num_entries_offset + 12;

        // Single IDs go straight into the bitset. Buffer only complete ranges
        // (33 bits each), never reserving based on an unchecked entry count.
        let max_ranges = (reader.bit_len() - pos) / 33;
        let mut ranges = Vec::with_capacity(usize::from(num_entries).min(max_ranges));
        let mut bits = [0_u64; (MAX_VENDOR_ID as usize + 1).div_ceil(64)];
        let mut mark = |id: u16| bits[usize::from(id / 64)] |= 1 << (id % 64);

        for _ in 0..num_entries {
            if pos >= reader.bit_len() {
                break;
            }
            let is_range_entry = reader.read_bool(pos);
            pos += 1;

            if is_range_entry {
                // Range: StartVendorId (16) + EndVendorId (16)
                if pos + 32 > reader.bit_len() {
                    break;
                }
                let start = reader.read_u16(pos, 16);
                let end = reader.read_u16(pos + 16, 16);
                pos += 32;

                let end = end.min(MAX_VENDOR_ID);
                if start > 0 && start <= end {
                    ranges.push((start, end));
                }
            } else {
                // Single vendor: VendorId (16)
                if pos + 16 > reader.bit_len() {
                    break;
                }
                let id = reader.read_u16(pos, 16);
                pos += 16;
                if id > 0 && id <= MAX_VENDOR_ID {
                    mark(id);
                }
            }
        }

        distinct_range_ids(&mut ranges).for_each(mark);

        let count = bits.iter().map(|word| word.count_ones() as usize).sum();
        let mut vendors = Vec::with_capacity(count);
        for (index, mut word) in bits.into_iter().enumerate() {
            while word != 0 {
                vendors.push((index * 64 + word.trailing_zeros() as usize) as u16);
                word &= word - 1;
            }
        }
        Ok(vendors)
    } else {
        // Bitfield: one bit per vendor, 1..=max_vendor_id
        let mut vendors = Vec::new();
        let bitfield_start = offset + 17;
        for i in 0..usize::from(max_vendor_id) {
            let bit_pos = bitfield_start + i;
            if bit_pos >= reader.bit_len() {
                break;
            }
            if reader.read_bool(bit_pos) {
                // Vendor IDs are 1-indexed
                vendors.push((i + 1) as u16);
            }
        }
        Ok(vendors)
    }
}

/// Visit only the uncovered suffix of each sorted, capped range. Even if
/// every range spans the entire domain, we mark at most `MAX_VENDOR_ID` IDs.
fn distinct_range_ids(ranges: &mut [(u16, u16)]) -> impl Iterator<Item = u16> {
    ranges.sort_unstable();
    let mut next = 1;
    ranges.iter().flat_map(move |&(start, end)| {
        let first = start.max(next);
        next = next.max(end + 1);
        first..=end
    })
}

/// Calculates the bit offset after a vendor section ends.
fn vendor_section_end_offset(
    reader: &BitReader<'_>,
    offset: usize,
) -> Result<usize, Report<ConsentDecodeError>> {
    if offset + 17 > reader.bit_len() {
        return Ok(offset);
    }

    // Intentionally uncapped: we need the raw max_vendor_id to compute the
    // true end-of-section offset in the bitstream, even though
    // `decode_vendor_section` caps at MAX_VENDOR_ID for allocation safety.
    let max_vendor_id = reader.read_u16(offset, 16);
    let is_range = reader.read_bool(offset + 16);

    if is_range {
        let num_entries_offset = offset + 17;
        if num_entries_offset + 12 > reader.bit_len() {
            return Ok(num_entries_offset);
        }
        let num_entries = reader.read_u16(num_entries_offset, 12);
        let mut pos = num_entries_offset + 12;

        for _ in 0..num_entries {
            if pos >= reader.bit_len() {
                break;
            }
            let is_range_entry = reader.read_bool(pos);
            pos += 1;

            if is_range_entry {
                pos += 32; // StartVendorId (16) + EndVendorId (16)
            } else {
                pos += 16; // Single VendorId
            }
        }
        Ok(pos)
    } else {
        Ok(offset + 17 + usize::from(max_vendor_id))
    }
}

// ---------------------------------------------------------------------------
// Bit reader utility
// ---------------------------------------------------------------------------

/// A simple bit-level reader over a byte slice.
///
/// All reads are specified as (`bit_offset`, `num_bits`) from the start of the
/// buffer. No internal cursor is maintained — callers manage offsets explicitly.
struct BitReader<'a> {
    bytes: &'a [u8],
}

impl<'a> BitReader<'a> {
    const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes }
    }

    const fn bit_len(&self) -> usize {
        self.bytes.len() * 8
    }

    /// Reads a single bit as a boolean.
    fn read_bool(&self, bit_offset: usize) -> bool {
        let byte_idx = bit_offset / 8;
        let bit_idx = 7 - (bit_offset % 8);
        if byte_idx >= self.bytes.len() {
            return false;
        }
        (self.bytes[byte_idx] >> bit_idx) & 1 == 1
    }

    /// Reads up to 8 bits as a [`u8`].
    fn read_u8(&self, bit_offset: usize, num_bits: usize) -> u8 {
        debug_assert!(num_bits <= 8);
        self.read_u64(bit_offset, num_bits) as u8
    }

    /// Reads up to 16 bits as a [`u16`].
    fn read_u16(&self, bit_offset: usize, num_bits: usize) -> u16 {
        debug_assert!(num_bits <= 16);
        self.read_u64(bit_offset, num_bits) as u16
    }

    /// Reads up to 64 bits as a [`u64`].
    fn read_u64(&self, bit_offset: usize, num_bits: usize) -> u64 {
        debug_assert!(num_bits <= 64);
        let mut value: u64 = 0;
        for i in 0..num_bits {
            if self.read_bool(bit_offset + i) {
                value |= 1 << (num_bits - 1 - i);
            }
        }
        value
    }

    /// Reads a sequence of bits as a [`Vec<bool>`].
    fn read_bool_vec(&self, bit_offset: usize, num_bits: usize) -> Vec<bool> {
        (0..num_bits)
            .map(|i| self.read_bool(bit_offset + i))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consent::gpp::decode_gpp_string;
    use web_time::{Duration, Instant};

    // A known-good TC String v2 generated by the IAB reference implementation.
    // This encodes: version=2, cmpId=7, cmpVersion=1, consent for purposes 1-4,
    // vendor consents for vendors 1-10 (bitfield encoding).
    //
    // To generate test strings: https://iabeurope.github.io/TCF-v2-consent-string-editor/
    // Or use the IAB reference implementation in JavaScript.

    #[test]
    fn decodes_tcf_core_fields() {
        for (case, language, purposes, vendors, suffix, expected_vendors) in [
            ("minimal", b"EN", &[][..], &[][..], "", &[][..]),
            (
                "purpose consents",
                b"EN",
                &[true, true, false, true],
                &[],
                "",
                &[],
            ),
            (
                "vendor consent bitfield",
                b"EN",
                &[],
                &[true, false, true, false, true],
                "",
                &[1, 3, 5],
            ),
            ("segmented", b"EN", &[], &[], ".extra-segment", &[]),
            ("French", b"FR", &[], &[], "", &[]),
        ] {
            let bytes = build_minimal_tc_bytes(1, 1, language, 1, purposes, vendors);
            let encoded = format!("{}{suffix}", URL_SAFE_NO_PAD.encode(bytes));

            let result = decode_tc_string(&encoded).unwrap_or_else(|error| {
                panic!("{case}: should decode valid TC core segment: {error:?}")
            });
            assert_eq!(result.version, 2, "{case}: should decode version");
            assert_eq!(result.cmp_id, 1, "{case}: should decode CMP ID");
            assert_eq!(result.cmp_version, 1, "{case}: should decode CMP version");
            assert_eq!(
                result.consent_language.as_bytes(),
                language,
                "{case}: should decode language"
            );
            assert_eq!(
                result.vendor_list_version, 1,
                "{case}: should decode vendor list version"
            );
            assert_eq!(
                result.vendor_consents, expected_vendors,
                "{case}: should decode exact vendor consents"
            );
            assert_eq!(
                &result.purpose_consents[..purposes.len()],
                purposes,
                "{case}: should decode the supplied purpose consent bits"
            );
        }
    }

    #[test]
    fn rejects_invalid_tcf_core_segments() {
        let mut v1 = build_minimal_tc_bytes(1, 1, b"EN", 1, &[], &[]);
        v1[0] = (v1[0] & 0x03) | (1 << 2);
        let mut invalid_language = build_minimal_tc_bytes(1, 1, b"EN", 1, &[], &[]);
        BitWriter::new(&mut invalid_language).write(108, 6, 30);

        for (case, input) in [
            ("unsupported version", URL_SAFE_NO_PAD.encode(v1)),
            ("truncated", URL_SAFE_NO_PAD.encode([0_u8; 10])),
            ("invalid base64", "!!!invalid!!!".to_owned()),
            (
                "language code out of range",
                URL_SAFE_NO_PAD.encode(invalid_language),
            ),
        ] {
            assert!(
                decode_tc_string(&input).is_err(),
                "{case}: should reject TC string"
            );
        }
    }

    #[test]
    fn overlapping_ranges_visit_each_id_at_most_once() {
        let mut ranges = [(1, MAX_VENDOR_ID); 736];
        assert!(
            distinct_range_ids(&mut ranges).eq(1..=MAX_VENDOR_ID),
            "should not walk covered IDs again"
        );

        // A range nested in an earlier one must not reopen the IDs after it.
        let mut nested = [(6, 10), (1, 10), (2, 5)];
        assert!(
            distinct_range_ids(&mut nested).eq(1..=10),
            "should not walk IDs again after a nested range"
        );
    }

    #[test]
    fn bounds_overlapping_ranges_in_both_vendor_sections() {
        // 213 core bits, two 29-bit headers and 736 full 33-bit ranges
        // leave 17 bits for the empty publisher restrictions and padding.
        let ranges = [(1, u16::MAX); 368];
        let encoded = encode_vendor_sections(&ranges, &ranges);
        assert_eq!(
            encoded.len(),
            MAX_TC_STRING_LEN,
            "should fill the TC string"
        );

        let start = Instant::now();
        let result = decode_tc_string(&encoded).expect("should decode overlapping ranges");
        let elapsed = start.elapsed();
        for vendors in [&result.vendor_consents, &result.vendor_legitimate_interests] {
            assert_eq!(vendors.len(), 10_000, "should emit each vendor once");
            assert!(
                vendors.iter().copied().eq(1..=10_000),
                "should cover all supported IDs"
            );
            assert!(
                vendors.capacity() <= 10_000,
                "should allocate at most 20 KB per vendor list"
            );
        }
        assert!(elapsed < Duration::from_secs(1), "decode took {elapsed:?}");
    }

    #[test]
    fn decodes_unsorted_vendor_sets_standalone_and_in_gpp() {
        let encoded = encode_vendor_sections(
            &[
                (8, 12),
                (3, 3),
                (2, 9),
                (3, 3),
                (0, 1),
                (15, 14),
                (10_001, 10_002),
            ],
            &[(10_000, u16::MAX), (7, 7), (7, 7), (0, 0), (10_001, 10_001)],
        );
        let standalone = decode_tc_string(&encoded).expect("should decode both vendor sections");
        let embedded = decode_gpp_string(&format!("DBACNY~{encoded}~1YNN"))
            .expect("should decode GPP")
            .eu_tcf
            .expect("should decode embedded TCF");
        for tcf in [standalone, embedded] {
            assert_eq!(
                tcf.vendor_consents,
                (2..=12).collect::<Vec<_>>(),
                "should merge overlaps"
            );
            assert_eq!(
                tcf.vendor_legitimate_interests,
                [7, 10_000],
                "should read LI at its wire offset"
            );
        }
    }

    #[test]
    fn decodes_only_vendors_in_valid_bounded_ranges() {
        for (case, max_id, start, end, expected) in [
            (
                "clamp to allowed maximum",
                65535,
                9990,
                65535,
                (9990..=10_000).collect::<Vec<_>>(),
            ),
            ("skip reversed range", 100, 50, 10, vec![]),
        ] {
            let core_bits: usize = 213;
            // Vendor section: maxVendorId(16) + isRange(1) + numEntries(12)
            //   + entry: isRange(1) + start(16) + end(16) = 262 bits
            let total_bits = core_bits + 16 + 1 + 12 + 1 + 16 + 16;
            let total_bytes = total_bits.div_ceil(8);
            let mut buf = vec![0_u8; total_bytes];
            let mut writer = BitWriter::new(&mut buf);

            // Write minimal core fields (version=2, rest zeroed/defaults)
            writer.write(0, 6, 2);
            writer.write(6, 36, 0);
            writer.write(42, 36, 0);
            writer.write(78, 12, 1);
            writer.write(90, 12, 1);
            writer.write(102, 6, 0);
            writer.write(108, 6, 4);
            writer.write(114, 6, 13);
            writer.write(120, 12, 1);
            writer.write(132, 6, 2);
            writer.write(201, 6, 4);
            writer.write(207, 6, 13);

            // Write one vendor range.
            writer.write(213, 16, max_id);
            writer.write_bool(229, true);
            writer.write(230, 12, 1);
            writer.write_bool(242, true);
            writer.write(243, 16, start);
            writer.write(259, 16, end);

            let encoded = URL_SAFE_NO_PAD.encode(&buf);
            let result = decode_tc_string(&encoded)
                .unwrap_or_else(|error| panic!("{case}: should decode vendor range: {error:?}"));

            assert_eq!(
                result.vendor_consents, expected,
                "{case}: should keep only allowed vendors"
            );
        }
    }

    // -----------------------------------------------------------------------
    // Test helper: builds a minimal TC String v2 byte buffer
    // -----------------------------------------------------------------------

    // Equal endpoints encode a single ID, otherwise encode an inclusive range.
    fn encode_vendor_sections(consents: &[(u16, u16)], interests: &[(u16, u16)]) -> String {
        let mut bytes = build_minimal_tc_bytes(1, 1, b"EN", 1, &[], &[]);
        bytes.resize(MAX_TC_STRING_LEN * 6 / 8, 0);
        let mut writer = BitWriter::new(&mut bytes);
        let mut pos = 213;
        for entries in [consents, interests] {
            writer.write(pos, 16, u64::from(u16::MAX));
            writer.write_bool(pos + 16, true);
            writer.write(pos + 17, 12, entries.len() as u64);
            pos += 29;
            for &(start, end) in entries {
                writer.write_bool(pos, start != end);
                writer.write(pos + 1, 16, u64::from(start));
                pos += 17;
                if start != end {
                    writer.write(pos, 16, u64::from(end));
                    pos += 16;
                }
            }
        }
        // Include the 12-bit zero publisher restriction count.
        URL_SAFE_NO_PAD.encode(&bytes[..(pos + 12).div_ceil(8)])
    }

    fn build_minimal_tc_bytes(
        cmp_id: u16,
        cmp_version: u16,
        language: &[u8; 2],
        vendor_list_version: u16,
        purpose_consents: &[bool],
        vendor_consent_bits: &[bool],
    ) -> Vec<u8> {
        let max_vendor_id = vendor_consent_bits.len() as u16;
        // Calculate total bits needed
        // Core fields: 213 bits + 16 (maxVendorId) + 1 (isRange) + max_vendor_id (bitfield)
        let total_bits = 213 + 17 + usize::from(max_vendor_id);
        let total_bytes = total_bits.div_ceil(8);
        let mut buf = vec![0_u8; total_bytes];

        let mut writer = BitWriter::new(&mut buf);

        // Version (6 bits) = 2
        writer.write(0, 6, 2);
        // Created (36 bits) = 0
        writer.write(6, 36, 0);
        // LastUpdated (36 bits) = 0
        writer.write(42, 36, 0);
        // CmpId (12 bits)
        writer.write(78, 12, u64::from(cmp_id));
        // CmpVersion (12 bits)
        writer.write(90, 12, u64::from(cmp_version));
        // ConsentScreen (6 bits) = 0
        writer.write(102, 6, 0);
        // ConsentLanguage (12 bits) - two 6-bit chars offset by 'A'
        writer.write(108, 6, u64::from(language[0] - b'A'));
        writer.write(114, 6, u64::from(language[1] - b'A'));
        // VendorListVersion (12 bits)
        writer.write(120, 12, u64::from(vendor_list_version));
        // TcfPolicyVersion (6 bits) = 2
        writer.write(132, 6, 2);
        // IsServiceSpecific (1 bit) = 0
        // UseNonStandardTexts (1 bit) = 0
        // SpecialFeatureOptIns (12 bits) = 0
        // PurposesConsent (24 bits)
        for (i, &consented) in purpose_consents.iter().enumerate() {
            if consented && i < 24 {
                writer.write_bool(152 + i, true);
            }
        }
        // PurposesLITransparency (24 bits) = 0
        // PurposeOneTreatment (1 bit) = 0
        // PublisherCC (12 bits) - same as language
        writer.write(201, 6, u64::from(language[0] - b'A'));
        writer.write(207, 6, u64::from(language[1] - b'A'));
        // MaxVendorConsentId (16 bits)
        writer.write(213, 16, u64::from(max_vendor_id));
        // IsRangeEncoding (1 bit) = 0 (bitfield)
        writer.write_bool(229, false);
        // Vendor consent bits
        for (i, &consented) in vendor_consent_bits.iter().enumerate() {
            if consented {
                writer.write_bool(230 + i, true);
            }
        }

        buf
    }

    /// Simple bit writer for test data construction.
    struct BitWriter<'a> {
        bytes: &'a mut [u8],
    }

    impl<'a> BitWriter<'a> {
        fn new(bytes: &'a mut [u8]) -> Self {
            Self { bytes }
        }

        fn write_bool(&mut self, bit_offset: usize, value: bool) {
            if value {
                let byte_idx = bit_offset / 8;
                let bit_idx = 7 - (bit_offset % 8);
                if byte_idx < self.bytes.len() {
                    self.bytes[byte_idx] |= 1 << bit_idx;
                }
            }
        }

        fn write(&mut self, bit_offset: usize, num_bits: usize, value: u64) {
            for i in 0..num_bits {
                let bit = (value >> (num_bits - 1 - i)) & 1 == 1;
                self.write_bool(bit_offset + i, bit);
            }
        }
    }
}
