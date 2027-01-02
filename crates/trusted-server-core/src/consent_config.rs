//! Consent forwarding configuration types.
//!
//! Defines the `[consent]` TOML section and its nested sub-sections for
//! controlling how Trusted Server interprets, validates, and forwards
//! privacy consent signals to advertising partners.

use serde::{Deserialize, Serialize};

/// TCF spec recommends 13 months (≈395 days).
const MAX_CONSENT_AGE_DAYS: u32 = 395;

/// How many days newer one string must be to win under the `newest` strategy.
const FRESHNESS_THRESHOLD_DAYS: u32 = 30;

/// EU member states, non-EU EEA countries, the UK and separately coded EU territories.
///
/// Switzerland (`CH`) is intentionally excluded: the Swiss FADP mirrors GDPR
/// but is a separate legal regime. Publishers operating in Switzerland can add
/// `CH` to `consent.gdpr.applies_in` in their configuration.
const GDPR_COUNTRIES: &[&str] = &[
    "AT", "BE", "BG", "HR", "CY", "CZ", "DK", "EE", "FI", "FR", "DE", "GR", "HU", "IE", "IT", "LV",
    "LT", "LU", "MT", "NL", "PL", "PT", "RO", "SK", "SI", "ES", "SE", "IS", "LI", "NO", "GB", "AX",
    "GF", "GP", "MQ", "RE", "YT", "MF",
];

/// US states with active comprehensive privacy laws (as of 2026).
const US_PRIVACY_STATES: &[&str] = &[
    "CA", "VA", "CO", "CT", "UT", "MT", "OR", "TX", "FL", "DE", "IA", "NE", "NH", "NJ", "TN", "MN",
    "MD", "IN", "KY", "RI",
];

/// Converts a static `&[&str]` slice to an owned `Vec<String>`.
fn str_vec(codes: &[&str]) -> Vec<String> {
    codes.iter().copied().map(String::from).collect()
}

/// Top-level consent configuration (`[consent]` in TOML).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ConsentConfig {
    /// Operating mode for consent handling.
    ///
    /// - `"interpreter"` — decode consent strings and forward structured data
    ///   (recommended; enables observability and enforcement).
    /// - `"proxy"` — forward raw strings without decoding.
    #[serde(default = "default_consent_mode")]
    pub mode: ConsentMode,

    /// Whether to check consent expiration based on TCF timestamps.
    #[serde(default = "default_true")]
    pub check_expiration: bool,

    /// Maximum consent age in days before it is considered expired.
    ///
    /// TCF spec recommends 13 months (≈395 days). Valid range: 1–3650.
    /// Values outside this range are clamped during [`validate`](Self::validate).
    #[serde(default = "default_max_consent_age_days")]
    pub max_consent_age_days: u32,

    /// GDPR jurisdiction configuration.
    #[serde(default)]
    pub gdpr: GdprConfig,

    /// US state privacy law configuration.
    #[serde(default)]
    pub us_states: UsStatesConfig,

    /// Defaults for constructing a US Privacy string when only `Sec-GPC`
    /// is present and no explicit `us_privacy` cookie exists.
    #[serde(default)]
    pub us_privacy_defaults: UsPrivacyDefaultsConfig,

    /// How to resolve conflicts when both a standalone TC string and a GPP EU
    /// TCF section are present but disagree on storage (Purpose 1) or EID
    /// transmission (Purposes 1 and 4). Expired strings are dropped before
    /// conflict resolution runs.
    #[serde(default)]
    pub conflict_resolution: ConflictResolutionConfig,
}

impl Default for ConsentConfig {
    fn default() -> Self {
        Self {
            mode: ConsentMode::Interpreter,
            check_expiration: true,
            max_consent_age_days: MAX_CONSENT_AGE_DAYS,
            gdpr: GdprConfig::default(),
            us_states: UsStatesConfig::default(),
            us_privacy_defaults: UsPrivacyDefaultsConfig::default(),
            conflict_resolution: ConflictResolutionConfig::default(),
        }
    }
}

