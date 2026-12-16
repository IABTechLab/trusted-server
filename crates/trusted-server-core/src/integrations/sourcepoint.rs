//! Sourcepoint integration for first-party CMP (Consent Management Platform) delivery.
//!
//! Proxies Sourcepoint's CDN (`cdn.privacy-mgmt.com`) through Trusted Server so
//! the browser loads consent management assets from first-party paths.
//!
//! ## Rewriting layers
//!
//! | Layer | Mechanism | What it catches |
//! |-------|-----------|-----------------|
//! | HTML attributes | `IntegrationAttributeRewriter` | Static `<script src>` / `<link href>` tags |
//! | JS response bodies | `rewrite_script_content` | Webpack chunk paths + hardcoded CDN URLs |
//! | HTML response bodies | `rewrite_html_content` | Root-absolute `src`/`href` in proxied iframe documents |
//! | Runtime config | `IntegrationHeadInjector` | `window._sp_` assignments from Next.js chunks |
//! | Dynamic DOM | TS script guard (`script_guard.ts`) | Script/link elements inserted after page load |
//!
//! ## Endpoints
//!
//! | Method | Path | Upstream |
//! |--------|------|----------|
//! | `GET/POST/HEAD/OPTIONS` | `/integrations/sourcepoint/cdn/*` | `cdn.privacy-mgmt.com` |
//!
//! ## Static assets and dynamic calls
//!
//! Static assets (`/unified/*` and known bundle, style, image and font file
//! types) use the platform cache. Every other path is a dynamic call: it skips
//! the platform cache, its response is `no-store, private`, and it carries
//! Sourcepoint's `geoOverride` query parameter with the reader's location,
//! because Sourcepoint otherwise locates the edge POP that connects to it.

use std::net::IpAddr;
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use edgezero_core::body::Body as EdgeBody;
use edgezero_core::error::EdgeError;
use edgezero_core::outbound::OutboundCachePolicy;
use error_stack::{Report, ResultExt};
use http::header::{self, HeaderMap, HeaderValue};
use http::{Method, Request, Response, StatusCode};
use regex::Regex;
use serde::Deserialize;
use url::Url;
use validator::{Validate, ValidationError};

use crate::error::TrustedServerError;
use crate::http_util::read_request_body;
use crate::integrations::{
    AttributeRewriteAction, INTEGRATION_MAX_BODY_BYTES, IntegrationAttributeContext,
    IntegrationAttributeRewriter, IntegrationEndpoint, IntegrationHeadInjector,
    IntegrationHtmlContext, IntegrationProxy, IntegrationRegistration,
};
use crate::outbound::{
    OutboundRequestSource, STREAMED_TIMEOUT, outbound_error, outbound_request, streamed,
};
use crate::platform::{GeoCodeError, GeoInfo, RuntimeServices};
use crate::response_privacy::enforce_terminal_private_cache_privacy;
use crate::settings::{IntegrationConfig, Settings};

pub(crate) const SOURCEPOINT_INTEGRATION_ID: &str = "sourcepoint";
const SOURCEPOINT_CDN_HOST: &str = "cdn.privacy-mgmt.com";
const SOURCEPOINT_CDN_PREFIX: &str = "/integrations/sourcepoint/cdn";
const SOURCEPOINT_SITE_DATA_PATH: &str = "/mms/v2/get_site_data";
const UPSTREAM_REQUEST_FAILED: &str = "Sourcepoint upstream request failed";

/// Query parameter Sourcepoint's API reads as the reader's `CC-RR` location.
///
/// The wrapper sends it when the page URL carries `_sp_geo_override`; without
/// it, Sourcepoint locates the connecting IP, which for proxied requests is the
/// edge POP rather than the reader.
const GEO_OVERRIDE_PARAM: &str = "geoOverride";

/// Region placeholder Sourcepoint accepts for country-level targeting.
const UNKNOWN_REGION: &str = "XX";

/// Region values that name no real subdivision: [`UNKNOWN_REGION`], and `AOL`,
/// which Fastly's geolocation data gives for AOL dial-up addresses.
const PLACEHOLDER_REGIONS: &[&str] = &[UNKNOWN_REGION, "AOL"];

/// File extensions of shareable static CDN assets, compared ignoring ASCII case.
const STATIC_ASSET_EXTENSIONS: &[&str] = &[
    "js", "mjs", "css", "png", "jpg", "jpeg", "gif", "svg", "webp", "ico", "woff", "woff2", "ttf",
];

/// Maximum input body size (5 MiB) collected for JavaScript or HTML rewriting.
/// Declared larger bodies pass through without collection. Bodies that exceed
/// this limit during collection return an integration error (502).
const MAX_REWRITE_BODY_SIZE: u64 = 5 * 1024 * 1024;

/// Sourcepoint cookie names that are safe to round-trip to the upstream CDN.
///
/// This intentionally excludes unrelated publisher cookies to avoid leaking
/// first-party application state to Sourcepoint. A custom `authCookie` name
/// can be added via [`SourcepointConfig::auth_cookie_name`].
const SOURCEPOINT_COOKIE_ALLOWLIST: &[&str] = &[
    "consentUUID",
    "euconsent-v2",
    "dnsDisplayed",
    "ccpaApplies",
    "signedLspa",
    "_sp_su",
    "consentDate",
    "usnatUUID",
    "consentDateUsnat",
    "globalcmpUUID",
    "consentDateGlobalcmp",
];

/// Matches quoted references to `cdn.privacy-mgmt.com` URLs in script content.
///
/// Pattern breakdown:
/// - `(['"])` — opening quote
/// - `(https?:)?` — optional protocol
/// - `(//)?` — optional protocol-relative slashes
/// - `cdn\.privacy-mgmt\.com` — literal CDN hostname
/// - `(/[^'"]*)?` — optional path (everything until closing quote)
/// - `(['"])` — closing quote
///
/// Handles all common URL styles:
/// - `"https://cdn.privacy-mgmt.com/consent/tcfv2"`
/// - `"//cdn.privacy-mgmt.com/mms/v2"`
/// - `"cdn.privacy-mgmt.com"` (bare domain)
///
/// **Note:** The `regex` crate does not support backreferences, so the opening
/// and closing quote groups (`['"]`) are independent character classes rather
/// than a matched pair.  In practice Sourcepoint's minified JS always uses
/// matching quotes, so this is not a concern for real-world content.
static SP_CDN_URL_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(['"])(https?:)?(//)?cdn\.privacy-mgmt\.com(/[^'"]*)?(['"])"#)
        .expect("Sourcepoint CDN URL regex should compile")
});

/// Matches the webpack chunk loading pattern where the script resolves its
/// own origin from `document.currentScript` and appends `/unified/…`.
///
/// The Sourcepoint wrapper builds its public path as:
/// ```js
/// t.origin + "/unified/4.40.1/"
/// // or single-quoted:
/// t.origin + '/unified/4.40.1/'
/// ```
/// We rewrite this so chunks load through the first-party prefix:
/// ```js
/// t.origin + "/integrations/sourcepoint/cdn/unified/4.40.1/"
/// ```
static SP_ORIGIN_UNIFIED_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\.origin\s*\+\s*(['"])/unified/"#)
        .expect("Sourcepoint origin+unified regex should compile")
});

/// Matches a root-absolute `src`/`href` attribute value in a proxied HTML
/// document (e.g. the privacy-manager iframe `us_pm/index.html`).
///
/// These iframe documents reference their assets relative to the CDN root:
/// ```html
/// <script src="/PrivacyManagerUS.89867.js"></script>
/// <link href="/PrivacyManagerUS.b9d1f.css" rel="stylesheet">
/// ```
/// On `cdn.privacy-mgmt.com` that resolves to the CDN; served first-party
/// through Trusted Server the iframe origin is the publisher, so
/// `/PrivacyManagerUS.<hash>.js` resolves to the publisher root and 404s —
/// leaving the consent UI unable to render. We prefix these with the CDN proxy
/// path so they load through `/integrations/sourcepoint/cdn/…`.
///
/// Group 1 is the attribute up to the opening quote and leading slash; group 2
/// is the rest of the path. The `[^/"]` after the leading slash excludes
/// protocol-relative `//host` URLs (and absolute `https://…` never starts with
/// `/`), so only root-absolute paths are rewritten.
static SP_HTML_ROOT_ABSOLUTE_ASSET_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"((?:src|href)=")/([^/"][^"]*)""#)
        .expect("Sourcepoint HTML root-absolute asset regex should compile")
});

/// Matches the wrapper's inbound-message origin guard so it can also accept
/// same-origin messages.
///
/// The Sourcepoint wrapper validates messages from its message / privacy-manager
/// iframe with `e.origin === params.msgOrigin || e.origin === params.pmOrigin`,
/// where `msgOrigin` is `baseEndpoint` used verbatim. Under first-party proxying
/// `baseEndpoint` is a *path* (`/integrations/sourcepoint/cdn`), so `msgOrigin`
/// is `https://<publisher>/integrations/sourcepoint/cdn` — which never equals the
/// iframe's **bare** origin `https://<publisher>`. The guard therefore rejects
/// the iframe's `sp.showMessage` / choice messages: the wrapper locks scroll
/// (`html.sp-message-open`) but never shows the dialog or releases the lock,
/// leaving the page rendered-but-unscrollable.
///
/// When proxied first-party the message iframe is genuinely **same-origin**, so
/// we append `|| <event>.origin === location.origin` to the guard. This only
/// *additionally* trusts a same-origin frame — which already has full access to
/// the page — so it adds no attack surface; it teaches an origin check written
/// for a cross-origin CDN about first-party serving.
///
/// The match is anchored on the semantic close of the guard — either `.pmOrigin)`
/// (the combined `…msgOrigin || …pmOrigin)` form above) or a standalone
/// `.msgOrigin)` (the `wrapperMessagingWithoutDetection.js` shape, whose guard
/// compares only against the single `baseEndpoint`-derived `msgOrigin` value).
/// Both field names are Sourcepoint-specific, so the rewrite stays scoped to the
/// CMP's message handlers and leaves generic origin checks untouched. The
/// trailing `)` requirement means the `msgOrigin` operand inside the combined
/// form (followed by `||`, not `)`) is not matched a second time. Group 1 is the
/// (possibly minified) event identifier and group 2 the matched operand.
static SP_MESSAGE_ORIGIN_GUARD_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"([A-Za-z_$][\w$]*)\.origin===([A-Za-z_$][\w$.]*\.(?:pmOrigin|msgOrigin))\)"#)
        .expect("Sourcepoint message origin guard regex should compile")
});

/// Configuration for the Sourcepoint first-party proxy.
#[derive(Debug, Clone, Deserialize, Validate)]
#[serde(deny_unknown_fields)]
pub struct SourcepointConfig {
    /// Whether the integration is enabled.
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Whether Sourcepoint URLs should be rewritten in HTML.
    #[serde(default = "default_rewrite_sdk")]
    pub rewrite_sdk: bool,
    /// Base URL for Sourcepoint CDN assets and API calls.
    #[serde(default = "default_cdn_origin")]
    #[validate(custom(function = "validate_cdn_origin"))]
    pub cdn_origin: String,
    /// Optional custom Sourcepoint auth cookie name to forward upstream.
    ///
    /// Sourcepoint's standard cookie set is allowlisted automatically.
    /// Configure this only when the CMP uses a custom `authCookie` name and
    /// that cookie must round-trip through the first-party proxy.
    #[validate(custom(function = "validate_auth_cookie_name"))]
    pub auth_cookie_name: Option<String>,
    /// Cache TTL for Sourcepoint static responses in seconds.
    #[serde(default = "default_cache_ttl")]
    #[validate(range(min = 60, max = 86400))]
    pub cache_ttl_seconds: u32,
}

impl IntegrationConfig for SourcepointConfig {
    fn is_enabled(&self) -> bool {
        self.enabled
    }
}

fn default_enabled() -> bool {
    false
}

fn default_rewrite_sdk() -> bool {
    true
}

fn default_cdn_origin() -> String {
    format!("https://{SOURCEPOINT_CDN_HOST}")
}

fn default_cache_ttl() -> u32 {
    3600
}

/// Validates that `cdn_origin` is a syntactically valid HTTP(S) URL pointing
/// to exactly `cdn.privacy-mgmt.com`, preventing SSRF via arbitrary origins.
///
/// The host is pinned to `cdn.privacy-mgmt.com` (not `*.privacy-mgmt.com`)
/// because all four rewriting layers (HTML attributes, JS body regex, runtime
/// config trap, client-side DOM guard) hardcode this host.  Allowing a
/// different subdomain would create a config/rewriter mismatch where the
/// proxy works but rewriting silently does nothing.
fn validate_cdn_origin(value: &str) -> Result<(), ValidationError> {
    let url = Url::parse(value).map_err(|_| {
        let mut err = ValidationError::new("invalid_url");
        err.message = Some("cdn_origin must be a valid URL".into());
        err
    })?;

    if !matches!(url.scheme(), "http" | "https") {
        let mut err = ValidationError::new("invalid_scheme");
        err.message = Some("cdn_origin scheme must be http or https".into());
        return Err(err);
    }

    let host = url.host_str().unwrap_or_default();
    if host != SOURCEPOINT_CDN_HOST {
        let mut err = ValidationError::new("disallowed_host");
        err.message = Some(format!("cdn_origin host must be {SOURCEPOINT_CDN_HOST}").into());
        return Err(err);
    }

    let path = url.path();
    if !matches!(path, "" | "/") {
        let mut err = ValidationError::new("disallowed_path");
        err.message = Some("cdn_origin must not include a path".into());
        return Err(err);
    }

    if url.query().is_some() {
        let mut err = ValidationError::new("disallowed_query");
        err.message = Some("cdn_origin must not include a query string".into());
        return Err(err);
    }

    if url.fragment().is_some() {
        let mut err = ValidationError::new("disallowed_fragment");
        err.message = Some("cdn_origin must not include a fragment".into());
        return Err(err);
    }

    Ok(())
}

fn validate_auth_cookie_name(value: &str) -> Result<(), ValidationError> {
    if value.is_empty() || value.trim() != value {
        let mut err = ValidationError::new("invalid_auth_cookie_name");
        err.message =
            Some("auth_cookie_name must be non-empty with no surrounding whitespace".into());
        return Err(err);
    }

    if value.len() > 64 {
        let mut err = ValidationError::new("invalid_auth_cookie_name");
        err.message = Some("auth_cookie_name must be at most 64 characters".into());
        return Err(err);
    }

    if !value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        let mut err = ValidationError::new("invalid_auth_cookie_name");
        err.message = Some("auth_cookie_name may contain only A-Z, a-z, 0-9, '_' and '-'".into());
        return Err(err);
    }

    if [
        "domain", "path", "secure", "httponly", "samesite", "max-age", "expires",
    ]
    .iter()
    .any(|reserved| value.eq_ignore_ascii_case(reserved))
    {
        let mut err = ValidationError::new("invalid_auth_cookie_name");
        err.message = Some("auth_cookie_name must not be a reserved cookie attribute name".into());
        return Err(err);
    }

    Ok(())
}

/// Document-state marker: this deployment can reconcile consent snapshots.
///
/// Seeded by the HTML processor when the adapter supplied an EC identity graph,
/// so the browser module posts to `/_ts/consent` only where the endpoint can
/// answer `204`. Cookie mirroring does not depend on it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ConsentSyncAvailable;

struct SourcepointIntegration {
    config: Arc<SourcepointConfig>,
}

impl SourcepointIntegration {
    fn new(config: Arc<SourcepointConfig>) -> Arc<Self> {
        Arc::new(Self { config })
    }

    fn error(message: impl Into<String>) -> TrustedServerError {
        TrustedServerError::Integration {
            integration: SOURCEPOINT_INTEGRATION_ID.to_string(),
            message: message.into(),
        }
    }

    /// Maps a failed upstream exchange to a Sourcepoint 502 that carries
    /// `error` opaquely, through [`outbound_error`].
    fn upstream_error(error: EdgeError, message: &str) -> Report<TrustedServerError> {
        outbound_error(error, Self::error(message), OutboundRequestSource::Internal)
    }

    fn strip_cdn_prefix(path: &str) -> Option<&str> {
        path.strip_prefix(SOURCEPOINT_CDN_PREFIX)
            .map(|target_path| {
                if target_path.is_empty() {
                    "/"
                } else {
                    target_path
                }
            })
    }

