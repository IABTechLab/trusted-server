//! `DataDome` integration for bot protection and security.
//!
//! This module provides transparent proxying for `DataDome`'s JavaScript tag and signal
//! collection API, enabling first-party bot protection while maintaining the permissionless
//! Trusted Server approach (no DNS/CNAME changes required).
//!
//! # Overview
//!
//! `DataDome` provides real-time bot protection and fraud prevention. This integration enables
//! first-party delivery of `DataDome`'s JavaScript SDK and signal collection through Trusted
//! Server, eliminating the need for DNS/CNAME configuration while improving protection against
//! ad blockers that may interfere with third-party scripts.
//!
//! # Benefits
//!
//! - **No DNS changes required**: Works immediately without CNAME setup
//! - **First-party context**: All traffic flows through the publisher's domain
//! - **Ad blocker resistance**: First-party scripts are less likely to be blocked
//! - **Automatic URL rewriting**: SDK scripts are transparently rewritten to use first-party paths
//!
//! # Configuration
//!
//! Add to `trusted-server.toml`:
//!
//! ```toml
//! [integrations.datadome]
//! enabled = true
//! sdk_origin = "https://js.datadome.co"        # SDK script origin
//! api_origin = "https://api-js.datadome.co"    # Signal collection API origin
//! cache_ttl_seconds = 3600                     # Cache TTL for tags.js (1 hour)
//! rewrite_sdk = true                           # Rewrite DataDome URLs in HTML
//! ```
//!
//! # Endpoints
//!
//! | Method | Path | Description |
//! |--------|------|-------------|
//! | `GET` | `/integrations/datadome/tags.js` | Proxies the `DataDome` SDK script |
//! | `GET/POST` | `/integrations/datadome/js/*` | Proxies signal collection API calls |
//!
//! # Request Flow
//!
//! 1. **SDK Loading**: Browser requests `/integrations/datadome/tags.js`
//! 2. **Proxy & Rewrite**: Trusted Server fetches from `js.datadome.co`, rewrites internal
//!    URLs to first-party paths using `DATADOME_URL_PATTERN`
//! 3. **Signal Collection**: SDK sends signals to `/integrations/datadome/js/`
//! 4. **Transparent Proxy**: Trusted Server forwards to `api-js.datadome.co`, returns response
//!
//! # HTML Attribute Rewriting
//!
//! When `rewrite_sdk = true`, the integration implements [`IntegrationAttributeRewriter`] to
//! automatically rewrite `DataDome` script URLs in HTML responses:
//!
//! - `<script src="https://js.datadome.co/tags.js">` becomes
//!   `<script src="/integrations/datadome/tags.js">`
//! - Handles both `src` and `href` attributes (for preload/prefetch links)

use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use edgezero_core::body::Body as EdgeBody;
use edgezero_core::outbound::ResponseDecoding;
use error_stack::{Report, ResultExt};
use http::header;
use http::{Method, StatusCode};
use regex::Regex;
use serde::Deserialize;
use serde_json::Value as JsonValue;
use url::Url;
use validator::Validate;

use crate::constants::ENV_FASTLY_IS_STAGING;
use crate::error::TrustedServerError;
use crate::http_util::read_request_body;
use crate::integrations::{
    AttributeRewriteAction, INTEGRATION_MAX_BODY_BYTES, IntegrationAttributeContext,
    IntegrationAttributeRewriter, IntegrationEndpoint, IntegrationHeadInjector,
    IntegrationHtmlContext, IntegrationProxy, IntegrationRegistration, IntegrationRequestFilter,
    RequestFilterDecision, RequestFilterInput, UPSTREAM_SDK_MAX_RESPONSE_BYTES,
};
use crate::outbound::{
    BUFFERED_TIMEOUT, DEFAULT_BUFFERED_RESPONSE_BYTES, OutboundRequestSource, buffered,
    outbound_error, outbound_request,
};
use crate::platform::RuntimeServices;
use crate::redacted::Redacted;
use crate::settings::{IntegrationConfig, Settings};

mod protection;
mod protection_scope;

pub use protection_scope::{
    ProtectionExclusionRuleConfig, ProtectionIpCidrSourceConfig, ProtectionMatcherConfig,
};

use protection_scope::ProtectionScope;

pub(crate) const DATADOME_INTEGRATION_ID: &str = "datadome";
pub(super) const MIN_TEST_BYPASS_CREDENTIAL_BYTES: usize = 32;
/// Fixed request header used by the staging-only protection test bypass.
pub(crate) const HEADER_DATADOME_TEST_BYPASS: &str = "x-ts-datadome-bypass";

/// Request marker indicating that Trusted Server should omit its automatic
/// `DataDome` client-side tag for the current response.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DataDomeClientTagSuppressed;

/// Regex pattern for matching and rewriting `DataDome` URLs in script content.
///
/// Pattern breakdown:
/// - `(['"])` - Capture group 1: opening quote (single or double)
/// - `(https?:)?` - Capture group 2: optional protocol (http: or https:)
/// - `(//)?` - Capture group 3: optional protocol-relative slashes
/// - `(api-)?` - Capture group 4: optional "api-" prefix for api-js.datadome.co
/// - `js\.datadome\.co` - Literal domain we're rewriting
/// - `(/[^'"]*)?` - Capture group 5: optional path (everything until closing quote)
/// - `(['"])` - Capture group 6: closing quote
///
/// This handles URLs like:
/// - `"https://js.datadome.co/tags.js"`
/// - `"https://api-js.datadome.co/js/check"`
/// - `'//js.datadome.co/js/check'`
/// - `"api-js.datadome.co/js/check"`
/// - `"js.datadome.co"`
static DATADOME_URL_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(['"])(https?:)?(//)?(api-)?js\.datadome\.co(/[^'"]*)?(['"])"#)
        .expect("DataDome URL rewrite regex should compile")
});

/// Temporary static-header bypass for server-side `DataDome` protection.
///
/// This is intended only for an access-controlled staging environment. A
/// matching `x-ts-datadome-bypass` header bypasses the server-side Protection
/// API and is removed before the publisher origin receives the request. The
/// credential itself is loaded from the Secret Store at runtime.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProtectionTestBypassConfig {
    /// Enables the bypass. Defaults to disabled when the section is present.
    #[serde(default)]
    pub enabled: bool,

    /// Deprecated feature-specific store selector accepted for migration only.
    #[serde(default)]
    pub credential_secret_store: Option<String>,

    /// Secret reference containing the bypass credential.
    ///
    /// Holds the store key name in app config and the resolved credential at
    /// runtime. Treat it as secret material after settings are built.
    #[serde(default)]
    pub credential_secret_name: Option<Redacted<String>>,
}

/// Configuration for `DataDome` integration.
#[derive(Debug, Clone, Deserialize, Validate)]
#[serde(deny_unknown_fields)]
pub struct DataDomeConfig {
    /// Enable/disable the integration
    #[serde(default = "default_enabled")]
    pub enabled: bool,

    /// Base URL for `DataDome` SDK script (default: <https://js.datadome.co>)
    /// Used for fetching and serving tags.js
    #[serde(default = "default_sdk_origin")]
    #[validate(url)]
    pub sdk_origin: String,

    /// Base URL for `DataDome` signal collection API (default: <https://api-js.datadome.co>)
    /// Used for proxying /js/* API requests
    #[serde(default = "default_api_origin")]
    #[validate(url)]
    pub api_origin: String,

    /// Cache TTL for tags.js in seconds (default: 3600 = 1 hour)
    #[serde(default = "default_cache_ttl")]
    #[validate(range(min = 60, max = 86400))]
    pub cache_ttl_seconds: u32,

    /// Whether to rewrite `DataDome` script URLs in HTML to first-party paths
    #[serde(default = "default_rewrite_sdk")]
    pub rewrite_sdk: bool,

