//! Signed first-party URL layout.
//!
//! Every first-party signed URL (`/first-party/proxy`, `/first-party/click`)
//! has exactly one layout:
//!
//! ```text
//! {endpoint}?tsurl={T}&{p1}={v1}&…&{pn}={vn}&tstoken={S}
//! ```
//!
//! `T` is the target with its query and fragment removed, serialized by
//! [`url::Url`]. `p1…pn` are the signed pairs in order: the target's own query
//! pairs followed by any signer extras such as `tsexp`. `S` is
//! [`compute_encrypted_sha256_token`] over `{label}\n{target}`, where `label`
//! names the [`FirstPartyEndpoint`] the URL was issued for and `target` is
//! `T?form_urlencode(p1…pn)`, or `T` alone when there are no pairs. A URL
//! signed for one endpoint therefore never validates on the other.
//!
//! [`sign`] is the only encoder and [`verify`] the only decoder. [`verify`]
//! accepts nothing but the layout [`sign`] emits, so a valid signature fixes
//! the exact list of signed pairs and the signer's expiry cannot be moved out
//! of reach of the expiry check.

use error_stack::Report;
use web_time::{SystemTime, UNIX_EPOCH};

use crate::error::TrustedServerError;
use crate::http_util::{compute_encrypted_sha256_token, ct_str_eq};
use crate::settings::Settings;

/// Query key that carries the signed target base.
const TSURL: &str = "tsurl";
/// Query key that carries the signature.
const TSTOKEN: &str = "tstoken";
/// Signed-pair key that carries an expiry in Unix seconds.
const TSEXP: &str = "tsexp";

/// A first-party endpoint that serves signed URLs.
///
/// The endpoint's label is part of the signed text, so a signature binds the
/// URL to the endpoint it was issued for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirstPartyEndpoint {
    /// `/first-party/proxy`, which fetches the target for a creative.
    Proxy,
    /// `/first-party/click`, which redirects the browser to the target.
    Click,
}

impl FirstPartyEndpoint {
    /// The fixed ASCII label signed in front of the target.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Proxy => "proxy",
            Self::Click => "click",
        }
    }

    /// The endpoint's route path.
    #[must_use]
    pub const fn path(self) -> &'static str {
        match self {
            Self::Proxy => "/first-party/proxy",
            Self::Click => "/first-party/click",
        }
    }
}

/// A validated signed first-party URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SignedTarget {
    /// The canonical target base, with no query or fragment.
    pub tsurl: String,
    /// The signed pairs, in the order they were signed.
    pub pairs: Vec<(String, String)>,
    /// The reconstructed clear target, which the signature covers after the
    /// endpoint label.
    pub target_url: String,
    /// Whether any signed pair has a key other than `tsexp`.
    pub had_params: bool,
}

/// The clear target: `tsurl`, then `?` and the form-encoded pairs when there
/// are any.
fn target_text(tsurl: &str, pairs: &[(String, String)]) -> String {
    if pairs.is_empty() {
        return tsurl.to_owned();
    }
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in pairs {
        serializer.append_pair(key, value);
    }
    format!("{tsurl}?{}", serializer.finish())
}

/// The token for `target` on `endpoint`: the signature over
/// `{label}\n{target}`.
///
/// The label comes from a closed set and holds no `\n`, and a canonical
/// `tsurl` starts with a scheme, so texts for different endpoints never
/// collide.
fn endpoint_token(settings: &Settings, endpoint: FirstPartyEndpoint, target: &str) -> String {
    compute_encrypted_sha256_token(settings, &format!("{}\n{target}", endpoint.label()))
}