    /// Builds the upstream URL from the incoming path and query.
    ///
    /// The URL library resolves `.` and `..` segments, percent-encoded ones
    /// included, so [`Url::path`] of the result is the path Sourcepoint
    /// receives and can differ from `target_path`.
    fn build_target_url(
        &self,
        target_path: &str,
        query: Option<&str>,
    ) -> Result<Url, Report<TrustedServerError>> {
        let mut target = Url::parse(&self.config.cdn_origin)
            .change_context(Self::error("Invalid Sourcepoint CDN origin URL"))?;
        target.set_path(target_path);
        target.set_query(query);
        Ok(target)
    }

    fn build_first_party_url(&self, source_url: &str) -> Option<String> {
        let parsed = parse_sourcepoint_url(source_url)?;
        if parsed.host_str()? != SOURCEPOINT_CDN_HOST {
            return None;
        }

        let path = parsed.path();
        let query = parsed
            .query()
            .map(|value| format!("?{value}"))
            .unwrap_or_default();

        // Root-relative so the browser resolves it against the page host.
        // Note: a page-level `<base href>` participates in this resolution, so
        // on pages that set an external base URL these resolve against that base
        // rather than the address-bar origin — an accepted tradeoff, matching
        // GTM/Didomi/Testlight which are also relative.
        Some(format!("{SOURCEPOINT_CDN_PREFIX}{path}{query}"))
    }

    fn copy_headers(
        &self,
        client_ip: Option<IpAddr>,
        original_req: &Request<EdgeBody>,
        proxy_headers: &mut HeaderMap,
    ) -> bool {
        if let Some(client_ip) = client_ip
            && let Ok(val) = HeaderValue::from_str(&client_ip.to_string())
        {
            proxy_headers.insert("x-forwarded-for", val);
        }

        // Accept-Encoding is deliberately omitted here and handled in the
        // caller: paths that need script rewriting request `identity` encoding
        // so the body can be safely read as UTF-8, while other paths forward
        // the client's original encoding.
        // Authorization is intentionally omitted — forwarding the
        // publisher's bearer token to a third-party CDN would be a
        // credential-leak risk.
        for header_name in [
            header::ACCEPT,
            header::ACCEPT_LANGUAGE,
            header::USER_AGENT,
            header::REFERER,
            header::ORIGIN,
            header::HeaderName::from_static("access-control-request-method"),
            header::HeaderName::from_static("access-control-request-headers"),
        ] {
            if let Some(value) = original_req.headers().get(&header_name) {
                proxy_headers.insert(header_name, value.clone());
            }
        }

        if let Some(filtered_cookie_header) = self.filtered_sourcepoint_cookie_header(original_req)
        {
            if let Ok(val) = HeaderValue::from_str(&filtered_cookie_header) {
                proxy_headers.insert(header::COOKIE, val);
            }
            return true;
        }

        false
    }

    fn filtered_sourcepoint_cookie_header(
        &self,
        original_req: &Request<EdgeBody>,
    ) -> Option<String> {
        let cookie_header = original_req.headers().get(header::COOKIE)?;
        let cookie_header = match cookie_header.to_str() {
            Ok(value) => value,
            Err(_) => {
                log::warn!(
                    "Sourcepoint: request Cookie header is not valid UTF-8, skipping upstream cookie forwarding"
                );
                return None;
            }
        };

        let filtered = cookie_header
            .split(';')
            .map(str::trim)
            .filter(|pair| !pair.is_empty())
            .filter(|pair| {
                let name = pair.split('=').next().unwrap_or_default().trim();
                self.should_forward_sourcepoint_cookie(name)
            })
            .collect::<Vec<_>>()
            .join("; ");

        if filtered.is_empty() {
            None
        } else {
            Some(filtered)
        }
    }

    fn should_forward_sourcepoint_cookie(&self, cookie_name: &str) -> bool {
        SOURCEPOINT_COOKIE_ALLOWLIST.contains(&cookie_name)
            || self.config.auth_cookie_name.as_deref() == Some(cookie_name)
    }

    fn response_sets_cookie(response: &Response<EdgeBody>) -> bool {
        response.headers().contains_key(header::SET_COOKIE)
    }

    fn apply_cookie_safety(response: &mut Response<EdgeBody>) -> bool {
        if Self::response_sets_cookie(response) {
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-store"),
            );
            return true;
        }

        false
    }

    fn apply_cache_headers(&self, response: &mut Response<EdgeBody>, forwarded_cookies: bool) {
        if Self::apply_cookie_safety(response) {
            return;
        }

        if response.headers().get(header::CACHE_CONTROL).is_none() && response.status().is_success()
        {
            let val = if forwarded_cookies {
                HeaderValue::from_static("private, max-age=0")
            } else {
                HeaderValue::from_str(&format!(
                    "public, max-age={}",
                    self.config.cache_ttl_seconds
                ))
                .unwrap_or(HeaderValue::from_static("public"))
            };
            response.headers_mut().insert(header::CACHE_CONTROL, val);
        }
    }

    /// Rewrites a redirect `Location` header that points to the Sourcepoint CDN
    /// so the browser follows the redirect through the first-party proxy.
    ///
    /// Handles absolute (`https://cdn.privacy-mgmt.com/…`), protocol-relative
    /// (`//cdn.privacy-mgmt.com/…`), and relative locations. Returns `None`
    /// when the location does not reference the CDN host.
    fn rewrite_redirect_location(location: &str, target_url: &str) -> Option<String> {
        // Resolve against the target URL to handle both absolute and
        // protocol-relative Location values.
        let base = Url::parse(target_url).ok()?;
        let resolved = base.join(location).ok()?;

        if resolved.host_str() != Some(SOURCEPOINT_CDN_HOST) {
            return None;
        }

        let query = resolved
            .query()
            .map(|q| format!("?{q}"))
            .unwrap_or_default();
        let fragment = resolved
            .fragment()
            .map(|fragment| format!("#{fragment}"))
            .unwrap_or_default();
        Some(format!(
            "{}{}{}{}",
            SOURCEPOINT_CDN_PREFIX,
            resolved.path(),
            query,
            fragment
        ))
    }

    /// Rewrite Sourcepoint CDN URLs inside JavaScript response bodies so that
    /// dynamically loaded chunks and API calls route through the first-party
    /// proxy instead of hitting `cdn.privacy-mgmt.com` directly.
    ///
    /// Two patterns are rewritten:
    ///
    /// 1. **Quoted CDN URL references** — e.g. `"https://cdn.privacy-mgmt.com"`
    ///    becomes `"/integrations/sourcepoint/cdn"`, turning absolute third-party
    ///    URLs into root-relative first-party paths.
    ///
    /// 2. **Webpack `origin + "/unified/"` chunk loader** — the Sourcepoint
    ///    wrapper resolves `document.currentScript.src` and appends
    ///    `"/unified/…"`. We insert the CDN prefix so chunks load from
    ///    `/integrations/sourcepoint/cdn/unified/…`.
    ///
    /// 3. **Inbound-message origin guard** — the wrapper rejects its own message
    ///    iframe's postMessages because the configured origin is a first-party
    ///    path, not an origin. We let the guard also accept same-origin messages
    ///    so the consent dialog can show and release the scroll lock (see
    ///    [`SP_MESSAGE_ORIGIN_GUARD_PATTERN`]).
    fn rewrite_script_content(content: &str) -> String {
        // Step 1: rewrite quoted cdn.privacy-mgmt.com URLs to root-relative paths.
        let after_cdn = SP_CDN_URL_PATTERN
            .replace_all(content, |caps: &regex::Captures| {
                let open_quote = &caps[1];
                let path = caps.get(4).map_or("", |m| m.as_str());
                let close_quote = &caps[5];
                format!(
                    "{}{}{}{close_quote}",
                    open_quote, SOURCEPOINT_CDN_PREFIX, path
                )
            })
            .into_owned();

        // Step 2: rewrite origin+"/unified/" to origin+"/integrations/sourcepoint/cdn/unified/".
        let after_unified = SP_ORIGIN_UNIFIED_PATTERN
            .replace_all(&after_cdn, |caps: &regex::Captures| {
                let quote = &caps[1];
                format!(".origin+{quote}{SOURCEPOINT_CDN_PREFIX}/unified/")
            })
            .into_owned();

        // Step 3: let the wrapper's message-origin guard also accept same-origin
        // messages (the message iframe is same-origin when proxied first-party).
        SP_MESSAGE_ORIGIN_GUARD_PATTERN
            .replace_all(&after_unified, |caps: &regex::Captures| {
                let event = &caps[1];
                let pm_operand = &caps[2];
                format!("{event}.origin==={pm_operand}||{event}.origin===location.origin)")
            })
            .into_owned()
    }

    /// Rewrites root-absolute `src`/`href` asset references in a proxied HTML
    /// document to the first-party CDN prefix.
    ///
    /// The privacy-manager iframe documents (e.g. `us_pm/index.html`) reference
    /// their scripts/styles as `"/PrivacyManagerUS.<hash>.js"` etc., which
    /// resolve to the publisher root (and 404) when the iframe is served
    /// first-party. Prefixing with `/integrations/sourcepoint/cdn` routes them
    /// back through the proxy. Protocol-relative (`//host`) and absolute
    /// (`https://…`) URLs are left untouched (see [`SP_HTML_ROOT_ABSOLUTE_ASSET_PATTERN`]).
    fn rewrite_html_content(content: &str) -> String {
        SP_HTML_ROOT_ABSOLUTE_ASSET_PATTERN
            .replace_all(content, |caps: &regex::Captures| {
                let attr_open = &caps[1];
                let path = &caps[2];
                format!(r#"{attr_open}{SOURCEPOINT_CDN_PREFIX}/{path}""#)
            })
            .into_owned()
    }

    /// Returns `true` for CDN paths that are likely HTML documents (the
    /// privacy-manager iframe pages), so the proxy requests uncompressed
    /// content and can rewrite their root-absolute asset references.
    fn is_likely_html_path(path: &str) -> bool {
        path.ends_with(".html")
    }

    /// Returns `true` when the response `Content-Type` is HTML.
    fn is_html_response(headers: &HeaderMap) -> bool {
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.contains("text/html"))
    }

    /// Returns `true` for CDN paths likely to return JavaScript.
    ///
    /// Used to decide whether to request uncompressed content from upstream so
    /// the body can be read and rewritten.  Paths that don't match still get
    /// the `is_javascript_response` check after the response arrives, so this
    /// is a conservative preflight — false negatives just mean we skip the
    /// `Accept-Encoding: identity` optimisation for that request.
    fn is_likely_javascript_path(path: &str) -> bool {
        Self::is_static_javascript_path(path) || path == SOURCEPOINT_SITE_DATA_PATH
    }

    /// Returns `true` for likely static bundles that take the fixed public TTL.
    fn is_static_javascript_path(path: &str) -> bool {
        path.ends_with(".js") || path.ends_with(".mjs") || path.starts_with("/unified/")
    }

    /// Returns `true` for a CDN path (proxy prefix stripped) whose answer can
    /// depend on the reader: API calls, iframe documents and any path that is
    /// not `/unified/*` or a known static asset type.
    ///
    /// Unknown paths are dynamic: serving a dynamic answer from a shared cache
    /// gives one reader's answer to others, while treating a static file as
    /// dynamic only costs a cache hit.
    fn is_dynamic_path(path: &str) -> bool {
        let file_name = path.rsplit('/').next().unwrap_or_default();
        let static_asset = file_name.rsplit_once('.').is_some_and(|(_, extension)| {
            STATIC_ASSET_EXTENSIONS
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        });
        !static_asset && !path.starts_with("/unified/")
    }

    /// Looks up the reader's `CC-RR` location for Sourcepoint, or `None` when
    /// no usable country is known.
    ///
    /// Without a location Sourcepoint falls back to the connecting IP, which
    /// is the edge POP's address. That is logged, and the request still goes
    /// through: failing it would keep the consent prompt from loading.
    fn reader_geo_override(services: &RuntimeServices) -> Option<String> {
        let error = match services.geo().lookup(services.client_info.client_ip) {
            Ok(Some(geo)) => match sourcepoint_geo_override(&geo) {
                Ok(geo_override) => return Some(geo_override),
                Err(error) => error,
            },
            Ok(None) => {
                log::warn!(
                    "Sourcepoint: reader geo unavailable, upstream decides from the connecting IP \
                     (reason=geo_unavailable)"
                );
                return None;
            }
            Err(_) => {
                log::warn!(
                    "Sourcepoint: reader geo unavailable, upstream decides from the connecting IP \
                     (reason=lookup_failed)"
                );
                return None;
            }
        };
        // A US reader without a region is routine where the platform supplies
        // no region, so it is not worth a warning on every request.
        match error {
            GeoCodeError::MissingRegion | GeoCodeError::InvalidRegion => log::debug!(
                "Sourcepoint: US reader region unavailable, upstream decides from the connecting \
                 IP (reason={})",
                error.reason()
            ),
            GeoCodeError::MissingCountry | GeoCodeError::InvalidCountry => log::warn!(
                "Sourcepoint: reader geo unavailable, upstream decides from the connecting IP \
                 (reason={})",
                error.reason()
            ),
        }
        None
    }

    /// Returns `true` when the response `Content-Type` looks like JavaScript.
    fn is_javascript_response(headers: &HeaderMap) -> bool {
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.contains("javascript") || ct.contains("ecmascript"))
    }

    fn remove_vary_accept_encoding(response: &mut Response<EdgeBody>) {
        let vary_owned = match response
            .headers()
            .get(header::VARY)
            .and_then(|v| v.to_str().ok())
        {
            Some(v) => v.to_string(),
            None => return,
        };

        if vary_owned.trim() == "*" {
            return;
        }

        let kept = vary_owned
            .split(',')
            .map(str::trim)
            .filter(|value| !value.eq_ignore_ascii_case("accept-encoding"))
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .collect::<Vec<_>>();

        if kept.is_empty() {
            response.headers_mut().remove(header::VARY);
        } else if let Ok(val) = HeaderValue::from_str(&kept.join(", ")) {
            response.headers_mut().insert(header::VARY, val);
        }
    }

    fn rewrite_javascript_response(
        &self,
        response: &mut Response<EdgeBody>,
        rewritten: String,
        target_path: &str,
        forwarded_cookies: bool,
    ) {
        self.finalize_rewritten_body(response, rewritten, "application/javascript; charset=utf-8");

        // JavaScript content type alone does not identify a static bundle.
        // Preserve upstream policy and cookie-aware defaults for other paths.
        if !Self::is_static_javascript_path(target_path) {
            self.apply_cache_headers(response, forwarded_cookies);
            return;
        }

        // Rewritten JavaScript bundles are static, versioned files (hashed chunk
        // names, `/unified/4.40.1/…` paths), so we apply a fixed public cache
        // policy regardless of what upstream sent. This intentionally diverges
        // from the passthrough path's `apply_cache_headers` (which only sets a
        // default when upstream omitted Cache-Control). Responses that set
        // cookies are kept private.
        if !Self::apply_cookie_safety(response)
            && let Ok(val) = HeaderValue::from_str(&format!(
                "public, max-age={}",
                self.config.cache_ttl_seconds
            ))
        {
            response.headers_mut().insert(header::CACHE_CONTROL, val);
        }
    }

    fn rewrite_html_response(
        &self,
        response: &mut Response<EdgeBody>,
        rewritten: String,
        forwarded_cookies: bool,
    ) {
        self.finalize_rewritten_body(response, rewritten, "text/html; charset=utf-8");

        // Rewritten HTML iframe documents (e.g. `us_pm/index.html`) are
        // unversioned, so — unlike the versioned JS bundles — we must not force a
        // long public cache. Defer to the shared `apply_cache_headers` path,
        // which preserves an upstream `Cache-Control` when present and otherwise
        // applies the cookie-aware default (private when cookies were forwarded).
        self.apply_cache_headers(response, forwarded_cookies);
    }

    /// Replaces a rewritten body and normalises the headers: drops the stale
    /// content encoding/length, clears `Vary: Accept-Encoding`, and sets
    /// `content_type`. Cache policy is applied by the caller, which differs for
    /// versioned JavaScript versus unversioned HTML responses.
    fn finalize_rewritten_body(
        &self,
        response: &mut Response<EdgeBody>,
        rewritten: String,
        content_type: &'static str,
    ) {
        response.headers_mut().remove(header::CONTENT_ENCODING);
        response.headers_mut().remove(header::CONTENT_LENGTH);
        Self::remove_vary_accept_encoding(response);
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));

        *response.body_mut() = EdgeBody::from(rewritten.into_bytes());
    }

    /// Sends the request to `target_url` and rewrites the response for the
    /// first-party proxy, applying the static-asset cache policy. The caller
    /// makes dynamic responses private.
    async fn forward(
        &self,
        services: &RuntimeServices,
        req: Request<EdgeBody>,
        target_path: &str,
        target_url: &str,
        cache_policy: OutboundCachePolicy,
    ) -> Result<Response<EdgeBody>, Report<TrustedServerError>> {
        let path = req.uri().path().to_string();
        let method = req.method().clone();

        // The upstream URL is not logged: it carries the reader's location and
        // the query, which can hold account, property and consent IDs.
        log::info!("Sourcepoint: proxying {method} {path}");

        let (req_parts, req_body) = req.into_parts();

        let request_body = if method == Method::POST {
            let bytes =
                read_request_body(&req_parts.headers, req_body, INTEGRATION_MAX_BODY_BYTES).await?;
            EdgeBody::from(bytes)
        } else {
            EdgeBody::empty()
        };

        let mut proxy_req = outbound_request(method.clone(), target_url)
            .map_err(|error| {
                outbound_error(
                    error,
                    Self::error("Failed to build Sourcepoint proxy request"),
                    OutboundRequestSource::Internal,
                )
            })?
            .body(request_body);

        let source_req = http::Request::from_parts(req_parts, EdgeBody::empty());
        let forwarded_cookies = self.copy_headers(
            services.client_info.client_ip,
            &source_req,
            proxy_req.headers_mut(),
        );

        // Request uncompressed content only for paths that are likely
        // JavaScript or HTML (the files we need to regex-rewrite).  All other CDN
        // responses (images, JSON API responses, CSS) keep the client's
        // original Accept-Encoding for efficiency.
        if self.config.rewrite_sdk
            && (Self::is_likely_javascript_path(target_path)
                || Self::is_likely_html_path(target_path))
        {
            proxy_req.headers_mut().insert(
                header::ACCEPT_ENCODING,
                HeaderValue::from_static("identity"),
            );
        } else if let Some(ae) = source_req.headers().get(header::ACCEPT_ENCODING) {
            proxy_req
                .headers_mut()
                .insert(header::ACCEPT_ENCODING, ae.clone());
        }

        if method == Method::POST
            && let Some(content_type) = source_req.headers().get(header::CONTENT_TYPE)
        {
            proxy_req
                .headers_mut()
                .insert(header::CONTENT_TYPE, content_type.clone());
        }

        let requested_identity_encoding = proxy_req
            .headers()
            .get(header::ACCEPT_ENCODING)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|encoding| encoding.trim().eq_ignore_ascii_case("identity"));
        // Stream the body, so the bounded rewrite read enforces its limit
        // before anything buffers the entire response.
        let upstream = services
            .outbound_client()
            .send(streamed(proxy_req, STREAMED_TIMEOUT).cache_policy(cache_policy))
            .await
            .map_err(|error| Self::upstream_error(error, UPSTREAM_REQUEST_FAILED))?;

        log::info!(
            "Sourcepoint: upstream responded with status {}",
            upstream.status()
        );

        // Rewrite CDN URLs inside JavaScript responses (dynamically loaded
        // chunks, API calls) and root-absolute asset paths inside HTML iframe
        // documents (privacy-manager pages), so both route through the
        // first-party proxy.
        let response_is_javascript = Self::is_javascript_response(upstream.headers());
        let response_is_html = Self::is_html_response(upstream.headers());
        // Only rewrite plain text. Unsupported, malformed, or mixed encoding
        // headers must pass through without collecting or altering the bytes.
        let response_is_identity_encoded = upstream
            .headers()
            .get_all(header::CONTENT_ENCODING)
            .iter()
            .all(|value| {
                value
                    .to_str()
                    .is_ok_and(|encoding| encoding.trim().eq_ignore_ascii_case("identity"))
            });
        let rewrite_eligible = method == Method::GET
            && upstream.status() == StatusCode::OK
            && self.config.rewrite_sdk
            && (response_is_javascript || response_is_html);
        if rewrite_eligible && !response_is_identity_encoded {
            let level = if requested_identity_encoding {
                log::Level::Warn
            } else {
                log::Level::Debug
            };
            log::log!(
                level,
                "Sourcepoint: response body for {path} is not identity-encoded, \
                 skipping rewrite (reason: encoded_response)"
            );
        }
        // Guard against unexpectedly large responses to avoid unbounded
        // memory consumption during rewriting.
        let declared_oversize = upstream
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|len| *len > MAX_REWRITE_BODY_SIZE);
        if rewrite_eligible && response_is_identity_encoded {
            if let Some(len) = declared_oversize {
                log::warn!(
                    "Sourcepoint: response body for {path} exceeds {} bytes \
                     (Content-Length: {len}), skipping rewrite (reason: known_length_too_large)",
                    MAX_REWRITE_BODY_SIZE
                );
            } else {
                let kind = if response_is_javascript {
                    "JavaScript"
                } else {
                    "HTML"
                };
                log::info!("Sourcepoint: rewriting {kind} response body for {path}");

                // Content-Length is optional and advisory. Stop at the actual
                // byte limit even when the header is absent or understates the
                // size. Overflow discards the partial body and returns a 502.
                let status = upstream.status();
                let headers = upstream.headers().clone();
                let body_bytes = upstream
                    .into_bytes_bounded(MAX_REWRITE_BODY_SIZE)
                    .await
                    .map_err(|error| {
                        Self::upstream_error(
                            error,
                            &format!(
                                "Sourcepoint response body collection for {path} failed \
                                 (limit: {MAX_REWRITE_BODY_SIZE} bytes, \
                                 reason: response_collection_failed)"
                            ),
                        )
                    })?;
                let mut response = Response::new(EdgeBody::empty());
                *response.status_mut() = status;
                *response.headers_mut() = headers;

                let body = match String::from_utf8(Vec::from(body_bytes)) {
                    Ok(text) => text,
                    Err(err) => {
                        log::warn!(
                            "Sourcepoint: upstream body for {path} is not valid UTF-8 \
                             at byte offset {}, passing through unmodified",
                            err.utf8_error().valid_up_to()
                        );
                        *response.body_mut() = EdgeBody::from(err.into_bytes());
                        self.apply_cache_headers(&mut response, forwarded_cookies);
                        return Ok(response);
                    }
                };
                if response_is_javascript {
                    let rewritten = Self::rewrite_script_content(&body);
                    self.rewrite_javascript_response(
                        &mut response,
                        rewritten,
                        target_path,
                        forwarded_cookies,
                    );
                } else {
                    let rewritten = Self::rewrite_html_content(&body);
                    self.rewrite_html_response(&mut response, rewritten, forwarded_cookies);
                }
                return Ok(response);
            }
        }

        let mut response = upstream
            .into_response()
            .map_err(|error| Self::upstream_error(error, UPSTREAM_REQUEST_FAILED))?;

        // Rewrite Location headers on redirect responses so the browser
        // follows the redirect through the first-party proxy instead of
        // leaking the CDN origin to the client.
        if response.status().is_redirection()
            && let Some(location) = response
                .headers()
                .get(header::LOCATION)
                .and_then(|h| h.to_str().ok())
            && let Some(rewritten) = Self::rewrite_redirect_location(location, target_url)
        {
            log::info!("Sourcepoint: rewrote redirect Location to {rewritten}");
            if let Ok(val) = HeaderValue::from_str(&rewritten) {
                response.headers_mut().insert(header::LOCATION, val);
            }
        }
        // Redirects without Set-Cookie intentionally keep upstream cache
        // semantics; default public caching is only applied to successful
        // responses.
        self.apply_cache_headers(&mut response, forwarded_cookies);
        Ok(response)
    }
}