    /// Whether to call `DataDome` Protection API before route matching.
    #[serde(default)]
    pub enable_protection: bool,

    /// Deprecated feature-specific store selector accepted for migration only.
    #[serde(default)]
    pub server_side_key_secret_store: Option<String>,

    /// Secret reference containing the `DataDome` server-side key.
    ///
    /// Holds the store key name in app config and the resolved key at runtime.
    /// Treat it as secret material after settings are built.
    #[serde(default)]
    pub server_side_key_secret_name: Option<Redacted<String>>,

    /// Base URL for the `DataDome` Protection API.
    #[serde(default = "default_protection_api_origin")]
    #[validate(url)]
    pub protection_api_origin: String,

    /// Total timeout for each Protection API call, in milliseconds.
    #[serde(default = "default_timeout_ms")]
    #[validate(range(min = 1, max = 10000))]
    pub timeout_ms: u32,

    /// HTTP methods excluded from Protection API validation.
    #[serde(
        default = "default_protection_excluded_methods",
        deserialize_with = "crate::settings::vec_from_seq_or_map"
    )]
    pub protection_excluded_methods: Vec<String>,

    /// Client autonomous system numbers excluded from Protection API validation.
    #[serde(default, deserialize_with = "crate::settings::vec_from_seq_or_map")]
    pub protection_excluded_asns: Vec<u32>,

    /// Client IP CIDR ranges excluded from Protection API validation.
    #[serde(default, deserialize_with = "crate::settings::vec_from_seq_or_map")]
    pub protection_excluded_ip_cidrs: Vec<String>,

    /// Config Store-backed client IP CIDR ranges excluded from Protection API validation.
    #[serde(default, deserialize_with = "crate::settings::vec_from_seq_or_map")]
    pub protection_excluded_ip_cidr_sources: Vec<ProtectionIpCidrSourceConfig>,

    /// Cache TTL for Config Store-backed IP CIDR lists, in seconds.
    #[serde(default = "default_protection_ip_list_cache_ttl_seconds")]
    #[validate(range(min = 1, max = 86400))]
    pub protection_ip_list_cache_ttl_seconds: u64,

    /// Structured exclusion rules for Protection API validation.
    #[serde(
        default = "default_protection_exclusion_rules",
        deserialize_with = "crate::settings::vec_from_seq_or_map"
    )]
    pub protection_exclusion_rules: Vec<ProtectionExclusionRuleConfig>,

    /// Temporary static-header bypass for access-controlled staging tests.
    #[serde(default)]
    pub protection_test_bypass: Option<ProtectionTestBypassConfig>,

    /// Reserved flag for future GraphQL payload extraction.
    #[serde(default)]
    pub enable_graphql_support: bool,

    /// `DataDome` client-side key used for auto-injecting the browser tag.
    #[serde(default)]
    pub client_side_key: String,

    /// Whether to auto-inject the `DataDome` browser tag when a client-side key exists.
    #[serde(default = "default_inject_client_side_tag")]
    pub inject_client_side_tag: bool,

    /// URL used for the injected `DataDome` browser tag.
    #[serde(default = "default_client_side_tag_url")]
    pub client_side_tag_url: String,

    /// Options assigned to `window.ddoptions` before loading the browser tag.
    #[serde(default = "default_client_side_configuration")]
    pub client_side_configuration: JsonValue,
}

fn default_enabled() -> bool {
    false
}

fn default_sdk_origin() -> String {
    "https://js.datadome.co".to_string()
}

fn default_api_origin() -> String {
    "https://api-js.datadome.co".to_string()
}

fn default_cache_ttl() -> u32 {
    3600
}

fn default_rewrite_sdk() -> bool {
    true
}

fn default_protection_api_origin() -> String {
    "https://api-fastly.datadome.co".to_string()
}

fn default_timeout_ms() -> u32 {
    1500
}

fn default_static_asset_exclusion_pattern() -> String {
    r"(?i)\.(avi|flv|mka|mkv|mov|mp4|mpeg|mpg|mp3|flac|ogg|ogm|opus|wav|webm|webp|bmp|gif|ico|jpeg|jpg|png|svg|svgz|swf|eot|otf|ttf|woff|woff2|css|less|js|map)$".to_string()
}

fn default_protection_excluded_methods() -> Vec<String> {
    vec!["OPTIONS".to_string()]
}

fn default_protection_ip_list_cache_ttl_seconds() -> u64 {
    300
}

fn default_protection_exclusion_rules() -> Vec<ProtectionExclusionRuleConfig> {
    vec![ProtectionExclusionRuleConfig {
        id: "default-static-assets".to_string(),
        enabled: true,
        methods: Vec::new(),
        matcher: ProtectionMatcherConfig::PathRegex {
            patterns: vec![default_static_asset_exclusion_pattern()],
        },
    }]
}

fn default_inject_client_side_tag() -> bool {
    true
}

fn default_client_side_tag_url() -> String {
    "/integrations/datadome/tags.js".to_string()
}

fn default_client_side_configuration() -> JsonValue {
    serde_json::json!({ "ajaxListenerPath": true })
}

fn is_unsafe_client_side_tag_path_char(ch: char) -> bool {
    ch.is_ascii_control() || ch.is_ascii_whitespace() || matches!(ch, '"' | '\'' | '<' | '>' | '`')
}

