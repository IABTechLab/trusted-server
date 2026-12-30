//! Shared response cache-privacy hardening for every platform adapter.
//!
//! The server-side ad stack and EC identity lifecycle emit per-user responses
//! (assembled HTML, `page-bids` JSON, cookie-bearing navigations) that must
//! never reach a shared cache. Each adapter's `apply_finalize_headers` applies
//! operator-configured `settings.response_headers`, so the cookie-privacy
//! downgrade and the uncacheable-operator-header guard have to live in one place
//! and run byte-identically on Fastly, Cloudflare, Axum, and Spin — a shared
//! cache such as Cloudflare would otherwise serve an operator/origin
//! `Cache-Control: public` on a cookie-bearing response as-is.

use edgezero_core::http::{
    HeaderMap, HeaderName, HeaderValue, Method, Response, StatusCode, Uri, header,
};

use crate::cache_policy::{
    CacheControlPolicy, EdgeCacheHeader, cache_control_headers_are_private_or_no_store,
    cache_control_headers_forbid_shared_storage, is_edge_cache_header_name,
    remove_edge_cache_headers,
};
use crate::settings::Settings;

/// The `Content-Security-Policy` value appended to every `/first-party/proxy` response.
///
/// A proxied document is served from the publisher's own origin. The `sandbox`
/// directive without `allow-same-origin` runs it in an opaque origin, so its
/// scripts cannot read the publisher's cookies or storage or make same-origin
/// requests, whether it is opened directly or embedded by an unsandboxed frame.
/// Subresource loads ignore the directive.
///
/// The tokens match `CREATIVE_SANDBOX_TOKENS` in
/// `crates/trusted-server-js/lib/src/core/render.ts`, the sandbox of the creative
/// frames the runtime renders. Change both lists together.
pub const CREATIVE_DOCUMENT_SANDBOX: &str = "sandbox allow-forms allow-popups allow-popups-to-escape-sandbox allow-scripts allow-top-navigation-by-user-activation";

/// Marks a `/first-party/proxy` response that must stay isolated from the publisher origin.
#[derive(Clone, Copy, Debug)]
struct CreativeDocumentIsolation;

/// Marks a response whose `no-store, private` policy belongs to Trusted Server.
///
/// Platform terminal hooks use this out-of-band marker to re-enforce the policy after
/// late integrations run without rewriting unrelated origin-private responses.
#[derive(Clone, Copy, Debug)]
pub struct TerminalPrivateResponse;

/// Identifies proxy and asset responses through late header changes.
#[derive(Clone, Copy, Debug)]
struct ProxyScriptResponse;

fn has_token(headers: &HeaderMap, name: &str, token: &[u8]) -> bool {
    headers.get_all(name).iter().any(|value| {
        value
            .as_bytes()
            .split(|&byte| byte == b',')
            .any(|part| part.trim_ascii().eq_ignore_ascii_case(token))
    })
}

/// Refuse service worker script loads before proxy dispatch or networked filters.
///
/// Browsers send `Service-Worker: script` only for the script being registered.
/// `Sec-Fetch-Dest: serviceworker` also marks the static imports of a module
/// worker served elsewhere, so it does not identify a registration.
///
/// # Examples
///
/// ```
/// use edgezero_core::http::{HeaderMap, HeaderValue};
/// use trusted_server_core::response_privacy::refuse_service_worker;
/// let mut headers = HeaderMap::new();
/// headers.insert("service-worker", HeaderValue::from_static("script"));
/// assert!(refuse_service_worker(&headers).is_some());
/// ```
#[must_use]
pub fn refuse_service_worker(headers: &HeaderMap) -> Option<Response> {
    if !has_token(headers, "service-worker", b"script") {
        return None;
    }
    log::debug!("Refusing a service worker script request on a proxy or asset route");
    let mut response = Response::new(edgezero_core::body::Body::empty());
    *response.status_mut() = StatusCode::FORBIDDEN;
    enforce_terminal_private_cache_privacy(&mut response);
    protect_proxy_script(&mut response);
    Some(response)
}

/// Protect a creative or asset response, including local errors and filter replies.
///
/// # Examples
///
/// ```
/// use edgezero_core::{body::Body, http::Response};
/// use trusted_server_core::response_privacy::protect_proxy_script;
/// let mut response = Response::new(Body::empty());
/// protect_proxy_script(&mut response);
/// ```
pub fn protect_proxy_script(response: &mut Response) {
    response.extensions_mut().insert(ProxyScriptResponse);
    enforce_proxy_script_policy(response);
}

/// Restore the proxy policy after operator or request-filter response mutations.
///
/// # Examples
///
/// ```
/// use edgezero_core::{body::Body, http::Response};
/// use trusted_server_core::response_privacy::{protect_proxy_script, enforce_proxy_script_policy};
/// let mut response = Response::new(Body::empty());
/// protect_proxy_script(&mut response);
/// enforce_proxy_script_policy(&mut response);
/// ```
pub fn enforce_proxy_script_policy(response: &mut Response) {
    if response.extensions().get::<ProxyScriptResponse>().is_none() {
        return;
    }
    let headers = response.headers_mut();
    headers.remove("service-worker-allowed");
    // A cached ordinary script must miss for a worker registration.
    if !has_token(headers, "vary", b"*") && !has_token(headers, "vary", b"service-worker") {
        headers.append(header::VARY, HeaderValue::from_static("Service-Worker"));
    }
}

/// Error privacy selected before a creative request is dispatched.
#[derive(Debug, Clone, Copy)]
pub struct CreativeProxyErrorPrivacy {
    applies: bool,
}

