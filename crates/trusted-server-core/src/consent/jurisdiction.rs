//! Jurisdiction recognition for consent policy and observability.
//!
//! Geography selects the applicable policy, never synthesizes consent.
//! Publisher configuration determines the regulated countries and US states.

use core::fmt;

use crate::consent_config::ConsentConfig;
use crate::geo::GeoInfo;

/// The privacy jurisdiction applicable to a request.
///
/// Derived from the user's geolocation and the publisher's configured
/// country/state lists. Used by consent policy, never for consent synthesis.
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
/// users checks the region against `config.us_states.privacy_states`, or
/// applies US rules to every readable region when
/// `config.us_states.all_states` is enabled. A missing or unreadable US region
/// selects `UsState("US")`, applying the strict US rules without guessing a
/// state. Readable unlisted regions otherwise retain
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
            // states keep their existing policy unless the all-states policy
            // applies US rules to them.
            if (1..=3).contains(&region.len())
                && region.bytes().all(|byte| byte.is_ascii_alphanumeric())
            {
                return if config.us_states.all_states {
                    Jurisdiction::UsState(region.to_uppercase())
                } else {
                    Jurisdiction::NonRegulated
                };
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
    use crate::consent::{ConsentContext, allows_ec_creation, consent_allows_server_side_auction};
    use crate::consent_config::ConsentConfig;
    use crate::geo::GeoInfo;

    fn make_geo(country: &str, region: Option<&str>) -> GeoInfo {
        GeoInfo::country_region(country, region.map(str::to_owned))
    }

    #[test]
    fn detects_default_jurisdictions_from_geo() {
        let config = ConsentConfig::default();
        let cases = [
            ("EU", Some(("DE", None)), Jurisdiction::Gdpr),
            ("Åland", Some(("AX", None)), Jurisdiction::Gdpr),
            ("French Guiana", Some(("GF", None)), Jurisdiction::Gdpr),
            ("Guadeloupe", Some(("GP", None)), Jurisdiction::Gdpr),
            ("Martinique", Some(("MQ", None)), Jurisdiction::Gdpr),
            ("Réunion", Some(("RE", None)), Jurisdiction::Gdpr),
            ("Mayotte", Some(("YT", None)), Jurisdiction::Gdpr),
            ("Saint Martin", Some(("MF", None)), Jurisdiction::Gdpr),
            ("EEA", Some(("NO", None)), Jurisdiction::Gdpr),
            ("UK", Some(("GB", None)), Jurisdiction::Gdpr),
            (
                "California",
                Some(("US", Some("CA"))),
                Jurisdiction::UsState("CA".to_owned()),
            ),
            (
                "unlisted Wyoming",
                Some(("US", Some("WY"))),
                Jurisdiction::NonRegulated,
            ),
            (
                "US without a region",
                Some(("US", None)),
                Jurisdiction::UsState("US".to_owned()),
            ),
            (
                "unlisted Japan",
                Some(("JP", None)),
                Jurisdiction::NonRegulated,
            ),
            ("missing geolocation", None, Jurisdiction::Unknown),
            (
                "lowercase country code",
                Some(("de", None)),
                Jurisdiction::Gdpr,
            ),
        ];
        let unreadable = ["", "?", "NO REGION", "US-CA", " CA", "CÄ"].map(|region| {
            (
                "unreadable US region",
                Some(("us", Some(region))),
                Jurisdiction::UsState("US".to_owned()),
            )
        });
        for (case, location, expected) in cases.into_iter().chain(unreadable) {
            let geo = location.map(|(country, region)| make_geo(country, region));
            assert_eq!(
                detect_jurisdiction(geo.as_ref(), &config),
                expected,
                "{case} ({location:?}): should detect the applicable jurisdiction"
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
    fn publisher_jurisdiction_lists_are_authoritative() {
        let mut config = ConsentConfig::default();
        config.gdpr.applies_in = vec!["xk".to_owned(), "T1".to_owned()];
        config.us_states.privacy_states = vec!["zz".to_owned()];

        let country_cases = ["XK", "t1"].map(|country| (country, None, Jurisdiction::Gdpr));
        let excluded = ["DE", "RE", "", "XX", "ZZ", "UK", "USA"]
            .map(|country| (country, None, Jurisdiction::NonRegulated));
        let state_cases = [
            ("us", Some("ZZ"), Jurisdiction::UsState("ZZ".to_owned())),
            ("US", Some("CA"), Jurisdiction::NonRegulated),
            ("US", Some("01"), Jurisdiction::NonRegulated),
        ];
        let unreadable = ["US-CA", "", " CA"]
            .map(|region| ("US", Some(region), Jurisdiction::UsState("US".to_owned())));
        for (country, region, expected) in country_cases
            .into_iter()
            .chain(excluded)
            .chain(state_cases)
            .chain(unreadable)
        {
            assert_eq!(
                detect_jurisdiction(Some(&make_geo(country, region)), &config),
                expected,
                "{country:?}/{region:?}: should use publisher lists and the unreadable-region fallback"
            );
        }
    }

    #[test]
    fn geography_never_synthesizes_tcf_consent() {
        let config = ConsentConfig::default();
        for (geo, auction_allowed, ec_allowed) in [
            (make_geo("US", None), true, false),
            (make_geo("US", Some("ZZ")), true, true),
            (make_geo("GB", None), false, false),
            (make_geo("RE", None), false, false),
            (make_geo("US", Some("CA")), true, false),
        ] {
            let mut context = ConsentContext {
                jurisdiction: detect_jurisdiction(Some(&geo), &config),
                ..ConsentContext::default()
            };
            assert_eq!(
                consent_allows_server_side_auction(&context),
                auction_allowed,
                "should retain baseline auction admission for {geo:?}"
            );
            assert_eq!(
                allows_ec_creation(&context),
                ec_allowed,
                "should retain baseline EC creation policy for {geo:?}"
            );
            assert!(
                context.tcf.is_none() && !context.gdpr_applies,
                "should not manufacture TCF consent or a TCF signal from geography"
            );
            context.gdpr_applies = true;
            assert!(
                !consent_allows_server_side_auction(&context),
                "should still require TCF storage consent when an EU TCF signal is present"
            );
        }
    }

    #[test]
    fn all_states_applies_us_rules_with_or_without_region() {
        let config: ConsentConfig = serde_json::from_value(serde_json::json!({
            "us_states": { "all_states": true }
        }))
        .expect("should parse all_states policy");
        for region in [Some("wy"), Some("CA"), None] {
            let geo = make_geo("us", region);
            let expected = Jurisdiction::UsState(region.unwrap_or("US").to_uppercase());
            assert_eq!(
                detect_jurisdiction(Some(&geo), &config),
                expected,
                "should apply US rules to every US reader"
            );
        }
        assert_eq!(
            detect_jurisdiction(Some(&make_geo("JP", None)), &config),
            Jurisdiction::NonRegulated,
            "should preserve non-US classification"
        );
        assert_eq!(
            detect_jurisdiction(Some(&make_geo("DE", None)), &config),
            Jurisdiction::Gdpr,
            "should preserve GDPR classification"
        );
        assert_eq!(
            detect_jurisdiction(None, &config),
            Jurisdiction::Unknown,
            "should preserve missing geo classification"
        );
    }

    #[test]
    fn all_states_switch_controls_unlisted_us_no_signal_creation() {
        for enabled in [false, true] {
            let mut config = ConsentConfig::default();
            config.us_states.all_states = enabled;
            config.us_states.privacy_states.clear();
            let mut geo = make_geo("US", Some("WY"));
            for region in [Some("WY"), None] {
                geo.region = region.map(str::to_owned);
                let ctx = ConsentContext {
                    jurisdiction: detect_jurisdiction(Some(&geo), &config),
                    ..ConsentContext::default()
                };
                assert_eq!(
                    allows_ec_creation(&ctx),
                    region.is_some() && !enabled,
                    "should require a signal for unlisted US readers only when enabled, \
                     and always without a resolved region"
                );
            }
            config.gdpr.applies_in.push("US".to_owned());
            assert_eq!(
                detect_jurisdiction(Some(&geo), &config),
                Jurisdiction::Gdpr,
                "should preserve configured GDPR precedence"
            );
        }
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
