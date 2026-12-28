use base64::{Engine as _, engine::general_purpose::STANDARD};
use edgezero_core::body::Body as EdgeBody;
use edgezero_core::http::RequestParts;
use error_stack::Report;
use http::header;
use http::{HeaderMap, Request, Response, StatusCode};
use sha2::{Digest as _, Sha256};
use subtle::ConstantTimeEq as _;

use crate::error::TrustedServerError;
use crate::settings::Settings;

const BASIC_AUTH_REALM: &str = r#"Basic realm="Trusted Server""#;

/// Requests a fixed auth-failure category instead of logging a trace path.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TraceAuthLogPolicy;

/// Marks the single `Authorization` value Trusted Server validated.
///
/// The shared template cache may exempt this value from its normal authorization
/// bypass. [`enforce_basic_auth`] clears any existing marker before checking and
/// inserts a digest-bound marker only after successful authentication.
#[derive(Debug, Clone)]
pub(crate) struct EdgeTerminatedAuthorization([u8; 32]);

impl EdgeTerminatedAuthorization {
    fn digest(value: &[u8]) -> [u8; 32] {
        Sha256::digest(value).into()
    }

    pub(crate) fn matches(&self, headers: &http::HeaderMap) -> bool {
        let mut values = headers.get_all(header::AUTHORIZATION).iter();
        let Some(value) = values.next() else {
            return false;
        };
        values.next().is_none() && self.0 == Self::digest(value.as_bytes())
    }

    /// Builds the marker without performing a credential check.
    ///
    /// Test-only. Production code obtains this marker exclusively by passing
    /// [`enforce_basic_auth`], which is what makes it meaningful.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn for_test(value: &str) -> Self {
        Self(Self::digest(value.as_bytes()))
    }
}

/// Enforces HTTP Basic authentication for configured handler paths.
///
/// Returns `Ok(None)` when the request does not target a protected handler or
/// when the supplied credentials are valid. Returns `Ok(Some(Response))` with
/// the auth challenge when credentials are missing or invalid.
///
/// Admin endpoints are protected by requiring a handler during settings
/// finalization; see [`Settings::from_toml`]. Credential checks use constant-time
/// comparison for both username and password, and evaluate both regardless of
/// individual match results to avoid timing oracles. Runtime requests within
/// the reserved admin namespace fail closed if no handler matches, providing
/// defense in depth for malformed and parameterized paths.
///
/// # Request mutation
///
/// Takes the request head mutably because it owns [`EdgeTerminatedAuthorization`]. Any
/// inherited marker is cleared on entry, and a fresh one is inserted only on the
/// success path, so the marker present after this call always describes this
/// call's own decision. Nothing else about the request is touched — in
/// particular the `Authorization` header is left in place and still reaches the
/// publisher origin.
///
/// That last point is a stated assumption: a credential this edge terminates is
/// treated as reader-neutral, which holds unless the origin *also* authenticates
/// on the same header. An origin that does so declares `Vary: Authorization`,
/// which the template-cache store refuses as an uncovered `Vary` name. An origin
/// that varies on `Authorization` without declaring it would defeat any HTTP
/// cache, and is out of scope here.
///
/// # Errors
///
/// Returns an error when handler configuration is invalid, such as an
/// un-compilable path regex.
pub fn enforce_basic_auth(
    settings: &Settings,
    req: &mut RequestParts,
) -> Result<Option<Response<EdgeBody>>, Report<TrustedServerError>> {
    // Cleared before any early return so no inherited marker can survive a call
    // that did not itself validate a credential. Without this, a request marked
    // upstream and then routed to an unprotected path would keep an assertion
    // nothing checked.
    req.extensions.remove::<EdgeTerminatedAuthorization>();

    let path = req.uri.path();
    let Some(handler) = settings.handler_for_path(path)? else {
        if Settings::is_admin_path(path) {
            return Err(Report::new(TrustedServerError::Configuration {
                message: format!("Admin path `{path}` has no configured handler"),
            }));
        }
        return Ok(None);
    };

    let Some((username, password, authorization_digest)) = extract_credentials(&req.headers) else {
        return Ok(Some(unauthorized_response()));
    };

    // Hash before comparing to normalise lengths — `ct_eq` on raw byte slices
    // short-circuits when lengths differ, which would leak credential length.
    // SHA-256 produces fixed-size digests so the comparison is truly constant-time.
    //
    // Note: constant-time guarantees are best-effort on WASM targets because the
    // runtime optimiser/JIT may re-introduce variable-time paths. This is an
    // inherent limitation of all constant-time code in managed runtimes.
    let username_match = Sha256::digest(handler.username.expose().as_bytes())
        .ct_eq(&Sha256::digest(username.as_bytes()));
    let password_match = Sha256::digest(handler.password.expose().as_bytes())
        .ct_eq(&Sha256::digest(password.as_bytes()));

    if bool::from(username_match & password_match) {
        // Record that TS itself consumed this credential, so the shared template
        // cache can distinguish it from a credential meant for the origin.
        req.extensions
            .insert(EdgeTerminatedAuthorization(authorization_digest));
        Ok(None)
    } else {
        if req.extensions.get::<TraceAuthLogPolicy>().is_some() {
            log::warn!("trace_auth_failed");
        } else {
            log::warn!("Basic auth failed for path: {}", req.uri.path());
        }
        Ok(Some(unauthorized_response()))
    }
}