fn escape_html_attribute(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#x27;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

impl Default for DataDomeConfig {
    fn default() -> Self {
        Self {
            enabled: default_enabled(),
            sdk_origin: default_sdk_origin(),
            api_origin: default_api_origin(),
            cache_ttl_seconds: default_cache_ttl(),
            rewrite_sdk: default_rewrite_sdk(),
            enable_protection: false,
            server_side_key_secret_store: None,
            server_side_key_secret_name: None,
            protection_api_origin: default_protection_api_origin(),
            timeout_ms: default_timeout_ms(),
            protection_excluded_methods: default_protection_excluded_methods(),
            protection_excluded_asns: Vec::new(),
            protection_excluded_ip_cidrs: Vec::new(),
            protection_excluded_ip_cidr_sources: Vec::new(),
            protection_ip_list_cache_ttl_seconds: default_protection_ip_list_cache_ttl_seconds(),
            protection_exclusion_rules: default_protection_exclusion_rules(),
            protection_test_bypass: None,
            enable_graphql_support: false,
            client_side_key: String::new(),
            inject_client_side_tag: default_inject_client_side_tag(),
            client_side_tag_url: default_client_side_tag_url(),
            client_side_configuration: default_client_side_configuration(),
        }
    }
}

impl IntegrationConfig for DataDomeConfig {
    fn is_enabled(&self) -> bool {
        self.enabled
    }
}

/// `DataDome` integration implementation.
pub struct DataDomeIntegration {
    config: DataDomeConfig,
    protection_scope: ProtectionScope,
}

impl DataDomeIntegration {
    #[cfg(test)]
    fn new(config: DataDomeConfig) -> Arc<Self> {
        Self::try_new(config).expect("should create DataDome integration")
    }

    fn try_new(mut config: DataDomeConfig) -> Result<Arc<Self>, Report<TrustedServerError>> {
        if config.server_side_key_secret_store.take().is_some() {
            log::warn!(
                "DataDome server_side_key_secret_store is deprecated and ignored; static credentials resolve through the default app-config secret store"
            );
        }
        config.server_side_key_secret_name =
            config.server_side_key_secret_name.take().and_then(|value| {
                let value = value.expose().trim().to_string();
                (!value.is_empty()).then(|| Redacted::new(value))
            });
        config.protection_api_origin = config.protection_api_origin.trim().to_string();
        config.client_side_tag_url = config.client_side_tag_url.trim().to_string();
        if let Some(bypass) = &mut config.protection_test_bypass
            && bypass.credential_secret_store.take().is_some()
        {
            log::warn!(
                "DataDome credential_secret_store is deprecated and ignored; static credentials resolve through the default app-config secret store"
            );
        }

        if config.enable_protection {
            if config.server_side_key_secret_name.is_none() {
                return Err(Report::new(Self::error(
                    "server_side_key_secret_name is required when enable_protection is true",
                )));
            }
            Self::validate_protection_api_origin(&config.protection_api_origin)?;
        }
        Self::validate_protection_test_bypass(&config)?;

        if config.inject_client_side_tag {
            Self::validate_client_side_tag_url(&config.client_side_tag_url)?;
        }

        if config.enable_graphql_support {
            log::warn!("[datadome] enable_graphql_support is reserved and ignored in v1");
        }

        let protection_scope = ProtectionScope::compile(&config)?;

        Ok(Arc::new(Self {
            config,
            protection_scope,
        }))
    }

    fn validate_protection_api_origin(origin: &str) -> Result<(), Report<TrustedServerError>> {
        let parsed = Url::parse(origin).map_err(|err| {
            Report::new(Self::error(format!("Invalid protection_api_origin: {err}")))
        })?;

        if !parsed.scheme().eq_ignore_ascii_case("https") {
            return Err(Report::new(Self::error(
                "protection_api_origin must use https when enable_protection is true",
            )));
        }
        if parsed.host_str().is_none() {
            return Err(Report::new(Self::error(
                "protection_api_origin must include a host",
            )));
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(Report::new(Self::error(
                "protection_api_origin must not include credentials",
            )));
        }
        if !matches!(parsed.path(), "" | "/")
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err(Report::new(Self::error(
                "protection_api_origin must be an origin URL without path, query, or fragment",
            )));
        }

        Ok(())
    }

    /// Validates `DataDome` configuration before runtime registration.
    ///
    /// # Errors
    ///
    /// Returns an error when protection, bypass, or client-tag configuration is
    /// invalid.
    pub(crate) fn validate_config_for_startup(
        config: DataDomeConfig,
    ) -> Result<(), Report<TrustedServerError>> {
        Self::try_new(config).map(|_| ())
    }

    pub(crate) fn validate_config_for_deploy(
        config: DataDomeConfig,
    ) -> Result<(), Report<TrustedServerError>> {
        Self::try_new(config).map(|_| ())
    }

    fn active_protection_test_bypass(&self) -> Option<&ProtectionTestBypassConfig> {
        if crate::runtime_env!(ENV_FASTLY_IS_STAGING).as_deref() != Ok("1") {
            return None;
        }

        self.config
            .protection_test_bypass
            .as_ref()
            .filter(|bypass| bypass.enabled)
    }

    fn validate_protection_test_bypass(
        config: &DataDomeConfig,
    ) -> Result<(), Report<TrustedServerError>> {
        let Some(bypass) = config
            .protection_test_bypass
            .as_ref()
            .filter(|bypass| bypass.enabled)
        else {
            return Ok(());
        };

        if !config.enable_protection {
            return Err(Report::new(Self::error(
                "protection_test_bypass requires enable_protection to be true",
            )));
        }
        if bypass
            .credential_secret_name
            .as_ref()
            .is_none_or(|credential| credential.expose().is_empty())
        {
            return Err(Report::new(Self::error(
                "protection_test_bypass credential_secret_name is required when enabled",
            )));
        }

        Ok(())
    }

    fn validate_client_side_tag_url(tag_url: &str) -> Result<(), Report<TrustedServerError>> {
        if tag_url.starts_with('/') && !tag_url.starts_with("//") {
            if tag_url.chars().any(is_unsafe_client_side_tag_path_char) {
                return Err(Report::new(Self::error(
                    "client_side_tag_url root-relative paths must not include unsafe characters",
                )));
            }
            return Ok(());
        }

        let parsed = Url::parse(tag_url).map_err(|err| {
            Report::new(Self::error(format!("Invalid client_side_tag_url: {err}")))
        })?;

        if !parsed.scheme().eq_ignore_ascii_case("https") {
            return Err(Report::new(Self::error(
                "client_side_tag_url must be root-relative or use https",
            )));
        }
        if parsed.host_str().is_none() {
            return Err(Report::new(Self::error(
                "client_side_tag_url must include a host when absolute",
            )));
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(Report::new(Self::error(
                "client_side_tag_url must not include credentials",
            )));
        }

        Ok(())
    }

    fn error(message: impl Into<String>) -> TrustedServerError {
        TrustedServerError::Integration {
            integration: DATADOME_INTEGRATION_ID.to_string(),
            message: message.into(),
        }
    }

    /// Rewrite `DataDome` API URLs in the tags.js script to use first-party paths.
    ///
    /// `DataDome`'s script contains hardcoded references like:
    /// - `js.datadome.co/tags.js` for SDK script
    /// - `api-js.datadome.co/js/` for signal collection API
    /// - `js.datadome.co` as bare domain references
    ///
    /// We rewrite these to root-relative paths like `/integrations/datadome/...` so all traffic
    /// flows through Trusted Server. Root-relative paths work correctly regardless of the
    /// current page path.
    ///
    /// Uses the static [`DATADOME_URL_PATTERN`] regex to handle all URL variants:
    /// - Absolute URLs: `https://js.datadome.co/path` or `https://api-js.datadome.co/path`
    /// - Protocol-relative: `//js.datadome.co/path` or `//api-js.datadome.co/path`
    /// - Bare domain: `js.datadome.co/path` or `api-js.datadome.co/path`
    /// - All quote styles: `"..."` and `'...'`
    fn rewrite_script_content(&self, content: &str) -> String {
        DATADOME_URL_PATTERN
            .replace_all(content, |caps: &regex::Captures| {
                let open_quote = &caps[1];
                let path = caps.get(5).map_or("", |m| m.as_str());
                let close_quote = &caps[6];

                // Rewrite to root-relative first-party paths
                // The path already includes the leading slash if present
                if path.is_empty() {
                    // Bare domain reference: "js.datadome.co" or "api-js.datadome.co"
                    format!("{}/integrations/datadome{}", open_quote, close_quote)
                } else {
                    // Domain with path: "js.datadome.co/js/check" or "api-js.datadome.co/js/check"
                    format!(
                        "{}/integrations/datadome{}{}",
                        open_quote, path, close_quote
                    )
                }
            })
            .into_owned()
    }

    /// Build target URL for proxying SDK requests to `DataDome` (js.datadome.co).
    fn build_sdk_url(&self, path: &str, query: Option<&str>) -> String {
        let base = self.config.sdk_origin.trim_end_matches('/');
        match query {
            Some(q) => format!("{}{}?{}", base, path, q),
            None => format!("{}{}", base, path),
        }
    }

    /// Build target URL for proxying API requests to `DataDome` (api-js.datadome.co).
    fn build_api_url(&self, path: &str, query: Option<&str>) -> String {
        let base = self.config.api_origin.trim_end_matches('/');
        match query {
            Some(q) => format!("{}{}?{}", base, path, q),
            None => format!("{}{}", base, path),
        }
    }

    /// Handle the /tags.js endpoint - fetch and rewrite the `DataDome` SDK.
    async fn handle_tags_js(
        &self,
        services: &RuntimeServices,
        req: http::Request<EdgeBody>,
    ) -> Result<http::Response<EdgeBody>, Report<TrustedServerError>> {
        let target_url = self.build_sdk_url("/tags.js", req.uri().query());

        log::info!("[datadome] Fetching tags.js from {}", target_url);

        let fetch_failed = || Self::error("Failed to fetch tags.js from DataDome");
        let mut backend_req = outbound_request(Method::GET, &target_url)
            .and_then(|request| request.header(header::ACCEPT, "application/javascript, */*"))
            .map_err(|error| {
                outbound_error(
                    error,
                    Self::error("Failed to build DataDome SDK request"),
                    OutboundRequestSource::Internal,
                )
            })?;

        // Copy relevant headers from original request
        if let Some(ua) = req.headers().get(header::USER_AGENT) {
            backend_req
                .headers_mut()
                .insert(header::USER_AGENT, ua.clone());
        }

        let backend_resp = services
            .outbound_client()
            .send(buffered(
                backend_req,
                BUFFERED_TIMEOUT,
                UPSTREAM_SDK_MAX_RESPONSE_BYTES,
                ResponseDecoding::Decode,
            ))
            .await
            .map_err(|error| {
                outbound_error(error, fetch_failed(), OutboundRequestSource::Internal)
            })?;

        if backend_resp.status() != StatusCode::OK {
            log::warn!(
                "[datadome] tags.js fetch returned status {}",
                backend_resp.status()
            );
            return backend_resp.into_response().map_err(|error| {
                outbound_error(error, fetch_failed(), OutboundRequestSource::Internal)
            });
        }

        // Read and rewrite the script content
        let cors_header = backend_resp
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .cloned();
        let body = backend_resp
            .into_bytes_bounded(UPSTREAM_SDK_MAX_RESPONSE_BYTES)
            .await
            .map_err(|error| {
                outbound_error(error, fetch_failed(), OutboundRequestSource::Internal)
            })?;
        let rewritten = self.rewrite_script_content(&String::from_utf8_lossy(&body));

        // Build response with caching headers
        let mut response = http::Response::builder()
            .status(StatusCode::OK)
            .header(
                header::CONTENT_TYPE,
                "application/javascript; charset=utf-8",
            )
            .header(
                header::CACHE_CONTROL,
                format!("public, max-age={}", self.config.cache_ttl_seconds),
            )
            .body(EdgeBody::from(rewritten.into_bytes()))
            .change_context(Self::error("Failed to build DataDome SDK response"))?;

        // Copy CORS headers if present
        if let Some(cors) = cors_header {
            response
                .headers_mut()
                .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, cors);
        }

        Ok(response)
    }

    /// Handle the /js/* signal collection endpoint - proxy pass-through to api-js.datadome.co.
    async fn handle_js_api(
        &self,
        services: &RuntimeServices,
        req: http::Request<EdgeBody>,
    ) -> Result<http::Response<EdgeBody>, Report<TrustedServerError>> {
        let (parts, body) = req.into_parts();
        let original_path = parts.uri.path().to_string();

        // Strip our prefix to get the DataDome path
        let datadome_path = original_path
            .strip_prefix("/integrations/datadome")
            .unwrap_or(&original_path);

        // Use api_origin (api-js.datadome.co) for signal collection requests
        let target_url = self.build_api_url(datadome_path, parts.uri.query());

        log::info!(
            "[datadome] Proxying signal request to {} (method: {})",
            target_url,
            parts.method,
        );

        let request_body = if parts.method == Method::POST || parts.method == Method::PUT {
            let bytes = read_request_body(&parts.headers, body, INTEGRATION_MAX_BODY_BYTES).await?;
            EdgeBody::from(bytes)
        } else {
            EdgeBody::empty()
        };

        let proxy_failed = || Self::error("Failed to proxy signal request to DataDome");
        let mut backend_req = outbound_request(parts.method.clone(), &target_url)
            .map_err(|error| {
                outbound_error(
                    error,
                    Self::error("Failed to build DataDome API request"),
                    OutboundRequestSource::Internal,
                )
            })?
            .body(request_body);

        // Copy relevant headers from the original client request.
        // CONTENT_LENGTH is intentionally omitted: the body is re-materialized
        // via read_request_body, so its length may differ from the original.
        let headers_to_copy = [
            header::USER_AGENT,
            header::ACCEPT,
            header::ACCEPT_LANGUAGE,
            header::ACCEPT_ENCODING,
            header::CONTENT_TYPE,
            header::ORIGIN,
            header::REFERER,
        ];

        for h in &headers_to_copy {
            if let Some(value) = parts.headers.get(h) {
                backend_req.headers_mut().insert(h, value.clone());
            }
        }

        let backend_resp = services
            .outbound_client()
            .send(buffered(
                backend_req,
                BUFFERED_TIMEOUT,
                DEFAULT_BUFFERED_RESPONSE_BYTES,
                ResponseDecoding::Original,
            ))
            .await
            .map_err(|error| {
                outbound_error(error, proxy_failed(), OutboundRequestSource::Internal)
            })?;

        log::info!(
            "[datadome] Signal request returned status {}",
            backend_resp.status()
        );

        backend_resp
            .into_response()
            .map_err(|error| outbound_error(error, proxy_failed(), OutboundRequestSource::Internal))
    }

    /// Extract the path portion after the `DataDome` domain from a URL.
    ///
    /// Returns the path (including leading slash) or `/tags.js` as default.
    fn extract_datadome_path(url: &str) -> &str {
        url.split_once("js.datadome.co")
            .and_then(|(_, after)| {
                if after.starts_with('/') {
                    Some(after)
                } else {
                    None
                }
            })
            .unwrap_or("/tags.js")
    }
}