impl CreativeProxyErrorPrivacy {
    /// Capture whether this is the signed creative GET route.
    ///
    /// # Examples
    ///
    /// ```
    /// use edgezero_core::http::{Method, Uri};
    /// use trusted_server_core::response_privacy::CreativeProxyErrorPrivacy;
    /// let policy = CreativeProxyErrorPrivacy::for_request(&Method::GET, &Uri::from_static("/first-party/proxy"));
    /// ```
    #[must_use]
    pub fn for_request(method: &Method, uri: &Uri) -> Self {
        Self {
            applies: method == Method::GET && uri.path() == "/first-party/proxy",
        }
    }

    /// Protect creative GET responses and make errors private before finalization.
    ///
    /// # Examples
    ///
    /// ```
    /// use edgezero_core::{body::Body, http::{Method, Uri, response_builder}};
    /// use trusted_server_core::response_privacy::CreativeProxyErrorPrivacy;
    /// let policy = CreativeProxyErrorPrivacy::for_request(&Method::GET, &Uri::from_static("/first-party/proxy"));
    /// let mut response = response_builder().status(502).body(Body::empty()).expect("should build response");
    /// policy.apply(&mut response);
    /// assert_eq!(response.headers()["cache-control"], "no-store, private");
    /// ```
    pub fn apply(self, response: &mut Response) {
        if !self.applies {
            return;
        }
        protect_proxy_script(response);
        if response.status().is_client_error() || response.status().is_server_error() {
            enforce_terminal_private_cache_privacy(response);
        }
    }
}

const INACTIVE_AD_STACK_BROWSER_CACHE_CONTROL: &str = "private, max-age=60";

/// Operator `response_headers` names that Trusted Server never sends.
///
/// Response egress owns message framing: it refuses a response that declares
/// `Trailer`, frames the body itself, and strips the hop-by-hop fields. A
/// `Connection` value also removes the fields it names, and a malformed one
/// fails the response with a 500 before commit.
const FORBIDDEN_OPERATOR_RESPONSE_HEADERS: [&str; 11] = [
    "trailer",
    "content-length",
    "connection",
    "keep-alive",
    "te",
    "transfer-encoding",
    "upgrade",
    "proxy-connection",
    "proxy-authenticate",
    "proxy-authorization",
    "http2-settings",
];

/// Whether `name` is an operator response header that Trusted Server never sends.
///
/// Matches [`FORBIDDEN_OPERATOR_RESPONSE_HEADERS`] case-insensitively.
pub(crate) fn is_forbidden_operator_response_header(name: &str) -> bool {
    FORBIDDEN_OPERATOR_RESPONSE_HEADERS
        .iter()
        .any(|forbidden| name.eq_ignore_ascii_case(forbidden))
}

#[derive(Debug, Clone, Copy)]
struct GeneratedInactiveAdStackBrowserCachePolicy;

fn cache_control_is_private_or_no_store(response: &Response) -> bool {
    cache_control_headers_are_private_or_no_store(response.headers())
}

/// Returns whether `Cache-Control` prohibits storage by shared caches.
pub(crate) fn cache_control_forbids_shared_storage(headers: &HeaderMap) -> bool {
    cache_control_headers_forbid_shared_storage(headers)
}

fn has_generated_inactive_ad_stack_browser_cache_policy(response: &Response) -> bool {
    response
        .extensions()
        .get::<GeneratedInactiveAdStackBrowserCachePolicy>()
        .is_some()
        && response
            .headers()
            .get(header::CACHE_CONTROL)
            .is_some_and(|value| {
                value
                    .as_bytes()
                    .eq_ignore_ascii_case(INACTIVE_AD_STACK_BROWSER_CACHE_CONTROL.as_bytes())
            })
}

/// Applies the browser-only cache policy for structurally inactive ad templates.
pub fn apply_inactive_ad_stack_browser_cache_policy(response: &mut Response) {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(INACTIVE_AD_STACK_BROWSER_CACHE_CONTROL),
    );
    response
        .extensions_mut()
        .insert(GeneratedInactiveAdStackBrowserCachePolicy);
}

/// Reassert the terminal privacy invariant for a synthesized per-reader response.
///
/// Call this after every configurable response mutation. It deliberately overwrites
/// `Cache-Control` and strips validators, expiry metadata, and runtime edge-cache
/// directives so a later integration cannot turn an assembled document into something a
/// shared cache would store.
pub fn enforce_private_no_store(response: &mut Response) {
    CacheControlPolicy::NoStorePrivate
        .apply_to_headers(response.headers_mut(), EdgeCacheHeader::None);
    for name in [
        header::ETAG.as_str(),
        header::LAST_MODIFIED.as_str(),
        header::EXPIRES.as_str(),
        header::AGE.as_str(),
    ] {
        response.headers_mut().remove(name);
    }
}

/// Marks a Trusted Server response as terminal-private and applies its cache policy.
///
/// # Examples
///
/// ```
/// use edgezero_core::body::Body;
/// use edgezero_core::http::Response;
/// use trusted_server_core::response_privacy::enforce_terminal_private_cache_privacy;
/// let mut response = Response::new(Body::empty());
/// enforce_terminal_private_cache_privacy(&mut response);
/// ```
pub fn enforce_terminal_private_cache_privacy(response: &mut Response) {
    enforce_private_no_store(response);
    response.extensions_mut().insert(TerminalPrivateResponse);
}

/// Marks a proxied creative response for isolation and applies its headers.
pub(crate) fn isolate_creative_document(response: &mut Response) {
    response.extensions_mut().insert(CreativeDocumentIsolation);
    enforce_creative_document_isolation(response);
}

/// Reasserts the isolation headers on a response marked with [`CreativeDocumentIsolation`].
///
/// Appends [`CREATIVE_DOCUMENT_SANDBOX`] when no `Content-Security-Policy`
/// field already equals it (keeping other policies, since browsers enforce each
/// independently) and sets `X-Content-Type-Options: nosniff`.
fn enforce_creative_document_isolation(response: &mut Response) {
    if response
        .extensions()
        .get::<CreativeDocumentIsolation>()
        .is_none()
    {
        return;
    }
    let headers = response.headers_mut();
    let has_sandbox = headers
        .get_all(header::CONTENT_SECURITY_POLICY)
        .iter()
        .any(|value| value.as_bytes() == CREATIVE_DOCUMENT_SANDBOX.as_bytes());
    if !has_sandbox {
        headers.append(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(CREATIVE_DOCUMENT_SANDBOX),
        );
    }
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
}