/// Username from a basic-auth request, for audit logging.
///
/// Returns the username alone. The password is a shared static secret and must never reach
/// a log line.
///
/// This parses a header; it verifies nothing. Call it only on a request
/// [`enforce_basic_auth`] has already accepted, where the username identifies which
/// operator credential was used.
#[must_use]
pub fn authenticated_username(req: &Request<EdgeBody>) -> Option<String> {
    extract_credentials(req.headers()).map(|(username, _password, _digest)| username)
}

fn extract_credentials(headers: &HeaderMap) -> Option<(String, String, [u8; 32])> {
    let mut header_values = headers.get_all(header::AUTHORIZATION).iter();
    let header_value = header_values.next()?;
    if header_values.next().is_some() {
        return None;
    }
    let authorization_digest = EdgeTerminatedAuthorization::digest(header_value.as_bytes());
    let header_value = header_value.to_str().ok()?;

    let mut parts = header_value.splitn(2, ' ');
    let scheme = parts.next()?.trim();
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }

    let token = parts.next()?.trim();
    if token.is_empty() {
        return None;
    }

    let decoded = STANDARD.decode(token).ok()?;
    let credentials = String::from_utf8(decoded).ok()?;

    let mut credentials_parts = credentials.splitn(2, ':');
    let username = credentials_parts.next()?.to_owned();
    let password = credentials_parts.next()?.to_owned();

    Some((username, password, authorization_digest))
}

