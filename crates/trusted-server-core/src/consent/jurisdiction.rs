//! Jurisdiction detection for consent policy and observability.
//!
//! Geography selects the applicable privacy rules, never synthesizes consent.
//! Publisher configuration determines the regulated countries and US states.

use core::fmt;

use crate::consent_config::ConsentConfig;
use crate::geo::GeoInfo;

/// The privacy jurisdiction applicable to a request.
///
/// Derived from the user's geolocation and the publisher's configured
/// country/state lists. Used for consent policy, not consent synthesis.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Jurisdiction {
    /// GDPR applies (EU/EEA/UK per `consent.gdpr.applies_in`).
    Gdpr,
    /// A configured US privacy state, or `"US"` when the state is unresolved.
    ///
    /// The country-only fallback applies the same strict US consent rules.
    UsState(String),
    /// Geolocation is known but no matching regulation was found.
    NonRegulated,
    /// No geolocation data available — jurisdiction cannot be determined.
    #[default]
    Unknown,
}

impl fmt::Display for Jurisdiction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Gdpr => write!(f, "GDPR"),
            Self::UsState(state) if state == "US" => write!(f, "US"),
            Self::UsState(state) => write!(f, "US-{state}"),
            Self::NonRegulated => write!(f, "non-regulated"),
            Self::Unknown => write!(f, "unknown"),
        }
    }
}