#[async_trait(?Send)]
impl IntegrationProxy for DataDomeIntegration {
    fn integration_name(&self) -> &'static str {
        DATADOME_INTEGRATION_ID
    }

    fn routes(&self) -> Vec<IntegrationEndpoint> {
        vec![
            // SDK script endpoint
            self.get("/tags.js"),
            // Signal collection API - all methods
            // Need both exact /js/ and wildcard /js/* since matchit's {*rest} requires content
            self.get("/js/"),
            self.get("/js/*"),
            self.post("/js/"),
            self.post("/js/*"),
        ]
    }

    async fn handle(
        &self,
        _settings: &Settings,
        services: &RuntimeServices,
        req: http::Request<EdgeBody>,
    ) -> Result<http::Response<EdgeBody>, Report<TrustedServerError>> {
        let path = req.uri().path().to_string();

        if path == "/integrations/datadome/tags.js" {
            self.handle_tags_js(services, req).await
        } else if path.starts_with("/integrations/datadome/js/") {
            self.handle_js_api(services, req).await
        } else {
            Err(Report::new(Self::error(format!(
                "Unknown DataDome route: {}",
                path
            ))))
        }
    }
}

#[async_trait(?Send)]
impl IntegrationRequestFilter for DataDomeIntegration {
    fn integration_id(&self) -> &'static str {
        DATADOME_INTEGRATION_ID
    }

    async fn filter_request(
        &self,
        input: RequestFilterInput<'_>,
    ) -> Result<RequestFilterDecision, Report<TrustedServerError>> {
        Ok(self.filter_protection_request(input).await)
    }
}

impl IntegrationHeadInjector for DataDomeIntegration {
    fn integration_id(&self) -> &'static str {
        DATADOME_INTEGRATION_ID
    }

    fn head_inserts(&self, ctx: &IntegrationHtmlContext<'_>) -> Vec<String> {
        if ctx
            .document_state
            .get::<DataDomeClientTagSuppressed>(DATADOME_INTEGRATION_ID)
            .is_some()
        {
            return Vec::new();
        }

        if !self.config.inject_client_side_tag || self.config.client_side_key.trim().is_empty() {
            return Vec::new();
        }

        let key = serde_json::to_string(&self.config.client_side_key)
            .unwrap_or_else(|err| {
                log::warn!("[datadome] Failed to serialize client-side key: {err}");
                "\"\"".to_string()
            })
            .replace("</", "<\\/");
        let tag_url = escape_html_attribute(&self.config.client_side_tag_url);
        let options = serde_json::to_string(&self.config.client_side_configuration)
            .unwrap_or_else(|err| {
                log::warn!("[datadome] Failed to serialize client-side configuration: {err}");
                "{}".to_string()
            })
            .replace("</", "<\\/");

        vec![format!(
            "<script>window.ddjskey={key};window.ddoptions={options};</script><script src=\"{tag_url}\" async></script>"
        )]
    }
}