/// Formats the reader's location as Sourcepoint's `CC-RR` `geoOverride` value.
///
/// A [`PLACEHOLDER_REGIONS`] value counts as a missing region. Sourcepoint
/// ignores a value without a region, so outside the US a missing or invalid
/// region becomes [`UNKNOWN_REGION`], which keeps the country decision.
/// Sourcepoint applies no US rules at all to `US-XX`, so a US reader without a
/// usable region gets no override, and Sourcepoint decides from the connecting
/// IP.
///
/// # Errors
///
/// Returns the [`GeoCodeError`] when the country is unusable, or when a US
/// reader has no usable region.
fn sourcepoint_geo_override(geo: &GeoInfo) -> Result<String, GeoCodeError> {
    let country = geo.normalized_country()?;
    let region = geo.normalized_region(&country).and_then(|region| {
        if PLACEHOLDER_REGIONS.contains(&region.as_str()) {
            Err(GeoCodeError::MissingRegion)
        } else {
            Ok(region)
        }
    });
    match region {
        Ok(region) => Ok(format!("{country}-{region}")),
        Err(error) if country == "US" => Err(error),
        Err(_) => Ok(format!("{country}-{UNKNOWN_REGION}")),
    }
}

/// Returns `true` when the query already has a [`GEO_OVERRIDE_PARAM`] pair,
/// as the wrapper sends for a page URL with `_sp_geo_override`.
fn query_has_geo_override(query: Option<&str>) -> bool {
    query.is_some_and(|query| {
        url::form_urlencoded::parse(query.as_bytes()).any(|(name, _)| name == GEO_OVERRIDE_PARAM)
    })
}

fn parse_sourcepoint_url(url: &str) -> Option<Url> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Keep in sync with JS normalization in:
    // crates/trusted-server-js/lib/src/integrations/sourcepoint/script_guard.ts
    // (protocol-relative + bare-domain handling + host-validation behavior).
    let normalized = if trimmed.starts_with("//") {
        format!("https:{trimmed}")
    } else if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else if is_sourcepoint_bare_host_reference(trimmed) {
        format!("https://{trimmed}")
    } else {
        return None;
    };

    Url::parse(&normalized).ok()
}

fn is_sourcepoint_bare_host_reference(value: &str) -> bool {
    let Some(remainder) = value.strip_prefix(SOURCEPOINT_CDN_HOST) else {
        return false;
    };

    remainder
        .as_bytes()
        .first()
        .is_none_or(|byte| matches!(byte, b':' | b'/'))
}

fn build(
    settings: &Settings,
) -> Result<Option<Arc<SourcepointIntegration>>, Report<TrustedServerError>> {
    let Some(config) =
        settings.integration_config::<SourcepointConfig>(SOURCEPOINT_INTEGRATION_ID)?
    else {
        return Ok(None);
    };

    Ok(Some(SourcepointIntegration::new(Arc::new(config))))
}

/// Register the Sourcepoint integration when enabled.
///
/// # Errors
///
/// Returns an error when the Sourcepoint integration is enabled with invalid
/// configuration.
///
/// # Examples
///
/// ```ignore
/// let registration = sourcepoint::register(&settings)?;
/// ```
pub fn register(
    settings: &Settings,
) -> Result<Option<IntegrationRegistration>, Report<TrustedServerError>> {
    let Some(integration) = build(settings)? else {
        return Ok(None);
    };

    Ok(Some(
        IntegrationRegistration::builder(SOURCEPOINT_INTEGRATION_ID)
            .with_proxy(integration.clone())
            .with_attribute_rewriter(integration.clone())
            .with_head_injector(integration)
            .build(),
    ))
}

#[async_trait(?Send)]
impl IntegrationProxy for SourcepointIntegration {
    fn integration_name(&self) -> &'static str {
        SOURCEPOINT_INTEGRATION_ID
    }

    fn routes(&self) -> Vec<IntegrationEndpoint> {
        let endpoint_path = format!("/integrations/{SOURCEPOINT_INTEGRATION_ID}/cdn/*");
        vec![
            self.get("/cdn/*"),
            self.post("/cdn/*"),
            IntegrationEndpoint::new(Method::HEAD, endpoint_path.clone()),
            IntegrationEndpoint::new(Method::OPTIONS, endpoint_path),
        ]
    }

    async fn handle(
        &self,
        _settings: &Settings,
        services: &RuntimeServices,
        req: Request<EdgeBody>,
    ) -> Result<Response<EdgeBody>, Report<TrustedServerError>> {
        let path = req.uri().path().to_string();
        let target_path = Self::strip_cdn_prefix(&path).ok_or_else(|| {
            Report::new(Self::error(format!("Unknown Sourcepoint route: {path}")))
        })?;

        let mut target_url = self
            .build_target_url(target_path, req.uri().query())
            .change_context(Self::error("Failed to build Sourcepoint target URL"))?;
        // Classify the path Sourcepoint receives, not the incoming one:
        // `/unified/../wrapper/v2/messages` arrives as a dynamic call.
        let upstream_path = target_url.path().to_owned();

        // Dynamic calls carry the reader's location, since Sourcepoint would
        // otherwise locate the edge POP, and skip shared caches so one reader's
        // answer never reaches another.
        let dynamic = Self::is_dynamic_path(&upstream_path);
        if dynamic
            && !query_has_geo_override(target_url.query())
            && let Some(geo_override) = Self::reader_geo_override(services)
        {
            target_url
                .query_pairs_mut()
                .append_pair(GEO_OVERRIDE_PARAM, &geo_override);
        }
        let cache_policy = if dynamic {
            OutboundCachePolicy::Bypass
        } else {
            OutboundCachePolicy::PlatformDefault
        };

        let mut response = self
            .forward(
                services,
                req,
                &upstream_path,
                target_url.as_str(),
                cache_policy,
            )
            .await?;
        if dynamic {
            enforce_terminal_private_cache_privacy(&mut response);
        }
        Ok(response)
    }
}

impl IntegrationAttributeRewriter for SourcepointIntegration {
    fn integration_id(&self) -> &'static str {
        SOURCEPOINT_INTEGRATION_ID
    }

    fn handles_attribute(&self, attribute: &str) -> bool {
        self.config.rewrite_sdk && matches!(attribute, "src" | "href")
    }

    fn rewrite(
        &self,
        _attr_name: &str,
        attr_value: &str,
        _ctx: &IntegrationAttributeContext<'_>,
    ) -> AttributeRewriteAction {
        // `handles_attribute()` already gates on `rewrite_sdk`, so this
        // method is only called when rewriting is enabled.
        if let Some(rewritten) = self.build_first_party_url(attr_value) {
            return AttributeRewriteAction::replace(rewritten);
        }

        AttributeRewriteAction::keep()
    }
}