impl ConsentConfig {
    /// Clamps configuration values to valid ranges and logs warnings.
    ///
    /// Call after deserialization to catch out-of-range values early.
    pub fn validate(&mut self) {
        let clamped = self.max_consent_age_days.clamp(1, 3650);
        if clamped != self.max_consent_age_days {
            log::warn!(
                "max_consent_age_days={} is outside the valid range 1\u{2013}3650; clamped to {clamped}",
                self.max_consent_age_days
            );
            self.max_consent_age_days = clamped;
        }
    }
}

// ---------------------------------------------------------------------------
// Consent mode
// ---------------------------------------------------------------------------

/// Operating mode for the consent pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ConsentMode {
    /// Decode consent strings and forward structured data.
    Interpreter,
    /// Forward raw strings without decoding.
    Proxy,
}

// ---------------------------------------------------------------------------
// Consent forwarding mode (per-partner)
// ---------------------------------------------------------------------------

/// How consent signals are forwarded to a specific partner integration.
///
/// Controls whether consent travels through the `OpenRTB` body, consent
/// cookies, or both. PBS permits only allowlisted consent cookies and omits
/// the entire `Cookie` header in [`Self::OpenrtbOnly`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ConsentForwardingMode {
    /// Forward consent in the `OpenRTB` body only; PBS sends no `Cookie` header.
    OpenrtbOnly,
    /// Prefer consent cookies; omit cookie-sourced body consent when cookies
    /// can carry it safely. Policy-sourced signals retain a body fallback.
    CookiesOnly,
    /// Forward consent in both cookies and body (default).
    #[default]
    Both,
}

impl ConsentForwardingMode {
    /// Whether consent fields should be included in the request body.
    ///
    /// Returns `true` for [`OpenrtbOnly`](Self::OpenrtbOnly) and
    /// [`Both`](Self::Both); `false` for [`CookiesOnly`](Self::CookiesOnly).
    #[must_use]
    pub const fn includes_body_consent(self) -> bool {
        !matches!(self, Self::CookiesOnly)
    }
}

// ---------------------------------------------------------------------------
// GDPR
// ---------------------------------------------------------------------------

/// GDPR jurisdiction configuration (`[consent.gdpr]`).
///
/// A country or territory code in `applies_in` selects the GDPR opt-in rules.
/// A match does not grant consent. An explicit list replaces the defaults.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GdprConfig {
    /// Country and territory codes that select GDPR opt-in rules.
    #[serde(default = "default_gdpr_countries")]
    pub applies_in: Vec<String>,
}

impl Default for GdprConfig {
    fn default() -> Self {
        Self {
            applies_in: str_vec(GDPR_COUNTRIES),
        }
    }
}

// ---------------------------------------------------------------------------
// US States
// ---------------------------------------------------------------------------

/// US state privacy law configuration (`[consent.us_states]`).
///
/// Config-driven to avoid recompilation when new state laws take effect.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UsStatesConfig {
    /// Apply US state rules to every US reader, including unresolved regions.
    ///
    /// Defaults to `false`, using [`Self::privacy_states`] to select regions.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub all_states: bool,

    /// US state codes with active comprehensive privacy laws.
    #[serde(default = "default_us_privacy_states")]
    pub privacy_states: Vec<String>,
}

impl Default for UsStatesConfig {
    fn default() -> Self {
        Self {
            all_states: false,
            privacy_states: str_vec(US_PRIVACY_STATES),
        }
    }
}

// ---------------------------------------------------------------------------
// US Privacy defaults (GPC handling)
// ---------------------------------------------------------------------------