/// Sign `tsurl` and `pairs` for `endpoint` and encode them as a first-party
/// URL on `base_origin` and the endpoint's path.
///
/// `base_origin` is the browser-facing origin, or empty for a root-relative
/// URL.
///
/// `tsurl` must be the signer's own serialization of the target: a
/// [`url::Url`] with the query and fragment cleared, then `to_string()`.
/// `pairs` is the ordered list of signed pairs, extras such as `tsexp`
/// included. `sign` does not validate its input; a non-canonical `tsurl`
/// yields a URL that verification rejects.
#[must_use]
pub fn sign(
    settings: &Settings,
    endpoint: FirstPartyEndpoint,
    base_origin: &str,
    tsurl: &str,
    pairs: &[(String, String)],
) -> String {
    let token = endpoint_token(settings, endpoint, &target_text(tsurl, pairs));
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.append_pair(TSURL, tsurl);
    for (key, value) in pairs {
        query.append_pair(key, value);
    }
    query.append_pair(TSTOKEN, &token);
    let endpoint_url = crate::creative::first_party_url(base_origin, endpoint.path());
    format!("{endpoint_url}?{}", query.finish())
}

/// [`sign`] with borrowed pairs, for tests that spell pairs as literals.
#[cfg(test)]
#[must_use]
pub(crate) fn sign_str_pairs(
    settings: &Settings,
    endpoint: FirstPartyEndpoint,
    base_origin: &str,
    tsurl: &str,
    pairs: &[(&str, &str)],
) -> String {
    let pairs: Vec<(String, String)> = pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect();
    sign(settings, endpoint, base_origin, tsurl, &pairs)
}

/// Build a [`TrustedServerError::Proxy`] rejection with a static message.
///
/// Messages never echo the request target.
fn reject(message: &'static str) -> Report<TrustedServerError> {
    Report::new(TrustedServerError::Proxy {
        message: message.to_owned(),
    })
}

/// Whether `tsurl` is exactly what [`sign`]'s callers emit: an absolute
/// `http`/`https` URL with a host, no query, no fragment, in `url::Url`'s
/// canonical serialization.
///
/// Userinfo is allowed: the signer emits it, and the proxy fetch policy
/// refuses it before any request is sent.
fn is_canonical_tsurl(tsurl: &str) -> bool {
    let Ok(url) = url::Url::parse(tsurl) else {
        return false;
    };
    matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some_and(|host| !host.is_empty())
        // A bare trailing `?` or `#` round-trips but yields `Some("")`.
        && url.query().is_none()
        && url.fragment().is_none()
        && url.as_str() == tsurl
}

/// Current Unix time in seconds, from the wasm-safe clock.
fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Validate a signed first-party request target for `endpoint` and return its
/// signed parts.
///
/// `endpoint` is the endpoint the caller serves; it is never inferred from the
/// request path.
///
/// Only the layout [`sign`] emits is accepted:
///
/// 0. The request target has no fragment.
/// 1. There are at least two query pairs, the first keyed `tsurl` and the
///    last keyed `tstoken`.
/// 2. `tsurl` is canonical (see [`sign`]): `http`/`https`, a host, no query or
///    fragment, and unchanged by a `url::Url` round trip.
/// 3. Every pair between the first and the last is a signed pair, in order. A
///    `tsurl` or `tstoken` key there belongs to the target's own query.
/// 4. `tstoken` matches the signature over `endpoint`'s label and the target
///    built from (2) and (3).
/// 5. When a signed pair is keyed `tsexp`, the last one parses as `u64` and is
///    not in the past.
///
/// # Errors
///
/// Returns [`TrustedServerError::Forbidden`] when the signature does not
/// match, and [`TrustedServerError::Proxy`] for every other rejection.
pub(crate) fn verify(
    settings: &Settings,
    endpoint: FirstPartyEndpoint,
    parsed: &url::Url,
) -> Result<SignedTarget, Report<TrustedServerError>> {
    verify_at(settings, endpoint, parsed, now_unix_secs())
}