/// Reasserts all terminal response privacy and isolation invariants.
///
/// Call this after every late response-header mutation (operator overrides,
/// identity finalization, or integration request-filter effects) so a late
/// mutation cannot make a cookie-bearing or terminal-private response
/// shared-cacheable, strip isolation from a `/first-party/proxy` document, or
/// restore a service worker scope on a proxy or asset response.
pub fn enforce_terminal_response_invariants(response: &mut Response) {
    enforce_uncacheable_cache_privacy(response);
    enforce_set_cookie_cache_privacy(response);
    if response
        .extensions()
        .get::<TerminalPrivateResponse>()
        .is_some()
    {
        enforce_private_no_store(response);
    }
    enforce_creative_document_isolation(response);
    enforce_proxy_script_policy(response);
}

/// Forces synthesized HTML to be private and non-storable.
///
/// Use this exact policy whenever Trusted Server changes an origin HTML
/// representation with request-specific content: force `no-store, private`,
/// remove origin validators, and remove all runtime edge-cache directives.
pub(crate) fn enforce_synthesized_html_cache_privacy(response: &mut Response) {
    enforce_terminal_private_cache_privacy(response);
}

/// Removes runtime edge-cache headers from a response finalized as uncacheable.
///
/// Call this after any late response-header mutations so a final `private` or
/// `no-store` directive cannot coexist with an independently authoritative edge
/// cache header.
pub fn enforce_uncacheable_cache_privacy(response: &mut Response) {
    if cache_control_is_private_or_no_store(response) {
        remove_edge_cache_headers(response.headers_mut());
    }
}

/// Forces cookie-bearing responses to stay private to shared caches.
///
/// Any response that sets a per-user cookie (notably the EC identity cookie)
/// must never be shared-cached, or a shared cache could replay one user's
/// `Set-Cookie` to others.
///
/// Whole-response origin `private`/`no-store` policies remain unchanged.
/// Field-qualified `private` is insufficient for cookie privacy. The generated
/// inactive-stack browser policy is downgraded to `private, max-age=0`. CDN
/// cache headers are always stripped so a cookie response cannot retain shared
/// cacheability.
pub fn enforce_set_cookie_cache_privacy(response: &mut Response) {
    if !response.headers().contains_key(header::SET_COOKIE) {
        return;
    }
    // Edge-cache headers must come off every cookie-bearing response, even one
    // already carrying a stricter `no-store`/`private` directive — they are
    // independent of Cache-Control and would otherwise let a shared cache store
    // and replay one visitor's Set-Cookie.
    remove_edge_cache_headers(response.headers_mut());
    // Cookie privacy takes precedence over the generated inactive-stack browser
    // policy, while unrelated origin private/no-store policies remain unchanged.
    let already_forbids_shared_storage = cache_control_forbids_shared_storage(response.headers());
    let has_generated_inactive_browser_policy =
        has_generated_inactive_ad_stack_browser_cache_policy(response);
    if !already_forbids_shared_storage || has_generated_inactive_browser_policy {
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, max-age=0"),
        );
    }
    response
        .extensions_mut()
        .remove::<GeneratedInactiveAdStackBrowserCachePolicy>();
}

/// Keep the handler's Content-Type and Vary through both operator header passes.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FixedRepresentationHeaders;

#[derive(Clone, Copy, Debug)]
struct OperatorResponseHeadersApplied;

#[derive(Clone, Copy, Debug)]
enum OperatorHeaderScope {
    Identity,
    All,
}

/// Applies operator-configured `settings.response_headers` with cookie-privacy
/// hardening.
///
/// First downgrades cookie-bearing responses via
/// [`enforce_set_cookie_cache_privacy`], then applies operator headers — but on
/// an uncacheable (`private`/`no-store`) response the cache-controlling headers
/// (`Cache-Control` and runtime edge-cache headers) are skipped so operators
/// cannot re-enable shared caching for per-user payloads. After the operator
/// headers are applied the cookie-privacy downgrade runs once more, so a
/// configured `Set-Cookie` is appended once without replacing existing cookies.
/// A configured cookie combined with public edge-cache headers cannot
/// produce a shared-cacheable cookie-bearing response.
///
/// The entries [`warn_skipped_operator_response_headers`] reports are skipped
/// here without a log, so a misconfigured operator header never takes down a
/// request and a request that applies the headers twice still warns once.
pub fn apply_response_headers_with_cache_privacy(settings: &Settings, response: &mut Response) {
    apply_operator_response_headers(settings, response, OperatorHeaderScope::All);
}

/// Settles operator content type and cookies before identity eligibility is checked.
///
/// Shares the one-time representation and cookie marker with the adapter's full
/// header pass, so that pass cannot restore a cookie removed by identity filtering.
/// Ordinary overrides remain the responsibility of the full adapter pass.
pub(crate) fn apply_identity_response_headers_with_cache_privacy(
    settings: &Settings,
    response: &mut Response,
) {
    apply_operator_response_headers(settings, response, OperatorHeaderScope::Identity);
}

