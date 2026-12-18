//! Consent signal extraction from cookies and headers.
//!
//! Reads raw consent strings from the [`CookieJar`] and HTTP headers without
//! performing any decoding or validation. This is the first step in the consent
//! pipeline described in the [Consent Forwarding Architecture Design].

use cookie::CookieJar;
use edgezero_core::body::Body as EdgeBody;
use http::Request;

use crate::constants::{COOKIE_GPP, COOKIE_GPP_SID, COOKIE_US_PRIVACY, HEADER_SEC_GPC};
use crate::cookies::tcf_consent_cookie;

use super::types::RawConsentSignals;

/// Extracts raw consent signals from a [`CookieJar`] and a [`Request`].
///
/// Reads the following consent cookies (if present):
/// - `euconsent-v2` — IAB TCF v2 consent string, falling back to `__Host-ts-tcf`
/// - `__gpp` — IAB Global Privacy Platform string
/// - `__gpp_sid` — GPP section IDs (comma-separated)
/// - `us_privacy` — IAB US Privacy / CCPA string
///
/// Also reads the `Sec-GPC` header for Global Privacy Control.
///
/// No decoding or validation is performed — values are captured as-is.
pub fn extract_consent_signals(
    jar: Option<&CookieJar>,
    req: &Request<EdgeBody>,
) -> RawConsentSignals {
    let raw_tc_string = jar
        .and_then(tcf_consent_cookie)
        .map(|c| c.value().to_owned());

    let raw_gpp_string = jar
        .and_then(|j| j.get(COOKIE_GPP))
        .map(|c| c.value().to_owned());

    let raw_gpp_sid = jar
        .and_then(|j| j.get(COOKIE_GPP_SID))
        .map(|c| c.value().to_owned());

    let raw_us_privacy = jar
        .and_then(|j| j.get(COOKIE_US_PRIVACY))
        .map(|c| c.value().to_owned());

    let gpc = req
        .headers()
        .get(HEADER_SEC_GPC)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim() == "1");

    RawConsentSignals {
        raw_tc_string,
        raw_gpp_string,
        raw_gpp_sid,
        raw_us_privacy,
        gpc,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cookies::parse_cookies_to_jar;

    fn build_request(gpc: Option<&str>) -> Request<EdgeBody> {
        let mut builder = Request::builder().method("GET").uri("https://example.com");
        if let Some(value) = gpc {
            builder = builder.header("sec-gpc", value);
        }
        builder
            .body(EdgeBody::empty())
            .expect("should build request")
    }

    #[test]
    fn ignores_absent_or_unrelated_signals() {
        for (case, cookies, gpc) in [
            ("absent jar and header", None, None),
            ("Sec-GPC: 0", None, Some("0")),
            ("empty jar", Some(""), None),
            (
                "unrelated cookies",
                Some("session_id=abc123; theme=dark"),
                None,
            ),
        ] {
            let jar = cookies.map(parse_cookies_to_jar);
            let signals = extract_consent_signals(jar.as_ref(), &build_request(gpc));

            assert!(signals.is_empty(), "{case}: should have no consent signals");
        }
    }

    #[test]
    fn extracts_all_signals() {
        let tcf = "CPXxGfAPXxGfAAHABBENBCCsAP_AAH_AAAAAHftf";
        let gpp = "DBACNYA~CPXxGfA";
        let jar = parse_cookies_to_jar(&format!(
            "euconsent-v2={tcf}; __gpp={gpp}; __gpp_sid=2,6; us_privacy=1YNN"
        ));

        let signals = extract_consent_signals(Some(&jar), &build_request(Some("1")));

        assert_eq!(
            signals.raw_tc_string.as_deref(),
            Some(tcf),
            "should extract euconsent-v2"
        );
        assert_eq!(
            signals.raw_gpp_string.as_deref(),
            Some(gpp),
            "should extract __gpp"
        );
        assert_eq!(
            signals.raw_gpp_sid.as_deref(),
            Some("2,6"),
            "should extract __gpp_sid"
        );
        assert_eq!(
            signals.raw_us_privacy.as_deref(),
            Some("1YNN"),
            "should extract us_privacy"
        );
        assert!(signals.gpc, "should detect Sec-GPC: 1");

        let cookieless = extract_consent_signals(None, &build_request(Some("1")));
        assert!(
            cookieless.gpc,
            "should detect Sec-GPC: 1 on a request without cookies"
        );
    }
}