/// [`verify`] against an explicit current time in Unix seconds.
fn verify_at(
    settings: &Settings,
    endpoint: FirstPartyEndpoint,
    parsed: &url::Url,
    now: u64,
) -> Result<SignedTarget, Report<TrustedServerError>> {
    // Rule 0: the signer never emits a fragment.
    if parsed.fragment().is_some() {
        return Err(reject("unexpected fragment in signed url"));
    }

    // Rule 1: `tsurl` first, `tstoken` last.
    let mut pairs: Vec<_> = parsed.query_pairs().into_owned().collect();
    if !pairs.iter().any(|(key, _)| key == TSURL) {
        return Err(reject("missing tsurl parameter"));
    }
    if !pairs.iter().any(|(key, _)| key == TSTOKEN) {
        return Err(reject("missing tstoken parameter"));
    }
    if pairs.first().is_none_or(|(key, _)| key != TSURL) {
        return Err(reject("tsurl must be the first parameter"));
    }
    let (_, token) = pairs
        .pop()
        .filter(|(key, _)| key == TSTOKEN)
        .ok_or_else(|| reject("tstoken must be the last parameter"))?;
    let (_, tsurl) = pairs.remove(0);

    // Rule 2: `tsurl` is exactly what the signer emits.
    if !is_canonical_tsurl(&tsurl) {
        return Err(reject("non-canonical tsurl"));
    }

    // Rules 3 and 4: the remaining pairs are signed, in order.
    let target_url = target_text(&tsurl, &pairs);
    let expected = endpoint_token(settings, endpoint, &target_url);
    if !ct_str_eq(&expected, &token) {
        return Err(Report::new(TrustedServerError::Forbidden {
            message: "invalid tstoken".to_owned(),
        }));
    }

    // Rule 5: the last `tsexp` is the signer's expiry; a target's own earlier
    // `tsexp` precedes it.
    if let Some((_, expiry)) = pairs.iter().rev().find(|(key, _)| key == TSEXP) {
        let expiry = expiry.parse::<u64>().map_err(|_| reject("invalid tsexp"))?;
        if expiry < now {
            return Err(reject("expired tsexp"));
        }
    }

    let had_params = pairs.iter().any(|(key, _)| key != TSEXP);
    Ok(SignedTarget {
        tsurl,
        pairs,
        target_url,
        had_params,
    })
}

#[cfg(test)]
mod tests {
    use error_stack::Report;
    use http::StatusCode;

    use super::{
        FirstPartyEndpoint, SignedTarget, endpoint_token, now_unix_secs, sign, sign_str_pairs,
        verify_at,
    };
    use crate::creative;
    use crate::error::{IntoHttpResponse, TrustedServerError};
    use crate::proxy::verify_signed_target as verify;
    use crate::test_support::tests::create_test_settings;

    const BASE_ORIGIN: &str = "https://edge.example";
    const ENDPOINTS: [FirstPartyEndpoint; 2] =
        [FirstPartyEndpoint::Proxy, FirstPartyEndpoint::Click];
    const PROXY: FirstPartyEndpoint = FirstPartyEndpoint::Proxy;
    const CLICK: FirstPartyEndpoint = FirstPartyEndpoint::Click;

    fn encode(value: &str) -> String {
        url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
    }

    fn endpoint_url(endpoint: FirstPartyEndpoint) -> String {
        format!("{BASE_ORIGIN}{}", endpoint.path())
    }

    fn assert_rejected(result: Result<SignedTarget, Report<TrustedServerError>>, label: &str) {
        let err = result.expect_err(label);
        assert!(
            matches!(err.current_context(), TrustedServerError::Proxy { .. }),
            "{label}: should reject with a proxy error, got {err:?}"
        );
        assert_eq!(
            err.current_context().status_code(),
            StatusCode::BAD_GATEWAY,
            "{label}: should map to 502"
        );
        assert!(
            !err.to_string().contains("example"),
            "{label}: should not echo the target: {err}"
        );
    }

    fn assert_forbidden(result: Result<SignedTarget, Report<TrustedServerError>>, label: &str) {
        let err = result.expect_err(label);
        assert!(
            matches!(err.current_context(), TrustedServerError::Forbidden { .. }),
            "{label}: should reject with forbidden, got {err:?}"
        );
    }

    #[test]
    fn endpoint_labels_and_paths_are_fixed() {
        assert_eq!(PROXY.label(), "proxy");
        assert_eq!(CLICK.label(), "click");
        assert_eq!(PROXY.path(), "/first-party/proxy");
        assert_eq!(CLICK.path(), "/first-party/click");
    }

