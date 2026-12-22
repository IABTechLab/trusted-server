//! Cookie handling utilities.
//!
//! This module provides functionality for parsing and extracting cookies used in the
//! trusted server system.

pub(crate) mod template_cache_policy;

use cookie::{Cookie, CookieJar};
use edgezero_core::body::Body as EdgeBody;
use error_stack::Report;
use http::Request;
use http::header;

use crate::constants::{
    COOKIE_EUCONSENT_V2, COOKIE_GPP, COOKIE_GPP_SID, COOKIE_SOURCEPOINT_TCF, COOKIE_US_PRIVACY,
};
use crate::error::TrustedServerError;

/// Cookie names carrying privacy consent signals.
///
/// Used as the PBS consent-cookie allowlist. PBS omits the entire `Cookie`
/// header when consent is sent exclusively through the `OpenRTB` body.
pub const CONSENT_COOKIE_NAMES: &[&str] = &[
    COOKIE_EUCONSENT_V2,
    COOKIE_GPP,
    COOKIE_GPP_SID,
    COOKIE_US_PRIVACY,
];

/// Removes every cookie named exactly `name` from all `Cookie` fields in `headers`.
///
/// The remaining pairs are written back as one field, and the header is
/// removed when nothing is left. A field that is not valid UTF-8 is forwarded
/// unchanged, since it cannot be parsed.
pub fn strip_cookie_by_name(headers: &mut http::HeaderMap, name: &str) {
    let fields: Vec<http::HeaderValue> = headers.get_all(header::COOKIE).iter().cloned().collect();
    if fields.is_empty() {
        return;
    }
    let mut retained_pairs: Vec<&str> = Vec::new();
    let mut opaque_fields: Vec<http::HeaderValue> = Vec::new();
    for field in &fields {
        match field.to_str() {
            Ok(text) => retained_pairs.extend(
                text.split(';')
                    .map(str::trim)
                    .filter(|pair| !pair.is_empty())
                    .filter(|pair| pair.split('=').next().unwrap_or_default().trim() != name),
            ),
            Err(_) => opaque_fields.push(field.clone()),
        }
    }
    headers.remove(header::COOKIE);
    if !retained_pairs.is_empty() {
        if let Ok(value) = http::HeaderValue::from_str(&retained_pairs.join("; ")) {
            headers.append(header::COOKIE, value);
        } else {
            log::debug!("Dropping Cookie pairs that are invalid after stripping `{name}`");
        }
    }
    for field in opaque_fields {
        headers.append(header::COOKIE, field);
    }
}

/// Prefers the CMP's own TCF cookie over the Sourcepoint bridge's fallback.
pub(crate) fn tcf_consent_cookie(jar: &CookieJar) -> Option<&Cookie<'static>> {
    jar.get(COOKIE_EUCONSENT_V2)
        .or_else(|| jar.get(COOKIE_SOURCEPOINT_TCF))
}

/// Parses a cookie string into a [`CookieJar`].
///
/// Returns an empty jar if the cookie string is unparseable.
/// Individual invalid cookies are skipped rather than failing the entire parse.
#[must_use]
pub fn parse_cookies_to_jar(s: &str) -> CookieJar {
    let mut jar = CookieJar::new();
    add_cookie_field(&mut jar, s);
    jar
}

fn add_cookie_field(jar: &mut CookieJar, field: &str) {
    for cookie in Cookie::split_parse(field).flatten() {
        jar.add_original(cookie.into_owned());
    }
}

/// Returns a `Cookie` field's text when it is valid UTF-8.
///
/// Browsers send UTF-8 cookie values as raw bytes, which
/// [`http::HeaderValue::to_str`] rejects because they are not visible ASCII.
/// This applies the rule `EdgeZero` uses when it forwards headers, so a field
/// holding one non-ASCII cookie still yields every other cookie in it.
#[must_use]
pub(crate) fn cookie_field_text(value: &http::HeaderValue) -> Option<&str> {
    core::str::from_utf8(value.as_bytes()).ok()
}

/// Extracts and parses cookies from an HTTP request.
///
/// Parses every `Cookie` field into one [`CookieJar`] in request order,
/// as if joined with `; `. The last parsed pair for each name wins.
/// Returns `None` only when the request has no `Cookie` fields.
///
/// # Errors
///
/// - [`TrustedServerError::InvalidHeaderValue`] if any `Cookie` field is not valid UTF-8
pub fn handle_request_cookies(
    req: &Request<EdgeBody>,
) -> Result<Option<CookieJar>, Report<TrustedServerError>> {
    let mut jar = None;
    for field in req.headers().get_all(header::COOKIE) {
        let text = cookie_field_text(field).ok_or_else(|| {
            Report::new(TrustedServerError::InvalidHeaderValue {
                message: "Cookie header contains invalid UTF-8".to_owned(),
            })
        })?;
        add_cookie_field(jar.get_or_insert_with(CookieJar::new), text);
    }
    Ok(jar)
}

/// Returns the named value from the request's selected `Cookie` header.
///
/// Values are trimmed and may contain additional `=` characters. A missing or
/// selected header that is not valid UTF-8 returns `None`.
#[must_use]
pub fn extract_cookie_value<B>(req: &Request<B>, name: &str) -> Option<String> {
    let cookie_header = cookie_field_text(req.headers().get(header::COOKIE)?)?;
    cookie_header.split(';').find_map(|pair| {
        let (key, value) = pair.trim().split_once('=')?;
        (key.trim() == name).then(|| value.trim().to_owned())
    })
}

