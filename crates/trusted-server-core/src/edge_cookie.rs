//! Look up an existing Edge Cookie (EC) ID on a request.

use edgezero_core::body::Body as EdgeBody;
use error_stack::Report;
use http::Request;

use crate::constants::{COOKIE_TS_EC, HEADER_X_TS_EC};
use crate::cookies::handle_request_cookies;
use crate::ec::cookies::ec_id_has_only_allowed_chars;
use crate::error::TrustedServerError;

/// Gets an existing EC ID from the request.
///
/// Attempts to retrieve an existing EC ID from:
/// 1. The `x-ts-ec` header
/// 2. The `ts-ec` cookie
///
/// Returns `None` if neither source contains an EC ID.
///
/// # Errors
///
/// - [`TrustedServerError::InvalidHeaderValue`] if cookie parsing fails
pub fn get_ec_id(req: &Request<EdgeBody>) -> Result<Option<String>, Report<TrustedServerError>> {
    if let Some(ec_id) = req
        .headers()
        .get(HEADER_X_TS_EC)
        .and_then(|h| h.to_str().ok())
    {
        if ec_id_has_only_allowed_chars(ec_id) {
            log::trace!("Using existing EC ID from header");
            return Ok(Some(ec_id.to_string()));
        }
        log::warn!("Rejected EC ID from x-ts-ec header with disallowed characters");
    }

    match handle_request_cookies(req)? {
        Some(jar) => {
            if let Some(cookie) = jar.get(COOKIE_TS_EC) {
                let value = cookie.value();
                if ec_id_has_only_allowed_chars(value) {
                    log::trace!("Using existing EC ID from cookie");
                    return Ok(Some(value.to_string()));
                }
                log::warn!("Rejected EC ID from cookie with disallowed characters");
            }
        }
        None => {
            log::debug!("No cookie header found in request");
        }
    }

    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::header;

    #[test]
    fn get_ec_id_uses_valid_header_before_cookie() {
        for (case, header_id, cookie_id, expected) in [
            (
                "header only",
                Some("existing_ec_id"),
                None,
                Some("existing_ec_id"),
            ),
            (
                "legacy cookie only",
                None,
                Some("existing_cookie_id"),
                Some("existing_cookie_id"),
            ),
            (
                "header takes priority",
                Some("existing_ec_id"),
                Some("existing_cookie_id"),
                Some("existing_ec_id"),
            ),
            ("both absent", None, None, None),
            (
                "invalid header falls back",
                Some("evil;injected"),
                Some("valid_cookie_id"),
                Some("valid_cookie_id"),
            ),
            (
                "invalid cookie is rejected",
                None,
                Some("bad<script>value"),
                None,
            ),
        ] {
            let mut request = Request::builder().method("GET").uri("http://example.com");
            if let Some(id) = header_id {
                request = request.header(HEADER_X_TS_EC, id);
            }
            if let Some(id) = cookie_id {
                request = request.header(header::COOKIE, format!("{COOKIE_TS_EC}={id}"));
            }
            let request = request
                .body(EdgeBody::empty())
                .expect("should build request");

            let id = get_ec_id(&request).expect("should look up EC ID");
            assert_eq!(
                id.as_deref(),
                expected,
                "{case}: should choose a valid EC ID"
            );
        }
    }
}