fn apply_operator_response_headers(
    settings: &Settings,
    response: &mut Response,
    scope: OperatorHeaderScope,
) {
    enforce_set_cookie_cache_privacy(response);

    // Preserve field-level origin privacy too: operator overrides must not
    // remove restrictions even when they allow storage of the remaining fields.
    let response_is_uncacheable = cache_control_is_private_or_no_store(response);
    enforce_uncacheable_cache_privacy(response);

    // Representation and cookie provenance settle before identity finalization.
    // Ordinary overrides still run after adapters emit standard geo/version headers.
    let fixed_representation = response
        .extensions()
        .get::<FixedRepresentationHeaders>()
        .is_some();
    let repeated = response
        .extensions_mut()
        .insert(OperatorResponseHeadersApplied)
        .is_some();
    for (key, value) in &settings.response_headers {
        let Ok((name, value)) = operator_response_header(key, value) else {
            continue;
        };
        if fixed_representation && (name == header::CONTENT_TYPE || name == header::VARY) {
            continue;
        }
        let identity_header = name == header::CONTENT_TYPE || name == header::SET_COOKIE;
        if matches!(scope, OperatorHeaderScope::Identity) && !identity_header {
            continue;
        }
        if repeated && identity_header {
            continue;
        }
        if response_is_uncacheable
            && (name == header::CACHE_CONTROL || is_edge_cache_header_name(name.as_str()))
        {
            continue;
        }
        if name == header::SET_COOKIE {
            if !response
                .headers()
                .get_all(header::SET_COOKIE)
                .iter()
                .any(|existing| existing == value)
            {
                response.headers_mut().append(name, value);
            }
        } else {
            response.headers_mut().insert(name, value);
        }
    }

    // Operator headers can introduce Set-Cookie (alongside public edge-cache
    // headers), replace CSP/nosniff, or restore a service worker scope, so
    // reassert every terminal invariant.
    enforce_terminal_response_invariants(response);
}

/// Logs one warning for each configured response header that
/// [`apply_response_headers_with_cache_privacy`] skips.
///
/// `Trailer`, `Content-Length`, and the hop-by-hop fields are skipped because
/// response egress owns them, and an invalid name or value because it cannot be
/// sent. Validation rejects them all, but a config that predates the rejection
/// can still carry them. Each adapter calls this once per request, so a skipped
/// entry warns once however often the request applies the operator headers.
pub fn warn_skipped_operator_response_headers(settings: &Settings) {
    for (key, value) in &settings.response_headers {
        match operator_response_header(key, value) {
            Ok(_) => {}
            Err(SkippedOperatorHeader::Forbidden) => log::warn!(
                "Skipping configured response header `{key}`: framing and hop-by-hop fields belong to response egress"
            ),
            Err(SkippedOperatorHeader::InvalidName) => {
                log::warn!("Skipping invalid configured response header name {key}");
            }
            Err(SkippedOperatorHeader::InvalidValue) => {
                log::warn!("Skipping invalid configured response header value for {key}");
            }
        }
    }
}

/// Why a configured response header entry is never sent.
enum SkippedOperatorHeader {
    /// A framing or hop-by-hop field, which response egress owns.
    Forbidden,
    /// A name that is not a valid header name.
    InvalidName,
    /// A value that is not a valid header value.
    InvalidValue,
}

/// Parses the configured response header entry `key: value`, or says why it is skipped.
fn operator_response_header(
    key: &str,
    value: &str,
) -> Result<(HeaderName, HeaderValue), SkippedOperatorHeader> {
    if is_forbidden_operator_response_header(key) {
        return Err(SkippedOperatorHeader::Forbidden);
    }
    let name =
        HeaderName::from_bytes(key.as_bytes()).map_err(|_| SkippedOperatorHeader::InvalidName)?;
    let value = HeaderValue::from_bytes(value.as_bytes())
        .map_err(|_| SkippedOperatorHeader::InvalidValue)?;
    Ok((name, value))
}

#[cfg(test)]
mod tests {
    use super::*;

    use edgezero_core::http::response_builder;

    use crate::cache_policy::EDGE_CACHE_HEADER_NAMES;
    use crate::test_support::logging::LogCapture;

    #[test]
    fn service_worker_policy_preserves_repeated_vary_and_wildcard() {
        for last in ["*", "SERVICE-worker"] {
            let mut response = response_builder()
                .header(header::VARY, "Accept-Encoding")
                .header(header::VARY, last)
                .body(edgezero_core::body::Body::empty())
                .expect("should build response");
            protect_proxy_script(&mut response);
            enforce_proxy_script_policy(&mut response);
            let vary: Vec<_> = response
                .headers()
                .get_all(header::VARY)
                .iter()
                .map(HeaderValue::as_bytes)
                .collect();
            assert_eq!(
                vary,
                [b"Accept-Encoding".as_slice(), last.as_bytes()],
                "should retain all fields without redundant variation"
            );
        }
    }

    #[test]
    fn service_worker_policy_survives_operator_overrides_only_on_proxy_get() {
        let settings = settings_with_response_headers(&[
            ("Service-Worker-Allowed", "/"),
            ("Vary", "Accept-Encoding"),
        ]);
        for (method, path, protected) in [
            (Method::GET, "/first-party/proxy", true),
            (Method::HEAD, "/first-party/proxy", false),
            (Method::GET, "/publisher.js", false),
        ] {
            for status in [200, 304, 403, 502] {
                let mut response = response_builder()
                    .status(status)
                    .body(edgezero_core::body::Body::empty())
                    .expect("should build response");
                CreativeProxyErrorPrivacy::for_request(&method, &Uri::from_static(path))
                    .apply(&mut response);
                apply_response_headers_with_cache_privacy(&settings, &mut response);
                assert_eq!(
                    response.headers().contains_key("service-worker-allowed"),
                    !protected,
                    "should scope protection to proxy GET"
                );
                let vary: Vec<_> = response
                    .headers()
                    .get_all(header::VARY)
                    .iter()
                    .map(HeaderValue::as_bytes)
                    .collect();
                assert_eq!(
                    vary[0], b"Accept-Encoding",
                    "should keep operator variation"
                );
                if protected {
                    assert_eq!(
                        &vary[1..],
                        &[b"Service-Worker".as_slice()],
                        "should append only missing field"
                    );
                } else {
                    assert_eq!(vary.len(), 1, "should preserve publisher variation");
                }
            }
        }
    }