impl IntegrationAttributeRewriter for DataDomeIntegration {
    fn integration_id(&self) -> &'static str {
        DATADOME_INTEGRATION_ID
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
        // Check if this is a DataDome script URL
        let is_datadome =
            attr_value.contains("js.datadome.co") || attr_value.contains("datadome.co/tags.js");

        if !is_datadome {
            return AttributeRewriteAction::Keep;
        }

        let path = Self::extract_datadome_path(attr_value);
        // Root-relative so the browser resolves it against the page host.
        // Note: a page-level `<base href>` participates in this resolution, so
        // on pages that set an external base URL these resolve against that base
        // rather than the address-bar origin — an accepted tradeoff, matching
        // GTM/Didomi/Testlight which are also relative.
        let new_url = format!("/integrations/datadome{path}");

        log::info!(
            "[datadome] Rewriting script src from {} to {}",
            attr_value,
            new_url
        );

        AttributeRewriteAction::Replace(new_url)
    }
}

fn build(
    settings: &Settings,
) -> Result<Option<Arc<DataDomeIntegration>>, Report<TrustedServerError>> {
    let Some(config) = settings.integration_config::<DataDomeConfig>(DATADOME_INTEGRATION_ID)?
    else {
        log::debug!("[datadome] Integration disabled or not configured");
        return Ok(None);
    };

    let integration = DataDomeIntegration::try_new(config)?;
    let protection_test_bypass_configured = integration
        .config
        .protection_test_bypass
        .as_ref()
        .is_some_and(|bypass| bypass.enabled);
    let protection_test_bypass_active = integration.active_protection_test_bypass().is_some();
    if protection_test_bypass_configured && !protection_test_bypass_active {
        log::warn!(
            "[datadome] DataDome test bypass is configured but inactive because FASTLY_IS_STAGING is not 1"
        );
    }
    log::info!(
        "[datadome] Registering integration (sdk_origin: {}, rewrite_sdk: {}, enable_protection: {}, protection_test_bypass: {})",
        integration.config.sdk_origin,
        integration.config.rewrite_sdk,
        integration.config.enable_protection,
        if protection_test_bypass_active {
            "active"
        } else if protection_test_bypass_configured {
            "configured-inactive"
        } else {
            "disabled"
        },
    );

    Ok(Some(integration))
}