    #[test]
    fn every_signing_path_round_trips() {
        let settings = create_test_settings();
        let future = (now_unix_secs() + 30).to_string();
        let cases = [
            (
                "proxy without query",
                PROXY,
                creative::build_proxy_url(&settings, "https://cdn.example/a.png", BASE_ORIGIN),
                "https://cdn.example/a.png".to_owned(),
            ),
            (
                "proxy with query",
                PROXY,
                creative::build_proxy_url(
                    &settings,
                    "https://cdn.example/a.png?c=3&b=2#frag",
                    BASE_ORIGIN,
                ),
                "https://cdn.example/a.png?c=3&b=2".to_owned(),
            ),
            (
                "sign output with tsexp",
                PROXY,
                creative::build_proxy_url_with_extras(
                    &settings,
                    "https://cdn.example/a.png?x=1",
                    BASE_ORIGIN,
                    &[("tsexp".to_owned(), future.clone())],
                ),
                format!("https://cdn.example/a.png?x=1&tsexp={future}"),
            ),
            (
                "click",
                CLICK,
                creative::build_click_url(
                    &settings,
                    "https://advertiser.example/land?cid=9",
                    BASE_ORIGIN,
                ),
                "https://advertiser.example/land?cid=9".to_owned(),
            ),
            (
                "non-default port",
                PROXY,
                creative::build_proxy_url(
                    &settings,
                    "https://cdn.example:9443/a.png?x=1",
                    BASE_ORIGIN,
                ),
                "https://cdn.example:9443/a.png?x=1".to_owned(),
            ),
            (
                "duplicate keys",
                PROXY,
                creative::build_proxy_url(
                    &settings,
                    "https://cdn.example/a.png?a=1&b=2&a=3",
                    BASE_ORIGIN,
                ),
                "https://cdn.example/a.png?a=1&b=2&a=3".to_owned(),
            ),
            (
                "origin-form",
                PROXY,
                creative::build_proxy_url(&settings, "https://cdn.example/a.png?x=1", ""),
                "https://cdn.example/a.png?x=1".to_owned(),
            ),
        ];
        for (label, endpoint, signed, expected) in cases {
            assert!(
                signed.contains(endpoint.path()),
                "{label}: should use the endpoint path"
            );
            let target = verify(&settings, endpoint, &signed)
                .unwrap_or_else(|err| panic!("{label}: should verify {signed}: {err:?}"));
            assert_eq!(target.target_url, expected, "{label}: target");
        }
    }

    #[test]
    fn signatures_bind_the_endpoint() {
        let settings = create_test_settings();
        for (signed_for, other) in [(PROXY, CLICK), (CLICK, PROXY)] {
            for pairs in [&[][..], &[("x", "1")][..]] {
                let signed = sign_str_pairs(
                    &settings,
                    signed_for,
                    BASE_ORIGIN,
                    "https://cdn.example/a",
                    pairs,
                );
                verify(&settings, signed_for, &signed)
                    .expect("should verify on the endpoint it was signed for");
                assert_forbidden(
                    verify(&settings, other, &signed),
                    "signature for one endpoint on the other",
                );
                // Rewriting the path does not help: the caller names the
                // endpoint, not the request path.
                let swapped = signed.replace(signed_for.path(), other.path());
                assert_forbidden(
                    verify(&settings, other, &swapped),
                    "path swapped to the other endpoint",
                );
            }
        }
    }

    #[test]
    fn signed_text_starts_with_the_endpoint_label() {
        let settings = create_test_settings();
        let signed = sign_str_pairs(
            &settings,
            CLICK,
            BASE_ORIGIN,
            "https://cdn.example/a",
            &[("x", "1")],
        );
        let token = crate::http_util::compute_encrypted_sha256_token(
            &settings,
            "click\nhttps://cdn.example/a?x=1",
        );
        assert!(
            signed.ends_with(&format!("&tstoken={token}")),
            "should sign `{{label}}\\n{{target}}`: {signed}"
        );
    }