    #[test]
    fn operator_response_header_keeps_non_ascii_values() {
        let (name, value) = operator_response_header("x-example-label", "Zürich")
            .unwrap_or_else(|_| panic!("should accept a non-ASCII operator header value"));

        assert_eq!(
            name.as_str(),
            "x-example-label",
            "should keep the header name"
        );
        assert_eq!(
            value.as_bytes(),
            "Zürich".as_bytes(),
            "should keep the UTF-8 header octets"
        );
    }

    #[test]
    fn identity_then_adapter_pass_shares_cookie_and_representation_provenance() {
        let settings = settings_with_response_headers(&[
            ("content-type", "application/json"),
            ("set-cookie", "ts-ec=external"),
            ("x-ts-version", "operator-version"),
        ]);
        let mut response = response_builder()
            .body(edgezero_core::body::Body::empty())
            .expect("should build response");

        apply_identity_response_headers_with_cache_privacy(&settings, &mut response);

        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/json",
            "should settle content type before identity eligibility"
        );
        assert!(
            response.headers().contains_key(header::SET_COOKIE),
            "should expose the external cookie before core provenance filtering"
        );
        assert!(
            !response.headers().contains_key("x-ts-version"),
            "should leave ordinary operator overrides for the adapter's stage"
        );
        response.headers_mut().remove(header::SET_COOKIE);
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        response
            .headers_mut()
            .insert("x-ts-version", HeaderValue::from_static("adapter-version"));

        apply_response_headers_with_cache_privacy(&settings, &mut response);