fn unauthorized_response() -> Response<EdgeBody> {
    Response::builder()
        .status(StatusCode::UNAUTHORIZED)
        .header(header::WWW_AUTHENTICATE, BASIC_AUTH_REALM)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(EdgeBody::from(b"Unauthorized".as_ref()))
        .expect("should build unauthorized response")
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD;
    use http::{HeaderValue, Method, header};

    use crate::test_support::tests::{crate_test_settings_str, create_test_settings};

    fn build_request(method: Method, uri: &str) -> RequestParts {
        let (parts, _body) = Request::builder()
            .method(method)
            .uri(uri)
            .body(EdgeBody::empty())
            .expect("should build request")
            .into_parts();
        parts
    }

    fn set_authorization(req: &mut RequestParts, value: &str) {
        req.headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(value).expect("should build authorization header"),
        );
    }

    #[test]
    fn encoded_admin_separator_path_is_auth_gated() {
        // `^/_ts/admin` matches the raw path, so a percent-encoded separator
        // still consumes admin credentials. The publisher-fallback boundary
        // reserves the same paths so those credentials are never forwarded
        // upstream (see `ec::admin::deny_admin_diagnostic_fallback`).
        let settings = create_test_settings();

        for path in ["/_ts/admin%2Fec", "/_ts/admin%2fec"] {
            let mut req = build_request(Method::GET, &format!("https://example.com{path}"));

            let response = enforce_basic_auth(&settings, &mut req)
                .expect("should evaluate auth")
                .unwrap_or_else(|| panic!("should challenge {path}"));

            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "should require credentials for {path}"
            );
        }
    }

    #[test]
    fn valid_credentials_mark_the_request_as_edge_terminated() {
        let settings = create_test_settings();
        for (method, path, credentials) in [
            (Method::GET, "/secure", "user:pass"),
            (Method::GET, "/secure/data", "user:pass"),
            (Method::POST, "/_ts/admin/keys/rotate", "admin:admin-pass"),
        ] {
            let mut req = build_request(method, &format!("https://example.com{path}"));
            let encoded = STANDARD.encode(credentials);
            set_authorization(&mut req, &format!("Basic {encoded}"));
            assert!(
                enforce_basic_auth(&settings, &mut req)
                    .expect("should evaluate auth")
                    .is_none(),
                "{path}: should admit valid credentials"
            );
            let marker = req
                .extensions
                .get::<EdgeTerminatedAuthorization>()
                .expect("should mark a credential this edge consumed");
            assert!(
                marker.matches(&req.headers),
                "{path}: should mark the validated authorization"
            );

            req.headers.insert(
                header::AUTHORIZATION,
                HeaderValue::from_static("Bearer publisher-origin-credential"),
            );
            let marker = req
                .extensions
                .get::<EdgeTerminatedAuthorization>()
                .expect("should retain the marker after an unrelated mutation");
            assert!(
                !marker.matches(&req.headers),
                "{path}: should not mark a replacement authorization value"
            );
        }
    }

    #[test]
    fn rejected_credentials_are_challenged_and_never_marked_as_terminated() {
        let settings = create_test_settings();
        let basic = |credentials| format!("Basic {}", STANDARD.encode(credentials));
        for (label, path, authorization, repeated, inherited) in [
            ("no credentials", "/secure", None, false, false),
            (
                "two authorization headers",
                "/secure",
                Some(basic("user:pass")),
                true,
                false,
            ),
            (
                "non-Basic scheme",
                "/secure",
                Some("Bearer token".to_owned()),
                false,
                false,
            ),
            (
                "both wrong",
                "/secure/data",
                Some(basic("wrong:wrong")),
                false,
                false,
            ),
            (
                "wrong username only",
                "/secure/data",
                Some(basic("wrong-user:pass")),
                false,
                false,
            ),
            (
                "wrong password only",
                "/secure/data",
                Some(basic("user:wrong-pass")),
                false,
                false,
            ),
            (
                "unmarked rejected credential",
                "/secure",
                Some(basic("user:wrong-pass")),
                false,
                false,
            ),
            (
                "inherited marker",
                "/secure",
                Some(basic("user:wrong-pass")),
                false,
                true,
            ),
        ] {
            let mut req = build_request(Method::GET, &format!("https://example.com{path}"));
            if let Some(authorization) = authorization.as_deref() {
                set_authorization(&mut req, authorization);
            }
            if repeated {
                req.headers.append(
                    header::AUTHORIZATION,
                    HeaderValue::from_static("Bearer publisher-origin-credential"),
                );
            }
            if inherited {
                let credential = authorization
                    .as_deref()
                    .expect("should have an inherited credential");
                req.extensions
                    .insert(EdgeTerminatedAuthorization::for_test(credential));
            }
            let response = enforce_basic_auth(&settings, &mut req)
                .expect("should evaluate auth")
                .expect("should challenge invalid credentials");
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{label}: should challenge"
            );
            assert_eq!(
                response
                    .headers()
                    .get(header::WWW_AUTHENTICATE)
                    .and_then(|value| value.to_str().ok()),
                Some(BASIC_AUTH_REALM),
                "{label}: should send the configured Basic challenge"
            );
            assert!(
                req.extensions
                    .get::<EdgeTerminatedAuthorization>()
                    .is_none(),
                "{label}: should not leave the marker on a rejected request"
            );
        }
    }

    #[test]
    fn public_paths_neither_challenge_nor_mark_pass_through_credentials() {
        let settings = create_test_settings();
        let authorization = format!("Basic {}", STANDARD.encode("user:pass"));
        for (label, supplied, inherited) in [
            ("absent credentials", false, false),
            ("pass through", true, false),
            ("inherited marker", true, true),
        ] {
            let mut req = build_request(Method::GET, "https://example.com/open");
            if supplied {
                set_authorization(&mut req, &authorization);
            }
            if inherited {
                req.extensions
                    .insert(EdgeTerminatedAuthorization::for_test(&authorization));
            }
            assert!(
                enforce_basic_auth(&settings, &mut req)
                    .expect("should evaluate auth")
                    .is_none(),
                "{label}: should not challenge an unprotected path"
            );
            assert!(
                req.extensions
                    .get::<EdgeTerminatedAuthorization>()
                    .is_none(),
                "{label}: should leave no marker on an unprotected path"
            );
        }
    }

    #[test]
    fn returns_error_for_invalid_handler_regex_without_panicking() {
        let config = crate_test_settings_str().replace(r#"path = "^/secure""#, r#"path = "(""#);
        let err = Settings::from_toml(&config).expect_err("should reject invalid handler regex");
        assert!(
            err.to_string()
                .contains("Handler path regex `(` failed to compile"),
            "should describe the invalid handler regex"
        );
    }

    #[test]
    fn admin_paths_challenge_wrong_or_missing_credentials() {
        let settings = create_test_settings();
        for (label, credential) in [("wrong", Some("admin:wrong")), ("missing", None)] {
            let mut req = build_request(Method::POST, "https://example.com/_ts/admin/keys/rotate");
            if let Some(credential) = credential {
                let encoded = STANDARD.encode(credential);
                set_authorization(&mut req, &format!("Basic {encoded}"));
            }
            let response = enforce_basic_auth(&settings, &mut req)
                .expect("should evaluate auth")
                .expect("should challenge an unauthorized admin request");
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{label}: should require admin credentials"
            );
        }
    }

    /// A handler regex is matched against the whole request path, so a broad
    /// pattern such as `^/_ts` covers browser-facing endpoints in that
    /// namespace — `/_ts/page-bids` and `/_ts/api/v1/identify` — not just the
    /// admin routes it was probably meant for. Anonymous browser fetches never
    /// carry Basic credentials, so those endpoints answer `401` for every
    /// visitor.
    ///
    /// This pins the behaviour rather than exempting the paths: which paths a
    /// handler covers is the operator's decision, and silently carving holes in
    /// it would be worse than a documented constraint. Operators must scope
    /// handler patterns to the paths they mean (`^/_ts/admin`) — see the
    /// configuration guide. The tsjs client's `/__ts/page-bids` fallback keeps
    /// affected deployments serving SPA ads until they do, but it disappears
    /// with the alias in IABTechLab/trusted-server#970.
    #[test]
    fn broad_handler_regex_also_covers_browser_facing_endpoints() {
        let config = crate_test_settings_str().replace(r#"path = "^/secure""#, r#"path = "^/_ts""#);
        let settings = Settings::from_toml(&config).expect("should parse broad handler regex");

        for path in [
            "https://example.com/_ts/page-bids?path=/article",
            "https://example.com/_ts/api/v1/identify",
        ] {
            let mut req = build_request(Method::GET, path);

            let response = enforce_basic_auth(&settings, &mut req)
                .expect("should evaluate auth")
                .unwrap_or_else(|| panic!("should challenge {path} under a `^/_ts` handler"));
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "a `^/_ts` handler should challenge {path}"
            );
        }
    }

    #[test]
    fn concrete_admin_path_without_matching_handler_fails_closed() {
        let config = crate_test_settings_str().replace(
            r#"path = "^/_ts/admin"
            username = "admin"
            password = "admin-pass""#,
            r#"path = "^/_ts/admin/(keys/rotate|keys/deactivate|ec|eids)$"
            username = "admin"
            password = "strong-test-password"

            [[handlers]]
            path = "^/_ts/admin/ec/[{]id[}]$"
            username = "admin"
            password = "strong-test-password""#,
        );
        let settings: Settings =
            toml::from_str(&config).expect("should deserialize settings without finalization");
        let ec_id = format!("{}.abc123", "a".repeat(64));
        let mut req = build_request(
            Method::GET,
            &format!("https://example.com/_ts/admin/ec/{ec_id}"),
        );

        let error = enforce_basic_auth(&settings, &mut req)
            .expect_err("should fail closed without a matching admin handler");
        assert!(
            error.to_string().contains("no configured handler"),
            "should describe the missing admin handler"
        );
    }

    #[test]
    fn similar_non_admin_prefix_without_handler_remains_public() {
        let config = crate_test_settings_str().replace(
            r#"path = "^/_ts/admin""#,
            r#"path = "^/_ts/admin/keys/rotate$""#,
        );
        let settings: Settings =
            toml::from_str(&config).expect("should deserialize settings without finalization");
        let mut req = build_request(Method::GET, "https://example.com/_ts/administrator");

        assert!(
            enforce_basic_auth(&settings, &mut req)
                .expect("should evaluate auth")
                .is_none(),
            "should not classify a similar prefix as the admin namespace"
        );
    }
}