/// Publisher-configurable defaults for constructing a US Privacy string
/// when only the `Sec-GPC` header is present (`[consent.us_privacy_defaults]`).
///
/// These reflect the publisher's actual compliance posture — they are
/// **publisher policy**, not protocol requirements.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UsPrivacyDefaultsConfig {
    /// Whether the publisher has actually shown a CCPA notice to the user.
    #[serde(default = "default_true")]
    pub notice_given: bool,

    /// Whether the publisher is subject to the Limited Service Provider
    /// Agreement.
    #[serde(default)]
    pub lspa_covered: bool,

    /// Whether a `Sec-GPC: 1` header should be interpreted as an opt-out
    /// of sale.
    #[serde(default = "default_true")]
    pub gpc_implies_optout: bool,
}

impl Default for UsPrivacyDefaultsConfig {
    fn default() -> Self {
        Self {
            notice_given: true,
            lspa_covered: false,
            gpc_implies_optout: true,
        }
    }
}

// ---------------------------------------------------------------------------
// Conflict resolution
// ---------------------------------------------------------------------------

/// How to resolve disagreements between GPP and TC String when both are
/// present (`[consent.conflict_resolution]`).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ConflictResolutionConfig {
    /// Resolution strategy.
    #[serde(default = "default_conflict_mode")]
    pub mode: ConflictMode,

    /// How many days newer one string must be to win under the `newest`
    /// strategy.
    #[serde(default = "default_freshness_threshold_days")]
    pub freshness_threshold_days: u32,
}

impl Default for ConflictResolutionConfig {
    fn default() -> Self {
        Self {
            mode: ConflictMode::Restrictive,
            freshness_threshold_days: FRESHNESS_THRESHOLD_DAYS,
        }
    }
}

/// Conflict resolution strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ConflictMode {
    /// Use the signal that grants less when signals disagree (most
    /// restrictive).
    Restrictive,
    /// Use the signal newer by more than the freshness threshold, otherwise
    /// fall back to `Restrictive`.
    Newest,
    /// Use the signal that grants more when signals disagree (least
    /// restrictive).
    Permissive,
}

// ---------------------------------------------------------------------------
// Serde default value functions
// ---------------------------------------------------------------------------

const fn default_consent_mode() -> ConsentMode {
    ConsentMode::Interpreter
}

const fn default_true() -> bool {
    true
}

const fn default_max_consent_age_days() -> u32 {
    MAX_CONSENT_AGE_DAYS
}

const fn default_conflict_mode() -> ConflictMode {
    ConflictMode::Restrictive
}

const fn default_freshness_threshold_days() -> u32 {
    FRESHNESS_THRESHOLD_DAYS
}

fn default_gdpr_countries() -> Vec<String> {
    str_vec(GDPR_COUNTRIES)
}