    #[test]
    fn rejects_pre_cutover_tokens_on_both_endpoints() {
        let settings = create_test_settings();
        let unbound = crate::http_util::compute_encrypted_sha256_token(
            &settings,
            "https://cdn.example/a?x=1",
        );
        for endpoint in ENDPOINTS {
            let legacy = format!(
                "{}?tsurl=https%3A%2F%2Fcdn.example%2Fa&x=1&tstoken={unbound}",
                endpoint.path()
            );
            assert_forbidden(verify(&settings, endpoint, &legacy), "unbound token");
        }
    }

    #[test]
    fn signed_target_exposes_its_parts() {
        let settings = create_test_settings();
        let future = (now_unix_secs() + 30).to_string();
        let signed = sign_str_pairs(
            &settings,
            PROXY,
            BASE_ORIGIN,
            "https://cdn.example/a",
            &[("x", "1"), ("tsexp", &future)],
        );
        let target = verify(&settings, PROXY, &signed).expect("should verify");
        assert_eq!(target.tsurl, "https://cdn.example/a");
        assert_eq!(
            target.pairs,
            vec![
                ("x".to_owned(), "1".to_owned()),
                ("tsexp".to_owned(), future.clone())
            ]
        );
        assert_eq!(
            target.target_url,
            format!("https://cdn.example/a?x=1&tsexp={future}")
        );
        assert!(target.had_params, "should count a non-tsexp pair");

        let expiry_only = sign_str_pairs(
            &settings,
            PROXY,
            BASE_ORIGIN,
            "https://cdn.example/a",
            &[("tsexp", &future)],
        );
        let target = verify(&settings, PROXY, &expiry_only).expect("should verify");
        assert!(!target.had_params, "should not count tsexp as a param");
    }

    #[test]
    fn sign_matches_the_layout() {
        let settings = create_test_settings();
        for endpoint in ENDPOINTS {
            let url = endpoint_url(endpoint);
            let signed = sign_str_pairs(
                &settings,
                endpoint,
                BASE_ORIGIN,
                "https://cdn.example/a",
                &[("q", "a b"), ("r", "c+d")],
            );
            let expected_token =
                endpoint_token(&settings, endpoint, "https://cdn.example/a?q=a+b&r=c%2Bd");
            assert_eq!(
                signed,
                format!(
                    "{url}?tsurl=https%3A%2F%2Fcdn.example%2Fa&q=a+b&r=c%2Bd&tstoken={expected_token}"
                )
            );
            let bare = sign(&settings, endpoint, "", "https://cdn.example/a", &[]);
            assert_eq!(
                bare,
                format!(
                    "{}?tsurl=https%3A%2F%2Fcdn.example%2Fa&tstoken={}",
                    endpoint.path(),
                    endpoint_token(&settings, endpoint, "https://cdn.example/a")
                ),
                "should be root-relative on an empty base origin"
            );
        }
    }

    #[test]
    fn rejects_tsexp_moved_into_tsurl() {
        let settings = create_test_settings();
        let expired = now_unix_secs() - 60;
        for endpoint in ENDPOINTS {
            // What the signer issued: the expiry as a top-level pair.
            let issued = sign_str_pairs(
                &settings,
                endpoint,
                BASE_ORIGIN,
                "https://cdn.example/a",
                &[("tsexp", &expired.to_string())],
            );
            let signature = issued
                .rsplit_once("tstoken=")
                .map(|(_, token)| token.to_owned())
                .expect("should carry a token");
            // The replay: the same signed text, with the expiry folded into tsurl.
            let replay = format!(
                "{}?tsurl={}&tstoken={signature}",
                endpoint_url(endpoint),
                encode(&format!("https://cdn.example/a?tsexp={expired}"))
            );
            assert_rejected(
                verify(&settings, endpoint, &replay),
                "tsexp-in-tsurl replay",
            );
            assert_rejected(verify(&settings, endpoint, &issued), "the expired original");
        }
    }

