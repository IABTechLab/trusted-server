//! EC cookie creation and expiration helpers.
//!
//! These functions handle the `Set-Cookie` header for the `ts-ec` cookie.
//! Cookie attributes follow current best practices:
//!
//! - `Domain` is computed as `.{publisher.domain}` for subdomain coverage
//! - `Path=/` makes the cookie available on all paths
//! - `Secure` restricts to HTTPS
//! - `SameSite=Lax` provides CSRF protection while allowing top-level navigations
//! - `Max-Age` in seconds, derived from `ec.max_age_days` (365 days by default, or 0 to expire)
//! - `HttpOnly` prevents client-side JS from reading the cookie via
//!   `document.cookie`, providing XSS defense-in-depth. The identify
//!   endpoint (`/_ts/api/v1/identify`) exposes the EC ID in its response
//!   body for legitimate JS use cases.

use std::borrow::Cow;

use edgezero_core::body::Body as EdgeBody;
use http::{HeaderValue, Response, header};

use crate::constants::COOKIE_TS_EC;
use crate::settings::Settings;

fn is_allowed_ec_id_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')
}

// Outbound allowlist for cookie sanitization: permits [a-zA-Z0-9._-] as a
// defense-in-depth backstop when setting the Set-Cookie header. This is
// intentionally broader than the inbound format validator
// (`generation::is_valid_ec_id`), which enforces the exact
// `<64-hex>.<6-alphanumeric>` structure and is used to reject untrusted
// request values before they enter the system.
#[must_use]
pub(crate) fn ec_id_has_only_allowed_chars(ec_id: &str) -> bool {
    ec_id.chars().all(is_allowed_ec_id_char)
}

fn sanitize_ec_id_for_cookie(ec_id: &str) -> Cow<'_, str> {
    if ec_id_has_only_allowed_chars(ec_id) {
        return Cow::Borrowed(ec_id);
    }

    let safe_id = ec_id
        .chars()
        .filter(|c| is_allowed_ec_id_char(*c))
        .collect::<String>();

    log::warn!(
        "Stripped disallowed characters from EC ID before setting cookie (len {} -> {}); \
         callers should reject invalid request IDs before cookie creation",
        ec_id.len(),
        safe_id.len(),
    );

    Cow::Owned(safe_id)
}

/// Returns `true` if every byte in `value` is a valid RFC 6265 `cookie-octet`.
/// An empty string is always rejected.
///
/// RFC 6265 restricts cookie values to printable US-ASCII excluding whitespace,
/// double-quote, comma, semicolon, and backslash. Rejecting these characters
/// prevents header-injection attacks where a crafted value could append
/// spurious cookie attributes (e.g. `evil; Domain=.attacker.com`).
///
/// Non-ASCII characters (multi-byte UTF-8) are always rejected because their
/// byte values exceed `0x7E`.
#[must_use]
fn is_safe_cookie_value(value: &str) -> bool {
    // RFC 6265 §4.1.1 cookie-octet:
    //   0x21        — '!'
    //   0x23–0x2B  — '#' through '+'   (excludes 0x22 DQUOTE)
    //   0x2D–0x3A  — '-' through ':'   (excludes 0x2C comma)
    //   0x3C–0x5B  — '<' through '['   (excludes 0x3B semicolon)
    //   0x5D–0x7E  — ']' through '~'   (excludes 0x5C backslash, 0x7F DEL)
    // All control characters (0x00–0x20) and non-ASCII (0x80+) are also excluded.
    !value.is_empty()
        && value
            .bytes()
            .all(|b| matches!(b, 0x21 | 0x23..=0x2B | 0x2D..=0x3A | 0x3C..=0x5B | 0x5D..=0x7E))
}

/// Formats a `Set-Cookie` header value for the EC cookie.
///
/// Centralises the cookie attribute string so that changes to security
/// attributes (e.g. adding `Partitioned`) only need updating in one place.
fn format_set_cookie(domain: &str, value: &str, max_age: i32) -> String {
    format!(
        "{COOKIE_TS_EC}={value}; Domain={domain}; Path=/; Secure; SameSite=Lax; Max-Age={max_age}; HttpOnly",
    )
}

/// Creates an EC cookie `Set-Cookie` header value.
///
/// Per spec §5.2, the EC cookie domain is computed from
/// `settings.publisher.domain` (not `cookie_domain`) to ensure the EC
/// cookie is always scoped to the publisher's apex domain. The EC ID is
/// sanitized through a narrow outbound allowlist as a defense-in-depth
/// backstop against header injection.
#[must_use]
pub(crate) fn create_ec_cookie(settings: &Settings, ec_id: &str) -> String {
    let safe_id = sanitize_ec_id_for_cookie(ec_id);

    format_set_cookie(
        &settings.publisher.ec_cookie_domain(),
        safe_id.as_ref(),
        settings.ec.max_age_days.as_seconds(),
    )
}

