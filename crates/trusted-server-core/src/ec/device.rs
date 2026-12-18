//! Device signal derivation for bot detection and browser classification.
//!
//! All functions in this module are pure computations — no KV I/O or
//! platform SDK calls. The shared identity app passes the User-Agent, the
//! trusted JA4 from `EdgeZero`'s request ingress, and the platform's HTTP/2
//! fingerprint here for classification.
//!
//! # Signals
//!
//! - **`is_mobile`** — `0` desktop, `1` mobile, `2` unknown (rare; bots or
//!   hardened clients)
//! - **`ja4_class`** — JA4 Section 1 only (browser family identifier)
//! - **`platform_class`** — coarse OS family from UA
//! - **`h2_fp_hash`** — SHA256 prefix (12 hex chars) of raw H2 SETTINGS
//! - **`known_browser`** — `true` if `ja4_class` + `h2_fp_hash` match a known
//!   browser pattern; `None` for unknown. Analytics only.
//! - **`ja4_contradiction`** — `true` when a trusted JA4's TLS client family
//!   contradicts the User-Agent's browser family (ID-7); never stored
//!
//! Under the default `lenient` browser gate only a known non-browser or a
//! trusted JA4 contradiction refuses identity creation and record writes;
//! missing or unknown signals never do. The `strict` gate also refuses a
//! request missing either `ja4_class` or `platform_class`.

use sha2::{Digest as _, Sha256};

use super::ja4_family;
use super::kv_types::KvDevice;
use crate::settings::{BrowserGate, Ja4ContradictionExempt};

/// Device signals derived from a single request.
///
/// Computed by the shared identity app from the User-Agent, trusted JA4 and
/// HTTP/2 data for storage and gating decisions. This type lives in core so it
/// can be used in [`KvDevice`] construction and tested without Fastly.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceSignals {
    /// `0` = desktop, `1` = mobile, `2` = unknown.
    pub is_mobile: u8,
    /// JA4 Section 1 (e.g. `"t13d1516h2"`).
    pub ja4_class: Option<String>,
    /// Coarse OS family: `"mac"`, `"windows"`, `"ios"`, `"android"`,
    /// `"linux"`.
    pub platform_class: Option<String>,
    /// SHA256 prefix (12 hex chars) of the raw H2 SETTINGS string.
    pub h2_fp_hash: Option<String>,
    /// `true` = known browser, `false` = known non-browser, `None` = unknown.
    pub known_browser: Option<bool>,
    /// `true` when a trusted JA4's TLS client family contradicts the
    /// User-Agent's browser family and `[ec].ja4_contradiction_exempt` does
    /// not exempt it. Gates creation only; it is not stored.
    pub ja4_contradiction: bool,
}

impl DeviceSignals {
    /// Derives all device signals from raw request data.
    ///
    /// `ua` is the `User-Agent` header value. `ja4` is the full trusted JA4
    /// fingerprint; only its section 1 is kept. `h2_fp` is the raw H2
    /// SETTINGS string.
    ///
    /// A JA4 whose TLS client family contradicts the User-Agent's browser
    /// family sets [`Self::ja4_contradiction`].
    #[must_use]
    pub fn derive(ua: &str, ja4: Option<&str>, h2_fp: Option<&str>) -> Self {
        Self::derive_with_tls_rule(ua, ja4, h2_fp, Ja4ContradictionExempt::Off)
    }

    /// Derives device signals as [`Self::derive`] does, except that a
    /// contradiction `exempt` (`[ec].ja4_contradiction_exempt`) covers does
    /// not set [`Self::ja4_contradiction`].
    #[must_use]
    pub fn derive_with_tls_rule(
        ua: &str,
        ja4: Option<&str>,
        h2_fp: Option<&str>,
        exempt: Ja4ContradictionExempt,
    ) -> Self {
        let is_mobile = parse_is_mobile(ua);
        let ja4_class = ja4.and_then(extract_ja4_section1);
        let platform_class = parse_platform_class(ua);
        let h2_fp_hash = h2_fp.map(compute_h2_fp_hash);
        let known_browser = evaluate_known_browser(ja4_class.as_deref(), h2_fp_hash.as_deref());
        let ja4_contradiction =
            ja4.is_some_and(|ja4| ja4_family::contradicts_user_agent(ua, ja4, exempt));

        Self {
            is_mobile,
            ja4_class,
            platform_class,
            h2_fp_hash,
            known_browser,
            ja4_contradiction,
        }
    }