        assert!(
            !response.headers().contains_key(header::SET_COOKIE),
            "should not reintroduce the externally filtered managed cookie"
        );
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/plain",
            "should not reapply operator content type after the identity stage"
        );
        assert_eq!(
            response.headers()["x-ts-version"],
            "operator-version",
            "should preserve ordinary operator overrides at the adapter stage"
        );
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "private, max-age=0",
            "should retain cookie cache privacy after the cookie is filtered"
        );
    }

    #[test]
    fn configured_cookie_preserves_existing_cookies_without_duplicates() {
        let settings =
            settings_with_response_headers(&[("set-cookie", "operator=present; Path=/")]);
        let mut response = response_builder()
            .header(header::SET_COOKIE, "ts-ec=held; Path=/")
            .body(edgezero_core::body::Body::empty())
            .expect("should build cookie response");
        apply_response_headers_with_cache_privacy(&settings, &mut response);
        apply_response_headers_with_cache_privacy(&settings, &mut response);
        let cookies: Vec<_> = response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|value| value.to_str().expect("should encode cookie"))
            .collect();
        assert_eq!(
            cookies,
            ["ts-ec=held; Path=/", "operator=present; Path=/"],
            "should preserve both cookies exactly once across repeated finalization"
        );
    }

    #[test]
    fn repeated_operator_pass_preserves_cookie_provenance_and_ordinary_overrides() {
        let settings = settings_with_response_headers(&[
            ("content-type", "application/json"),
            ("set-cookie", "ts-ec=external"),
            ("x-ts-version", "operator-version"),
        ]);
        let mut response = response_builder()
            .body(edgezero_core::body::Body::empty())
            .expect("should build response");
        apply_response_headers_with_cache_privacy(&settings, &mut response);
        assert!(
            response.headers().contains_key(header::SET_COOKIE),
            "should apply external cookie before core filtering"
        );
        response.headers_mut().remove(header::SET_COOKIE);
        response
            .headers_mut()
            .insert("x-ts-version", HeaderValue::from_static("adapter-version"));
        apply_response_headers_with_cache_privacy(&settings, &mut response);
        assert!(
            !response.headers().contains_key(header::SET_COOKIE),
            "should not reintroduce externally filtered cookie"
        );
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/json",
            "should retain settled representation"
        );
        assert_eq!(
            response.headers()["x-ts-version"],
            "operator-version",
            "should retain ordinary operator precedence after platform headers"
        );
    }

    #[test]
    fn proxy_policy_terminal_privacy_survives_operator_validators() {
        let settings = settings_with_response_headers(&[
            ("cache-control", "public, max-age=3600"),
            ("etag", "reader-specific"),
            ("expires", "Wed, 01 Jan 2031 00:00:00 GMT"),
        ]);
        let mut response = response_builder()
            .body(edgezero_core::body::Body::empty())
            .expect("should build response");
        enforce_terminal_private_cache_privacy(&mut response);
        apply_response_headers_with_cache_privacy(&settings, &mut response);
        assert_eq!(
            response
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|value| value.to_str().ok()),
            Some("no-store, private"),
            "should not restore public caching"
        );
        assert!(
            !response.headers().contains_key(header::ETAG),
            "should not restore identity response validators"
        );
        assert!(
            !response.headers().contains_key(header::EXPIRES),
            "should not restore identity response expiry"
        );
    }

    fn isolation_header_values<'a>(response: &'a Response, name: &HeaderName) -> Vec<&'a str> {
        response
            .headers()
            .get_all(name)
            .iter()
            .map(|value| value.to_str().expect("should encode header value"))
            .collect()
    }

    #[test]
    fn operator_headers_cannot_remove_creative_document_isolation() {
        let operator_policy = "default-src 'self'";
        let settings = settings_with_response_headers(&[
            ("content-security-policy", operator_policy),
            ("x-content-type-options", "sniff"),
        ]);
        let mut response = response_builder()
            .body(edgezero_core::body::Body::empty())
            .expect("should build response");
        isolate_creative_document(&mut response);

        for _ in 0..2 {
            apply_response_headers_with_cache_privacy(&settings, &mut response);

            assert_eq!(
                isolation_header_values(&response, &header::CONTENT_SECURITY_POLICY),
                [operator_policy, CREATIVE_DOCUMENT_SANDBOX],
                "should keep the sandbox beside the operator policy"
            );
            assert_eq!(
                isolation_header_values(&response, &header::X_CONTENT_TYPE_OPTIONS),
                ["nosniff"],
                "should not let the operator weaken nosniff"
            );
        }
    }

    #[test]
    fn operator_sandbox_value_is_not_duplicated() {
        let settings = settings_with_response_headers(&[(
            "content-security-policy",
            CREATIVE_DOCUMENT_SANDBOX,
        )]);
        let mut response = response_builder()
            .body(edgezero_core::body::Body::empty())
            .expect("should build response");
        isolate_creative_document(&mut response);

        apply_response_headers_with_cache_privacy(&settings, &mut response);

        assert_eq!(
            isolation_header_values(&response, &header::CONTENT_SECURITY_POLICY),
            [CREATIVE_DOCUMENT_SANDBOX],
            "should keep one sandbox value"
        );
    }

    #[test]
    fn operator_headers_apply_unchanged_without_the_isolation_marker() {
        let operator_policy = "default-src 'self'";
        let settings = settings_with_response_headers(&[
            ("content-security-policy", operator_policy),
            ("x-content-type-options", "sniff"),
        ]);
        let mut response = response_builder()
            .header(header::CONTENT_SECURITY_POLICY, "img-src https:")
            .body(edgezero_core::body::Body::empty())
            .expect("should build response");

        apply_response_headers_with_cache_privacy(&settings, &mut response);
        enforce_terminal_response_invariants(&mut response);

        assert_eq!(
            isolation_header_values(&response, &header::CONTENT_SECURITY_POLICY),
            [operator_policy],
            "should let the operator policy replace the origin policy as before"
        );
        assert_eq!(
            isolation_header_values(&response, &header::X_CONTENT_TYPE_OPTIONS),
            ["sniff"],
            "should apply the operator value as before"
        );
    }

    fn settings_with_response_headers(headers: &[(&str, &str)]) -> Settings {
        let mut s = Settings::from_toml(
            r#"
                [[handlers]]
                path = "^/_ts/admin"
                username = "admin"
                password = "admin-pass"

                [publisher]
                domain = "test-publisher.example.com"
                cookie_domain = ".test-publisher.example.com"
                origin_url = "https://origin.test-publisher.example.com"
                proxy_secret = "unit-test-proxy-secret"

                [ec]
                passphrase = "test-secret-key-32-bytes-minimum"
            "#,
        )
        .expect("should load test settings");
        s.response_headers = headers
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        s
    }

    #[test]
    fn synthesized_html_is_forced_no_store_without_validators_or_edge_headers() {
        let mut response = response_builder()
            .header(header::CACHE_CONTROL, "private, max-age=600")
            .header(header::ETAG, "\"origin\"")
            .header(header::LAST_MODIFIED, "Wed, 21 Oct 2015 07:28:00 GMT")
            .header("surrogate-control", "max-age=600")
            .header("fastly-surrogate-control", "max-age=600")
            .header("cdn-cache-control", "max-age=600")
            .header("cloudflare-cdn-cache-control", "max-age=600")
            .body(edgezero_core::body::Body::empty())
            .expect("should build response");

        enforce_synthesized_html_cache_privacy(&mut response);

        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "no-store, private",
            "synthesized HTML should always be non-storable"
        );
        assert!(
            response
                .extensions()
                .get::<TerminalPrivateResponse>()
                .is_some(),
            "should mark synthesized HTML for terminal privacy re-enforcement"
        );
        for header_name in [header::ETAG.as_str(), header::LAST_MODIFIED.as_str()]
            .into_iter()
            .chain(EDGE_CACHE_HEADER_NAMES.iter().copied())
        {
            assert!(
                !response.headers().contains_key(header_name),
                "synthesized HTML should remove {header_name}"
            );
        }
    }

    #[test]
    fn identifies_cache_control_that_forbids_shared_storage() {
        for (cache_control, expected) in [
            ("public, max-age=60", false),
            ("no-cache", false),
            ("public, x=notprivate", false),
            ("public, x=\"private, no-store\"", false),
            (r#"public, x="private\", no-store", max-age=60"#, false),
            (r#"public, x="private\\", no-store"#, true),
            ("Private=\"set-cookie\", max-age=60", false),
            ("private=\"X-Reader-Hint, no-store\", max-age=60", false),
            ("Private, max-age=60", true),
            ("No-Store", true),
        ] {
            let response = response_builder()
                .header(header::CACHE_CONTROL, cache_control)
                .body(edgezero_core::body::Body::empty())
                .expect("should build response");

            assert_eq!(
                cache_control_forbids_shared_storage(response.headers()),
                expected,
                "should classify {cache_control} shared-storage policy"
            );
        }
    }

    #[test]
    fn cookie_responses_preserve_real_privacy_and_remove_shared_caching() {
        enum EntryPoint {
            SetCookiePrivacy,
            OperatorHeaders(&'static [(&'static str, &'static str)]),
        }
        struct Case {
            name: &'static str,
            origin_cache_control: Option<&'static str>,
            generated_inactive_policy: bool,
            entry_point: EntryPoint,
            expected_cache_control: &'static str,
            expected_cookie: &'static str,
        }
        let cases = [
            Case {
                name: "generated inactive policy",
                origin_cache_control: None,
                generated_inactive_policy: true,
                entry_point: EntryPoint::SetCookiePrivacy,
                expected_cache_control: "private, max-age=0",
                expected_cookie: "id=abc",
            },
            Case {
                name: "origin private policy",
                origin_cache_control: Some("private, max-age=60"),
                generated_inactive_policy: false,
                entry_point: EntryPoint::SetCookiePrivacy,
                expected_cache_control: "private, max-age=60",
                expected_cookie: "id=abc",
            },
            Case {
                name: "operator public policy with origin cookie",
                origin_cache_control: None,
                generated_inactive_policy: false,
                entry_point: EntryPoint::OperatorHeaders(&[(
                    "cache-control",
                    "public, max-age=600",
                )]),
                expected_cache_control: "private, max-age=0",
                expected_cookie: "id=abc",
            },
            // Operator headers that add Set-Cookie plus shared-cache directives to
            // a cookieless response must be re-downgraded after they are applied.
            Case {
                name: "operator adds cookie and shared caching",
                origin_cache_control: None,
                generated_inactive_policy: false,
                entry_point: EntryPoint::OperatorHeaders(&[
                    ("set-cookie", "operator=abc"),
                    ("cache-control", "public, max-age=600"),
                    ("surrogate-control", "max-age=600"),
                    ("cdn-cache-control", "max-age=600"),
                    ("cloudflare-cdn-cache-control", "max-age=600"),
                ]),
                expected_cache_control: "private, max-age=0",
                expected_cookie: "operator=abc",
            },
            Case {
                name: "pseudo directives",
                origin_cache_control: Some("public, max-age=600, no-storey, not-private"),
                generated_inactive_policy: false,
                entry_point: EntryPoint::OperatorHeaders(&[]),
                expected_cache_control: "private, max-age=0",
                expected_cookie: "id=abc",
            },
            Case {
                name: "quoted extension",
                origin_cache_control: Some(r#"public, max-age=600, ext="a,no-store,b""#),
                generated_inactive_policy: false,
                entry_point: EntryPoint::OperatorHeaders(&[]),
                expected_cache_control: "private, max-age=0",
                expected_cookie: "id=abc",
            },
        ];
        for case in cases {
            let label = case.name;
            let operator_adds_cookie = matches!(
                case.entry_point,
                EntryPoint::OperatorHeaders(headers)
                    if headers.iter().any(|(name, _)| *name == "set-cookie")
            );
            let mut builder = response_builder();
            if let Some(policy) = case.origin_cache_control {
                builder = builder.header(header::CACHE_CONTROL, policy);
            }
            if !operator_adds_cookie {
                for name in EDGE_CACHE_HEADER_NAMES {
                    builder = builder.header(*name, "max-age=600");
                }
            }
            let mut response = builder
                .body(edgezero_core::body::Body::empty())
                .expect("should build response");
            if case.generated_inactive_policy {
                apply_inactive_ad_stack_browser_cache_policy(&mut response);
            }
            if !operator_adds_cookie {
                response
                    .headers_mut()
                    .insert(header::SET_COOKIE, HeaderValue::from_static("id=abc"));
            }
            match case.entry_point {
                EntryPoint::SetCookiePrivacy => enforce_set_cookie_cache_privacy(&mut response),
                EntryPoint::OperatorHeaders(headers) => {
                    apply_response_headers_with_cache_privacy(
                        &settings_with_response_headers(headers),
                        &mut response,
                    );
                }
            }

            assert_eq!(
                response
                    .headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some(case.expected_cache_control),
                "{label}: should preserve the effective private policy"
            );
            for name in EDGE_CACHE_HEADER_NAMES {
                assert!(
                    !response.headers().contains_key(*name),
                    "{label}: should remove {name}"
                );
            }
            assert_eq!(
                response
                    .headers()
                    .get(header::SET_COOKIE)
                    .and_then(|v| v.to_str().ok()),
                Some(case.expected_cookie),
                "{label}: should preserve the originating cookie"
            );
        }
    }

    #[test]
    fn preserves_field_qualified_private_against_operator_cache_headers_without_cookie() {
        let mut settings = settings_with_response_headers(&[
            ("cache-control", "public, max-age=3600"),
            ("x-operator", "present"),
        ]);
        for name in EDGE_CACHE_HEADER_NAMES {
            settings
                .response_headers
                .insert((*name).to_string(), "max-age=3600".to_string());
        }
        let origin_policy = "max-age=600, private=\"X-Reader-Hint\"";
        let mut response = response_builder()
            .header(header::CACHE_CONTROL, origin_policy)
            .header("x-reader-hint", "reader-specific")
            .header(header::ETAG, "\"origin\"")
            .header("surrogate-control", "max-age=600")
            .body(edgezero_core::body::Body::empty())
            .expect("should build cookieless origin response");

        for _ in 0..2 {
            apply_response_headers_with_cache_privacy(&settings, &mut response);

            assert_eq!(
                response.headers()[header::CACHE_CONTROL],
                origin_policy,
                "should preserve the origin's field-level privacy across operator passes"
            );
            for name in EDGE_CACHE_HEADER_NAMES {
                assert!(
                    !response.headers().contains_key(*name),
                    "should prevent shared-cache overrides through {name}"
                );
            }
            assert_eq!(
                response.headers()["x-reader-hint"],
                "reader-specific",
                "should retain the field protected by the origin policy"
            );
            assert_eq!(
                response.headers()[header::ETAG],
                "\"origin\"",
                "should retain origin revalidation metadata"
            );
            assert_eq!(
                response.headers()["x-operator"],
                "present",
                "should still apply unrelated operator headers"
            );
            assert!(
                !response.headers().contains_key(header::SET_COOKIE),
                "should exercise the cookieless operator guard"
            );
        }
    }

    #[test]
    fn preserves_private_no_store_against_operator_cache_headers_without_cookie() {
        let settings = settings_with_response_headers(&[
            ("cache-control", "public, max-age=600"),
            ("surrogate-control", "max-age=600"),
            ("fastly-surrogate-control", "max-age=600"),
            ("cdn-cache-control", "public, max-age=600"),
            ("cloudflare-cdn-cache-control", "public, max-age=600"),
        ]);
        let mut response = response_builder()
            .header(header::CACHE_CONTROL, "private, no-store")
            .body(edgezero_core::body::Body::empty())
            .expect("should build response");

        apply_response_headers_with_cache_privacy(&settings, &mut response);

        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "private, no-store",
            "operator cache headers must not weaken an existing private response"
        );
        for header_name in EDGE_CACHE_HEADER_NAMES {
            assert!(
                !response.headers().contains_key(*header_name),
                "operator headers must not restore shared caching through {header_name}"
            );
        }
    }

    #[test]
    fn strips_edge_headers_from_uncacheable_cookieless_response() {
        let settings = settings_with_response_headers(&[
            ("cdn-cache-control", "max-age=600"),
            ("cloudflare-cdn-cache-control", "max-age=600"),
        ]);
        let mut response = response_builder()
            .header(header::CACHE_CONTROL, "private, max-age=0")
            .header("surrogate-control", "max-age=600")
            .header("cdn-cache-control", "max-age=600")
            .header("cloudflare-cdn-cache-control", "max-age=600")
            .body(edgezero_core::body::Body::empty())
            .expect("should build response");

        apply_response_headers_with_cache_privacy(&settings, &mut response);

        assert!(
            !response.headers().contains_key("surrogate-control")
                && !response.headers().contains_key("cdn-cache-control")
                && !response
                    .headers()
                    .contains_key("cloudflare-cdn-cache-control"),
            "uncacheable responses must not retain or receive edge-cache headers"
        );
    }

    #[test]
    fn final_uncacheable_guard_strips_edge_headers_without_a_cookie() {
        let mut response = response_builder()
            .header(header::CACHE_CONTROL, "no-store")
            .header("surrogate-control", "max-age=600")
            .header("cdn-cache-control", "max-age=600")
            .header("cloudflare-cdn-cache-control", "max-age=600")
            .body(edgezero_core::body::Body::empty())
            .expect("should build response");

        enforce_uncacheable_cache_privacy(&mut response);

        assert_eq!(
            response
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|value| value.to_str().ok()),
            Some("no-store"),
            "final guard should preserve the uncacheable directive"
        );
        assert!(
            EDGE_CACHE_HEADER_NAMES
                .iter()
                .all(|name| !response.headers().contains_key(*name)),
            "final guard should remove every edge-cache header"
        );
    }

    #[test]
    fn terminal_private_stamp_removes_every_cache_and_validator_header() {
        let mut response = response_builder()
            .header(header::CACHE_CONTROL, "public, s-maxage=600")
            .header(header::ETAG, "\"origin\"")
            .header(header::LAST_MODIFIED, "Wed, 12 Aug 2026 00:00:00 GMT")
            .header(header::EXPIRES, "Wed, 12 Aug 2026 01:00:00 GMT")
            .header(header::AGE, "30")
            .header("surrogate-control", "max-age=600")
            .header("cdn-cache-control", "public, max-age=600")
            .body(edgezero_core::body::Body::empty())
            .expect("should build response");

        enforce_private_no_store(&mut response);

        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "no-store, private"
        );
        for name in [
            header::ETAG.as_str(),
            header::LAST_MODIFIED.as_str(),
            header::EXPIRES.as_str(),
            header::AGE.as_str(),
        ]
        .into_iter()
        .chain(EDGE_CACHE_HEADER_NAMES.iter().copied())
        {
            assert!(
                !response.headers().contains_key(name),
                "terminal private stamp must strip {name}"
            );
        }
    }

    #[test]
    fn applies_operator_headers_on_cookieless_response() {
        let settings = settings_with_response_headers(&[("x-operator", "value")]);
        let mut response = response_builder()
            .body(edgezero_core::body::Body::empty())
            .expect("should build response");

        apply_response_headers_with_cache_privacy(&settings, &mut response);

        assert_eq!(
            response
                .headers()
                .get("x-operator")
                .and_then(|v| v.to_str().ok()),
            Some("value"),
            "operator headers should still apply to cacheable responses"
        );
    }

    #[test]
    fn skips_operator_framing_and_hop_by_hop_entries_and_warns_once_each() {
        let forbidden = [
            "Trailer",
            "Content-Length",
            "Connection",
            "Keep-Alive",
            "TE",
            "Transfer-Encoding",
            "Upgrade",
            "Proxy-Connection",
            "Proxy-Authenticate",
            "Proxy-Authorization",
            "HTTP2-Settings",
        ];
        let mut entries: Vec<(&str, &str)> = forbidden
            .iter()
            .map(|name| (*name, "example-value"))
            .collect();
        entries.push(("x-example", "example-value"));
        entries.push(("x example", "example-value"));
        entries.push(("x-invalid-value", "example\nvalue"));
        let settings = settings_with_response_headers(&entries);
        let mut response = response_builder()
            .body(edgezero_core::body::Body::empty())
            .expect("should build response");
        let capture = LogCapture::start();

        apply_response_headers_with_cache_privacy(&settings, &mut response);
        let applying = capture.take_all();
        warn_skipped_operator_response_headers(&settings);
        let warnings = capture.take_warnings();

        assert!(
            applying.is_empty(),
            "should skip the entries without logging while applying them"
        );
        for name in forbidden {
            assert!(
                !response.headers().contains_key(name),
                "should skip the operator {name} entry"
            );
            assert_eq!(
                warnings
                    .iter()
                    .filter(|warning| warning.message.contains(&format!("`{name}`")))
                    .count(),
                1,
                "should warn once that the operator {name} entry is skipped"
            );
        }
        assert!(
            !response.headers().contains_key("x-invalid-value"),
            "should skip the operator entry with an invalid value"
        );
        for message in [
            "Skipping invalid configured response header name x example",
            "Skipping invalid configured response header value for x-invalid-value",
        ] {
            assert!(
                warnings.iter().any(|warning| warning.message == message),
                "should warn `{message}`"
            );
        }
        assert_eq!(
            warnings.len(),
            forbidden.len() + 2,
            "should warn about the skipped entries only"
        );
        assert_eq!(
            response
                .headers()
                .get("x-example")
                .and_then(|value| value.to_str().ok()),
            Some("example-value"),
            "should still apply the other operator entries"
        );
    }
}