/// Sets the EC ID cookie on the given response.
///
/// Validates `ec_id` against RFC 6265 `cookie-octet` rules before
/// interpolation. If the value contains unsafe characters (e.g. semicolons),
/// the cookie is not set and a warning is logged. This prevents an attacker
/// from injecting spurious cookie attributes via a controlled ID value.
///
/// `cookie_domain` comes from operator configuration and is considered trusted.
///
/// # Panics (debug only)
///
/// Debug-asserts that `ec_id` passes [`super::generation::is_valid_ec_id`]
/// as a defense-in-depth check against cookie injection.
pub fn set_ec_cookie(settings: &Settings, response: &mut Response<EdgeBody>, ec_id: &str) {
    if !is_safe_cookie_value(ec_id) {
        log::warn!(
            "Rejecting EC ID for Set-Cookie: value of {} bytes contains characters illegal in a cookie value",
            ec_id.len()
        );
        return;
    }

    debug_assert!(
        super::generation::is_valid_ec_id(ec_id),
        "EC ID must be validated before cookie creation: got '{ec_id}'"
    );

    match HeaderValue::from_str(&create_ec_cookie(settings, ec_id)) {
        Ok(val) => {
            response.headers_mut().append(header::SET_COOKIE, val);
        }
        Err(e) => {
            // Unreachable in practice — is_safe_cookie_value and the debug
            // assertion above gate the value, and format_set_cookie emits
            // only controlled bytes. Logged for defense-in-depth symmetry
            // with the rejection logging above.
            log::warn!("Skipping EC Set-Cookie: invalid header value: {e}");
        }
    }
}

/// Expires the EC cookie by setting `Max-Age=0`.
///
/// Used when a user revokes consent — the browser will delete the cookie
/// on receipt of this header.
pub fn expire_ec_cookie(settings: &Settings, response: &mut Response<EdgeBody>) {
    match HeaderValue::from_str(&format_set_cookie(
        &settings.publisher.ec_cookie_domain(),
        "",
        0,
    )) {
        Ok(val) => {
            response.headers_mut().append(header::SET_COOKIE, val);
        }
        Err(e) => {
            // Unreachable in practice: format_set_cookie emits only
            // controlled bytes from operator-trusted configuration.
            log::warn!("Skipping EC cookie expiry Set-Cookie: invalid header value: {e}");
        }
    }
}