/// Register the `DataDome` integration with Trusted Server.
///
/// # Errors
///
/// Returns an error when the `DataDome` integration is enabled with invalid
/// configuration.
pub fn register(
    settings: &Settings,
) -> Result<Option<IntegrationRegistration>, Report<TrustedServerError>> {
    let Some(integration) = build(settings)? else {
        return Ok(None);
    };

    let mut builder = IntegrationRegistration::builder(DATADOME_INTEGRATION_ID)
        .with_proxy(integration.clone())
        .with_attribute_rewriter(integration.clone())
        .with_head_injector(integration.clone());

    if integration.config.enable_protection {
        builder = builder.with_request_filter(integration);
    }

    Ok(Some(builder.build()))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use edgezero_core::outbound::{OutboundCachePolicy, ResponseDecoding, ResponseMode};

    use super::*;
    use crate::outbound::{BUFFERED_TIMEOUT, DEFAULT_BUFFERED_RESPONSE_BYTES};
    use crate::platform::test_support::build_services_with_outbound_client;
    use crate::test_support::body_read::body_read_failure_cases;
    use crate::test_support::scripted_client::{
        ExpectedTransport, ScriptedHttpClient, ScriptedReply, TestClock,
    };
    use crate::test_support::tests::create_test_settings;

    fn test_config() -> DataDomeConfig {
        DataDomeConfig {
            enabled: true,
            sdk_origin: "https://js.datadome.co".to_string(),
            api_origin: "https://api-js.datadome.co".to_string(),
            cache_ttl_seconds: 3600,
            rewrite_sdk: true,
            server_side_key_secret_name: Some(Redacted::new("server-side-key".to_string())),
            ..DataDomeConfig::default()
        }
    }

    #[test]
    fn rewrite_script_content() {
        let integration = DataDomeIntegration::new(test_config());

        let original = r#"
            var endpoint = "js.datadome.co/js/";
            var endpoint2 = "https://js.datadome.co/js/endpoint";
            var host = "js.datadome.co";
        "#;

        let rewritten = integration.rewrite_script_content(original);

        // All URLs should be rewritten to root-relative /integrations/datadome/...
        assert!(
            rewritten.contains("\"/integrations/datadome/js/\""),
            "Bare domain with path should be rewritten to root-relative. Got: {}",
            rewritten
        );
        assert!(
            rewritten.contains("\"/integrations/datadome/js/endpoint\""),
            "Absolute URL should be rewritten to root-relative. Got: {}",
            rewritten
        );
        assert!(
            rewritten.contains("\"/integrations/datadome\""),
            "Bare domain should be rewritten to root-relative. Got: {}",
            rewritten
        );
        // Original domain should not appear
        assert!(
            !rewritten.contains("js.datadome.co"),
            "Original domain should be replaced. Got: {}",
            rewritten
        );
    }

    #[test]
    fn rewrite_script_content_all_url_formats() {
        let integration = DataDomeIntegration::new(test_config());

        // Test all URL format variations
        let original = r#"
            var a = "js.datadome.co/js/check";
            var b = 'js.datadome.co/js/check';
            var c = "//js.datadome.co/js/check";
            var d = '//js.datadome.co/js/check';
            var e = "https://js.datadome.co/js/check";
            var f = 'https://js.datadome.co/js/check';
            var g = "http://js.datadome.co/js/check";
            var h = "js.datadome.co";
            var i = 'js.datadome.co';
        "#;

        let rewritten = integration.rewrite_script_content(original);

        // Check each format is rewritten correctly to root-relative paths
        assert!(rewritten.contains(r#"var a = "/integrations/datadome/js/check""#));
        assert!(rewritten.contains(r#"var b = '/integrations/datadome/js/check'"#));
        assert!(rewritten.contains(r#"var c = "/integrations/datadome/js/check""#));
        assert!(rewritten.contains(r#"var d = '/integrations/datadome/js/check'"#));
        assert!(rewritten.contains(r#"var e = "/integrations/datadome/js/check""#));
        assert!(rewritten.contains(r#"var f = '/integrations/datadome/js/check'"#));
        assert!(rewritten.contains(r#"var g = "/integrations/datadome/js/check""#));
        assert!(rewritten.contains(r#"var h = "/integrations/datadome""#));
        assert!(rewritten.contains(r#"var i = '/integrations/datadome'"#));

        // No original domain should remain
        assert!(!rewritten.contains("js.datadome.co"));
    }

    #[test]
    fn rewrite_script_content_preserves_non_datadome_urls() {
        let integration = DataDomeIntegration::new(test_config());

        let original = r#"
            var other = "https://example.com/some/path";
            var datadome = "https://js.datadome.co/js/check";
            var text = "This mentions js.datadome.co in text";
        "#;

        let rewritten = integration.rewrite_script_content(original);

        // Non-DataDome URLs should be preserved
        assert!(rewritten.contains(r#""https://example.com/some/path""#));
        // DataDome URL should be rewritten to root-relative path
        assert!(rewritten.contains(r#""/integrations/datadome/js/check""#));
        // Plain text mention (not in quotes as URL) should be preserved
        // The regex only matches quoted strings, so inline text is untouched
        assert!(rewritten.contains("mentions js.datadome.co in text"));
    }

    #[test]
    fn rewrite_script_content_api_js_subdomain() {
        let integration = DataDomeIntegration::new(test_config());

        // Test api-js.datadome.co URLs (signal collection API)
        let original = r#"
            var apiEndpoint = "https://api-js.datadome.co/js/";
            var apiCheck = "api-js.datadome.co/js/check";
            var apiProtocolRelative = "//api-js.datadome.co/js/signal";
            var sdkUrl = "https://js.datadome.co/tags.js";
        "#;

        let rewritten = integration.rewrite_script_content(original);

        // api-js.datadome.co URLs should be rewritten to root-relative paths
        assert!(
            rewritten.contains(r#""/integrations/datadome/js/""#),
            "Absolute api-js URL should be rewritten. Got: {}",
            rewritten
        );
        assert!(
            rewritten.contains(r#""/integrations/datadome/js/check""#),
            "Bare api-js URL should be rewritten. Got: {}",
            rewritten
        );
        assert!(
            rewritten.contains(r#""/integrations/datadome/js/signal""#),
            "Protocol-relative api-js URL should be rewritten. Got: {}",
            rewritten
        );
        // js.datadome.co should also be rewritten
        assert!(
            rewritten.contains(r#""/integrations/datadome/tags.js""#),
            "SDK URL should be rewritten. Got: {}",
            rewritten
        );

        // No original DataDome domains should remain
        assert!(
            !rewritten.contains("api-js.datadome.co"),
            "api-js.datadome.co should be replaced. Got: {}",
            rewritten
        );
        assert!(
            !rewritten.contains("js.datadome.co"),
            "js.datadome.co should be replaced. Got: {}",
            rewritten
        );
    }

    #[test]
    fn build_sdk_url() {
        let integration = DataDomeIntegration::new(test_config());

        assert_eq!(
            integration.build_sdk_url("/tags.js", None),
            "https://js.datadome.co/tags.js"
        );

        assert_eq!(
            integration.build_sdk_url("/tags.js", Some("key=abc")),
            "https://js.datadome.co/tags.js?key=abc"
        );
    }

    #[test]
    fn build_api_url() {
        let integration = DataDomeIntegration::new(test_config());

        assert_eq!(
            integration.build_api_url("/js/check", None),
            "https://api-js.datadome.co/js/check"
        );

        assert_eq!(
            integration.build_api_url("/js/check", Some("foo=bar")),
            "https://api-js.datadome.co/js/check?foo=bar"
        );
    }

    fn html_context_for_tests(
        document_state: &crate::integrations::IntegrationDocumentState,
    ) -> IntegrationHtmlContext<'_> {
        IntegrationHtmlContext {
            request_host: "publisher.example.com",
            request_scheme: "https",
            origin_host: "origin.example.com",
            document_state,
        }
    }

    #[test]
    fn protection_secrets_are_absent_by_default() {
        let config = DataDomeConfig::default();

        assert!(config.server_side_key_secret_store.is_none());
        assert!(config.server_side_key_secret_name.is_none());
        assert!(
            config.protection_test_bypass.is_none(),
            "the temporary test bypass should be disabled by default"
        );
    }

    #[test]
    fn protection_test_bypass_deserializes_nested_configuration() {
        let config: DataDomeConfig = toml::from_str(
            r#"
            enabled = true
            enable_protection = true

            [protection_test_bypass]
            enabled = true
            credential_secret_store = "ts_secrets"
            credential_secret_name = "datadome_test_bypass"
            "#,
        )
        .expect("should deserialize DataDome test bypass configuration");
        let bypass = config
            .protection_test_bypass
            .expect("should deserialize the nested test bypass configuration");

        assert!(bypass.enabled, "should retain the enabled flag");
        assert_eq!(
            bypass.credential_secret_store.as_deref(),
            Some("ts_secrets"),
            "should accept the deprecated credential Secret Store"
        );
        assert_eq!(
            bypass
                .credential_secret_name
                .as_ref()
                .map(Redacted::expose)
                .map(String::as_str),
            Some("datadome_test_bypass"),
            "should retain the configured credential secret reference"
        );
    }

    #[test]
    fn protection_test_bypass_requires_protection_and_credential_reference() {
        for (enable_protection, credential, expected_message) in [
            (
                false,
                Some("test-bypass-credential"),
                "requires enable_protection",
            ),
            (true, None, "credential_secret_name"),
        ] {
            let mut config = test_config();
            config.enable_protection = enable_protection;
            config.server_side_key_secret_name =
                Some(Redacted::new("resolved-server-key".to_string()));
            config.protection_test_bypass = Some(ProtectionTestBypassConfig {
                enabled: true,
                credential_secret_store: None,
                credential_secret_name: credential.map(|value| Redacted::new(value.to_string())),
            });

            let err = match DataDomeIntegration::try_new(config) {
                Ok(_) => panic!("should reject invalid protection test bypass configuration"),
                Err(err) => err,
            };
            assert!(
                format!("{err:?}").contains(expected_message),
                "should explain the invalid protection test bypass configuration"
            );
        }
    }

    #[test]
    fn protection_test_bypass_accepts_short_resolved_credential() {
        let mut config = test_config();
        config.enable_protection = true;
        config.server_side_key_secret_name = Some(Redacted::new("resolved-server-key".to_string()));
        config.protection_test_bypass = Some(ProtectionTestBypassConfig {
            enabled: true,
            credential_secret_store: None,
            credential_secret_name: Some(Redacted::new("short".to_string())),
        });

        DataDomeIntegration::try_new(config)
            .expect("should defer bypass credential strength enforcement to requests");
    }

    #[test]
    fn protection_test_bypass_preserves_resolved_credential() {
        let credential = " resolved-test-bypass-credential-32-bytes ";
        let mut config = test_config();
        config.enable_protection = true;
        config.server_side_key_secret_name = Some(Redacted::new("resolved-server-key".to_string()));
        config.protection_test_bypass = Some(ProtectionTestBypassConfig {
            enabled: true,
            credential_secret_store: None,
            credential_secret_name: Some(Redacted::new(credential.to_owned())),
        });

        let integration =
            DataDomeIntegration::try_new(config).expect("should create DataDome integration");
        let resolved = integration
            .config
            .protection_test_bypass
            .as_ref()
            .and_then(|bypass| bypass.credential_secret_name.as_ref())
            .expect("should retain the resolved bypass credential");

        assert_eq!(
            resolved.expose(),
            credential,
            "should not normalize resolved secret material"
        );
    }

    #[test]
    fn protection_enabled_requires_server_side_key_secret_name() {
        let mut config = test_config();
        config.enable_protection = true;
        config.server_side_key_secret_name = Some(Redacted::new(" ".to_string()));

        let err = match DataDomeIntegration::try_new(config) {
            Ok(_) => panic!("should reject empty name"),
            Err(err) => err,
        };
        assert!(
            format!("{err:?}").contains("server_side_key_secret_name"),
            "should mention secret name config"
        );
    }

    #[test]
    fn protection_enabled_requires_https_protection_api_origin() {
        let mut config = test_config();
        config.enable_protection = true;
        config.protection_api_origin = "http://api-fastly.datadome.co".to_string();

        let err = match DataDomeIntegration::try_new(config) {
            Ok(_) => panic!("should reject plaintext Protection API origin"),
            Err(err) => err,
        };

        assert!(
            format!("{err:?}").contains("must use https"),
            "should require HTTPS for the server-side key transport"
        );
    }

    #[test]
    fn protection_enabled_requires_origin_only_protection_api_origin() {
        for origin in [
            "https://api-fastly.datadome.co/custom",
            "https://api-fastly.datadome.co?region=test",
            "https://api-fastly.datadome.co#fragment",
            "https://user:pass@api-fastly.datadome.co",
        ] {
            let mut config = test_config();
            config.enable_protection = true;
            config.protection_api_origin = origin.to_string();

            let err = match DataDomeIntegration::try_new(config) {
                Ok(_) => panic!("should reject non-origin Protection API URL: {origin}"),
                Err(err) => err,
            };

            assert!(
                format!("{err:?}").contains("protection_api_origin"),
                "should explain rejected Protection API origin {origin}: {err:?}"
            );
        }
    }

    #[test]
    fn protection_enabled_accepts_https_protection_api_origin_with_trailing_slash() {
        let mut config = test_config();
        config.enable_protection = true;
        config.protection_api_origin = "https://api-fastly.datadome.co/".to_string();

        DataDomeIntegration::try_new(config)
            .expect("should accept HTTPS origin URL with optional trailing slash");
    }

    #[test]
    fn client_side_tag_url_requires_root_relative_or_https() {
        for tag_url in [
            "",
            "tags.js",
            "//example.com/tags.js",
            "http://example.com/tags.js",
            "/tags.js\" data-bad=\"1",
        ] {
            let mut config = test_config();
            config.client_side_tag_url = tag_url.to_string();

            let err = match DataDomeIntegration::try_new(config) {
                Ok(_) => panic!("should reject unsafe client-side tag URL: {tag_url}"),
                Err(err) => err,
            };

            assert!(
                format!("{err:?}").contains("client_side_tag_url"),
                "should explain rejected client-side tag URL {tag_url}: {err:?}"
            );
        }
    }

    #[test]
    fn client_side_tag_url_accepts_https_absolute_url() {
        let mut config = test_config();
        config.client_side_tag_url = "https://example.com/tags.js?version=1".to_string();

        DataDomeIntegration::try_new(config).expect("should accept HTTPS client-side tag URL");
    }

    #[test]
    fn head_injector_escapes_client_side_tag_url_attribute() {
        let mut config = test_config();
        config.client_side_key = "test-client-key".to_string();
        config.client_side_tag_url = "/integrations/datadome/tags.js?one=1&two=2".to_string();
        let integration = DataDomeIntegration::new(config);
        let document_state = crate::integrations::IntegrationDocumentState::default();
        let ctx = html_context_for_tests(&document_state);

        let inserts = integration.head_inserts(&ctx);

        assert!(
            inserts[0].contains(
                "<script src=\"/integrations/datadome/tags.js?one=1&amp;two=2\" async></script>"
            ),
            "should HTML-escape the DataDome tag URL attribute"
        );
    }

    #[test]
    fn head_injector_emits_client_side_tag_when_key_configured() {
        let mut config = test_config();
        config.client_side_key = "test-client-key".to_string();
        config.client_side_configuration = serde_json::json!({ "ajaxListenerPath": true });
        let integration = DataDomeIntegration::new(config);
        let document_state = crate::integrations::IntegrationDocumentState::default();
        let ctx = html_context_for_tests(&document_state);

        let inserts = integration.head_inserts(&ctx);

        assert_eq!(inserts.len(), 1, "should emit one combined DataDome insert");
        assert!(
            inserts[0].contains("window.ddjskey=\"test-client-key\""),
            "should serialize the configured client-side key"
        );
        assert!(
            inserts[0].contains("window.ddoptions={\"ajaxListenerPath\":true}"),
            "should serialize DataDome client-side options"
        );
        assert!(
            inserts[0].contains("<script src=\"/integrations/datadome/tags.js\" async></script>"),
            "should load the configured DataDome tag URL"
        );
    }

    #[test]
    fn head_injector_omits_client_side_tag_when_disabled_or_blank() {
        let mut suppressed = test_config();
        suppressed.client_side_key = "test-client-key".to_string();
        let suppressed_integration = DataDomeIntegration::new(suppressed);
        let suppressed_state = crate::integrations::IntegrationDocumentState::default();
        suppressed_state
            .get_or_insert_with(DATADOME_INTEGRATION_ID, || DataDomeClientTagSuppressed);
        let suppressed_ctx = html_context_for_tests(&suppressed_state);
        assert!(
            suppressed_integration
                .head_inserts(&suppressed_ctx)
                .is_empty(),
            "should omit the tag when the request is IP-excluded"
        );

        let mut blank_key = test_config();
        blank_key.client_side_key = " ".to_string();
        let integration = DataDomeIntegration::new(blank_key);
        let document_state = crate::integrations::IntegrationDocumentState::default();
        let ctx = html_context_for_tests(&document_state);
        assert!(
            integration.head_inserts(&ctx).is_empty(),
            "should not inject a tag without a client-side key"
        );

        let mut disabled = test_config();
        disabled.client_side_key = "test-client-key".to_string();
        disabled.inject_client_side_tag = false;
        let integration = DataDomeIntegration::new(disabled);
        assert!(
            integration.head_inserts(&ctx).is_empty(),
            "should not inject a tag when injection is disabled"
        );
    }

    #[test]
    fn extract_datadome_path() {
        assert_eq!(
            DataDomeIntegration::extract_datadome_path("https://js.datadome.co/tags.js"),
            "/tags.js"
        );
        assert_eq!(
            DataDomeIntegration::extract_datadome_path("//js.datadome.co/js/check"),
            "/js/check"
        );
        assert_eq!(
            DataDomeIntegration::extract_datadome_path("js.datadome.co/js/signal"),
            "/js/signal"
        );
        // Bare domain without path should default to /tags.js
        assert_eq!(
            DataDomeIntegration::extract_datadome_path("https://js.datadome.co"),
            "/tags.js"
        );
        // api-js subdomain
        assert_eq!(
            DataDomeIntegration::extract_datadome_path("https://api-js.datadome.co/js/"),
            "/js/"
        );
    }

    #[test]
    fn attribute_rewriter_matches_datadome() {
        let integration = DataDomeIntegration::new(test_config());

        // Should handle both src and href attributes
        assert!(integration.handles_attribute("src"));
        assert!(integration.handles_attribute("href"));
        assert!(!integration.handles_attribute("data-src"));

        let ctx = IntegrationAttributeContext {
            attribute_name: "src",
            element_name: "script",
            request_host: "publisher.com",
            request_scheme: "https",
            origin_host: "origin.publisher.com",
        };

        // Should rewrite DataDome URLs in src
        let action = integration.rewrite("src", "https://js.datadome.co/tags.js", &ctx);
        match action {
            AttributeRewriteAction::Replace(new_url) => {
                assert_eq!(new_url, "/integrations/datadome/tags.js");
            }
            _ => panic!("Expected Replace action"),
        }

        // Should rewrite DataDome URLs in href (for link preload/prefetch)
        let action = integration.rewrite("href", "https://js.datadome.co/tags.js", &ctx);
        match action {
            AttributeRewriteAction::Replace(new_url) => {
                assert_eq!(new_url, "/integrations/datadome/tags.js");
            }
            _ => panic!("Expected Replace action for href"),
        }

        // Should not rewrite other URLs
        let action = integration.rewrite("src", "https://example.com/script.js", &ctx);
        assert!(matches!(action, AttributeRewriteAction::Keep));
    }

    #[test]
    fn attribute_rewriter_preserves_path() {
        let integration = DataDomeIntegration::new(test_config());

        let ctx = IntegrationAttributeContext {
            attribute_name: "src",
            element_name: "script",
            request_host: "publisher.com",
            request_scheme: "https",
            origin_host: "origin.publisher.com",
        };

        // Should preserve /js/... paths for signal collection API
        let action = integration.rewrite("src", "https://js.datadome.co/js/check", &ctx);
        match action {
            AttributeRewriteAction::Replace(new_url) => {
                assert_eq!(new_url, "/integrations/datadome/js/check");
            }
            _ => panic!("Expected Replace action"),
        }

        // Should handle protocol-relative URLs
        let action = integration.rewrite("href", "//js.datadome.co/js/signal", &ctx);
        match action {
            AttributeRewriteAction::Replace(new_url) => {
                assert_eq!(new_url, "/integrations/datadome/js/signal");
            }
            _ => panic!("Expected Replace action for protocol-relative URL"),
        }

        // Bare domain without path should default to /tags.js
        let action = integration.rewrite("src", "https://js.datadome.co", &ctx);
        match action {
            AttributeRewriteAction::Replace(new_url) => {
                assert_eq!(new_url, "/integrations/datadome/tags.js");
            }
            _ => panic!("Expected Replace action for bare domain"),
        }
    }

    fn readback_config() -> DataDomeConfig {
        DataDomeConfig {
            sdk_origin: "https://sdk.example.com".to_string(),
            api_origin: "https://api.example.com".to_string(),
            ..test_config()
        }
    }

    #[tokio::test]
    async fn datadome_tags_js_request_readback() {
        let clock = TestClock::new();
        let client = ScriptedHttpClient::new(&clock);
        let target = "https://sdk.example.com/tags.js?key=example";
        client.respond_to(
            Method::GET,
            target,
            ScriptedReply::status(StatusCode::OK)
                .header("access-control-allow-origin", "*")
                .body("var dd = 1;"),
        );
        let services = build_services_with_outbound_client(&client, &clock);
        let integration = DataDomeIntegration::new(readback_config());
        let req = http::Request::builder()
            .method(Method::GET)
            .uri("https://publisher.example.com/integrations/datadome/tags.js?key=example")
            .header(header::USER_AGENT, "example-agent")
            .header(header::ACCEPT_ENCODING, "gzip")
            .header(header::AUTHORIZATION, "Basic dXNlcjpwYXNz")
            .header(header::COOKIE, "session_id=secret")
            .body(EdgeBody::empty())
            .expect("should build tags.js request");

        let response = integration
            .handle(&create_test_settings(), &services, req)
            .await
            .expect("should serve tags.js");

        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|value| value.to_str().ok()),
            Some("*"),
            "should copy the upstream CORS header"
        );
        assert_eq!(
            response
                .into_body()
                .into_bytes()
                .expect("should buffer the SDK body")
                .as_ref(),
            b"var dd = 1;",
            "should serve the fetched SDK bytes"
        );
        let requests = client.requests();
        assert_eq!(requests.len(), 1, "should send one tags.js request");
        let tags = &requests[0];
        assert_eq!(
            (&tags.method, tags.uri.to_string()),
            (&Method::GET, target.to_owned()),
            "should fetch tags.js with the client's query"
        );
        tags.assert_headers(&[
            ("accept", "application/javascript, */*"),
            ("user-agent", "example-agent"),
        ]);
        tags.assert_transport(ExpectedTransport {
            timeout: BUFFERED_TIMEOUT,
            response_mode: ResponseMode::Buffered {
                max_bytes: 16 * 1024 * 1024,
            },
            response_decoding: ResponseDecoding::Decode,
            cache_policy: OutboundCachePolicy::PlatformDefault,
        });
    }

    #[tokio::test]
    async fn datadome_js_api_request_readback() {
        let clock = TestClock::new();
        let client = ScriptedHttpClient::new(&clock);
        let target = "https://api.example.com/js/?ddv=1";
        client.respond_to(
            Method::POST,
            target,
            ScriptedReply::status(StatusCode::OK).body("{}"),
        );
        let services = build_services_with_outbound_client(&client, &clock);
        let integration = DataDomeIntegration::new(readback_config());
        let payload = b"jsData=example";
        let req = http::Request::builder()
            .method(Method::POST)
            .uri("https://publisher.example.com/integrations/datadome/js/?ddv=1")
            .header(header::USER_AGENT, "example-agent")
            .header(header::ACCEPT, "*/*")
            .header(header::ACCEPT_LANGUAGE, "en")
            .header(header::ACCEPT_ENCODING, "gzip")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::CONTENT_LENGTH, payload.len().to_string())
            .header(header::ORIGIN, "https://publisher.example.com")
            .header(header::REFERER, "https://publisher.example.com/page")
            .header(header::AUTHORIZATION, "Basic dXNlcjpwYXNz")
            .header(header::COOKIE, "session_id=secret")
            .body(EdgeBody::from(payload.to_vec()))
            .expect("should build signal request");

        let response = integration
            .handle(&create_test_settings(), &services, req)
            .await
            .expect("should proxy the signal request");

        assert_eq!(response.status(), StatusCode::OK, "should relay the status");
        let requests = client.requests();
        assert_eq!(requests.len(), 1, "should send one signal request");
        let signal = &requests[0];
        assert_eq!(
            (&signal.method, signal.uri.to_string(), signal.body.as_ref()),
            (&Method::POST, target.to_owned(), payload.as_slice()),
            "should forward the method, path, query, and body"
        );
        signal.assert_headers(&[
            ("user-agent", "example-agent"),
            ("accept", "*/*"),
            ("accept-language", "en"),
            ("accept-encoding", "gzip"),
            ("content-type", "application/x-www-form-urlencoded"),
            ("origin", "https://publisher.example.com"),
            ("referer", "https://publisher.example.com/page"),
        ]);
        signal.assert_transport(ExpectedTransport {
            timeout: BUFFERED_TIMEOUT,
            response_mode: ResponseMode::Buffered {
                max_bytes: DEFAULT_BUFFERED_RESPONSE_BYTES,
            },
            response_decoding: ResponseDecoding::Original,
            cache_policy: OutboundCachePolicy::PlatformDefault,
        });
    }

    #[tokio::test]
    async fn integration_post_body_read_failures_map_to_statuses_without_dispatch() {
        for (id, integration, uri, config) in [
            (
                "datadome",
                "DataDome /js/",
                "https://publisher.example/integrations/datadome/js/check",
                json!({"enabled": true}),
            ),
            (
                "didomi",
                "Didomi API",
                "https://publisher.example/integrations/didomi/consent/api/events",
                json!({"enabled": true}),
            ),
            (
                "lockr",
                "Lockr API",
                "https://publisher.example/integrations/lockr/api/publisher/app/v2/identityLockr/settings",
                json!({"enabled": true, "app_id": "example-app"}),
            ),
            (
                "permutive",
                "Permutive API",
                "https://publisher.example/integrations/permutive/api/v2.0/events",
                json!({"enabled": true, "organization_id": "example-org", "workspace_id": "example-workspace"}),
            ),
            (
                "sourcepoint",
                "Sourcepoint CDN",
                "https://publisher.example.com/integrations/sourcepoint/cdn/asset",
                json!({"enabled": true}),
            ),
            (
                "testlight",
                "Testlight auction",
                "https://edge.example.com/integrations/testlight/auction",
                json!({"enabled": true, "endpoint": "https://example.com/openrtb"}),
            ),
        ] {
            let mut settings = create_test_settings();
            settings
                .integrations
                .insert_config(id, &config)
                .expect("should insert integration config");
            let plan = crate::auction::compile_auction_plan(&settings)
                .expect("should compile auction plan");
            let registry =
                crate::integrations::IntegrationRegistry::with_plan(&settings, Arc::new(plan))
                    .expect("should register integration");
            let method = http::Method::POST;
            for case in body_read_failure_cases(INTEGRATION_MAX_BODY_BYTES) {
                let client = ScriptedHttpClient::forbidding();
                let services = build_services_with_outbound_client(&client, &TestClock::new());
                let builder = http::Request::builder().method(method.clone()).uri(uri);
                let (req, expectation) = case.into_request(builder);
                let label = format!("{integration}: {}", expectation.name());
                let path = req.uri().path().to_owned();

                let outcome = registry
                    .handle_proxy(crate::integrations::ProxyDispatchInput {
                        method: &method,
                        path: &path,
                        settings: &settings,
                        services: &services,
                        req,
                    })
                    .await
                    .unwrap_or_else(|| panic!("{label}: should match registered POST route"));

                expectation.assert_outcome(integration, &outcome);
                assert!(
                    client.requests().is_empty(),
                    "{label}: should not dispatch upstream"
                );
            }
        }
    }
}