/// Returns the first named cookie value across every request Cookie field.
pub(crate) fn cookie_value_all_fields<'a, B>(req: &'a Request<B>, name: &str) -> Option<&'a str> {
    req.headers()
        .get_all(header::COOKIE)
        .iter()
        .filter_map(cookie_field_text)
        .flat_map(|value| value.split(';'))
        .find_map(|pair| {
            let (key, value) = pair.trim().split_once('=')?;
            (key.trim() == name).then(|| value.trim())
        })
}

#[cfg(test)]
mod tests {
    use http::HeaderValue;

    use crate::constants::COOKIE_TS_EIDS;

    use crate::error::TrustedServerError;

    use super::*;

    fn build_request(fields: &[&[u8]]) -> Request<EdgeBody> {
        let mut builder = Request::builder().method("GET").uri("http://example.com");
        for field in fields {
            let field = HeaderValue::from_bytes(field).expect("should build Cookie header");
            builder = builder.header(header::COOKIE, field);
        }
        builder
            .body(EdgeBody::empty())
            .expect("should build test request")
    }

    fn assert_cookies(case: &str, jar: &cookie::CookieJar, expected: &[(&str, &str)]) {
        assert_eq!(
            jar.iter().count(),
            expected.len(),
            "{case}: should parse the exact number of cookies"
        );
        for &(name, value) in expected {
            assert_eq!(
                jar.get(name).map(Cookie::value),
                Some(value),
                "{case}: should preserve {name}"
            );
        }
    }

    #[test]
    fn parse_cookies_to_jar_handles_duplicates_and_malformed_pairs() {
        for (case, value, expected) in [
            (
                "two cookies",
                "c1=v1; c2=v2",
                &[("c1", "v1"), ("c2", "v2")][..],
            ),
            ("last duplicate wins", "c1=v1;c1=v2", &[("c1", "v2")]),
            ("empty", "", &[]),
            ("invalid pair", "invalid", &[]),
        ] {
            assert_cookies(case, &parse_cookies_to_jar(value), expected);
        }
    }

    #[test]
    fn handles_present_absent_and_invalid_request_cookie_fields() {
        for (case, field, expected) in [
            (
                "two cookies",
                Some(b"c1=v1;c2=v2".as_slice()),
                Some(&[("c1", "v1"), ("c2", "v2")][..]),
            ),
            ("empty header", Some(b""), Some(&[])),
            ("no header", None, None),
            ("invalid pair", Some(b"invalid"), Some(&[])),
            (
                "valid UTF-8",
                Some("ts-ec=abc; city=München".as_bytes()),
                Some(&[("ts-ec", "abc"), ("city", "München")]),
            ),
        ] {
            let fields: Vec<_> = field.into_iter().collect();
            let jar = handle_request_cookies(&build_request(&fields))
                .unwrap_or_else(|error| panic!("{case}: should read Cookie header: {error:?}"));
            if let Some(expected) = expected {
                let jar = jar.unwrap_or_else(|| panic!("{case}: should return a jar"));
                assert_cookies(case, &jar, expected);
            } else {
                assert!(jar.is_none(), "{case}: should return no jar");
            }
        }

        // Truncated four-byte UTF-8, alone and after a valid field.
        let truncated: &[u8] = b"\xF0\x90\x80";
        for fields in [&[truncated][..], &[b"session=abc".as_slice(), truncated]] {
            let err = handle_request_cookies(&build_request(fields))
                .expect_err("should reject truncated UTF-8 in any Cookie field");
            assert!(
                matches!(
                    err.current_context(),
                    TrustedServerError::InvalidHeaderValue { .. }
                ),
                "truncated UTF-8 in {} field(s): should return InvalidHeaderValue",
                fields.len()
            );
        }
    }

    #[test]
    fn extract_cookie_value_uses_only_the_selected_field() {
        for (case, fields, name, expected) in [
            ("absent", &[][..], "session", None),
            (
                "trim and preserve equals",
                &[b"first=one; token = abc== ; last=three".as_slice()],
                "token",
                Some("abc=="),
            ),
            (
                "later pair in same field",
                &[b"first=one; token = abc== ; last=three".as_slice()],
                "last",
                Some("three"),
            ),
            (
                "invalid first field",
                &[b"\xff=value".as_slice(), b"session=from-later-header"],
                "session",
                None,
            ),
        ] {
            assert_eq!(
                extract_cookie_value(&build_request(fields), name).as_deref(),
                expected,
                "{case}: should select the expected cookie value"
            );
        }
    }

    #[test]
    fn strip_cookie_by_name_removes_exact_name_from_every_field() {
        for (case, fields, expected) in [
            (
                "keep unrelated pairs across fields",
                &[
                    "ts-ec=abc; ts-eids=W10; session=1",
                    "ts-eids=W11; ts-eids-extra=keep",
                ][..],
                &["ts-ec=abc; session=1; ts-eids-extra=keep"][..],
            ),
            ("remove empty field", &["ts-eids=W10"], &[]),
        ] {
            let mut headers = http::HeaderMap::new();
            for &value in fields {
                headers.append(header::COOKIE, HeaderValue::from_static(value));
            }

            strip_cookie_by_name(&mut headers, COOKIE_TS_EIDS);

            let values: Vec<_> = headers
                .get_all(header::COOKIE)
                .iter()
                .map(|value| value.to_str().expect("should be valid ASCII"))
                .collect();
            assert_eq!(
                values, expected,
                "{case}: should leave only the unrelated cookies"
            );
        }
    }
}