/// Detects the privacy jurisdiction for a request based on geolocation.
///
/// Checks the user's country against `config.gdpr.applies_in`, and for US
/// users checks the region against `config.us_states.privacy_states`.
/// A missing or unreadable US region selects `UsState("US")`, applying the
/// strict US rules without guessing a state. Readable unlisted regions retain
/// [`Jurisdiction::NonRegulated`]. Configured state matches take precedence.
///
/// Returns [`Jurisdiction::Unknown`] when no geo data is available.
#[must_use]
pub fn detect_jurisdiction(geo: Option<&GeoInfo>, config: &ConsentConfig) -> Jurisdiction {
    let Some(geo) = geo else {
        return Jurisdiction::Unknown;
    };

    // Check GDPR countries first (EU/EEA/UK). This ordering also resolves
    // the `DE` code collision: ISO 3166-1 `DE` is Germany (GDPR), while
    // US-Delaware uses ISO 3166-2 `US-DE`. The US state check below only
    // triggers when `country == "US"`, so there is no actual ambiguity.
    if config
        .gdpr
        .applies_in
        .iter()
        .any(|code| code.eq_ignore_ascii_case(&geo.country))
    {
        return Jurisdiction::Gdpr;
    }

    if geo.country.eq_ignore_ascii_case("US") {
        if let Some(region) = &geo.region {
            if config
                .us_states
                .privacy_states
                .iter()
                .any(|state| state.eq_ignore_ascii_case(region))
            {
                return Jurisdiction::UsState(region.to_uppercase());
            }

            // Readable subdivision components contain one to three ASCII
            // alphanumerics. Do not require a catalogue match: valid unlisted
            // states must retain their existing policy.
            if (1..=3).contains(&region.len())
                && region.bytes().all(|byte| byte.is_ascii_alphanumeric())
            {
                return Jurisdiction::NonRegulated;
            }
        }

        // A resolved US country still requires US consent when its state is
        // missing or unreadable; losing state detail must not remove the gate.
        return Jurisdiction::UsState("US".to_owned());
    }

    Jurisdiction::NonRegulated
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::{Jurisdiction, detect_jurisdiction};
    use crate::consent_config::ConsentConfig;
    use crate::geo::GeoInfo;

    fn make_geo(country: &str, region: Option<&str>) -> GeoInfo {
        GeoInfo {
            city: "Test".to_owned(),
            country: country.to_owned(),
            continent: "Test".to_owned(),
            latitude: 0.0,
            longitude: 0.0,
            metro_code: 0,
            region: region.map(str::to_owned),
            asn: None,
        }
    }

    #[test]
    fn gdpr_detected_for_eu_country() {
        let config = ConsentConfig::default();
        let geo = make_geo("DE", None);
        assert_eq!(
            detect_jurisdiction(Some(&geo), &config),
            Jurisdiction::Gdpr,
            "Germany should trigger GDPR"
        );
    }

    #[test]
    fn gdpr_detected_for_eea_country() {
        let config = ConsentConfig::default();
        let geo = make_geo("NO", None);
        assert_eq!(
            detect_jurisdiction(Some(&geo), &config),
            Jurisdiction::Gdpr,
            "Norway (EEA) should trigger GDPR"
        );
    }

    #[test]
    fn gdpr_detected_for_uk() {
        let config = ConsentConfig::default();
        let geo = make_geo("GB", None);
        assert_eq!(
            detect_jurisdiction(Some(&geo), &config),
            Jurisdiction::Gdpr,
            "UK should trigger GDPR"
        );
    }

    #[test]
    fn us_state_detected_for_california() {
        let config = ConsentConfig::default();
        let geo = make_geo("US", Some("CA"));
        assert_eq!(
            detect_jurisdiction(Some(&geo), &config),
            Jurisdiction::UsState("CA".to_owned()),
            "California should trigger US state privacy"
        );
    }

    #[test]
    fn us_non_privacy_state_is_non_regulated() {
        let config = ConsentConfig::default();
        let geo = make_geo("US", Some("WY"));
        assert_eq!(
            detect_jurisdiction(Some(&geo), &config),
            Jurisdiction::NonRegulated,
            "Wyoming should be non-regulated"
        );
    }

    #[test]
    fn us_no_region_uses_strict_us_rules() {
        let config = ConsentConfig::default();
        let geo = make_geo("US", None);
        assert_eq!(
            detect_jurisdiction(Some(&geo), &config),
            Jurisdiction::UsState("US".to_owned()),
            "should apply strict US rules without a resolved region"
        );
    }

    #[test]
    fn us_unreadable_region_uses_strict_us_rules() {
        let config = ConsentConfig::default();
        for region in ["", "?", "NO REGION", "US-CA", " CA", "CÄ"] {
            let geo = make_geo("us", Some(region));
            assert_eq!(
                detect_jurisdiction(Some(&geo), &config),
                Jurisdiction::UsState("US".to_owned()),
                "should apply strict US rules for unreadable region {region:?}"
            );
        }
    }

    #[test]
    fn publisher_state_matches_precede_unreadable_fallback() {
        let mut config = ConsentConfig::default();
        config.us_states.privacy_states = vec!["zz".to_owned(), "custom".to_owned()];
        for region in ["ZZ", "CUSTOM"] {
            assert_eq!(
                detect_jurisdiction(Some(&make_geo("US", Some(region))), &config),
                Jurisdiction::UsState(region.to_owned()),
                "should preserve publisher-configured state matches"
            );
        }
        for region in ["CA", "WY", "01"] {
            assert_eq!(
                detect_jurisdiction(Some(&make_geo("US", Some(region))), &config),
                Jurisdiction::NonRegulated,
                "should preserve readable unlisted region {region:?} outside issue 1705"
            );
        }
    }

    #[test]
    fn non_gdpr_non_us_is_non_regulated() {
        let config = ConsentConfig::default();
        let geo = make_geo("JP", None);
        assert_eq!(
            detect_jurisdiction(Some(&geo), &config),
            Jurisdiction::NonRegulated,
            "Japan should be non-regulated"
        );
    }

    #[test]
    fn no_geo_returns_unknown() {
        let config = ConsentConfig::default();
        assert_eq!(
            detect_jurisdiction(None, &config),
            Jurisdiction::Unknown,
            "missing geo should return unknown"
        );
    }

    #[test]
    fn case_insensitive_country_matching() {
        let config = ConsentConfig::default();
        let geo = make_geo("de", None);
        assert_eq!(
            detect_jurisdiction(Some(&geo), &config),
            Jurisdiction::Gdpr,
            "lowercase country code should still match"
        );
    }

    #[test]
    fn display_formatting() {
        assert_eq!(Jurisdiction::Gdpr.to_string(), "GDPR");
        assert_eq!(Jurisdiction::UsState("CA".to_owned()).to_string(), "US-CA");
        assert_eq!(
            Jurisdiction::UsState("US".to_owned()).to_string(),
            "US",
            "should log the country-only policy without inventing a state"
        );
        assert_eq!(Jurisdiction::NonRegulated.to_string(), "non-regulated");
        assert_eq!(Jurisdiction::Unknown.to_string(), "unknown");
    }
}