    /// Returns `true` when the request looks like a real browser.
    ///
    /// Checks for the presence of recognizable signals rather than matching
    /// against a hardcoded signal allowlist. Real browsers always
    /// produce a valid TLS probabilistic identifier (`ja4_class`) and a recognizable UA
    /// platform string (`platform_class`). Raw HTTP clients (curl, Python
    /// requests, Go net/http, headless scrapers) typically lack one or both.
    ///
    /// # Threat model
    ///
    /// This heuristic is intentionally aimed at filtering obvious
    /// missing-signal traffic, not at resisting deliberate spoofing. A bot
    /// that forges plausible JA4 and UA inputs may still pass; deeper
    /// consistency checks can be added later if product requirements demand
    /// stronger spoof resistance.
    ///
    /// This check ignores `known_browser`; [`Self::allows_creation`] applies
    /// it, and this check only under [`BrowserGate::Strict`].
    #[must_use]
    pub fn looks_like_browser(&self) -> bool {
        self.ja4_class.is_some() && self.platform_class.is_some()
    }

    /// Returns `true` when these signals allow Edge Cookie creation under
    /// `gate`.
    ///
    /// Both rules block a known non-browser and a trusted JA4 that
    /// contradicts the User-Agent's browser family
    /// ([`Self::ja4_contradiction`]). [`BrowserGate::Strict`] also requires
    /// [`Self::looks_like_browser`].
    #[must_use]
    pub fn allows_creation(&self, gate: BrowserGate) -> bool {
        let known_non_browser = self.known_browser == Some(false) || self.ja4_contradiction;
        match gate {
            BrowserGate::Lenient => !known_non_browser,
            BrowserGate::Strict => !known_non_browser && self.looks_like_browser(),
        }
    }

    /// Converts these signals into a [`KvDevice`] for KV storage.
    #[must_use]
    pub fn to_kv_device(&self) -> KvDevice {
        KvDevice {
            is_mobile: self.is_mobile,
            ja4_class: self.ja4_class.clone(),
            platform_class: self.platform_class.clone(),
            h2_fp_hash: self.h2_fp_hash.clone(),
            known_browser: self.known_browser,
        }
    }
}

/// Device is a desktop (confirmed via UA platform token).
const MOBILE_DESKTOP: u8 = 0;
/// Device is a mobile (confirmed via UA mobile token).
const MOBILE_MOBILE: u8 = 1;
/// Device type is genuinely unknown (typically bots or hardened clients).
const MOBILE_UNKNOWN: u8 = 2;

/// Derives mobile signal from the User-Agent string.
///
/// Returns [`MOBILE_DESKTOP`] for confirmed desktop,
/// [`MOBILE_MOBILE`] for confirmed mobile,
/// [`MOBILE_UNKNOWN`] for genuinely unknown (typically bots or hardened clients).
#[must_use]
fn parse_is_mobile(ua: &str) -> u8 {
    // Mobile patterns checked first — more specific.
    if ua.contains("iPhone") || ua.contains("iPad") || ua.contains("Android") {
        return MOBILE_MOBILE;
    }
    if ua.contains("Macintosh") || ua.contains("Windows") || ua.contains("Linux") {
        return MOBILE_DESKTOP;
    }
    MOBILE_UNKNOWN
}

/// Parses coarse OS family from the User-Agent string.
///
/// Returns `None` when no recognized platform pattern is found.
#[must_use]
fn parse_platform_class(ua: &str) -> Option<String> {
    // Order matters: check mobile-specific patterns before generic ones.
    if ua.contains("iPhone") || ua.contains("iPad") {
        return Some("ios".to_owned());
    }
    if ua.contains("Android") {
        return Some("android".to_owned());
    }
    if ua.contains("Macintosh") {
        return Some("mac".to_owned());
    }
    if ua.contains("Windows NT") {
        return Some("windows".to_owned());
    }
    if ua.contains("Linux") {
        return Some("linux".to_owned());
    }
    None
}