    #[test]
    fn rejects_non_canonical_layouts() {
        let settings = create_test_settings();
        let tsurl = "https://cdn.example/a";
        let t = encode(tsurl);
        for endpoint in ENDPOINTS {
            let with_x = endpoint_token(&settings, endpoint, "https://cdn.example/a?x=1");
            let with_tsurl = endpoint_token(&settings, endpoint, "https://cdn.example/a?tsurl=x");
            let bare = endpoint_token(&settings, endpoint, tsurl);
            for (label, query) in [
                ("tsurl not first", format!("x=1&tsurl={t}&tstoken={with_x}")),
                (
                    "canonical base under another first key",
                    format!("u={t}&tsurl=x&tstoken={with_tsurl}"),
                ),
                ("tstoken not last", format!("tsurl={t}&tstoken={bare}&x=1")),
                (
                    "pair after tstoken",
                    format!("tsurl={t}&x=1&tstoken={with_x}&y=2"),
                ),
                ("missing tsurl", format!("x=1&tstoken={with_x}")),
                ("missing tstoken", format!("tsurl={t}&x=1")),
                ("tsurl only", format!("tsurl={t}")),
                ("tstoken only", format!("tstoken={bare}")),
                ("no query", String::new()),
            ] {
                assert_rejected(
                    verify(
                        &settings,
                        endpoint,
                        &format!("{}?{query}", endpoint_url(endpoint)),
                    ),
                    label,
                );
            }
        }
    }

    #[test]
    fn rejects_non_canonical_tsurl_even_when_signed() {
        let settings = create_test_settings();
        for endpoint in ENDPOINTS {
            for tsurl in [
                "https://cdn.example/a?b=1",
                "https://cdn.example/a#f",
                "https://cdn.example/a?",
                "https://cdn.example/a#",
                "https://cdn.example",
                "https://CDN.example/a",
                "https://cdn.example:443/a",
                "http://cdn.example:80/a",
                "https://cdn.example/a/../b",
                "https://cdn.example/%2e/b",
                r"https://cdn.example/a\b",
                "https://münchen.example/",
                "/a",
                "//cdn.example/a",
                "ftp://cdn.example/a",
                "data:text/plain,hi",
                "https://",
            ] {
                // `sign` does not validate, so each URL carries a valid
                // signature over its own text; only the layout check can
                // reject it.
                let signed = sign(&settings, endpoint, BASE_ORIGIN, tsurl, &[]);
                assert_rejected(verify(&settings, endpoint, &signed), tsurl);
            }
        }
    }

    #[test]
    fn rejects_outer_fragment() {
        let settings = create_test_settings();
        for endpoint in ENDPOINTS {
            let signed = sign(
                &settings,
                endpoint,
                BASE_ORIGIN,
                "https://cdn.example/a",
                &[],
            );
            verify(&settings, endpoint, &signed).expect("should verify without a fragment");
            assert_rejected(
                verify(&settings, endpoint, &format!("{signed}#x")),
                "fragment",
            );
            assert_rejected(
                verify(&settings, endpoint, &format!("{signed}#")),
                "empty fragment",
            );
            let origin_form = signed
                .strip_prefix(BASE_ORIGIN)
                .expect("should strip the origin");
            assert_rejected(
                verify(&settings, endpoint, &format!("{origin_form}#x")),
                "origin-form fragment",
            );
        }
    }

    #[test]
    fn userinfo_tsurl_round_trips() {
        let settings = create_test_settings();
        let signed = creative::build_proxy_url(
            &settings,
            "https://user:pass@cdn.example/a?x=1",
            BASE_ORIGIN,
        );
        let target = verify(&settings, PROXY, &signed).expect("should verify signer output");
        assert_eq!(target.target_url, "https://user:pass@cdn.example/a?x=1");
    }