impl IntegrationHeadInjector for SourcepointIntegration {
    fn integration_id(&self) -> &'static str {
        SOURCEPOINT_INTEGRATION_ID
    }

    fn head_inserts(&self, ctx: &IntegrationHtmlContext<'_>) -> Vec<String> {
        let sync_consent = ctx
            .document_state
            .get::<ConsentSyncAvailable>(SOURCEPOINT_INTEGRATION_ID)
            .is_some();
        let mut inserts = vec![format!(
            "<script>window.__tsjs_sourcepoint={{\"rewriteSdk\":{},\"syncConsent\":{}}};</script>",
            self.config.rewrite_sdk, sync_consent
        )];

        if !self.config.rewrite_sdk {
            return inserts;
        }

        // Install a property trap on `window._sp_` so that when the
        // publisher's code (typically a Next.js hydration chunk) sets the
        // Sourcepoint config object, we intercept it and rewrite any
        // `cdn.privacy-mgmt.com` URLs to the first-party proxy prefix.
        //
        // The trap is transparent: the getter returns the (patched) value and
        // the setter accepts any shape the SDK expects.  We also handle the
        // case where `window._sp_` is already set before our script runs.
        //
        // Limitations:
        // - Only intercepts top-level assignment (`window._sp_ = …`).  Nested
        //   mutation like `window._sp_.config.baseEndpoint = "…"` after the
        //   initial assignment is not caught.  The JS body regex rewriter
        //   covers that case for string literals in bundled code.
        // - `s.replace()` replaces only the first occurrence per call, which
        //   is fine for the current set of scalar URL config fields.
        inserts.push(format!(
            concat!(
                "<script>",
                "(function(){{try{{",
                "var C=\"{cdn_host}\";",
                "var P=\"{cdn_prefix}\";",
                "function r(s){{",
                "if(typeof s!==\"string\")return s;",
                "return s.replace(\"https://\"+C,P).replace(\"http://\"+C,P).replace(\"//\"+C,P)",
                "}}",
                "function p(o){{",
                "if(!o||typeof o!==\"object\")return o;",
                "if(o.config){{",
                "if(typeof o.config.baseEndpoint===\"string\")o.config.baseEndpoint=r(o.config.baseEndpoint);",
                "if(typeof o.config.mmsDomain===\"string\")o.config.mmsDomain=r(o.config.mmsDomain);",
                "if(typeof o.config.wrapperAPIOrigin===\"string\")o.config.wrapperAPIOrigin=r(o.config.wrapperAPIOrigin);",
                "if(typeof o.config.cmpOrigin===\"string\")o.config.cmpOrigin=r(o.config.cmpOrigin);",
                "}}",
                "if(typeof o.metricUrl===\"string\")o.metricUrl=r(o.metricUrl);",
                "return o",
                "}}",
                "var v=window._sp_?p(window._sp_):undefined;",
                "Object.defineProperty(window,\"_sp_\",{{",
                "configurable:true,",
                "get:function(){{return v}},",
                "set:function(n){{v=p(n)}}",
                "}});",
                "}}catch(e){{if(window.console&&console.warn)console.warn(\"Sourcepoint: failed to install runtime config rewrite trap\",e)}}}})();",
                "</script>",
            ),
            cdn_host = SOURCEPOINT_CDN_HOST,
            cdn_prefix = SOURCEPOINT_CDN_PREFIX,
        ));

        inserts
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use bytes::Bytes;
    use edgezero_core::outbound::{OutboundCachePolicy, ResponseDecoding, ResponseMode};
    use serde_json::json;

    use super::*;
    use crate::cache_policy::NO_STORE_PRIVATE_CACHE_CONTROL;
    use crate::error::IntoHttpResponse as _;
    use crate::integrations::{IntegrationDocumentState, IntegrationRegistry};
    use crate::outbound::STREAMED_TIMEOUT;
    use crate::platform::test_support::{GeoResult, StubGeo, build_services_with_outbound_client};
    use crate::test_support::body_read::body_read_failure_cases;
    use crate::test_support::scripted_client::{
        ExpectedTransport, RecordedRequest, ScriptedHttpClient, ScriptedReply, TestClock,
    };
    use crate::test_support::tests::create_test_settings;

    const TEST_CHUNK_SIZE: usize = 8192;

    /// A scripted Sourcepoint CDN that counts how much of each reply body is read.
    struct Cdn {
        client: ScriptedHttpClient,
        clock: TestClock,
        reads: Arc<AtomicUsize>,
    }

    impl Cdn {
        fn new() -> Self {
            let clock = TestClock::new();
            Self {
                client: ScriptedHttpClient::new(&clock),
                clock,
                reads: Arc::default(),
            }
        }

        /// Answers one `method` request to the CDN `path` with `status`, `headers`, and
        /// `body` delivered in [`TEST_CHUNK_SIZE`] chunks.
        fn respond(
            &self,
            method: Method,
            path: &str,
            status: u16,
            body: Vec<u8>,
            headers: &[(&str, &str)],
        ) {
            let body = Bytes::from(body);
            let chunks = (0..body.len())
                .step_by(TEST_CHUNK_SIZE)
                .map(|offset| body.slice(offset..(offset + TEST_CHUNK_SIZE).min(body.len())))
                .collect();
            let status = StatusCode::from_u16(status).expect("should use a valid test status");
            let reply = headers.iter().fold(
                ScriptedReply::status(status)
                    .chunks(chunks)
                    .counting_body_polls(&self.reads),
                |reply, (name, value)| reply.header(name, value),
            );
            self.client.respond_to(
                method,
                &format!("https://{SOURCEPOINT_CDN_HOST}{path}"),
                reply,
            );
        }

        fn services(&self) -> RuntimeServices {
            build_services_with_outbound_client(&self.client, &self.clock)
        }

        /// [`Cdn::services`] whose geo lookup answers with `geo`.
        fn services_with_geo(&self, geo: GeoResult) -> RuntimeServices {
            RuntimeServices {
                geo: Arc::new(StubGeo(geo)),
                ..self.services()
            }
        }

        /// Polls of every reply body so far, end-of-stream polls included.
        fn reads(&self) -> usize {
            self.reads.load(Ordering::SeqCst)
        }

        fn requests(&self) -> Vec<RecordedRequest> {
            self.client.requests()
        }
    }

    #[test]
    fn handle_sends_reader_geo_and_bypasses_cache_only_for_dynamic_paths() {
        let de_be = || GeoResult::Value(Some(GeoInfo::country_region("DE", Some("BE".into()))));
        let cases = [
            (
                "/wrapper/v2/meta-data?hasCsp=true&accountId=1",
                de_be(),
                "/wrapper/v2/meta-data?hasCsp=true&accountId=1&geoOverride=DE-BE",
                OutboundCachePolicy::Bypass,
            ),
            (
                "/consent/tcfv2",
                de_be(),
                "/consent/tcfv2?geoOverride=DE-BE",
                OutboundCachePolicy::Bypass,
            ),
            (
                "/wrapper/v2/meta-data?geoOverride=RS-XX&accountId=1",
                de_be(),
                "/wrapper/v2/meta-data?geoOverride=RS-XX&accountId=1",
                OutboundCachePolicy::Bypass,
            ),
            (
                "/wrapper/v2/meta-data?accountId=1",
                GeoResult::Value(Some(GeoInfo::country_region("US", None))),
                "/wrapper/v2/meta-data?accountId=1",
                OutboundCachePolicy::Bypass,
            ),
            (
                "/wrapper/v2/meta-data?accountId=1",
                GeoResult::Value(Some(GeoInfo::country_region("US", Some("AOL".into())))),
                "/wrapper/v2/meta-data?accountId=1",
                OutboundCachePolicy::Bypass,
            ),
            (
                "/wrapper/v2/meta-data?accountId=1",
                GeoResult::Value(None),
                "/wrapper/v2/meta-data?accountId=1",
                OutboundCachePolicy::Bypass,
            ),
            (
                "/wrapper/v2/meta-data?accountId=1",
                GeoResult::Failure,
                "/wrapper/v2/meta-data?accountId=1",
                OutboundCachePolicy::Bypass,
            ),
            (
                "/wrapper.js?v=1",
                de_be(),
                "/wrapper.js?v=1",
                OutboundCachePolicy::PlatformDefault,
            ),
        ];
        let settings = create_test_settings();
        let integration = SourcepointIntegration::new(Arc::new(config(true)));
        for (incoming, geo_result, upstream, cache_policy) in cases {
            let cdn = Cdn::new();
            cdn.respond(Method::GET, upstream, 200, empty_json_body(), &[]);
            let request = make_req(
                Method::GET,
                &format!("https://publisher.example.com{SOURCEPOINT_CDN_PREFIX}{incoming}"),
            );

            futures::executor::block_on(integration.handle(
                &settings,
                &cdn.services_with_geo(geo_result),
                request,
            ))
            .expect("should proxy the Sourcepoint request");

            let requests = cdn.requests();
            assert_eq!(requests.len(), 1, "should send one request for {incoming}");
            assert_eq!(
                requests[0].uri.to_string(),
                format!("https://{SOURCEPOINT_CDN_HOST}{upstream}"),
                "should build the upstream URL for {incoming}"
            );
            requests[0].assert_transport(ExpectedTransport {
                timeout: STREAMED_TIMEOUT,
                response_mode: ResponseMode::Streamed,
                response_decoding: ResponseDecoding::Original,
                cache_policy,
            });
        }
    }

    #[test]
    fn handle_classifies_the_path_sourcepoint_receives() {
        let settings = create_test_settings();
        let integration = SourcepointIntegration::new(Arc::new(config(true)));
        for (incoming, upstream, dynamic) in [
            (
                "/unified/../wrapper/v2/meta-data?accountId=1",
                "/wrapper/v2/meta-data?accountId=1&geoOverride=DE-BE",
                true,
            ),
            (
                "/unified/%2e%2e/mms/v2/get_site_data",
                "/mms/v2/get_site_data?geoOverride=DE-BE",
                true,
            ),
            (
                "/wrapper/v2/../../unified/messaging",
                "/unified/messaging",
                false,
            ),
        ] {
            let cdn = Cdn::new();
            cdn.respond(
                Method::GET,
                upstream,
                200,
                empty_json_body(),
                &[("cache-control", "public, max-age=3600")],
            );
            let geo = GeoResult::Value(Some(GeoInfo::country_region("DE", Some("BE".into()))));

            let response = futures::executor::block_on(integration.handle(
                &settings,
                &cdn.services_with_geo(geo),
                make_req(
                    Method::GET,
                    &format!("https://publisher.example.com{SOURCEPOINT_CDN_PREFIX}{incoming}"),
                ),
            ))
            .expect("should proxy the Sourcepoint request");

            let requests = cdn.requests();
            assert_eq!(requests.len(), 1, "should send one request for {incoming}");
            assert_eq!(
                requests[0].uri.to_string(),
                format!("https://{SOURCEPOINT_CDN_HOST}{upstream}"),
                "should send {incoming} upstream as {upstream}"
            );
            requests[0].assert_transport(ExpectedTransport {
                timeout: STREAMED_TIMEOUT,
                response_mode: ResponseMode::Streamed,
                response_decoding: ResponseDecoding::Original,
                cache_policy: if dynamic {
                    OutboundCachePolicy::Bypass
                } else {
                    OutboundCachePolicy::PlatformDefault
                },
            });
            assert_eq!(
                get_header_str(&response, header::CACHE_CONTROL),
                Some(if dynamic {
                    NO_STORE_PRIVATE_CACHE_CONTROL
                } else {
                    "public, max-age=3600"
                }),
                "should apply the {} cache policy to {incoming}",
                if dynamic { "dynamic" } else { "static" }
            );
        }
    }

    #[test]
    fn handle_keeps_dynamic_pass_through_private_whatever_upstream_sends() {
        let settings = create_test_settings();
        let integration = SourcepointIntegration::new(Arc::new(config(true)));
        let cases: [(u16, &[(&str, &str)]); 2] = [
            (
                200,
                &[
                    ("cache-control", "public, max-age=3600, s-maxage=3600"),
                    ("etag", "\"abc\""),
                    ("age", "120"),
                    ("surrogate-control", "max-age=3600"),
                    ("set-cookie", "consentUUID=example; Path=/"),
                ],
            ),
            (
                302,
                &[
                    ("location", "https://cdn.privacy-mgmt.com/wrapper/v2/next"),
                    ("cache-control", "public, max-age=60"),
                ],
            ),
        ];
        for (status, upstream_headers) in cases {
            let cdn = Cdn::new();
            cdn.respond(
                Method::GET,
                "/wrapper/v2/meta-data?accountId=1",
                status,
                empty_json_body(),
                upstream_headers,
            );

            let response = futures::executor::block_on(integration.handle(
                &settings,
                &cdn.services(),
                make_req(
                    Method::GET,
                    "https://publisher.example.com/integrations/sourcepoint/cdn/wrapper/v2/meta-data?accountId=1",
                ),
            ))
            .expect("should pass through the dynamic response");

            assert_eq!(
                get_header_str(&response, header::CACHE_CONTROL),
                Some(NO_STORE_PRIVATE_CACHE_CONTROL),
                "should keep a {status} dynamic response private, upstream {upstream_headers:?}"
            );
            for name in ["etag", "age", "surrogate-control"] {
                assert!(
                    response.headers().get(name).is_none(),
                    "should drop {name} from a dynamic response"
                );
            }
            if status == 302 {
                assert_eq!(
                    get_header_str(&response, header::LOCATION),
                    Some("/integrations/sourcepoint/cdn/wrapper/v2/next"),
                    "should still rewrite a dynamic redirect"
                );
            }
        }
    }

    #[test]
    fn handle_keeps_static_pass_through_cache_policy() {
        let settings = create_test_settings();
        let integration = SourcepointIntegration::new(Arc::new(config(true)));
        let cdn = Cdn::new();
        cdn.respond(
            Method::GET,
            "/assets/logo.png",
            200,
            b"png".to_vec(),
            &[
                ("content-type", "image/png"),
                ("cache-control", "public, max-age=86400"),
                ("etag", "\"abc\""),
            ],
        );

        let response = futures::executor::block_on(integration.handle(
            &settings,
            &cdn.services(),
            make_req(
                Method::GET,
                "https://publisher.example.com/integrations/sourcepoint/cdn/assets/logo.png",
            ),
        ))
        .expect("should pass through the static response");

        assert_eq!(
            get_header_str(&response, header::CACHE_CONTROL),
            Some("public, max-age=86400"),
            "should keep upstream cache policy for a static asset"
        );
        assert_eq!(
            get_header_str(&response, header::ETAG),
            Some("\"abc\""),
            "should keep validators on a static asset"
        );
    }

    #[test]
    fn sourcepoint_request_readback() {
        let cdn = Cdn::new();
        cdn.respond(
            Method::GET,
            "/wrapper.js?v=1",
            200,
            b"var x = 1;".to_vec(),
            &[("content-type", "application/javascript")],
        );
        cdn.respond(
            Method::POST,
            "/consent/tcfv2",
            200,
            b"{}".to_vec(),
            &[("content-type", "application/json")],
        );
        let mut services = cdn.services();
        services.client_info.client_ip =
            Some("203.0.113.10".parse().expect("should parse test IP"));
        let settings = create_test_settings();
        let integration = SourcepointIntegration::new(Arc::new(config(true)));
        let browser_headers = [
            (header::ACCEPT, "*/*"),
            (header::ACCEPT_LANGUAGE, "en"),
            (header::USER_AGENT, "example-agent"),
            (header::REFERER, "https://publisher.example.com/page"),
            (header::ORIGIN, "https://publisher.example.com"),
            (header::COOKIE, "consentUUID=example; session=secret"),
            (header::AUTHORIZATION, "Bearer publisher-token"),
        ];
        let mut get = make_req(
            Method::GET,
            "https://publisher.example.com/integrations/sourcepoint/cdn/wrapper.js?v=1",
        );
        set_req_header(&mut get, header::ACCEPT_ENCODING, "gzip, br");
        let mut post = http::Request::builder()
            .method(Method::POST)
            .uri("https://publisher.example.com/integrations/sourcepoint/cdn/consent/tcfv2")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CONTENT_LENGTH, "7")
            .body(EdgeBody::from(r#"{"a":1}"#))
            .expect("should build POST request");
        for request in [&mut get, &mut post] {
            for (name, value) in &browser_headers {
                set_req_header(request, name.clone(), value);
            }
        }

        futures::executor::block_on(async {
            for request in [get, post] {
                let response = integration
                    .handle(&settings, &services, request)
                    .await
                    .expect("should proxy the Sourcepoint request");
                assert_eq!(response.status(), StatusCode::OK, "should relay the status");
            }
        });

        let requests = cdn.requests();
        assert_eq!(requests.len(), 2, "should send the GET and the POST");
        let shared = [
            ("x-forwarded-for", "203.0.113.10"),
            ("accept", "*/*"),
            ("accept-language", "en"),
            ("user-agent", "example-agent"),
            ("referer", "https://publisher.example.com/page"),
            ("origin", "https://publisher.example.com"),
            ("cookie", "consentUUID=example"),
        ];
        let (get, post) = (&requests[0], &requests[1]);
        assert_eq!(
            (&get.method, get.uri.to_string()),
            (
                &Method::GET,
                format!("https://{SOURCEPOINT_CDN_HOST}/wrapper.js?v=1")
            ),
            "should fetch the CDN path and query"
        );
        get.assert_headers(&[shared.as_slice(), &[("accept-encoding", "identity")]].concat());
        assert_eq!(
            (&post.method, post.uri.to_string(), post.body.as_ref()),
            (
                &Method::POST,
                format!("https://{SOURCEPOINT_CDN_HOST}/consent/tcfv2"),
                br#"{"a":1}"#.as_slice()
            ),
            "should forward the POST path and body"
        );
        post.assert_headers(&[shared.as_slice(), &[("content-type", "application/json")]].concat());
        for (request, cache_policy) in [
            (get, OutboundCachePolicy::PlatformDefault),
            (post, OutboundCachePolicy::Bypass),
        ] {
            request.assert_transport(ExpectedTransport {
                timeout: STREAMED_TIMEOUT,
                response_mode: ResponseMode::Streamed,
                response_decoding: ResponseDecoding::Original,
                cache_policy,
            });
        }
    }

    #[test]
    fn sourcepoint_drops_non_utf8_request_header() {
        let cdn = Cdn::new();
        cdn.respond(
            Method::GET,
            "/asset",
            200,
            b"unchanged".to_vec(),
            &[("content-type", "image/png")],
        );
        let settings = create_test_settings();
        let integration = SourcepointIntegration::new(Arc::new(config(true)));
        let mut request = make_req(
            Method::GET,
            "https://publisher.example.com/integrations/sourcepoint/cdn/asset",
        );
        request.headers_mut().insert(
            header::USER_AGENT,
            HeaderValue::from_bytes(b"example-agent/\xff").expect("should build obs-text value"),
        );
        set_req_header(&mut request, header::ACCEPT, "image/png");

        let response =
            futures::executor::block_on(integration.handle(&settings, &cdn.services(), request))
                .expect("should proxy despite a header value that is not UTF-8");

        assert_eq!(response.status(), StatusCode::OK, "should relay the status");
        let requests = cdn.requests();
        assert_eq!(requests.len(), 1, "should send one CDN request");
        requests[0].assert_headers(&[("accept", "image/png")]);
    }

    #[test]
    fn handle_rewrites_streamed_javascript_without_content_length() {
        futures::executor::block_on(async {
            let settings = create_test_settings();
            let integration = SourcepointIntegration::new(Arc::new(config(true)));
            let cdn = Cdn::new();
            let input = format!(r#"var api="https://{SOURCEPOINT_CDN_HOST}/consent/tcfv2";"#);
            cdn.respond(
                Method::GET,
                "/wrapper.js",
                200,
                input.into_bytes(),
                &[("content-type", "application/javascript")],
            );

            let response = integration
                .handle(
                    &settings,
                    &cdn.services(),
                    make_req(
                        Method::GET,
                        "https://publisher.example.com/integrations/sourcepoint/cdn/wrapper.js",
                    ),
                )
                .await
                .expect("should proxy JavaScript without Content-Length");

            assert_eq!(
                response
                    .into_body()
                    .into_bytes_bounded(1024)
                    .await
                    .expect("should collect JavaScript response")
                    .as_ref(),
                br#"var api="/integrations/sourcepoint/cdn/consent/tcfv2";"#,
                "should rewrite a streamed CDN URL without Content-Length"
            );
            assert_eq!(
                cdn.requests()[0].response_mode,
                ResponseMode::Streamed,
                "should request streaming before collecting the upstream body"
            );
        });
    }

    #[test]
    fn handle_keeps_encoded_responses_streaming() {
        futures::executor::block_on(async {
            let settings = create_test_settings();
            let integration = SourcepointIntegration::new(Arc::new(config(true)));
            for content_type in ["application/javascript", "text/html"] {
                for encodings in [
                    vec!["gzip"],
                    vec!["br"],
                    vec!["gzip, br"],
                    vec!["identity, gzip"],
                    vec![""],
                    vec!["unsupported"],
                    vec!["\u{0080}"],
                    vec!["identity", "gzip"],
                    vec!["gzip", "identity"],
                ] {
                    for oversized in [false, true] {
                        let cdn = Cdn::new();
                        // Valid UTF-8 with a rewrite target must still pass through
                        // when the encoding header does not identify plain text.
                        let mut bytes =
                            format!(r#"var api="https://{SOURCEPOINT_CDN_HOST}/consent/tcfv2";"#)
                                .into_bytes();
                        if oversized {
                            bytes.resize(MAX_REWRITE_BODY_SIZE as usize + 1, b' ');
                        }
                        let mut headers = vec![
                            ("content-type", content_type),
                            ("cache-control", "no-store"),
                            ("vary", "Accept-Encoding, Origin"),
                        ];
                        headers.extend(encodings.iter().map(|value| ("content-encoding", *value)));
                        cdn.respond(Method::GET, "/asset", 200, bytes.clone(), &headers);

                        let response = integration
                            .handle(
                                &settings,
                                &cdn.services(),
                                make_req(
                                    Method::GET,
                                    "https://publisher.example.com/integrations/sourcepoint/cdn/asset",
                                ),
                            )
                            .await
                            .expect("should pass through encoded responses regardless of size");

                        assert!(
                            response.body().is_stream(),
                            "should leave encoded response bodies streaming"
                        );
                        assert_eq!(
                            cdn.reads(),
                            0,
                            "should not read encoded bodies for rewriting"
                        );
                        let returned_encodings: Vec<_> = response
                            .headers()
                            .get_all(header::CONTENT_ENCODING)
                            .iter()
                            .map(HeaderValue::as_bytes)
                            .collect();
                        let expected_encodings: Vec<_> =
                            encodings.iter().map(|value| value.as_bytes()).collect();
                        assert_eq!(
                            returned_encodings, expected_encodings,
                            "should preserve Content-Encoding {encodings:?} on pass-through"
                        );
                        assert_eq!(
                            get_header_str(&response, header::CACHE_CONTROL),
                            Some(NO_STORE_PRIVATE_CACHE_CONTROL),
                            "should keep dynamic pass-through private for {encodings:?}"
                        );
                        assert_eq!(
                            get_header_str(&response, header::VARY),
                            Some("Accept-Encoding, Origin"),
                            "should preserve upstream Vary for {encodings:?}"
                        );
                        assert_eq!(
                            response
                                .into_body()
                                .into_bytes_bounded(MAX_REWRITE_BODY_SIZE as usize + 1)
                                .await
                                .expect("should collect unchanged encoded bytes")
                                .as_ref(),
                            bytes,
                            "should not alter encoded bytes even if they are valid UTF-8"
                        );
                    }
                }
            }
        });
    }

    #[test]
    fn handle_rewrites_explicit_identity_encoded_responses() {
        futures::executor::block_on(async {
            let settings = create_test_settings();
            let integration = SourcepointIntegration::new(Arc::new(config(true)));
            for content_type in ["application/javascript", "text/html"] {
                for encoding in ["identity", " IdEnTiTy "] {
                    let cdn = Cdn::new();
                    let (input, expected): (Vec<u8>, &[u8]) = if content_type == "text/html" {
                        (
                            br#"<script src="/PrivacyManagerUS.js"></script>"#.to_vec(),
                            br#"<script src="/integrations/sourcepoint/cdn/PrivacyManagerUS.js"></script>"#,
                        )
                    } else {
                        (
                            format!(r#"var api="https://{SOURCEPOINT_CDN_HOST}/consent/tcfv2";"#)
                                .into_bytes(),
                            br#"var api="/integrations/sourcepoint/cdn/consent/tcfv2";"#,
                        )
                    };
                    cdn.respond(
                        Method::GET,
                        "/asset",
                        200,
                        input,
                        &[
                            ("content-type", content_type),
                            ("content-encoding", encoding),
                        ],
                    );
                    let response = integration
                        .handle(
                            &settings,
                            &cdn.services(),
                            make_req(
                                Method::GET,
                                "https://publisher.example.com/integrations/sourcepoint/cdn/asset",
                            ),
                        )
                        .await
                        .expect("should rewrite explicitly identity-encoded responses");

                    assert!(
                        response.headers().get(header::CONTENT_ENCODING).is_none(),
                        "should drop {encoding:?} Content-Encoding after rewriting"
                    );
                    assert!(
                        cdn.reads() > 0,
                        "should collect {encoding:?} bodies for rewriting"
                    );
                    assert_eq!(
                        take_body_bytes(response),
                        expected,
                        "should rewrite identity content regardless of casing and whitespace"
                    );
                }
            }
        });
    }

    #[test]
    fn handle_rewrites_streamed_html_without_content_length() {
        futures::executor::block_on(async {
            let settings = create_test_settings();
            let integration = SourcepointIntegration::new(Arc::new(config(true)));
            let cdn = Cdn::new();
            cdn.respond(
                Method::GET,
                "/us_pm/index.html",
                200,
                br#"<script src="/PrivacyManagerUS.js"></script><link href="/PrivacyManagerUS.css">"#.to_vec(),
                &[("content-type", "text/html"), ("cache-control", "no-store")],
            );

            let response = integration
                .handle(
                    &settings,
                    &cdn.services(),
                    make_req(Method::GET, "https://publisher.example.com/integrations/sourcepoint/cdn/us_pm/index.html"),
                )
                .await
                .expect("should proxy HTML without Content-Length");

            assert_eq!(
                get_header_str(&response, header::CACHE_CONTROL),
                Some(NO_STORE_PRIVATE_CACHE_CONTROL),
                "should keep dynamic HTML private"
            );
            assert_eq!(
                response.into_body().into_bytes_bounded(1024).await.expect("should collect HTML response").as_ref(),
                br#"<script src="/integrations/sourcepoint/cdn/PrivacyManagerUS.js"></script><link href="/integrations/sourcepoint/cdn/PrivacyManagerUS.css">"#,
                "should rewrite streamed privacy-manager assets without Content-Length"
            );
        });
    }

    #[test]
    fn handle_accepts_exact_rewrite_limit_and_stops_reading_on_overflow() {
        futures::executor::block_on(async {
            let settings = create_test_settings();
            let integration = SourcepointIntegration::new(Arc::new(config(true)));
            let limit = MAX_REWRITE_BODY_SIZE as usize;
            for content_type in ["application/javascript", "text/html"] {
                for declared_length in [None, Some("1")] {
                    for extra_bytes in [0, 1, TEST_CHUNK_SIZE * 2] {
                        let cdn = Cdn::new();
                        let mut headers = vec![("content-type", content_type)];
                        if let Some(length) = declared_length {
                            headers.push(("content-length", length));
                        }
                        cdn.respond(
                            Method::GET,
                            "/asset",
                            200,
                            vec![b' '; limit + extra_bytes],
                            &headers,
                        );

                        let result = integration.handle(
                            &settings,
                            &cdn.services(),
                            make_req(Method::GET, "https://publisher.example.com/integrations/sourcepoint/cdn/asset"),
                        ).await;

                        if extra_bytes == 0 {
                            let response = result.expect("should accept exactly 5 MiB");
                            assert!(
                                response.headers().get(header::CONTENT_LENGTH).is_none(),
                                "should remove the advisory length after rewriting"
                            );
                            assert_eq!(
                                take_body_bytes(response).len(),
                                limit,
                                "should retain the entire body at the limit"
                            );
                        } else {
                            let error =
                                result.expect_err("should reject an oversized streamed body");
                            assert_eq!(
                                error.current_context().status_code(),
                                StatusCode::BAD_GATEWAY,
                                "should report upstream overflow as 502"
                            );
                            assert!(
                                matches!(error.current_context(), TrustedServerError::Integration { integration, .. } if integration == SOURCEPOINT_INTEGRATION_ID),
                                "should identify Sourcepoint response overflow"
                            );
                            assert!(
                                matches!(
                                    error.downcast_ref::<EdgeError>(),
                                    Some(EdgeError::ResponseTooLarge { .. })
                                ),
                                "should carry EdgeZero's response-limit error"
                            );
                        }
                        assert_eq!(
                            cdn.reads(),
                            limit / TEST_CHUNK_SIZE + 1,
                            "should stop at EOF or the first overflowing chunk without draining the stream"
                        );
                    }
                }
            }
        });
    }

    #[test]
    fn handle_passes_through_declared_oversize_without_reading() {
        futures::executor::block_on(async {
            let settings = create_test_settings();
            let integration = SourcepointIntegration::new(Arc::new(config(true)));
            for content_type in ["application/javascript", "text/html"] {
                let cdn = Cdn::new();
                let length = (MAX_REWRITE_BODY_SIZE + 1).to_string();
                cdn.respond(
                    Method::GET,
                    "/asset",
                    200,
                    vec![b' '; MAX_REWRITE_BODY_SIZE as usize + 1],
                    &[
                        ("content-type", content_type),
                        ("content-length", &length),
                        ("cache-control", "no-store"),
                    ],
                );

                let response = integration
                    .handle(
                        &settings,
                        &cdn.services(),
                        make_req(
                            Method::GET,
                            "https://publisher.example.com/integrations/sourcepoint/cdn/asset",
                        ),
                    )
                    .await
                    .expect("should pass through a declared oversized response");

                assert!(
                    response.body().is_stream(),
                    "should retain the original stream"
                );
                assert_eq!(cdn.reads(), 0, "should not poll a declared oversized body");
                assert_eq!(
                    get_header_str(&response, header::CONTENT_LENGTH),
                    Some(length.as_str()),
                    "should preserve the pass-through length"
                );
                assert_eq!(
                    get_header_str(&response, header::CACHE_CONTROL),
                    Some(NO_STORE_PRIVATE_CACHE_CONTROL),
                    "should keep a dynamic pass-through private"
                );
            }
        });
    }

    #[test]
    fn handle_keeps_ineligible_responses_streaming() {
        futures::executor::block_on(async {
            let settings = create_test_settings();
            for (content_type, method, status, rewrite_sdk) in [
                ("application/json", Method::GET, 200, true),
                ("text/css", Method::GET, 200, true),
                ("image/png", Method::GET, 200, true),
                ("application/javascript", Method::GET, 200, false),
                ("text/html", Method::GET, 200, false),
                ("application/javascript", Method::HEAD, 200, true),
                ("text/html", Method::POST, 200, true),
                ("application/javascript", Method::GET, 206, true),
                ("text/html", Method::GET, 404, true),
            ] {
                let mut cfg = config(true);
                cfg.rewrite_sdk = rewrite_sdk;
                let integration = SourcepointIntegration::new(Arc::new(cfg));
                let cdn = Cdn::new();
                cdn.respond(
                    method.clone(),
                    "/asset",
                    status,
                    b"unchanged".to_vec(),
                    &[
                        ("content-type", content_type),
                        ("content-encoding", "identity"),
                        ("cache-control", "no-store"),
                    ],
                );
                let expected_body: &[u8] = if method == Method::HEAD {
                    b""
                } else {
                    b"unchanged"
                };
                let mut request = make_req(
                    method.clone(),
                    "https://publisher.example.com/integrations/sourcepoint/cdn/asset",
                );
                set_req_header(&mut request, header::ACCEPT_ENCODING, "gzip, br");

                let response = integration
                    .handle(&settings, &cdn.services(), request)
                    .await
                    .expect("should pass through an ineligible response");

                // EdgeZero drops a HEAD body before the response reaches the proxy.
                if method != Method::HEAD {
                    assert!(
                        response.body().is_stream(),
                        "should leave ineligible bodies streaming"
                    );
                }
                assert_eq!(cdn.reads(), 0, "should not poll an ineligible body");
                assert_eq!(
                    get_header_str(&response, header::CONTENT_ENCODING),
                    Some("identity"),
                    "should preserve pass-through encoding"
                );
                assert_eq!(
                    get_header_str(&response, header::CACHE_CONTROL),
                    Some(NO_STORE_PRIVATE_CACHE_CONTROL),
                    "should keep dynamic pass-through private"
                );
                assert_eq!(
                    response
                        .into_body()
                        .into_bytes_bounded(1024)
                        .await
                        .expect("should collect pass-through body")
                        .as_ref(),
                    expected_body,
                    "should preserve pass-through bytes or omit them for HEAD"
                );
                assert_eq!(
                    cdn.requests()[0]
                        .headers
                        .get(header::ACCEPT_ENCODING)
                        .and_then(|value| value.to_str().ok()),
                    Some("gzip, br"),
                    "should forward the client's encoding for non-script paths"
                );
            }
        });
    }

    #[test]
    fn handle_rewrite_drops_stale_length_encoding_and_vary_accept_encoding() {
        futures::executor::block_on(async {
            let settings = create_test_settings();
            let integration = SourcepointIntegration::new(Arc::new(config(true)));
            for has_length in [false, true] {
                let cdn = Cdn::new();
                let input = format!(r#"var api="https://{SOURCEPOINT_CDN_HOST}/consent/tcfv2";"#);
                let length = input.len().to_string();
                let mut headers = vec![
                    ("content-type", "application/javascript"),
                    ("content-encoding", "identity"),
                    ("vary", "Accept-Encoding, Origin"),
                ];
                if has_length {
                    headers.push(("content-length", &length));
                }
                cdn.respond(
                    Method::GET,
                    "/wrapper.js",
                    200,
                    input.into_bytes(),
                    &headers,
                );

                let response = integration
                    .handle(
                        &settings,
                        &cdn.services(),
                        make_req(
                            Method::GET,
                            "https://publisher.example.com/integrations/sourcepoint/cdn/wrapper.js",
                        ),
                    )
                    .await
                    .expect("should rewrite the response");

                assert!(
                    response.headers().get(header::CONTENT_LENGTH).is_none(),
                    "should not forward a stale upstream length"
                );
                assert!(
                    response.headers().get(header::CONTENT_ENCODING).is_none(),
                    "should remove upstream encoding after rewriting"
                );
                assert_eq!(
                    get_header_str(&response, header::VARY),
                    Some("Origin"),
                    "should remove only Accept-Encoding from Vary"
                );
                assert_eq!(
                    get_header_str(&response, header::CACHE_CONTROL),
                    Some("public, max-age=3600"),
                    "should retain the static JavaScript cache policy"
                );
                assert_eq!(
                    get_header_str(&response, header::CONTENT_TYPE),
                    Some("application/javascript; charset=utf-8"),
                    "should identify rewritten JavaScript"
                );
                assert_eq!(
                    take_body_bytes(response),
                    br#"var api="/integrations/sourcepoint/cdn/consent/tcfv2";"#,
                    "should rewrite with either header state"
                );
            }
        });
    }

    #[test]
    fn handle_javascript_cache_policy_follows_static_path_classification() {
        futures::executor::block_on(async {
            let settings = create_test_settings();
            let integration = SourcepointIntegration::new(Arc::new(config(true)));
            for path in ["/wrapper/v2/script", "/wrapper.js", "/unified/bundle"] {
                for sets_cookie in [false, true] {
                    let cdn = Cdn::new();
                    let input =
                        format!(r#"var api="https://{SOURCEPOINT_CDN_HOST}/consent/tcfv2";"#);
                    let mut headers = vec![
                        ("content-type", "application/javascript"),
                        ("cache-control", "no-store"),
                    ];
                    if sets_cookie {
                        headers.push(("set-cookie", "consentUUID=example; Path=/"));
                    }
                    cdn.respond(Method::GET, path, 200, input.into_bytes(), &headers);
                    let request = make_req(
                        Method::GET,
                        &format!("https://publisher.example.com{SOURCEPOINT_CDN_PREFIX}{path}"),
                    );

                    let response = integration
                        .handle(&settings, &cdn.services(), request)
                        .await
                        .expect("should rewrite JavaScript with path-aware cache policy");

                    let expected_cache =
                        match (SourcepointIntegration::is_dynamic_path(path), sets_cookie) {
                            (true, _) => NO_STORE_PRIVATE_CACHE_CONTROL,
                            (false, false) => "public, max-age=3600",
                            (false, true) => "private, no-store",
                        };
                    assert_eq!(
                        get_header_str(&response, header::CACHE_CONTROL),
                        Some(expected_cache),
                        "should apply cache policy for {path}, Set-Cookie {sets_cookie}"
                    );
                    assert_eq!(
                        take_body_bytes(response),
                        br#"var api="/integrations/sourcepoint/cdn/consent/tcfv2";"#,
                        "should rewrite JavaScript at {path} regardless of cache classification"
                    );
                }
            }
        });
    }

    #[test]
    fn handle_site_data_requests_identity_and_private_dynamic_cache_policy() {
        futures::executor::block_on(async {
            let settings = create_test_settings();
            let integration = SourcepointIntegration::new(Arc::new(config(true)));
            let cdn = Cdn::new();
            let input = format!(r#"var api="https://{SOURCEPOINT_CDN_HOST}/consent/tcfv2";"#);
            cdn.respond(
                Method::GET,
                "/mms/v2/get_site_data?account_id=123",
                200,
                input.into_bytes(),
                &[
                    ("content-type", "application/javascript"),
                    ("cache-control", "public, max-age=3600"),
                    ("set-cookie", "consentUUID=example; Path=/"),
                ],
            );
            let mut request = make_req(
                Method::GET,
                "https://publisher.example.com/integrations/sourcepoint/cdn/mms/v2/get_site_data?account_id=123",
            );
            set_req_header(&mut request, header::ACCEPT_ENCODING, "gzip, br");

            let response = integration
                .handle(&settings, &cdn.services(), request)
                .await
                .expect("should rewrite dynamic site data");

            assert_eq!(
                cdn.requests()[0]
                    .headers
                    .get(header::ACCEPT_ENCODING)
                    .and_then(|value| value.to_str().ok()),
                Some("identity"),
                "should request uncompressed site data despite its extensionless path"
            );
            assert_eq!(
                get_header_str(&response, header::CACHE_CONTROL),
                Some(NO_STORE_PRIVATE_CACHE_CONTROL),
                "should keep site data private whatever upstream sent"
            );
            assert_eq!(
                take_body_bytes(response),
                br#"var api="/integrations/sourcepoint/cdn/consent/tcfv2";"#,
                "should rewrite unknown-length site data"
            );
        });
    }

    #[test]
    fn handle_preserves_invalid_utf8_bytes_and_headers() {
        futures::executor::block_on(async {
            let settings = create_test_settings();
            let integration = SourcepointIntegration::new(Arc::new(config(true)));
            let cdn = Cdn::new();
            let bytes = vec![b'a', 0xff, b'b'];
            cdn.respond(
                Method::GET,
                "/wrapper.js",
                200,
                bytes.clone(),
                &[
                    ("content-type", "application/javascript"),
                    ("content-encoding", "identity"),
                    ("cache-control", "no-store"),
                ],
            );
            let services = cdn.services();

            let response = integration
                .handle(
                    &settings,
                    &services,
                    make_req(
                        Method::GET,
                        "https://publisher.example.com/integrations/sourcepoint/cdn/wrapper.js",
                    ),
                )
                .await
                .expect("should retain non-UTF-8 content unchanged");

            assert!(
                cdn.reads() > 0,
                "should exercise UTF-8 fallback after bounded collection"
            );

            assert_eq!(
                get_header_str(&response, header::CONTENT_ENCODING),
                Some("identity"),
                "should preserve encoding when no rewrite occurs"
            );
            assert_eq!(
                get_header_str(&response, header::CACHE_CONTROL),
                Some("no-store"),
                "should preserve cache policy when no rewrite occurs"
            );
            assert_eq!(
                take_body_bytes(response),
                bytes,
                "should preserve invalid UTF-8 bytes"
            );
        });
    }

    fn config(enabled: bool) -> SourcepointConfig {
        SourcepointConfig {
            enabled,
            rewrite_sdk: true,
            cdn_origin: default_cdn_origin(),
            auth_cookie_name: None,
            cache_ttl_seconds: default_cache_ttl(),
        }
    }

    #[test]
    fn strips_cdn_prefix_from_routes() {
        assert_eq!(
            SourcepointIntegration::strip_cdn_prefix(
                "/integrations/sourcepoint/cdn/wrapper/v2/messages"
            ),
            Some("/wrapper/v2/messages")
        );
        assert_eq!(
            SourcepointIntegration::strip_cdn_prefix("/integrations/sourcepoint/cdn"),
            Some("/")
        );
        assert_eq!(
            SourcepointIntegration::strip_cdn_prefix("/some/other/path"),
            None
        );
    }

    #[test]
    fn rewrites_cdn_urls_to_first_party_paths() {
        let integration = SourcepointIntegration::new(Arc::new(config(true)));
        let ctx = IntegrationAttributeContext {
            attribute_name: "src",
            element_name: "script",
            request_host: "edge.example.com",
            request_scheme: "https",
            origin_host: "origin.example.com",
        };

        let rewritten = integration.rewrite(
            "src",
            "https://cdn.privacy-mgmt.com/mms/v2/get_site_data?account_id=821",
            &ctx,
        );

        assert_eq!(
            rewritten,
            AttributeRewriteAction::replace(
                "/integrations/sourcepoint/cdn/mms/v2/get_site_data?account_id=821",
            )
        );
    }

    #[test]
    fn leaves_non_sourcepoint_urls_unchanged() {
        let integration = SourcepointIntegration::new(Arc::new(config(true)));
        let ctx = IntegrationAttributeContext {
            attribute_name: "src",
            element_name: "script",
            request_host: "edge.example.com",
            request_scheme: "https",
            origin_host: "origin.example.com",
        };

        assert_eq!(
            integration.rewrite("src", "https://example.com/script.js", &ctx),
            AttributeRewriteAction::keep()
        );
    }

    #[test]
    fn rewrites_quoted_cdn_urls_to_root_relative_paths() {
        let input = r#"var fallback="https://cdn.privacy-mgmt.com";var api="https://cdn.privacy-mgmt.com/consent/tcfv2";"#;
        let output = SourcepointIntegration::rewrite_script_content(input);

        assert_eq!(
            output,
            r#"var fallback="/integrations/sourcepoint/cdn";var api="/integrations/sourcepoint/cdn/consent/tcfv2";"#
        );
    }

    #[test]
    fn rewrites_protocol_relative_cdn_urls() {
        let input = r#"url="//cdn.privacy-mgmt.com/mms/v2/get_site_data""#;
        let output = SourcepointIntegration::rewrite_script_content(input);

        assert!(
            output.contains("\"/integrations/sourcepoint/cdn/mms/v2/get_site_data\""),
            "Should rewrite protocol-relative CDN URL. Got: {output}",
        );
    }

    #[test]
    fn rewrites_origin_plus_unified_chunk_pattern() {
        let input = r#"return t.origin+"/unified/4.40.1/"}"#;
        let output = SourcepointIntegration::rewrite_script_content(input);

        assert_eq!(
            output,
            r#"return t.origin+"/integrations/sourcepoint/cdn/unified/4.40.1/"}"#
        );
    }

    #[test]
    fn rewrites_both_patterns_in_realistic_snippet() {
        // Mirrors the real Sourcepoint webpack public path resolution:
        //   try { ... return t.origin+"/unified/4.40.1/" }
        //   catch(e) {} return e+"/unified/4.40.1/"
        // where e defaults to "https://cdn.privacy-mgmt.com"
        let input = concat!(
            r#"var e="https://cdn.privacy-mgmt.com";"#,
            r#"try{var t=document.createElement("a");"#,
            r#"t.href=document.currentScript.src;"#,
            r#"return t.origin+"/unified/4.40.1/"}"#,
            r#"catch(n){}return e+"/unified/4.40.1/""#,
        );

        let output = SourcepointIntegration::rewrite_script_content(input);

        assert!(
            output.contains(r#"var e="/integrations/sourcepoint/cdn";"#),
            "Fallback CDN default should be rewritten. Got: {output}",
        );
        assert!(
            output.contains(r#"t.origin+"/integrations/sourcepoint/cdn/unified/4.40.1/"}"#),
            "Origin chunk path should be prefixed. Got: {output}",
        );
        assert!(
            output.contains(r#"e+"/unified/4.40.1/""#),
            "Fallback concatenation should keep /unified/ since e is already rewritten. Got: {output}",
        );
    }

    #[test]
    fn preserves_non_sourcepoint_urls() {
        let input = r#"var cdn="https://example.com/script.js";var x=t.origin+"/assets/app.js""#;
        let output = SourcepointIntegration::rewrite_script_content(input);

        assert_eq!(output, input, "Non-Sourcepoint URLs should be untouched");
    }

    #[test]
    fn rewrites_message_origin_guard_to_accept_same_origin() {
        // The wrapper's inbound-message guard; under first-party proxying the
        // configured origin is a path, so the same-origin branch is needed for
        // the wrapper to accept its iframe's messages and show the dialog.
        let input = concat!(
            r#"function(e,t,n){if((e.origin===this.params.msgOrigin"#,
            r#"||e.origin===this.params.pmOrigin)&&("iframe"===this.params.type)){}}"#,
        );
        let output = SourcepointIntegration::rewrite_script_content(input);

        assert_eq!(
            output,
            concat!(
                r#"function(e,t,n){if((e.origin===this.params.msgOrigin"#,
                r#"||e.origin===this.params.pmOrigin||e.origin===location.origin)&&("iframe"===this.params.type)){}}"#,
            ),
            "guard should also accept same-origin messages"
        );
    }

    #[test]
    fn message_origin_guard_rewrite_handles_minified_identifiers() {
        // Event/params identifiers may be minified; the rewrite must capture them.
        let input = r#"if((o.origin===a.params.msgOrigin||o.origin===a.params.pmOrigin)&&x){}"#;
        let output = SourcepointIntegration::rewrite_script_content(input);

        assert!(
            output.contains("o.origin===a.params.pmOrigin||o.origin===location.origin)"),
            "minified guard should be rewritten. Got: {output}"
        );
    }

    #[test]
    fn rewrites_standalone_msg_origin_guard_to_accept_same_origin() {
        // The `wrapperMessagingWithoutDetection.js` shape guards on the single
        // `baseEndpoint`-derived `msgOrigin` value (no `pmOrigin` second clause).
        // Under first-party proxying that value is a path, so the same-origin
        // branch is needed for this wrapper to accept its iframe's messages too.
        let input = r#"function(e,t,n){if((e.origin===this.params.msgOrigin)&&("iframe"===this.params.type)){}}"#;
        let output = SourcepointIntegration::rewrite_script_content(input);

        assert_eq!(
            output,
            r#"function(e,t,n){if((e.origin===this.params.msgOrigin||e.origin===location.origin)&&("iframe"===this.params.type)){}}"#,
            "standalone msgOrigin guard should also accept same-origin messages"
        );
    }

    #[test]
    fn message_origin_guard_rewrite_does_not_double_match_combined_guard() {
        // The combined `msgOrigin || pmOrigin)` form must be rewritten exactly
        // once (anchored on the trailing `pmOrigin)`); the inner `msgOrigin`,
        // followed by `||` rather than `)`, must not be matched a second time.
        let input = concat!(
            r#"function(e){if((e.origin===a.params.msgOrigin"#,
            r#"||e.origin===a.params.pmOrigin)){}}"#,
        );
        let output = SourcepointIntegration::rewrite_script_content(input);

        assert_eq!(
            output,
            concat!(
                r#"function(e){if((e.origin===a.params.msgOrigin"#,
                r#"||e.origin===a.params.pmOrigin||e.origin===location.origin)){}}"#,
            ),
            "combined guard should gain exactly one same-origin branch"
        );
    }

    #[test]
    fn message_origin_guard_rewrite_matches_any_object_and_event_variable() {
        // The object holding pmOrigin and the event var can be minified to
        // anything; the rewrite must not depend on specific names. Covers a
        // bare `x.pmOrigin`, a different event var, and a deeper chain.
        let cases = [
            (
                r#"if((e.origin===x.pmOrigin)&&z){}"#,
                "e.origin===x.pmOrigin||e.origin===location.origin)",
            ),
            (
                r#"if((q.origin===y.pmOrigin)&&z){}"#,
                "q.origin===y.pmOrigin||q.origin===location.origin)",
            ),
            (
                r#"if((_e.origin===a.b.c.pmOrigin)&&z){}"#,
                "_e.origin===a.b.c.pmOrigin||_e.origin===location.origin)",
            ),
        ];
        for (input, expect) in cases {
            let output = SourcepointIntegration::rewrite_script_content(input);
            assert!(
                output.contains(expect),
                "guard with arbitrary identifiers should be rewritten. input={input} got={output}"
            );
        }
    }

    #[test]
    fn message_origin_guard_rewrite_leaves_unrelated_origin_checks_untouched() {
        let input = r#"if(e.origin===window.location.origin){accept()}"#;
        let output = SourcepointIntegration::rewrite_script_content(input);

        assert_eq!(
            output, input,
            "origin checks without the .pmOrigin guard anchor must be untouched"
        );
    }

    #[test]
    fn rewrites_root_absolute_asset_paths_in_html() {
        // Mirrors the privacy-manager iframe document (us_pm/index.html), whose
        // assets are referenced root-absolute and 404 when served first-party.
        let input = concat!(
            r#"<link rel="manifest" href="/manifest.json">"#,
            r#"<link href="/PrivacyManagerUS.b9d1f.css" rel="preload" as="style">"#,
            r#"<script src="/polyfills.01516.js"></script>"#,
            r#"<script src="/PrivacyManagerUS.89867.js"></script>"#,
        );
        let output = SourcepointIntegration::rewrite_html_content(input);

        assert_eq!(
            output,
            concat!(
                r#"<link rel="manifest" href="/integrations/sourcepoint/cdn/manifest.json">"#,
                r#"<link href="/integrations/sourcepoint/cdn/PrivacyManagerUS.b9d1f.css" rel="preload" as="style">"#,
                r#"<script src="/integrations/sourcepoint/cdn/polyfills.01516.js"></script>"#,
                r#"<script src="/integrations/sourcepoint/cdn/PrivacyManagerUS.89867.js"></script>"#,
            ),
            "root-absolute src/href should be prefixed with the CDN proxy path"
        );
    }

    #[test]
    fn html_rewrite_preserves_absolute_and_protocol_relative_urls() {
        // Absolute and protocol-relative URLs (and non-rooted relative paths)
        // must be left untouched — only root-absolute single-slash paths move.
        let input = concat!(
            r#"<script src="https://example.com/app.js"></script>"#,
            r#"<script src="//example.com/lib.js"></script>"#,
            r#"<link href="styles.css">"#,
        );
        let output = SourcepointIntegration::rewrite_html_content(input);

        assert_eq!(
            output, input,
            "absolute, protocol-relative, and relative URLs should be untouched"
        );
    }

    #[test]
    fn is_likely_html_path_matches_iframe_documents() {
        assert!(SourcepointIntegration::is_likely_html_path(
            "/us_pm/index.html"
        ));
        assert!(!SourcepointIntegration::is_likely_html_path(
            "/unified/4.40.1/PrivacyManagerUS.89867.js"
        ));
    }

    #[test]
    fn registers_sourcepoint_routes() {
        let mut settings = create_test_settings();
        settings
            .integrations
            .insert_config(SOURCEPOINT_INTEGRATION_ID, &json!({ "enabled": true }))
            .expect("should insert config");

        let registry = IntegrationRegistry::with_plan(
            &settings,
            Arc::new(
                crate::auction::compile_auction_plan(&settings)
                    .expect("should compile auction plan"),
            ),
        )
        .expect("should create registry");
        for method in [Method::GET, Method::POST, Method::HEAD, Method::OPTIONS] {
            assert!(
                registry.has_route(&method, "/integrations/sourcepoint/cdn/wrapper/v2/messages"),
                "should register {method} CDN proxy route"
            );
        }
    }

    #[test]
    fn attribute_rewriter_skips_when_rewrite_disabled() {
        let mut cfg = config(true);
        cfg.rewrite_sdk = false;
        let integration = SourcepointIntegration::new(Arc::new(cfg));

        assert!(
            !integration.handles_attribute("src"),
            "should not handle src when rewrite_sdk is false"
        );
        assert!(
            !integration.handles_attribute("href"),
            "should not handle href when rewrite_sdk is false"
        );
    }

    #[test]
    fn identifies_likely_javascript_paths() {
        assert!(SourcepointIntegration::is_likely_javascript_path(
            "/unified/4.40.1/gdpr-tcf.bundle.js"
        ));
        assert!(!SourcepointIntegration::is_likely_javascript_path(
            "/wrapper/v2/messages"
        ));
        assert!(SourcepointIntegration::is_likely_javascript_path(
            "/wrapperMessagingWithoutDetection.js"
        ));
        assert!(SourcepointIntegration::is_likely_javascript_path(
            "/module/sourcepoint.mjs"
        ));
        assert!(SourcepointIntegration::is_likely_javascript_path(
            "/mms/v2/get_site_data"
        ));
        assert!(!SourcepointIntegration::is_likely_javascript_path(
            "/mms/v2/get_site_data/other"
        ));
        assert!(!SourcepointIntegration::is_likely_javascript_path(
            "/consent/tcfv2"
        ));
    }

    #[test]
    fn is_dynamic_path_treats_only_known_asset_types_as_static() {
        for (path, dynamic) in [
            ("/unified/bundle", false),
            ("/wrapperMessagingWithoutDetection.js", false),
            ("/module/sourcepoint.mjs", false),
            ("/x.CSS", false),
            ("/a.png", false),
            ("/f.woff2", false),
            ("/wrapper/v2/meta-data", true),
            ("/consent/tcfv2", true),
            ("/mms/v2/get_site_data", true),
            ("/us_pm/index.html", true),
            ("/v2.1/messages", true),
            ("/", true),
        ] {
            assert_eq!(
                SourcepointIntegration::is_dynamic_path(path),
                dynamic,
                "should classify {path} as dynamic={dynamic}"
            );
        }
    }

    #[test]
    fn geo_override_falls_back_to_unknown_region_outside_the_us() {
        for (country, region, expected) in [
            ("de", Some("be"), Ok("DE-BE")),
            ("US", Some("US-CA"), Ok("US-CA")),
            ("DE", None, Ok("DE-XX")),
            ("DE", Some("FR-IDF"), Ok("DE-XX")),
            ("DE", Some("aol"), Ok("DE-XX")),
            ("US", None, Err(GeoCodeError::MissingRegion)),
            ("US", Some("CAL1"), Err(GeoCodeError::InvalidRegion)),
            ("US", Some("XX"), Err(GeoCodeError::MissingRegion)),
            ("US", Some("US-XX"), Err(GeoCodeError::MissingRegion)),
            ("US", Some("aol"), Err(GeoCodeError::MissingRegion)),
            ("US", Some("tx"), Ok("US-TX")),
            ("XX", Some("BE"), Err(GeoCodeError::InvalidCountry)),
        ] {
            let geo = GeoInfo::country_region(country, region.map(str::to_string));
            assert_eq!(
                sourcepoint_geo_override(&geo),
                expected.map(str::to_string),
                "should format country {country:?} and region {region:?}"
            );
        }
    }

    #[test]
    fn head_injector_emits_config_script_plus_trap_when_enabled() {
        let integration = SourcepointIntegration::new(Arc::new(config(true)));
        let document_state = IntegrationDocumentState::default();
        let ctx = IntegrationHtmlContext {
            request_host: "ts.example.com",
            request_scheme: "https",
            origin_host: "origin.example.com",
            document_state: &document_state,
        };

        let inserts = integration.head_inserts(&ctx);
        assert_eq!(
            inserts.len(),
            2,
            "should emit config plus trap script when enabled"
        );

        let config_script = &inserts[0];
        assert!(
            config_script
                .contains("window.__tsjs_sourcepoint={\"rewriteSdk\":true,\"syncConsent\":false}"),
            "should emit rewrite SDK config without consent sync: {config_script}"
        );

        let trap_script = &inserts[1];
        assert!(
            trap_script.starts_with("<script>") && trap_script.ends_with("</script>"),
            "should be wrapped in script tags: {trap_script}",
        );
        assert!(
            trap_script.contains("cdn.privacy-mgmt.com"),
            "should reference the CDN host to rewrite: {trap_script}",
        );
        assert!(
            trap_script.contains("/integrations/sourcepoint/cdn"),
            "should contain the first-party CDN prefix: {trap_script}",
        );
        assert!(
            trap_script.contains("try{") && trap_script.contains("catch(e)"),
            "should guard best-effort trap installation: {trap_script}",
        );
        assert!(
            trap_script.contains("console.warn"),
            "should log trap installation failures for observability: {trap_script}",
        );
        assert!(
            trap_script.contains("Object.defineProperty"),
            "should install a property trap on window._sp_: {trap_script}",
        );
        for config_field in ["baseEndpoint", "mmsDomain", "wrapperAPIOrigin", "cmpOrigin"] {
            assert!(
                trap_script.contains(&format!("o.config.{config_field}")),
                "should patch config field {config_field}: {trap_script}",
            );
        }
        assert!(
            trap_script.contains("o.metricUrl"),
            "should patch top-level metricUrl: {trap_script}",
        );
    }

    #[test]
    fn head_injector_returns_config_when_rewrite_disabled() {
        let mut cfg = config(true);
        cfg.rewrite_sdk = false;
        let integration = SourcepointIntegration::new(Arc::new(cfg));
        let document_state = IntegrationDocumentState::default();
        let ctx = IntegrationHtmlContext {
            request_host: "ts.prospecta.com",
            request_scheme: "https",
            origin_host: "origin.prospecta.com",
            document_state: &document_state,
        };

        let inserts = integration.head_inserts(&ctx);
        assert_eq!(
            inserts.len(),
            1,
            "should emit only config script when rewrite_sdk is false"
        );
        assert!(
            inserts[0]
                .contains("window.__tsjs_sourcepoint={\"rewriteSdk\":false,\"syncConsent\":false}"),
            "should flag rewriteSdk false"
        );
        assert!(
            !inserts[0].contains("Object.defineProperty"),
            "should not emit runtime trap when rewrite_sdk is disabled"
        );
    }

    #[test]
    fn head_injector_enables_consent_sync_only_with_an_identity_graph() {
        let integration = SourcepointIntegration::new(Arc::new(config(true)));
        let document_state = IntegrationDocumentState::default();
        document_state.get_or_insert_with(SOURCEPOINT_INTEGRATION_ID, || ConsentSyncAvailable);
        let ctx = IntegrationHtmlContext {
            request_host: "ts.example.com",
            request_scheme: "https",
            origin_host: "origin.example.com",
            document_state: &document_state,
        };

        let inserts = integration.head_inserts(&ctx);
        assert!(
            inserts[0]
                .contains("window.__tsjs_sourcepoint={\"rewriteSdk\":true,\"syncConsent\":true}"),
            "should enable consent sync where the deployment can reconcile it: {}",
            inserts[0]
        );
    }

    #[test]
    fn rejects_cdn_origin_outside_privacy_mgmt_domain() {
        let cfg = SourcepointConfig {
            enabled: true,
            rewrite_sdk: true,
            cdn_origin: "http://169.254.169.254".to_string(),
            auth_cookie_name: None,
            cache_ttl_seconds: default_cache_ttl(),
        };
        assert!(
            cfg.validate().is_err(),
            "should reject cdn_origin not on cdn.privacy-mgmt.com"
        );
    }

    #[test]
    fn rejects_cdn_origin_with_non_http_scheme() {
        let cfg = SourcepointConfig {
            enabled: true,
            rewrite_sdk: true,
            cdn_origin: "ftp://cdn.privacy-mgmt.com".to_string(),
            auth_cookie_name: None,
            cache_ttl_seconds: default_cache_ttl(),
        };
        assert!(cfg.validate().is_err(), "should reject non-HTTP(S) scheme");
    }

    #[test]
    fn rejects_cdn_origin_with_different_subdomain() {
        let cfg = SourcepointConfig {
            enabled: true,
            rewrite_sdk: true,
            cdn_origin: "https://cdn-eu.privacy-mgmt.com".to_string(),
            auth_cookie_name: None,
            cache_ttl_seconds: default_cache_ttl(),
        };
        assert!(
            cfg.validate().is_err(),
            "should reject subdomain other than cdn.privacy-mgmt.com"
        );
    }

    #[test]
    fn rejects_cdn_origin_with_path() {
        let cfg = SourcepointConfig {
            enabled: true,
            rewrite_sdk: true,
            cdn_origin: "https://cdn.privacy-mgmt.com/edge".to_string(),
            auth_cookie_name: None,
            cache_ttl_seconds: default_cache_ttl(),
        };
        assert!(
            cfg.validate().is_err(),
            "should reject path components in cdn_origin"
        );
    }

    #[test]
    fn rejects_cdn_origin_with_query() {
        let cfg = SourcepointConfig {
            enabled: true,
            rewrite_sdk: true,
            cdn_origin: "https://cdn.privacy-mgmt.com?edge=1".to_string(),
            auth_cookie_name: None,
            cache_ttl_seconds: default_cache_ttl(),
        };
        assert!(
            cfg.validate().is_err(),
            "should reject query strings in cdn_origin"
        );
    }

    #[test]
    fn rejects_cdn_origin_with_fragment() {
        let cfg = SourcepointConfig {
            enabled: true,
            rewrite_sdk: true,
            cdn_origin: "https://cdn.privacy-mgmt.com#edge".to_string(),
            auth_cookie_name: None,
            cache_ttl_seconds: default_cache_ttl(),
        };
        assert!(
            cfg.validate().is_err(),
            "should reject fragments in cdn_origin"
        );
    }

    #[test]
    fn accepts_valid_cdn_origin() {
        let cfg = SourcepointConfig {
            enabled: true,
            rewrite_sdk: true,
            cdn_origin: "https://cdn.privacy-mgmt.com".to_string(),
            auth_cookie_name: None,
            cache_ttl_seconds: default_cache_ttl(),
        };
        assert!(
            cfg.validate().is_ok(),
            "should accept cdn_origin on cdn.privacy-mgmt.com"
        );
    }

    #[test]
    fn accepts_http_cdn_origin() {
        let cfg = SourcepointConfig {
            enabled: true,
            rewrite_sdk: true,
            cdn_origin: "http://cdn.privacy-mgmt.com".to_string(),
            auth_cookie_name: None,
            cache_ttl_seconds: default_cache_ttl(),
        };
        assert!(
            cfg.validate().is_ok(),
            "should accept http scheme for cdn_origin"
        );
    }

    #[test]
    fn accepts_valid_auth_cookie_names() {
        for auth_cookie_name in ["sp_auth", "sp-auth_01"] {
            let cfg = SourcepointConfig {
                enabled: true,
                rewrite_sdk: true,
                cdn_origin: default_cdn_origin(),
                auth_cookie_name: Some(auth_cookie_name.to_string()),
                cache_ttl_seconds: default_cache_ttl(),
            };

            assert!(
                cfg.validate().is_ok(),
                "should accept valid auth_cookie_name: {auth_cookie_name}"
            );
        }
    }

    #[test]
    fn rejects_invalid_auth_cookie_names() {
        for auth_cookie_name in [
            "",
            "   ",
            " sp_auth",
            "sp_auth ",
            "sp;auth",
            "sp=auth",
            "sp.auth",
            "Domain",
            "path",
            "SameSite",
            "max-age",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ] {
            let cfg = SourcepointConfig {
                enabled: true,
                rewrite_sdk: true,
                cdn_origin: default_cdn_origin(),
                auth_cookie_name: Some(auth_cookie_name.to_string()),
                cache_ttl_seconds: default_cache_ttl(),
            };

            assert!(
                cfg.validate().is_err(),
                "should reject invalid auth_cookie_name: {auth_cookie_name:?}"
            );
        }
    }

    #[test]
    fn parses_bare_sourcepoint_host_references() {
        let parsed = parse_sourcepoint_url("cdn.privacy-mgmt.com/wrapper.js")
            .expect("should parse bare Sourcepoint host reference");

        assert_eq!(parsed.host_str(), Some(SOURCEPOINT_CDN_HOST));
        assert_eq!(parsed.path(), "/wrapper.js");
    }

    #[test]
    fn rejects_bare_host_prefix_spoofing() {
        assert_eq!(
            parse_sourcepoint_url("cdn.privacy-mgmt.com.evil.com/wrapper.js"),
            None,
            "should reject bare host strings that only prefix-match Sourcepoint"
        );
    }

    /// An empty JSON object body for scripted Sourcepoint API replies.
    fn empty_json_body() -> Vec<u8> {
        serde_json::to_vec(&json!({})).expect("should serialize an empty JSON object")
    }

    fn make_req(method: Method, url: &str) -> Request<EdgeBody> {
        http::Request::builder()
            .method(method)
            .uri(url)
            .body(EdgeBody::empty())
            .expect("should build test request")
    }

    fn make_resp_with_status(status: StatusCode) -> Response<EdgeBody> {
        http::Response::builder()
            .status(status)
            .body(EdgeBody::empty())
            .expect("should build test response")
    }

    fn get_header_str(
        resp: &Response<EdgeBody>,
        name: impl http::header::AsHeaderName,
    ) -> Option<&str> {
        resp.headers().get(name).and_then(|v| v.to_str().ok())
    }

    fn get_req_header_str(
        req: &Request<EdgeBody>,
        name: impl http::header::AsHeaderName,
    ) -> Option<&str> {
        req.headers().get(name).and_then(|v| v.to_str().ok())
    }

    fn set_header(
        resp: &mut Response<EdgeBody>,
        name: impl http::header::IntoHeaderName,
        value: &str,
    ) {
        resp.headers_mut().insert(
            name,
            HeaderValue::from_str(value).expect("should build header value"),
        );
    }

    fn set_req_header(
        req: &mut Request<EdgeBody>,
        name: impl http::header::IntoHeaderName,
        value: &str,
    ) {
        req.headers_mut().insert(
            name,
            HeaderValue::from_str(value).expect("should build header value"),
        );
    }

    fn take_body_bytes(resp: Response<EdgeBody>) -> Vec<u8> {
        resp.into_body()
            .into_bytes()
            .expect("should buffer the response body")
            .to_vec()
    }

    #[test]
    fn copy_headers_sets_x_forwarded_for_from_runtime_client_ip() {
        let integration = SourcepointIntegration::new(Arc::new(config(true)));
        let original_req = make_req(Method::GET, "https://publisher.example.com/sourcepoint");
        let mut proxy_req = make_req(Method::GET, "https://cdn.privacy-mgmt.com/wrapper.js");
        let client_ip = "203.0.113.10".parse().expect("should parse test IP");

        let forwarded_cookies =
            integration.copy_headers(Some(client_ip), &original_req, proxy_req.headers_mut());

        assert!(
            !forwarded_cookies,
            "should report no forwarded cookies when request has none"
        );
        assert_eq!(
            get_req_header_str(&proxy_req, "x-forwarded-for"),
            Some("203.0.113.10"),
            "should forward platform-provided client IP"
        );
    }

    #[test]
    fn copy_headers_forwards_preflight_headers() {
        let integration = SourcepointIntegration::new(Arc::new(config(true)));
        let mut original_req =
            make_req(Method::OPTIONS, "https://publisher.example.com/sourcepoint");
        set_req_header(&mut original_req, "access-control-request-method", "POST");
        set_req_header(
            &mut original_req,
            "access-control-request-headers",
            "Content-Type, X-Test",
        );
        let mut proxy_req = make_req(Method::OPTIONS, "https://cdn.privacy-mgmt.com/wrapper.js");

        integration.copy_headers(None, &original_req, proxy_req.headers_mut());

        assert_eq!(
            get_req_header_str(&proxy_req, "access-control-request-method"),
            Some("POST"),
            "should forward requested preflight method"
        );
        assert_eq!(
            get_req_header_str(&proxy_req, "access-control-request-headers"),
            Some("Content-Type, X-Test"),
            "should forward requested preflight headers"
        );
    }

    #[test]
    fn forwards_only_allowlisted_sourcepoint_cookies() {
        let integration = SourcepointIntegration::new(Arc::new(config(true)));
        let mut req = make_req(Method::GET, "https://publisher.example.com/sourcepoint");
        set_req_header(
            &mut req,
            header::COOKIE,
            "consentUUID=uuid123; session_id=secret; euconsent-v2=tcf; _sp_su=1; theme=dark",
        );

        assert_eq!(
            integration
                .filtered_sourcepoint_cookie_header(&req)
                .as_deref(),
            Some("consentUUID=uuid123; euconsent-v2=tcf; _sp_su=1"),
            "should forward only Sourcepoint cookie names"
        );
    }

    #[test]
    fn forwards_configured_auth_cookie_name() {
        let mut cfg = config(true);
        cfg.auth_cookie_name = Some("sp_auth".to_string());
        let integration = SourcepointIntegration::new(Arc::new(cfg));
        let mut req = make_req(Method::GET, "https://publisher.example.com/sourcepoint");
        set_req_header(
            &mut req,
            header::COOKIE,
            "sp_auth=token123; session_id=secret; consentUUID=uuid123",
        );

        assert_eq!(
            integration
                .filtered_sourcepoint_cookie_header(&req)
                .as_deref(),
            Some("sp_auth=token123; consentUUID=uuid123"),
            "should forward configured Sourcepoint auth cookie alongside built-in cookies"
        );
    }

    #[test]
    fn drops_unrelated_publisher_cookies_from_upstream_request() {
        let integration = SourcepointIntegration::new(Arc::new(config(true)));
        let mut req = make_req(Method::GET, "https://publisher.example.com/sourcepoint");
        set_req_header(&mut req, header::COOKIE, "session_id=secret; theme=dark");

        assert_eq!(
            integration.filtered_sourcepoint_cookie_header(&req),
            None,
            "should omit upstream Cookie header when no Sourcepoint cookies are present"
        );
    }

    #[test]
    fn apply_cache_headers_uses_private_no_store_for_cookie_setting_responses() {
        let integration = SourcepointIntegration::new(Arc::new(config(true)));
        let mut response = make_resp_with_status(StatusCode::OK);
        set_header(
            &mut response,
            header::SET_COOKIE,
            "consentUUID=uuid123; Path=/",
        );
        set_header(&mut response, header::CACHE_CONTROL, "public, max-age=3600");

        integration.apply_cache_headers(&mut response, false);

        assert_eq!(
            get_header_str(&response, header::CACHE_CONTROL),
            Some("private, no-store"),
            "should prevent public caching for cookie-setting responses"
        );
    }

    #[test]
    fn apply_cache_headers_uses_private_policy_when_cookies_were_forwarded() {
        let integration = SourcepointIntegration::new(Arc::new(config(true)));
        let mut response = make_resp_with_status(StatusCode::OK);

        integration.apply_cache_headers(&mut response, true);

        assert_eq!(
            get_header_str(&response, header::CACHE_CONTROL),
            Some("private, max-age=0"),
            "should not publicly cache responses that may vary by forwarded Cookie"
        );
    }

    #[test]
    fn apply_cache_headers_uses_public_default_without_forwarded_cookies() {
        let integration = SourcepointIntegration::new(Arc::new(config(true)));
        let mut response = make_resp_with_status(StatusCode::OK);

        integration.apply_cache_headers(&mut response, false);

        let expected_cache_control = format!("public, max-age={}", default_cache_ttl());
        assert_eq!(
            get_header_str(&response, header::CACHE_CONTROL),
            Some(expected_cache_control.as_str()),
            "should keep public default caching for non-personalized responses"
        );
    }

    #[test]
    fn rewrite_javascript_response_preserves_headers() {
        let integration = SourcepointIntegration::new(Arc::new(config(true)));
        let mut response = make_resp_with_status(StatusCode::OK);

        set_header(&mut response, header::VARY, "Accept-Encoding, Origin");
        set_header(
            &mut response,
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            "https://example.com",
        );
        set_header(&mut response, header::CONTENT_ENCODING, "gzip");
        set_header(&mut response, header::CONTENT_LENGTH, "4");
        set_header(&mut response, header::CACHE_CONTROL, "no-store");
        *response.body_mut() = EdgeBody::from(b"payload".to_vec());

        integration.rewrite_javascript_response(
            &mut response,
            "rewritten".to_string(),
            "/wrapper.js",
            false,
        );

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            get_header_str(&response, header::CONTENT_TYPE),
            Some("application/javascript; charset=utf-8")
        );
        let expected_cache_control = format!("public, max-age={}", default_cache_ttl());
        assert_eq!(
            get_header_str(&response, header::CACHE_CONTROL),
            Some(expected_cache_control.as_str())
        );
        assert_eq!(get_header_str(&response, header::VARY), Some("Origin"));
        assert_eq!(
            get_header_str(&response, header::ACCESS_CONTROL_ALLOW_ORIGIN),
            Some("https://example.com")
        );
        assert!(response.headers().get(header::CONTENT_ENCODING).is_none());
        assert!(response.headers().get(header::CONTENT_LENGTH).is_none());

        let body = take_body_bytes(response);
        assert_eq!(
            String::from_utf8(body).expect("should decode rewritten JavaScript response"),
            "rewritten"
        );
    }

    #[test]
    fn rewrite_javascript_response_uses_private_no_store_for_cookie_setting_responses() {
        let integration = SourcepointIntegration::new(Arc::new(config(true)));
        let mut response = make_resp_with_status(StatusCode::OK);
        set_header(
            &mut response,
            header::SET_COOKIE,
            "consentUUID=uuid123; Path=/",
        );
        set_header(&mut response, header::CACHE_CONTROL, "public, max-age=3600");
        *response.body_mut() = EdgeBody::from(b"payload".to_vec());

        integration.rewrite_javascript_response(
            &mut response,
            "rewritten".to_string(),
            "/wrapper.js",
            false,
        );

        assert_eq!(
            get_header_str(&response, header::CACHE_CONTROL),
            Some("private, no-store"),
            "should avoid public caching when rewritten response still sets cookies"
        );
        assert_eq!(
            get_header_str(&response, header::CONTENT_TYPE),
            Some("application/javascript; charset=utf-8")
        );
    }

    #[test]
    fn rewrite_javascript_response_removes_exact_accept_encoding_vary() {
        let integration = SourcepointIntegration::new(Arc::new(config(true)));
        let mut response = make_resp_with_status(StatusCode::OK);
        set_header(&mut response, header::VARY, "Accept-Encoding");
        *response.body_mut() = EdgeBody::from(b"payload".to_vec());

        integration.rewrite_javascript_response(
            &mut response,
            "rewritten".to_string(),
            "/wrapper.js",
            false,
        );

        assert!(
            response.headers().get(header::VARY).is_none(),
            "should remove stale Vary: Accept-Encoding after stripping content encoding"
        );
    }

    #[test]
    fn rewrite_html_response_preserves_upstream_cache_control() {
        let integration = SourcepointIntegration::new(Arc::new(config(true)));
        let mut response = make_resp_with_status(StatusCode::OK);
        set_header(&mut response, header::CONTENT_ENCODING, "gzip");
        set_header(&mut response, header::CONTENT_LENGTH, "4");
        set_header(&mut response, header::CACHE_CONTROL, "no-store");
        *response.body_mut() = EdgeBody::from(b"payload".to_vec());

        integration.rewrite_html_response(&mut response, "rewritten".to_string(), false);

        assert_eq!(
            get_header_str(&response, header::CACHE_CONTROL),
            Some("no-store"),
            "should preserve upstream Cache-Control for unversioned HTML documents"
        );
        assert_eq!(
            get_header_str(&response, header::CONTENT_TYPE),
            Some("text/html; charset=utf-8")
        );
        assert!(response.headers().get(header::CONTENT_ENCODING).is_none());
        assert!(response.headers().get(header::CONTENT_LENGTH).is_none());
        assert_eq!(
            String::from_utf8(take_body_bytes(response)).expect("should decode rewritten HTML"),
            "rewritten"
        );
    }

    #[test]
    fn rewrite_html_response_uses_private_policy_when_cookies_were_forwarded() {
        let integration = SourcepointIntegration::new(Arc::new(config(true)));
        let mut response = make_resp_with_status(StatusCode::OK);
        *response.body_mut() = EdgeBody::from(b"payload".to_vec());

        integration.rewrite_html_response(&mut response, "rewritten".to_string(), true);

        assert_eq!(
            get_header_str(&response, header::CACHE_CONTROL),
            Some("private, max-age=0"),
            "should not publicly cache HTML that may vary by forwarded Cookie"
        );
    }

    #[test]
    fn rewrite_html_response_uses_public_default_without_forwarded_cookies() {
        let integration = SourcepointIntegration::new(Arc::new(config(true)));
        let mut response = make_resp_with_status(StatusCode::OK);
        *response.body_mut() = EdgeBody::from(b"payload".to_vec());

        integration.rewrite_html_response(&mut response, "rewritten".to_string(), false);

        let expected_cache_control = format!("public, max-age={}", default_cache_ttl());
        assert_eq!(
            get_header_str(&response, header::CACHE_CONTROL),
            Some(expected_cache_control.as_str()),
            "should apply the public default when upstream omitted Cache-Control and no cookies were forwarded"
        );
    }

    #[test]
    fn rewrite_html_response_uses_private_no_store_for_cookie_setting_responses() {
        let integration = SourcepointIntegration::new(Arc::new(config(true)));
        let mut response = make_resp_with_status(StatusCode::OK);
        set_header(
            &mut response,
            header::SET_COOKIE,
            "consentUUID=uuid123; Path=/",
        );
        set_header(&mut response, header::CACHE_CONTROL, "public, max-age=3600");
        *response.body_mut() = EdgeBody::from(b"payload".to_vec());

        integration.rewrite_html_response(&mut response, "rewritten".to_string(), false);

        assert_eq!(
            get_header_str(&response, header::CACHE_CONTROL),
            Some("private, no-store"),
            "should avoid public caching when rewritten HTML still sets cookies"
        );
    }

    #[test]
    fn rewrites_single_quoted_origin_plus_unified_pattern() {
        let input = r#"return t.origin+'/unified/4.40.1/'}"#;
        let output = SourcepointIntegration::rewrite_script_content(input);

        assert_eq!(
            output, r#"return t.origin+'/integrations/sourcepoint/cdn/unified/4.40.1/'}"#,
            "should rewrite single-quoted unified path"
        );
    }

    #[test]
    fn rewrites_absolute_redirect_location() {
        let result = SourcepointIntegration::rewrite_redirect_location(
            "https://cdn.privacy-mgmt.com/consent/tcfv2?foo=bar",
            "https://cdn.privacy-mgmt.com/original",
        );
        assert_eq!(
            result.as_deref(),
            Some("/integrations/sourcepoint/cdn/consent/tcfv2?foo=bar"),
            "should rewrite absolute CDN redirect"
        );
    }

    #[test]
    fn rewrites_protocol_relative_redirect_location() {
        let result = SourcepointIntegration::rewrite_redirect_location(
            "//cdn.privacy-mgmt.com/consent/tcfv2",
            "https://cdn.privacy-mgmt.com/original",
        );
        assert_eq!(
            result.as_deref(),
            Some("/integrations/sourcepoint/cdn/consent/tcfv2"),
            "should rewrite protocol-relative CDN redirect"
        );
    }

    #[test]
    fn preserves_redirect_fragment_when_rewriting_location() {
        let result = SourcepointIntegration::rewrite_redirect_location(
            "https://cdn.privacy-mgmt.com/consent/tcfv2#hash",
            "https://cdn.privacy-mgmt.com/original",
        );
        assert_eq!(
            result.as_deref(),
            Some("/integrations/sourcepoint/cdn/consent/tcfv2#hash"),
            "should preserve fragment when rewriting redirect"
        );
    }

    #[test]
    fn ignores_redirect_to_other_host() {
        let result = SourcepointIntegration::rewrite_redirect_location(
            "https://example.com/other",
            "https://cdn.privacy-mgmt.com/original",
        );
        assert_eq!(result, None, "should not rewrite redirect to non-CDN host");
    }

    #[test]
    fn rewrites_relative_redirect_location() {
        let result = SourcepointIntegration::rewrite_redirect_location(
            "/consent/tcfv2/new-path",
            "https://cdn.privacy-mgmt.com/original",
        );
        assert_eq!(
            result.as_deref(),
            Some("/integrations/sourcepoint/cdn/consent/tcfv2/new-path"),
            "should rewrite relative redirect resolved against CDN base"
        );
    }

    #[test]
    fn sourcepoint_cdn_body_read_failures_map_to_statuses() {
        let settings = create_test_settings();
        let integration = SourcepointIntegration::new(Arc::new(config(true)));
        for case in body_read_failure_cases(INTEGRATION_MAX_BODY_BYTES) {
            let client = ScriptedHttpClient::forbidding();
            let services = build_services_with_outbound_client(&client, &TestClock::new());
            let (req, expectation) = case.into_request(
                http::Request::builder()
                    .method(http::Method::POST)
                    .uri("https://publisher.example.com/integrations/sourcepoint/cdn/asset"),
            );

            let outcome =
                futures::executor::block_on(integration.handle(&settings, &services, req));

            expectation.assert_outcome("Sourcepoint CDN", &outcome);
            client.assert_no_requests();
        }
    }
}