/// Extracts Section 1 from a full JA4 string.
///
/// JA4 format: `section1_section2_section3` separated by underscores.
/// Section 1 identifies browser family (cipher count, extension count,
/// ALPN) without uniquely identifying a device.
///
/// Returns `None` if the input is empty or has no underscore-delimited
/// section.
#[must_use]
fn extract_ja4_section1(full_ja4: &str) -> Option<String> {
    let section1 = full_ja4.split('_').next()?;
    if section1.is_empty() {
        return None;
    }
    Some(section1.to_owned())
}

/// Computes a 12-hex-char prefix of the SHA256 hash of the raw H2
/// SETTINGS string.
///
/// The raw string looks like `"1:65536;2:0;4:6291456;6:262144"`.
#[must_use]
fn compute_h2_fp_hash(raw_h2_fp: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(raw_h2_fp.as_bytes());
    let digest = hasher.finalize();
    hex::encode(&digest[..6])
}

/// Known browser signal allowlist.
///
/// Each entry is `(ja4_class, h2_fp_prefix, known_browser)`.
/// `h2_fp_prefix` is the raw H2 SETTINGS string (not the hash) — we
/// compare against the hash computed from it.
///
/// Empirically derived from Fastly Compute production responses (2026-04-03).
const KNOWN_BROWSERS: &[(&str, &str, bool)] = &[
    // Chrome/Mac v146
    ("t13d1516h2", "1:65536;2:0;4:6291456;6:262144", true),
    // Safari/Mac v26 and Safari/iOS v26
    ("t13d2013h2", "2:0;3:100;4:2097152", true),
    // Firefox/Mac v149
    ("t13d1717h2", "1:65536;2:0;4:131072;5:16384", true),
];

/// Returns H2 SETTINGS hashes for the known browser allowlist.
///
/// Computed once on first call and cached via `OnceLock`.
fn known_browser_h2_hashes() -> &'static Vec<(&'static str, String, bool)> {
    static CACHE: std::sync::OnceLock<Vec<(&str, String, bool)>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| {
        KNOWN_BROWSERS
            .iter()
            .map(|(ja4, h2_raw, known)| (*ja4, compute_h2_fp_hash(h2_raw), *known))
            .collect()
    })
}