fn default_us_privacy_states() -> Vec<String> {
    str_vec(US_PRIVACY_STATES)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::{ConflictMode, ConsentConfig, ConsentMode, UsStatesConfig};

    #[derive(Debug, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct LegacyUsStatesConfig {
        privacy_states: Vec<String>,
    }

    #[test]
    fn us_all_states_wire_format_preserves_legacy_defaults() {
        for (case, all_states) in [("disabled", false), ("enabled", true)] {
            let config = UsStatesConfig {
                all_states,
                ..UsStatesConfig::default()
            };
            let value = serde_json::to_value(&config).expect("should serialize US state policy");
            let legacy = serde_json::from_value::<LegacyUsStatesConfig>(value.clone());

            if all_states {
                assert_eq!(
                    value["all_states"],
                    serde_json::json!(true),
                    "{case}: should serialize switch"
                );
                let error = legacy.expect_err("should require a new reader");
                assert!(
                    error.to_string().contains("all_states"),
                    "{case}: should identify the unsupported key"
                );
            } else {
                assert!(
                    value.get("all_states").is_none(),
                    "{case}: should omit switch for legacy readers"
                );
                assert_eq!(
                    legacy.expect("should decode legacy schema").privacy_states,
                    config.privacy_states,
                    "{case}: should preserve configured states"
                );
            }
            let decoded: UsStatesConfig =
                serde_json::from_value(value).expect("should decode US state policy");
            assert_eq!(
                decoded.all_states, all_states,
                "{case}: should preserve the switch"
            );
        }
    }

    #[test]
    fn empty_json_and_rust_defaults_share_a_policy() {
        let empty_json: ConsentConfig =
            serde_json::from_value(serde_json::json!({})).expect("should decode defaults");
        for (case, config) in [
            ("Default", ConsentConfig::default()),
            ("empty JSON", empty_json),
        ] {
            assert_eq!(
                config.mode,
                ConsentMode::Interpreter,
                "{case}: default mode should be interpreter"
            );

            assert!(
                config.check_expiration,
                "{case}: expiration checking should be enabled by default"
            );
            assert_eq!(
                config.max_consent_age_days, 395,
                "{case}: default max age should be 395 days"
            );

            let countries = &config.gdpr.applies_in;
            assert!(
                countries.contains(&"DE".to_owned()),
                "{case}: should include Germany"
            );
            assert!(
                countries.contains(&"NO".to_owned()),
                "{case}: should include Norway (EEA)"
            );
            assert!(
                countries.contains(&"GB".to_owned()),
                "{case}: should include UK"
            );
            assert_eq!(
                countries.len(),
                38,
                "{case}: should cover 27 EU members, 3 other EEA countries, the UK and 7 EU territories"
            );

            assert!(
                config.us_states.privacy_states.contains(&"CA".to_owned()),
                "{case}: should include California"
            );

            let defaults = &config.us_privacy_defaults;
            assert!(
                defaults.notice_given,
                "{case}: notice_given should default to true"
            );
            assert!(
                !defaults.lspa_covered,
                "{case}: lspa_covered should default to false"
            );
            assert!(
                defaults.gpc_implies_optout,
                "{case}: gpc_implies_optout should default to true"
            );

            assert_eq!(
                config.conflict_resolution.mode,
                ConflictMode::Restrictive,
                "{case}: default conflict mode should be restrictive"
            );
            assert_eq!(
                config.conflict_resolution.freshness_threshold_days, 30,
                "{case}: default freshness threshold should be 30 days"
            );
        }
    }

    #[test]
    fn deserializes_proxy_mode() {
        let config: ConsentConfig =
            serde_json::from_str(r#"{"mode": "proxy"}"#).expect("should deserialize proxy mode");
        assert_eq!(config.mode, ConsentMode::Proxy, "should parse proxy mode");
    }

    #[test]
    fn consent_forwarding_mode_includes_body_consent_except_cookies_only() {
        use super::ConsentForwardingMode;

        assert!(
            ConsentForwardingMode::OpenrtbOnly.includes_body_consent(),
            "openrtb_only should include body consent"
        );
        assert!(
            !ConsentForwardingMode::CookiesOnly.includes_body_consent(),
            "cookies_only should not include body consent"
        );
        assert!(
            ConsentForwardingMode::Both.includes_body_consent(),
            "both should include body consent"
        );
    }

    #[test]
    fn deserializes_full_config() {
        let json = serde_json::json!({
            "mode": "interpreter",
            "check_expiration": false,
            "max_consent_age_days": 180,
            "gdpr": { "applies_in": ["DE", "FR"] },
            "us_states": { "privacy_states": ["CA"] },
            "us_privacy_defaults": {
                "notice_given": false,
                "lspa_covered": true,
                "gpc_implies_optout": false
            },
            "conflict_resolution": {
                "mode": "newest",
                "freshness_threshold_days": 15
            }
        });
        let config: ConsentConfig =
            serde_json::from_value(json).expect("should deserialize full config");
        assert!(!config.check_expiration);
        assert_eq!(config.max_consent_age_days, 180);
        assert_eq!(config.gdpr.applies_in, vec!["DE", "FR"]);
        assert_eq!(config.us_states.privacy_states, vec!["CA"]);
        assert!(!config.us_privacy_defaults.notice_given);
        assert!(config.us_privacy_defaults.lspa_covered);
        assert_eq!(config.conflict_resolution.mode, ConflictMode::Newest);
        assert_eq!(config.conflict_resolution.freshness_threshold_days, 15);
    }
}