/// Appends a raw `Set-Cookie` value, skipping values that are not valid
/// header values.
pub(crate) fn append_cookie(response: &mut Response<EdgeBody>, value: &str) {
    match HeaderValue::from_str(value) {
        Ok(value) => {
            response.headers_mut().append(header::SET_COOKIE, value);
        }
        Err(err) => {
            log::warn!("Skipping Set-Cookie: invalid header value: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::tests::create_test_settings;
    use http::header;

    fn empty_response() -> Response<EdgeBody> {
        Response::builder()
            .status(200)
            .body(EdgeBody::empty())
            .expect("should build test response")
    }

    /// A valid EC ID for use in cookie tests.
    const TEST_EC_ID: &str =
        "aaaaaaaabbbbbbbbccccccccddddddddeeeeeeeeffffffff0000000011111111.abcXYZ";

    #[test]
    fn create_ec_cookie_uses_computed_domain() {
        let settings = create_test_settings();
        let cookie = cookie::Cookie::parse(create_ec_cookie(&settings, TEST_EC_ID))
            .expect("should parse the EC cookie");

        assert_eq!(cookie.name(), COOKIE_TS_EC, "should name the EC cookie");
        assert_eq!(
            cookie.domain(),
            Some(settings.publisher.domain.as_str()),
            "should use the publisher domain"
        );
        assert_eq!(cookie.path(), Some("/"), "should set the root path");
        assert_eq!(cookie.secure(), Some(true), "should require HTTPS");
        assert_eq!(
            cookie.http_only(),
            Some(true),
            "should prevent JavaScript access"
        );
        assert_eq!(
            cookie.same_site(),
            Some(cookie::SameSite::Lax),
            "should use SameSite=Lax"
        );
        assert_eq!(cookie.value(), TEST_EC_ID, "should carry the EC ID");
        assert_eq!(
            cookie.max_age().map(cookie::time::Duration::whole_seconds),
            Some(365 * 24 * 60 * 60),
            "should use the default lifetime"
        );
    }

    #[test]
    fn positive_ec_cookie_entrypoints_use_configured_lifetime() {
        for days in [1, 30, 365, 400] {
            let mut settings = create_test_settings();
            let mut ec = serde_json::to_value(&settings.ec).expect("should serialize EC settings");
            ec["max_age_days"] = serde_json::json!(days);
            settings.ec = serde_json::from_value(ec).expect("should parse configured lifetime");
            let expected = format!("Max-Age={}", days * 24 * 60 * 60);
            let cookie = create_ec_cookie(&settings, TEST_EC_ID);
            assert!(
                cookie.contains(&expected),
                "should format configured lifetime for {days} days: {cookie}"
            );
            let mut response = empty_response();
            set_ec_cookie(&settings, &mut response, TEST_EC_ID);
            assert_eq!(
                response.headers()[header::SET_COOKIE],
                cookie,
                "should use configured lifetime when setting cookie"
            );
            let mut expired = empty_response();
            expire_ec_cookie(&settings, &mut expired);
            assert!(
                expired.headers()[header::SET_COOKIE]
                    .to_str()
                    .expect("should read expiry cookie")
                    .contains("Max-Age=0;"),
                "should preserve immediate withdrawal"
            );
        }
    }

    #[test]
    fn create_ec_cookie_preserves_only_safe_id_characters() {
        let settings = create_test_settings();
        let valid = "abc123def0123456789abcdef0123456789abcdef0123456789abcdef01234567.xk92ab";
        for (case, input, expected) in [
            ("well-formed ID", valid, valid),
            (
                "invalid delimiters",
                "evil;injected\r\nfoo=bar\0baz",
                "evilinjectedfoobarbaz",
            ),
        ] {
            let result = create_ec_cookie(&settings, input);
            let cookie = cookie::Cookie::parse(result).expect("should parse the EC cookie");
            assert_eq!(
                cookie.name(),
                COOKIE_TS_EC,
                "{case}: should name the EC cookie"
            );
            assert_eq!(
                cookie.value(),
                expected,
                "{case}: should preserve only allowed characters"
            );
        }
    }

    #[test]
    fn set_ec_cookie_ignores_values_with_delimiters_or_whitespace() {
        let settings = create_test_settings();
        for (case, value) in [
            ("semicolon", "evil; Domain=.example.com"),
            ("CRLF", "evil\r\nX-Injected: header"),
            ("space", "bad value"),
        ] {
            let mut response = empty_response();

            set_ec_cookie(&settings, &mut response, value);

            assert!(
                !response.headers().contains_key(header::SET_COOKIE),
                "{case}: should not set the EC cookie"
            );
        }
    }

    #[test]
    fn cookie_value_safety_requires_nonempty_allowed_ascii() {
        for (case, value, allowed) in [
            ("empty", "", false),
            ("EC ID", "abcdef0123456789.ABCDEFabcdef", true),
            ("non-ASCII", "val\u{fc}e", false),
            ("semicolon", "val;ue", false),
            ("comma", "val,ue", false),
            ("quote", "val\"ue", false),
            ("backslash", "val\\ue", false),
            ("space", "val ue", false),
            ("NUL", "val\x00ue", false),
            ("DEL", "val\x7fue", false),
        ] {
            assert_eq!(
                is_safe_cookie_value(value),
                allowed,
                "{case}: should classify the cookie value"
            );
        }
    }

    #[test]
    fn expire_ec_cookie_clears_value_and_preserves_security_attributes() {
        let settings = create_test_settings();
        let mut response = empty_response();
        expire_ec_cookie(&settings, &mut response);

        let header = response.headers()[header::SET_COOKIE]
            .to_str()
            .expect("should read expiry header");
        let cookie = cookie::Cookie::parse(header).expect("should parse the expiry cookie");
        assert_eq!(cookie.name(), COOKIE_TS_EC, "should name the EC cookie");
        assert_eq!(
            cookie.domain(),
            Some(settings.publisher.domain.as_str()),
            "should use the publisher domain"
        );
        assert_eq!(cookie.path(), Some("/"), "should set the root path");
        assert_eq!(cookie.secure(), Some(true), "should require HTTPS");
        assert_eq!(
            cookie.http_only(),
            Some(true),
            "should prevent JavaScript access"
        );
        assert_eq!(
            cookie.same_site(),
            Some(cookie::SameSite::Lax),
            "should use SameSite=Lax"
        );
        assert_eq!(cookie.value(), "", "should clear the EC ID");
        assert_eq!(
            cookie.max_age().map(cookie::time::Duration::whole_seconds),
            Some(0),
            "should expire immediately"
        );
    }
}