/// Evaluates whether a request comes from a known browser.
///
/// Returns the `known_browser` flag of the [`KNOWN_BROWSERS`] entry that
/// `ja4_class` + `h2_fp_hash` match, or `None` for an unrecognized
/// combination. Every entry lists a browser, so in practice this yields
/// `Some(true)` or `None` and feeds analytics only; the family rule in
/// [`ja4_family`] sets [`DeviceSignals::ja4_contradiction`] instead.
///
/// Both signals must be present for a match — if either is `None`,
/// returns `None`.
#[must_use]
fn evaluate_known_browser(ja4_class: Option<&str>, h2_fp_hash: Option<&str>) -> Option<bool> {
    let ja4 = ja4_class?;
    let h2_hash = h2_fp_hash?;

    for (known_ja4, known_h2_hash, is_browser) in known_browser_h2_hashes() {
        if ja4 == *known_ja4 && h2_hash == *known_h2_hash {
            return Some(*is_browser);
        }
    }

    // No match — unknown client.
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::ja4::{
        CHROMIUM_JA4, FIREFOX_JA4, NEWER_CHROMIUM_JA4, PYTHON_JA4, SAFARI_JA4, UNLISTED_JA4,
    };

    // Chrome Mac UA
    const CHROME_MAC_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) \
        AppleWebKit/537.36 (KHTML, like Gecko) Chrome/146.0.0.0 Safari/537.36";

    // Safari iOS UA
    const SAFARI_IOS_UA: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 26_0 like Mac OS X) \
        AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Mobile/15E148 Safari/604.1";

    // Safari Mac UA
    const SAFARI_MAC_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) \
        AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15";

    // Firefox Mac UA
    const FIREFOX_MAC_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10.15; \
        rv:149.0) Gecko/20100101 Firefox/149.0";

    // Android Chrome UA
    const CHROME_ANDROID_UA: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) \
        AppleWebKit/537.36 (KHTML, like Gecko) Chrome/146.0.0.0 Mobile Safari/537.36";

    // Windows Chrome UA
    const CHROME_WINDOWS_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
        AppleWebKit/537.36 (KHTML, like Gecko) Chrome/146.0.0.0 Safari/537.36";

    // Bot/empty UA
    const BOT_UA: &str = "Googlebot/2.1 (+http://www.google.com/bot.html)";

    #[test]
    fn classifies_mobile_and_platform_from_user_agent() {
        let linux = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36";
        let ipad = "Mozilla/5.0 (iPad; CPU OS 26_0 like Mac OS X) \
            AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/604.1";
        for (case, ua, mobile, platform) in [
            ("Chrome/Mac", CHROME_MAC_UA, Some(0), Some("mac")),
            ("Safari/Mac", SAFARI_MAC_UA, Some(0), Some("mac")),
            ("Firefox/Mac", FIREFOX_MAC_UA, Some(0), Some("mac")),
            (
                "Chrome/Windows",
                CHROME_WINDOWS_UA,
                Some(0),
                Some("windows"),
            ),
            ("Safari/iOS", SAFARI_IOS_UA, Some(1), Some("ios")),
            (
                "Chrome/Android precedes Linux",
                CHROME_ANDROID_UA,
                Some(1),
                Some("android"),
            ),
            ("Linux", linux, None, Some("linux")),
            ("iPad", ipad, Some(1), Some("ios")),
            ("bot", BOT_UA, Some(2), None),
            ("empty", "", Some(2), None),
        ] {
            if let Some(mobile) = mobile {
                assert_eq!(
                    parse_is_mobile(ua),
                    mobile,
                    "{case}: should classify mobile"
                );
            }
            assert_eq!(
                parse_platform_class(ua).as_deref(),
                platform,
                "{case}: should classify platform"
            );
        }
    }

    #[test]
    fn extracts_ja4_class_from_full_or_section_one_input() {
        for (input, expected) in [
            ("t13d1516h2_8daaf6152771_e5627efa2ab1", Some("t13d1516h2")),
            ("t13d1516h2", Some("t13d1516h2")),
            ("", None),
        ] {
            assert_eq!(
                extract_ja4_section1(input).as_deref(),
                expected,
                "{input:?}: should extract section one"
            );
        }
    }

    #[test]
    fn h2_fp_hash_deterministic() {
        let hash1 = compute_h2_fp_hash("1:65536;2:0;4:6291456;6:262144");
        let hash2 = compute_h2_fp_hash("1:65536;2:0;4:6291456;6:262144");
        assert_eq!(hash1, hash2, "should be deterministic");
        assert_eq!(hash1.len(), 12, "should be 12 hex chars");
        let safari = compute_h2_fp_hash("2:0;3:100;4:2097152");
        assert_ne!(
            hash1, safari,
            "should produce different hashes for different inputs"
        );
    }

    #[test]
    fn known_browsers_match_allowlisted_ja4_and_http2_pairs() {
        let h2_safari = compute_h2_fp_hash("2:0;3:100;4:2097152");
        let h2_chrome = compute_h2_fp_hash("1:65536;2:0;4:6291456;6:262144");
        let h2_firefox = compute_h2_fp_hash("1:65536;2:0;4:131072;5:16384");
        let h2_unknown = compute_h2_fp_hash("1:1;2:2;3:3");
        for (case, ja4, h2, expected) in [
            (
                "Chrome",
                Some("t13d1516h2"),
                Some(h2_chrome.as_str()),
                Some(true),
            ),
            (
                "Safari",
                Some("t13d2013h2"),
                Some(h2_safari.as_str()),
                Some(true),
            ),
            (
                "Firefox",
                Some("t13d1717h2"),
                Some(h2_firefox.as_str()),
                Some(true),
            ),
            (
                "unknown pair",
                Some("t13d9999h2"),
                Some(h2_unknown.as_str()),
                None,
            ),
            (
                "Chrome JA4 and Safari H2",
                Some("t13d1516h2"),
                Some(h2_safari.as_str()),
                None,
            ),
            ("missing JA4", None, Some("abcdef123456"), None),
            ("missing H2", Some("t13d1516h2"), None, None),
            ("both absent", None, None, None),
        ] {
            assert_eq!(
                evaluate_known_browser(ja4, h2),
                expected,
                "{case}: should match only allowlisted pairs"
            );
        }
    }

    #[test]
    fn derives_device_signals_for_browser_and_bot_inputs() {
        for (case, ua, ja4, h2, mobile, ja4_class, platform, known) in [
            (
                "Chrome/Mac",
                CHROME_MAC_UA,
                Some("t13d1516h2_8daaf6152771_e5627efa2ab1"),
                Some("1:65536;2:0;4:6291456;6:262144"),
                0,
                Some("t13d1516h2"),
                Some("mac"),
                Some(true),
            ),
            (
                "Safari/iOS",
                SAFARI_IOS_UA,
                Some("t13d2013h2_abcdef123456_fedcba654321"),
                Some("2:0;3:100;4:2097152"),
                1,
                Some("t13d2013h2"),
                Some("ios"),
                Some(true),
            ),
            ("bot", BOT_UA, None, None, 2, None, None, None),
        ] {
            let signals = DeviceSignals::derive(ua, ja4, h2);
            assert_eq!(
                signals.is_mobile, mobile,
                "{case}: should derive mobile class"
            );
            assert_eq!(
                signals.ja4_class.as_deref(),
                ja4_class,
                "{case}: should derive JA4 class"
            );
            assert_eq!(
                signals.platform_class.as_deref(),
                platform,
                "{case}: should derive platform"
            );
            assert_eq!(
                signals.h2_fp_hash.is_some(),
                h2.is_some(),
                "{case}: should hash present H2 settings"
            );
            assert_eq!(
                signals.known_browser, known,
                "{case}: should derive known browser classification"
            );
        }
    }

    #[test]
    fn to_kv_device_conversion() {
        let signals = DeviceSignals::derive(
            CHROME_MAC_UA,
            Some("t13d1516h2_8daaf6152771_e5627efa2ab1"),
            Some("1:65536;2:0;4:6291456;6:262144"),
        );
        let device = signals.to_kv_device();

        assert_eq!(device.is_mobile, signals.is_mobile);
        assert_eq!(device.ja4_class, signals.ja4_class);
        assert_eq!(device.platform_class, signals.platform_class);
        assert_eq!(device.h2_fp_hash, signals.h2_fp_hash);
        assert_eq!(device.known_browser, signals.known_browser);
    }

    #[test]
    fn looks_like_browser_requires_a_platform_and_ja4() {
        for (case, ua, ja4, h2, looks, known) in [
            (
                "recognized browser",
                CHROME_MAC_UA,
                Some("t13d1516h2_8daaf6152771_e5627efa2ab1"),
                Some("1:65536;2:0;4:6291456;6:262144"),
                true,
                Some(true),
            ),
            (
                "unknown pair with usable platform and JA4",
                CHROME_WINDOWS_UA,
                Some("t13d9999h2_unknown_unknown"),
                Some("99:99;88:88"),
                true,
                None,
            ),
            ("bot without JA4", BOT_UA, None, None, false, None),
            (
                "browser missing JA4",
                CHROME_MAC_UA,
                None,
                Some("1:65536"),
                false,
                None,
            ),
            (
                "JA4 without a known platform",
                BOT_UA,
                Some("t13d1516h2_abc_def"),
                None,
                false,
                None,
            ),
        ] {
            let signals = DeviceSignals::derive(ua, ja4, h2);
            assert_eq!(
                signals.looks_like_browser(),
                looks,
                "{case}: should require platform and JA4"
            );
            assert_eq!(
                signals.known_browser, known,
                "{case}: should keep the allowlist result"
            );
        }
    }

    #[test]
    fn creation_gates_distinguish_missing_signals_from_contradictions() {
        for (case, ua, ja4, h2, known_non_browser, contradicts, lenient, strict) in [
            (
                "complete Chrome signal",
                CHROME_MAC_UA,
                Some("t13d1516h2_8daaf6152771_e5627efa2ab1"),
                None,
                false,
                false,
                true,
                true,
            ),
            (
                "browser without JA4",
                CHROME_MAC_UA,
                None,
                None,
                false,
                false,
                true,
                false,
            ),
            (
                "unrecognized platform",
                BOT_UA,
                Some("t13d1516h2_8daaf6152771_e5627efa2ab1"),
                None,
                false,
                false,
                true,
                false,
            ),
            (
                "known non-browser",
                CHROME_MAC_UA,
                Some("t13d1516h2_8daaf6152771_e5627efa2ab1"),
                None,
                true,
                false,
                false,
                false,
            ),
            (
                "browser UA with non-browser TLS",
                CHROME_MAC_UA,
                Some(PYTHON_JA4),
                Some("1:65536;2:0;4:6291456;6:262144"),
                false,
                true,
                false,
                false,
            ),
            (
                "Firefox UA with Chromium JA4",
                FIREFOX_MAC_UA,
                Some(CHROMIUM_JA4),
                None,
                false,
                true,
                false,
                false,
            ),
            (
                "Safari UA with Chromium JA4",
                SAFARI_MAC_UA,
                Some(CHROMIUM_JA4),
                None,
                false,
                true,
                false,
                false,
            ),
            (
                "Chrome UA with Firefox JA4",
                CHROME_WINDOWS_UA,
                Some(FIREFOX_JA4),
                None,
                false,
                true,
                false,
                false,
            ),
            (
                "matching Firefox",
                FIREFOX_MAC_UA,
                Some(FIREFOX_JA4),
                None,
                false,
                false,
                true,
                true,
            ),
            (
                "matching desktop Safari",
                SAFARI_MAC_UA,
                Some(SAFARI_JA4),
                None,
                false,
                false,
                true,
                true,
            ),
            (
                "matching mobile Safari",
                SAFARI_IOS_UA,
                Some(SAFARI_JA4),
                None,
                false,
                false,
                true,
                true,
            ),
            (
                "newer matching Chromium",
                CHROME_MAC_UA,
                Some(NEWER_CHROMIUM_JA4),
                None,
                false,
                false,
                true,
                true,
            ),
            (
                "unlisted JA4",
                CHROME_MAC_UA,
                Some(UNLISTED_JA4),
                None,
                false,
                false,
                true,
                true,
            ),
        ] {
            let mut signals = DeviceSignals::derive(ua, ja4, h2);
            if known_non_browser {
                signals.known_browser = Some(false);
            } else {
                assert_eq!(
                    signals.known_browser, None,
                    "{case}: should not substitute a contradiction for an allowlist verdict"
                );
            }
            assert_eq!(
                signals.ja4_contradiction, contradicts,
                "{case}: should mark contradictions independently"
            );
            assert_eq!(
                signals.allows_creation(BrowserGate::Lenient),
                lenient,
                "{case}: should apply lenient gate"
            );
            assert_eq!(
                signals.allows_creation(BrowserGate::Strict),
                strict,
                "{case}: should apply strict gate"
            );
        }
        for (exempt, non_browser_refused, engine_mismatch_refused) in [
            (Ja4ContradictionExempt::Off, true, true),
            (Ja4ContradictionExempt::NonBrowser, false, true),
            (Ja4ContradictionExempt::All, false, false),
        ] {
            for (ja4, refused) in [
                (PYTHON_JA4, non_browser_refused),
                (FIREFOX_JA4, engine_mismatch_refused),
            ] {
                let signals =
                    DeviceSignals::derive_with_tls_rule(CHROME_MAC_UA, Some(ja4), None, exempt);
                assert_eq!(
                    signals.ja4_contradiction, refused,
                    "should flag a Chrome User-Agent with {ja4:?} only when {exempt:?} leaves it"
                );
            }
        }
    }

    #[test]
    fn a_contradiction_does_not_change_the_known_browser_analytics() {
        // Chrome's allowlisted JA4 class and HTTP/2 settings behind a Firefox
        // User-Agent: the allowlist still names a known browser, while the
        // family rule refuses creation.
        let signals = DeviceSignals::derive(
            FIREFOX_MAC_UA,
            Some(CHROMIUM_JA4),
            Some("1:65536;2:0;4:6291456;6:262144"),
        );

        assert!(signals.ja4_contradiction, "should flag the engine mismatch");
        assert_eq!(
            signals.known_browser,
            Some(true),
            "should keep the allowlist's known-browser classification"
        );
        assert_eq!(
            signals.to_kv_device().known_browser,
            Some(true),
            "should store the allowlist classification, not the contradiction"
        );
        for gate in [BrowserGate::Lenient, BrowserGate::Strict] {
            assert!(
                !signals.allows_creation(gate),
                "should refuse creation under {gate:?}"
            );
        }
    }
}