    #[test]
    fn enforces_the_last_tsexp() {
        let settings = create_test_settings();
        let now = now_unix_secs();
        let past = (now - 60).to_string();
        let future = (now + 60).to_string();
        let tsurl = "https://cdn.example/a";
        for endpoint in ENDPOINTS {
            let signed =
                |pairs: &[(&str, &str)]| sign_str_pairs(&settings, endpoint, "", tsurl, pairs);
            assert_rejected(
                verify(&settings, endpoint, &signed(&[("tsexp", &past)])),
                "expired tsexp",
            );
            verify(&settings, endpoint, &signed(&[("tsexp", &future)]))
                .expect("should accept a future tsexp");
            verify(
                &settings,
                endpoint,
                &signed(&[("tsexp", &past), ("x", "1"), ("tsexp", &future)]),
            )
            .expect("should accept a target tsexp followed by a future signer tsexp");
            assert_rejected(
                verify(
                    &settings,
                    endpoint,
                    &signed(&[("tsexp", &future), ("tsexp", &past)]),
                ),
                "expired last tsexp",
            );
            assert_rejected(
                verify(&settings, endpoint, &signed(&[("tsexp", "soon")])),
                "non-numeric tsexp",
            );
        }
    }

    #[test]
    fn treats_a_percent_encoded_key_as_tsexp() {
        let settings = create_test_settings();
        let past = (now_unix_secs() - 60).to_string();
        let signed = sign_str_pairs(
            &settings,
            PROXY,
            BASE_ORIGIN,
            "https://cdn.example/a",
            &[("tsexp", &past)],
        );
        let encoded = signed.replace("&tsexp=", "&%74sexp=");
        assert_ne!(encoded, signed, "should rewrite the key");
        assert_rejected(
            verify(&settings, PROXY, &encoded),
            "percent-encoded tsexp key",
        );
    }

    #[test]
    fn expiry_boundary_is_inclusive() {
        let settings = create_test_settings();
        let now = 1_700_000_000_u64;
        let at = |expiry: u64| {
            let signed = sign_str_pairs(
                &settings,
                PROXY,
                BASE_ORIGIN,
                "https://cdn.example/a",
                &[("tsexp", &expiry.to_string())],
            );
            url::Url::parse(&signed).expect("should parse signed URL")
        };
        verify_at(&settings, PROXY, &at(now), now).expect("should accept tsexp == now");
        assert_rejected(
            verify_at(&settings, PROXY, &at(now - 1), now),
            "tsexp == now - 1",
        );
    }

    #[test]
    fn checks_the_signature_before_expiry() {
        let settings = create_test_settings();
        let past = (now_unix_secs() - 60).to_string();
        let tampered = format!(
            "{}?tsurl={}&tsexp={past}&tstoken={}",
            endpoint_url(PROXY),
            encode("https://cdn.example/a"),
            "A".repeat(43)
        );
        assert_forbidden(verify(&settings, PROXY, &tampered), "tampered token");
    }

    #[test]
    fn plus_and_percent_twenty_round_trip() {
        let settings = create_test_settings();
        let signed = creative::build_proxy_url(
            &settings,
            "https://cdn.example/a?q=a%20b&r=c%2Bd",
            BASE_ORIGIN,
        );
        assert!(signed.contains("q=a+b"), "should encode a space as +");
        let expected = "https://cdn.example/a?q=a+b&r=c%2Bd";
        let as_plus = verify(&settings, PROXY, &signed).expect("should verify the + form");
        assert_eq!(as_plus.target_url, expected);
        let as_percent = verify(&settings, PROXY, &signed.replace("q=a+b", "q=a%20b"))
            .expect("should verify the %20 form");
        assert_eq!(as_percent.target_url, expected);
        assert_eq!(as_percent.pairs[0], ("q".to_owned(), "a b".to_owned()));
    }

    #[test]
    fn target_with_its_own_tsurl_and_tstoken_round_trips() {
        let settings = create_test_settings();
        let signed = creative::build_click_url(
            &settings,
            "https://advertiser.example/land?tsurl=x&a=1&tstoken=y",
            BASE_ORIGIN,
        );
        let target = verify(&settings, CLICK, &signed).expect("should verify");
        assert_eq!(target.tsurl, "https://advertiser.example/land");
        assert_eq!(
            target.target_url,
            "https://advertiser.example/land?tsurl=x&a=1&tstoken=y"
        );
        assert_eq!(target.pairs.len(), 3, "should keep the target's own keys");
    }
}
