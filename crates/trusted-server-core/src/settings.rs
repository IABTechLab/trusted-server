#[cfg(test)]
use config::{Config, Environment, File, FileFormat};
use error_stack::{Report, ResultExt};
use glob::{MatchOptions, Pattern};
use regex::Regex;
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{self, DeserializeOwned, Visitor},
};
use serde_json::Value as JsonValue;
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::num::{NonZeroU16, NonZeroU32};
use std::ops::{Deref, DerefMut};
use std::str::FromStr;
use std::sync::OnceLock;
use std::time::Duration;
use subtle::ConstantTimeEq as _;
use url::Url;
use validator::{Validate, ValidationError};

use crate::asset_image_optimizer::image_optimizer_region;
use crate::auction_config_types::AuctionConfig;
use crate::cache_policy::{CachePolicy, CacheVisibility};
use crate::consent_config::ConsentConfig;
use crate::constants::INTERNAL_HEADERS;
use crate::creative_opportunities::CreativeOpportunitiesConfig;
use crate::ec::sharedid::SharedIdStorage;
use crate::error::TrustedServerError;
use crate::host_header::validate_host_header_override_value;
use crate::http_util::SPOOFABLE_FORWARDED_HEADERS;
use crate::integrations::datadome::HEADER_DATADOME_TEST_BYPASS;
use crate::integrations::prebid::PrebidIntegrationConfig;
use crate::proxy::{is_host_allowed, is_host_permitted};
use crate::proxy_policy::{CompiledProxyPolicy, ProxyIdentityEndpoint};
use crate::redacted::Redacted;

#[cfg(test)]
pub const ENVIRONMENT_VARIABLE_PREFIX: &str = "TRUSTED_SERVER";
#[cfg(test)]
pub const ENVIRONMENT_VARIABLE_SEPARATOR: &str = "__";
/// Build inputs that share the settings prefix but are not settings.
///
/// Cargo sets the source version through `cargo:rustc-env`; release controls
/// may also be inherited by test processes. Neither is runtime configuration.
#[cfg(test)]
const BUILD_ENVIRONMENT_VARIABLES: [&str; 2] = [
    "TRUSTED_SERVER__GIT_VERSION",
    "TRUSTED_SERVER__RELEASE_BUILD",
];

#[derive(Debug, Clone, Deserialize, Serialize, Validate)]
#[serde(deny_unknown_fields)]
pub struct Publisher {
    #[validate(custom(function = validate_publisher_domain))]
    pub domain: String,
    /// Domain for non-EC cookies. EC cookies use a separate computed domain
    /// (see [`ec_cookie_domain`](Self::ec_cookie_domain)).
    #[validate(custom(function = validate_cookie_domain))]
    pub cookie_domain: String,
    #[validate(custom(function = validate_no_trailing_slash))]
    pub origin_url: String,
    /// Browser-facing Trusted Server origin for first-party creative URLs.
    ///
    /// When omitted, generated URLs fall back to `https://{domain}` for
    /// compatibility with existing configurations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(custom(function = validate_public_origin))]
    pub public_origin: Option<String>,
    /// Optional outbound Host header to send while connecting to `origin_url`.
    #[serde(default)]
    #[validate(custom(function = validate_host_header_override))]
    pub origin_host_header_override: Option<String>,
    /// Optional request header that carries the client IP to `origin_url`.
    ///
    /// The Fastly and Spin adapters strip client-spoofable forwarding headers
    /// such as `Fastly-Client-IP` at request entry, so an origin whose WAF rules,
    /// logging, or geolocation read one of them would otherwise receive no client
    /// address. When set, every publisher-origin request carries this header
    /// with the client IP Trusted Server resolved, replacing any client-supplied
    /// copy. On Fastly behind a fronting CDN, configure [`TrustedClientIpConfig`]
    /// as well; without it the resolved address is the CDN node, not the reader.
    /// Axum, Cloudflare and Spin send the address their runtime reports, which
    /// [`TrustedClientIpConfig`] does not change.
    ///
    /// Skipped from serialization while unset for the same rollback reason as
    /// [`Self::allow_async_html_finish`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(custom(function = validate_origin_client_ip_header))]
    pub origin_client_ip_header: Option<String>,
    /// Secret used to encrypt/decrypt proxied URLs in `/first-party/proxy`.
    /// Keep this secret stable to allow existing links to decode.
    #[validate(custom(function = validate_redacted_not_empty))]
    pub proxy_secret: Redacted<String>,
    /// Maximum number of bytes buffered when a publisher origin response is
    /// post-processed in full (HTML rewriting/injection) instead of streamed.
    /// This caps the *decoded, post-rewrite* output buffer and applies to any
    /// such buffered response on **both** the legacy and `EdgeZero` paths;
    /// exceeding it fails the response rather than allocating past the cap.
    /// Defaults to 16 MiB — a conservative cap that prevents Wasm-heap OOM.
    ///
    /// Fastly origin bodies are preserved as streams on the publisher path, so
    /// this setting also caps the streaming pipeline twice over: cumulative
    /// raw (still compressed) bytes pulled from origin, and cumulative decoded
    /// bytes emitted by the decompressor — the latter so a decompression bomb
    /// cannot push an unbounded decoded volume through the rewrite pipeline.
    /// On the streaming path headers are already committed when either cap
    /// trips, so the response is truncated mid-body (with the error logged)
    /// rather than replaced with a 5xx.
    ///
    /// The async HTML EOF driver also caps cumulative raw and decoded input on
    /// every adapter. Other buffered responses cap cumulative raw and decoded
    /// origin input too, at the adapter's input cap where the adapter collects
    /// the origin body before egress and at this value otherwise, and then cap
    /// the post-rewrite output at this value. The decoded total is charged
    /// during decompression, so a bomb is rejected mid-decode instead of after
    /// its full expansion, and a body whose decoded size exceeds the input cap
    /// fails even when the rewrite would shrink it.
    ///
    /// Must be at least 1: a zero-byte cap fails every non-empty buffered
    /// publisher response at request time, so it is rejected at config
    /// validation instead.
    #[serde(default = "default_max_buffered_body_bytes")]
    #[validate(range(min = 1, message = "must be at least 1 byte"))]
    pub max_buffered_body_bytes: usize,
    /// Explicit operator permission for asynchronous HTML EOF work.
    ///
    /// Defaults to false. Enabled work can delay response delivery, especially
    /// on buffered adapters and processors retaining output until EOF.
    ///
    /// Skipped from serialization while false: [`Publisher`] denies unknown
    /// fields, so a default blob must stay readable by a binary built before
    /// this field existed.
    #[serde(default, skip_serializing_if = "is_false")]
    pub allow_async_html_finish: bool,
    /// Whole-chain HTML EOF budget in milliseconds; inert without an async processor.
    ///
    /// Skipped from serialization at its default for the same rollback reason
    /// as [`Self::allow_async_html_finish`].
    #[serde(
        default = "default_html_finalization_timeout_ms",
        skip_serializing_if = "is_default_html_finalization_timeout_ms"
    )]
    #[validate(range(
        min = 1,
        max = 60000,
        message = "must be between 1 and 60000 milliseconds"
    ))]
    pub html_finalization_timeout_ms: u32,
}

fn default_html_finalization_timeout_ms() -> u32 {
    5000
}

fn is_default_html_finalization_timeout_ms(value: &u32) -> bool {
    *value == default_html_finalization_timeout_ms()
}

fn default_max_buffered_body_bytes() -> usize {
    16 * 1024 * 1024
}

impl Default for Publisher {
    /// Hand-written so `max_buffered_body_bytes` matches the serde default
    /// ([`default_max_buffered_body_bytes`]) instead of `usize`'s `0`. A derived
    /// `Default` would set a zero-byte cap, which fails buffered post-processing
    /// immediately when `Publisher::default()` / `Settings::default()` are used
    /// programmatically (tests, helpers) rather than deserialized from TOML.
    fn default() -> Self {
        Self {
            domain: String::default(),
            cookie_domain: String::default(),
            origin_url: String::default(),
            public_origin: None,
            origin_host_header_override: None,
            origin_client_ip_header: None,
            proxy_secret: Redacted::default(),
            max_buffered_body_bytes: default_max_buffered_body_bytes(),
            html_finalization_timeout_ms: default_html_finalization_timeout_ms(),
            allow_async_html_finish: false,
        }
    }
}

impl Publisher {
    pub(crate) fn normalize(&mut self) -> Result<(), Report<TrustedServerError>> {
        if let Some(origin) = &mut self.public_origin {
            let parsed = parse_public_origin(origin).map_err(|error| {
                let reason = error.message.as_deref().unwrap_or(error.code.as_ref());
                Report::new(TrustedServerError::Configuration {
                    message: format!("Invalid publisher.public_origin {origin:?}: {reason}"),
                })
            })?;
            *origin = parsed.origin().ascii_serialization();
        }
        Ok(())
    }

    /// Known placeholder values that must not be used in production.
    pub const PROXY_SECRET_PLACEHOLDERS: &[&str] = &[
        "change-me-proxy-secret",
        "proxy-secret",
        "replace-with-random-proxy-secret",
    ];

    /// Drops `origin_host_header_override` on Spin, with a warning.
    ///
    /// Spin sends the origin URI authority as `Host` and cannot override it, so
    /// the Spin adapter calls this when it loads settings. A config that sets
    /// the override keeps serving there, with the URI authority.
    pub fn drop_origin_host_header_override_for_spin(&mut self) {
        if self.origin_host_header_override.take().is_some() {
            log::warn!(
                "publisher.origin_host_header_override is ignored on Spin; the origin receives its URI authority as Host"
            );
        }
    }

    /// Returns the EC cookie domain, computed as `.{domain}`.
    ///
    /// Per spec §5.2, EC cookies derive their domain from
    /// `publisher.domain` — **not** from `publisher.cookie_domain`.
    /// This ensures the EC cookie is always scoped to the publisher's
    /// apex domain regardless of how `cookie_domain` is configured.
    #[must_use]
    pub fn ec_cookie_domain(&self) -> String {
        format!(".{}", self.domain)
    }

    /// Returns `true` if `proxy_secret` matches a known placeholder value
    /// (case-insensitive).
    #[must_use]
    pub fn is_placeholder_proxy_secret(proxy_secret: &str) -> bool {
        Self::PROXY_SECRET_PLACEHOLDERS
            .iter()
            .any(|p| p.eq_ignore_ascii_case(proxy_secret))
    }

    /// Reserved example publisher values copied verbatim from the config
    /// template. They deserialize fine but must be replaced before deploying.
    const PLACEHOLDER_DOMAINS: &[&str] = &["example.com"];
    const PLACEHOLDER_COOKIE_DOMAINS: &[&str] = &[".example.com"];
    /// Reserved example origin hosts. Matched against the parsed URL host so a
    /// spelling that resolves to the same host (an explicit `:443`, a trailing
    /// slash, a different scheme) cannot slip past the placeholder check.
    const PLACEHOLDER_ORIGIN_HOSTS: &[&str] = &["origin.example.com"];
    const PLACEHOLDER_PUBLIC_ORIGIN_HOSTS: &[&str] = &["ads.example.com"];

    /// Returns `true` if `domain` is the unedited template placeholder
    /// (case-insensitive).
    #[must_use]
    pub fn is_placeholder_domain(domain: &str) -> bool {
        Self::PLACEHOLDER_DOMAINS
            .iter()
            .any(|p| p.eq_ignore_ascii_case(domain.trim()))
    }

    /// Returns `true` if `cookie_domain` is the unedited template placeholder
    /// (case-insensitive).
    #[must_use]
    pub fn is_placeholder_cookie_domain(cookie_domain: &str) -> bool {
        Self::PLACEHOLDER_COOKIE_DOMAINS
            .iter()
            .any(|p| p.eq_ignore_ascii_case(cookie_domain.trim()))
    }

    /// Returns `true` if `origin_url` resolves to an unedited template
    /// placeholder host (case-insensitive).
    ///
    /// The comparison is on the parsed URL host, not the raw string, so
    /// equivalent spellings of the reserved host - an explicit default port, a
    /// trailing slash, or a different scheme - are all rejected.
    #[must_use]
    pub fn is_placeholder_origin_url(origin_url: &str) -> bool {
        Url::parse(origin_url.trim())
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
            .is_some_and(|host| {
                Self::PLACEHOLDER_ORIGIN_HOSTS
                    .iter()
                    .any(|p| p.eq_ignore_ascii_case(&host))
            })
    }

    /// Returns `true` if `public_origin` resolves to the unedited template host.
    #[must_use]
    pub fn is_placeholder_public_origin(public_origin: &str) -> bool {
        Url::parse(public_origin.trim())
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
            .is_some_and(|host| {
                Self::PLACEHOLDER_PUBLIC_ORIGIN_HOSTS
                    .iter()
                    .any(|placeholder| placeholder.eq_ignore_ascii_case(&host))
            })
    }

    /// Extracts the host (including port if present) from the `origin_url`.
    ///
    /// # Examples
    ///
    /// ```
    /// # use trusted_server_core::settings::Publisher;
    /// # use trusted_server_core::redacted::Redacted;
    /// let publisher = Publisher {
    ///     domain: "example.com".to_string(),
    ///     cookie_domain: ".example.com".to_string(),
    ///     origin_url: "https://origin.example.com:8080".to_string(),
    ///     public_origin: None,
    ///     origin_host_header_override: None,
    ///     origin_client_ip_header: None,
    ///     proxy_secret: Redacted::new("proxy-secret".to_string()),
    ///     max_buffered_body_bytes: 16 * 1024 * 1024,
    ///     html_finalization_timeout_ms: 5000,
    ///     allow_async_html_finish: false,
    /// };
    /// assert_eq!(publisher.origin_host(), "origin.example.com:8080");
    /// ```
    #[allow(dead_code)]
    #[must_use]
    pub fn origin_host(&self) -> String {
        Url::parse(&self.origin_url)
            .ok()
            .and_then(|url| {
                url.host_str().map(|host| match url.port() {
                    Some(port) => format!("{}:{}", host, port),
                    None => host.to_string(),
                })
            })
            .unwrap_or_else(|| self.origin_url.clone())
    }

    /// Returns the effective browser-facing origin for generated first-party URLs.
    #[must_use]
    pub fn effective_public_origin(&self) -> String {
        self.public_origin
            .clone()
            .unwrap_or_else(|| format!("https://{}", self.domain))
    }
}

#[derive(Default, Clone, Deserialize, Serialize)]
pub struct IntegrationSettings {
    #[serde(flatten)]
    entries: HashMap<String, JsonValue>,
}

impl std::fmt::Debug for IntegrationSettings {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut integration_ids = self.entries.keys().collect::<Vec<_>>();
        integration_ids.sort_unstable();
        formatter
            .debug_struct("IntegrationSettings")
            .field("integration_ids", &integration_ids)
            .finish()
    }
}

pub trait IntegrationConfig: DeserializeOwned + Validate {
    fn is_enabled(&self) -> bool;

    /// Validate the public field schema for an explicitly disabled config.
    ///
    /// The default deserializes the integration's normal schema, except it
    /// permits omitted enabled-only required fields. Override this only when a
    /// disabled integration has a distinct public schema.
    ///
    /// # Errors
    ///
    /// Returns a deserialization error when the disabled public field schema is invalid.
    fn validate_disabled_schema(raw: &JsonValue) -> Result<(), serde_json::Error> {
        match serde_json::from_value::<Self>(raw.clone()) {
            Ok(_) => Ok(()),
            Err(error) if error.to_string().starts_with("missing field ") => Ok(()),
            Err(error) => Err(error),
        }
    }
}

impl IntegrationSettings {
    /// Builds the redacted parse error shared by every integration config parser.
    pub(crate) fn parse_error(
        integration_id: &str,
        error: serde_json::Error,
    ) -> Report<TrustedServerError> {
        let detail = error.to_string();
        let mut message =
            format!("Integration '{integration_id}' configuration could not be parsed");
        // Field diagnostics identify schema keys. Other serde errors can echo
        // configuration values, so retain them only in the report's cause chain.
        if detail.starts_with("unknown field ") || detail.starts_with("missing field ") {
            message.push_str(": ");
            message.push_str(&detail);
        }
        Report::new(error).change_context(TrustedServerError::Configuration { message })
    }

    /// Inserts a configuration value for an integration.
    ///
    /// # Errors
    ///
    /// Returns an error if the configuration cannot be serialized to JSON.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn insert_config<T>(
        &mut self,
        integration_id: impl Into<String>,
        value: &T,
    ) -> Result<(), Report<TrustedServerError>>
    where
        T: Serialize,
    {
        let json =
            serde_json::to_value(value).change_context(TrustedServerError::Configuration {
                message: "Failed to serialize integration configuration".to_string(),
            })?;
        self.entries.insert(integration_id.into(), json);
        Ok(())
    }

    fn is_explicitly_disabled(raw: &JsonValue) -> bool {
        raw.as_object()
            .and_then(|map| map.get("enabled"))
            .and_then(JsonValue::as_bool)
            == Some(false)
    }

    fn remove_legacy_static_secret_store_selectors(&mut self) {
        let Some(datadome) = self
            .entries
            .get_mut("datadome")
            .and_then(JsonValue::as_object_mut)
        else {
            return;
        };

        let mut removed = datadome.remove("server_side_key_secret_store").is_some();
        if let Some(bypass) = datadome
            .get_mut("protection_test_bypass")
            .and_then(JsonValue::as_object_mut)
        {
            removed |= bypass.remove("credential_secret_store").is_some();
        }
        if removed {
            log::warn!(
                "DataDome secret-store selectors are deprecated and ignored; static credentials resolve through the default app-config secret store"
            );
        }
    }

    /// Retrieves and validates a typed configuration for an integration.
    ///
    /// # Errors
    ///
    /// Returns an error if the configuration cannot be parsed from JSON or fails validation.
    pub fn get_typed<T>(
        &self,
        integration_id: &str,
    ) -> Result<Option<T>, Report<TrustedServerError>>
    where
        T: IntegrationConfig,
    {
        let raw = match self.entries.get(integration_id) {
            Some(value) => value,
            None => return Ok(None),
        };

        if Self::is_explicitly_disabled(raw) {
            T::validate_disabled_schema(raw)
                .map_err(|error| Self::parse_error(integration_id, error))?;
            return Ok(None);
        }

        let config: T = serde_json::from_value(raw.clone())
            .map_err(|error| Self::parse_error(integration_id, error))?;

        // Field validation runs only for integrations that resolve to enabled.
        // An integration whose `enabled` flag is omitted falls back to its
        // serde default, which the explicit-`false` fast path above cannot
        // observe. Validating before this check would reject documented
        // template placeholders in sections that are not actually turned on.
        if !config.is_enabled() {
            return Ok(None);
        }

        config.validate().map_err(|err| {
            Report::new(TrustedServerError::Configuration {
                message: format!(
                    "Integration '{integration_id}' configuration failed validation: {err}"
                ),
            })
        })?;

        Ok(Some(config))
    }
}

impl Deref for IntegrationSettings {
    type Target = HashMap<String, JsonValue>;

    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}

impl DerefMut for IntegrationSettings {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.entries
    }
}

/// A partner (SSP, DSP, identity vendor) configured in `[[ec.partners]]`.
///
/// Partners are defined statically in `trusted-server.toml` rather than
/// registered via API. At startup, each configured `api_token` is hashed
/// (SHA-256) for O(1) auth lookups; the plaintext is never stored at runtime.
#[derive(Debug, Clone, Deserialize, Serialize, Validate)]
#[serde(deny_unknown_fields)]
pub struct EcPartner {
    /// Human-readable partner name.
    pub name: String,
    /// `OpenRTB` `source.domain` for EID entries (e.g. `"liveramp.com"`).
    ///
    /// This normalized domain is also the canonical EC KV `ids` map key.
    #[validate(custom(function = EcPartner::validate_source_domain))]
    pub source_domain: String,
    /// `OpenRTB` `atype` value, including vendor-specific values such as PAIR's `571187`.
    #[serde(
        default = "EcPartner::default_openrtb_atype",
        deserialize_with = "from_value_or_str"
    )]
    #[validate(range(min = 0, message = "must be a non-negative OpenRTB agent type"))]
    pub openrtb_atype: i32,
    /// Whether this partner's UIDs appear in auction `user.eids`.
    #[serde(default, deserialize_with = "from_value_or_str")]
    pub bidstream_enabled: bool,
    /// Whether this partner's provider-written UIDs are mirrored to the
    /// JS-readable `__Host-ts-eids-mirror` cookie. Off by default;
    /// requires `bidstream_enabled`, and setting it alone is rejected.
    #[serde(
        default,
        skip_serializing_if = "is_false",
        deserialize_with = "from_value_or_str"
    )]
    pub mirror_enabled: bool,
    /// Days each UID a provider writes for this partner's source is kept,
    /// from 1 through 365.
    ///
    /// Replaces the lifetime the provider would give the UID, and bounds how
    /// long it stays valid on the mirror. An exact expiry time from the
    /// vendor still applies when it is earlier. Unset, a stable source (a
    /// publisher first-party ID or a pull-sync partner) keeps its UIDs for
    /// 365 days and any other source follows its provider, up to 30 days.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid_lifetime_days: Option<UidLifetimeDays>,
    /// Plaintext API token used by inbound batch sync and identify requests.
    ///
    /// When present, the token is hashed at startup for auth lookups. Omitting
    /// it disables inbound partner API authentication for this partner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_token: Option<Redacted<String>>,
    /// Max batch sync API requests per partner per minute.
    #[serde(
        default = "EcPartner::default_batch_rate_limit",
        deserialize_with = "from_value_or_str"
    )]
    pub batch_rate_limit: u32,
    /// Whether server-to-server pull sync is enabled for this partner.
    #[serde(default, deserialize_with = "from_value_or_str")]
    pub pull_sync_enabled: bool,
    /// URL to call for pull sync. Required when `pull_sync_enabled`.
    #[serde(default)]
    pub pull_sync_url: Option<String>,
    /// Allowlist of domains TS may call for this partner's pull sync.
    #[serde(default, deserialize_with = "vec_from_seq_or_map")]
    pub pull_sync_allowed_domains: Vec<String>,
    /// Legacy pull-sync refresh interval; retained for config compatibility;
    /// unused.
    #[serde(
        default = "EcPartner::default_pull_sync_ttl_sec",
        deserialize_with = "from_value_or_str"
    )]
    pub pull_sync_ttl_sec: u64,
    /// Max pull sync calls per EC hash per partner per hour.
    #[serde(
        default = "EcPartner::default_pull_sync_rate_limit",
        deserialize_with = "from_value_or_str"
    )]
    pub pull_sync_rate_limit: u32,
    /// Outbound bearer token for pull sync requests.
    #[serde(default)]
    pub ts_pull_token: Option<Redacted<String>>,
}

impl EcPartner {
    /// The bidstream-enabled entry generated for a provider kind's default
    /// `source`, with every other field at its default.
    #[must_use]
    pub fn generated(name: &str, source: &str, openrtb_atype: i32) -> Self {
        Self {
            name: name.to_owned(),
            source_domain: source.to_owned(),
            openrtb_atype,
            bidstream_enabled: true,
            mirror_enabled: false,
            api_token: None,
            batch_rate_limit: Self::default_batch_rate_limit(),
            pull_sync_enabled: false,
            pull_sync_url: None,
            pull_sync_allowed_domains: Vec::new(),
            pull_sync_ttl_sec: Self::default_pull_sync_ttl_sec(),
            pull_sync_rate_limit: Self::default_pull_sync_rate_limit(),
            ts_pull_token: None,
            uid_lifetime_days: None,
        }
    }

    /// Whether this partner runs pull sync as an identity provider. Its
    /// source is not provider-owned, so browser ingest and batch sync still
    /// fill it.
    #[must_use]
    pub fn runs_pull_sync(&self) -> bool {
        self.pull_sync_enabled && self.pull_sync_url.is_some()
    }

    /// Known partner secret placeholders (`api_token` and `ts_pull_token`) that
    /// must not be used in deployments.
    pub const API_TOKEN_PLACEHOLDERS: &[&str] = &[
        "partner-api-token-32-bytes-minimum",
        "replace-with-partner-api-token-32-bytes-minimum",
        "sharedid-internal-token-32-bytes",
        "inttest-api-key-1-32-bytes-minimum",
        "inttest2-api-key-2-32-bytes-minimum",
    ];

    /// Returns `true` if `api_token` matches a known placeholder value
    /// (case-insensitive).
    #[must_use]
    pub fn is_placeholder_api_token(api_token: &str) -> bool {
        let token = api_token.trim();
        Self::API_TOKEN_PLACEHOLDERS
            .iter()
            .any(|placeholder| placeholder.eq_ignore_ascii_case(token))
    }

    /// Validates a partner source domain for use as the canonical key.
    ///
    /// # Errors
    ///
    /// Returns a validation error when `source_domain` is not a plain hostname.
    pub fn validate_source_domain(source_domain: &str) -> Result<(), ValidationError> {
        let trimmed = source_domain.trim();
        if trimmed.is_empty()
            || trimmed != source_domain
            || trimmed.len() > 255
            || !trimmed.is_ascii()
            || trimmed.contains("://")
            || trimmed.contains('/')
            || trimmed.contains(':')
        {
            return Err(ValidationError::new("invalid_source_domain"));
        }

        let normalized = trimmed.trim_end_matches('.').to_ascii_lowercase();
        if normalized.is_empty() || normalized.len() > 255 {
            return Err(ValidationError::new("invalid_source_domain"));
        }

        for label in normalized.split('.') {
            if label.is_empty() || label.len() > 63 {
                return Err(ValidationError::new("invalid_source_domain"));
            }
            let bytes = label.as_bytes();
            let Some(first) = bytes.first().copied() else {
                return Err(ValidationError::new("invalid_source_domain"));
            };
            let Some(last) = bytes.last().copied() else {
                return Err(ValidationError::new("invalid_source_domain"));
            };
            if !first.is_ascii_alphanumeric() || !last.is_ascii_alphanumeric() {
                return Err(ValidationError::new("invalid_source_domain"));
            }
            if !bytes
                .iter()
                .copied()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            {
                return Err(ValidationError::new("invalid_source_domain"));
            }
        }

        Ok(())
    }

    #[must_use]
    pub const fn default_openrtb_atype() -> i32 {
        3
    }

    #[must_use]
    pub const fn default_batch_rate_limit() -> u32 {
        60
    }

    #[must_use]
    pub const fn default_pull_sync_ttl_sec() -> u64 {
        86400
    }

    #[must_use]
    pub const fn default_pull_sync_rate_limit() -> u32 {
        10
    }
}

/// Validated lifetime of a partner's provider-written UIDs in days, from 1
/// through 365 inclusive.
///
/// The upper bound is the lifetime of the EC row that holds the UIDs. The
/// private value ensures typed configuration cannot bypass the same bounds
/// enforced during TOML and JSON deserialization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct UidLifetimeDays(u16);

impl TryFrom<u16> for UidLifetimeDays {
    type Error = Report<TrustedServerError>;

    fn try_from(days: u16) -> Result<Self, Self::Error> {
        error_stack::ensure!(
            (1..=365).contains(&days),
            TrustedServerError::Configuration {
                message: "ec.partners uid_lifetime_days must be an integer between 1 and 365"
                    .to_owned(),
            }
        );
        Ok(Self(days))
    }
}

impl UidLifetimeDays {
    /// Lifetime of a stable source that sets no `uid_lifetime_days`: 365 days.
    pub const STABLE: Self = Self(365);

    /// Returns the lifetime as a duration.
    ///
    /// # Examples
    ///
    /// ```
    /// use trusted_server_core::settings::UidLifetimeDays;
    ///
    /// let lifetime = UidLifetimeDays::try_from(90).expect("should accept 90 days");
    /// assert_eq!(lifetime.as_duration().as_secs(), 7_776_000);
    /// ```
    #[must_use]
    pub fn as_duration(self) -> Duration {
        Duration::from_secs(u64::from(self.0) * 24 * 60 * 60)
    }
}

struct UidLifetimeDaysVisitor;

impl serde::de::Visitor<'_> for UidLifetimeDaysVisitor {
    type Value = UidLifetimeDays;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("uid_lifetime_days as an integer between 1 and 365")
    }

    fn visit_u64<E: serde::de::Error>(self, days: u64) -> Result<Self::Value, E> {
        let days = u16::try_from(days)
            .map_err(|_| E::invalid_value(serde::de::Unexpected::Unsigned(days), &self))?;
        UidLifetimeDays::try_from(days).map_err(E::custom)
    }

    fn visit_i64<E: serde::de::Error>(self, days: i64) -> Result<Self::Value, E> {
        let days = u16::try_from(days)
            .map_err(|_| E::invalid_value(serde::de::Unexpected::Signed(days), &self))?;
        UidLifetimeDays::try_from(days).map_err(E::custom)
    }
}

impl<'de> Deserialize<'de> for UidLifetimeDays {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(UidLifetimeDaysVisitor)
    }
}

/// One `[[ec.identity_providers]]` entry.
///
/// Fields left unset take their kind's built-in defaults when settings load;
/// see [`crate::ec::provider_defaults`].
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(remote = "Self", deny_unknown_fields)]
pub struct IdentityProviderConfig {
    /// Unique provider ID; recorded as the owner of the UIDs it writes.
    ///
    /// Defaults to the kind; needed only when two entries share one kind.
    #[serde(default)]
    pub id: String,
    /// Implementation kind, matched by the provider crate's `build`.
    kind: String,
    /// Whether lookups run. A disabled provider owns no sources.
    #[serde(
        default = "IdentityProviderConfig::default_enabled",
        deserialize_with = "from_value_or_str"
    )]
    pub enabled: bool,
    /// Lookup endpoint; must be `https` with a host in `allowed_domains`.
    ///
    /// Optional for kinds that only read first-party cookies; kinds that
    /// make lookups reject a missing endpoint when they are built.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// Exact hosts the coordinator may call for this provider.
    #[serde(default, deserialize_with = "vec_from_seq_or_map")]
    pub allowed_domains: Vec<String>,
    /// Source domains this provider owns; each needs an `[[ec.partners]]` entry.
    #[serde(default, deserialize_with = "vec_from_seq_or_map")]
    pub sources: Vec<String>,
    /// TCF vendor ID that must have vendor consent, when set.
    #[serde(default)]
    pub tcf_vendor_id: Option<NonZeroU16>,
    /// When the provider's lookup runs on a navigation.
    #[serde(default)]
    pub collect: CollectTiming,
    /// Most lookups per EC hash per hour, when set; unset means unlimited.
    /// ECs behind one client IP share the budget.
    ///
    /// The Fastly limiter enforces this as a per-minute budget of at least
    /// one, so values below 60 behave like 60 per hour.
    #[serde(default)]
    pub rate_limit_per_hour: Option<NonZeroU32>,
    /// Secret Store key references, resolved at startup.
    #[serde(default)]
    pub secrets: ProviderSecrets,
    /// Provider-specific settings, parsed by the provider kind.
    ///
    /// Held as a JSON object because settings travel through the JSON app
    /// config pipeline.
    #[serde(default)]
    pub settings: serde_json::Map<String, JsonValue>,
    /// Whether `sources` came from the kind's defaults, so settings
    /// normalization generates their `[[ec.partners]]` entries.
    #[serde(skip)]
    sources_defaulted: bool,
}

impl<'de> Deserialize<'de> for IdentityProviderConfig {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut config = Self::deserialize(deserializer)?;
        config.apply_kind_defaults();
        Ok(config)
    }
}

impl Serialize for IdentityProviderConfig {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Self::serialize(self, serializer)
    }
}

impl IdentityProviderConfig {
    const fn default_enabled() -> bool {
        true
    }

    /// Fills `id` from the kind, and every default-able field left unset
    /// from the kind's [`crate::ec::provider_defaults::KindDefaults`].
    fn apply_kind_defaults(&mut self) {
        if self.id.is_empty() {
            self.id.clone_from(&self.kind);
        }
        let Some(defaults) = crate::ec::provider_defaults::defaults_for(&self.kind) else {
            return;
        };
        if self.endpoint.is_none() {
            self.endpoint = defaults.endpoint.map(str::to_owned);
        }
        if self.allowed_domains.is_empty() {
            self.allowed_domains = defaults
                .allowed_domains
                .iter()
                .map(|domain| (*domain).to_owned())
                .collect();
        }
        if self.sources.is_empty() && !defaults.sources.is_empty() {
            self.sources = defaults
                .sources
                .iter()
                .map(|source| (*source).to_owned())
                .collect();
            self.sources_defaulted = true;
        }
        if self.tcf_vendor_id.is_none() {
            self.tcf_vendor_id = defaults.tcf_vendor_id();
        }
    }

    /// Builds an enabled page-phase config with no TCF vendor, no rate limit,
    /// default secrets and empty provider settings.
    #[must_use]
    pub fn new(
        id: String,
        kind: String,
        endpoint: String,
        allowed_domains: Vec<String>,
        sources: Vec<String>,
    ) -> Self {
        Self {
            id,
            kind,
            enabled: true,
            endpoint: Some(endpoint),
            allowed_domains,
            sources,
            tcf_vendor_id: None,
            collect: CollectTiming::default(),
            rate_limit_per_hour: None,
            secrets: ProviderSecrets::default(),
            settings: serde_json::Map::new(),
            sources_defaulted: false,
        }
    }

    /// The configured implementation kind.
    #[must_use]
    pub fn kind(&self) -> &str {
        &self.kind
    }
}

/// When an identity provider's lookup runs on a navigation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CollectTiming {
    /// Before the response, within `identity_budget_ms`; results reach the
    /// navigation's own write and response.
    #[default]
    Page,
    /// After the response has been sent, within
    /// `identity_after_response_budget_ms`; results reach the row in one
    /// follow-up write and are served from the next page load.
    AfterResponse,
}

/// Rule that decides whether a client's device signals allow Edge Cookie
/// creation.
///
/// Mapped from `[ec].browser_gate`. Consent and the navigation policy still
/// apply under either rule.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserGate {
    /// Blocks only known non-browsers: a trusted JA4 whose TLS client family
    /// contradicts the User-Agent's browser family (unless
    /// `ja4_contradiction_exempt` exempts it), or JA4 and HTTP/2 fingerprints
    /// matching a known non-browser pattern (the built-in table lists none
    /// yet). Missing JA4 does not block.
    #[default]
    Lenient,
    /// Also requires a JA4 class and a recognized User-Agent platform, so a
    /// client without trusted JA4 does not create an identity. Only Fastly,
    /// and Axum with `EdgeZero`'s trusted JA4 proxy header, supply trusted JA4
    /// today; other adapters create no identity under this rule.
    ///
    /// This gates creation only. Fastly and Axum keep the identity graph for an
    /// existing EC that fails the rule, so reads still see a consented row,
    /// and gate that request's store writes on the same rule; a consent
    /// withdrawal is still written.
    Strict,
}

impl BrowserGate {
    #[allow(clippy::trivially_copy_pass_by_ref)]
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Which trusted JA4 and User-Agent contradictions stop blocking Edge Cookie
/// creation.
///
/// Mapped from `[ec].ja4_contradiction_exempt`. A contradiction is a trusted
/// JA4 whose TLS client family differs from the browser family the
/// User-Agent claims (ID-7). An exempted contradiction no longer blocks
/// creation under either [`BrowserGate`] rule.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Ja4ContradictionExempt {
    /// Exempts nothing: every contradiction blocks creation.
    #[default]
    Off,
    /// Exempts a non-browser TLS stack (such as Python's) behind a browser
    /// User-Agent, as a TLS-intercepting proxy in front of readers produces.
    /// A User-Agent of one browser engine over another engine's TLS stack
    /// still blocks.
    NonBrowser,
    /// Exempts every contradiction, which turns the rule off.
    All,
}

impl Ja4ContradictionExempt {
    #[allow(clippy::trivially_copy_pass_by_ref)]
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Secret values for one identity provider.
///
/// `EdgeZero` secret paths address fixed field names, so V1 supports one
/// optional bearer token per provider.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderSecrets {
    /// Secret Store key whose value is the provider's token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<Redacted<String>>,
}

/// Validated EC cookie lifetime in days, from 1 through 400 inclusive.
///
/// Defaults to 365 days. The private value ensures typed configuration cannot
/// bypass the same bounds enforced during TOML and JSON deserialization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct MaxAgeDays(u16);

impl Default for MaxAgeDays {
    fn default() -> Self {
        Self(365)
    }
}

impl TryFrom<u16> for MaxAgeDays {
    type Error = Report<TrustedServerError>;

    fn try_from(days: u16) -> Result<Self, Self::Error> {
        error_stack::ensure!(
            (1..=400).contains(&days),
            TrustedServerError::Configuration {
                message: "ec.max_age_days must be an integer between 1 and 400".to_owned(),
            }
        );
        Ok(Self(days))
    }
}

impl MaxAgeDays {
    /// Returns the cookie lifetime in seconds.
    ///
    /// The validated 400-day upper bound fits within an [`i32`].
    ///
    /// # Examples
    ///
    /// ```
    /// use trusted_server_core::settings::MaxAgeDays;
    ///
    /// let lifetime = MaxAgeDays::try_from(30).expect("should accept 30 days");
    /// assert_eq!(lifetime.as_seconds(), 2_592_000);
    /// ```
    #[must_use]
    pub fn as_seconds(self) -> i32 {
        i32::from(self.0) * 24 * 60 * 60
    }

    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

struct MaxAgeDaysVisitor;

impl Visitor<'_> for MaxAgeDaysVisitor {
    type Value = MaxAgeDays;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ec.max_age_days as an integer between 1 and 400")
    }

    fn visit_u64<E: de::Error>(self, days: u64) -> Result<Self::Value, E> {
        let days = u16::try_from(days)
            .map_err(|_| E::invalid_value(de::Unexpected::Unsigned(days), &self))?;
        MaxAgeDays::try_from(days).map_err(E::custom)
    }

    fn visit_i64<E: de::Error>(self, days: i64) -> Result<Self::Value, E> {
        let days = u16::try_from(days)
            .map_err(|_| E::invalid_value(de::Unexpected::Signed(days), &self))?;
        MaxAgeDays::try_from(days).map_err(E::custom)
    }
}

impl<'de> Deserialize<'de> for MaxAgeDays {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(MaxAgeDaysVisitor)
    }
}

/// The publisher endpoint that returns a signed-in visitor's hashed email
/// (`[ec.hashed_email]`, spec §8.7).
///
/// Identity providers with the hashed-email capability read their value
/// from its JSON response at their own path.
#[derive(Debug, Clone, Deserialize, Serialize, Validate)]
#[serde(deny_unknown_fields)]
#[validate(schema(function = validate_hashed_email_request, skip_on_field_errors = false))]
pub struct HashedEmailSource {
    /// Status endpoint; must be `https` with a host. Called with `method`,
    /// the visitor's whole `Cookie` header and the configured `headers`, so
    /// deploy validation also requires its host to be `publisher.domain` or a
    /// subdomain, and the URL to carry no username or password.
    #[validate(custom(function = HashedEmailSource::validate_endpoint))]
    pub endpoint: String,
    /// HTTP method of the status call, `GET` (default) or `POST`.
    #[serde(default)]
    pub method: HashedEmailMethod,
    /// Request body, sent as is; only with `POST`. Without a configured
    /// `content-type` header it is sent as `application/json`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// Extra request headers by name: a fixed value, or `{ cookie = "name" }`
    /// for the value of the visitor's cookie `name` (unquoted). Without that
    /// cookie the visitor cannot be signed in, so no call is made.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, HashedEmailHeader>,
    /// Cutoff for the status call, in milliseconds. The call shares the
    /// collection phase's identity budget with the lookups, so it must be
    /// below `identity_budget_ms`, and below
    /// `identity_after_response_budget_ms` when an after-response provider
    /// reads a hashed email.
    #[serde(
        default = "HashedEmailSource::default_timeout_ms",
        deserialize_with = "from_value_or_str"
    )]
    #[validate(range(
        min = 1,
        max = 1000,
        message = "must be between 1 and 1000 milliseconds"
    ))]
    pub timeout_ms: u64,
}

/// HTTP method of the hashed-email status call.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum HashedEmailMethod {
    /// `GET`, without a body.
    #[default]
    Get,
    /// `POST`, with the configured `body`, if any.
    Post,
}

/// Value of an extra header on the hashed-email status call.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum HashedEmailHeader {
    /// A fixed value. It is stored in plain app config, with no secret-store
    /// reference, so it must never carry a credential.
    Value(String),
    /// The value of the visitor's cookie `cookie`, unquoted.
    Cookie {
        /// Cookie name.
        cookie: String,
    },
}

/// Headers the status call sets itself, which `headers` may not set.
const HASHED_EMAIL_RESERVED_HEADERS: [&str; 4] =
    ["cookie", "host", "content-length", "transfer-encoding"];

fn validate_hashed_email_request(source: &HashedEmailSource) -> Result<(), ValidationError> {
    source.request_error().map_or(Ok(()), |message| {
        Err(ValidationError::new("hashed_email_request").with_message(message.into()))
    })
}

impl HashedEmailSource {
    /// Why the configured method, body and headers cannot form a request, if
    /// they cannot: a body without `POST`, a header name that is not valid
    /// or that the call sets itself, a fixed value that is not a valid header
    /// value, or an empty cookie name.
    #[must_use]
    pub fn request_error(&self) -> Option<String> {
        if self.body.is_some() && self.method != HashedEmailMethod::Post {
            return Some("body is only sent with method = \"POST\"".to_owned());
        }
        for (name, value) in &self.headers {
            let lower = name.to_ascii_lowercase();
            if http::HeaderName::from_bytes(lower.as_bytes()).is_err() {
                return Some(format!("header `{name}` is not a valid header name"));
            }
            if HASHED_EMAIL_RESERVED_HEADERS.contains(&lower.as_str()) {
                return Some(format!("header `{name}` is set by Trusted Server"));
            }
            match value {
                HashedEmailHeader::Value(value) if http::HeaderValue::from_str(value).is_err() => {
                    return Some(format!("header `{name}` has an invalid value"));
                }
                HashedEmailHeader::Cookie { cookie } if cookie.trim().is_empty() => {
                    return Some(format!("header `{name}` names an empty cookie"));
                }
                _ => {}
            }
        }
        None
    }

    /// Default status call cutoff (100 ms), half the default page-phase
    /// identity budget.
    #[must_use]
    pub const fn default_timeout_ms() -> u64 {
        100
    }

    /// The parsed endpoint, when it is `https` with a host.
    #[must_use]
    pub fn endpoint_url(&self) -> Option<Url> {
        Url::parse(&self.endpoint)
            .ok()
            .filter(|url| url.scheme() == "https" && url.host_str().is_some())
    }

    fn validate_endpoint(endpoint: &str) -> Result<(), ValidationError> {
        let valid = Url::parse(endpoint)
            .ok()
            .is_some_and(|url| url.scheme() == "https" && url.host_str().is_some());
        if valid {
            Ok(())
        } else {
            Err(ValidationError::new("hashed_email_endpoint")
                .with_message("must be an https URL with a host".into()))
        }
    }
}

/// Edge Cookie (EC) configuration.
///
/// Mapped from the `[ec]` TOML section. Controls EC identity generation,
/// KV store names, and partner registry.
#[derive(Debug, Clone, Deserialize, Serialize, Validate)]
#[serde(deny_unknown_fields)]
pub struct Ec {
    /// EC cookie lifetime in days, from 1 through 400. Defaults to 365.
    #[serde(default, skip_serializing_if = "MaxAgeDays::is_default")]
    pub max_age_days: MaxAgeDays,

    /// Renew a held EC on eligible, consented publisher documents without extra reads.
    ///
    /// Defaults to disabled.
    #[serde(default, skip_serializing_if = "is_false")]
    pub sliding_refresh: bool,

    /// Publisher passphrase used as HMAC key for EC generation.
    #[validate(custom(function = Ec::validate_passphrase))]
    pub passphrase: Redacted<String>,

    /// Fastly KV store name for the EC identity graph.
    #[serde(default)]
    pub ec_store: Option<String>,

    /// Explicit persistence provider or the Fastly store-only shorthand.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<crate::ec::storage::EcStorage>,

    /// Maximum number of pull-sync lookups dispatched per navigation; 0
    /// means no limit.
    #[serde(default = "Ec::default_pull_sync_concurrency")]
    pub pull_sync_concurrency: usize,

    /// Entries with `cluster_size` at or below this value are treated as
    /// individual users for identity resolution. B2B publishers should
    /// raise this to 50+ since readers are frequently on office networks.
    #[serde(default = "Ec::default_cluster_trust_threshold")]
    pub cluster_trust_threshold: u32,

    /// Legacy cluster re-check interval retained for config compatibility.
    ///
    /// EC identity entries no longer store cluster-check timestamps, so this
    /// value is not used. `/_ts/api/v1/identify` computes cluster size only
    /// when an entry does not already have a stored `cluster_size`.
    #[serde(default = "Ec::default_cluster_recheck_secs")]
    pub cluster_recheck_secs: u64,

    /// Partners (SSPs, DSPs, identity vendors) for EC identity sync.
    #[serde(default, deserialize_with = "vec_from_seq_or_map")]
    #[validate(nested)]
    pub partners: Vec<EcPartner>,

    /// Shared time budget, in milliseconds, for all provider lookups on one
    /// navigation.
    ///
    /// `Ec` denies unknown fields, so this and the other identity fields are
    /// skipped from serialization at their defaults: a config blob without
    /// providers then still loads in a runtime built before them.
    #[serde(
        default = "Ec::default_identity_budget_ms",
        skip_serializing_if = "Ec::is_default_identity_budget_ms",
        deserialize_with = "from_value_or_str"
    )]
    #[validate(range(
        min = 1,
        max = 1000,
        message = "must be between 1 and 1000 milliseconds"
    ))]
    pub identity_budget_ms: u64,

    /// Time budget, in milliseconds, for lookups of providers with
    /// `collect = "after_response"`, measured from lookup dispatch.
    ///
    /// On Axum the complete registered task also uses this budget, starting
    /// when the SDK releases the response body, before the live-row read.
    /// This includes the guarded follow-up write. The shared shutdown grace
    /// can cancel the task sooner.
    #[serde(
        default = "Ec::default_identity_after_response_budget_ms",
        skip_serializing_if = "Ec::is_default_identity_after_response_budget_ms",
        deserialize_with = "from_value_or_str"
    )]
    #[validate(range(
        min = 1,
        max = 5000,
        message = "must be between 1 and 5000 milliseconds"
    ))]
    pub identity_after_response_budget_ms: u64,

    /// Server-side identity providers.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "vec_from_seq_or_map"
    )]
    pub identity_providers: Vec<IdentityProviderConfig>,

    /// Device-signal rule for Edge Cookie creation; `lenient` by default.
    ///
    /// Skipped from serialization at its default, like the identity fields,
    /// so a config blob that leaves it unset still loads in a runtime built
    /// before it.
    #[serde(default, skip_serializing_if = "BrowserGate::is_default")]
    pub browser_gate: BrowserGate,

    /// JA4 and User-Agent contradictions that do not block Edge Cookie
    /// creation; `off` by default, so every contradiction blocks.
    ///
    /// Skipped from serialization at its default, like `browser_gate`.
    #[serde(default, skip_serializing_if = "Ja4ContradictionExempt::is_default")]
    pub ja4_contradiction_exempt: Ja4ContradictionExempt,

    /// The publisher endpoint that returns a signed-in visitor's hashed
    /// email, for providers with the hashed-email capability.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(nested)]
    pub hashed_email: Option<HashedEmailSource>,

    /// Forwards the `ts-eids` cookie to the publisher origin.
    ///
    /// Off by default: Trusted Server still reads `ts-eids`, but strips it
    /// from the origin request so it cannot push the `Cookie` header past
    /// the origin's header size limit. Turn it on only for an origin that
    /// reads `ts-eids` itself.
    #[serde(default, skip_serializing_if = "core::ops::Not::not")]
    pub forward_eids_cookie_to_origin: bool,
}

// Not derived: the identity budgets default to their serde defaults so a
// default `Ec` passes the budget range checks and serializes no identity keys.
impl Default for Ec {
    fn default() -> Self {
        Self {
            max_age_days: MaxAgeDays::default(),
            sliding_refresh: false,
            passphrase: Redacted::default(),
            ec_store: None,
            storage: None,
            pull_sync_concurrency: 0,
            cluster_trust_threshold: 0,
            cluster_recheck_secs: 0,
            partners: Vec::new(),
            identity_budget_ms: Self::default_identity_budget_ms(),
            identity_after_response_budget_ms: Self::default_identity_after_response_budget_ms(),
            identity_providers: Vec::new(),
            browser_gate: BrowserGate::default(),
            ja4_contradiction_exempt: Ja4ContradictionExempt::default(),
            hashed_email: None,
            forward_eids_cookie_to_origin: false,
        }
    }
}

impl Ec {
    /// Known placeholder values that must not be used in production.
    pub const PASSPHRASE_PLACEHOLDERS: &[&str] = &[
        "secret-key",
        "secret_key",
        "trusted-server",
        "trusted-server-placeholder-secret",
        "replace-with-random-ec-passphrase",
    ];

    /// Adds an `[[ec.partners]]` entry for each default source of an enabled
    /// `[[ec.identity_providers]]` entry that did not write `sources`, unless
    /// a written entry has that `source_domain`.
    ///
    /// Idempotent: a config that already went through it is unchanged.
    pub fn apply_provider_defaults(&mut self) {
        for config in &self.identity_providers {
            if !config.sources_defaulted || !config.enabled {
                continue;
            }
            let Some(defaults) = crate::ec::provider_defaults::defaults_for(&config.kind) else {
                continue;
            };
            for source in defaults.sources {
                let written = self.partners.iter().any(|partner| {
                    partner
                        .source_domain
                        .trim_end_matches('.')
                        .eq_ignore_ascii_case(source)
                });
                if !written {
                    self.partners.push(defaults.partner_for(source));
                }
            }
        }
    }

    /// Normalizes every partner's `pull_sync_allowed_domains`: trimmed,
    /// lowercased and without a trailing dot, matching how request hosts are
    /// compared.
    fn normalize_pull_sync_domains(&mut self) {
        for domain in self
            .partners
            .iter_mut()
            .flat_map(|partner| partner.pull_sync_allowed_domains.iter_mut())
        {
            *domain = domain.trim().trim_end_matches('.').to_ascii_lowercase();
        }
    }

    /// Default maximum pull-sync lookups per navigation.
    #[must_use]
    pub const fn default_pull_sync_concurrency() -> usize {
        3
    }

    /// Default cluster trust threshold.
    #[must_use]
    pub const fn default_cluster_trust_threshold() -> u32 {
        10
    }

    /// Default cluster re-check interval (1 hour).
    #[must_use]
    pub const fn default_cluster_recheck_secs() -> u64 {
        3600
    }

    /// Default shared identity lookup budget (200 ms).
    #[must_use]
    pub const fn default_identity_budget_ms() -> u64 {
        200
    }

    /// Default after-response identity lookup budget (2 s).
    #[must_use]
    pub const fn default_identity_after_response_budget_ms() -> u64 {
        2000
    }

    #[allow(clippy::trivially_copy_pass_by_ref)]
    fn is_default_identity_budget_ms(value: &u64) -> bool {
        *value == Self::default_identity_budget_ms()
    }

    #[allow(clippy::trivially_copy_pass_by_ref)]
    fn is_default_identity_after_response_budget_ms(value: &u64) -> bool {
        *value == Self::default_identity_after_response_budget_ms()
    }

    /// Returns `true` if `passphrase` matches a known placeholder value
    /// (case-insensitive).
    #[must_use]
    pub fn is_placeholder_passphrase(passphrase: &str) -> bool {
        Self::PASSPHRASE_PLACEHOLDERS
            .iter()
            .any(|p| p.eq_ignore_ascii_case(passphrase))
    }

    /// Minimum passphrase length for HMAC-SHA256 key strength.
    ///
    /// The EC passphrase is long-lived keying material for visitor ID
    /// derivation. Operators should use a high-entropy random passphrase per
    /// the EC setup and key-rotation documentation.
    const MIN_PASSPHRASE_LENGTH: usize = 32;

    /// Validates that the passphrase is not empty and meets minimum length.
    ///
    /// # Errors
    ///
    /// Returns a validation error if the passphrase is empty or shorter
    /// than [`Self::MIN_PASSPHRASE_LENGTH`] characters.
    pub fn validate_passphrase(passphrase: &Redacted<String>) -> Result<(), ValidationError> {
        if passphrase.expose().is_empty() {
            return Err(ValidationError::new("empty_passphrase"));
        }
        if passphrase.expose().len() < Self::MIN_PASSPHRASE_LENGTH {
            return Err(ValidationError::new("short_passphrase"));
        }
        Ok(())
    }
}

#[derive(Debug, Default, Clone, Deserialize, Serialize, Validate)]
#[serde(deny_unknown_fields)]
pub struct Rewrite {
    /// Hosts never rewritten, for assets and click-through links.
    ///
    /// Each entry is an exact host or `*.example.com`, which matches the apex
    /// and any subdomain. Matching is case-insensitive. Wins over
    /// [`Self::include_domains`].
    #[serde(default)]
    pub exclude_domains: Vec<String>,
    /// When non-empty, the only hosts whose asset URLs are rewritten to
    /// `/first-party/proxy`.
    ///
    /// Same pattern syntax as [`Self::exclude_domains`]. Empty (the default)
    /// proxies every eligible asset URL. Never applies to click-through links.
    /// The default is omitted from serialized config so older binaries, which
    /// reject unknown fields, can still read it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[validate(custom(function = validate_include_domains))]
    pub include_domains: Vec<String>,
}

impl Rewrite {
    /// Returns `true` when an asset URL on `host` should be rewritten to
    /// `/first-party/proxy`.
    ///
    /// The host must not match [`Self::exclude_domains`], and must match
    /// [`Self::include_domains`] when that list is non-empty. Matching is
    /// case-insensitive; see `crate::proxy::is_host_allowed` for the pattern rules.
    #[must_use]
    pub fn should_proxy_asset(&self, host: &str) -> bool {
        !self.is_excluded_host(host) && is_host_permitted(&self.include_domains, host)
    }

    /// Returns `true` when a click-through URL on `host` should be wrapped in
    /// `/first-party/click`.
    ///
    /// Only [`Self::exclude_domains`] applies to click-through links.
    #[must_use]
    pub fn should_wrap_click(&self, host: &str) -> bool {
        !self.is_excluded_host(host)
    }

    fn is_excluded_host(&self, host: &str) -> bool {
        self.exclude_domains
            .iter()
            .any(|pattern| is_host_allowed(host, pattern))
    }

    /// Trims and lowercases host patterns in place.
    ///
    /// Empty and bare `*` entries in `exclude_domains` are dropped with a
    /// warning: neither can match a host, so dropping them changes no behavior.
    /// Other entries that no URL host can match are kept and reported by
    /// position, counted before that drop; see
    /// [`Self::inert_exclude_domain_warnings`]. `ts config push` stores the
    /// normalized list, so positions logged at the edge can sit lower than the
    /// ones `ts config validate` prints when empty or `*` entries came first.
    fn normalize(&mut self) {
        let (exclude_domains, warnings) = Self::normalized_exclude_domains(&self.exclude_domains);
        self.exclude_domains = exclude_domains;
        self.include_domains = self
            .include_domains
            .iter()
            .map(|pattern| pattern.trim().to_ascii_lowercase())
            .collect();
        for warning in &warnings {
            log::warn!("{warning}");
        }
    }

    /// Returns the trimmed, lowercased `exclude_domains` entries without empty
    /// and bare `*` entries, plus the warnings [`Self::normalize`] logs.
    ///
    /// Inert-entry warnings are built from `patterns` before the drop, so
    /// their positions match the configured list.
    fn normalized_exclude_domains(patterns: &[String]) -> (Vec<String>, Vec<String>) {
        // An `exclude_domains` entry that can never equal a URL host keeps its
        // host proxied and receiving `ts-ec`. Rejecting it would stop existing
        // blobs from loading, so warn once per entry and keep it.
        let mut warnings = Self::inert_exclude_domain_warnings(patterns);
        let normalized: Vec<String> = patterns
            .iter()
            .map(|pattern| pattern.trim().to_ascii_lowercase())
            .filter(|pattern| !pattern.is_empty() && pattern != "*")
            .collect();
        if normalized.len() < patterns.len() {
            warnings.insert(
                0,
                "rewrite.exclude_domains: removed empty or bare \"*\" entries, which never match a host"
                    .to_owned(),
            );
        }
        (normalized, warnings)
    }

    /// Returns one warning per `exclude_domains` entry that never matches a URL
    /// host.
    ///
    /// Each warning names the entry by its index in `patterns` and gives a
    /// static reason. It never includes the raw value, which may be a pasted URL
    /// carrying credentials or control characters. Empty and bare `*` entries
    /// are skipped because [`Self::normalize`] drops them with its own warning.
    fn inert_exclude_domain_warnings(patterns: &[String]) -> Vec<String> {
        patterns
            .iter()
            .enumerate()
            .filter_map(|(index, pattern)| {
                let pattern = pattern.trim().to_ascii_lowercase();
                if pattern.is_empty() || pattern == "*" {
                    return None;
                }
                Self::check_exclude_domain(&pattern).err().map(|reason| {
                    format!(
                        "rewrite.exclude_domains[{index}] never matches a URL host ({reason}); the entry is kept"
                    )
                })
            })
            .collect()
    }

    /// Checks one normalized `exclude_domains` entry, returning why no fetched
    /// URL can match it.
    ///
    /// Looser than the `include_domains` grammar on purpose: a trailing `.`, a
    /// `_` and a wildcard IP address all still match a URL host, and a
    /// trailing-dot entry is the only way to exclude `blocked.example.com.`.
    fn check_exclude_domain(pattern: &str) -> Result<(), &'static str> {
        let host = pattern.strip_prefix("*.").unwrap_or(pattern);
        let labels = host.strip_suffix('.').unwrap_or(host);
        if host.contains('*') {
            Err("`*` other than a leading `*.`")
        } else if labels.split('.').any(str::is_empty) {
            Err("leading `.` or empty label")
        } else {
            check_host_round_trip(host)
        }
    }
}

#[derive(Debug, Default, Clone, Deserialize, Serialize, Validate)]
#[serde(deny_unknown_fields)]
pub struct Handler {
    #[validate(length(min = 1), custom(function = validate_path))]
    pub path: String,
    #[validate(custom(function = validate_redacted_not_empty))]
    pub username: Redacted<String>,
    #[validate(custom(function = validate_redacted_not_empty))]
    pub password: Redacted<String>,
    #[serde(skip, default)]
    #[validate(skip)]
    regex: OnceLock<Result<Regex, String>>,
}

impl Handler {
    /// Known handler password placeholders that must not be used in deployments.
    pub const PASSWORD_PLACEHOLDERS: &[&str] = &[
        "replace-with-admin-password-32-bytes",
        "replace-with-admin-password",
        "change-me-admin-password",
    ];

    /// Returns `true` if `password` matches a known placeholder value
    /// (case-insensitive).
    #[must_use]
    pub fn is_placeholder_password(password: &str) -> bool {
        let password = password.trim();
        Self::PASSWORD_PLACEHOLDERS
            .iter()
            .any(|placeholder| placeholder.eq_ignore_ascii_case(password))
    }

    fn compiled_regex(&self) -> Result<&Regex, Report<TrustedServerError>> {
        match self
            .regex
            .get_or_init(|| Regex::new(&self.path).map_err(|err| err.to_string()))
        {
            Ok(regex) => Ok(regex),
            Err(message) => Err(Report::new(TrustedServerError::Configuration {
                message: format!(
                    "Handler path regex `{}` failed to compile: {message}",
                    self.path
                ),
            })),
        }
    }

    /// Eagerly compile the handler regex to fail fast during startup.
    ///
    /// # Errors
    ///
    /// Returns a configuration error if the handler path regex does not compile.
    pub fn prepare_runtime(&self) -> Result<(), Report<TrustedServerError>> {
        self.compiled_regex().map(|_| ())
    }

    /// Determine whether this handler applies to the request path.
    ///
    /// # Errors
    ///
    /// Returns a configuration error if the handler path regex does not compile.
    pub fn matches_path(&self, path: &str) -> Result<bool, Report<TrustedServerError>> {
        self.compiled_regex().map(|regex| regex.is_match(path))
    }
}

#[derive(Debug, Default, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RequestSigning {
    #[serde(default = "default_request_signing_enabled")]
    pub enabled: bool,
    pub config_store_id: String,
    pub secret_store_id: String,
}

impl RequestSigning {
    /// Reserved example store-id values from the config template, plus the
    /// empty string, that must not be deployed while request signing is enabled.
    pub const STORE_ID_PLACEHOLDERS: &[&str] = &[
        "<management-config-store-id>",
        "<management-secret-store-id>",
    ];

    /// Returns `true` if `store_id` is empty or a known template placeholder
    /// (case-insensitive).
    #[must_use]
    pub fn is_placeholder_store_id(store_id: &str) -> bool {
        let store_id = store_id.trim();
        store_id.is_empty()
            || Self::STORE_ID_PLACEHOLDERS
                .iter()
                .any(|p| p.eq_ignore_ascii_case(store_id))
    }

    /// Returns `true` if `store_id` cannot be deployed as-is: a placeholder, or
    /// a value with surrounding whitespace that the key-management routes would
    /// forward to the management API verbatim.
    #[must_use]
    pub fn is_unusable_store_id(store_id: &str) -> bool {
        Self::is_placeholder_store_id(store_id) || store_id != store_id.trim()
    }
}

fn default_request_signing_enabled() -> bool {
    false
}

fn default_s3_access_key_id() -> Redacted<String> {
    Redacted::new("access_key_id".to_string())
}

fn default_s3_secret_access_key() -> Redacted<String> {
    Redacted::new("secret_access_key".to_string())
}

fn default_asset_image_optimizer_enabled() -> bool {
    true
}

fn default_profile_param() -> String {
    "profile".to_string()
}

fn default_aspect_ratio_param() -> String {
    "ar".to_string()
}

fn default_debug_param() -> String {
    "_io_debug".to_string()
}

fn default_default_profile() -> String {
    "default".to_string()
}

fn default_crop_offset_x_param() -> String {
    "x".to_string()
}

fn default_crop_offset_y_param() -> String {
    "y".to_string()
}

fn default_crop_offset_buckets() -> Vec<u32> {
    vec![10, 30, 50, 70, 90]
}

fn default_crop_offset_value() -> u32 {
    50
}

/// Query-string handling policy for upstream origin requests.
///
/// Plain asset routes default to [`Self::Preserve`]. Image-optimized asset
/// routes default to [`Self::Strip`] because transformation query parameters are
/// not usually part of the origin object identity.
#[derive(Debug, Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OriginQueryPolicy {
    /// Preserve the incoming query string on the origin request.
    Preserve,
    /// Strip the incoming query string before sending to origin.
    Strip,
}

/// Authentication configuration for an asset origin.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssetOriginAuth {
    /// Sign asset origin requests with AWS Signature Version 4 for `S3`.
    #[serde(rename = "s3_sigv4", alias = "s3_sig_v4")]
    S3SigV4(S3SigV4AuthConfig),
}

impl AssetOriginAuth {
    fn normalize(&mut self) {
        match self {
            Self::S3SigV4(config) => config.normalize(),
        }
    }

    fn prepare_runtime(&self) -> Result<(), Report<TrustedServerError>> {
        match self {
            Self::S3SigV4(config) => config.prepare_runtime(),
        }
    }

    /// Return the configured origin query policy, if any.
    #[must_use]
    pub fn origin_query_policy(&self) -> Option<OriginQueryPolicy> {
        match self {
            Self::S3SigV4(config) => config.origin_query,
        }
    }
}

/// AWS Signature Version 4 configuration for `S3` asset origins.
///
/// The route `origin_url` must use the same `S3` host that `AWS` validates in
/// the `SigV4` canonical request. Credential fields hold secret-store key names
/// in app config and resolved values at runtime.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct S3SigV4AuthConfig {
    /// `AWS` region used in the credential scope.
    pub region: String,
    /// Deprecated per-route store selector accepted for migration only.
    #[serde(default, skip_serializing)]
    pub secret_store: Option<String>,
    /// Secret reference containing the `AWS` access key ID.
    #[serde(default = "default_s3_access_key_id")]
    pub access_key_id: Redacted<String>,
    /// Secret reference containing the `AWS` secret access key.
    #[serde(default = "default_s3_secret_access_key")]
    pub secret_access_key: Redacted<String>,
    /// Optional secret reference containing an `AWS` session token.
    #[serde(default)]
    pub session_token: Option<Redacted<String>>,
    /// Query-string handling policy for the signed `S3` origin request.
    ///
    /// Set this to `strip` when request query parameters are transformation
    /// inputs rather than `S3` object identity. If omitted, image-optimized routes
    /// strip queries and plain routes preserve them.
    #[serde(default)]
    pub origin_query: Option<OriginQueryPolicy>,
}

fn s3_region_is_valid(region: &str) -> bool {
    region
        .bytes()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

impl S3SigV4AuthConfig {
    fn normalize(&mut self) {
        self.region = self.region.trim().to_string();
        if self.secret_store.take().is_some() {
            log::warn!(
                "S3 secret_store is deprecated and ignored; static credentials resolve through the default app-config secret store"
            );
        }
        self.access_key_id = Redacted::new(self.access_key_id.expose().trim().to_string());
        self.secret_access_key = Redacted::new(self.secret_access_key.expose().trim().to_string());
        self.session_token = self.session_token.take().and_then(|value| {
            let value = value.expose().trim().to_string();
            (!value.is_empty()).then(|| Redacted::new(value))
        });
    }

    fn prepare_runtime(&self) -> Result<(), Report<TrustedServerError>> {
        if self.region.is_empty() {
            return Err(Report::new(TrustedServerError::Configuration {
                message: "proxy.asset_routes auth s3_sigv4 region must not be empty".to_string(),
            }));
        }
        if !s3_region_is_valid(&self.region) {
            return Err(Report::new(TrustedServerError::Configuration {
                message:
                    "proxy.asset_routes auth s3_sigv4 region must contain only lowercase letters, digits, and '-'"
                        .to_string(),
            }));
        }
        if self.access_key_id.expose().is_empty() || self.secret_access_key.expose().is_empty() {
            return Err(Report::new(TrustedServerError::Configuration {
                message: "proxy.asset_routes auth s3_sigv4 credentials must not be empty after secret resolution"
                    .to_string(),
            }));
        }
        Ok(())
    }
}

/// Route-level Image Optimizer configuration for asset proxying.
///
/// This block only selects the processing region and profile set. The actual
/// transformation table lives under top-level [`ImageOptimizerSettings`] so
/// multiple routes can share one closed set of profiles.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AssetImageOptimizerConfig {
    /// Enables Image Optimizer for this route when the table is present.
    #[serde(
        default = "default_asset_image_optimizer_enabled",
        deserialize_with = "bool_from_bool_or_str"
    )]
    pub enabled: bool,
    /// Image Optimizer processing region.
    pub region: String,
    /// Name of the top-level profile set used to convert request query params.
    pub profile_set: String,
    /// Query-string handling policy for the origin request.
    ///
    /// `preserve` is rejected while Image Optimizer is enabled because Fastly `IO`
    /// can interpret arbitrary request query parameters as transformation
    /// inputs outside the configured profile table.
    #[serde(default)]
    pub origin_query: Option<OriginQueryPolicy>,
}

impl AssetImageOptimizerConfig {
    fn normalize(&mut self) {
        self.region = self.region.trim().to_string();
        self.profile_set = self.profile_set.trim().to_string();
    }

    fn prepare_runtime(&self) -> Result<(), Report<TrustedServerError>> {
        if !self.enabled {
            return Ok(());
        }
        if self.region.is_empty() || self.profile_set.is_empty() {
            return Err(Report::new(TrustedServerError::Configuration {
                message:
                    "proxy.asset_routes image_optimizer region and profile_set must not be empty"
                        .to_string(),
            }));
        }
        if image_optimizer_region(&self.region).is_none() {
            return Err(Report::new(TrustedServerError::Configuration {
                message: format!(
                    "proxy.asset_routes image_optimizer region `{}` is not supported",
                    self.region
                ),
            }));
        }
        Ok(())
    }
}

/// Behavior when a requested image profile is missing or unknown.
#[derive(Debug, Clone, Copy, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UnknownProfilePolicy {
    /// Use the configured default profile.
    #[default]
    UseDefault,
    /// Reject the request.
    Reject,
}

/// Top-level reusable Image Optimizer configuration.
///
/// Profile sets are keyed by arbitrary deployment-local names. Keep customer or
/// site-specific profile tables in private configuration overlays when those
/// values should not be committed to the public repository.
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ImageOptimizerSettings {
    /// Named profile sets referenced by asset routes.
    #[serde(default)]
    pub profile_sets: HashMap<String, ImageOptimizerProfileSet>,
}

impl ImageOptimizerSettings {
    /// Trim image configuration keys and values, rejecting keys that collide after trimming.
    ///
    /// # Errors
    ///
    /// Returns a configuration error if retained profile-set or profile keys
    /// collide after trimming.
    fn normalize(&mut self) -> Result<(), Report<TrustedServerError>> {
        validate_trimmed_image_optimizer_keys(
            self.profile_sets.keys(),
            "image_optimizer.profile_sets",
        )?;
        let mut profile_sets: Vec<_> = self.profile_sets.iter().collect();
        profile_sets.sort_unstable_by_key(|(name, _)| *name);
        for (name, profile_set) in profile_sets {
            if !name.trim().is_empty() {
                validate_trimmed_image_optimizer_keys(
                    profile_set.profiles.keys(),
                    &format!("image_optimizer.profile_sets.{name:?}.profiles"),
                )?;
            }
        }

        self.profile_sets = self
            .profile_sets
            .drain()
            .map(|(key, mut profile_set)| {
                profile_set.normalize();
                (key.trim().to_string(), profile_set)
            })
            .filter(|(key, _)| !key.is_empty())
            .collect();
        Ok(())
    }

    /// Eagerly validate configured image profile sets.
    pub(crate) fn prepare_runtime(&self) -> Result<(), Report<TrustedServerError>> {
        for (name, profile_set) in &self.profile_sets {
            profile_set.prepare_runtime(name)?;
        }
        Ok(())
    }
}

/// Check retained image configuration keys before normalization discards originals.
///
/// # Errors
///
/// Returns a configuration error naming both original keys when they trim to
/// the same non-empty name.
fn validate_trimmed_image_optimizer_keys<'a>(
    keys: impl Iterator<Item = &'a String>,
    path: &str,
) -> Result<(), Report<TrustedServerError>> {
    let mut names: Vec<_> = keys
        .map(|key| (key.trim(), key.as_str()))
        .filter(|(trimmed, _)| !trimmed.is_empty())
        .collect();
    names.sort_unstable();

    for pair in names.windows(2) {
        let (trimmed, first) = pair[0];
        let (next_trimmed, second) = pair[1];
        if trimmed == next_trimmed {
            return Err(Report::new(TrustedServerError::Configuration {
                message: format!(
                    "{path} keys {first:?} and {second:?} collide after trimming to {trimmed:?}"
                ),
            }));
        }
    }
    Ok(())
}

/// Named set of profile-table Image Optimizer mappings.
///
/// Each profile value is a URL-encoded parameter string using the strict
/// supported subset: `quality`, `resize-filter`, `format`, `width`, `height`,
/// and `crop`. Profile-specific parameters override [`Self::base_params`].
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ImageOptimizerProfileSet {
    /// Params applied to every profile before profile-specific params.
    #[serde(default)]
    pub base_params: String,
    /// Profile used when the query omits or does not recognize a profile.
    #[serde(default = "default_default_profile")]
    pub default_profile: String,
    /// Unknown profile handling policy.
    #[serde(default)]
    pub unknown_profile: UnknownProfilePolicy,
    /// Query parameter that carries the profile name.
    #[serde(default = "default_profile_param")]
    pub profile_param: String,
    /// Query parameter that carries an aspect ratio override.
    #[serde(default = "default_aspect_ratio_param")]
    pub aspect_ratio_param: String,
    /// Query parameter that disables `IO` for a request when set to `1`.
    #[serde(default = "default_debug_param")]
    pub debug_param: String,
    /// Profile name to IO param string mapping.
    ///
    /// Values use query-string syntax, for example `format=auto&width=828`.
    #[serde(default)]
    pub profiles: HashMap<String, String>,
    /// Optional aspect-ratio override rules.
    #[serde(default)]
    pub aspect_ratios: Option<ImageOptimizerAspectRatioConfig>,
    /// Optional crop offset bucketing rules.
    #[serde(default)]
    pub crop_offsets: Option<ImageOptimizerCropOffsetsConfig>,
}

impl ImageOptimizerProfileSet {
    fn normalize(&mut self) {
        self.base_params = self.base_params.trim().to_string();
        self.default_profile = self.default_profile.trim().to_string();
        self.profile_param = self.profile_param.trim().to_string();
        self.aspect_ratio_param = self.aspect_ratio_param.trim().to_string();
        self.debug_param = self.debug_param.trim().to_string();
        self.profiles = self
            .profiles
            .drain()
            .map(|(key, value)| (key.trim().to_string(), value.trim().to_string()))
            .filter(|(key, _)| !key.is_empty())
            .collect();
        if let Some(config) = &mut self.aspect_ratios {
            config.normalize();
        }
        if let Some(config) = &mut self.crop_offsets {
            config.normalize();
        }
    }

    fn prepare_runtime(&self, name: &str) -> Result<(), Report<TrustedServerError>> {
        if self.default_profile.is_empty()
            || self.profile_param.is_empty()
            || self.aspect_ratio_param.is_empty()
            || self.debug_param.is_empty()
        {
            return Err(Report::new(TrustedServerError::Configuration {
                message: format!(
                    "image_optimizer.profile_sets `{name}` parameter names and default_profile must not be empty"
                ),
            }));
        }
        if !self.profiles.contains_key(&self.default_profile) {
            return Err(Report::new(TrustedServerError::Configuration {
                message: format!(
                    "image_optimizer.profile_sets `{name}` default_profile `{}` is not defined",
                    self.default_profile
                ),
            }));
        }
        validate_image_optimizer_profile_set(name, self)?;
        if let Some(config) = &self.aspect_ratios {
            config.prepare_runtime(name, &self.profiles)?;
        }
        if let Some(config) = &self.crop_offsets {
            config.prepare_runtime(name)?;
        }
        Ok(())
    }
}

/// Aspect-ratio override configuration for an Image Optimizer profile set.
///
/// When a request uses an allowed profile and an allowed ratio value, the
/// profile crop is replaced with an aspect-ratio crop derived from the request
/// query value.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ImageOptimizerAspectRatioConfig {
    /// Allowed aspect ratio query values such as `1-1` or `16-9`.
    #[serde(default, deserialize_with = "vec_from_seq_or_map")]
    pub allowed: Vec<String>,
    /// Profiles that accept aspect-ratio overrides.
    #[serde(default, deserialize_with = "vec_from_seq_or_map")]
    pub profiles: Vec<String>,
}

impl ImageOptimizerAspectRatioConfig {
    fn normalize(&mut self) {
        self.allowed = self
            .allowed
            .iter()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .collect();
        self.profiles = self
            .profiles
            .iter()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .collect();
    }

    fn prepare_runtime(
        &self,
        name: &str,
        configured_profiles: &HashMap<String, String>,
    ) -> Result<(), Report<TrustedServerError>> {
        for ratio in &self.allowed {
            if parse_aspect_ratio_value(ratio).is_none() {
                return Err(Report::new(TrustedServerError::Configuration {
                    message: format!(
                        "image_optimizer.profile_sets `{name}` aspect ratio `{ratio}` must look like `width-height`"
                    ),
                }));
            }
        }
        for profile in &self.profiles {
            if !configured_profiles.contains_key(profile) {
                return Err(Report::new(TrustedServerError::Configuration {
                    message: format!(
                        "image_optimizer.profile_sets `{name}` aspect ratio profile `{profile}` is not defined"
                    ),
                }));
            }
        }
        Ok(())
    }
}

/// Behavior when a bare crop has no explicit x/y offsets.
#[derive(Debug, Clone, Copy, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MissingCropOffsetMode {
    /// Append Fastly `IO` `smart` crop mode.
    #[default]
    Smart,
    /// Leave the crop as-is.
    None,
}

/// Crop offset normalization configuration.
///
/// Offset bucketing caps output variant cardinality. Request values outside
/// `0..=100` or values that fail to parse fall back to [`Self::default`].
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ImageOptimizerCropOffsetsConfig {
    /// Enable crop offset normalization.
    #[serde(
        default = "default_asset_image_optimizer_enabled",
        deserialize_with = "bool_from_bool_or_str"
    )]
    pub enabled: bool,
    /// Query parameter containing the x-axis offset.
    #[serde(default = "default_crop_offset_x_param")]
    pub x_param: String,
    /// Query parameter containing the y-axis offset.
    #[serde(default = "default_crop_offset_y_param")]
    pub y_param: String,
    /// Sorted offset buckets used to cap variant cardinality.
    #[serde(
        default = "default_crop_offset_buckets",
        deserialize_with = "vec_from_seq_or_map"
    )]
    pub buckets: Vec<u32>,
    /// Default offset used when input is missing or invalid.
    #[serde(default = "default_crop_offset_value")]
    pub default: u32,
    /// Behavior when neither x nor y is present.
    #[serde(default)]
    pub when_missing: MissingCropOffsetMode,
}

impl ImageOptimizerCropOffsetsConfig {
    fn normalize(&mut self) {
        self.x_param = self.x_param.trim().to_string();
        self.y_param = self.y_param.trim().to_string();
        self.buckets.sort_unstable();
        self.buckets.dedup();
    }

    fn prepare_runtime(&self, name: &str) -> Result<(), Report<TrustedServerError>> {
        if self.x_param.is_empty() || self.y_param.is_empty() {
            return Err(Report::new(TrustedServerError::Configuration {
                message: format!(
                    "image_optimizer.profile_sets `{name}` crop offset param names must not be empty"
                ),
            }));
        }
        if self.buckets.is_empty()
            || self.buckets.iter().any(|bucket| *bucket > 100)
            || self.default > 100
        {
            return Err(Report::new(TrustedServerError::Configuration {
                message: format!(
                    "image_optimizer.profile_sets `{name}` crop offset buckets/default must be in 0..=100"
                ),
            }));
        }
        Ok(())
    }
}

fn parse_aspect_ratio_value(value: &str) -> Option<(u32, u32)> {
    let (width, height) = value.split_once('-')?;
    let width = width.parse::<u32>().ok()?;
    let height = height.parse::<u32>().ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    Some((width, height))
}

fn validate_image_optimizer_profile_set(
    name: &str,
    profile_set: &ImageOptimizerProfileSet,
) -> Result<(), Report<TrustedServerError>> {
    validate_image_optimizer_param_string(name, "base_params", &profile_set.base_params)?;
    for (profile_name, params) in &profile_set.profiles {
        validate_image_optimizer_param_string(name, profile_name, params)?;
    }
    Ok(())
}

fn validate_image_optimizer_param_string(
    set_name: &str,
    profile_name: &str,
    params: &str,
) -> Result<(), Report<TrustedServerError>> {
    for (key, value) in url::form_urlencoded::parse(params.as_bytes()) {
        match key.as_ref() {
            "format" => validate_image_optimizer_format(set_name, profile_name, value.as_ref())?,
            "quality" => {
                validate_bounded_u32_param(
                    set_name,
                    profile_name,
                    "quality",
                    value.as_ref(),
                    0,
                    100,
                )?;
            }
            "resize-filter" => {
                validate_resize_filter(set_name, profile_name, value.as_ref())?;
            }
            "width" | "height" => {
                validate_positive_u32_param(set_name, profile_name, key.as_ref(), value.as_ref())?;
            }
            "crop" => validate_crop_param(set_name, profile_name, value.as_ref())?,
            unsupported => {
                return Err(Report::new(TrustedServerError::Configuration {
                    message: format!(
                        "image_optimizer.profile_sets `{set_name}` profile `{profile_name}` uses unsupported parameter `{unsupported}`"
                    ),
                }));
            }
        }
    }
    Ok(())
}

fn validate_image_optimizer_format(
    set_name: &str,
    profile_name: &str,
    value: &str,
) -> Result<(), Report<TrustedServerError>> {
    match value.trim().to_ascii_lowercase().as_str() {
        "auto" | "avif" | "gif" | "jpeg" | "jpg" | "jxl" | "jpegxl" | "mp4" | "png" | "webp" => {
            Ok(())
        }
        _ => Err(Report::new(TrustedServerError::Configuration {
            message: format!(
                "image_optimizer.profile_sets `{set_name}` profile `{profile_name}` has unsupported format `{value}`"
            ),
        })),
    }
}

fn validate_resize_filter(
    set_name: &str,
    profile_name: &str,
    value: &str,
) -> Result<(), Report<TrustedServerError>> {
    match value.trim().to_ascii_lowercase().as_str() {
        "nearest" | "bilinear" | "bicubic" | "lanczos2" | "lanczos3" => Ok(()),
        _ => Err(Report::new(TrustedServerError::Configuration {
            message: format!(
                "image_optimizer.profile_sets `{set_name}` profile `{profile_name}` has unsupported resize-filter `{value}`"
            ),
        })),
    }
}

fn validate_positive_u32_param(
    set_name: &str,
    profile_name: &str,
    param_name: &str,
    value: &str,
) -> Result<(), Report<TrustedServerError>> {
    let parsed = value.parse::<u32>().map_err(|err| {
        Report::new(TrustedServerError::Configuration {
            message: format!(
                "image_optimizer.profile_sets `{set_name}` profile `{profile_name}` parameter `{param_name}` must be an integer: {err}"
            ),
        })
    })?;
    if parsed == 0 {
        return Err(Report::new(TrustedServerError::Configuration {
            message: format!(
                "image_optimizer.profile_sets `{set_name}` profile `{profile_name}` parameter `{param_name}` must be greater than zero"
            ),
        }));
    }
    Ok(())
}

fn validate_bounded_u32_param(
    set_name: &str,
    profile_name: &str,
    param_name: &str,
    value: &str,
    min: u32,
    max: u32,
) -> Result<(), Report<TrustedServerError>> {
    let parsed = value.parse::<u32>().map_err(|err| {
        Report::new(TrustedServerError::Configuration {
            message: format!(
                "image_optimizer.profile_sets `{set_name}` profile `{profile_name}` parameter `{param_name}` must be an integer: {err}"
            ),
        })
    })?;
    if parsed < min || parsed > max {
        return Err(Report::new(TrustedServerError::Configuration {
            message: format!(
                "image_optimizer.profile_sets `{set_name}` profile `{profile_name}` parameter `{param_name}` must be in {min}..={max}"
            ),
        }));
    }
    Ok(())
}

fn validate_crop_param(
    set_name: &str,
    profile_name: &str,
    value: &str,
) -> Result<(), Report<TrustedServerError>> {
    let mut parts = value.split(',');
    let ratio = parts.next().unwrap_or_default();
    let Some((width, height)) = ratio.split_once(':') else {
        return Err(Report::new(TrustedServerError::Configuration {
            message: format!(
                "image_optimizer.profile_sets `{set_name}` profile `{profile_name}` crop `{value}` must look like `width:height`"
            ),
        }));
    };
    validate_positive_u32_param(set_name, profile_name, "crop width", width)?;
    validate_positive_u32_param(set_name, profile_name, "crop height", height)?;

    let mut has_smart = false;
    let mut has_offset_x = false;
    let mut has_offset_y = false;
    for suffix in parts {
        if suffix == "smart" {
            has_smart = true;
        } else if let Some(offset) = suffix.strip_prefix("offset-x") {
            validate_bounded_u32_param(set_name, profile_name, "crop offset-x", offset, 0, 100)?;
            has_offset_x = true;
        } else if let Some(offset) = suffix.strip_prefix("offset-y") {
            validate_bounded_u32_param(set_name, profile_name, "crop offset-y", offset, 0, 100)?;
            has_offset_y = true;
        } else {
            return Err(Report::new(TrustedServerError::Configuration {
                message: format!(
                    "image_optimizer.profile_sets `{set_name}` profile `{profile_name}` crop has unsupported suffix `{suffix}`"
                ),
            }));
        }
    }

    if has_smart && (has_offset_x || has_offset_y) {
        return Err(Report::new(TrustedServerError::Configuration {
            message: format!(
                "image_optimizer.profile_sets `{set_name}` profile `{profile_name}` crop cannot combine smart with offsets"
            ),
        }));
    }
    if has_offset_x != has_offset_y {
        return Err(Report::new(TrustedServerError::Configuration {
            message: format!(
                "image_optimizer.profile_sets `{set_name}` profile `{profile_name}` crop offsets must include both offset-x and offset-y"
            ),
        }));
    }
    Ok(())
}

/// A path-prefix asset route that proxies matched first-party requests to an alternate origin.
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProxyAssetRoute {
    /// Path prefix matched against the incoming request path. Must start with `/`.
    ///
    /// Matching uses string-prefix semantics, not path-segment semantics. Include
    /// a trailing `/` unless you intentionally want `/static` to match paths such
    /// as `/staticfile.js`.
    pub prefix: String,
    /// Absolute `http` or `https` origin used for upstream requests.
    ///
    /// Only the scheme, host, and port are used. Any path or query configured on
    /// this URL is rejected because the incoming request path/query, or the
    /// configured rewrite result, replaces them at runtime.
    pub origin_url: String,
    /// Optional regex matched against the incoming request path before proxying.
    pub path_pattern: Option<String>,
    /// Optional regex replacement used with [`Self::path_pattern`] to build the upstream path.
    ///
    /// Must be configured together with [`Self::path_pattern`] and must produce a
    /// path that starts with `/`.
    pub target_path: Option<String>,
    /// Optional origin authentication configuration.
    #[serde(default)]
    pub auth: Option<AssetOriginAuth>,
    /// Optional Image Optimizer configuration.
    #[serde(default)]
    pub image_optimizer: Option<AssetImageOptimizerConfig>,
    #[serde(skip, default)]
    compiled_pattern: OnceLock<Result<Regex, String>>,
}

impl ProxyAssetRoute {
    /// Create an asset route with the required prefix and origin URL.
    #[must_use]
    pub fn new(prefix: impl Into<String>, origin_url: impl Into<String>) -> Self {
        Self {
            prefix: prefix.into(),
            origin_url: origin_url.into(),
            ..Self::default()
        }
    }

    fn normalize(&mut self) {
        self.prefix = self.prefix.trim().to_string();
        self.origin_url = self.origin_url.trim().to_string();
        self.path_pattern = self
            .path_pattern
            .take()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        self.target_path = self
            .target_path
            .take()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        if let Some(auth) = &mut self.auth {
            auth.normalize();
        }
        if let Some(image_optimizer) = &mut self.image_optimizer {
            image_optimizer.normalize();
        }
    }

    fn compiled_path_pattern(&self) -> Result<Option<&Regex>, Report<TrustedServerError>> {
        let Some(pattern) = self.path_pattern.as_deref() else {
            return Ok(None);
        };

        match self
            .compiled_pattern
            .get_or_init(|| Regex::new(pattern).map_err(|err| err.to_string()))
        {
            Ok(regex) => Ok(Some(regex)),
            Err(message) => Err(Report::new(TrustedServerError::Configuration {
                message: format!(
                    "proxy.asset_routes path_pattern `{pattern}` failed to compile: {message}"
                ),
            })),
        }
    }

    /// Rewrite a matched request path to the configured upstream target path.
    ///
    /// # Errors
    ///
    /// Returns a proxy/configuration error if the rewrite is incomplete, does not
    /// match the request path, or produces a path that does not start with `/`.
    pub fn target_path_for(&self, path: &str) -> Result<String, Report<TrustedServerError>> {
        match (&self.path_pattern, &self.target_path) {
            (None, None) => Ok(path.to_string()),
            (Some(_), Some(target_path)) => {
                let Some(regex) = self.compiled_path_pattern()? else {
                    return Err(Report::new(TrustedServerError::Configuration {
                        message: format!(
                            "proxy.asset_routes prefix `{}` must configure path_pattern and target_path together",
                            self.prefix
                        ),
                    }));
                };

                if !regex.is_match(path) {
                    return Err(Report::new(TrustedServerError::Proxy {
                        message: format!(
                            "asset path `{path}` matched prefix `{}` but did not match path_pattern",
                            self.prefix
                        ),
                    }));
                }

                let rewritten = regex.replace(path, target_path.as_str()).into_owned();
                if !rewritten.starts_with('/') {
                    return Err(Report::new(TrustedServerError::Configuration {
                        message: format!(
                            "proxy.asset_routes prefix `{}` rewrote `{path}` to `{rewritten}`, which must start with '/'",
                            self.prefix
                        ),
                    }));
                }

                Ok(rewritten)
            }
            _ => Err(Report::new(TrustedServerError::Configuration {
                message: format!(
                    "proxy.asset_routes prefix `{}` must configure path_pattern and target_path together",
                    self.prefix
                ),
            })),
        }
    }

    /// Eagerly validate runtime-only asset-route configuration.
    ///
    /// # Errors
    ///
    /// Returns a configuration error if the asset-route prefix, origin URL, or
    /// path rewrite settings are invalid.
    pub fn prepare_runtime(&self) -> Result<(), Report<TrustedServerError>> {
        validate_asset_route_prefix(&self.prefix).map_err(|err| {
            Report::new(TrustedServerError::Configuration {
                message: format!(
                    "proxy.asset_routes prefix `{}` is invalid: {err}",
                    self.prefix
                ),
            })
        })?;

        validate_proxy_origin_url(&self.origin_url).map_err(|err| {
            Report::new(TrustedServerError::Configuration {
                message: format!(
                    "proxy.asset_routes origin_url `{}` is invalid: {err}",
                    self.origin_url
                ),
            })
        })?;

        if matches!(&self.auth, Some(AssetOriginAuth::S3SigV4(_))) {
            let parsed_origin = Url::parse(&self.origin_url).map_err(|err| {
                Report::new(TrustedServerError::Configuration {
                    message: format!(
                        "proxy.asset_routes origin_url `{}` is invalid: {err}",
                        self.origin_url
                    ),
                })
            })?;
            if parsed_origin.scheme() != "https" {
                return Err(Report::new(TrustedServerError::Configuration {
                    message: format!(
                        "proxy.asset_routes origin_url `{}` must use https when auth type is s3_sigv4",
                        self.origin_url
                    ),
                }));
            }
        }

        match (&self.path_pattern, &self.target_path) {
            (None, None) | (Some(_), Some(_)) => {}
            _ => {
                return Err(Report::new(TrustedServerError::Configuration {
                    message: format!(
                        "proxy.asset_routes prefix `{}` must configure path_pattern and target_path together",
                        self.prefix
                    ),
                }));
            }
        }

        if let Some(auth) = &self.auth {
            auth.prepare_runtime()?;
        }
        if let Some(image_optimizer) = &self.image_optimizer {
            image_optimizer.prepare_runtime()?;
        }
        if self.image_optimizer_enabled()
            && self.origin_query_policy() == OriginQueryPolicy::Preserve
        {
            return Err(Report::new(TrustedServerError::Configuration {
                message: format!(
                    "proxy.asset_routes prefix `{}` cannot preserve origin query while image_optimizer is enabled; profile-table IO requires origin_query = \"strip\"",
                    self.prefix
                ),
            }));
        }

        self.compiled_path_pattern().map(|_| ())
    }

    /// Return true when this route has enabled Image Optimizer configuration.
    #[must_use]
    pub fn image_optimizer_enabled(&self) -> bool {
        self.image_optimizer
            .as_ref()
            .is_some_and(|config| config.enabled)
    }

    /// Return the effective origin query policy for this asset route.
    ///
    /// Precedence is auth-level `origin_query`, then enabled Image Optimizer
    /// `origin_query`, then the route default. The default is `strip` for
    /// enabled Image Optimizer routes and `preserve` otherwise.
    #[must_use]
    pub fn origin_query_policy(&self) -> OriginQueryPolicy {
        if let Some(policy) = self
            .auth
            .as_ref()
            .and_then(AssetOriginAuth::origin_query_policy)
        {
            return policy;
        }
        if let Some(policy) = self
            .image_optimizer
            .as_ref()
            .filter(|config| config.enabled)
            .and_then(|config| config.origin_query)
        {
            return policy;
        }
        if self.image_optimizer_enabled() {
            OriginQueryPolicy::Strip
        } else {
            OriginQueryPolicy::Preserve
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Proxy {
    /// Explicit creative identity destination grants; empty denies disclosure.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "vec_from_seq_or_map"
    )]
    pub identity_endpoints: Vec<ProxyIdentityEndpoint>,
    /// Prepared immutable identity policy. Rebuild through [`Self::prepare_runtime`]
    /// after changing endpoint configuration and before routing requests.
    #[serde(skip)]
    compiled_identity_policy: CompiledProxyPolicy,
    /// Legacy setting that does not control outbound certificate verification.
    ///
    /// Deployment requires `true`. Verification follows adapter and platform policy.
    #[serde(default = "default_certificate_check")]
    pub certificate_check: bool,
    /// Permitted signing, initial fetch, and redirect target domains for the
    /// first-party proxy.
    ///
    /// Supports exact hostname match (`"example.com"`) and subdomain wildcard
    /// prefix (`"*.example.com"`, which also matches the apex `example.com`).
    /// Matching is case-insensitive.
    ///
    /// When empty (the default), proxy hosts are not restricted. Configure this
    /// in production to constrain signed and fetched first-party proxy targets.
    /// When `integrations.prebid.external_bundle_url` is configured, this list
    /// must include its host and any HTTPS redirect targets.
    #[serde(default, deserialize_with = "vec_from_seq_or_map")]
    pub allowed_domains: Vec<String>,
    /// Path-prefix-based asset proxy routes evaluated before publisher fallback.
    #[serde(default, deserialize_with = "vec_from_seq_or_map")]
    pub asset_routes: Vec<ProxyAssetRoute>,
}

fn default_certificate_check() -> bool {
    true
}

fn is_admin_placeholder_password(password: &str) -> bool {
    Handler::is_placeholder_password(password)
        || matches!(
            password.trim().to_ascii_lowercase().as_str(),
            "changeme" | "password" | "admin"
        )
}

impl Default for Proxy {
    fn default() -> Self {
        Self {
            identity_endpoints: Vec::new(),
            compiled_identity_policy: CompiledProxyPolicy::default(),
            certificate_check: default_certificate_check(),
            allowed_domains: Vec::new(),
            asset_routes: Vec::new(),
        }
    }
}

impl Proxy {
    /// Normalizes `allowed_domains` in place.
    ///
    /// Each entry is trimmed of surrounding whitespace and lowercased.
    /// Empty entries (including those that were only whitespace) are removed.
    /// A bare `"*"` entry is removed with a warning: it is not a valid pattern
    /// (it never matches any real host) and is likely a mistake. Users who want
    /// open mode should omit `allowed_domains` entirely or leave it empty.
    fn normalize(&mut self) {
        self.allowed_domains = self
            .allowed_domains
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();

        let before = self.allowed_domains.len();
        self.allowed_domains.retain(|s| s != "*");
        if self.allowed_domains.len() < before {
            log::warn!(
                "proxy.allowed_domains: bare \"*\" is not a valid pattern and has been removed; \
                 omit allowed_domains or leave it empty for open mode"
            );
        }

        if self.allowed_domains.is_empty() {
            log::debug!(
                "proxy.allowed_domains is empty: all signing, initial fetch, and redirect hosts are permitted (open mode)"
            );
        }

        for route in &mut self.asset_routes {
            route.normalize();
        }

        let mut seen_prefixes = HashSet::new();
        for route in &self.asset_routes {
            if !route.prefix.is_empty() && !seen_prefixes.insert(route.prefix.clone()) {
                log::warn!(
                    "proxy.asset_routes contains duplicate prefix `{}`; the first configured route will be used",
                    route.prefix
                );
            }

            if !route.prefix.is_empty() && route.prefix != "/" && !route.prefix.ends_with('/') {
                log::warn!(
                    "proxy.asset_routes prefix `{}` does not end with `/`; matching uses raw string-prefix semantics, so this also matches paths such as `{}example`",
                    route.prefix,
                    route.prefix
                );
            }
        }
    }

    /// Eagerly validate runtime-only proxy settings artifacts.
    ///
    /// Asset-route validation lives here so regex compilation and origin URL
    /// semantic checks fail fast alongside other runtime-prepared settings.
    ///
    /// # Errors
    ///
    /// Returns a configuration error if an asset route or identity endpoint is invalid.
    pub fn prepare_runtime(&mut self) -> Result<(), Report<TrustedServerError>> {
        self.compiled_identity_policy = CompiledProxyPolicy::compile(&self.identity_endpoints)?;
        for route in &self.asset_routes {
            route.prepare_runtime()?;
        }

        Ok(())
    }

    /// Return the immutable identity policy prepared for this configuration.
    ///
    /// Call [`Self::prepare_runtime`] after any programmatic endpoint changes.
    #[must_use]
    pub fn identity_policy(&self) -> &CompiledProxyPolicy {
        &self.compiled_identity_policy
    }

    /// Resolve the longest matching asset route for the given request path.
    #[must_use]
    pub fn asset_route_for_path(&self, path: &str) -> Option<&ProxyAssetRoute> {
        let mut best_match: Option<&ProxyAssetRoute> = None;

        for route in &self.asset_routes {
            if !path.starts_with(&route.prefix) {
                continue;
            }

            match best_match {
                Some(current) if current.prefix.len() >= route.prefix.len() => {}
                _ => best_match = Some(route),
            }
        }

        best_match
    }
}

/// Direct Tinybird Events API telemetry configuration.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TinybirdSettings {
    /// Master enablement for Tinybird telemetry. Required by both auction and
    /// access-log emission; each is independently toggled below.
    #[serde(default)]
    pub enabled: bool,
    /// Emit auction telemetry when `enabled`. Defaults to `true` so existing
    /// configs preserve their current auction-emission behavior after
    /// upgrading; set `false` to silence auction events while keeping
    /// `enabled` on for other Tinybird telemetry (e.g. `access_enabled`).
    /// The default `true` is omitted from serialized config; `false` is an
    /// explicit opt-out for binaries that support this field. Older binaries
    /// reject the key, so remove it before rollback and disable the master
    /// switch on access-only deployments.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub auction_enabled: bool,
    /// Regional Tinybird API host, without scheme or path.
    #[serde(default)]
    pub api_host: String,
    /// Deprecated feature-specific store selector accepted for migration only.
    #[serde(default, skip_serializing)]
    pub secret_store: Option<String>,
    /// Auction Events API datasource name.
    #[serde(default = "default_tinybird_auction_dataset")]
    pub auction_dataset: String,
    /// Secret reference containing the auction datasource APPEND token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auction_token_secret: Option<Redacted<String>>,
    /// Emit access-log telemetry when `enabled`, independent of
    /// `auction_enabled`.
    ///
    /// `true` requires `enabled`, non-empty `api_host`/`access_dataset`, a
    /// resolved `access_token_secret`, `max_body_bytes >= 1024`, and
    /// `access_sample_rate > 0.0`. This prevents an armed-but-silent sampler
    /// that enables the flag but emits nothing.
    #[serde(default)]
    pub access_enabled: bool,
    /// Access-log Events API datasource name. Required non-empty when
    /// `access_enabled`.
    #[serde(default = "default_tinybird_access_dataset")]
    pub access_dataset: String,
    /// Secret reference containing the access-log datasource APPEND token.
    /// Required when `access_enabled`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_token_secret: Option<Redacted<String>>,
    /// Fraction of requests to emit for access telemetry. Must be greater
    /// than `0.0` when `access_enabled`, so an operator cannot enable access
    /// telemetry while sampling it away entirely.
    #[serde(default)]
    pub access_sample_rate: f64,
    /// Defensive maximum NDJSON body size for one Events API request.
    #[serde(default = "default_tinybird_max_body_bytes")]
    pub max_body_bytes: usize,
}

fn default_tinybird_auction_dataset() -> String {
    "auction_events_raw".to_owned()
}

fn default_tinybird_access_dataset() -> String {
    "access_logs_v2".to_owned()
}

fn default_tinybird_max_body_bytes() -> usize {
    1024 * 1024
}

impl Default for TinybirdSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            auction_enabled: default_true(),
            api_host: String::new(),
            secret_store: None,
            auction_dataset: default_tinybird_auction_dataset(),
            auction_token_secret: None,
            access_enabled: false,
            access_dataset: default_tinybird_access_dataset(),
            access_token_secret: None,
            access_sample_rate: 0.0,
            max_body_bytes: default_tinybird_max_body_bytes(),
        }
    }
}

impl TinybirdSettings {
    fn normalize(&mut self) {
        self.api_host = self.api_host.trim().to_ascii_lowercase();
        if self.secret_store.take().is_some() {
            log::warn!(
                "tinybird.secret_store is deprecated and ignored; static credentials resolve through the default app-config secret store"
            );
        }
        self.auction_dataset = self.auction_dataset.trim().to_owned();
        self.auction_token_secret = normalize_secret(self.auction_token_secret.take());
        self.access_dataset = self.access_dataset.trim().to_owned();
        self.access_token_secret = normalize_secret(self.access_token_secret.take());
    }

    /// Validate this settings block, including the access-telemetry matrix:
    /// `access_enabled` requires `enabled`, a non-empty `api_host` and
    /// `access_dataset`, a resolved `access_token_secret`, a `max_body_bytes`
    /// above the defensive floor enforced below, and an `access_sample_rate`
    /// greater than `0.0`. Auction emission is independently gated by
    /// `auction_enabled` and validated the same way.
    fn prepare_runtime(&mut self) -> Result<(), Report<TrustedServerError>> {
        self.normalize();
        if !(0.0..=1.0).contains(&self.access_sample_rate) {
            return Err(Report::new(TrustedServerError::Configuration {
                message: "tinybird.access_sample_rate must be between 0.0 and 1.0".to_owned(),
            }));
        }
        if self.max_body_bytes < 1024 {
            return Err(Report::new(TrustedServerError::Configuration {
                message: "tinybird.max_body_bytes must be at least 1024".to_owned(),
            }));
        }
        if self.access_enabled && !self.enabled {
            return Err(Report::new(TrustedServerError::Configuration {
                message: "tinybird.access_enabled requires tinybird.enabled".to_owned(),
            }));
        }
        if !self.enabled {
            return Ok(());
        }
        validate_tinybird_api_host(&self.api_host)?;
        if self.auction_enabled {
            validate_tinybird_dataset(&self.auction_dataset, "tinybird.auction_dataset")?;
            let token = self.auction_token_secret.as_ref().ok_or_else(|| {
                Report::new(TrustedServerError::Configuration {
                    message:
                        "tinybird.auction_token_secret is required when tinybird.auction_enabled is true"
                            .to_owned(),
                })
            })?;
            validate_tinybird_secret(token.expose(), "tinybird.auction_token_secret")?;
        }
        if self.access_enabled {
            validate_tinybird_dataset(&self.access_dataset, "tinybird.access_dataset")?;
            if self.access_dataset == "access_logs_raw" {
                return Err(Report::new(TrustedServerError::Configuration {
                    message: "tinybird.access_dataset must not be access_logs_raw when access telemetry is enabled; use access_logs_v2 or a datasource with the v2 schema".to_owned(),
                }));
            }
            let token = self.access_token_secret.as_ref().ok_or_else(|| {
                Report::new(TrustedServerError::Configuration {
                    message:
                        "tinybird.access_token_secret is required when tinybird.access_enabled is true"
                            .to_owned(),
                })
            })?;
            validate_tinybird_secret(token.expose(), "tinybird.access_token_secret")?;
            if self.access_sample_rate <= 0.0 {
                return Err(Report::new(TrustedServerError::Configuration {
                    message: "tinybird.access_sample_rate must be > 0 when tinybird.access_enabled is true".to_owned(),
                }));
            }
        }
        Ok(())
    }
}

/// Trim a resolved secret, dropping it entirely when nothing is left.
fn normalize_secret(value: Option<Redacted<String>>) -> Option<Redacted<String>> {
    value.and_then(|value| {
        let value = value.expose().trim().to_owned();
        (!value.is_empty()).then(|| Redacted::new(value))
    })
}

fn validate_tinybird_api_host(host: &str) -> Result<(), Report<TrustedServerError>> {
    if host.is_empty()
        || host.contains('/')
        || host.contains(':')
        || host.chars().any(char::is_control)
        || host.starts_with("http://")
        || host.starts_with("https://")
    {
        return Err(Report::new(TrustedServerError::Configuration {
            message: "tinybird.api_host must be a regional host without scheme, port, or path"
                .to_owned(),
        }));
    }
    validate_host_header_override_value(host).map_err(|reason| {
        Report::new(TrustedServerError::Configuration {
            message: format!("tinybird.api_host {reason}"),
        })
    })
}

// Takes the resolved secret VALUE, so the error message names only the
// setting: formatting the value itself would disclose the credential.
fn validate_tinybird_secret(value: &str, setting: &str) -> Result<(), Report<TrustedServerError>> {
    if value.is_empty() || value.chars().any(char::is_control) {
        return Err(Report::new(TrustedServerError::Configuration {
            message: format!("{setting} must be non-empty after secret resolution"),
        }));
    }
    Ok(())
}

fn validate_tinybird_dataset(value: &str, setting: &str) -> Result<(), Report<TrustedServerError>> {
    if value.is_empty()
        || value.len() > 128
        || !value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        return Err(Report::new(TrustedServerError::Configuration {
            message: format!("{setting} must be a non-empty datasource identifier"),
        }));
    }
    Ok(())
}

/// Cache behavior configuration.
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CacheSettings {
    /// Ordered static/rehosted asset rules. The first enabled matching rule wins.
    #[serde(default)]
    pub asset_rules: Vec<CacheAssetRule>,
}

impl CacheSettings {
    fn normalize(&mut self) {
        for rule in &mut self.asset_rules {
            rule.normalize();
        }
    }

    /// Eagerly validate runtime-only cache settings artifacts.
    ///
    /// # Errors
    ///
    /// Returns a configuration error if any rule ID is duplicate, or if an
    /// enabled rule has an invalid policy/matcher or cannot compile its regex/glob.
    pub fn prepare_runtime(&self) -> Result<(), Report<TrustedServerError>> {
        let mut seen_ids = HashSet::new();
        for rule in &self.asset_rules {
            if rule.id.is_empty() {
                return Err(Report::new(TrustedServerError::Configuration {
                    message: "cache.asset_rules id must not be empty".to_string(),
                }));
            }
            if !seen_ids.insert(rule.id.clone()) {
                return Err(Report::new(TrustedServerError::Configuration {
                    message: format!("cache.asset_rules contains duplicate id `{}`", rule.id),
                }));
            }
        }
        for rule in &self.asset_rules {
            rule.prepare_runtime()?;
        }
        Ok(())
    }

    /// Resolve the first enabled asset cache rule that matches `path`.
    ///
    /// # Errors
    ///
    /// Returns a configuration error if a lazily prepared matcher unexpectedly
    /// fails to compile.
    pub fn asset_policy_for_path(
        &self,
        path: &str,
    ) -> Result<Option<CachePolicy>, Report<TrustedServerError>> {
        for rule in &self.asset_rules {
            if rule.matches_path(path)? {
                return Ok(Some(rule.cache_policy()));
            }
        }
        Ok(None)
    }
}

/// A configurable cache rule for publisher-origin or rehosted static assets.
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CacheAssetRule {
    /// Stable operator-facing identifier for logs/tests/config errors.
    pub id: String,
    /// Whether this rule participates in matching.
    #[serde(default)]
    pub enabled: bool,
    /// Built-in framework/static preset matcher.
    #[serde(default)]
    pub preset: Option<CacheAssetPreset>,
    /// Raw path prefix matcher.
    #[serde(default)]
    pub path_prefix: Option<String>,
    /// Single glob matcher retained for concise configs.
    #[serde(default)]
    pub path_glob: Option<String>,
    /// Multiple glob matchers.
    #[serde(default)]
    pub path_globs: Vec<String>,
    /// Regex matcher applied to the request path.
    #[serde(default)]
    pub path_regex: Option<String>,
    /// File extensions matched against the request path, case-insensitively.
    #[serde(default)]
    pub extensions: Vec<String>,
    /// Bundler fingerprint style required in the filename before matching.
    #[serde(default)]
    pub fingerprint_style: Option<CacheAssetFingerprintStyle>,
    /// Browser-facing cache visibility.
    #[serde(default)]
    pub visibility: CachePolicyVisibility,
    /// Browser cache TTL rendered as `max-age`.
    #[serde(default)]
    pub browser_ttl_seconds: Option<u64>,
    /// Shared edge cache TTL rendered as runtime-specific edge control.
    #[serde(default)]
    pub edge_ttl_seconds: Option<u64>,
    /// Optional stale-while-revalidate duration.
    #[serde(default)]
    pub stale_while_revalidate_seconds: Option<u64>,
    /// Optional stale-if-error duration.
    #[serde(default)]
    pub stale_if_error_seconds: Option<u64>,
    /// Whether browser caches may treat the response as immutable.
    #[serde(default)]
    pub immutable: bool,
    #[serde(skip)]
    compiled_regex: OnceLock<Result<Regex, String>>,
    #[serde(skip)]
    compiled_globs: OnceLock<Result<Vec<Pattern>, String>>,
}

impl CacheAssetRule {
    fn normalize(&mut self) {
        self.id = self.id.trim().to_string();
        self.path_prefix = self
            .path_prefix
            .take()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        self.path_glob = self
            .path_glob
            .take()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        self.path_globs = self
            .path_globs
            .iter()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .collect();
        self.path_regex = self
            .path_regex
            .take()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        self.extensions = self
            .extensions
            .iter()
            .map(|value| value.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|value| !value.is_empty())
            .collect();
    }

    fn prepare_runtime(&self) -> Result<(), Report<TrustedServerError>> {
        if !self.enabled {
            return Ok(());
        }

        self.validate_matcher_shape()?;
        self.compiled_regex().map(|_| ())?;
        self.compiled_globs().map(|_| ())?;
        self.validate_policy_shape()?;
        Ok(())
    }

    fn validate_matcher_shape(&self) -> Result<(), Report<TrustedServerError>> {
        if self.path_glob.is_some() && !self.path_globs.is_empty() {
            return Err(Report::new(TrustedServerError::Configuration {
                message: format!(
                    "cache.asset_rules `{}` must use path_glob or path_globs, not both",
                    self.id
                ),
            }));
        }

        let matcher_count = usize::from(self.preset.is_some())
            + usize::from(self.path_prefix.is_some())
            + usize::from(self.path_glob.is_some() || !self.path_globs.is_empty())
            + usize::from(self.path_regex.is_some())
            + usize::from(!self.extensions.is_empty());

        if matcher_count != 1 {
            return Err(Report::new(TrustedServerError::Configuration {
                message: format!(
                    "cache.asset_rules `{}` must configure exactly one matcher",
                    self.id
                ),
            }));
        }
        Ok(())
    }

    fn validate_policy_shape(&self) -> Result<(), Report<TrustedServerError>> {
        if self.visibility == CachePolicyVisibility::Private {
            if self.edge_ttl_seconds.is_some() {
                return Err(Report::new(TrustedServerError::Configuration {
                    message: format!(
                        "cache.asset_rules `{}` sets edge_ttl_seconds with private visibility; private rules must use browser_ttl_seconds",
                        self.id
                    ),
                }));
            }
            if self.browser_ttl_seconds.is_none() {
                return Err(Report::new(TrustedServerError::Configuration {
                    message: format!(
                        "cache.asset_rules `{}` with private visibility must configure browser_ttl_seconds",
                        self.id
                    ),
                }));
            }
        } else if self.browser_ttl_seconds.is_none() && self.edge_ttl_seconds.is_none() {
            return Err(Report::new(TrustedServerError::Configuration {
                message: format!(
                    "cache.asset_rules `{}` must configure browser_ttl_seconds or edge_ttl_seconds",
                    self.id
                ),
            }));
        }

        if !self.immutable {
            return Ok(());
        }

        if self
            .browser_ttl_seconds
            .is_none_or(|browser_ttl| browser_ttl == 0)
        {
            return Err(Report::new(TrustedServerError::Configuration {
                message: format!(
                    "cache.asset_rules `{}` sets immutable without a positive browser_ttl_seconds",
                    self.id
                ),
            }));
        }

        let preset_is_content_addressed =
            matches!(self.preset, Some(CacheAssetPreset::NextJsStatic));
        if !preset_is_content_addressed {
            match self.fingerprint_style {
                None => {
                    return Err(Report::new(TrustedServerError::Configuration {
                        message: format!(
                            "cache.asset_rules `{}` sets immutable without fingerprint_style or a content-addressed preset",
                            self.id
                        ),
                    }));
                }
                Some(CacheAssetFingerprintStyle::ViteBase64Url) => {
                    return Err(Report::new(TrustedServerError::Configuration {
                        message: format!(
                            "cache.asset_rules `{}` cannot set immutable with vite-base64-url; use a content-addressed preset or an unambiguous fingerprint_style",
                            self.id
                        ),
                    }));
                }
                Some(_) => {}
            }
        }

        Ok(())
    }

    fn compiled_regex(&self) -> Result<Option<&Regex>, Report<TrustedServerError>> {
        let Some(pattern) = self.path_regex.as_deref() else {
            return Ok(None);
        };
        match self
            .compiled_regex
            .get_or_init(|| Regex::new(pattern).map_err(|err| err.to_string()))
        {
            Ok(regex) => Ok(Some(regex)),
            Err(message) => Err(Report::new(TrustedServerError::Configuration {
                message: format!(
                    "cache.asset_rules `{}` path_regex `{pattern}` failed to compile: {message}",
                    self.id
                ),
            })),
        }
    }

    fn compiled_globs(&self) -> Result<Option<&[Pattern]>, Report<TrustedServerError>> {
        if self.path_glob.is_none() && self.path_globs.is_empty() {
            return Ok(None);
        }

        match self.compiled_globs.get_or_init(|| {
            let mut compiled = Vec::new();
            let source_patterns = self
                .path_glob
                .iter()
                .chain(self.path_globs.iter())
                .map(String::as_str);
            for pattern in source_patterns {
                compile_cache_asset_glob_patterns(pattern, &mut compiled)?;
            }
            Ok(compiled)
        }) {
            Ok(patterns) => Ok(Some(patterns.as_slice())),
            Err(message) => Err(Report::new(TrustedServerError::Configuration {
                message: format!(
                    "cache.asset_rules `{}` glob matcher failed to compile: {message}",
                    self.id
                ),
            })),
        }
    }

    fn matches_path(&self, path: &str) -> Result<bool, Report<TrustedServerError>> {
        if !self.enabled || !self.matcher_matches_path(path)? {
            return Ok(false);
        }

        if let Some(style) = self.fingerprint_style
            && !filename_contains_fingerprint(path, style)
        {
            log::debug!(
                "cache asset rule `{}` rejects path `{path}` because the filename has no {style:?} fingerprint",
                self.id
            );
            return Ok(false);
        }

        Ok(true)
    }

    fn matcher_matches_path(&self, path: &str) -> Result<bool, Report<TrustedServerError>> {
        if let Some(preset) = self.preset {
            return Ok(preset.matches_path(path));
        }
        if let Some(prefix) = self.path_prefix.as_deref() {
            return Ok(path.starts_with(prefix));
        }
        if let Some(patterns) = self.compiled_globs()? {
            return Ok(patterns
                .iter()
                .any(|pattern| pattern.matches_with(path, CACHE_ASSET_GLOB_MATCH_OPTIONS)));
        }
        if let Some(regex) = self.compiled_regex()? {
            return Ok(regex.is_match(path));
        }
        if !self.extensions.is_empty() {
            return Ok(path_extension(path).is_some_and(|extension| {
                self.extensions
                    .iter()
                    .any(|candidate| candidate == &extension)
            }));
        }
        Ok(false)
    }

    fn cache_policy(&self) -> CachePolicy {
        CachePolicy {
            visibility: self.visibility.into(),
            browser_ttl: self.browser_ttl_seconds.map(Duration::from_secs),
            edge_ttl: self.edge_ttl_seconds.map(Duration::from_secs),
            stale_while_revalidate: self.stale_while_revalidate_seconds.map(Duration::from_secs),
            stale_if_error: self.stale_if_error_seconds.map(Duration::from_secs),
            immutable: self.immutable,
        }
    }
}

const CACHE_ASSET_GLOB_MATCH_OPTIONS: MatchOptions = MatchOptions {
    case_sensitive: true,
    require_literal_separator: true,
    require_literal_leading_dot: false,
};

fn compile_cache_asset_glob_patterns(
    pattern: &str,
    compiled: &mut Vec<Pattern>,
) -> Result<(), String> {
    let mut variants = vec![pattern.to_string()];
    let mut variant_index = 0;

    while variant_index < variants.len() {
        let variant = variants[variant_index].clone();
        let optional_segments = variant
            .match_indices("**/")
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        for segment_start in optional_segments {
            let without_segment = format!(
                "{}{}",
                &variant[..segment_start],
                &variant[segment_start + "**/".len()..]
            );
            if !variants.contains(&without_segment) {
                variants.push(without_segment);
            }
        }
        variant_index += 1;
    }

    for variant in variants {
        compiled.push(Pattern::new(&variant).map_err(|err| err.to_string())?);
    }

    Ok(())
}

/// Built-in cache-rule presets that operators can enable explicitly.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum CacheAssetPreset {
    /// Next.js build output under `/_next/static/`.
    #[serde(rename = "nextjs-static")]
    NextJsStatic,
}

impl CacheAssetPreset {
    fn matches_path(self, path: &str) -> bool {
        match self {
            Self::NextJsStatic => path.starts_with("/_next/static/"),
        }
    }
}

/// Cache visibility parsed from operator configuration.
#[derive(Debug, Default, Clone, Copy, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum CachePolicyVisibility {
    /// Public browser/cache visibility.
    #[default]
    Public,
    /// Private browser visibility.
    Private,
}

impl From<CachePolicyVisibility> for CacheVisibility {
    fn from(value: CachePolicyVisibility) -> Self {
        match value {
            CachePolicyVisibility::Public => Self::Public,
            CachePolicyVisibility::Private => Self::Private,
        }
    }
}

fn path_extension(path: &str) -> Option<String> {
    let filename = path.rsplit('/').next()?;
    let (_, extension) = filename.rsplit_once('.')?;
    (!extension.is_empty()).then(|| extension.to_ascii_lowercase())
}

/// Operator-selected filename fingerprint convention for a cache rule.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum CacheAssetFingerprintStyle {
    /// A hexadecimal suffix, such as `app.0123abcd.js`.
    Hex,
    /// An eight-character uppercase Base32 suffix, such as `app-VRTVD5R5.js`.
    EsbuildBase32,
    /// An eight-character `Base64URL` suffix for non-immutable rules, such as `index-BsELY24f.js`.
    ViteBase64Url,
}

impl CacheAssetFingerprintStyle {
    fn matches_candidate(self, candidate: &str) -> bool {
        match self {
            Self::Hex => {
                candidate.len() >= 8
                    && candidate.chars().all(|ch| ch.is_ascii_hexdigit())
                    && candidate.chars().any(|ch| ch.is_ascii_alphabetic())
            }
            Self::EsbuildBase32 => {
                candidate.len() == 8
                    && candidate
                        .chars()
                        .all(|ch| ch.is_ascii_uppercase() || matches!(ch, '2'..='7'))
                    && candidate.chars().any(|ch| ch.is_ascii_alphabetic())
            }
            Self::ViteBase64Url => {
                candidate.len() == 8
                    && candidate
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
                    && candidate.chars().any(|ch| ch.is_ascii_uppercase())
                    && candidate.chars().any(|ch| {
                        ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '-' | '_')
                    })
            }
        }
    }
}

fn filename_contains_fingerprint(path: &str, style: CacheAssetFingerprintStyle) -> bool {
    let filename = path.rsplit('/').next().unwrap_or(path);
    let Some((stem, extension)) = filename.rsplit_once('.') else {
        return false;
    };
    if stem.is_empty() || extension.is_empty() {
        return false;
    }

    stem.char_indices()
        .filter(|(_, ch)| matches!(ch, '.' | '-' | '_' | '~'))
        .any(|(separator_index, separator)| {
            let candidate_start = separator_index + separator.len_utf8();
            let prefix = &stem[..separator_index];
            let candidate = &stem[candidate_start..];
            !prefix.is_empty() && style.matches_candidate(candidate)
        })
}

/// Debug-only features. All flags default to `false` (off in production).
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DebugConfig {
    /// Expose the JA4/TLS probabilistic identifier debug endpoint at `GET /_ts/debug/ja4`.
    ///
    /// When `false` (the default), the endpoint returns 404. Enable only for
    /// intentional Fastly/browser TLS investigation. The endpoint reflects
    /// Fastly-observed TLS details that browser JS cannot normally read.
    #[serde(default)]
    pub ja4_endpoint_enabled: bool,

    /// Inject a `<!-- ts-debug: ... -->` HTML comment before `</body>` dumping
    /// per-provider auction diagnostics. The default validates response-level
    /// metadata, but bid fields and bounded creative previews remain visible;
    /// this is not a fully anonymized dump. Never enable in production.
    #[serde(default)]
    pub auction_html_comment: bool,

    /// Content and verbosity of the `auction_html_comment` dump. Ignored
    /// when `auction_html_comment` is false.
    ///
    /// The default table must stay omitted from serialized config blobs:
    /// [`DebugConfig`] denies unknown fields, so an older binary rejects a blob
    /// carrying this table during a mixed-version deployment or rollback. Any
    /// non-default table still serializes and requires restoring a compatible
    /// blob before rolling back.
    #[serde(
        default,
        skip_serializing_if = "is_default_auction_debug_comment_options"
    )]
    pub auction_html_comment_options: AuctionDebugCommentOptions,

    /// Enable the testing-only direct GAM-replace path and the verbose per-bid
    /// `debug_bid` blob in `window.tsjs.bids`.
    ///
    /// Note: the sanitized winning `adm` is now injected **unconditionally** for
    /// production inline rendering through the pbRender bridge (see
    /// [`crate::publisher::build_bid_map`]); this flag no longer gates `adm`.
    /// What it still gates is the client-side `debug_bid` signal that turns on
    /// the direct GAM-creative replacement (`injectAdmIntoSlot`), which bypasses
    /// GAM entirely — useful for validating the auction→creative pipeline while
    /// PBS Cache is unavailable. The `debug_bid` blob also carries the raw,
    /// un-sanitized creative for diagnostics, so never enable in production.
    #[serde(default)]
    pub inject_adm_for_testing: bool,

    /// Expose the reusable-sandbox counters endpoint at `GET /_ts/debug/sandbox`
    /// and attach the same counters to private, no-store workload responses.
    ///
    /// The counters are the guest-instance identifier, the request ordinal
    /// within that instance, the application build count, and the request
    /// correlation id. They carry no settings, secrets, or request content.
    /// Cacheable responses omit counters without changing their cache policy;
    /// probes of those routes cannot establish sandbox reuse.
    ///
    /// Independent of the adapter's `reusable-sandbox` Cargo feature by design:
    /// the feature decides whether a `Serve` loop exists, this flag decides
    /// whether counters are emitted. Keeping them separate is what lets the
    /// feature-off baseline be measured on the same channel as the reuse arms.
    ///
    /// Skipped from serialization while false: [`DebugConfig`] denies unknown
    /// fields, so a default blob must stay readable by a binary built before
    /// this field existed. A blob with it enabled requires restoring a
    /// compatible blob before rolling back, the same trade
    /// [`DebugConfig::auction_html_comment_options`] makes.
    #[serde(default, skip_serializing_if = "is_false")]
    pub sandbox_metrics_enabled: bool,
}

/// Serde predicate for omitting `false` flags from serialized config blobs.
pub(crate) fn is_false(value: &bool) -> bool {
    !*value
}

/// Metadata keys safe to surface in the `ts-debug` auction comment.
///
/// Fail-closed superset: any key not listed here — notably `debug`, which
/// carries the resolved `OpenRTB` request (EC ID, `user.eids`, the TC
/// consent string, `device.ip`, `device.geo`) plus per-bidder `httpcalls` —
/// is dropped in [`AuctionDebugCommentVerbosity::Redacted`] mode regardless
/// of what an operator lists in [`AuctionDebugCommentOptions::metadata_keys`].
/// `metadata_keys` is a subset selector against this const, never a way to
/// add new keys.
pub(crate) const AUCTION_DEBUG_METADATA_ALLOWLIST: &[&str] =
    &["error_type", "http_status", "message"];

/// Provider-controlled diagnostic keys exposed only by `Upstream` or `Full`.
///
/// Values remain untyped upstream JSON and may contain request or identity
/// data. Keeping this list separate prevents [`AuctionDebugCommentOptions::metadata_keys`]
/// from widening the default response-metadata boundary.
pub(crate) const AUCTION_DEBUG_UPSTREAM_METADATA_KEYS: &[&str] = &[
    "errors",
    "warnings",
    "responsetimemillis",
    "bidstatus",
    "upstream_message",
    "upstream_message_truncated",
];

/// `skip_serializing_if` helper: true is the serde default for the fields
/// that use it, so serializing it would only widen the pushed config's
/// rollback surface.
#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_true(value: &bool) -> bool {
    *value
}

fn default_true() -> bool {
    true
}

fn default_auction_debug_metadata_keys() -> Vec<String> {
    AUCTION_DEBUG_METADATA_ALLOWLIST
        .iter()
        .map(std::string::ToString::to_string)
        .collect()
}

// This predicate preserves rollback compatibility by omitting the default table.
fn is_default_auction_debug_comment_options(value: &AuctionDebugCommentOptions) -> bool {
    *value == AuctionDebugCommentOptions::default()
}

/// Behavior of the `<!-- ts-debug: ... -->` auction dump. Only consulted when
/// [`DebugConfig::auction_html_comment`] is true.
///
/// `deny_unknown_fields` matches the convention used by sibling config
/// structs in this file, including the `DebugConfig` this struct nests
/// under: an operator typo (e.g. `metadata_key` instead of `metadata_keys`)
/// must fail config load loudly, not be silently ignored.
#[derive(Debug, Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AuctionDebugCommentOptions {
    /// Include the `provider_responses` section at all.
    #[serde(default = "default_true")]
    pub include_provider_responses: bool,

    /// Include `mediator_response` when a mediator ran.
    #[serde(default = "default_true")]
    pub include_mediator_response: bool,

    /// Include each provider's `bids` array (vs. status/metadata only).
    #[serde(default = "default_true")]
    pub include_bids: bool,

    /// Subset of [`AUCTION_DEBUG_METADATA_ALLOWLIST`] to surface in
    /// [`AuctionDebugCommentVerbosity::Redacted`] mode. This selector cannot
    /// unlock provider diagnostics, and entries outside the fixed allowlist are
    /// rejected at config load by
    /// [`validate_metadata_keys`](Self::validate_metadata_keys).
    ///
    /// [`AuctionDebugCommentVerbosity::Upstream`] builds on the redacted
    /// metadata, so this subset still gates those three keys there; the six
    /// upstream diagnostics are unlocked by `verbosity` alone. Ignored entirely
    /// when `verbosity` is [`AuctionDebugCommentVerbosity::Full`].
    #[serde(default = "default_auction_debug_metadata_keys")]
    pub metadata_keys: Vec<String>,

    /// `Redacted` (default): validated `metadata_keys` subset only, with
    /// creative previews truncated to `MAX_BID_CREATIVE_DUMP_BYTES`.
    /// `Upstream`: redacted fields plus six untyped provider diagnostics;
    /// creative previews remain truncated.
    /// `Full`: raw `response.metadata` verbatim, including the `debug`
    /// subtree (httpcalls/resolvedrequest) when present, and no creative
    /// truncation. The total dump byte cap and comment-terminator
    /// neutralization still apply unconditionally.
    ///
    /// NEVER enable `Upstream` or `Full` in production — identity-bearing
    /// request/response data may become visible via view-source.
    #[serde(default)]
    pub verbosity: AuctionDebugCommentVerbosity,

    /// JSON representation used for the outer auction dump.
    #[serde(default)]
    pub format: AuctionDebugCommentFormat,
}

impl Default for AuctionDebugCommentOptions {
    fn default() -> Self {
        Self {
            include_provider_responses: true,
            include_mediator_response: true,
            include_bids: true,
            metadata_keys: default_auction_debug_metadata_keys(),
            verbosity: AuctionDebugCommentVerbosity::Redacted,
            format: AuctionDebugCommentFormat::Compact,
        }
    }
}

impl AuctionDebugCommentOptions {
    pub(crate) fn normalize(&mut self) {
        self.metadata_keys = self
            .metadata_keys
            .drain(..)
            .map(|key| key.trim().to_string())
            .filter(|key| !key.is_empty())
            .collect();
    }

    /// Reject [`Self::metadata_keys`] entries outside
    /// [`AUCTION_DEBUG_METADATA_ALLOWLIST`].
    ///
    /// Render time intersects the configured list with the allowlist, so an
    /// entry outside it is dead config that silently renders `metadata: {}`.
    /// Fail the load loudly instead, matching the `deny_unknown_fields`
    /// contract on this struct. The render-time intersection stays as
    /// defense-in-depth for config paths that bypass this check.
    ///
    /// # Errors
    ///
    /// Returns [`TrustedServerError::Configuration`] naming every unknown key.
    pub(crate) fn validate_metadata_keys(&self) -> Result<(), Report<TrustedServerError>> {
        let unknown: Vec<&str> = self
            .metadata_keys
            .iter()
            .map(String::as_str)
            .filter(|key| !AUCTION_DEBUG_METADATA_ALLOWLIST.contains(key))
            .collect();

        if unknown.is_empty() {
            return Ok(());
        }

        Err(Report::new(TrustedServerError::Configuration {
            message: format!(
                "debug.auction_html_comment_options.metadata_keys contains unsupported keys [{}]; supported keys are [{}]",
                unknown.join(", "),
                AUCTION_DEBUG_METADATA_ALLOWLIST.join(", ")
            ),
        }))
    }
}

/// Verbosity of the `ts-debug` auction comment. See
/// [`AuctionDebugCommentOptions::verbosity`].
#[derive(Debug, Clone, Copy, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuctionDebugCommentVerbosity {
    #[default]
    Redacted,
    Upstream,
    Full,
}

/// JSON representation used for the outer `ts-debug` auction dump.
#[derive(Debug, Clone, Copy, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuctionDebugCommentFormat {
    #[default]
    Compact,
    Pretty,
}

/// Request-observability toggles exposed to operators.
///
/// The default table must stay omitted from serialized config blobs. Older
/// binaries deny unknown fields on [`Settings`], so a blob carrying the new
/// `[observability]` table would fail to load and break rollback. See
/// [`Settings::observability`].
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ObservabilitySettings {
    /// Emit the `Server-Timing` response header with per-phase request
    /// timing. Defaults to `false` (off).
    #[serde(default)]
    pub server_timing_enabled: bool,
    /// Section names whose publisher paths keep a named route template in
    /// access telemetry (`/{section}/*`); everything else collapses to
    /// `/other/*`. Matching is ASCII case-insensitive on the first path
    /// segment, and a match requires at least one further segment. Defaults
    /// to empty, which collapses every publisher path. Names are trimmed and
    /// must be non-empty, contain no `/` or control characters, fit within 128
    /// UTF-8 bytes, and number at most 32.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub route_sections: Vec<String>,
}

impl ObservabilitySettings {
    const MAX_ROUTE_SECTIONS: usize = 32;
    const MAX_ROUTE_SECTION_BYTES: usize = 128;

    fn normalize(&mut self) {
        self.route_sections = self
            .route_sections
            .iter()
            .map(|section| {
                section
                    .trim_matches(|character: char| {
                        character.is_whitespace() && !character.is_control()
                    })
                    .to_owned()
            })
            .collect();
    }

    fn prepare_runtime(&self) -> Result<(), Report<TrustedServerError>> {
        if self.route_sections.len() > Self::MAX_ROUTE_SECTIONS {
            return Err(Report::new(TrustedServerError::Configuration {
                message: format!(
                    "observability.route_sections must contain at most {} entries",
                    Self::MAX_ROUTE_SECTIONS
                ),
            }));
        }
        for section in &self.route_sections {
            if section.is_empty()
                || section.len() > Self::MAX_ROUTE_SECTION_BYTES
                || section.contains('/')
                || section.chars().any(char::is_control)
            {
                return Err(Report::new(TrustedServerError::Configuration {
                    message: format!(
                        "observability.route_sections entries must be non-empty, contain no slash or control characters, and fit within {} UTF-8 bytes",
                        Self::MAX_ROUTE_SECTION_BYTES
                    ),
                }));
            }
        }
        Ok(())
    }

    /// True when every field is at its default, i.e. observability is fully
    /// disabled and the table can be omitted from serialized output.
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Tester-cookie endpoint configuration.
#[derive(Debug, Clone, Deserialize, Serialize, Validate)]
#[serde(deny_unknown_fields)]
pub struct TesterCookieConfig {
    /// Enable tester-cookie endpoints that set and clear `ts-tester`.
    #[serde(default)]
    pub enabled: bool,
    /// Lifetime of the `ts-tester` cookie in seconds. Defaults to 30 days.
    ///
    /// Without an explicit lifetime the cookie is session-scoped, and Safari
    /// deletes session cookies when the browser quits, so testers silently
    /// fall back to the baseline arm on their next visit. Safari's ITP may
    /// still cap the effective lifetime (for example to 7 days when the
    /// serving host is a CNAME to a third-party edge), which remains far
    /// better than session scope.
    #[validate(range(
        min = 1,
        max = 31_536_000,
        message = "must be between 1 second and 1 year"
    ))]
    #[serde(default = "TesterCookieConfig::default_max_age_seconds")]
    pub max_age_seconds: u32,
}

impl TesterCookieConfig {
    /// Default tester-cookie lifetime: 30 days.
    #[must_use]
    pub const fn default_max_age_seconds() -> u32 {
        30 * 24 * 60 * 60
    }
}

// A manual impl rather than derive: derive(Default) would zero
// `max_age_seconds` whenever the whole `[tester_cookie]` section is absent,
// because `Settings.tester_cookie` uses `#[serde(default)]`.
impl Default for TesterCookieConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_age_seconds: Self::default_max_age_seconds(),
        }
    }
}

/// Authenticated forwarding configuration for a trusted client IP header.
#[derive(Debug, Clone, Deserialize, Serialize, Validate)]
#[serde(deny_unknown_fields)]
#[validate(schema(function = validate_trusted_client_ip))]
pub struct TrustedClientIpConfig {
    /// Header containing the client IP address supplied by the trusted edge.
    pub ip_header: String,
    /// Header containing the shared-secret authentication value.
    pub auth_header: String,
    /// Shared secret required before accepting the forwarded client IP address.
    #[validate(custom(function = validate_trusted_client_ip_shared_secret))]
    pub shared_secret: Redacted<String>,
}

impl TrustedClientIpConfig {
    /// Placeholder shared secrets shipped in the example configuration and docs.
    pub const SHARED_SECRET_PLACEHOLDERS: &[&str] = &["replace-with-a-random-shared-secret"];

    /// Minimum accepted `shared_secret` length.
    ///
    /// Matches `Ec::MIN_PASSPHRASE_LENGTH`. This secret is the only gate on
    /// forging the client address that geolocation, EC identity derivation, and
    /// bot protection consume, so it is held to the same strength as the EC
    /// passphrase.
    const MIN_SHARED_SECRET_LENGTH: usize = Ec::MIN_PASSPHRASE_LENGTH;

    /// Returns `true` if `shared_secret` matches a known placeholder value
    /// (case-insensitive).
    #[must_use]
    pub fn is_placeholder_shared_secret(shared_secret: &str) -> bool {
        Self::SHARED_SECRET_PLACEHOLDERS
            .iter()
            .any(|p| p.eq_ignore_ascii_case(shared_secret))
    }

    /// Returns whether `candidate` exactly matches the configured shared secret.
    ///
    /// # Examples
    ///
    /// ```
    /// use trusted_server_core::redacted::Redacted;
    /// use trusted_server_core::settings::TrustedClientIpConfig;
    ///
    /// let config = TrustedClientIpConfig {
    ///     ip_header: "fastly-client-ip".to_owned(),
    ///     auth_header: "x-trusted-client-auth".to_owned(),
    ///     shared_secret: Redacted::new("fictional-shared-secret-0123456789".to_owned()),
    /// };
    ///
    /// assert!(config.authenticates("fictional-shared-secret-0123456789"));
    /// assert!(!config.authenticates("fictional-wrong-secret"));
    /// ```
    #[must_use]
    pub fn authenticates(&self, candidate: &str) -> bool {
        let configured_digest = Sha256::digest(self.shared_secret.expose().as_bytes());
        let candidate_digest = Sha256::digest(candidate.as_bytes());

        configured_digest.ct_eq(&candidate_digest).into()
    }
}

fn validate_trusted_client_ip(config: &TrustedClientIpConfig) -> Result<(), ValidationError> {
    let ip_header = http::HeaderName::from_bytes(config.ip_header.as_bytes())
        .map_err(|_| ValidationError::new("invalid_trusted_client_ip_header"))?;
    let auth_header = http::HeaderName::from_bytes(config.auth_header.as_bytes())
        .map_err(|_| ValidationError::new("invalid_trusted_client_ip_auth_header"))?;

    if ip_header == auth_header {
        return Err(ValidationError::new("identical_trusted_client_ip_headers"));
    }

    for header in [&ip_header, &auth_header] {
        if INTERNAL_HEADERS.contains(&header.as_str()) {
            return Err(ValidationError::new("reserved_trusted_client_ip_header"));
        }
    }

    if ip_header.as_str() != "fastly-client-ip" && !ip_header.as_str().starts_with("x-") {
        return Err(ValidationError::new("unsafe_trusted_client_ip_header"));
    }
    if !auth_header.as_str().starts_with("x-") {
        return Err(ValidationError::new("unsafe_trusted_client_ip_auth_header"));
    }

    Ok(())
}

fn validate_trusted_client_ip_shared_secret(
    shared_secret: &Redacted<String>,
) -> Result<(), ValidationError> {
    let shared_secret = shared_secret.expose();
    if shared_secret.len() < TrustedClientIpConfig::MIN_SHARED_SECRET_LENGTH {
        return Err(ValidationError::new(
            "short_trusted_client_ip_shared_secret",
        ));
    }
    if !shared_secret
        .bytes()
        .all(|byte| matches!(byte, b'!'..=b'~'))
    {
        return Err(ValidationError::new(
            "invalid_trusted_client_ip_shared_secret",
        ));
    }

    Ok(())
}

/// Authenticated forwarding configuration for the public request host and scheme.
///
/// The upstream proxy must replace client-supplied authentication and forwarding
/// headers before forwarding a request to Trusted Server.
#[derive(Debug, Clone, Deserialize, Serialize, Validate)]
#[serde(deny_unknown_fields)]
#[validate(schema(function = validate_trusted_forwarder, skip_on_field_errors = false))]
pub struct TrustedForwarderConfig {
    /// Explicit authentication header name, normally `x-ts-forwarder-auth`.
    pub auth_header: String,
    /// Shared secret required before accepting forwarded host and scheme values.
    #[validate(custom(function = validate_trusted_forwarder_shared_secret))]
    pub shared_secret: Redacted<String>,
}

impl TrustedForwarderConfig {
    /// Placeholder shared secrets shipped in example configuration and docs.
    pub const SHARED_SECRET_PLACEHOLDERS: &[&str] = &["replace-with-a-random-shared-secret"];

    /// Returns whether the shared secret is a known placeholder, ignoring case.
    #[must_use]
    pub fn is_placeholder_shared_secret(shared_secret: &str) -> bool {
        Self::SHARED_SECRET_PLACEHOLDERS
            .iter()
            .any(|placeholder| placeholder.eq_ignore_ascii_case(shared_secret))
    }

    /// Returns whether `candidate` exactly matches the configured shared secret.
    ///
    /// # Examples
    ///
    /// ```
    /// use trusted_server_core::redacted::Redacted;
    /// use trusted_server_core::settings::TrustedForwarderConfig;
    ///
    /// let config = TrustedForwarderConfig {
    ///     auth_header: "x-ts-forwarder-auth".to_owned(),
    ///     shared_secret: Redacted::new("fictional-forwarder-secret-0123456789".to_owned()),
    /// };
    /// assert!(config.authenticates("fictional-forwarder-secret-0123456789"));
    /// assert!(!config.authenticates("fictional-wrong-secret"));
    /// ```
    #[must_use]
    pub fn authenticates(&self, candidate: &str) -> bool {
        let configured_digest = Sha256::digest(self.shared_secret.expose().as_bytes());
        let candidate_digest = Sha256::digest(candidate.as_bytes());
        configured_digest.ct_eq(&candidate_digest).into()
    }
}

fn validate_trusted_forwarder(config: &TrustedForwarderConfig) -> Result<(), ValidationError> {
    let auth_header = http::HeaderName::from_bytes(config.auth_header.as_bytes())
        .map_err(|_| ValidationError::new("invalid_trusted_forwarder_auth_header"))?;
    let name = auth_header.as_str();
    if !name.starts_with("x-") {
        return Err(ValidationError::new("unsafe_trusted_forwarder_auth_header"));
    }
    if SPOOFABLE_FORWARDED_HEADERS.contains(&name)
        || INTERNAL_HEADERS.contains(&name)
        || name == HEADER_DATADOME_TEST_BYPASS
        || matches!(name, "x-ts-trace-action" | "x-ts-original-scheme")
        || name.starts_with("x-ts-tls-")
    {
        return Err(ValidationError::new(
            "reserved_trusted_forwarder_auth_header",
        ));
    }
    Ok(())
}

fn validate_trusted_forwarder_shared_secret(
    shared_secret: &Redacted<String>,
) -> Result<(), ValidationError> {
    let shared_secret = shared_secret.expose();
    if shared_secret.len() < Ec::MIN_PASSPHRASE_LENGTH {
        return Err(ValidationError::new(
            "short_trusted_forwarder_shared_secret",
        ));
    }
    if !shared_secret
        .bytes()
        .all(|byte| matches!(byte, b'!'..=b'~'))
    {
        return Err(ValidationError::new(
            "invalid_trusted_forwarder_shared_secret",
        ));
    }
    Ok(())
}

fn validate_trust_header_collisions(settings: &Settings) -> Result<(), ValidationError> {
    let (Some(forwarder), Some(client_ip)) =
        (&settings.trusted_forwarder, &settings.trusted_client_ip)
    else {
        return Ok(());
    };
    for header in [&client_ip.ip_header, &client_ip.auth_header] {
        if forwarder.auth_header.eq_ignore_ascii_case(header) {
            return Err(ValidationError::new(
                "colliding_trusted_forwarder_client_ip_header",
            ));
        }
        if ["forwarded", "x-forwarded-host", "x-forwarded-proto"]
            .iter()
            .any(|forwarded| forwarded.eq_ignore_ascii_case(header))
        {
            return Err(ValidationError::new(
                "colliding_trusted_client_ip_forwarded_header",
            ));
        }
    }
    Ok(())
}

#[derive(Debug, Default, Clone, Deserialize, Serialize, Validate)]
#[serde(deny_unknown_fields)]
#[validate(schema(function = validate_trust_header_collisions, skip_on_field_errors = false))]
pub struct Settings {
    #[validate(nested)]
    pub publisher: Publisher,
    #[serde(default)]
    #[validate(nested)]
    pub tester_cookie: TesterCookieConfig,
    /// Optional authenticated trusted client IP forwarding configuration.
    ///
    /// `None` must stay omitted from serialized config blobs: `Settings`
    /// schemas that predate this field reject unknown keys, so emitting
    /// `trusted_client_ip: null` would make an unchanged `ts config push`
    /// break older instances during rollout or rollback. A configured value
    /// remains serialized and requires restoring a compatible blob before
    /// rolling back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(nested)]
    pub trusted_client_ip: Option<TrustedClientIpConfig>,
    /// Optional authenticated forwarding of the public request host and scheme.
    ///
    /// Omitted when unset to preserve config compatibility with older binaries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(nested)]
    pub trusted_forwarder: Option<TrustedForwarderConfig>,
    #[serde(default)]
    #[validate(nested)]
    pub ec: Ec,
    #[serde(default)]
    pub integrations: IntegrationSettings,
    #[serde(default, deserialize_with = "vec_from_seq_or_map")]
    #[validate(nested)]
    pub handlers: Vec<Handler>,
    #[serde(default, deserialize_with = "map_from_obj_or_str")]
    pub response_headers: HashMap<String, String>,
    pub request_signing: Option<RequestSigning>,
    #[serde(default)]
    #[validate(nested)]
    pub rewrite: Rewrite,
    #[serde(default)]
    #[validate(nested)]
    pub auction: AuctionConfig,
    #[serde(default)]
    pub consent: ConsentConfig,
    #[serde(default)]
    pub cache: CacheSettings,
    #[serde(default)]
    pub proxy: Proxy,
    #[serde(default)]
    pub creative_opportunities: Option<CreativeOpportunitiesConfig>,
    #[serde(default)]
    pub image_optimizer: ImageOptimizerSettings,
    #[serde(default)]
    pub tinybird: TinybirdSettings,
    #[serde(default)]
    pub debug: DebugConfig,
    /// Request-observability toggles. The default table is omitted from
    /// serialized config blobs so a config round-tripped without change
    /// still parses under a prior binary's schema; see
    /// [`ObservabilitySettings`].
    #[serde(default, skip_serializing_if = "ObservabilitySettings::is_default")]
    pub observability: ObservabilitySettings,
}

impl Settings {
    /// Creates a new [`Settings`] instance from a TOML string.
    ///
    /// # Errors
    ///
    /// - [`TrustedServerError::Configuration`] if the TOML is invalid or missing required fields
    pub fn from_toml(toml_str: &str) -> Result<Self, Report<TrustedServerError>> {
        let settings: Self =
            toml::from_str(toml_str).change_context(TrustedServerError::Configuration {
                message: "Failed to deserialize TOML configuration".to_string(),
            })?;

        Self::finalize_deserialized(settings, "Configuration")
    }

    /// Creates a new [`Settings`] instance from a JSON value.
    ///
    /// Runtime config-store loading uses this after verifying the `app_config`
    /// blob envelope and extracting the same typed settings shape.
    ///
    /// # Errors
    ///
    /// - [`TrustedServerError::Configuration`] if the JSON value is invalid or missing required fields
    pub fn from_json_value(value: JsonValue) -> Result<Self, Report<TrustedServerError>> {
        let settings: Self =
            serde_json::from_value(value).change_context(TrustedServerError::Configuration {
                message: "Failed to deserialize JSON configuration".to_string(),
            })?;

        Self::finalize_deserialized(settings, "Configuration")
    }

    /// Creates a new [`Settings`] instance from a TOML string with legacy
    /// test-only `TRUSTED_SERVER__` environment variable overrides.
    ///
    /// Runtime loading does not use this legacy helper; `EdgeZero` CLI app-config
    /// overlays are applied before deserializing [`crate::config::TrustedServerAppConfig`].
    /// This helper remains available to existing tests that exercise legacy
    /// parsing behavior. Build inputs such as `TRUSTED_SERVER__GIT_VERSION`
    /// are not treated as overrides.
    ///
    /// # Errors
    ///
    /// - [`TrustedServerError::Configuration`] if the TOML is invalid or missing required fields
    #[cfg(test)]
    pub fn from_toml_and_env(toml_str: &str) -> Result<Self, Report<TrustedServerError>> {
        let overrides = std::env::vars_os()
            .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
            .filter(|(key, _)| {
                !BUILD_ENVIRONMENT_VARIABLES
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case(key))
            })
            .collect();
        let environment = Environment::default()
            .prefix(ENVIRONMENT_VARIABLE_PREFIX)
            .separator(ENVIRONMENT_VARIABLE_SEPARATOR)
            .source(Some(overrides));

        let toml = File::from_str(toml_str, FileFormat::Toml);
        let config = Config::builder()
            .add_source(toml)
            .add_source(environment)
            .build()
            .change_context(TrustedServerError::Configuration {
                message: "Failed to build configuration".to_string(),
            })?;
        let settings: Self =
            config
                .try_deserialize()
                .change_context(TrustedServerError::Configuration {
                    message: "Failed to deserialize configuration".to_string(),
                })?;

        Self::finalize_deserialized(settings, "Build-time configuration")
    }

    /// Normalize settings after deserialization.
    ///
    /// # Errors
    ///
    /// Returns a configuration error if the public origin is invalid or image
    /// optimizer keys collide after trimming.
    pub(crate) fn normalize_deserialized(&mut self) -> Result<(), Report<TrustedServerError>> {
        self.publisher.normalize()?;
        self.cache.normalize();
        self.proxy.normalize();
        self.rewrite.normalize();
        self.image_optimizer.normalize()?;
        self.debug.auction_html_comment_options.normalize();
        self.observability.normalize();
        self.tinybird.normalize();
        self.ec.normalize_pull_sync_domains();
        self.ec.apply_provider_defaults();
        self.integrations
            .remove_legacy_static_secret_store_selectors();
        self.consent.validate();
        Ok(())
    }

    pub(crate) fn finalize_deserialized(
        mut settings: Self,
        validation_label: &str,
    ) -> Result<Self, Report<TrustedServerError>> {
        settings.normalize_deserialized()?;
        settings.prepare_runtime()?;

        settings.validate().map_err(|err| {
            Report::new(TrustedServerError::Configuration {
                message: format!(
                    "{validation_label} validation failed: {}",
                    validation_error_summary(&err)
                ),
            })
        })?;

        settings.validate_admin_coverage()?;
        settings.validate_admin_handler_passwords()?;

        Ok(settings)
    }

    /// Eagerly prepare runtime-only settings artifacts.
    ///
    /// # Errors
    ///
    /// Returns a configuration error if any cached runtime artifact cannot be
    /// prepared, if any handler path regex does not compile, if a creative
    /// opportunity slot is invalid, or if
    /// [`AuctionDebugCommentOptions::metadata_keys`] names an unsupported key.
    pub fn prepare_runtime(&mut self) -> Result<(), Report<TrustedServerError>> {
        self.ec.validate_storage()?;
        self.image_optimizer.prepare_runtime()?;
        self.cache.prepare_runtime()?;
        self.proxy.prepare_runtime()?;
        self.tinybird.prepare_runtime()?;
        self.observability.prepare_runtime()?;
        self.debug
            .auction_html_comment_options
            .validate_metadata_keys()?;
        self.validate_asset_image_optimizer_profile_sets()?;

        for handler in &self.handlers {
            handler.prepare_runtime()?;
        }

        let sharedid_storage = self.sharedid_storage();
        if let Some(co) = &mut self.creative_opportunities {
            co.compile_slots();
            // Parse `gam_unit_path` templates once here (mirrors the compiled
            // glob cache) so request-time rendering is substitution-only.
            co.compile_unit_templates().map_err(|err| {
                Report::new(TrustedServerError::Configuration {
                    message: format!("Invalid creative opportunity gam_unit_path template: {err}"),
                })
            })?;
            // Slots flow into injected HTML/JS, provider payloads, and GPT
            // calls. Env/private config can bypass static review, so validate
            // the full runtime shape on every load path.
            co.validate_runtime()
                .and_then(|()| {
                    crate::cookies::template_cache_policy::validate_sharedid_key_cookie(
                        co.template_cache_key_cookies(),
                        sharedid_storage.cookie_name(),
                    )
                })
                .map_err(|err| {
                    Report::new(TrustedServerError::Configuration {
                        message: format!("Invalid creative opportunity slot config: {err}"),
                    })
                })?;
        }

        for (name, value) in &self.response_headers {
            http::header::HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
                Report::new(TrustedServerError::Configuration {
                    message: format!("Invalid response header name: {name}"),
                })
            })?;
            http::header::HeaderValue::from_str(value).map_err(|_| {
                Report::new(TrustedServerError::Configuration {
                    message: format!("Invalid response header value for {name}"),
                })
            })?;
        }

        Ok(())
    }

    /// Returns compiled creative opportunity slots when template delivery is enabled.
    #[must_use]
    pub fn creative_opportunity_slots(
        &self,
    ) -> &[crate::creative_opportunities::CreativeOpportunitySlot] {
        self.creative_opportunities
            .as_ref()
            .filter(|co| co.enabled)
            .map(|co| co.slot.as_slice())
            .unwrap_or(&[])
    }

    /// Rejects known placeholder secret values.
    ///
    /// # Errors
    ///
    /// Returns [`TrustedServerError::InsecureDefault`] when one or more secret
    /// fields still contain a placeholder value.
    pub fn reject_placeholder_secrets(&self) -> Result<(), Report<TrustedServerError>> {
        let mut insecure_fields: Vec<String> = Vec::new();

        if Ec::is_placeholder_passphrase(self.ec.passphrase.expose()) {
            insecure_fields.push("ec.passphrase".to_owned());
        }
        if Publisher::is_placeholder_proxy_secret(self.publisher.proxy_secret.expose()) {
            insecure_fields.push("publisher.proxy_secret".to_owned());
        }
        if let Some(trusted_client_ip) = &self.trusted_client_ip
            && TrustedClientIpConfig::is_placeholder_shared_secret(
                trusted_client_ip.shared_secret.expose(),
            )
        {
            insecure_fields.push("trusted_client_ip.shared_secret".to_owned());
        }
        if let Some(trusted_forwarder) = &self.trusted_forwarder
            && TrustedForwarderConfig::is_placeholder_shared_secret(
                trusted_forwarder.shared_secret.expose(),
            )
        {
            insecure_fields.push("trusted_forwarder.shared_secret".to_owned());
        }
        for partner in &self.ec.partners {
            if partner
                .api_token
                .as_ref()
                .is_some_and(|token| EcPartner::is_placeholder_api_token(token.expose()))
            {
                insecure_fields.push(format!("ec.partners[{}].api_token", partner.source_domain));
            }
            if partner
                .ts_pull_token
                .as_ref()
                .is_some_and(|token| EcPartner::is_placeholder_api_token(token.expose()))
            {
                insecure_fields.push(format!(
                    "ec.partners[{}].ts_pull_token",
                    partner.source_domain
                ));
            }
        }
        for provider in &self.ec.identity_providers {
            if provider
                .secrets
                .token
                .as_ref()
                .is_some_and(|token| EcPartner::is_placeholder_api_token(token.expose()))
            {
                insecure_fields.push(format!(
                    "ec.identity_providers[{}].secrets.token",
                    provider.id
                ));
            }
        }
        for handler in &self.handlers {
            if Handler::is_placeholder_password(handler.password.expose()) {
                insecure_fields.push(format!("handlers[{}].password", handler.path));
            }
        }
        if Publisher::is_placeholder_domain(&self.publisher.domain) {
            insecure_fields.push("publisher.domain".to_owned());
        }
        if Publisher::is_placeholder_cookie_domain(&self.publisher.cookie_domain) {
            insecure_fields.push("publisher.cookie_domain".to_owned());
        }
        if Publisher::is_placeholder_origin_url(&self.publisher.origin_url) {
            insecure_fields.push("publisher.origin_url".to_owned());
        }
        if self
            .publisher
            .public_origin
            .as_deref()
            .is_some_and(Publisher::is_placeholder_public_origin)
        {
            insecure_fields.push("publisher.public_origin".to_owned());
        }
        // Checked whenever the block is present, not just when it is enabled:
        // the key rotate/deactivate admin routes are registered unconditionally
        // and read these store IDs without consulting `enabled`, so placeholder
        // IDs behind a disabled block would still reach key management at
        // runtime. Surrounding whitespace is rejected too: the placeholder check
        // trims for comparison but the raw value is what `signing_store_ids`
        // forwards to `KeyRotationManager`, so a padded id would validate yet
        // reach the management API unusable.
        if let Some(request_signing) = &self.request_signing {
            if RequestSigning::is_unusable_store_id(&request_signing.config_store_id) {
                insecure_fields.push("request_signing.config_store_id".to_owned());
            }
            if RequestSigning::is_unusable_store_id(&request_signing.secret_store_id) {
                insecure_fields.push("request_signing.secret_store_id".to_owned());
            }
        }

        if insecure_fields.is_empty() {
            return Ok(());
        }

        Err(Report::new(TrustedServerError::InsecureDefault {
            field: insecure_fields.join(", "),
        }))
    }

    fn validate_asset_image_optimizer_profile_sets(
        &self,
    ) -> Result<(), Report<TrustedServerError>> {
        for route in &self.proxy.asset_routes {
            let Some(config) = &route.image_optimizer else {
                continue;
            };
            if !config.enabled {
                continue;
            }
            if !self
                .image_optimizer
                .profile_sets
                .contains_key(&config.profile_set)
            {
                return Err(Report::new(TrustedServerError::Configuration {
                    message: format!(
                        "proxy.asset_routes prefix `{}` references unknown image_optimizer profile_set `{}`",
                        route.prefix, config.profile_set
                    ),
                }));
            }
        }
        Ok(())
    }

    /// Resolve the first matching configured asset cache policy for the request path.
    ///
    /// # Errors
    ///
    /// Returns a configuration error if matcher preparation unexpectedly fails.
    pub fn asset_cache_policy_for_path(
        &self,
        path: &str,
    ) -> Result<Option<CachePolicy>, Report<TrustedServerError>> {
        self.cache.asset_policy_for_path(path)
    }

    /// Resolve the longest matching asset route for the request path.
    #[must_use]
    pub fn asset_route_for_path(&self, path: &str) -> Option<&ProxyAssetRoute> {
        self.proxy.asset_route_for_path(path)
    }

    /// Resolve the first handler whose regex matches the request path.
    ///
    /// # Errors
    ///
    /// Returns a configuration error if any handler regex does not compile.
    pub fn handler_for_path(
        &self,
        path: &str,
    ) -> Result<Option<&Handler>, Report<TrustedServerError>> {
        for handler in &self.handlers {
            if handler.matches_path(path)? {
                return Ok(Some(handler));
            }
        }

        Ok(None)
    }

    /// Returns whether `path` is within the reserved Trusted Server admin
    /// namespace.
    #[must_use]
    pub(crate) fn is_admin_path(path: &str) -> bool {
        path == "/_ts/admin" || path.starts_with("/_ts/admin/")
    }

    /// Known admin endpoint paths that must be covered by a handler.
    ///
    /// [`from_toml`](Self::from_toml) rejects configurations
    /// where any of these paths lack a matching handler, ensuring admin
    /// endpoints are always protected by authentication.
    /// Update [`ADMIN_ENDPOINTS`](Self::ADMIN_ENDPOINTS) when adding new
    /// admin routes to `crates/trusted-server-adapter-fastly/src/app.rs`.
    ///
    /// The `/_ts/admin/ec/{id}` entry is the canonical router pattern. Its
    /// coverage is checked via [`admin_auth_probes`](Self::admin_auth_probes),
    /// while validation errors continue to report this operator-facing route
    /// template.
    pub(crate) const ADMIN_ENDPOINTS: &[&str] = &[
        "/_ts/admin/keys/rotate",
        "/_ts/admin/keys/deactivate",
        "/_ts/admin/ec",
        "/_ts/admin/ec/{id}",
        "/_ts/admin/eids",
        "/_ts/admin/cache/purge",
    ];

    /// Probes that establish handler coverage for the dynamic
    /// `/_ts/admin/ec/{id}` route.
    ///
    /// Coverage cannot be sampled: the router accepts any single segment after
    /// `/_ts/admin/ec/` and basic auth runs on the raw path before routing, so
    /// a handler that matches only some ID shapes leaves the rest of the route
    /// surface — including malformed IDs, which still reach the admin handler —
    /// unauthenticated at configuration time and fail-closed at runtime.
    ///
    /// Both probes must match the same configuration for the route to count as
    /// covered. The bare prefix rejects handlers anchored to specific ID
    /// shapes; the concrete ID rejects handlers anchored to the prefix itself
    /// (`^/_ts/admin/ec/$`). Together they admit only prefix-level matchers
    /// such as `^/_ts/admin` or `^/_ts/admin/ec/`.
    const ADMIN_EC_ID_AUTH_PROBES: [&str; 2] = [
        "/_ts/admin/ec/",
        concat!(
            "/_ts/admin/ec/",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            ".Ab12Z9",
        ),
    ];

    fn admin_auth_probes(path: &'static str) -> [&'static str; 2] {
        match path {
            "/_ts/admin/ec/{id}" => Self::ADMIN_EC_ID_AUTH_PROBES,
            path => [path, path],
        }
    }

    /// Returns admin endpoint paths that no configured handler covers.
    ///
    /// Called during settings finalization to enforce that every admin endpoint
    /// has a handler. An empty return
    /// value means all admin endpoints are properly covered.
    ///
    /// # Errors
    ///
    /// Returns [`TrustedServerError::Configuration`] if any handler has an invalid path regex.
    pub(crate) fn uncovered_admin_endpoints(
        &self,
    ) -> Result<Vec<&'static str>, Report<TrustedServerError>> {
        let mut uncovered = Vec::new();
        for &path in Self::ADMIN_ENDPOINTS {
            let mut covered = true;
            for probe in Self::admin_auth_probes(path) {
                let mut probe_covered = false;
                for handler in &self.handlers {
                    if handler.matches_path(probe)? {
                        probe_covered = true;
                        break;
                    }
                }
                covered &= probe_covered;
            }
            if !covered {
                uncovered.push(path);
            }
        }
        Ok(uncovered)
    }

    /// Validates that every admin endpoint is covered by at least one handler.
    ///
    /// # Errors
    ///
    /// Returns [`TrustedServerError::Configuration`] listing any uncovered
    /// admin endpoints.
    pub(crate) fn validate_admin_coverage(&self) -> Result<(), Report<TrustedServerError>> {
        let uncovered = self.uncovered_admin_endpoints()?;
        if uncovered.is_empty() {
            return Ok(());
        }
        Err(Report::new(TrustedServerError::Configuration {
            message: format!(
                "No handler covers admin endpoint(s): {}. \
                 Add a [[handlers]] entry with a path regex matching /_ts/admin/ \
                 to protect admin access.",
                uncovered.join(", ")
            ),
        }))
    }

    /// Rejects placeholder and well-known weak handler passwords.
    ///
    /// Applies to every handler rather than to handlers inferred to cover an
    /// admin endpoint: handler selection is first-match-wins over operator
    /// regexes, so a narrow handler can shadow the admin namespace for paths no
    /// probe enumerates. Handlers are Trusted Server's own basic-auth gates, so
    /// a placeholder password is never valid on any of them.
    pub(crate) fn validate_admin_handler_passwords(
        &self,
    ) -> Result<(), Report<TrustedServerError>> {
        for handler in &self.handlers {
            if is_admin_placeholder_password(handler.password.expose()) {
                return Err(Report::new(TrustedServerError::Configuration {
                    message: format!(
                        "Handler `{}` uses a placeholder password; configure a strong secret",
                        handler.path
                    ),
                }));
            }
        }

        Ok(())
    }

    /// Retrieves the integration configuration of a specific type.
    ///
    /// # Errors
    ///
    /// Returns an error if the integration configuration exists but cannot be deserialized as the requested type.
    pub fn integration_config<T>(
        &self,
        integration_id: &str,
    ) -> Result<Option<T>, Report<TrustedServerError>>
    where
        T: IntegrationConfig,
    {
        self.integrations.get_typed(integration_id)
    }

    /// Returns where Prebid keeps the `SharedID`, from the `sharedId` entry
    /// of `integrations.prebid.managed_user_ids`.
    ///
    /// Parses the Prebid configuration on every call, so callers on a hot
    /// path resolve it once at startup. An unreadable Prebid configuration
    /// counts as [`SharedIdStorage::Unconfigured`].
    #[must_use]
    pub fn sharedid_storage(&self) -> SharedIdStorage {
        match self.integration_config::<PrebidIntegrationConfig>("prebid") {
            Ok(prebid) => SharedIdStorage::from_managed_user_ids(
                prebid
                    .as_ref()
                    .map_or(&[][..], |prebid| prebid.managed_user_ids.as_slice()),
            ),
            Err(report) => {
                log::warn!("SharedID: Prebid config unreadable: {report}");
                SharedIdStorage::Unconfigured
            }
        }
    }
}

/// Rejects `rewrite.include_domains` entries that can never equal a URL host.
///
/// Runs after [`Rewrite::normalize`], so entries are already trimmed and
/// lowercased. Entries are matched against [`Url::host_str`], so each one must
/// be:
///
/// - a DNS name, optionally prefixed with `*.`: one or more `.`-separated,
///   non-empty labels of ASCII `a-z`, `0-9`, `-` and `_`;
/// - an IPv4 address in dotted-quad form, such as `192.0.2.1`; or
/// - an IPv6 address in brackets and compressed form, such as `[2001:db8::1]`.
///
/// A scheme, port, path, space, leading or trailing `.`, empty label, wildcard
/// IP address or unbracketed IPv6 address is rejected with
/// `invalid_rewrite_include_domain`. A non-ASCII (IDN) name is rejected with
/// `non_ascii_rewrite_include_domain`; write it in punycode (`xn--`) form.
///
/// Errors name the entry by its index, never its raw value, which may be a
/// pasted URL carrying credentials. [`Rewrite::normalize`] drops no
/// `include_domains` entries, so the index matches the operator's TOML.
fn validate_include_domains(patterns: &[String]) -> Result<(), ValidationError> {
    for (index, pattern) in patterns.iter().enumerate() {
        if !pattern.is_ascii() {
            let mut err = ValidationError::new("non_ascii_rewrite_include_domain");
            err.add_param("index".into(), &index);
            err.message = Some(
                format!(
                    "rewrite.include_domains[{index}] is not ASCII; write internationalized domain names in punycode (xn--) form"
                )
                .into(),
            );
            return Err(err);
        }
        if let Err(reason) = check_include_domain(pattern) {
            let mut err = ValidationError::new("invalid_rewrite_include_domain");
            err.add_param("index".into(), &index);
            err.add_param("reason".into(), &reason);
            err.message = Some(
                format!(
                    "rewrite.include_domains[{index}] must be a host name with an optional leading `*.`, a dotted-quad IPv4 address or a bracketed IPv6 address ({reason})"
                )
                .into(),
            );
            return Err(err);
        }
    }
    Ok(())
}

/// Checks one normalized ASCII `include_domains` entry, returning why it can
/// never equal a URL host.
fn check_include_domain(pattern: &str) -> Result<(), &'static str> {
    if let Some(bracketed) = pattern.strip_prefix('[') {
        bracketed
            .strip_suffix(']')
            .and_then(|inner| inner.parse::<std::net::Ipv6Addr>().ok())
            .ok_or("not a bracketed IPv6 address")?;
        return check_host_round_trip(pattern);
    }
    if pattern.parse::<std::net::Ipv6Addr>().is_ok() {
        return Err("IPv6 address without brackets");
    }

    let name = pattern.strip_prefix("*.").unwrap_or(pattern);
    if name.is_empty() {
        return Err("no host");
    }
    if !name.bytes().all(|byte| {
        byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'.' | b'_')
    }) {
        return Err("character outside a-z, 0-9, `-`, `_` and `.`");
    }
    if name.split('.').any(str::is_empty) {
        return Err("leading or trailing `.` or empty label");
    }

    // A URL host whose last label is numeric is parsed as an IPv4 address, so
    // such an entry only matches as an exact dotted-quad address.
    let last_label = name.rsplit('.').next().unwrap_or(name);
    let numeric_last_label = last_label.bytes().all(|byte| byte.is_ascii_digit());
    if numeric_last_label
        && (name.len() != pattern.len() || name.parse::<std::net::Ipv4Addr>().is_err())
    {
        return Err("numeric host that is not a dotted-quad IPv4 address");
    }
    check_host_round_trip(name)
}

/// Parses `host` with the parser behind [`Url::host_str`] and requires the
/// rendered form to equal the input, so an entry that `url` rewrites (an
/// IPv4-mapped IPv6 address in dotted form, an invalid `xn--` label) or rejects
/// can never load and then silently fail to match.
fn check_host_round_trip(host: &str) -> Result<(), &'static str> {
    let parsed = url::Host::parse(host).map_err(|_| "not a valid URL host")?;
    if parsed.to_string() != host {
        return Err("not in the form Url::host_str() renders");
    }
    Ok(())
}

fn validate_publisher_domain(value: &str) -> Result<(), ValidationError> {
    if value.trim() != value || value.is_empty() || value.len() > 253 {
        return Err(ValidationError::new("invalid_publisher_domain"));
    }
    if value.starts_with('.') || value.ends_with('.') || value.contains(['/', ':']) {
        return Err(ValidationError::new("invalid_publisher_domain"));
    }

    for label in value.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(ValidationError::new("invalid_publisher_domain"));
        }
        let bytes = label.as_bytes();
        if bytes.first() == Some(&b'-') || bytes.last() == Some(&b'-') {
            return Err(ValidationError::new("invalid_publisher_domain"));
        }
        if !bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
        {
            return Err(ValidationError::new("invalid_publisher_domain"));
        }
    }

    Ok(())
}

fn validate_cookie_domain(value: &str) -> Result<(), ValidationError> {
    // `=` is excluded: it only has special meaning in the name=value pair,
    // not within the Domain attribute value.
    if value.contains([';', '\n', '\r']) {
        let mut err = ValidationError::new("cookie_metacharacters");
        err.message =
            Some("cookie_domain must not contain cookie metacharacters (;, \\n, \\r)".into());
        return Err(err);
    }
    Ok(())
}

fn validate_no_trailing_slash(value: &str) -> Result<(), ValidationError> {
    if value.ends_with('/') {
        let mut err = ValidationError::new("trailing_slash");
        err.add_param("value".into(), &value);
        err.message = Some("origin_url must not include a trailing slash".into());
        return Err(err);
    }
    Ok(())
}

fn validate_public_origin(value: &str) -> Result<(), ValidationError> {
    parse_public_origin(value).map(|_| ())
}

fn parse_public_origin(value: &str) -> Result<Url, ValidationError> {
    if value.chars().any(char::is_whitespace) || value.chars().any(char::is_control) {
        let mut err = ValidationError::new("public_origin_has_whitespace");
        err.add_param("value".into(), &value);
        err.message =
            Some("public_origin must not contain whitespace or control characters".into());
        return Err(err);
    }

    if value.ends_with('/') {
        let mut err = ValidationError::new("public_origin_trailing_slash");
        err.add_param("value".into(), &value);
        err.message = Some("public_origin must not include a trailing slash".into());
        return Err(err);
    }

    let parsed = Url::parse(value).map_err(|parse_error| {
        let mut err = ValidationError::new("invalid_public_origin");
        err.add_param("value".into(), &value);
        err.add_param("message".into(), &parse_error.to_string());
        err.message = Some("public_origin must be an absolute http or https origin".into());
        err
    })?;

    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ValidationError::new("invalid_public_origin_scheme"));
    }
    if parsed.host_str().is_none() {
        return Err(ValidationError::new("missing_public_origin_host"));
    }
    if parsed.port() == Some(0) {
        return Err(ValidationError::new("public_origin_has_invalid_port"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(ValidationError::new("public_origin_has_userinfo"));
    }
    if !matches!(parsed.path(), "" | "/") {
        return Err(ValidationError::new("public_origin_has_path"));
    }
    if parsed.query().is_some() {
        return Err(ValidationError::new("public_origin_has_query"));
    }
    if parsed.fragment().is_some() {
        return Err(ValidationError::new("public_origin_has_fragment"));
    }

    Ok(parsed)
}

/// Accepts the standard CDN client-IP headers, `x-forwarded-for`, or another
/// `x-` header that Trusted Server does not reserve for its own use.
///
/// The spoofable forwarding names `x-forwarded-host` and `x-forwarded-proto`
/// are rejected like `forwarded`, because an origin reads them as the request's
/// host and scheme, not as a client address.
fn validate_origin_client_ip_header(value: &str) -> Result<(), ValidationError> {
    let header = http::HeaderName::from_bytes(value.as_bytes())
        .map_err(|_| ValidationError::new("invalid_origin_client_ip_header"))?;
    let name = header.as_str();
    let allowed = matches!(
        name,
        "fastly-client-ip" | "true-client-ip" | "x-forwarded-for"
    ) || (name.starts_with("x-")
        && !name.starts_with("x-ts-")
        && !SPOOFABLE_FORWARDED_HEADERS.contains(&name)
        && !INTERNAL_HEADERS.contains(&name));
    if !allowed {
        let mut err = ValidationError::new("unsafe_origin_client_ip_header");
        err.message = Some(
            "origin_client_ip_header must be fastly-client-ip, true-client-ip, x-forwarded-for, \
             or an x- header that Trusted Server does not reserve"
                .into(),
        );
        return Err(err);
    }

    Ok(())
}

fn validate_host_header_override(value: &str) -> Result<(), ValidationError> {
    if let Err(reason) = validate_host_header_override_value(value) {
        let mut err = ValidationError::new("invalid_host_header_override");
        err.add_param("value".into(), &value);
        err.add_param("reason".into(), &reason);
        err.message = Some(
            "origin_host_header_override must be a valid host or host:port without scheme, path, query, or fragment"
                .into(),
        );
        return Err(err);
    }

    Ok(())
}

fn validation_error_summary(errors: &validator::ValidationErrors) -> String {
    fn walk(errors: &validator::ValidationErrors, prefix: &str, messages: &mut Vec<String>) {
        let mut fields = errors
            .errors()
            .keys()
            .map(AsRef::as_ref)
            .collect::<Vec<_>>();
        fields.sort_unstable();

        for field in fields {
            let path = if prefix.is_empty() {
                field.to_owned()
            } else {
                format!("{prefix}.{field}")
            };
            let Some(kind) = errors.errors().get(field) else {
                continue;
            };
            match kind {
                validator::ValidationErrorsKind::Field(validations) => {
                    for validation in validations {
                        messages.push(format!("{path}: {}", validation.code));
                    }
                }
                validator::ValidationErrorsKind::Struct(inner) => {
                    walk(inner, &path, messages);
                }
                validator::ValidationErrorsKind::List(items) => {
                    for (index, inner) in items {
                        walk(inner, &format!("{path}[{index}]"), messages);
                    }
                }
            }
        }
    }

    let mut messages = Vec::new();
    walk(errors, "", &mut messages);
    messages.join(", ")
}

fn validate_redacted_not_empty(value: &Redacted<String>) -> Result<(), ValidationError> {
    if value.expose().is_empty() {
        return Err(ValidationError::new("empty_value"));
    }
    Ok(())
}

fn validate_asset_route_prefix(value: &str) -> Result<(), ValidationError> {
    if !value.starts_with('/') {
        let mut err = ValidationError::new("invalid_prefix");
        err.add_param("value".into(), &value);
        err.message = Some("asset-route prefix must start with '/'".into());
        return Err(err);
    }

    Ok(())
}

fn validate_proxy_origin_url(value: &str) -> Result<(), ValidationError> {
    validate_no_trailing_slash(value)?;

    let parsed = Url::parse(value).map_err(|parse_error| {
        let mut err = ValidationError::new("invalid_origin_url");
        err.add_param("value".into(), &value);
        err.add_param("message".into(), &parse_error.to_string());
        err.message = Some("origin_url must be an absolute http or https URL".into());
        err
    })?;

    if !matches!(parsed.scheme(), "http" | "https") {
        let mut err = ValidationError::new("invalid_origin_url_scheme");
        err.add_param("value".into(), &value);
        err.message = Some("origin_url must use http or https".into());
        return Err(err);
    }

    if parsed.host_str().is_none() {
        let mut err = ValidationError::new("missing_origin_host");
        err.add_param("value".into(), &value);
        err.message = Some("origin_url must include a host".into());
        return Err(err);
    }

    if !parsed.username().is_empty() || parsed.password().is_some() {
        let mut err = ValidationError::new("origin_url_has_userinfo");
        err.add_param("value".into(), &value);
        err.message = Some("origin_url must not include username or password".into());
        return Err(err);
    }

    if parsed.fragment().is_some() {
        let mut err = ValidationError::new("origin_url_has_fragment");
        err.add_param("value".into(), &value);
        err.message = Some("origin_url must not include a fragment".into());
        return Err(err);
    }

    if !matches!(parsed.path(), "" | "/") {
        let mut err = ValidationError::new("origin_url_has_path");
        err.add_param("value".into(), &value);
        err.message =
            Some("origin_url must not include a path; only scheme/host/port are used".into());
        return Err(err);
    }

    if parsed.query().is_some() {
        let mut err = ValidationError::new("origin_url_has_query");
        err.add_param("value".into(), &value);
        err.message = Some("origin_url must not include a query string".into());
        return Err(err);
    }

    Ok(())
}

fn validate_path(value: &str) -> Result<(), ValidationError> {
    Regex::new(value).map(|_| ()).map_err(|err| {
        let mut validation_error = ValidationError::new("invalid_regex");
        validation_error.add_param("value".into(), &value);
        validation_error.add_param("message".into(), &err.to_string());
        validation_error
    })
}
fn from_value_or_str<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + FromStr,
    T::Err: std::fmt::Display,
{
    let value = JsonValue::deserialize(deserializer)?;
    match value {
        JsonValue::String(value) => T::from_str(&value).map_err(serde::de::Error::custom),
        other => serde_json::from_value(other).map_err(serde::de::Error::custom),
    }
}

// Helper: allow Vec fields to deserialize from either a JSON array or a map of numeric indices.
// This lets env vars such as
// TRUSTED_SERVER__INTEGRATIONS__PREBID__CLIENT_SIDE_BIDDERS__0=example-browser work;
// the config env source represents the value as an object rather than a sequence.
// String inputs may also be JSON arrays or comma-separated values.
/// Deserializes a `HashMap<String, String>` from either:
/// - A TOML table / JSON object (standard deserialization)
/// - A JSON string (e.g. from env var: `'{"Key": "value"}'`)
///
/// This allows setting map fields via environment variables while
/// preserving key casing and special characters like hyphens.
pub(crate) fn map_from_obj_or_str<'de, D>(
    deserializer: D,
) -> Result<HashMap<String, String>, D::Error>
where
    D: Deserializer<'de>,
{
    let v = JsonValue::deserialize(deserializer)?;
    match v {
        JsonValue::Object(map) => map
            .into_iter()
            .map(|(k, v)| {
                let val = match v {
                    JsonValue::String(s) => s,
                    other => other.to_string(),
                };
                Ok((k, val))
            })
            .collect(),
        JsonValue::String(s) => {
            let txt = s.trim();
            if txt.starts_with('{') {
                serde_json::from_str::<HashMap<String, String>>(txt)
                    .map_err(serde::de::Error::custom)
            } else {
                Err(serde::de::Error::custom(
                    "expected JSON object string, e.g. '{\"Key\": \"value\"}'",
                ))
            }
        }
        JsonValue::Null => Ok(HashMap::new()),
        other => Err(serde::de::Error::custom(format!(
            "expected object or JSON string, got {other}",
        ))),
    }
}

pub(crate) fn bool_from_bool_or_str<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    let value = JsonValue::deserialize(deserializer)?;
    match value {
        JsonValue::Bool(value) => Ok(value),
        JsonValue::String(value) => value
            .trim()
            .parse::<bool>()
            .map_err(serde::de::Error::custom),
        other => Err(serde::de::Error::custom(format!(
            "expected bool or parseable bool string, got {other}"
        ))),
    }
}

pub(crate) fn vec_from_seq_or_map<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let v = JsonValue::deserialize(deserializer)?;
    match v {
        JsonValue::Array(arr) => arr
            .into_iter()
            .map(|item| serde_json::from_value(item).map_err(serde::de::Error::custom))
            .collect(),
        JsonValue::Object(map) => {
            let mut items: Vec<(usize, T)> = Vec::with_capacity(map.len());
            for (k, val) in map.into_iter() {
                let idx = k.parse::<usize>().map_err(|_| {
                    serde::de::Error::custom(format!("Invalid index '{}' in map for Vec field", k))
                })?;
                let parsed: T = serde_json::from_value(val).map_err(serde::de::Error::custom)?;
                items.push((idx, parsed));
            }
            items.sort_by_key(|(idx, _)| *idx);
            Ok(items.into_iter().map(|(_, v)| v).collect())
        }
        JsonValue::String(s) => {
            let txt = s.trim();
            if txt.starts_with('[') && txt.ends_with(']') {
                if let Ok(vec) = serde_json::from_str::<Vec<T>>(txt) {
                    return Ok(vec);
                }
                // Not valid JSON array — strip brackets and split on commas
                let inner = txt[1..txt.len() - 1].trim();
                let parts: Vec<&str> = inner
                    .split(',')
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .collect();
                let mut out: Vec<T> = Vec::with_capacity(parts.len());
                for p in parts {
                    let json = format!("\"{}\"", p.replace('"', "\\\""));
                    let parsed: T =
                        serde_json::from_str(&json).map_err(serde::de::Error::custom)?;
                    out.push(parsed);
                }
                Ok(out)
            } else {
                let parts = if txt.contains(',') {
                    txt.split(',')
                        .map(str::trim)
                        .filter(|p| !p.is_empty())
                        .collect::<Vec<_>>()
                } else {
                    vec![txt]
                };
                let mut out: Vec<T> = Vec::with_capacity(parts.len());
                for p in parts {
                    let json = format!("\"{}\"", p.replace('"', "\\\""));
                    let parsed: T =
                        serde_json::from_str(&json).map_err(serde::de::Error::custom)?;
                    out.push(parsed);
                }
                Ok(out)
            }
        }
        other => Err(serde::de::Error::custom(format!(
            "expected array, map of indices, or parseable string, got {}",
            other
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::auction::build_orchestrator;
    use crate::integrations::{
        IntegrationRegistry, gpt::GptConfig, lockr::LockrConfig, nextjs::NextJsIntegrationConfig,
        prebid::PrebidIntegrationConfig,
    };
    use crate::redacted::Redacted;
    use crate::test_support::tests::{crate_test_settings_str, create_test_settings};
    use regex::Regex;
    use serde_json::json;
    use std::collections::BTreeSet;
    use std::sync::Arc;

    #[test]
    fn default_ec_uses_the_identity_budget_defaults() {
        let ec = Ec::default();

        assert_eq!(
            (ec.identity_budget_ms, ec.identity_after_response_budget_ms),
            (
                Ec::default_identity_budget_ms(),
                Ec::default_identity_after_response_budget_ms()
            ),
            "should match the serde defaults"
        );
        let serialized = serde_json::to_value(&ec).expect("should serialize");
        assert!(
            serialized.get("identity_budget_ms").is_none()
                && serialized
                    .get("identity_after_response_budget_ms")
                    .is_none(),
            "should serialize no identity keys"
        );
    }

    /// `Ec` denies unknown fields, so a binary built before `browser_gate`
    /// existed must still accept a default blob.
    #[test]
    fn default_browser_gate_is_lenient_and_omitted_for_rollback() {
        let ec = Ec::default();

        assert_eq!(
            ec.browser_gate,
            BrowserGate::Lenient,
            "should default to the lenient rule"
        );
        let serialized = serde_json::to_value(&ec).expect("should serialize");
        assert!(
            serialized.get("browser_gate").is_none(),
            "a default blob must not carry the field, or an older binary rejects it: {serialized}"
        );
    }

    /// `Ec` denies unknown fields, so a binary built before
    /// `ja4_contradiction_exempt` existed must still accept a default blob.
    #[test]
    fn default_ja4_contradiction_exempt_is_off_and_omitted_for_rollback() {
        let ec = Ec::default();

        assert_eq!(
            ec.ja4_contradiction_exempt,
            Ja4ContradictionExempt::Off,
            "should block every contradiction by default"
        );
        let serialized = serde_json::to_value(&ec).expect("should serialize");
        assert!(
            serialized.get("ja4_contradiction_exempt").is_none(),
            "a default blob must not carry the field, or an older binary rejects it: {serialized}"
        );
    }

    #[test]
    fn ja4_contradiction_exempt_loads_from_toml() {
        let settings =
            Settings::from_toml(&crate_test_settings_str()).expect("should parse test settings");
        assert_eq!(
            settings.ec.ja4_contradiction_exempt,
            Ja4ContradictionExempt::Off,
            "should exempt nothing when the key is omitted"
        );

        for (value, expected) in [
            ("off", Ja4ContradictionExempt::Off),
            ("non_browser", Ja4ContradictionExempt::NonBrowser),
            ("all", Ja4ContradictionExempt::All),
        ] {
            let toml = crate_test_settings_str().replace(
                "[ec]\n",
                &format!("[ec]\nja4_contradiction_exempt = \"{value}\"\n"),
            );
            assert_ne!(
                toml,
                crate_test_settings_str(),
                "should insert the key into the [ec] table"
            );
            let settings = Settings::from_toml(&toml).expect("should parse the exemption");
            assert_eq!(
                settings.ec.ja4_contradiction_exempt, expected,
                "should load {value:?}"
            );
            let serialized = serde_json::to_value(&settings.ec).expect("should serialize");
            assert_eq!(
                serialized.get("ja4_contradiction_exempt"),
                (expected != Ja4ContradictionExempt::Off)
                    .then(|| json!(value))
                    .as_ref(),
                "should serialize only a non-default exemption"
            );
        }

        for value in ["\"non-browser\"", "\"none\"", "true"] {
            let toml = crate_test_settings_str().replace(
                "[ec]\n",
                &format!("[ec]\nja4_contradiction_exempt = {value}\n"),
            );
            assert!(
                Settings::from_toml(&toml).is_err(),
                "should reject the unknown exemption {value}"
            );
        }
    }

    #[test]
    fn browser_gate_loads_from_toml() {
        let settings =
            Settings::from_toml(&crate_test_settings_str()).expect("should parse test settings");
        assert_eq!(
            settings.ec.browser_gate,
            BrowserGate::Lenient,
            "should use the lenient rule when the key is omitted"
        );

        let toml = crate_test_settings_str().replace("[ec]\n", "[ec]\nbrowser_gate = \"strict\"\n");
        assert_ne!(
            toml,
            crate_test_settings_str(),
            "should insert the key into the [ec] table"
        );
        let settings = Settings::from_toml(&toml).expect("should parse strict browser gate");
        assert_eq!(
            settings.ec.browser_gate,
            BrowserGate::Strict,
            "should load the strict rule"
        );
        let serialized = serde_json::to_value(&settings.ec).expect("should serialize");
        assert_eq!(
            serialized.get("browser_gate"),
            Some(&json!("strict")),
            "should serialize a non-default rule"
        );

        let toml = crate_test_settings_str().replace("[ec]\n", "[ec]\nbrowser_gate = \"off\"\n");
        assert!(
            Settings::from_toml(&toml).is_err(),
            "should reject an unknown browser gate rule"
        );
    }

    #[test]
    fn pull_sync_allowed_domains_are_normalized_at_load() {
        let toml = format!(
            r#"{}
            [[ec.partners]]
            name = "Pull partner"
            source_domain = "partner.example.com"
            pull_sync_enabled = true
            pull_sync_url = "https://sync.example.com/pull"
            pull_sync_allowed_domains = [" Sync.Example.COM. "]
            ts_pull_token = "example-pull-token-32-bytes-minimum"
            "#,
            crate_test_settings_str()
        );

        let settings = Settings::from_toml(&toml).expect("should parse settings");

        assert_eq!(
            settings.ec.partners[0].pull_sync_allowed_domains,
            vec!["sync.example.com".to_owned()],
            "should trim, lowercase and drop the trailing dot"
        );
    }

    #[test]
    fn html_finalization_timeout_defaults_and_boundaries() {
        let parsed = Settings::from_toml(&crate_test_settings_str())
            .expect("should parse an omitted terminal timeout");
        assert_eq!(
            parsed.publisher.html_finalization_timeout_ms,
            Publisher::default().html_finalization_timeout_ms,
            "should match TOML omission and the hand-written default"
        );
        assert_eq!(
            Publisher::default().html_finalization_timeout_ms,
            5000,
            "should default the chain budget to five seconds"
        );
        for (milliseconds, invalid) in [
            (0, true),
            (1, false),
            (5000, false),
            (60000, false),
            (60001, true),
        ] {
            let publisher = Publisher {
                html_finalization_timeout_ms: milliseconds,
                ..Publisher::default()
            };
            let errors = publisher
                .validate()
                .expect_err("should reject the other empty publisher fields");
            assert_eq!(
                errors
                    .field_errors()
                    .contains_key("html_finalization_timeout_ms"),
                invalid,
                "should enforce finish timeout boundaries"
            );
        }
    }
    #[test]
    fn default_publisher_omits_async_finish_settings_for_rollback() {
        let serialized = serde_json::to_value(Publisher::default())
            .expect("should serialize default publisher settings");
        for field in ["allow_async_html_finish", "html_finalization_timeout_ms"] {
            assert!(
                serialized.get(field).is_none(),
                "should omit default {field} for older binaries"
            );
        }
    }

    #[test]
    fn enabled_publisher_async_finish_settings_round_trip() {
        let publisher = Publisher {
            allow_async_html_finish: true,
            html_finalization_timeout_ms: 1500,
            ..Publisher::default()
        };
        let serialized =
            serde_json::to_value(&publisher).expect("should serialize enabled EOF settings");
        assert_eq!(
            serialized["allow_async_html_finish"],
            json!(true),
            "should serialize permission"
        );
        assert_eq!(
            serialized["html_finalization_timeout_ms"],
            json!(1500),
            "should serialize custom timeout"
        );
        let restored: Publisher =
            serde_json::from_value(serialized).expect("should restore EOF settings");
        assert!(
            restored.allow_async_html_finish,
            "should preserve permission"
        );
        assert_eq!(
            restored.html_finalization_timeout_ms, 1500,
            "should preserve timeout"
        );
    }

    /// `Ec` denies unknown fields, so a binary built before identity providers
    /// existed must still accept a blob that configures none.
    #[test]
    fn default_identity_settings_are_omitted_for_rollback() {
        let settings =
            Settings::from_toml(&crate_test_settings_str()).expect("should parse test settings");

        let serialized = serde_json::to_value(&settings.ec).expect("should serialize ec settings");

        for field in [
            "identity_budget_ms",
            "identity_after_response_budget_ms",
            "identity_providers",
            "hashed_email",
        ] {
            assert!(
                serialized.get(field).is_none(),
                "should omit default {field} for older binaries: {serialized}"
            );
        }
    }

    #[test]
    fn ec_cookie_lifetime_defaults_preserve_serialized_shape() {
        let settings = Settings::from_toml(&crate_test_settings_str())
            .expect("should parse settings without lifetime fields");
        let serialized = serde_json::to_value(&settings.ec).expect("should serialize EC settings");
        assert!(
            serialized.get("max_age_days").is_none(),
            "should omit default lifetime"
        );
        assert!(
            serialized.get("sliding_refresh").is_none(),
            "should omit disabled refresh"
        );
    }

    #[test]
    fn ec_cookie_lifetime_accepts_bounds_and_refresh() {
        for days in [1, 30, 365, 400] {
            let toml = crate_test_settings_str().replace(
                "[ec]",
                &format!("[ec]\nmax_age_days = {days}\nsliding_refresh = true"),
            );
            let settings = Settings::from_toml(&toml).expect("should accept valid lifetime");
            let serialized =
                serde_json::to_value(settings.ec).expect("should serialize EC settings");
            assert_eq!(
                serialized["sliding_refresh"],
                json!(true),
                "should retain enabled refresh"
            );
            if days != 365 {
                assert_eq!(
                    serialized["max_age_days"],
                    json!(days),
                    "should retain custom lifetime"
                );
            }
        }
    }

    #[test]
    fn ec_cookie_lifetime_rejects_invalid_toml_and_json() {
        for invalid in ["0", "401", "-1", "1.5", "true", "\"30\""] {
            let toml = crate_test_settings_str()
                .replace("[ec]", &format!("[ec]\nmax_age_days = {invalid}"));
            let error = Settings::from_toml(&toml).expect_err("should reject invalid lifetime");
            assert!(
                format!("{error:?}").contains("ec.max_age_days"),
                "should identify lifetime field: {error:?}"
            );
        }
        let settings =
            Settings::from_toml(&crate_test_settings_str()).expect("should parse settings");
        for invalid in [
            json!(0),
            json!(401),
            json!(-1),
            json!(1.5),
            json!(true),
            json!("30"),
            json!(null),
        ] {
            let mut value = serde_json::to_value(&settings).expect("should serialize settings");
            value["ec"]["max_age_days"] = invalid;
            let error =
                Settings::from_json_value(value).expect_err("should reject invalid JSON lifetime");
            assert!(
                format!("{error:?}").contains("ec.max_age_days"),
                "should identify lifetime field: {error:?}"
            );
        }
    }

    #[test]
    fn identity_budgets_are_range_checked() {
        let settings =
            Settings::from_toml(&crate_test_settings_str()).expect("should parse test settings");
        for (page, after_response, invalid) in [
            (1, 1, false),
            (1000, 5000, false),
            (0, 2000, true),
            (1001, 2000, true),
            (200, 0, true),
            (200, 5001, true),
        ] {
            let ec = Ec {
                identity_budget_ms: page,
                identity_after_response_budget_ms: after_response,
                ..settings.ec.clone()
            };

            assert_eq!(
                ec.validate().is_err(),
                invalid,
                "should enforce identity budget bounds for {page} and {after_response}"
            );
        }
    }

    #[test]
    fn hashed_email_source_is_parsed_and_checked() {
        let settings =
            Settings::from_toml(&crate_test_settings_str()).expect("should parse test settings");
        let source: HashedEmailSource =
            toml::from_str("endpoint = \"https://www.example.com/api/user/status\"")
                .expect("should parse the hashed email source");

        assert_eq!(
            source.timeout_ms,
            HashedEmailSource::default_timeout_ms(),
            "should default the timeout"
        );
        for (endpoint, timeout_ms, invalid) in [
            ("https://www.example.com/api/user/status", 300, false),
            ("https://www.example.com/api/user/status", 1000, false),
            ("https://www.example.com/api/user/status", 0, true),
            ("https://www.example.com/api/user/status", 1001, true),
            ("http://www.example.com/api/user/status", 300, true),
            ("not a url", 300, true),
        ] {
            let ec = Ec {
                hashed_email: Some(HashedEmailSource {
                    endpoint: endpoint.to_owned(),
                    timeout_ms,
                    method: HashedEmailMethod::Get,
                    body: None,
                    headers: BTreeMap::new(),
                }),
                ..settings.ec.clone()
            };

            assert_eq!(
                ec.validate().is_err(),
                invalid,
                "should check {endpoint} with {timeout_ms} ms"
            );
        }
    }

    #[test]
    fn hashed_email_request_parts_are_parsed_and_checked() {
        let settings =
            Settings::from_toml(&crate_test_settings_str()).expect("should parse test settings");
        let source: HashedEmailSource = toml::from_str(
            r#"
            endpoint = "https://www.example.com/api/user/profile"
            method = "POST"
            body = "{}"
            [headers]
            x-session = { cookie = "session" }
            x-requested-with = "XMLHttpRequest"
            "#,
        )
        .expect("should parse a POST status call");

        assert_eq!(source.method, HashedEmailMethod::Post, "should read POST");
        assert_eq!(source.body.as_deref(), Some("{}"), "should read the body");
        assert_eq!(
            source.headers.get("x-session"),
            Some(&HashedEmailHeader::Cookie {
                cookie: "session".to_owned()
            }),
            "should read a header taken from a cookie"
        );
        assert_eq!(
            source.headers.get("x-requested-with"),
            Some(&HashedEmailHeader::Value("XMLHttpRequest".to_owned())),
            "should read a fixed header"
        );
        let default: HashedEmailSource =
            toml::from_str("endpoint = \"https://www.example.com/api/user/status\"")
                .expect("should parse a GET status call");
        assert_eq!(
            default.method,
            HashedEmailMethod::Get,
            "should default to GET"
        );

        let header =
            |name: &str, value: HashedEmailHeader| BTreeMap::from([(name.to_owned(), value)]);
        let fixed = |value: &str| HashedEmailHeader::Value(value.to_owned());
        for (method, body, headers, invalid, case) in [
            (
                HashedEmailMethod::Post,
                Some("{}"),
                BTreeMap::new(),
                false,
                "POST with a body",
            ),
            (
                HashedEmailMethod::Get,
                Some("{}"),
                BTreeMap::new(),
                true,
                "GET with a body",
            ),
            (
                HashedEmailMethod::Get,
                None,
                header("x-ok", fixed("1")),
                false,
                "a fixed header",
            ),
            (
                HashedEmailMethod::Get,
                None,
                header("Cookie", fixed("a=1")),
                true,
                "Cookie",
            ),
            (
                HashedEmailMethod::Get,
                None,
                header("host", fixed("example.com")),
                true,
                "Host",
            ),
            (
                HashedEmailMethod::Get,
                None,
                header("bad name", fixed("1")),
                true,
                "an invalid name",
            ),
            (
                HashedEmailMethod::Get,
                None,
                header("x-ok", fixed("a\nb")),
                true,
                "an invalid value",
            ),
            (
                HashedEmailMethod::Get,
                None,
                header(
                    "x-ok",
                    HashedEmailHeader::Cookie {
                        cookie: " ".to_owned(),
                    },
                ),
                true,
                "an empty cookie name",
            ),
        ] {
            let ec = Ec {
                hashed_email: Some(HashedEmailSource {
                    endpoint: "https://www.example.com/api/user/status".to_owned(),
                    timeout_ms: 100,
                    method,
                    body: body.map(str::to_owned),
                    headers,
                }),
                ..settings.ec.clone()
            };

            assert_eq!(ec.validate().is_err(), invalid, "should check {case}");
        }
    }

    /// `DebugConfig` denies unknown fields, so a binary built before
    /// `sandbox_metrics_enabled` existed must still accept a default blob.
    /// That only holds while the flag is skipped during serialization.
    #[test]
    fn default_debug_config_omits_sandbox_metrics_for_rollback() {
        let serialized =
            serde_json::to_value(DebugConfig::default()).expect("should serialize debug config");

        assert!(
            serialized.get("sandbox_metrics_enabled").is_none(),
            "a default blob must not carry the field, or an older binary rejects it: {serialized}"
        );
    }

    #[test]
    fn default_partner_omits_mirror_enabled_for_rollback() {
        let partner: EcPartner = serde_json::from_value(json!({
            "name": "ids",
            "source_domain": "ids.example.com",
        }))
        .expect("should deserialize partner");

        let serialized = serde_json::to_value(&partner).expect("should serialize partner");

        assert!(
            serialized.get("mirror_enabled").is_none(),
            "a default partner must not carry the field, or an older binary rejects it: {serialized}"
        );
    }

    #[test]
    fn partner_uid_lifetime_accepts_bounds_and_is_omitted_when_unset() {
        let base = "name = \"ids\"\nsource_domain = \"ids.example.com\"";
        let unset: EcPartner = toml::from_str(base).expect("should parse a partner without it");
        assert!(
            unset.uid_lifetime_days.is_none(),
            "should default to no configured lifetime"
        );
        assert!(
            serde_json::to_value(&unset)
                .expect("should serialize partner")
                .get("uid_lifetime_days")
                .is_none(),
            "should omit an unset lifetime"
        );
        for days in [1_u16, 30, 365] {
            let partner: EcPartner = toml::from_str(&format!("{base}\nuid_lifetime_days = {days}"))
                .expect("should accept a lifetime within bounds");
            assert_eq!(
                partner.uid_lifetime_days.map(UidLifetimeDays::as_duration),
                Some(Duration::from_secs(u64::from(days) * 24 * 60 * 60)),
                "should keep the configured lifetime"
            );
            assert_eq!(
                serde_json::to_value(&partner).expect("should serialize partner")["uid_lifetime_days"],
                json!(days),
                "should serialize the configured lifetime"
            );
        }
    }

    #[test]
    fn partner_uid_lifetime_rejects_values_outside_one_to_365() {
        let base = "name = \"ids\"\nsource_domain = \"ids.example.com\"";
        for invalid in ["0", "366", "-1", "1.5", "true", "\"30\""] {
            let error =
                toml::from_str::<EcPartner>(&format!("{base}\nuid_lifetime_days = {invalid}"))
                    .expect_err("should reject an invalid lifetime");
            assert!(
                error.to_string().contains("uid_lifetime_days"),
                "should identify the lifetime field for {invalid}: {error}"
            );
        }
    }

    #[test]
    fn enabled_mirror_serializes_and_round_trips() {
        let partner: EcPartner = serde_json::from_value(json!({
            "name": "ids",
            "source_domain": "ids.example.com",
            "mirror_enabled": true,
        }))
        .expect("should deserialize partner");

        let serialized = serde_json::to_value(&partner).expect("should serialize partner");
        let restored: EcPartner =
            serde_json::from_value(serialized).expect("should deserialize serialized partner");

        assert!(
            restored.mirror_enabled,
            "an enabled mirror must survive a round trip"
        );
    }

    #[test]
    fn enabled_sandbox_metrics_serializes_and_round_trips() {
        let config = DebugConfig {
            sandbox_metrics_enabled: true,
            ..DebugConfig::default()
        };

        let serialized = serde_json::to_value(&config).expect("should serialize debug config");
        assert_eq!(
            serialized.get("sandbox_metrics_enabled"),
            Some(&json!(true)),
            "an enabled flag must be written so the setting survives a round trip"
        );

        let restored: DebugConfig =
            serde_json::from_value(serialized).expect("should deserialize debug config");
        assert!(
            restored.sandbox_metrics_enabled,
            "the flag should survive a round trip"
        );
    }

    #[test]
    fn debug_config_accepts_a_blob_without_the_sandbox_field() {
        let restored: DebugConfig = serde_json::from_value(json!({"ja4_endpoint_enabled": true}))
            .expect("should deserialize a blob written before the field existed");

        assert!(
            restored.ja4_endpoint_enabled,
            "existing fields should still load"
        );
        assert!(
            !restored.sandbox_metrics_enabled,
            "an absent flag should default to off"
        );
    }

    fn trusted_forwarder_json(auth_header: &str, shared_secret: &str) -> JsonValue {
        let settings =
            Settings::from_toml(&crate_test_settings_str()).expect("should parse test settings");
        let mut value = serde_json::to_value(settings).expect("should serialize test settings");
        value["trusted_forwarder"] = json!({
            "auth_header": auth_header,
            "shared_secret": shared_secret,
        });
        value
    }

    #[test]
    fn trusted_forwarder_accepts_valid_configuration_and_redacts_debug_output() {
        let secret = "fictional-shared-secret-01234567";
        let settings =
            Settings::from_json_value(trusted_forwarder_json("x-ts-forwarder-auth", secret))
                .expect("should accept trusted forwarder configuration");
        let config = settings
            .trusted_forwarder
            .as_ref()
            .expect("should retain the forwarder configuration");
        assert!(
            config.authenticates(secret),
            "should authenticate the exact shared secret"
        );
        for candidate in [
            secret.to_uppercase(),
            format!(" {secret}"),
            format!("{secret} "),
            secret[..secret.len() - 1].to_owned(),
            format!("{secret}extra"),
            String::new(),
        ] {
            assert!(
                !config.authenticates(&candidate),
                "should reject altered authentication values"
            );
        }
        let debug = format!("{settings:?}");
        assert!(
            !debug.contains(secret),
            "should redact the forwarder shared secret"
        );
        let value = serde_json::to_value(settings).expect("should serialize configured settings");
        assert_eq!(
            value["trusted_forwarder"]["auth_header"], "x-ts-forwarder-auth",
            "should retain the configured authentication header"
        );
    }

    #[test]
    fn trusted_forwarder_rejects_invalid_shared_secrets_without_exposing_them() {
        for secret in [
            "fictional-shared-secret-0123456",
            "fictional-secret-with space-012345",
            "fictional-secret-withé-0123456789",
            "fictional-secret-with\t-0123456789",
            "fictional-secret-with\u{007f}-0123456789",
        ] {
            let error =
                Settings::from_json_value(trusted_forwarder_json("x-ts-forwarder-auth", secret))
                    .expect_err("should reject an invalid forwarder shared secret");
            let message = format!("{error:?}");
            assert!(
                message.contains("trusted_forwarder_shared_secret"),
                "should identify shared-secret validation: {message}"
            );
            assert!(
                !message.contains(secret),
                "should not expose the shared secret: {message}"
            );
        }
    }

    #[test]
    fn trusted_forwarder_rejects_placeholder_shared_secret() {
        let settings = Settings::from_json_value(trusted_forwarder_json(
            "x-ts-forwarder-auth",
            "REPLACE-WITH-A-RANDOM-SHARED-SECRET",
        ))
        .expect("should parse the placeholder before rejecting insecure defaults");
        let error = settings
            .reject_placeholder_secrets()
            .expect_err("should reject a forwarder placeholder");
        assert!(
            format!("{error:?}").contains("trusted_forwarder.shared_secret"),
            "should identify the placeholder field"
        );
    }

    #[test]
    fn trusted_forwarder_requires_explicit_fields_and_rejects_unknown_fields() {
        for section in [
            json!({"shared_secret": "fictional-forwarder-secret-0123456789"}),
            json!({"auth_header": "x-ts-forwarder-auth"}),
            json!({"auth_header": "x-ts-forwarder-auth", "shared_secret": "fictional-forwarder-secret-0123456789", "enabled": true}),
        ] {
            let mut value = trusted_forwarder_json(
                "x-ts-forwarder-auth",
                "fictional-forwarder-secret-0123456789",
            );
            value["trusted_forwarder"] = section;
            let _ = Settings::from_json_value(value)
                .expect_err("should reject incomplete or unknown forwarder fields");
        }
    }

    #[test]
    fn trusted_forwarder_rejects_unsafe_authentication_header() {
        for header in [
            "authorization",
            "host",
            "Forwarded",
            "Fastly-SSL",
            "Fastly-Client-IP",
            "",
            "x-invalid header",
            "x-invalid\r\nheader",
        ] {
            let error = Settings::from_json_value(trusted_forwarder_json(
                header,
                "fictional-forwarder-secret-0123456789",
            ))
            .expect_err("should reject unsafe authentication headers");
            assert!(
                format!("{error:?}").contains("trusted_forwarder_auth_header"),
                "should identify authentication-header validation"
            );
        }
    }

    #[test]
    fn trusted_forwarder_rejects_reserved_header_collisions_case_insensitively() {
        for header in [
            "X-Forwarded-Host",
            "X-Forwarded-Proto",
            "X-Forwarded-For",
            "X-TS-Trace-Action",
            "X-TS-DataDome-Bypass",
            "X-TS-Original-Scheme",
            "X-TS-TLS-Protocol",
            "X-TS-TLS-Cipher",
            "X-TS-TLS-Future",
            "X-TS-EC",
            "X-Request-ID",
        ] {
            let error = Settings::from_json_value(trusted_forwarder_json(
                header,
                "fictional-forwarder-secret-0123456789",
            ))
            .expect_err("should reject reserved forwarder authentication headers");
            assert!(
                format!("{error:?}").contains("reserved_trusted_forwarder_auth_header"),
                "should identify the reserved header collision"
            );
        }
    }

    #[test]
    fn trusted_forwarder_rejects_client_ip_header_collisions_case_insensitively() {
        for header in ["X-TS-Client-IP", "X-TS-Client-IP-Auth"] {
            let mut value = trusted_forwarder_json(header, "fictional-forwarder-secret-0123456789");
            value["trusted_client_ip"] = json!({"ip_header": "x-ts-client-ip", "auth_header": "x-ts-client-ip-auth", "shared_secret": "fictional-client-ip-secret-0123456789"});
            let error = Settings::from_json_value(value)
                .expect_err("should reject overlapping trust headers");
            assert!(
                format!("{error:?}").contains("colliding_trusted_forwarder_client_ip_header"),
                "should identify colliding trust headers"
            );
        }
    }

    #[test]
    fn trusted_forwarder_rejects_client_ip_overlap_with_forwarded_metadata() {
        for (ip_header, auth_header) in [
            ("Forwarded", "x-ts-client-ip-auth"),
            ("x-ts-client-ip", "FORWARDED"),
            ("X-Forwarded-Host", "x-ts-client-ip-auth"),
            ("X-Forwarded-Proto", "x-ts-client-ip-auth"),
            ("x-ts-client-ip", "X-Forwarded-Host"),
            ("x-ts-client-ip", "X-Forwarded-Proto"),
        ] {
            let mut value = trusted_forwarder_json(
                "x-ts-forwarder-auth",
                "fictional-forwarder-secret-0123456789",
            );
            value["trusted_client_ip"] = json!({"ip_header": ip_header, "auth_header": auth_header, "shared_secret": "fictional-client-ip-secret-0123456789"});
            let error = Settings::from_json_value(value)
                .expect_err("should reject client IP headers that overlap forwarded metadata");
            assert!(
                format!("{error:?}").contains("colliding_trusted_client_ip_forwarded_header"),
                "should identify forwarded metadata collisions"
            );
        }
    }

    #[test]
    fn trusted_forwarder_allows_distinct_client_ip_configuration() {
        let mut value = trusted_forwarder_json(
            "x-ts-forwarder-auth",
            "fictional-forwarder-secret-0123456789",
        );
        value["trusted_client_ip"] = json!({"ip_header": "fastly-client-ip", "auth_header": "x-ts-client-ip-auth", "shared_secret": "fictional-client-ip-secret-0123456789"});
        Settings::from_json_value(value)
            .expect("should accept distinct forwarder and client IP trust headers");
    }

    #[test]
    fn trusted_forwarder_is_omitted_when_unconfigured() {
        let settings =
            Settings::from_toml(&crate_test_settings_str()).expect("should parse settings");
        let value = serde_json::to_value(settings).expect("should serialize settings");
        assert!(
            value.get("trusted_forwarder").is_none(),
            "should omit an unconfigured forwarder"
        );
        serde_json::from_value::<BaseRevisionSettings>(value)
            .expect("should preserve backward compatibility without forwarder configuration");
    }
    /// Parses `extra` appended to the shared test fixture TOML, mirroring the
    /// `format!("{}\n...", crate_test_settings_str())` pattern used throughout
    /// this module's other tests.
    fn settings_from_toml_with(extra: &str) -> Result<Settings, Report<TrustedServerError>> {
        let toml = format!("{}\n{extra}", crate_test_settings_str());
        Settings::from_toml(&toml)
    }

    fn trusted_client_ip_toml(ip_header: &str, auth_header: &str, shared_secret: &str) -> String {
        format!(
            "{}\n[trusted_client_ip]\nip_header = \"{ip_header}\"\nauth_header = \"{auth_header}\"\nshared_secret = \"{shared_secret}\"\n",
            crate_test_settings_str()
        )
    }

    #[test]
    fn trusted_client_ip_is_absent_by_default() {
        let settings = Settings::from_toml(&crate_test_settings_str())
            .expect("should parse settings without trusted client IP configuration");

        assert!(
            settings.trusted_client_ip.is_none(),
            "should leave trusted client IP configuration disabled by default"
        );
    }

    /// Mirrors the `Settings` schema of the revision that predates
    /// `trusted_client_ip`: every key that revision knew, and
    /// `deny_unknown_fields` so an extra key fails deserialization exactly as an
    /// older binary would reject a pushed config blob.
    // The fields exist to model the accepted key set, never to be read.
    #[allow(dead_code)]
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct BaseRevisionSettings {
        #[serde(default)]
        publisher: serde::de::IgnoredAny,
        #[serde(default)]
        tester_cookie: serde::de::IgnoredAny,
        #[serde(default)]
        ec: serde::de::IgnoredAny,
        #[serde(default)]
        integrations: serde::de::IgnoredAny,
        #[serde(default)]
        handlers: serde::de::IgnoredAny,
        #[serde(default)]
        response_headers: serde::de::IgnoredAny,
        #[serde(default)]
        request_signing: serde::de::IgnoredAny,
        #[serde(default)]
        rewrite: serde::de::IgnoredAny,
        #[serde(default)]
        auction: serde::de::IgnoredAny,
        #[serde(default)]
        consent: serde::de::IgnoredAny,
        #[serde(default)]
        cache: serde::de::IgnoredAny,
        #[serde(default)]
        proxy: serde::de::IgnoredAny,
        #[serde(default)]
        creative_opportunities: serde::de::IgnoredAny,
        #[serde(default)]
        image_optimizer: serde::de::IgnoredAny,
        #[serde(default)]
        tinybird: serde::de::IgnoredAny,
        #[serde(default)]
        debug: serde::de::IgnoredAny,
    }

    #[test]
    fn trusted_client_ip_is_omitted_from_serialized_config_when_unset() {
        // `ts config push` serializes `Settings` verbatim. Emitting the key —
        // even as `null` — makes a `deny_unknown_fields` binary from the base
        // revision reject the blob during rollout or rollback.
        let settings = Settings::from_toml(&crate_test_settings_str())
            .expect("should parse settings without trusted client IP configuration");

        let value = serde_json::to_value(&settings).expect("should serialize settings");

        assert!(
            value.get("trusted_client_ip").is_none(),
            "unset trusted_client_ip should not be serialized, got {value}"
        );
    }

    #[test]
    fn serialized_default_config_stays_readable_by_the_base_revision_schema() {
        let settings = Settings::from_toml(&crate_test_settings_str())
            .expect("should parse settings without trusted client IP configuration");

        let value = serde_json::to_value(&settings).expect("should serialize settings");

        serde_json::from_value::<BaseRevisionSettings>(value)
            .expect("base revision schema should accept a config blob with no trusted client IP");
    }

    #[test]
    fn trusted_client_ip_parses_and_redacts_shared_secret_in_debug_output() {
        let settings = Settings::from_toml(&trusted_client_ip_toml(
            "fastly-client-ip",
            "x-trusted-client-auth",
            "fictional-shared-secret-0123456789",
        ))
        .expect("should parse valid trusted client IP configuration");
        let config = settings
            .trusted_client_ip
            .expect("should retain trusted client IP configuration");

        assert_eq!(config.ip_header, "fastly-client-ip");
        assert_eq!(config.auth_header, "x-trusted-client-auth");
        let debug = format!("{config:?}");
        assert!(
            debug.contains("[REDACTED]"),
            "should redact trusted client IP shared secret in debug output"
        );
        assert!(
            !debug.contains("fictional-shared-secret-0123456789"),
            "should not expose trusted client IP shared secret in debug output"
        );
    }

    // One distinctive canary per `Redacted<String>` field reachable from
    // `Settings`'s derived `Debug` impl. This is a regression guard over the
    // field list below, not a completeness guarantee: a new secret field
    // added without the `Redacted` wrapper has no canary here and will pass
    // this test while leaking. Adding the canary is a manual step.
    //
    // Integration configs are deliberately out of scope. They reach
    // `Settings` as opaque JSON under `IntegrationSettings`, whose
    // hand-written `Debug` impl prints only integration IDs, never values.
    //
    // Do not use `..Struct::default()` anywhere in this function. A default
    // spread would let a new secret field be added to `Handler`,
    // `TinybirdSettings`, or any other struct built here without forcing
    // anyone to consider it. The compile break is the prompt; the canary
    // list below is still maintained by hand. List every field explicitly.
    #[test]
    fn settings_debug_output_redacts_every_secret_field() {
        const CANARY_PROXY_SECRET: &str = "CANARY-PROXY-SECRET-0123456789";
        const CANARY_EC_PASSPHRASE: &str = "CANARY-EC-PASSPHRASE-0123456789";
        const CANARY_HANDLER_USERNAME: &str = "CANARY-HANDLER-USERNAME-0123456789";
        const CANARY_HANDLER_PASSWORD: &str = "CANARY-HANDLER-PASSWORD-0123456789";
        const CANARY_EC_PARTNER_API_TOKEN: &str = "CANARY-EC-PARTNER-API-TOKEN-0123456789";
        const CANARY_EC_PARTNER_TS_PULL_TOKEN: &str = "CANARY-EC-PARTNER-TS-PULL-TOKEN-0123456789";
        const CANARY_TRUSTED_CLIENT_IP_SHARED_SECRET: &str =
            "CANARY-TRUSTED-CLIENT-IP-SHARED-SECRET-0123456789";
        const CANARY_TRUSTED_FORWARDER_SHARED_SECRET: &str =
            "CANARY-TRUSTED-FORWARDER-SHARED-SECRET-0123456789";
        const CANARY_S3_ACCESS_KEY_ID: &str = "CANARY-S3-ACCESS-KEY-ID-0123456789";
        const CANARY_S3_SECRET_ACCESS_KEY: &str = "CANARY-S3-SECRET-ACCESS-KEY-0123456789";
        const CANARY_S3_SESSION_TOKEN: &str = "CANARY-S3-SESSION-TOKEN-0123456789";
        const CANARY_TINYBIRD_AUCTION_TOKEN: &str = "CANARY-TINYBIRD-AUCTION-TOKEN-0123456789";
        const CANARY_TINYBIRD_ACCESS_TOKEN: &str = "CANARY-TINYBIRD-ACCESS-TOKEN-0123456789";
        const CANARY_DATADOME_SERVER_SIDE_KEY: &str = "CANARY-DATADOME-SERVER-SIDE-KEY-0123456789";

        let mut settings = create_test_settings();

        settings.publisher.proxy_secret = Redacted::new(CANARY_PROXY_SECRET.to_string());
        settings.ec.passphrase = Redacted::new(CANARY_EC_PASSPHRASE.to_string());

        settings.handlers = vec![Handler {
            path: "^/secure".to_string(),
            username: Redacted::new(CANARY_HANDLER_USERNAME.to_string()),
            password: Redacted::new(CANARY_HANDLER_PASSWORD.to_string()),
            regex: OnceLock::new(),
        }];

        settings.ec.partners = vec![EcPartner {
            name: "canary-partner".to_string(),
            source_domain: "canary-partner.example".to_string(),
            openrtb_atype: EcPartner::default_openrtb_atype(),
            bidstream_enabled: false,
            mirror_enabled: false,
            uid_lifetime_days: None,
            api_token: Some(Redacted::new(CANARY_EC_PARTNER_API_TOKEN.to_string())),
            batch_rate_limit: EcPartner::default_batch_rate_limit(),
            pull_sync_enabled: false,
            pull_sync_url: None,
            pull_sync_allowed_domains: Vec::new(),
            pull_sync_ttl_sec: EcPartner::default_pull_sync_ttl_sec(),
            pull_sync_rate_limit: EcPartner::default_pull_sync_rate_limit(),
            ts_pull_token: Some(Redacted::new(CANARY_EC_PARTNER_TS_PULL_TOKEN.to_string())),
        }];

        settings.trusted_client_ip = Some(TrustedClientIpConfig {
            ip_header: "fastly-client-ip".to_string(),
            auth_header: "x-trusted-client-auth".to_string(),
            shared_secret: Redacted::new(CANARY_TRUSTED_CLIENT_IP_SHARED_SECRET.to_string()),
        });
        settings.trusted_forwarder = Some(TrustedForwarderConfig {
            auth_header: "x-ts-forwarder-auth".to_owned(),
            shared_secret: Redacted::new(CANARY_TRUSTED_FORWARDER_SHARED_SECRET.to_string()),
        });

        let mut asset_route = ProxyAssetRoute::new("/s3-assets/", "https://s3.canary.example");
        asset_route.auth = Some(AssetOriginAuth::S3SigV4(S3SigV4AuthConfig {
            region: "us-east-1".to_string(),
            secret_store: None,
            access_key_id: Redacted::new(CANARY_S3_ACCESS_KEY_ID.to_string()),
            secret_access_key: Redacted::new(CANARY_S3_SECRET_ACCESS_KEY.to_string()),
            session_token: Some(Redacted::new(CANARY_S3_SESSION_TOKEN.to_string())),
            origin_query: None,
        }));
        settings.proxy.asset_routes = vec![asset_route];

        settings.tinybird = TinybirdSettings {
            auction_token_secret: Some(Redacted::new(CANARY_TINYBIRD_AUCTION_TOKEN.to_string())),
            access_token_secret: Some(Redacted::new(CANARY_TINYBIRD_ACCESS_TOKEN.to_string())),
            enabled: false,
            auction_enabled: true,
            api_host: String::new(),
            secret_store: None,
            auction_dataset: String::new(),
            access_enabled: false,
            access_dataset: String::new(),
            access_sample_rate: 0.0f64,
            max_body_bytes: 0,
        };

        // `IntegrationSettings` stores integration configs as opaque JSON and
        // relies on a hand-written `Debug` impl to suppress their values. That
        // impl is the only thing keeping resolved DataDome credentials out of
        // this output, so pin it here.
        settings
            .integrations
            .insert_config(
                "datadome",
                &json!({
                    "enabled": true,
                    "server_side_key_secret_name": CANARY_DATADOME_SERVER_SIDE_KEY,
                }),
            )
            .expect("should insert datadome integration config");

        let debug = format!("{settings:?}");

        assert!(
            debug.contains("[REDACTED]"),
            "should redact secret fields in Settings debug output"
        );
        assert!(
            debug.contains("^/secure"),
            "should leave non-secret handler path visible in debug output"
        );

        let canaries = [
            ("publisher.proxy_secret", CANARY_PROXY_SECRET),
            ("ec.passphrase", CANARY_EC_PASSPHRASE),
            ("handlers[].username", CANARY_HANDLER_USERNAME),
            ("handlers[].password", CANARY_HANDLER_PASSWORD),
            ("ec.partners[].api_token", CANARY_EC_PARTNER_API_TOKEN),
            (
                "ec.partners[].ts_pull_token",
                CANARY_EC_PARTNER_TS_PULL_TOKEN,
            ),
            (
                "trusted_client_ip.shared_secret",
                CANARY_TRUSTED_CLIENT_IP_SHARED_SECRET,
            ),
            (
                "trusted_forwarder.shared_secret",
                CANARY_TRUSTED_FORWARDER_SHARED_SECRET,
            ),
            (
                "proxy.asset_routes[].auth.access_key_id",
                CANARY_S3_ACCESS_KEY_ID,
            ),
            (
                "proxy.asset_routes[].auth.secret_access_key",
                CANARY_S3_SECRET_ACCESS_KEY,
            ),
            (
                "proxy.asset_routes[].auth.session_token",
                CANARY_S3_SESSION_TOKEN,
            ),
            (
                "tinybird.auction_token_secret",
                CANARY_TINYBIRD_AUCTION_TOKEN,
            ),
            ("tinybird.access_token_secret", CANARY_TINYBIRD_ACCESS_TOKEN),
            (
                "integrations.datadome.server_side_key_secret_name",
                CANARY_DATADOME_SERVER_SIDE_KEY,
            ),
        ];

        for (field, canary) in canaries {
            assert!(
                !debug.contains(canary),
                "should redact {field} in Settings debug output"
            );
        }
    }

    #[test]
    fn trusted_client_ip_accepts_x_prefixed_ip_header() {
        let settings = Settings::from_toml(&trusted_client_ip_toml(
            "x-trusted-client-ip",
            "x-trusted-client-auth",
            "fictional-shared-secret-0123456789",
        ))
        .expect("should accept an x-prefixed trusted client IP header");
        let config = settings
            .trusted_client_ip
            .expect("should retain trusted client IP configuration");

        assert_eq!(
            config.ip_header, "x-trusted-client-ip",
            "should retain the x-prefixed trusted client IP header"
        );
    }

    #[test]
    fn trusted_client_ip_authentication_requires_an_exact_match() {
        let settings = Settings::from_toml(&trusted_client_ip_toml(
            "fastly-client-ip",
            "x-trusted-client-auth",
            "fictional-shared-secret-0123456789",
        ))
        .expect("should parse valid trusted client IP configuration");
        let config = settings
            .trusted_client_ip
            .expect("should retain trusted client IP configuration");

        assert!(
            config.authenticates("fictional-shared-secret-0123456789"),
            "should authenticate an exact shared secret match"
        );
        assert!(
            !config.authenticates("fictional-wrong-secret"),
            "should reject a different shared secret"
        );
        assert!(
            !config.authenticates(" fictional-shared-secret-0123456789"),
            "should reject a leading-whitespace shared secret"
        );
        assert!(
            !config.authenticates("fictional-shared-secret-0123456789 "),
            "should reject a trailing-whitespace shared secret"
        );
    }

    #[test]
    fn trusted_client_ip_rejects_identical_header_names() {
        for (ip_header, auth_header) in [
            ("x-trusted-client", "x-trusted-client"),
            ("X-Trusted-Client", "x-trusted-client"),
        ] {
            let error = Settings::from_toml(&trusted_client_ip_toml(
                ip_header,
                auth_header,
                "fictional-shared-secret-0123456789",
            ))
            .expect_err("should reject identical trusted client IP header names");

            assert!(
                format!("{error:?}").contains("identical_trusted_client_ip_headers"),
                "should identify duplicate trusted client IP header names"
            );
        }
    }

    #[test]
    fn trusted_client_ip_rejects_unsafe_header_names() {
        for (ip_header, auth_header, expected_code) in [
            (
                "host",
                "x-trusted-client-auth",
                "unsafe_trusted_client_ip_header",
            ),
            (
                "fastly-client-ip",
                "authorization",
                "unsafe_trusted_client_ip_auth_header",
            ),
        ] {
            let error = Settings::from_toml(&trusted_client_ip_toml(
                ip_header,
                auth_header,
                "fictional-shared-secret-0123456789",
            ))
            .expect_err("should reject unsafe trusted client IP header names");
            let message = format!("{error:?}");

            assert!(
                message.contains(expected_code),
                "should identify unsafe trusted client IP header names"
            );
            assert!(
                !message.contains("fictional-shared-secret-0123456789"),
                "should not include the shared secret in validation errors"
            );
        }
    }

    #[test]
    fn trusted_client_ip_rejects_reserved_internal_headers() {
        for (ip_header, auth_header) in [
            ("x-ts-tls-protocol", "x-trusted-client-auth"),
            ("x-ts-tls-cipher", "x-trusted-client-auth"),
            ("fastly-client-ip", "x-ts-tls-protocol"),
            ("fastly-client-ip", "x-ts-tls-cipher"),
            ("x-forwarded-for", "x-trusted-client-auth"),
            ("x-geo-info-available", "x-trusted-client-auth"),
            ("fastly-client-ip", "x-ts-ec"),
        ] {
            let error = Settings::from_toml(&trusted_client_ip_toml(
                ip_header,
                auth_header,
                "fictional-shared-secret-0123456789",
            ))
            .expect_err("should reject reserved internal headers");

            assert!(
                format!("{error:?}").contains("reserved_trusted_client_ip_header"),
                "should identify reserved internal headers"
            );
        }
    }

    #[test]
    fn trusted_client_ip_rejects_empty_secret_malformed_names_and_incomplete_sections() {
        let empty_secret = Settings::from_toml(&trusted_client_ip_toml(
            "fastly-client-ip",
            "x-trusted-client-auth",
            "",
        ));
        assert!(
            empty_secret.is_err(),
            "should reject an empty trusted client IP shared secret"
        );

        for (ip_header, auth_header, expected_code) in [
            (
                "invalid header",
                "x-trusted-client-auth",
                "invalid_trusted_client_ip_header",
            ),
            (
                "fastly-client-ip",
                "invalid header",
                "invalid_trusted_client_ip_auth_header",
            ),
        ] {
            let error = Settings::from_toml(&trusted_client_ip_toml(
                ip_header,
                auth_header,
                "fictional-shared-secret-0123456789",
            ))
            .expect_err("should reject malformed trusted client IP header names");
            assert!(
                format!("{error:?}").contains(expected_code),
                "should identify malformed trusted client IP header names"
            );
        }

        for section in [
            "[trusted_client_ip]\nauth_header = \"x-trusted-client-auth\"\nshared_secret = \"fictional-shared-secret-0123456789\"",
            "[trusted_client_ip]\nip_header = \"fastly-client-ip\"\nshared_secret = \"fictional-shared-secret-0123456789\"",
            "[trusted_client_ip]\nip_header = \"fastly-client-ip\"\nauth_header = \"x-trusted-client-auth\"",
            "[trusted_client_ip]\nip_header = \"fastly-client-ip\"\nauth_header = \"x-trusted-client-auth\"\nshared_secret = \"fictional-shared-secret-0123456789\"\nunknown_field = true",
        ] {
            let result =
                Settings::from_toml(&format!("{}\n{section}\n", crate_test_settings_str()));
            assert!(
                result.is_err(),
                "should reject incomplete or unknown trusted client IP configuration"
            );
        }
    }

    #[test]
    fn trusted_client_ip_rejects_control_byte_auth_header_without_exposing_secret() {
        let mut settings = serde_json::to_value(
            Settings::from_toml(&crate_test_settings_str())
                .expect("should parse base settings for JSON validation"),
        )
        .expect("should serialize base settings for JSON validation");
        settings["trusted_client_ip"] = json!({
            "ip_header": "fastly-client-ip",
            "auth_header": "x-trusted\u{0000}client-auth",
            "shared_secret": "fictional-control-byte-secret-0123",
        });

        let error = Settings::from_json_value(settings)
            .expect_err("should reject a control byte in the trusted client IP auth header");
        let message = format!("{error:?}");

        assert!(
            message.contains("invalid_trusted_client_ip_auth_header"),
            "should identify the malformed trusted client IP auth header"
        );
        assert!(
            !message.contains("fictional-control-byte-secret-0123"),
            "should not expose the trusted client IP shared secret in validation errors"
        );
    }

    #[test]
    fn trusted_client_ip_rejects_a_31_byte_shared_secret_without_exposing_it() {
        let shared_secret = "1234567890123456789012345678901";
        let error = Settings::from_toml(&trusted_client_ip_toml(
            "fastly-client-ip",
            "x-trusted-client-auth",
            shared_secret,
        ))
        .expect_err("should reject a shared secret below the minimum length");
        let message = format!("{error:?}");

        assert!(
            message.contains("short_trusted_client_ip_shared_secret"),
            "should identify the undersized trusted client IP shared secret"
        );
        assert!(
            !message.contains(shared_secret),
            "should not expose the undersized trusted client IP shared secret"
        );
    }

    #[test]
    fn trusted_client_ip_accepts_an_exactly_32_byte_ascii_graphic_shared_secret() {
        let shared_secret = "0123456789abcdef0123456789ABCDEF";
        let settings = Settings::from_toml(&trusted_client_ip_toml(
            "fastly-client-ip",
            "x-trusted-client-auth",
            shared_secret,
        ))
        .expect("should accept an exactly 32-byte ASCII graphic shared secret");
        let config = settings
            .trusted_client_ip
            .expect("should retain trusted client IP configuration");

        assert_eq!(
            config.shared_secret.expose(),
            shared_secret,
            "should retain the accepted shared secret"
        );
    }

    #[test]
    fn trusted_client_ip_rejects_a_non_ascii_shared_secret_without_exposing_it() {
        let shared_secret = "ascii-graphic-secret-0123456789é";
        let error = Settings::from_toml(&trusted_client_ip_toml(
            "fastly-client-ip",
            "x-trusted-client-auth",
            shared_secret,
        ))
        .expect_err("should reject a non-ASCII shared secret that exceeds 32 bytes");
        let message = format!("{error:?}");

        assert!(
            message.contains("invalid_trusted_client_ip_shared_secret"),
            "should identify the non-header-safe trusted client IP shared secret"
        );
        assert!(
            !message.contains(shared_secret),
            "should not expose the non-ASCII trusted client IP shared secret"
        );
    }

    #[test]
    fn trusted_client_ip_rejects_a_shared_secret_with_an_embedded_space_without_exposing_it() {
        let shared_secret = "valid-shared-secret-with space-012345";
        let error = Settings::from_toml(&trusted_client_ip_toml(
            "fastly-client-ip",
            "x-trusted-client-auth",
            shared_secret,
        ))
        .expect_err("should reject a shared secret containing an ASCII space");
        let message = format!("{error:?}");

        assert!(
            message.contains("invalid_trusted_client_ip_shared_secret"),
            "should identify the non-header-safe trusted client IP shared secret"
        );
        assert!(
            !message.contains(shared_secret),
            "should not expose the shared secret containing an ASCII space"
        );
    }

    #[test]
    fn trusted_client_ip_rejects_a_shared_secret_with_an_embedded_tab_without_exposing_it() {
        let shared_secret = "valid-shared-secret-with\t-tab-012345";
        let mut settings = serde_json::to_value(
            Settings::from_toml(&crate_test_settings_str())
                .expect("should parse base settings for JSON validation"),
        )
        .expect("should serialize base settings for JSON validation");
        settings["trusted_client_ip"] = json!({
            "ip_header": "fastly-client-ip",
            "auth_header": "x-trusted-client-auth",
            "shared_secret": shared_secret,
        });

        let error = Settings::from_json_value(settings)
            .expect_err("should reject a shared secret containing a horizontal tab");
        let message = format!("{error:?}");

        assert!(
            message.contains("invalid_trusted_client_ip_shared_secret"),
            "should identify the non-header-safe trusted client IP shared secret"
        );
        assert!(
            !message.contains(shared_secret),
            "should not expose the shared secret containing a horizontal tab"
        );
    }

    #[test]
    fn trusted_client_ip_rejects_a_shared_secret_with_del_without_exposing_it() {
        let shared_secret = "valid-shared-secret-with\u{007f}-del-012345";
        let mut settings = serde_json::to_value(
            Settings::from_toml(&crate_test_settings_str())
                .expect("should parse base settings for JSON validation"),
        )
        .expect("should serialize base settings for JSON validation");
        settings["trusted_client_ip"] = json!({
            "ip_header": "fastly-client-ip",
            "auth_header": "x-trusted-client-auth",
            "shared_secret": shared_secret,
        });

        let error = Settings::from_json_value(settings)
            .expect_err("should reject a shared secret containing DEL");
        let message = format!("{error:?}");

        assert!(
            message.contains("invalid_trusted_client_ip_shared_secret"),
            "should identify the non-header-safe trusted client IP shared secret"
        );
        assert!(
            !message.contains(shared_secret),
            "should not expose the shared secret containing DEL"
        );
    }

    #[test]
    fn trusted_client_ip_rejects_a_shared_secret_with_a_control_byte_without_exposing_it() {
        let shared_secret = "valid-shared-secret-with\u{0001}-control-012345";
        let mut settings = serde_json::to_value(
            Settings::from_toml(&crate_test_settings_str())
                .expect("should parse base settings for JSON validation"),
        )
        .expect("should serialize base settings for JSON validation");
        settings["trusted_client_ip"] = json!({
            "ip_header": "fastly-client-ip",
            "auth_header": "x-trusted-client-auth",
            "shared_secret": shared_secret,
        });

        let error = Settings::from_json_value(settings)
            .expect_err("should reject a shared secret containing a control byte");
        let message = format!("{error:?}");

        assert!(
            message.contains("invalid_trusted_client_ip_shared_secret"),
            "should identify the non-header-safe trusted client IP shared secret"
        );
        assert!(
            !message.contains(shared_secret),
            "should not expose the shared secret containing a control byte"
        );
    }

    #[test]
    fn trusted_client_ip_rejects_placeholder_shared_secrets() {
        for placeholder in TrustedClientIpConfig::SHARED_SECRET_PLACEHOLDERS {
            assert!(
                TrustedClientIpConfig::is_placeholder_shared_secret(placeholder),
                "should detect placeholder shared secret '{placeholder}'"
            );
            assert!(
                TrustedClientIpConfig::is_placeholder_shared_secret(&placeholder.to_uppercase()),
                "should detect placeholder shared secret case-insensitively"
            );

            let settings = Settings::from_toml(&trusted_client_ip_toml(
                "fastly-client-ip",
                "x-trusted-client-auth",
                placeholder,
            ))
            .expect("should parse a placeholder trusted client IP shared secret");
            let error = settings
                .reject_placeholder_secrets()
                .expect_err("should reject a placeholder trusted client IP shared secret");

            assert!(
                format!("{error:?}").contains("trusted_client_ip.shared_secret"),
                "should name the placeholder trusted client IP shared secret field"
            );
        }
    }

    #[test]
    fn json_settings_rejects_legacy_auction_provider_list_with_migration_guidance() {
        let settings = Settings::from_toml(&crate_test_settings_str())
            .expect("should load the test settings fixture");
        let mut value = serde_json::to_value(settings)
            .expect("should serialize the test settings fixture to JSON");
        value["auction"]["providers"] = json!(["prebid"]);

        let error = Settings::from_json_value(value)
            .expect_err("should reject the removed auction provider list schema");
        let rendered = format!("{error:?}");
        assert!(
            rendered.contains("auction.providers"),
            "error should identify the removed field, got {rendered}"
        );
        assert!(
            rendered.contains("CHANGELOG.md"),
            "error should direct operators to the migration guidance, got {rendered}"
        );
    }

    #[test]
    fn toml_settings_reject_legacy_auction_provider_list_with_migration_guidance() {
        let toml = format!(
            "{}\n[auction]\nproviders = [\"prebid\"]\n",
            crate_test_settings_str()
        );

        let error = Settings::from_toml(&toml)
            .expect_err("should reject the removed auction provider list schema");
        let rendered = format!("{error:?}");
        assert!(
            rendered.contains("auction.providers"),
            "error should identify the removed field, got {rendered}"
        );
        assert!(
            rendered.contains("CHANGELOG.md"),
            "error should direct operators to the migration guidance, got {rendered}"
        );
    }

    #[test]
    fn auction_debug_comment_options_default_matches_serde_defaults() {
        let opts = AuctionDebugCommentOptions::default();
        assert!(opts.include_provider_responses, "should default to true");
        assert!(opts.include_mediator_response, "should default to true");
        assert!(opts.include_bids, "should default to true");
        assert_eq!(
            opts.metadata_keys,
            vec![
                "error_type".to_string(),
                "http_status".to_string(),
                "message".to_string(),
            ],
            "should default to only schema-validated response metadata"
        );
        assert_eq!(
            opts.verbosity,
            AuctionDebugCommentVerbosity::Redacted,
            "should default to Redacted"
        );
        assert_eq!(
            opts.format,
            AuctionDebugCommentFormat::Compact,
            "should default to compact output"
        );
    }

    #[test]
    fn auction_debug_comment_options_normalize_trims_and_drops_empty_keys() {
        let mut opts = AuctionDebugCommentOptions {
            metadata_keys: vec![
                " http_status ".to_string(),
                "".to_string(),
                "debug".to_string(),
            ],
            ..AuctionDebugCommentOptions::default()
        };
        opts.normalize();
        assert_eq!(
            opts.metadata_keys,
            vec!["http_status".to_string(), "debug".to_string()]
        );
    }

    #[test]
    fn auction_debug_comment_options_deserializes_upstream_verbosity() {
        let options: AuctionDebugCommentOptions = toml::from_str(r#"verbosity = "upstream""#)
            .expect("should deserialize upstream verbosity");
        assert_eq!(options.verbosity, AuctionDebugCommentVerbosity::Upstream);
    }

    #[test]
    fn auction_debug_comment_options_deserializes_pretty_format() {
        let options: AuctionDebugCommentOptions =
            toml::from_str(r#"format = "pretty""#).expect("should deserialize pretty format");
        assert_eq!(options.format, AuctionDebugCommentFormat::Pretty);
    }

    #[test]
    fn auction_debug_comment_options_bad_format_fails_config_load() {
        let result: Result<AuctionDebugCommentOptions, _> =
            toml::from_str(r#"format = "expanded""#);
        assert!(
            result.is_err(),
            "unrecognized format must fail to deserialize, not silently fall back"
        );
    }

    #[test]
    fn bad_verbosity_string_fails_config_load() {
        // Deserialize AuctionDebugCommentOptions directly, not a full Settings —
        // Settings has required fields with no #[serde(default)] (e.g.
        // `publisher`), so a full-Settings fixture missing them would fail with
        // "missing field `publisher`" regardless of whether `verbosity` itself
        // deserialized correctly, testing the wrong thing.
        let result: Result<AuctionDebugCommentOptions, _> =
            toml::from_str(r#"verbosity = "everything""#);
        assert!(
            result.is_err(),
            "unrecognized verbosity must fail to deserialize, not silently fall back"
        );
    }

    #[test]
    fn auction_debug_comment_options_unknown_metadata_key_fails_config_load() {
        let toml = format!(
            "{}\n[debug]\nauction_html_comment = true\n\n[debug.auction_html_comment_options]\nmetadata_keys = [\"http_staus\", \"errors\"]\n",
            crate_test_settings_str()
        );
        let error = Settings::from_toml(&toml)
            .expect_err("should reject metadata keys outside the fixed allowlist");
        let rendered = format!("{error:?}");
        assert!(
            rendered.contains("http_staus") && rendered.contains("errors"),
            "error should name every unsupported key, got {rendered}"
        );
    }

    #[test]
    fn auction_debug_comment_options_allowlisted_metadata_keys_load() {
        let toml = format!(
            "{}\n[debug]\nauction_html_comment = true\n\n[debug.auction_html_comment_options]\nmetadata_keys = [\" message \"]\n",
            crate_test_settings_str()
        );
        let settings = Settings::from_toml(&toml).expect("should accept an allowlisted key");
        assert_eq!(
            settings.debug.auction_html_comment_options.metadata_keys,
            vec!["message".to_string()],
            "normalize should trim before validation runs"
        );
    }

    #[test]
    fn auction_debug_comment_options_unknown_field_fails_config_load() {
        let result: Result<AuctionDebugCommentOptions, _> =
            toml::from_str(r#"metadata_key = ["message"]"#);
        assert!(
            result.is_err(),
            "a misspelled field must fail config load, not be silently ignored"
        );
    }

    #[test]
    fn default_auction_debug_comment_options_stay_out_of_serialized_config() {
        // Rollback contract: `DebugConfig` denies unknown fields, so the
        // previous binary rejects a config blob carrying a table it does not
        // know. Defaults must therefore serialize to nothing.
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct LegacyDebugConfig {
            #[serde(default)]
            ja4_endpoint_enabled: bool,
            #[serde(default)]
            auction_html_comment: bool,
            #[serde(default)]
            inject_adm_for_testing: bool,
        }

        let value = serde_json::to_value(DebugConfig::default())
            .expect("should serialize the default debug config");
        assert!(
            value.get("auction_html_comment_options").is_none(),
            "default options table should not be serialized, got {value}"
        );

        let legacy: LegacyDebugConfig = serde_json::from_value(value)
            .expect("legacy schema should accept the default debug payload");
        assert!(!legacy.ja4_endpoint_enabled);
        assert!(!legacy.auction_html_comment);
        assert!(!legacy.inject_adm_for_testing);

        let configured = DebugConfig {
            auction_html_comment: true,
            auction_html_comment_options: AuctionDebugCommentOptions {
                include_bids: false,
                ..AuctionDebugCommentOptions::default()
            },
            ..DebugConfig::default()
        };
        let value =
            serde_json::to_value(&configured).expect("should serialize a configured debug config");
        assert!(
            value.get("auction_html_comment_options").is_some(),
            "non-default options must still serialize, got {value}"
        );
    }

    #[test]
    fn tinybird_defaults_to_disabled_placeholders() {
        let settings = Settings::from_toml(&crate_test_settings_str())
            .expect("should parse settings without tinybird block");

        assert!(
            !settings.tinybird.enabled,
            "Tinybird should default disabled"
        );
        assert_eq!(settings.tinybird.secret_store, None);
        assert_eq!(settings.tinybird.auction_dataset, "auction_events_raw");
        assert!(settings.tinybird.auction_token_secret.is_none());
    }

    #[test]
    fn tinybird_enabled_requires_host_dataset_and_token() {
        let toml = format!(
            "{}\n[tinybird]\nenabled = true\napi_host = \"https://api.example.com/path\"\n",
            crate_test_settings_str()
        );

        let err = Settings::from_toml(&toml).expect_err("should reject invalid api host");
        assert!(
            format!("{err:?}").contains("tinybird.api_host"),
            "should report tinybird.api_host validation error: {err:?}"
        );
    }

    #[test]
    fn tinybird_deployment_validation_requires_default_on_auction_secret() {
        let error =
            settings_from_toml_with("[tinybird]\nenabled = true\napi_host = \"api.example.com\"\n")
                .expect_err("should reject a missing default-on auction token");
        assert!(
            error.to_string().contains("tinybird.auction_token_secret"),
            "should match runtime blob validation: {error:?}"
        );
    }

    #[test]
    fn tinybird_accepts_region_host_without_scheme() {
        let toml = format!(
            "{}\n[tinybird]\nenabled = true\napi_host = \"api.us-east.aws.tinybird.co\"\nauction_token_secret = \"test-auction-token\"\n",
            crate_test_settings_str()
        );

        let settings = Settings::from_toml(&toml).expect("should accept Tinybird region host");
        assert!(settings.tinybird.enabled);
        assert_eq!(settings.tinybird.api_host, "api.us-east.aws.tinybird.co");
    }

    #[test]
    fn tinybird_access_enabled_with_full_config_is_accepted() {
        let settings = settings_from_toml_with(
            "[tinybird]\nenabled = true\napi_host = \"api.example.com\"\nauction_token_secret = \"test-auction-token\"\naccess_enabled = true\naccess_token_secret = \"test-access-token\"\naccess_sample_rate = 1.0\n",
        )
        .expect("should accept a fully-specified access telemetry config");
        assert!(
            settings.tinybird.access_enabled,
            "should enable access emission"
        );
    }

    #[test]
    fn access_enabled_rejects_legacy_dataset_after_normalization() {
        for dataset in ["access_logs_raw", " access_logs_raw "] {
            let config = format!(
                "[tinybird]\nenabled = true\napi_host = \"api.example.com\"\nauction_enabled = false\naccess_enabled = true\naccess_dataset = \"{dataset}\"\naccess_token_secret = \"test-access-token\"\naccess_sample_rate = 1.0\n"
            );
            let error = settings_from_toml_with(&config)
                .expect_err("should reject v2 access rows targeting the legacy datasource");
            assert!(
                error.to_string().contains("tinybird.access_dataset"),
                "should identify the invalid access dataset: {error:?}"
            );
        }
    }

    #[test]
    fn disabled_access_accepts_legacy_dataset() {
        let settings = settings_from_toml_with(
            "[tinybird]\nenabled = true\napi_host = \"api.example.com\"\nauction_token_secret = \"test-auction-token\"\naccess_dataset = \"access_logs_raw\"\n",
        )
        .expect("should retain legacy dataset settings while access emission is disabled");
        assert_eq!(settings.tinybird.access_dataset, "access_logs_raw");
        assert!(!settings.tinybird.access_enabled);
    }

    #[test]
    fn access_enabled_accepts_custom_versioned_dataset() {
        let settings = settings_from_toml_with(
            "[tinybird]\nenabled = true\napi_host = \"api.example.com\"\nauction_enabled = false\naccess_enabled = true\naccess_dataset = \"custom_access_v2\"\naccess_token_secret = \"test-access-token\"\naccess_sample_rate = 1.0\n",
        )
        .expect("should allow custom access datasource names");
        assert_eq!(settings.tinybird.access_dataset, "custom_access_v2");
    }

    #[test]
    fn access_enabled_requires_tinybird_enabled() {
        // access_enabled = true with tinybird.enabled omitted (defaults
        // false) must be rejected: access telemetry cannot run without the
        // master toggle on.
        let err = settings_from_toml_with(
            "[tinybird]\napi_host = \"api.example.com\"\naccess_enabled = true\naccess_sample_rate = 1.0\n",
        )
        .expect_err("should reject access telemetry without tinybird.enabled");
        assert!(
            format!("{err:?}").contains("tinybird.access_enabled"),
            "should name the field: {err:?}"
        );
    }

    #[test]
    fn access_enabled_requires_positive_sample_rate() {
        // access_enabled = true with access_sample_rate = 0 is armed-but-silent: an error.
        let err = settings_from_toml_with(
            "[tinybird]\nenabled = true\napi_host = \"api.example.com\"\nauction_token_secret = \"test-auction-token\"\naccess_enabled = true\naccess_token_secret = \"test-access-token\"\naccess_sample_rate = 0.0\n",
        )
        .expect_err("should reject armed-but-silent access telemetry");
        assert!(
            format!("{err:?}").contains("access_sample_rate"),
            "should name the field"
        );
    }

    #[test]
    fn access_and_auction_emission_are_independent() {
        let settings = settings_from_toml_with(
            "[tinybird]\nenabled = true\napi_host = \"api.example.com\"\nauction_enabled = false\naccess_enabled = true\naccess_token_secret = \"test-access-token\"\naccess_sample_rate = 1.0\n",
        )
        .expect("should accept access without auction");
        assert!(
            !settings.tinybird.auction_enabled,
            "should disable auction emission"
        );
        assert!(
            settings.tinybird.access_enabled,
            "should enable access emission"
        );
    }

    #[test]
    fn access_dataset_defaults_to_versioned_schema() {
        assert_eq!(
            TinybirdSettings::default().access_dataset,
            "access_logs_v2",
            "should target the versioned access schema rather than the reserved legacy datasource"
        );
        let settings = settings_from_toml_with("[tinybird]\nenabled = false\n")
            .expect("should parse settings without an explicit access dataset");
        assert_eq!(
            settings.tinybird.access_dataset, "access_logs_v2",
            "should apply the same versioned default during deserialization"
        );
    }

    #[test]
    fn auction_enabled_defaults_true_for_existing_configs() {
        let settings =
            settings_from_toml_with(
                "[tinybird]\nenabled = true\napi_host = \"api.example.com\"\nauction_token_secret = \"test-auction-token\"\n",
            )
                .expect("should parse a pre-decoupling config");
        assert!(
            settings.tinybird.auction_enabled,
            "should preserve current behavior"
        );
    }

    #[test]
    fn observability_defaults_off_and_serializes_away() {
        let settings = create_test_settings();
        assert!(
            !settings.observability.server_timing_enabled,
            "should default off"
        );
        let toml = toml::to_string(&settings).expect("should serialize settings");
        assert!(
            !toml.contains("[observability]"),
            "should omit the default table so a prior binary can parse the config"
        );
    }

    #[test]
    fn auction_enabled_serializes_only_when_disabled() {
        let mut settings = create_test_settings();
        assert!(settings.tinybird.auction_enabled, "should default on");
        let toml = toml::to_string(&settings).expect("should serialize settings");
        assert!(
            !toml.contains("auction_enabled"),
            "should omit the default-true key: a rollback must not silently \
             re-enable auction telemetry an operator disabled"
        );

        settings.tinybird.auction_enabled = false;
        let toml = toml::to_string(&settings).expect("should serialize settings");
        assert!(
            toml.contains("auction_enabled = false"),
            "should serialize the operator's explicit disable"
        );
    }

    #[test]
    fn access_only_rollback_removes_both_unknown_fields_from_pushed_json() {
        let mut settings = create_test_settings();
        settings.tinybird.enabled = true;
        settings.tinybird.access_enabled = true;
        settings.tinybird.auction_enabled = false;
        settings.observability.server_timing_enabled = true;
        let active = serde_json::to_value(&settings).expect("should serialize access-only config");
        assert_eq!(
            active["tinybird"]["auction_enabled"], false,
            "should retain explicit opt-out"
        );
        assert!(
            active.get("observability").is_some(),
            "should retain enabled observability"
        );

        settings.observability = ObservabilitySettings::default();
        settings.tinybird.auction_enabled = TinybirdSettings::default().auction_enabled;
        settings.tinybird.access_enabled = false;
        settings.tinybird.enabled = false;
        let compatible = serde_json::to_value(&settings).expect("should serialize rollback config");
        assert!(
            compatible.get("observability").is_none(),
            "should omit unknown table"
        );
        assert!(
            compatible["tinybird"].get("auction_enabled").is_none(),
            "should omit unknown key"
        );
        assert_eq!(
            compatible["tinybird"]["access_enabled"], false,
            "should disable access"
        );
        assert_eq!(
            compatible["tinybird"]["enabled"], false,
            "should keep auction disabled"
        );
    }

    #[test]
    fn route_sections_normalize_and_enforce_finite_limits() {
        let mut settings = create_test_settings();
        settings.observability.route_sections = vec!["  news  ".to_owned()];
        settings
            .normalize_deserialized()
            .expect("should normalize a valid route section");
        settings
            .prepare_runtime()
            .expect("should accept and normalize a valid route section");
        assert_eq!(settings.observability.route_sections, ["news"]);

        for invalid in ["", "  ", "news/archive", "news\narchive", "news\n"] {
            let mut settings = create_test_settings();
            settings.observability.route_sections = vec![invalid.to_owned()];
            settings
                .normalize_deserialized()
                .expect("should normalize settings before validating route sections");
            let error = settings
                .prepare_runtime()
                .expect_err("should reject an invalid route section");
            assert!(error.to_string().contains("observability.route_sections"));
        }

        let mut boundary = create_test_settings();
        boundary.observability.route_sections = vec!["x".repeat(128)];
        settings_normalize_and_prepare(&mut boundary);
        boundary.observability.route_sections = vec!["x".repeat(129)];
        assert!(boundary.prepare_runtime().is_err(), "129 bytes must fail");

        let mut boundary = create_test_settings();
        boundary.observability.route_sections = (0..32).map(|index| format!("s{index}")).collect();
        settings_normalize_and_prepare(&mut boundary);
        boundary
            .observability
            .route_sections
            .push("extra".to_owned());
        assert!(boundary.prepare_runtime().is_err(), "33 entries must fail");
    }

    fn settings_normalize_and_prepare(settings: &mut Settings) {
        settings
            .normalize_deserialized()
            .expect("should normalize route-section limits at the boundary");
        settings
            .prepare_runtime()
            .expect("should accept route-section limits at the boundary");
    }

    #[test]
    fn route_sections_serialize_only_when_configured() {
        let mut settings = create_test_settings();
        assert!(
            settings.observability.route_sections.is_empty(),
            "should default to the collapse-everything allowlist"
        );
        settings.observability.server_timing_enabled = true;
        let toml = toml::to_string(&settings).expect("should serialize settings");
        assert!(
            !toml.contains("route_sections"),
            "should omit the empty allowlist so a prior binary can parse the config"
        );

        settings.observability.route_sections = vec!["news".to_owned()];
        let toml = toml::to_string(&settings).expect("should serialize settings");
        assert!(
            toml.contains("route_sections"),
            "should serialize a configured allowlist"
        );
    }

    #[test]
    fn settings_parses_us_all_states_with_false_default() {
        let defaults =
            Settings::from_toml(&crate_test_settings_str()).expect("should parse default settings");
        assert!(
            !defaults.consent.us_states.all_states,
            "should default all_states to false"
        );
        let value = serde_json::to_value(defaults).expect("should serialize default settings");
        assert!(
            value["consent"]["us_states"].get("all_states").is_none(),
            "should omit the default policy for strict legacy readers"
        );
        for enabled in [false, true] {
            let toml = format!(
                "{}\n[consent.us_states]\nall_states = {enabled}\n",
                crate_test_settings_str()
            );
            let settings = Settings::from_toml(&toml).expect("should parse all_states TOML");
            let value = serde_json::to_value(settings).expect("should serialize settings");
            assert_eq!(
                value["consent"]["us_states"].get("all_states"),
                enabled.then_some(&json!(true)),
                "should serialize only the enabled all_states policy"
            );
            let decoded = Settings::from_json_value(value).expect("should parse all_states JSON");
            assert_eq!(
                decoded.consent.us_states.all_states, enabled,
                "should preserve the configured policy through JSON"
            );
        }
    }

    #[test]
    fn settings_rejects_removed_consent_store_toml() {
        let toml = format!(
            "{}\n[consent]\nconsent_store = \"legacy-consent-store\"\n",
            crate_test_settings_str()
        );

        let err = Settings::from_toml(&toml)
            .expect_err("should reject the removed consent_store TOML field");

        assert!(
            format!("{err:?}").contains("consent_store"),
            "should identify the removed field: {err:?}"
        );
    }

    #[test]
    fn settings_rejects_removed_consent_store_json() {
        let settings = Settings::from_toml(&crate_test_settings_str())
            .expect("should parse baseline settings");
        let mut value = serde_json::to_value(settings).expect("should serialize baseline settings");
        value["consent"]["consent_store"] = json!("legacy-consent-store");

        let err = Settings::from_json_value(value)
            .expect_err("should reject the removed consent_store JSON field");

        assert!(
            format!("{err:?}").contains("consent_store"),
            "should identify the removed field: {err:?}"
        );
    }

    #[test]
    fn test_settings_from_valid_toml() {
        let toml_str = crate_test_settings_str();
        let settings = Settings::from_toml(&toml_str);

        assert!(settings.is_ok());

        let settings = settings.expect("should parse valid TOML");
        let prebid_cfg = settings
            .integration_config::<PrebidIntegrationConfig>("prebid")
            .expect("Prebid config query should succeed")
            .expect("Prebid config should load from test settings");
        assert_eq!(prebid_cfg.timeout_ms, 1000);
        assert!(
            settings
                .integration_config::<NextJsIntegrationConfig>("nextjs")
                .expect("Next.js config query should succeed")
                .is_none(),
            "Next.js integration should default to disabled"
        );
        let raw_nextjs = settings
            .integrations
            .get("nextjs")
            .expect("test settings should include nextjs block");
        assert_eq!(raw_nextjs["enabled"], json!(false));
        assert_eq!(
            raw_nextjs["rewrite_attributes"],
            json!(["href", "link", "url"]),
            "Next.js rewrite attributes should default to href/link/url"
        );
        assert_eq!(settings.publisher.domain, "test-publisher.com");
        assert_eq!(settings.publisher.cookie_domain, ".test-publisher.com");
        assert!(
            !settings.tester_cookie.enabled,
            "tester-cookie route should default to disabled"
        );
        assert_eq!(
            settings.publisher.ec_cookie_domain(),
            ".test-publisher.com",
            "EC cookie domain should be computed as .{{domain}}"
        );
        assert_eq!(
            settings.publisher.origin_url,
            "https://origin.test-publisher.com"
        );
        assert_eq!(settings.publisher.origin_host_header_override, None);
        assert_eq!(
            settings.ec.passphrase.expose(),
            "test-secret-key-32-bytes-minimum"
        );

        settings.validate().expect("Failed to validate settings");
    }

    #[test]
    fn tester_cookie_enabled_parses_from_toml() {
        let toml_str = format!(
            r#"{}

            [tester_cookie]
            enabled = true
        "#,
            crate_test_settings_str()
        );

        let settings = Settings::from_toml(&toml_str).expect("should parse tester-cookie config");

        assert!(
            settings.tester_cookie.enabled,
            "tester-cookie config should enable the route"
        );
        assert_eq!(
            settings.tester_cookie.max_age_seconds,
            TesterCookieConfig::default_max_age_seconds(),
            "omitted max_age_seconds should fall back to the 30-day default"
        );
    }

    #[test]
    fn tester_cookie_max_age_parses_from_toml() {
        let toml_str = format!(
            r#"{}

            [tester_cookie]
            enabled = true
            max_age_seconds = 3600
        "#,
            crate_test_settings_str()
        );

        let settings =
            Settings::from_toml(&toml_str).expect("should parse tester-cookie max age config");

        assert_eq!(
            settings.tester_cookie.max_age_seconds, 3_600,
            "tester-cookie config should use the configured max age"
        );
    }

    #[test]
    fn tester_cookie_absent_section_defaults_max_age() {
        let settings = Settings::from_toml(&crate_test_settings_str())
            .expect("should parse settings without a tester-cookie section");

        assert_eq!(
            settings.tester_cookie.max_age_seconds,
            TesterCookieConfig::default_max_age_seconds(),
            "absent tester-cookie section should default max_age_seconds to 30 days"
        );
    }

    #[test]
    fn tester_cookie_zero_max_age_fails_validation() {
        let toml_str = format!(
            r#"{}

            [tester_cookie]
            enabled = true
            max_age_seconds = 0
        "#,
            crate_test_settings_str()
        );

        let error =
            Settings::from_toml(&toml_str).expect_err("should reject a zero tester-cookie max age");

        assert!(
            error.to_string().contains("validation failed"),
            "zero max_age_seconds should fail settings validation, got: {error}"
        );
    }

    #[test]
    fn cache_asset_rule_nextjs_preset_is_operator_controlled() {
        let toml_str = format!(
            r#"{}

            [[cache.asset_rules]]
            id = "nextjs-static"
            enabled = true
            preset = "nextjs-static"
            visibility = "public"
            browser_ttl_seconds = 31536000
            edge_ttl_seconds = 31536000
            immutable = true
        "#,
            crate_test_settings_str()
        );
        let settings = Settings::from_toml(&toml_str).expect("should parse cache asset rule");

        let policy = settings
            .asset_cache_policy_for_path("/_next/static/chunks/app.js")
            .expect("should evaluate cache rules")
            .expect("should match enabled Next.js preset");
        assert_eq!(
            policy,
            CachePolicy::public_immutable(Duration::from_secs(31_536_000)),
            "enabled preset should produce immutable static policy"
        );

        let disabled_toml = toml_str.replace("enabled = true", "enabled = false");
        let disabled_settings =
            Settings::from_toml(&disabled_toml).expect("should parse disabled cache asset rule");
        assert!(
            disabled_settings
                .asset_cache_policy_for_path("/_next/static/chunks/app.js")
                .expect("should evaluate disabled cache rules")
                .is_none(),
            "disabled preset must not mark framework paths immutable"
        );
    }

    #[test]
    fn cache_asset_rule_requires_selected_fingerprint_style() {
        let expected_policy = CachePolicy::public_immutable(Duration::from_secs(31_536_000));
        for (style, matching_path, non_matching_path) in [
            ("hex", "/assets/app.0123abcd.js", "/assets/app-VRTVD5R5.js"),
            (
                "esbuild-base32",
                "/assets/app-VRTVD5R5.js",
                "/assets/index-BsELY24f.js",
            ),
        ] {
            let toml_str = format!(
                r#"{}

                [[cache.asset_rules]]
                id = "publisher-assets"
                enabled = true
                path_globs = ["/assets/**/*.js"]
                fingerprint_style = "{style}"
                visibility = "public"
                browser_ttl_seconds = 31536000
                edge_ttl_seconds = 31536000
                immutable = true
            "#,
                crate_test_settings_str()
            );
            let settings = Settings::from_toml(&toml_str).expect("should parse cache asset rule");

            assert_eq!(
                settings
                    .asset_cache_policy_for_path(matching_path)
                    .expect("should evaluate cache rules"),
                Some(expected_policy),
                "{style} should match its configured fingerprint convention"
            );
            assert!(
                settings
                    .asset_cache_policy_for_path(non_matching_path)
                    .expect("should evaluate cache rules")
                    .is_none(),
                "{style} should not fall through to another fingerprint convention"
            );
        }
    }

    #[test]
    fn immutable_vite_style_cannot_cache_human_named_assets() {
        let rule = format!(
            r#"{}

            [[cache.asset_rules]]
            id = "vite-assets"
            enabled = true
            path_globs = ["/assets/**/*.js", "/assets/**/*.jpg", "/assets/**/*.png", "/assets/**/*.svg"]
            fingerprint_style = "vite-base64-url"
            visibility = "public"
            browser_ttl_seconds = 31536000
            edge_ttl_seconds = 31536000
            immutable = true
        "#,
            crate_test_settings_str()
        );

        for path in [
            "/assets/hero-Portrait.jpg",
            "/assets/logo-DarkMode.svg",
            "/assets/banner-Summer24.png",
        ] {
            let error = Settings::from_toml(&rule)
                .expect_err("should reject immutable Vite-style cache rule");
            assert!(
                format!("{error:?}").contains("cannot set immutable with vite-base64-url"),
                "{path} must not receive an immutable policy through a Vite-style rule"
            );
        }
    }

    #[test]
    fn non_immutable_vite_style_remains_available_for_cache_matching() {
        let toml = format!(
            r#"{}

            [[cache.asset_rules]]
            id = "vite-assets"
            enabled = true
            path_glob = "/assets/*.js"
            fingerprint_style = "vite-base64-url"
            browser_ttl_seconds = 300
        "#,
            crate_test_settings_str()
        );
        let settings =
            Settings::from_toml(&toml).expect("should allow Vite-style matching without immutable");

        assert!(
            settings
                .asset_cache_policy_for_path("/assets/index-BsELY24f.js")
                .expect("should evaluate Vite-style cache rule")
                .is_some(),
            "non-immutable Vite-style rule should still match a Vite output filename"
        );
    }

    #[test]
    fn cache_asset_rule_globs_respect_path_separators() {
        let toml_str = format!(
            r#"{}

            [[cache.asset_rules]]
            id = "direct-assets"
            enabled = true
            path_glob = "/assets/*.js"
            browser_ttl_seconds = 300
        "#,
            crate_test_settings_str()
        );
        let settings = Settings::from_toml(&toml_str).expect("should parse cache asset rule");

        assert!(
            settings
                .asset_cache_policy_for_path("/assets/app.js")
                .expect("should evaluate direct asset rule")
                .is_some(),
            "single-star glob should match a direct child"
        );
        for path in ["/assets/vendor/app.js", "/assets/app.JS"] {
            assert!(
                settings
                    .asset_cache_policy_for_path(path)
                    .expect("should evaluate direct asset rule")
                    .is_none(),
                "single-star glob should not match {path}"
            );
        }

        let recursive_toml = toml_str.replace("/assets/*.js", "/assets/**/*.js");
        let recursive_settings =
            Settings::from_toml(&recursive_toml).expect("should parse recursive cache asset rule");
        for path in ["/assets/app.js", "/assets/vendor/app.js"] {
            assert!(
                recursive_settings
                    .asset_cache_policy_for_path(path)
                    .expect("should evaluate recursive asset rule")
                    .is_some(),
                "double-star glob should match {path}"
            );
        }
    }

    #[test]
    fn cache_asset_rule_globs_expand_each_optional_recursive_segment() {
        let toml = format!(
            r#"{}

            [[cache.asset_rules]]
            id = "nested-assets"
            enabled = true
            path_glob = "/a/**/b/**/c.js"
            browser_ttl_seconds = 300
        "#,
            crate_test_settings_str()
        );
        let settings = Settings::from_toml(&toml).expect("should parse recursive cache rule");

        for path in ["/a/x/b/y/c.js", "/a/b/y/c.js", "/a/x/b/c.js", "/a/b/c.js"] {
            assert!(
                settings
                    .asset_cache_policy_for_path(path)
                    .expect("should evaluate recursive cache rule")
                    .is_some(),
                "recursive pattern should match {path}"
            );
        }
    }

    #[test]
    fn disabled_cache_asset_rules_defer_matcher_and_policy_validation() {
        let toml_str = format!(
            r#"{}

            [[cache.asset_rules]]
            id = "disabled-invalid-regex"
            enabled = false
            path_regex = "["

            [[cache.asset_rules]]
            id = "disabled-placeholder"
            enabled = false

            [[cache.asset_rules]]
            id = "disabled-unsafe-immutable"
            enabled = false
            path_prefix = "/assets/"
            immutable = true
        "#,
            crate_test_settings_str()
        );

        let settings =
            Settings::from_toml(&toml_str).expect("should defer disabled rule validation");
        assert!(
            settings
                .asset_cache_policy_for_path("/assets/app-DA15JTLU.js")
                .expect("should evaluate disabled cache rules")
                .is_none(),
            "disabled rules should never match"
        );
    }

    #[test]
    fn cache_asset_rule_policy_validation_rejects_unsafe_config() {
        let missing_ttl = format!(
            r#"{}

            [[cache.asset_rules]]
            id = "missing-ttl"
            enabled = true
            path_prefix = "/assets/"
        "#,
            crate_test_settings_str()
        );
        let missing_ttl_err =
            Settings::from_toml(&missing_ttl).expect_err("should reject rule without a TTL");
        assert!(
            format!("{missing_ttl_err:?}").contains("browser_ttl_seconds or edge_ttl_seconds"),
            "should explain missing TTL: {missing_ttl_err:?}"
        );

        let immutable_without_fingerprint_style = format!(
            r#"{}

            [[cache.asset_rules]]
            id = "unsafe-immutable"
            enabled = true
            path_prefix = "/assets/"
            browser_ttl_seconds = 31536000
            immutable = true
        "#,
            crate_test_settings_str()
        );
        let fingerprint_style_err = Settings::from_toml(&immutable_without_fingerprint_style)
            .expect_err("should reject immutable rule without a fingerprint style");
        assert!(
            format!("{fingerprint_style_err:?}").contains("fingerprint_style"),
            "should explain immutable fingerprint-style requirement: {fingerprint_style_err:?}"
        );

        let immutable_without_browser_ttl = format!(
            r#"{}

            [[cache.asset_rules]]
            id = "immutable-without-browser-ttl"
            enabled = true
            path_prefix = "/assets/"
            fingerprint_style = "hex"
            browser_ttl_seconds = 0
            edge_ttl_seconds = 31536000
            immutable = true
        "#,
            crate_test_settings_str()
        );
        let browser_ttl_err = Settings::from_toml(&immutable_without_browser_ttl)
            .expect_err("should reject immutable rule without positive browser TTL");
        assert!(
            format!("{browser_ttl_err:?}").contains("positive browser_ttl_seconds"),
            "should explain immutable browser TTL requirement: {browser_ttl_err:?}"
        );

        let private_edge_only = format!(
            r#"{}

            [[cache.asset_rules]]
            id = "private-edge-only"
            enabled = true
            path_prefix = "/assets/"
            visibility = "private"
            edge_ttl_seconds = 300
        "#,
            crate_test_settings_str()
        );
        let private_edge_only_err = Settings::from_toml(&private_edge_only)
            .expect_err("should reject private rule with only an edge TTL");
        assert!(
            format!("{private_edge_only_err:?}").contains("edge_ttl_seconds"),
            "should explain that private rules cannot use an edge TTL: {private_edge_only_err:?}"
        );

        let private_dual_ttl = private_edge_only.replace(
            "id = \"private-edge-only\"",
            "id = \"private-dual-ttl\"\n            browser_ttl_seconds = 300",
        );
        let private_dual_ttl_err = Settings::from_toml(&private_dual_ttl)
            .expect_err("should reject private rule with browser and edge TTLs");
        assert!(
            format!("{private_dual_ttl_err:?}").contains("edge_ttl_seconds"),
            "should reject edge TTL even when a private rule has a browser TTL: {private_dual_ttl_err:?}"
        );

        let private_browser_ttl = private_edge_only.replace(
            "id = \"private-edge-only\"\n            enabled = true\n            path_prefix = \"/assets/\"\n            visibility = \"private\"\n            edge_ttl_seconds = 300",
            "id = \"private-browser-ttl\"\n            enabled = true\n            path_prefix = \"/assets/\"\n            visibility = \"private\"\n            browser_ttl_seconds = 300",
        );
        let private_settings = Settings::from_toml(&private_browser_ttl)
            .expect("should accept a private rule with a browser TTL");
        let private_policy = private_settings
            .asset_cache_policy_for_path("/assets/app.js")
            .expect("should evaluate private cache rule")
            .expect("should match private cache rule");
        assert_eq!(
            private_policy
                .cache_control_value(crate::cache_policy::EdgeCacheHeader::SurrogateControl),
            "private, max-age=300",
            "private rules should render their browser TTL"
        );
        assert_eq!(
            private_policy
                .edge_header_value(crate::cache_policy::EdgeCacheHeader::SurrogateControl),
            None,
            "private rules should not render an edge cache TTL"
        );
    }

    #[test]
    fn cache_asset_rule_validation_rejects_invalid_config() {
        let duplicate_ids = format!(
            r#"{}

            [[cache.asset_rules]]
            id = "duplicate"
            enabled = true
            path_prefix = "/assets/"

            [[cache.asset_rules]]
            id = "duplicate"
            enabled = true
            path_prefix = "/static/"
        "#,
            crate_test_settings_str()
        );
        let duplicate_err =
            Settings::from_toml(&duplicate_ids).expect_err("should reject duplicate rule ids");
        assert!(
            format!("{duplicate_err:?}").contains("duplicate id"),
            "should explain duplicate rule id: {duplicate_err:?}"
        );

        let invalid_regex = format!(
            r#"{}

            [[cache.asset_rules]]
            id = "bad-regex"
            enabled = true
            path_regex = "["
        "#,
            crate_test_settings_str()
        );
        let regex_err =
            Settings::from_toml(&invalid_regex).expect_err("should reject invalid regex");
        assert!(
            format!("{regex_err:?}").contains("path_regex"),
            "should explain invalid regex: {regex_err:?}"
        );

        let invalid_shape = format!(
            r#"{}

            [[cache.asset_rules]]
            id = "too-many-matchers"
            enabled = true
            path_prefix = "/assets/"
            extensions = ["js"]
        "#,
            crate_test_settings_str()
        );
        let shape_err =
            Settings::from_toml(&invalid_shape).expect_err("should reject invalid matcher shape");
        assert!(
            format!("{shape_err:?}").contains("exactly one matcher"),
            "should explain invalid matcher shape: {shape_err:?}"
        );

        let missing_matcher = format!(
            r#"{}

            [[cache.asset_rules]]
            id = "missing-matcher"
            enabled = true
            browser_ttl_seconds = 60
        "#,
            crate_test_settings_str()
        );
        let missing_matcher_err =
            Settings::from_toml(&missing_matcher).expect_err("should reject missing matcher");
        assert!(
            format!("{missing_matcher_err:?}").contains("exactly one matcher"),
            "should explain missing matcher: {missing_matcher_err:?}"
        );
    }

    #[test]
    fn validate_rejects_trailing_slash_in_origin_url() {
        let toml_str = crate_test_settings_str().replace(
            r#"origin_url = "https://origin.test-publisher.com""#,
            r#"origin_url = "https://origin.test-publisher.com/""#,
        );

        let result = Settings::from_toml(&toml_str);
        assert!(
            result.is_err(),
            "origin_url ending with '/' should fail validation"
        );
    }

    #[test]
    fn publisher_public_origin_validates_and_falls_back_to_domain() {
        let fallback = Settings::from_toml(&crate_test_settings_str())
            .expect("should parse settings without public origin");
        assert_eq!(
            fallback.publisher.effective_public_origin(),
            format!("https://{}", fallback.publisher.domain),
            "should use HTTPS and the publisher domain when the field is omitted"
        );
        let fallback_json = serde_json::to_value(&fallback).expect("should serialize settings");
        assert!(
            fallback_json["publisher"].get("public_origin").is_none(),
            "should omit an unset public origin from serialized configs"
        );

        for origin in ["https://ads.example.com", "http://localhost:8080"] {
            let settings = Settings::from_toml(&crate_test_settings_str().replace(
                "[publisher]",
                &format!("[publisher]\npublic_origin = \"{origin}\""),
            ))
            .expect("should accept an HTTP(S) origin without a trailing slash");
            assert_eq!(settings.publisher.effective_public_origin(), origin);
        }

        let with_newline = "https://ads.example.com".replacen('.', "\n", 1);
        for origin in [
            "ftp://ads.example.com",
            "https://user@ads.example.com",
            "https://ads.example.com/path",
            "https://ads.example.com:0",
            "https://ads.example.com?query=1",
            "https://ads.example.com#fragment",
            "https://ads.example.com/",
            " https://ads.example.com",
            "https://ads.example.com ",
            with_newline.as_str(),
        ] {
            let result = Settings::from_toml(&crate_test_settings_str().replace(
                "[publisher]",
                &format!("[publisher]\npublic_origin = \"{origin}\""),
            ));
            assert!(
                result.is_err(),
                "should reject invalid public origin {origin:?}"
            );
        }

        for origin in [" https://ads.example.com", with_newline.as_str()] {
            let mut json = serde_json::to_value(&fallback).expect("should serialize settings");
            json["publisher"]["public_origin"] = serde_json::json!(origin);
            assert!(
                Settings::from_json_value(json).is_err(),
                "should reject whitespace/control characters in public origin {origin:?}"
            );
        }
    }

    #[test]
    fn publisher_public_origin_errors_include_the_reason() {
        for (origin, reason) in [
            (
                "https://ads.example.com/",
                "public_origin must not include a trailing slash",
            ),
            ("https://ads.example.com/path", "public_origin_has_path"),
            (
                "https://ads.example.com:0",
                "public_origin_has_invalid_port",
            ),
        ] {
            let toml = crate_test_settings_str().replace(
                "[publisher]",
                &format!("[publisher]\npublic_origin = \"{origin}\""),
            );
            let err =
                Settings::from_toml(&toml).expect_err("should reject the invalid public origin");
            let message = err.to_string();
            assert!(
                message.contains("publisher.public_origin") && message.contains(reason),
                "should explain the public origin error: {message}"
            );
        }
    }

    #[test]
    fn is_placeholder_public_origin_matches_the_parsed_template_host() {
        for origin in [
            "https://ads.example.com",
            "http://ADS.EXAMPLE.COM:8443",
            " https://ads.example.com:443 ",
        ] {
            assert!(
                Publisher::is_placeholder_public_origin(origin),
                "should recognize the public origin placeholder: {origin}"
            );
        }
        for origin in [
            "https://creative.example.com",
            "https://ads.example.com.publisher.example",
            "not a URL",
        ] {
            assert!(
                !Publisher::is_placeholder_public_origin(origin),
                "should not classify a different or invalid host as the template: {origin}"
            );
        }
    }

    #[test]
    fn publisher_public_origin_normalizes_before_generating_urls() {
        let foreign = Url::parse("https://foreign.example/creative")
            .expect("should parse the foreign document URL");
        for (raw, expected) in [
            ("https:ads.example.com", "https://ads.example.com"),
            ("https:/ads.example.com", "https://ads.example.com"),
            ("HTTPS://ADS.EXAMPLE.COM:443", "https://ads.example.com"),
            ("http://localhost:7676", "http://localhost:7676"),
            ("http://[::1]:7676", "http://[::1]:7676"),
        ] {
            let toml = crate_test_settings_str().replace(
                "[publisher]",
                &format!("[publisher]\npublic_origin = \"{raw}\""),
            );
            let from_toml = Settings::from_toml(&toml)
                .expect("should load and normalize a valid public origin");
            let mut json = serde_json::to_value(&from_toml)
                .expect("should serialize settings for JSON loading");
            json["publisher"]["public_origin"] = serde_json::json!(raw);
            let from_json = Settings::from_json_value(json)
                .expect("should normalize the public origin from a config blob");

            for settings in [from_toml, from_json] {
                assert_eq!(
                    settings.publisher.public_origin.as_deref(),
                    Some(expected),
                    "should store the normalized public origin for {raw}"
                );
                let generated = crate::creative::build_proxy_url(
                    &settings,
                    "https://cdn.example.com/ad.png",
                    &settings.publisher.effective_public_origin(),
                );
                let resolved = foreign
                    .join(&generated)
                    .expect("should resolve generated output in a foreign document");
                assert_eq!(
                    resolved.origin().ascii_serialization(),
                    expected,
                    "should retain the public authority for {raw}"
                );
                let serialized =
                    serde_json::to_value(&settings).expect("should serialize normalized settings");
                assert_eq!(
                    serialized["publisher"]["public_origin"], expected,
                    "should persist the normalized origin for {raw}"
                );
            }
        }
    }

    #[test]
    fn publisher_public_origin_round_trips_through_json() {
        let settings = Settings::from_toml(&crate_test_settings_str().replace(
            "[publisher]",
            "[publisher]\npublic_origin = \"https://ads.example.com:8443\"",
        ))
        .expect("should parse an explicit public origin");
        let json = serde_json::to_value(&settings).expect("should serialize settings");
        assert_eq!(
            json["publisher"]["public_origin"],
            serde_json::json!("https://ads.example.com:8443")
        );
        let reconstructed = Settings::from_json_value(json).expect("should deserialize settings");
        assert_eq!(
            reconstructed.publisher.effective_public_origin(),
            "https://ads.example.com:8443"
        );
    }

    #[test]
    fn validate_rejects_invalid_publisher_domains() {
        for domain in [
            "",
            ".example.com",
            "example.com.",
            "https://example.com",
            "bad_domain.com",
        ] {
            let toml_str = crate_test_settings_str().replace(
                r#"domain = "test-publisher.com""#,
                &format!(r#"domain = "{domain}""#),
            );

            let result = Settings::from_toml(&toml_str);
            assert!(result.is_err(), "should reject invalid domain {domain:?}");
        }
    }

    #[test]
    fn validate_accepts_localhost_publisher_domain() {
        let toml_str = crate_test_settings_str().replace(
            r#"domain = "test-publisher.com""#,
            r#"domain = "localhost""#,
        );

        let settings = Settings::from_toml(&toml_str).expect("should accept localhost domain");
        assert_eq!(settings.publisher.ec_cookie_domain(), ".localhost");
    }

    #[test]
    fn validate_rejects_invalid_ec_partner_source_domains() {
        for source_domain in [
            "",
            " bad.example.com",
            "https://bad.example.com",
            "bad.example.com/path",
            "bad.example.com:443",
            "bad_domain.example.com",
        ] {
            let toml_str = format!(
                r#"{}
                [[ec.partners]]
                name = "Invalid Partner"
                source_domain = "{}"
                api_token = "invalid-token"
                "#,
                crate_test_settings_str(),
                source_domain,
            );

            let result = Settings::from_toml(&toml_str);
            assert!(
                result.is_err(),
                "should reject invalid source_domain {source_domain:?}"
            );
        }
    }

    #[test]
    fn validate_accepts_vendor_specific_ec_partner_atype() {
        let toml_str = format!(
            r#"{}
            [[ec.partners]]
            name = "PAIR Partner"
            source_domain = "google.com"
            openrtb_atype = 571187
            api_token = "test-vendor-token-32-bytes-minimum"
            "#,
            crate_test_settings_str(),
        );

        let settings = Settings::from_toml(&toml_str)
            .expect("should accept vendor-specific OpenRTB agent type");

        assert_eq!(
            settings.ec.partners[0].openrtb_atype, 571187,
            "should preserve PAIR's vendor-specific atype"
        );
    }

    #[test]
    fn validate_rejects_negative_ec_partner_atype() {
        let toml_str = format!(
            r#"{}
            [[ec.partners]]
            name = "Invalid Partner"
            source_domain = "partner.example.com"
            openrtb_atype = -1
            api_token = "test-vendor-token-32-bytes-minimum"
            "#,
            crate_test_settings_str(),
        );

        let result = Settings::from_toml(&toml_str);

        assert!(result.is_err(), "should reject negative OpenRTB agent type");
    }

    #[test]
    fn validate_accepts_origin_host_header_override() {
        let toml_str = crate_test_settings_str().replace(
            r#"origin_url = "https://origin.test-publisher.com""#,
            r#"origin_url = "https://origin.test-publisher.com"
origin_host_header_override = "www.example.com:8443""#,
        );

        let settings = Settings::from_toml(&toml_str).expect("should accept host header override");
        assert_eq!(
            settings.publisher.origin_host_header_override.as_deref(),
            Some("www.example.com:8443"),
            "should use configured host header override"
        );
    }

    #[test]
    fn publisher_rejects_unknown_fields() {
        let toml_str = crate_test_settings_str().replace(
            r#"origin_url = "https://origin.test-publisher.com""#,
            r#"origin_url = "https://origin.test-publisher.com"
origin_host_header_overide = "www.example.com""#,
        );

        let err = Settings::from_toml(&toml_str)
            .expect_err("unknown publisher fields should fail configuration loading");
        assert!(
            format!("{err:?}").contains("origin_host_header_overide"),
            "error should identify the misspelled publisher field: {err:?}"
        );
    }

    #[test]
    fn validate_rejects_invalid_origin_host_header_overrides() {
        for override_value in [
            "",
            " www.example.com",
            "www.example.com ",
            "https://www.example.com",
            "www.example.com/path",
            "www.example.com?query=1",
            "www.example.com#fragment",
            "www.example.com\n",
            "www.example.com:",
            "www.example.com:99999",
            "example..com",
            ".",
            "-",
            "-example.com",
            "example-.com",
            "[::1",
        ] {
            let toml_str = crate_test_settings_str().replace(
                r#"origin_url = "https://origin.test-publisher.com""#,
                &format!(
                    "origin_url = \"https://origin.test-publisher.com\"\norigin_host_header_override = {override_value:?}"
                ),
            );

            let result = Settings::from_toml(&toml_str);
            assert!(
                result.is_err(),
                "origin_host_header_override {override_value:?} should fail validation"
            );
        }
    }

    fn settings_with_origin_client_ip_header(
        header: &str,
    ) -> Result<Settings, Report<TrustedServerError>> {
        let toml_str = crate_test_settings_str().replacen(
            "[publisher]",
            &format!("[publisher]\norigin_client_ip_header = {header:?}"),
            1,
        );
        Settings::from_toml(&toml_str)
    }

    #[test]
    fn origin_client_ip_header_defaults_to_unset_and_stays_out_of_serialized_config() {
        let settings =
            Settings::from_toml(&crate_test_settings_str()).expect("should parse test settings");

        let serialized =
            serde_json::to_value(&settings.publisher).expect("should serialize publisher");

        assert_eq!(
            settings.publisher.origin_client_ip_header, None,
            "should leave the origin client IP header unset by default"
        );
        assert!(
            serialized.get("origin_client_ip_header").is_none(),
            "should omit the unset field so older binaries can read the blob"
        );
    }

    #[test]
    fn validate_accepts_origin_client_ip_headers() {
        for header in [
            "fastly-client-ip",
            "Fastly-Client-IP",
            "true-client-ip",
            "x-forwarded-for",
            "x-real-ip",
        ] {
            let settings = settings_with_origin_client_ip_header(header)
                .unwrap_or_else(|err| panic!("should accept {header:?}: {err:?}"));
            assert_eq!(
                settings.publisher.origin_client_ip_header.as_deref(),
                Some(header),
                "should keep the configured header name"
            );
        }
    }

    #[test]
    fn validate_rejects_unsafe_origin_client_ip_headers() {
        for header in [
            "",
            "bad header",
            "host",
            "cookie",
            "forwarded",
            "x-ts-ec",
            "x-ts-client-ip-auth",
            "x-forwarded-host",
            "x-forwarded-proto",
            "x-geo-country",
        ] {
            assert!(
                settings_with_origin_client_ip_header(header).is_err(),
                "origin_client_ip_header {header:?} should fail validation"
            );
        }
    }

    #[test]
    fn integration_parse_errors_hide_invalid_values() {
        for enabled in [true, false] {
            let mut integrations = IntegrationSettings::default();
            integrations.insert(
                "gpt".to_string(),
                json!({
                    "enabled": enabled,
                    "gam_attribution_enabled": "fictional-private-value",
                }),
            );

            let error = integrations
                .get_typed::<GptConfig>("gpt")
                .expect_err("should reject an invalid boolean for enabled and disabled configs");
            let message = error.to_string();
            assert!(
                message.contains("Integration 'gpt' configuration could not be parsed"),
                "should retain integration context"
            );
            assert!(
                !message.contains("fictional-private-value"),
                "should not echo invalid values in the outer error message"
            );
        }
    }

    #[test]
    fn integration_parse_errors_name_missing_fields() {
        let mut integrations = IntegrationSettings::default();
        integrations.insert("lockr".to_string(), json!({ "enabled": true }));

        let error = integrations
            .get_typed::<LockrConfig>("lockr")
            .expect_err("should reject missing required integration fields");
        assert!(
            error.to_string().contains("missing field"),
            "should retain missing-field diagnostics"
        );
    }

    #[test]
    fn settings_reject_unknown_tester_cookie_and_tinybird_fields() {
        for section in ["tester_cookie", "tinybird"] {
            let source = format!(
                "{}\n[{section}]\nmade_up_key = true\n",
                crate_test_settings_str()
            );
            let error = Settings::from_toml(&source)
                .expect_err("should reject unknown keys in strict settings sections");
            assert!(
                format!("{error:?}").contains("made_up_key"),
                "should name offending {section} key: {error:?}"
            );
        }
    }

    #[test]
    fn prepare_runtime_rejects_invalid_handler_regex() {
        let toml_str = crate_test_settings_str().replace(r#"path = "^/secure""#, r#"path = "(""#);

        let err = Settings::from_toml(&toml_str).expect_err("should reject invalid handler regex");
        assert!(
            err.to_string()
                .contains("Handler path regex `(` failed to compile"),
            "should describe the invalid handler regex"
        );
    }

    #[test]
    fn test_settings_missing_required_fields() {
        let re = Regex::new(r"origin_url = .*").expect("regex should compile");

        let toml_str = crate_test_settings_str();
        let toml_str = re.replace(&toml_str, "");

        let settings = Settings::from_toml(&toml_str);
        assert!(
            settings.is_err(),
            "Should fail when required fields are missing"
        );
    }

    #[test]
    fn is_placeholder_passphrase_rejects_all_known_placeholders() {
        for placeholder in Ec::PASSPHRASE_PLACEHOLDERS {
            assert!(
                Ec::is_placeholder_passphrase(placeholder),
                "should detect placeholder passphrase '{placeholder}'"
            );
        }
    }

    #[test]
    fn is_placeholder_passphrase_is_case_insensitive() {
        assert!(
            Ec::is_placeholder_passphrase("SECRET-KEY"),
            "should detect case-insensitive placeholder passphrase"
        );
        assert!(
            Ec::is_placeholder_passphrase("Trusted-Server"),
            "should detect mixed-case placeholder passphrase"
        );
    }

    #[test]
    fn is_placeholder_passphrase_accepts_non_placeholder() {
        assert!(
            !Ec::is_placeholder_passphrase("test-secret-key-32-bytes-minimum"),
            "should accept non-placeholder passphrase"
        );
    }

    #[test]
    fn is_placeholder_api_token_rejects_all_known_placeholders() {
        for placeholder in EcPartner::API_TOKEN_PLACEHOLDERS {
            assert!(
                EcPartner::is_placeholder_api_token(placeholder),
                "should detect placeholder api_token '{placeholder}'"
            );
        }
    }

    #[test]
    fn is_placeholder_api_token_is_case_insensitive() {
        assert!(
            EcPartner::is_placeholder_api_token("SHAREDID-INTERNAL-TOKEN-32-BYTES"),
            "should detect case-insensitive placeholder api_token"
        );
    }

    #[test]
    fn is_placeholder_api_token_accepts_non_placeholder() {
        assert!(
            !EcPartner::is_placeholder_api_token("production-partner-token-32-bytes-min"),
            "should accept non-placeholder api_token"
        );
    }

    #[test]
    fn ec_partner_api_token_can_be_omitted() {
        let partner: EcPartner = toml::from_str(
            r#"
name = "Example Partner"
source_domain = "partner.example.com"
"#,
        )
        .expect("should deserialize partner without API token");

        assert!(partner.api_token.is_none(), "should omit API token");
        let serialized = serde_json::to_value(partner).expect("should serialize partner");
        assert!(
            serialized.get("api_token").is_none(),
            "should not serialize an omitted API token"
        );
    }

    #[test]
    fn validate_passphrase_rejects_under_32_characters() {
        let passphrase = Redacted::new("a".repeat(31));

        let err = Ec::validate_passphrase(&passphrase).expect_err("should reject short passphrase");

        assert_eq!(
            err.code.as_ref(),
            "short_passphrase",
            "should report short passphrase validation error"
        );
    }

    #[test]
    fn validate_passphrase_accepts_32_characters() {
        let passphrase = Redacted::new("a".repeat(32));

        Ec::validate_passphrase(&passphrase).expect("should accept 32-character passphrase");
    }

    #[test]
    fn is_placeholder_proxy_secret_rejects_all_known_placeholders() {
        for placeholder in Publisher::PROXY_SECRET_PLACEHOLDERS {
            assert!(
                Publisher::is_placeholder_proxy_secret(placeholder),
                "should detect placeholder proxy_secret '{placeholder}'"
            );
        }
    }

    #[test]
    fn is_placeholder_proxy_secret_is_case_insensitive() {
        assert!(
            Publisher::is_placeholder_proxy_secret("CHANGE-ME-PROXY-SECRET"),
            "should detect case-insensitive placeholder proxy_secret"
        );
    }

    #[test]
    fn is_placeholder_proxy_secret_accepts_non_placeholder() {
        assert!(
            !Publisher::is_placeholder_proxy_secret("unit-test-proxy-secret"),
            "should accept non-placeholder proxy_secret"
        );
    }

    #[test]
    fn is_placeholder_domain_rejects_known_placeholders_case_insensitively() {
        for placeholder in Publisher::PLACEHOLDER_DOMAINS {
            assert!(
                Publisher::is_placeholder_domain(placeholder),
                "should detect placeholder domain '{placeholder}'"
            );
        }
        assert!(
            Publisher::is_placeholder_domain(" Example.COM "),
            "should detect trimmed, mixed-case placeholder domain"
        );
    }

    #[test]
    fn is_placeholder_domain_accepts_non_placeholder() {
        assert!(
            !Publisher::is_placeholder_domain("publisher.test"),
            "should accept a real publisher domain"
        );
    }

    #[test]
    fn is_placeholder_cookie_domain_rejects_known_placeholders_case_insensitively() {
        for placeholder in Publisher::PLACEHOLDER_COOKIE_DOMAINS {
            assert!(
                Publisher::is_placeholder_cookie_domain(placeholder),
                "should detect placeholder cookie_domain '{placeholder}'"
            );
        }
        assert!(
            Publisher::is_placeholder_cookie_domain(" .Example.COM "),
            "should detect trimmed, mixed-case placeholder cookie_domain"
        );
    }

    #[test]
    fn is_placeholder_cookie_domain_accepts_non_placeholder() {
        assert!(
            !Publisher::is_placeholder_cookie_domain(".publisher.test"),
            "should accept a real cookie domain"
        );
    }

    #[test]
    fn is_placeholder_origin_url_rejects_equivalent_spellings_of_reserved_host() {
        for reserved in [
            "https://origin.example.com",
            "https://origin.example.com/",
            "https://origin.example.com:443",
            "http://origin.example.com",
            "https://Origin.Example.com",
            " https://origin.example.com ",
        ] {
            assert!(
                Publisher::is_placeholder_origin_url(reserved),
                "should reject origin_url resolving to the reserved host: '{reserved}'"
            );
        }
    }

    #[test]
    fn is_placeholder_origin_url_accepts_non_placeholder() {
        assert!(
            !Publisher::is_placeholder_origin_url("https://origin.publisher.test"),
            "should accept a real origin url"
        );
        assert!(
            !Publisher::is_placeholder_origin_url("https://cdn.example.com"),
            "should accept a different host under the same example domain"
        );
    }

    #[test]
    fn is_placeholder_handler_password_rejects_known_template_value() {
        assert!(
            Handler::is_placeholder_password("replace-with-admin-password-32-bytes"),
            "init-template handler password should be rejected"
        );
    }

    #[test]
    fn reject_placeholder_secrets_includes_handler_passwords() {
        let mut settings =
            Settings::from_toml(&crate_test_settings_str()).expect("should parse test settings");
        settings.publisher.proxy_secret = Redacted::new("unit-test-proxy-secret".to_owned());
        settings.ec.passphrase = Redacted::new("test-secret-key-32-bytes-minimum".to_owned());
        settings.handlers[0].password =
            Redacted::new("replace-with-admin-password-32-bytes".to_owned());

        let err = settings
            .reject_placeholder_secrets()
            .expect_err("should reject placeholder handler password");
        assert!(
            format!("{err:?}").contains("handlers"),
            "error should mention handler password field"
        );
    }

    fn test_partner_with_pull_token(ts_pull_token: &str) -> EcPartner {
        test_partner_with_tokens(None, ts_pull_token)
    }

    fn test_partner_with_tokens(api_token: Option<&str>, ts_pull_token: &str) -> EcPartner {
        EcPartner {
            name: "Test Partner".to_owned(),
            source_domain: "partner.example.com".to_owned(),
            openrtb_atype: EcPartner::default_openrtb_atype(),
            bidstream_enabled: false,
            mirror_enabled: false,
            uid_lifetime_days: None,
            api_token: api_token.map(|token| Redacted::new(token.to_owned())),
            batch_rate_limit: EcPartner::default_batch_rate_limit(),
            pull_sync_enabled: true,
            pull_sync_url: Some("https://partner.example.com/sync".to_owned()),
            pull_sync_allowed_domains: vec!["partner.example.com".to_owned()],
            pull_sync_ttl_sec: EcPartner::default_pull_sync_ttl_sec(),
            pull_sync_rate_limit: EcPartner::default_pull_sync_rate_limit(),
            ts_pull_token: Some(Redacted::new(ts_pull_token.to_owned())),
        }
    }

    #[test]
    fn reject_placeholder_secrets_includes_partner_pull_tokens() {
        let mut settings =
            Settings::from_toml(&crate_test_settings_str()).expect("should parse test settings");
        settings.publisher.proxy_secret = Redacted::new("unit-test-proxy-secret".to_owned());
        settings.ec.passphrase = Redacted::new("test-secret-key-32-bytes-minimum".to_owned());
        settings.ec.partners = vec![test_partner_with_pull_token(
            "partner-api-token-32-bytes-minimum",
        )];

        let err = settings
            .reject_placeholder_secrets()
            .expect_err("should reject placeholder partner pull token");
        assert!(
            format!("{err:?}").contains("ec.partners[partner.example.com].ts_pull_token"),
            "error should mention the partner pull token field"
        );
    }

    #[test]
    fn reject_placeholder_secrets_allows_realistic_partner_pull_token() {
        let mut settings =
            Settings::from_toml(&crate_test_settings_str()).expect("should parse test settings");
        settings.publisher.proxy_secret = Redacted::new("unit-test-proxy-secret".to_owned());
        settings.ec.passphrase = Redacted::new("test-secret-key-32-bytes-minimum".to_owned());
        settings.ec.partners = vec![test_partner_with_pull_token(
            "unit-test-realistic-pull-sync-token-32-bytes-min",
        )];

        settings
            .reject_placeholder_secrets()
            .expect("should accept a realistic partner pull token");
    }

    #[test]
    fn reject_placeholder_secrets_includes_identity_provider_tokens() {
        let mut settings =
            Settings::from_toml(&crate_test_settings_str()).expect("should parse test settings");
        settings.publisher.proxy_secret = Redacted::new("unit-test-proxy-secret".to_owned());
        settings.ec.passphrase = Redacted::new("test-secret-key-32-bytes-minimum".to_owned());
        let mut provider: IdentityProviderConfig = toml::from_str(
            "id = \"example-provider\"\nkind = \"example-kind\"\nendpoint = \"https://ids.example.com/\"",
        )
        .expect("should parse provider config");
        provider.secrets.token = Some(Redacted::new(
            "partner-api-token-32-bytes-minimum".to_owned(),
        ));
        settings.ec.identity_providers = vec![provider];

        let err = settings
            .reject_placeholder_secrets()
            .expect_err("should reject placeholder provider token");

        assert!(
            format!("{err:?}").contains("ec.identity_providers[example-provider].secrets.token"),
            "should mention the provider token field"
        );
    }

    #[test]
    fn reject_placeholder_secrets_reports_both_partner_tokens() {
        let mut settings =
            Settings::from_toml(&crate_test_settings_str()).expect("should parse test settings");
        settings.publisher.proxy_secret = Redacted::new("unit-test-proxy-secret".to_owned());
        settings.ec.passphrase = Redacted::new("test-secret-key-32-bytes-minimum".to_owned());
        settings.ec.partners = vec![test_partner_with_tokens(
            Some("partner-api-token-32-bytes-minimum"),
            "replace-with-partner-api-token-32-bytes-minimum",
        )];

        let err = settings
            .reject_placeholder_secrets()
            .expect_err("should reject placeholder partner tokens");
        let message = format!("{err:?}");
        assert!(
            message.contains("ec.partners[partner.example.com].api_token"),
            "error should mention the partner API token field"
        );
        assert!(
            message.contains("ec.partners[partner.example.com].ts_pull_token"),
            "error should also mention the partner pull token field on the same partner"
        );
    }

    #[test]
    fn is_unusable_store_id_rejects_placeholders_empty_and_padded_values() {
        for placeholder in RequestSigning::STORE_ID_PLACEHOLDERS {
            assert!(
                RequestSigning::is_unusable_store_id(placeholder),
                "should reject placeholder store id '{placeholder}'"
            );
        }
        for bad in ["", "   ", " 01GCFG ", "01GCFG "] {
            assert!(
                RequestSigning::is_unusable_store_id(bad),
                "should reject unusable store id '{bad}'"
            );
        }
        assert!(
            !RequestSigning::is_unusable_store_id("01GCFG"),
            "should accept a clean store id"
        );
    }

    #[test]
    fn test_settings_empty_toml() {
        let toml_str = "";
        let settings = Settings::from_toml(toml_str);

        assert!(settings.is_err(), "Should fail with empty TOML");
    }

    #[test]
    fn test_settings_invalid_toml_syntax() {
        let re = Regex::new(r"\]").expect("regex should compile");
        let toml_str = crate_test_settings_str();
        let toml_str = re.replace(&toml_str, "");

        let settings = Settings::from_toml(&toml_str);
        assert!(settings.is_err(), "Should fail with invalid TOML syntax");
    }

    #[test]
    fn test_settings_partial_config() {
        let re = Regex::new(r"\[publisher\]").expect("regex should compile");
        let toml_str = crate_test_settings_str();
        let toml_str = re.replace(&toml_str, "");

        let settings = Settings::from_toml(&toml_str);
        assert!(settings.is_err(), "Should fail when sections are missing");
    }

    #[test]
    fn test_handlers_override_with_env() {
        let toml_str = crate_test_settings_str();

        let origin_key = format!(
            "{}{}PUBLISHER{}ORIGIN_URL",
            ENVIRONMENT_VARIABLE_PREFIX,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR
        );
        // Override handler 0 via env vars
        let path_key_0 = format!(
            "{}{}HANDLERS{}0{}PATH",
            ENVIRONMENT_VARIABLE_PREFIX,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR
        );
        let username_key_0 = format!(
            "{}{}HANDLERS{}0{}USERNAME",
            ENVIRONMENT_VARIABLE_PREFIX,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR
        );
        let password_key_0 = format!(
            "{}{}HANDLERS{}0{}PASSWORD",
            ENVIRONMENT_VARIABLE_PREFIX,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR
        );
        // Admin handler at index 1 (required for admin endpoint coverage)
        let path_key_1 = format!(
            "{}{}HANDLERS{}1{}PATH",
            ENVIRONMENT_VARIABLE_PREFIX,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR
        );
        let username_key_1 = format!(
            "{}{}HANDLERS{}1{}USERNAME",
            ENVIRONMENT_VARIABLE_PREFIX,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR
        );
        let password_key_1 = format!(
            "{}{}HANDLERS{}1{}PASSWORD",
            ENVIRONMENT_VARIABLE_PREFIX,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR
        );

        temp_env::with_vars(
            [
                (origin_key, Some("https://origin.test-publisher.com")),
                (path_key_0, Some("^/env-handler")),
                (username_key_0, Some("env-user")),
                (password_key_0, Some("env-pass")),
                (path_key_1, Some("^/_ts/admin")),
                (username_key_1, Some("admin")),
                (password_key_1, Some("admin-pass")),
            ],
            || {
                let settings =
                    Settings::from_toml_and_env(&toml_str).expect("Settings should load from env");
                assert_eq!(settings.handlers.len(), 2);
                let handler = &settings.handlers[0];
                assert_eq!(handler.path, "^/env-handler");
                assert_eq!(handler.username.expose(), "env-user");
                assert_eq!(handler.password.expose(), "env-pass");
            },
        );
    }

    #[test]
    fn test_ec_partners_override_with_indexed_env() {
        let toml_str = crate_test_settings_str();

        let origin_key = format!(
            "{}{}PUBLISHER{}ORIGIN_URL",
            ENVIRONMENT_VARIABLE_PREFIX,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR
        );
        let partner_0_name_key = format!(
            "{}{}EC{}PARTNERS{}0{}NAME",
            ENVIRONMENT_VARIABLE_PREFIX,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR
        );
        let partner_0_source_domain_key = format!(
            "{}{}EC{}PARTNERS{}0{}SOURCE_DOMAIN",
            ENVIRONMENT_VARIABLE_PREFIX,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR
        );
        let partner_0_openrtb_atype_key = format!(
            "{}{}EC{}PARTNERS{}0{}OPENRTB_ATYPE",
            ENVIRONMENT_VARIABLE_PREFIX,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR
        );
        let partner_0_bidstream_enabled_key = format!(
            "{}{}EC{}PARTNERS{}0{}BIDSTREAM_ENABLED",
            ENVIRONMENT_VARIABLE_PREFIX,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR
        );
        let partner_0_api_token_key = format!(
            "{}{}EC{}PARTNERS{}0{}API_TOKEN",
            ENVIRONMENT_VARIABLE_PREFIX,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR
        );
        let partner_1_name_key = format!(
            "{}{}EC{}PARTNERS{}1{}NAME",
            ENVIRONMENT_VARIABLE_PREFIX,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR
        );
        let partner_1_source_domain_key = format!(
            "{}{}EC{}PARTNERS{}1{}SOURCE_DOMAIN",
            ENVIRONMENT_VARIABLE_PREFIX,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR
        );
        let partner_1_openrtb_atype_key = format!(
            "{}{}EC{}PARTNERS{}1{}OPENRTB_ATYPE",
            ENVIRONMENT_VARIABLE_PREFIX,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR
        );
        let partner_1_bidstream_enabled_key = format!(
            "{}{}EC{}PARTNERS{}1{}BIDSTREAM_ENABLED",
            ENVIRONMENT_VARIABLE_PREFIX,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR
        );
        let partner_1_api_token_key = format!(
            "{}{}EC{}PARTNERS{}1{}API_TOKEN",
            ENVIRONMENT_VARIABLE_PREFIX,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR
        );

        temp_env::with_vars(
            [
                (origin_key, Some("https://origin.test-publisher.com")),
                (partner_0_name_key, Some("Env Partner 0")),
                (partner_0_source_domain_key, Some("envpartner0.example.com")),
                (partner_0_openrtb_atype_key, Some("571187")),
                (partner_0_bidstream_enabled_key, Some("true")),
                (partner_0_api_token_key, Some("env-token-0")),
                (partner_1_name_key, Some("Env Partner 1")),
                (partner_1_source_domain_key, Some("envpartner1.example.com")),
                (partner_1_openrtb_atype_key, Some("3")),
                (partner_1_bidstream_enabled_key, Some("false")),
                (partner_1_api_token_key, Some("env-token-1")),
            ],
            || {
                let settings = Settings::from_toml_and_env(&toml_str)
                    .expect("Settings should load indexed EC partners from env");

                assert_eq!(settings.ec.partners.len(), 2);
                assert_eq!(settings.ec.partners[0].name, "Env Partner 0");
                assert_eq!(
                    settings.ec.partners[0].source_domain,
                    "envpartner0.example.com"
                );
                assert_eq!(settings.ec.partners[0].openrtb_atype, 571187);
                assert!(settings.ec.partners[0].bidstream_enabled);
                assert_eq!(
                    settings.ec.partners[0]
                        .api_token
                        .as_ref()
                        .map(Redacted::expose)
                        .map(String::as_str),
                    Some("env-token-0")
                );
                assert_eq!(settings.ec.partners[1].name, "Env Partner 1");
                assert_eq!(
                    settings.ec.partners[1].source_domain,
                    "envpartner1.example.com"
                );
                assert_eq!(settings.ec.partners[1].openrtb_atype, 3);
                assert!(!settings.ec.partners[1].bidstream_enabled);
                assert_eq!(
                    settings.ec.partners[1]
                        .api_token
                        .as_ref()
                        .map(Redacted::expose)
                        .map(String::as_str),
                    Some("env-token-1")
                );
            },
        );
    }

    #[test]
    fn test_invalid_handler_override_fails_during_runtime_preparation() {
        let toml_str = crate_test_settings_str();

        let origin_key = format!(
            "{}{}PUBLISHER{}ORIGIN_URL",
            ENVIRONMENT_VARIABLE_PREFIX,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR
        );
        let path_key = format!(
            "{}{}HANDLERS{}0{}PATH",
            ENVIRONMENT_VARIABLE_PREFIX,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR
        );

        temp_env::with_var(
            origin_key,
            Some("https://origin.test-publisher.com"),
            || {
                temp_env::with_var(path_key, Some("("), || {
                    let _ = Settings::from_toml_and_env(&toml_str)
                        .expect_err("should reject invalid handler regex override");
                });
            },
        );
    }

    #[test]
    fn test_response_headers_override_with_json_env() {
        let toml_str = crate_test_settings_str();
        let env_key = format!(
            "{}{}RESPONSE_HEADERS",
            ENVIRONMENT_VARIABLE_PREFIX, ENVIRONMENT_VARIABLE_SEPARATOR,
        );

        temp_env::with_var(
            env_key,
            Some(r#"{"X-Robots-Tag": "noindex", "X-Custom-Header": "custom value"}"#),
            || {
                let settings = Settings::from_toml_and_env(&toml_str)
                    .expect("Settings should parse with JSON response_headers env");
                assert_eq!(settings.response_headers.len(), 2);
                assert_eq!(
                    settings.response_headers.get("X-Robots-Tag"),
                    Some(&"noindex".to_string())
                );
                assert_eq!(
                    settings.response_headers.get("X-Custom-Header"),
                    Some(&"custom value".to_string())
                );
            },
        );
    }

    #[test]
    fn test_settings_extra_fields() {
        let toml_str = crate_test_settings_str() + "\nhello = 1";

        let settings = Settings::from_toml(&toml_str);
        assert!(
            settings.is_err(),
            "unknown top-level fields should be rejected"
        );
    }

    #[test]
    fn test_set_env() {
        temp_env::with_var(
            format!(
                "{}{}PUBLISHER{}ORIGIN_URL",
                ENVIRONMENT_VARIABLE_PREFIX,
                ENVIRONMENT_VARIABLE_SEPARATOR,
                ENVIRONMENT_VARIABLE_SEPARATOR
            ),
            Some("https://change-publisher.com"),
            || {
                let settings = Settings::from_toml_and_env(&crate_test_settings_str());

                assert!(settings.is_ok(), "Settings should load from embedded TOML");
                assert_eq!(
                    settings.expect("should load settings").publisher.origin_url,
                    "https://change-publisher.com"
                );
            },
        );
    }

    #[test]
    fn test_override_env() {
        let toml_str = crate_test_settings_str();

        temp_env::with_var(
            format!(
                "{}{}PUBLISHER{}ORIGIN_URL",
                ENVIRONMENT_VARIABLE_PREFIX,
                ENVIRONMENT_VARIABLE_SEPARATOR,
                ENVIRONMENT_VARIABLE_SEPARATOR
            ),
            Some("https://change-publisher.com"),
            || {
                let settings = Settings::from_toml_and_env(&toml_str);

                assert!(settings.is_ok(), "Settings should load from embedded TOML");
                assert_eq!(
                    settings.expect("should load settings").publisher.origin_url,
                    "https://change-publisher.com"
                );
            },
        );
    }

    #[test]
    fn legacy_env_loader_ignores_build_time_inputs() {
        let toml_str = crate_test_settings_str();

        for key in [
            "TRUSTED_SERVER__GIT_VERSION",
            "trusted_server__git_version",
            "Trusted_Server__Git_Version",
            "TRUSTED_SERVER__RELEASE_BUILD",
            "trusted_server__release_build",
            "Trusted_Server__Release_Build",
        ] {
            for value in ["v0.0.0-example", "1", ""] {
                temp_env::with_var(key, Some(value), || {
                    Settings::from_toml_and_env(&toml_str)
                        .expect("should ignore build-time inputs regardless of case");
                });
            }
        }
    }

    #[test]
    fn test_origin_host_header_override_env() {
        let env_key = format!(
            "{}{}PUBLISHER{}ORIGIN_HOST_HEADER_OVERRIDE",
            ENVIRONMENT_VARIABLE_PREFIX,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR
        );

        temp_env::with_var(env_key, Some("www.example.com"), || {
            let settings = Settings::from_toml_and_env(&crate_test_settings_str())
                .expect("should load settings with host header override env");

            assert_eq!(
                settings.publisher.origin_host_header_override.as_deref(),
                Some("www.example.com")
            );
        });
    }

    #[test]
    fn test_origin_host_header_override_env_typo_fails_closed() {
        let env_key = format!(
            "{}{}PUBLISHER{}ORIGIN_HOST_HEADER_OVERIDE",
            ENVIRONMENT_VARIABLE_PREFIX,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR
        );

        temp_env::with_var(env_key, Some("www.example.com"), || {
            let err = Settings::from_toml_and_env(&crate_test_settings_str())
                .expect_err("misspelled host override env var should fail configuration loading");
            assert!(
                format!("{err:?}").contains("origin_host_header_overide"),
                "error should identify the misspelled publisher env field: {err:?}"
            );
        });
    }

    #[test]
    fn test_publisher_origin_host() {
        // Test with full URL including port
        let publisher = Publisher {
            domain: "example.com".to_string(),
            cookie_domain: ".example.com".to_string(),
            origin_url: "https://origin.example.com:8080".to_string(),
            public_origin: None,
            origin_host_header_override: None,
            origin_client_ip_header: None,
            proxy_secret: Redacted::new("test-secret".to_string()),
            max_buffered_body_bytes: 16 * 1024 * 1024,
            html_finalization_timeout_ms: default_html_finalization_timeout_ms(),
            allow_async_html_finish: false,
        };
        assert_eq!(publisher.origin_host(), "origin.example.com:8080");

        // Test with URL without port (default HTTPS port)
        let publisher = Publisher {
            domain: "example.com".to_string(),
            cookie_domain: ".example.com".to_string(),
            origin_url: "https://origin.example.com".to_string(),
            public_origin: None,
            origin_host_header_override: None,
            origin_client_ip_header: None,
            proxy_secret: Redacted::new("test-secret".to_string()),
            max_buffered_body_bytes: 16 * 1024 * 1024,
            html_finalization_timeout_ms: default_html_finalization_timeout_ms(),
            allow_async_html_finish: false,
        };
        assert_eq!(publisher.origin_host(), "origin.example.com");

        // Test with HTTP URL with explicit port
        let publisher = Publisher {
            domain: "example.com".to_string(),
            cookie_domain: ".example.com".to_string(),
            origin_url: "http://localhost:9090".to_string(),
            public_origin: None,
            origin_host_header_override: None,
            origin_client_ip_header: None,
            proxy_secret: Redacted::new("test-secret".to_string()),
            max_buffered_body_bytes: 16 * 1024 * 1024,
            html_finalization_timeout_ms: default_html_finalization_timeout_ms(),
            allow_async_html_finish: false,
        };
        assert_eq!(publisher.origin_host(), "localhost:9090");

        // Test with URL without protocol (fallback to original)
        let publisher = Publisher {
            domain: "example.com".to_string(),
            cookie_domain: ".example.com".to_string(),
            origin_url: "localhost:9090".to_string(),
            public_origin: None,
            origin_host_header_override: None,
            origin_client_ip_header: None,
            proxy_secret: Redacted::new("test-secret".to_string()),
            max_buffered_body_bytes: 16 * 1024 * 1024,
            html_finalization_timeout_ms: default_html_finalization_timeout_ms(),
            allow_async_html_finish: false,
        };
        assert_eq!(publisher.origin_host(), "localhost:9090");

        // Test with IPv4 address
        let publisher = Publisher {
            domain: "example.com".to_string(),
            cookie_domain: ".example.com".to_string(),
            origin_url: "http://192.168.1.1:8080".to_string(),
            public_origin: None,
            origin_host_header_override: None,
            origin_client_ip_header: None,
            proxy_secret: Redacted::new("test-secret".to_string()),
            max_buffered_body_bytes: 16 * 1024 * 1024,
            html_finalization_timeout_ms: default_html_finalization_timeout_ms(),
            allow_async_html_finish: false,
        };
        assert_eq!(publisher.origin_host(), "192.168.1.1:8080");

        // Test with IPv6 address
        let publisher = Publisher {
            domain: "example.com".to_string(),
            cookie_domain: ".example.com".to_string(),
            origin_url: "http://[::1]:8080".to_string(),
            public_origin: None,
            origin_host_header_override: None,
            origin_client_ip_header: None,
            proxy_secret: Redacted::new("test-secret".to_string()),
            max_buffered_body_bytes: 16 * 1024 * 1024,
            html_finalization_timeout_ms: default_html_finalization_timeout_ms(),
            allow_async_html_finish: false,
        };
        assert_eq!(publisher.origin_host(), "[::1]:8080");
    }

    #[test]
    fn publisher_default_max_buffered_body_bytes_matches_config_default() {
        // The manual `Default` impl must agree with the serde default applied
        // when the key is omitted from TOML, so programmatic `Publisher::default()`
        // does not silently produce a zero-byte buffer cap.
        assert_eq!(
            Publisher::default().max_buffered_body_bytes,
            super::default_max_buffered_body_bytes(),
            "Publisher::default() must use the same buffer cap as the TOML default"
        );

        let from_toml = Settings::from_toml(
            r#"
            [[handlers]]
            path = "^/_ts/admin"
            username = "admin"
            password = "admin-pass"

            [publisher]
            domain = "example.com"
            cookie_domain = ".example.com"
            origin_url = "https://origin.example.com"
            proxy_secret = "unit-test-proxy-secret"

            [ec]
            passphrase = "test-secret-key-32-bytes-minimum"
            "#,
        )
        .expect("should parse settings without max_buffered_body_bytes");
        assert_eq!(
            from_toml.publisher.max_buffered_body_bytes,
            Publisher::default().max_buffered_body_bytes,
            "TOML default and Publisher::default() must stay aligned"
        );
    }

    #[test]
    fn rejects_zero_max_buffered_body_bytes() {
        // A zero-byte cap fails every non-empty buffered publisher response at
        // request time, so it must be rejected at config validation instead of
        // silently breaking traffic.
        let result = Settings::from_toml(
            r#"
            [[handlers]]
            path = "^/_ts/admin"
            username = "admin"
            password = "admin-pass"

            [publisher]
            domain = "example.com"
            cookie_domain = ".example.com"
            origin_url = "https://origin.example.com"
            proxy_secret = "unit-test-proxy-secret"
            max_buffered_body_bytes = 0

            [ec]
            passphrase = "test-secret-key-32-bytes-minimum"
            "#,
        );
        assert!(
            result.is_err(),
            "publisher.max_buffered_body_bytes = 0 must fail config validation"
        );
    }

    #[test]
    fn test_disabled_integration_does_not_register() {
        use crate::integrations::testlight::TestlightConfig;
        use serde_json::json;

        let mut settings = create_test_settings();
        settings
            .integrations
            .insert_config(
                "testlight",
                &json!({
                    "enabled": false,
                    "endpoint": "https://testlight.test/auction",
                    "rewrite_scripts": true,
                }),
            )
            .expect("should insert integration config");

        let config = settings
            .integration_config::<TestlightConfig>("testlight")
            .expect("integration parsing should succeed");

        assert!(config.is_none(), "Disabled integrations should be skipped");
    }

    #[test]
    fn disabled_integration_can_omit_enabled_required_fields_and_skip_semantic_validation() {
        let mut settings = create_test_settings();
        settings
            .integrations
            .insert_config(
                "gpt",
                &json!({
                    "enabled": false,
                }),
            )
            .expect("should insert GPT config");

        let config = settings
            .integration_config::<GptConfig>("gpt")
            .expect("minimal disabled GPT config should be ignored");
        assert!(config.is_none(), "disabled GPT config should be skipped");
        IntegrationRegistry::with_plan(
            &settings,
            Arc::new(
                crate::auction::compile_auction_plan(&settings)
                    .expect("should compile auction plan"),
            ),
        )
        .expect("disabled invalid integration config should not fail registry startup");
    }

    #[test]
    fn minimal_disabled_prebid_deserializes_without_enabled_only_validation() {
        let mut settings = create_test_settings();
        settings
            .integrations
            .insert_config(
                "prebid",
                &json!({
                    "enabled": false,
                }),
            )
            .expect("should insert prebid config");

        let config = settings
            .integration_config::<PrebidIntegrationConfig>("prebid")
            .expect("disabled prebid config should be ignored");
        assert!(config.is_none(), "disabled prebid config should be skipped");
        IntegrationRegistry::with_plan(
            &settings,
            Arc::new(
                crate::auction::compile_auction_plan(&settings)
                    .expect("should compile auction plan"),
            ),
        )
        .expect("disabled default-enabled prebid config should not fail registry startup");
        build_orchestrator(&settings)
            .expect("minimal disabled prebid config should not fail orchestrator startup");
    }

    #[test]
    fn disabled_removed_prebid_and_aps_fields_are_rejected() {
        for (integration_id, removed_field) in [("prebid", "server_url"), ("aps", "account_id")] {
            let mut settings = create_test_settings();
            settings
                .integrations
                .insert_config(
                    integration_id,
                    &json!({
                        "enabled": false,
                        (removed_field): "removed-value",
                    }),
                )
                .expect("should insert removed integration config field");

            let error = match integration_id {
                "prebid" => settings
                    .integration_config::<PrebidIntegrationConfig>(integration_id)
                    .expect_err("should reject removed disabled Prebid field"),
                "aps" => settings
                    .integration_config::<crate::integrations::aps::ApsConfig>(integration_id)
                    .expect_err("should reject removed disabled APS field"),
                _ => unreachable!("test integration ID should be known"),
            };
            assert!(
                format!("{error:?}").contains(removed_field),
                "should identify removed field `{removed_field}`: {error:?}"
            );
        }
    }

    #[test]
    fn enabled_invalid_integration_fails_registry_startup() {
        let mut settings = create_test_settings();
        settings
            .integrations
            .insert_config(
                "gpt",
                &json!({
                    "enabled": true,
                    "script_url": "not a url",
                }),
            )
            .expect("should insert GPT config");

        let err = match IntegrationRegistry::with_plan(
            &settings,
            Arc::new(
                crate::auction::compile_auction_plan(&settings)
                    .expect("should compile auction plan"),
            ),
        ) {
            Ok(_) => panic!("enabled invalid integration should fail registry startup"),
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("Integration 'gpt'"),
            "should identify the invalid integration config"
        );
    }

    /// Verifies that `from_toml` does NOT read environment variables.
    /// The runtime path should only use the pre-built TOML.
    #[test]
    fn test_from_toml_ignores_env_vars() {
        let toml_str = crate_test_settings_str();

        temp_env::with_var(
            format!(
                "{}{}PUBLISHER{}DOMAIN",
                ENVIRONMENT_VARIABLE_PREFIX,
                ENVIRONMENT_VARIABLE_SEPARATOR,
                ENVIRONMENT_VARIABLE_SEPARATOR,
            ),
            Some("env-override.com"),
            || {
                let settings = Settings::from_toml(&toml_str).expect("should parse");
                assert_eq!(
                    settings.publisher.domain, "test-publisher.com",
                    "from_toml should ignore env vars"
                );
            },
        );
    }

    #[test]
    fn rewrite_policy_matches_exclude_patterns_case_insensitively() {
        let mut rewrite = Rewrite::default();
        rewrite
            .exclude_domains
            .extend(["cdn.example.com", "*.example.org"].map(str::to_owned));

        for (host, expected) in [
            ("cdn.example.com", false),
            ("CDN.EXAMPLE.COM", false),
            ("example.org", false),
            ("a.b.example.org", false),
            ("evil-example.org", true),
            ("example.org.evil.example.net", true),
            ("sub.cdn.example.com", true),
            ("other.example.com", true),
        ] {
            assert_eq!(
                rewrite.should_proxy_asset(host),
                expected,
                "should_proxy_asset(`{host}`) should be {expected}"
            );
            assert_eq!(
                rewrite.should_wrap_click(host),
                expected,
                "should_wrap_click(`{host}`) should be {expected}"
            );
        }
    }

    #[test]
    fn rewrite_normalize_trims_lowercases_and_drops_inert_exclude_entries() {
        let mut rewrite = Rewrite::default();
        rewrite
            .exclude_domains
            .extend(["  CDN.Example.com ", "", "*", "*.Example.ORG"].map(str::to_owned));

        rewrite.normalize();

        assert_eq!(
            rewrite.exclude_domains,
            vec!["cdn.example.com".to_owned(), "*.example.org".to_owned()],
            "should trim, lowercase, and drop empty and bare `*` entries"
        );
    }

    #[test]
    fn rewrite_exclude_domains_match_mixed_case_entries_from_toml() {
        let toml_str = crate_test_settings_str()
            + r#"
            [rewrite]
            exclude_domains = ["CDN.Example.com"]
            "#;

        let settings = Settings::from_toml(&toml_str).expect("should parse valid TOML");

        assert!(
            !settings.rewrite.should_proxy_asset("cdn.example.com"),
            "should exclude a host whose config entry was written in mixed case"
        );
    }

    #[test]
    fn settings_load_normalizes_rewrite_exclude_domains() {
        let toml_str = crate_test_settings_str()
            + r#"
            [rewrite]
            exclude_domains = ["  CDN.Example.com ", "*", ""]
            "#;

        let settings = Settings::from_toml(&toml_str).expect("should parse valid TOML");

        assert_eq!(
            settings.rewrite.exclude_domains,
            vec!["cdn.example.com".to_owned()],
            "should trim, lowercase, and drop inert entries when settings load"
        );
    }

    #[test]
    fn rewrite_should_proxy_asset_honors_include_list() {
        let mut rewrite = Rewrite::default();
        rewrite
            .include_domains
            .extend(["*.example.com", "img.example.net", "*.UPPER.Example.org"].map(str::to_owned));
        rewrite
            .exclude_domains
            .push("blocked.example.com".to_owned());

        for (host, expected) in [
            ("example.com", true),
            ("a.b.example.com", true),
            ("img.example.net", true),
            ("IMG.EXAMPLE.NET", true),
            ("cdn.upper.example.org", true),
            ("evil-example.com", false),
            ("cdn.example.org", false),
            ("blocked.example.com", false),
        ] {
            assert_eq!(
                rewrite.should_proxy_asset(host),
                expected,
                "should_proxy_asset(`{host}`) should be {expected}"
            );
        }
        for host in ["cdn.example.org", "evil-example.com", "example.com"] {
            assert!(
                rewrite.should_wrap_click(host),
                "should wrap click for `{host}` regardless of include_domains"
            );
        }
        assert!(
            !rewrite.should_wrap_click("blocked.example.com"),
            "should not wrap a click to an excluded host"
        );
    }

    #[test]
    fn rewrite_exclude_domains_keep_entries_that_never_match() {
        let toml_str = crate_test_settings_str()
            + r#"
            [rewrite]
            exclude_domains = ["https://cdn.example.com", "cdn.example.com:443", "[2001:0db8::1]"]
            "#;

        let settings = Settings::from_toml(&toml_str)
            .expect("should load inert exclude_domains entries with a warning");

        assert_eq!(
            settings.rewrite.exclude_domains,
            vec![
                "https://cdn.example.com".to_owned(),
                "cdn.example.com:443".to_owned(),
                "[2001:0db8::1]".to_owned(),
            ],
            "should keep inert exclude_domains entries unchanged"
        );
    }

    #[test]
    fn rewrite_exclude_domains_warnings_omit_raw_values() {
        let sentinel = "example-secret-sentinel";
        let malformed = format!("https://example-user:{sentinel}@ads.example.com/path\u{7}");
        let toml_str = crate_test_settings_str()
            + r#"
            [rewrite]
            exclude_domains = ["", "cdn.example.com", "https://example-user:example-secret-sentinel@ads.example.com/path\u0007"]
            "#;
        let configured: Vec<String> = vec![
            String::new(),
            "cdn.example.com".to_owned(),
            malformed.clone(),
        ];

        let (normalized, warnings) = Rewrite::normalized_exclude_domains(&configured);
        let settings = Settings::from_toml(&toml_str)
            .expect("should load a malformed exclude_domains entry with a warning");

        assert_eq!(
            warnings,
            vec![
                "rewrite.exclude_domains: removed empty or bare \"*\" entries, which never match a host"
                    .to_owned(),
                "rewrite.exclude_domains[2] never matches a URL host (not a valid URL host); the entry is kept"
                    .to_owned(),
            ],
            "should name the malformed entry by its index counted before the empty entry is dropped"
        );
        assert_eq!(
            normalized,
            vec!["cdn.example.com".to_owned(), malformed.to_ascii_lowercase()],
            "should drop the empty entry and keep the malformed one"
        );
        assert!(
            warnings
                .iter()
                .all(|warning| !warning.contains(sentinel) && !warning.contains("ads.example.com")),
            "should omit the credential sentinel and raw value from warnings"
        );
        assert_eq!(
            settings.rewrite.exclude_domains,
            vec!["cdn.example.com".to_owned(), malformed.to_ascii_lowercase()],
            "should keep the malformed entry as an inert pattern"
        );
    }

    #[test]
    fn rewrite_exclude_domains_flag_only_entries_that_never_match() {
        for entry in [
            "https://cdn.example.com",
            "cdn.example.com:443",
            "[2001:0db8::1]",
            "cdn.*.example.com",
            ".example.com",
            "bücher.example",
        ] {
            assert!(
                Rewrite::check_exclude_domain(entry).is_err(),
                "should flag `{entry}`, which never matches a URL host"
            );
        }
        for entry in [
            "blocked.example.com.",
            "ads_cdn.example.com",
            "*.192.0.2.1",
            "*.example.com",
            "[::1]",
        ] {
            assert!(
                Rewrite::check_exclude_domain(entry).is_ok(),
                "should not flag `{entry}`, which matches a URL host"
            );
        }
    }

    #[test]
    fn rewrite_include_domains_report_the_bad_entry_and_reason() {
        let err = validate_include_domains(&[
            "assets.example.com".to_owned(),
            "https://example-user:example-secret@cdn.example.com/path".to_owned(),
        ])
        .expect_err("should reject an entry with a scheme and credentials");

        let params = format!("{:?}", err.params);
        let message = err.message.expect("should set a message").into_owned();
        assert!(
            message.contains("rewrite.include_domains[1]") && message.contains("character outside"),
            "should name the bad entry by index and give the reason: {message}"
        );
        assert!(
            !message.contains("example-secret") && !params.contains("example-secret"),
            "should keep the raw value out of the message and params: {message} {params}"
        );
    }

    #[test]
    fn rewrite_include_domains_report_non_ascii_entries_by_index() {
        let err = validate_include_domains(&[
            "assets.example.com".to_owned(),
            "bücher.example".to_owned(),
        ])
        .expect_err("should reject a non-ASCII entry");

        let params = format!("{:?}", err.params);
        let message = err.message.expect("should set a message").into_owned();
        assert!(
            message.contains("rewrite.include_domains[1] is not ASCII"),
            "should name the non-ASCII entry by index: {message}"
        );
        assert!(
            !message.contains("bücher") && !params.contains("bücher"),
            "should keep the raw value out of the message and params: {message} {params}"
        );
    }

    #[test]
    fn rewrite_include_domains_are_normalized_from_toml() {
        let toml_str = crate_test_settings_str()
            + r#"
            [rewrite]
            include_domains = ["*.CDN.Example.com", "  img.example.net "]
            "#;

        let settings = Settings::from_toml(&toml_str).expect("should parse valid TOML");

        assert_eq!(
            settings.rewrite.include_domains,
            vec!["*.cdn.example.com".to_owned(), "img.example.net".to_owned()],
            "should trim and lowercase include_domains entries"
        );
    }

    fn include_domains_toml(entry: &str) -> String {
        crate_test_settings_str() + &format!("\n[rewrite]\ninclude_domains = [\"{entry}\"]\n")
    }

    #[test]
    fn rewrite_include_domains_reject_malformed_entries() {
        for entry in [
            "",
            "   ",
            "*",
            "*.",
            "cdn.*.example.com",
            "**.example.com",
            "https://cdn.example.com",
            "cdn.example.com:443",
            "cdn.example.com/x",
            ".example.com",
            "example.com.",
            "cdn..example.com",
            "cdn example.com",
            "0xc0000201",
            "::1",
            "[::1",
            "[2001:0db8::1]",
            "[::ffff:192.0.2.1]",
            "xn--zz.example",
            "*.192.0.2.1",
            "192.0.2",
            "256.0.2.1",
        ] {
            let result = Settings::from_toml(&include_domains_toml(entry));

            let err = result.expect_err(&format!("should reject include_domains entry `{entry}`"));
            assert!(
                format!("{err:?}").contains("invalid_rewrite_include_domain"),
                "should report `{entry}` as an invalid include_domains entry: {err:?}"
            );
        }
    }

    #[test]
    fn rewrite_include_domains_reject_non_ascii_entries_with_a_punycode_hint() {
        for entry in ["bücher.example", "*.bücher.example"] {
            let result = Settings::from_toml(&include_domains_toml(entry));

            let err = result.expect_err(&format!("should reject non-ASCII entry `{entry}`"));
            assert!(
                format!("{err:?}").contains("non_ascii_rewrite_include_domain"),
                "should report `{entry}` as non-ASCII: {err:?}"
            );
        }
    }

    #[test]
    fn rewrite_include_domains_accept_hosts_and_ip_literals() {
        for entry in [
            "cdn.example.com",
            "*.example.com",
            "xn--bcher-kva.example",
            "cdn_assets.example.com",
            "0xproxy",
            "*.0xproxy",
            "a.0xcdn",
            "192.0.2.1",
            "[2001:db8::1]",
            "[::1]",
            "[::ffff:c000:201]",
        ] {
            let settings =
                Settings::from_toml(&include_domains_toml(entry)).unwrap_or_else(|err| {
                    panic!("should accept include_domains entry `{entry}`: {err:?}")
                });

            assert_eq!(
                settings.rewrite.include_domains,
                vec![entry.to_owned()],
                "should keep accepted entry `{entry}` as written"
            );
        }
    }

    #[test]
    fn rewrite_include_domains_default_to_empty() {
        let settings = create_test_settings();

        assert!(
            settings.rewrite.include_domains.is_empty(),
            "should default include_domains to an empty list"
        );
    }

    #[test]
    fn test_auction_creative_processing_defaults_when_omitted() {
        let toml_str = crate_test_settings_str()
            + r#"
            [auction]
            enabled = true
            "#;

        let settings = Settings::from_toml(&toml_str).expect("should parse valid TOML");

        assert!(
            settings.auction.rewrite_creatives,
            "creative rewriting stays enabled when the setting is omitted"
        );
        assert!(
            !settings.auction.sanitize_creatives,
            "creative sanitization is opt-in when the setting is omitted"
        );
        assert_eq!(
            settings.auction.rewrite_clicks, None,
            "click rewriting stays unset when the setting is omitted"
        );
    }

    #[test]
    fn test_auction_rewrite_clicks_accepts_explicit_values() {
        for value in [true, false] {
            let toml_str = crate_test_settings_str()
                + &format!(
                    r#"
            [auction]
            enabled = true
            rewrite_clicks = {value}
            "#
                );

            let settings = Settings::from_toml(&toml_str).expect("should parse valid TOML");

            assert_eq!(
                settings.auction.rewrite_clicks,
                Some(value),
                "should parse explicit rewrite_clicks = {value}"
            );
        }
    }

    #[test]
    fn test_auction_rewrite_creatives_accepts_explicit_false() {
        let toml_str = crate_test_settings_str()
            + r#"
            [auction]
            enabled = true
            rewrite_creatives = false
            "#;

        let settings = Settings::from_toml(&toml_str).expect("should parse valid TOML");

        assert!(
            !settings.auction.rewrite_creatives,
            "should disable creative rewriting when explicitly configured"
        );
    }

    #[test]
    fn test_auction_allowed_context_keys_defaults_to_empty() {
        let settings = create_test_settings();
        assert!(
            settings.auction.allowed_context_keys.is_empty(),
            "Default allowed_context_keys should be empty (secure-by-default)"
        );
    }

    #[test]
    fn test_auction_allowed_context_keys_from_toml() {
        let toml_str = crate_test_settings_str()
            + r#"
            [auction]
            enabled = true
            allowed_context_keys = ["permutive_segments", "lockr_ids"]
            "#;
        let settings = Settings::from_toml(&toml_str).expect("should parse valid TOML");
        assert_eq!(
            settings.auction.allowed_context_keys,
            BTreeSet::from(["permutive_segments".to_string(), "lockr_ids".to_string()])
        );
    }

    #[test]
    fn test_auction_empty_allowed_context_keys_blocks_all() {
        let toml_str = crate_test_settings_str()
            + r#"
            [auction]
            enabled = true
            allowed_context_keys = []
            "#;
        let settings = Settings::from_toml(&toml_str).expect("should parse valid TOML");
        assert!(
            settings.auction.allowed_context_keys.is_empty(),
            "Empty allowed_context_keys should be respected (blocks all keys)"
        );
    }

    // --- Proxy::normalize ---

    #[test]
    fn proxy_normalize_trims_and_lowercases() {
        let mut proxy = Proxy {
            certificate_check: true,
            allowed_domains: vec![
                "  AD.EXAMPLE.COM  ".to_string(),
                "*.Example.Org".to_string(),
            ],
            asset_routes: vec![],
            ..Proxy::default()
        };
        proxy.normalize();
        assert_eq!(
            proxy.allowed_domains,
            vec!["ad.example.com".to_string(), "*.example.org".to_string()],
            "should trim and lowercase each entry"
        );
    }

    #[test]
    fn proxy_normalize_drops_empty_and_whitespace_entries() {
        let mut proxy = Proxy {
            certificate_check: true,
            allowed_domains: vec![
                "example.com".to_string(),
                "   ".to_string(),
                "".to_string(),
                "cdn.example.com".to_string(),
            ],
            asset_routes: vec![],
            ..Proxy::default()
        };
        proxy.normalize();
        assert_eq!(
            proxy.allowed_domains,
            vec!["example.com".to_string(), "cdn.example.com".to_string()],
            "should drop blank and whitespace-only entries"
        );
    }

    #[test]
    fn proxy_normalize_removes_bare_wildcard() {
        let mut proxy = Proxy {
            certificate_check: true,
            allowed_domains: vec!["*".to_string(), "tracker.com".to_string()],
            asset_routes: vec![],
            ..Proxy::default()
        };
        proxy.normalize();
        assert_eq!(
            proxy.allowed_domains,
            vec!["tracker.com".to_string()],
            "should remove bare \"*\" (invalid pattern that blocks all traffic)"
        );
    }

    #[test]
    fn proxy_normalize_bare_wildcard_alone_yields_open_mode() {
        let mut proxy = Proxy {
            certificate_check: true,
            allowed_domains: vec!["*".to_string()],
            asset_routes: vec![],
            ..Proxy::default()
        };
        proxy.normalize();
        assert!(
            proxy.allowed_domains.is_empty(),
            "bare \"*\" alone should normalize to empty list (open mode)"
        );
    }

    #[test]
    fn proxy_normalize_all_blank_yields_empty_list() {
        let mut proxy = Proxy {
            certificate_check: true,
            allowed_domains: vec!["  ".to_string(), "\t".to_string()],
            asset_routes: vec![],
            ..Proxy::default()
        };
        proxy.normalize();
        assert!(
            proxy.allowed_domains.is_empty(),
            "all-blank list should normalize to empty (open mode)"
        );
    }

    #[test]
    fn proxy_normalize_trims_asset_routes() {
        let mut proxy = Proxy {
            certificate_check: true,
            allowed_domains: vec![],
            asset_routes: vec![ProxyAssetRoute {
                prefix: "  /.images/  ".to_string(),
                origin_url: "  https://assets.example.com  ".to_string(),
                ..Default::default()
            }],
            ..Proxy::default()
        };
        proxy.normalize();
        assert_eq!(
            proxy.asset_routes[0].prefix, "/.images/",
            "should trim asset-route prefix"
        );
        assert_eq!(
            proxy.asset_routes[0].origin_url, "https://assets.example.com",
            "should trim asset-route origin_url"
        );
    }

    #[test]
    fn proxy_normalize_trims_asset_route_rewrite_fields() {
        let mut proxy = Proxy {
            certificate_check: true,
            allowed_domains: vec![],
            asset_routes: vec![ProxyAssetRoute {
                prefix: "/.images/".to_string(),
                origin_url: "https://assets.example.com".to_string(),
                path_pattern: Some("  ^/(.*)$  ".to_string()),
                target_path: Some("  /rewritten/$1  ".to_string()),
                ..Default::default()
            }],
            ..Proxy::default()
        };
        proxy.normalize();

        assert_eq!(
            proxy.asset_routes[0].path_pattern.as_deref(),
            Some("^/(.*)$"),
            "should trim asset-route path_pattern"
        );
        assert_eq!(
            proxy.asset_routes[0].target_path.as_deref(),
            Some("/rewritten/$1"),
            "should trim asset-route target_path"
        );
    }

    #[test]
    fn proxy_asset_route_rewrite_fields_parse_from_toml() {
        let toml_str = crate_test_settings_str()
            + r#"
            [proxy]

            [[proxy.asset_routes]]
            prefix = "/.image/"
            origin_url = "https://assets.example.com"
            path_pattern = "^/\\.image/(.*)/[^/]+\\.([^/.]+)$"
            target_path = "/image/upload/$1.$2"
            "#;
        let settings = Settings::from_toml(&toml_str).expect("should parse asset route rewrite");
        let route = settings
            .asset_route_for_path("/.image/options/id/example.jpg")
            .expect("should match configured asset route");

        assert_eq!(
            route.path_pattern.as_deref(),
            Some(r"^/\.image/(.*)/[^/]+\.([^/.]+)$"),
            "should preserve the configured rewrite pattern"
        );
        assert_eq!(
            route.target_path.as_deref(),
            Some("/image/upload/$1.$2"),
            "should preserve the configured replacement"
        );
    }

    #[test]
    fn proxy_asset_route_auth_and_image_optimizer_parse_from_toml() {
        let toml_str = crate_test_settings_str()
            + r#"
            [image_optimizer.profile_sets.default_images]
            base_params = "quality=70&resize-filter=bicubic"
            default_profile = "default"
            unknown_profile = "use_default"

            [image_optimizer.profile_sets.default_images.profiles]
            default = "width=1920"
            medium = "format=auto&width=828"

            [image_optimizer.profile_sets.default_images.aspect_ratios]
            allowed = ["1-1", "16-9"]
            profiles = ["medium"]

            [image_optimizer.profile_sets.default_images.crop_offsets]
            enabled = true
            buckets = [10, 30, 50, 70, 90]
            default = 50

            [proxy]

            [[proxy.asset_routes]]
            prefix = "/.image/"
            origin_url = "https://bucket.s3.us-east-1.amazonaws.com"

            [proxy.asset_routes.auth]
            type = "s3_sigv4"
            region = "us-east-1"
            origin_query = "strip"

            [proxy.asset_routes.image_optimizer]
            enabled = true
            region = "us_east"
            profile_set = "default_images"
            "#;

        let settings = Settings::from_toml(&toml_str)
            .expect("should parse S3 auth and image optimizer asset route");
        let route = settings
            .asset_route_for_path("/.image/id/example.jpg")
            .expect("should match configured route");
        assert!(route.image_optimizer_enabled());
        assert_eq!(route.origin_query_policy(), OriginQueryPolicy::Strip);
        match route.auth.as_ref().expect("should configure route auth") {
            AssetOriginAuth::S3SigV4(config) => {
                assert_eq!(config.region, "us-east-1");
                assert_eq!(config.secret_store, None);
                assert_eq!(config.access_key_id.expose(), "access_key_id");
                assert_eq!(config.secret_access_key.expose(), "secret_access_key");
            }
        }
    }

    #[test]
    fn proxy_asset_route_validation_rejects_s3_sigv4_http_origin_url() {
        let toml_str = crate_test_settings_str()
            + r#"
            [proxy]

            [[proxy.asset_routes]]
            prefix = "/.images/"
            origin_url = "http://bucket.s3.us-east-1.amazonaws.com"

            [proxy.asset_routes.auth]
            type = "s3_sigv4"
            region = "us-east-1"
            "#;

        let err = Settings::from_toml(&toml_str)
            .expect_err("should reject cleartext S3 SigV4 origin URLs");

        assert!(
            format!("{err:?}").contains("must use https when auth type is s3_sigv4"),
            "should mention the S3 SigV4 HTTPS requirement: {err:?}"
        );
    }

    #[test]
    fn proxy_asset_route_validation_rejects_invalid_s3_regions() {
        for region in ["us east 1", "us/east/1", "US-EAST-1", "us-east-\\n1"] {
            let toml_str = crate_test_settings_str()
                + &format!(
                    r#"
            [proxy]

            [[proxy.asset_routes]]
            prefix = "/.images/"
            origin_url = "https://bucket.s3.us-east-1.amazonaws.com"

            [proxy.asset_routes.auth]
            type = "s3_sigv4"
            region = "{region}"
            "#
                );

            let err = Settings::from_toml(&toml_str)
                .expect_err("should reject malformed S3 region values");

            assert!(
                format!("{err:?}").contains("region must contain only lowercase letters"),
                "should mention the S3 region character policy for {region:?}: {err:?}"
            );
        }
    }

    #[test]
    fn proxy_asset_route_validation_rejects_unknown_s3_auth_fields() {
        let toml_str = crate_test_settings_str()
            + r#"
            [proxy]

            [[proxy.asset_routes]]
            prefix = "/.images/"
            origin_url = "https://bucket.s3.us-east-1.amazonaws.com"

            [proxy.asset_routes.auth]
            type = "s3_sigv4"
            region = "us-east-1"
            secret_access_key_name = "secret_access_key"
            "#;

        let err = Settings::from_toml(&toml_str)
            .expect_err("should reject unknown S3 auth config fields");

        assert!(
            format!("{err:?}").contains("secret_access_key_name"),
            "should mention the unknown S3 auth field: {err:?}"
        );
    }

    #[test]
    fn proxy_asset_route_validation_rejects_invalid_image_optimizer_regions() {
        let toml_str = crate_test_settings_str()
            + r#"
            [image_optimizer.profile_sets.default_images]
            base_params = "quality=70"
            default_profile = "default"

            [image_optimizer.profile_sets.default_images.profiles]
            default = "width=1920"

            [proxy]

            [[proxy.asset_routes]]
            prefix = "/.image/"
            origin_url = "https://assets.example.com"

            [proxy.asset_routes.image_optimizer]
            enabled = true
            region = "us-east-2"
            profile_set = "default_images"
            "#;

        let err = Settings::from_toml(&toml_str)
            .expect_err("should reject unsupported Image Optimizer regions");

        assert!(
            format!("{err:?}").contains("image_optimizer region `us-east-2` is not supported"),
            "should mention the unsupported Image Optimizer region: {err:?}"
        );
    }

    fn assert_image_optimizer_key_collision(toml: &str, expected_fragments: &[&str]) {
        let raw: Settings = toml::from_str(toml).expect("should deserialize unnormalized settings");
        let value = serde_json::to_value(raw).expect("should serialize unnormalized settings");
        let mut messages = Vec::new();

        for result in [Settings::from_toml(toml), Settings::from_json_value(value)] {
            let error = result.expect_err("should reject colliding image optimizer keys");
            assert!(
                matches!(
                    error.current_context(),
                    TrustedServerError::Configuration { .. }
                ),
                "should return a configuration error"
            );
            let message = error.to_string();
            for expected in expected_fragments {
                assert!(
                    message.contains(expected),
                    "should identify the collision with {expected:?}: {message}"
                );
            }
            messages.push(message);
        }
        assert_eq!(messages[0], messages[1], "should report a stable collision");
    }

    #[test]
    fn image_optimizer_rejects_profile_keys_that_collide_after_trimming() {
        for (first, second, second_params) in [
            ("medium", " medium", "width=200"),
            ("medium ", "\tmedium", "width=200"),
            (" medium ", "medium", "width=100"),
        ] {
            let toml = format!(
                "{}\n[image_optimizer.profile_sets.default_images]\n\
                 default_profile = \"medium\"\n\
                 [image_optimizer.profile_sets.default_images.profiles]\n\
                 {first:?} = \"width=100\"\n{second:?} = {second_params:?}\n",
                crate_test_settings_str()
            );
            assert_image_optimizer_key_collision(
                &toml,
                &[
                    "image_optimizer.profile_sets",
                    "default_images",
                    "profiles",
                    "collide after trimming",
                    &format!("{first:?}"),
                    &format!("{second:?}"),
                    "\"medium\"",
                ],
            );
        }
    }

    #[test]
    fn image_optimizer_rejects_profile_set_keys_that_collide_after_trimming() {
        for (first, second, second_params) in [
            ("default_images", " default_images", "width=200"),
            ("default_images ", "\tdefault_images", "width=200"),
            (" default_images ", "default_images", "width=100"),
        ] {
            let toml = format!(
                "{}\n[image_optimizer.profile_sets.{first:?}.profiles]\n\
                 default = \"width=100\"\n\
                 [image_optimizer.profile_sets.{second:?}.profiles]\n\
                 default = {second_params:?}\n",
                crate_test_settings_str()
            );
            assert_image_optimizer_key_collision(
                &toml,
                &[
                    "image_optimizer.profile_sets",
                    "collide after trimming",
                    &format!("{first:?}"),
                    &format!("{second:?}"),
                    "\"default_images\"",
                ],
            );
        }
    }

    #[test]
    fn image_optimizer_reports_first_profile_key_collision_in_stable_set_order() {
        let toml = crate_test_settings_str()
            + r#"
            [image_optimizer.profile_sets." alpha_images ".profiles]
            medium = "width=100"
            " medium" = "width=200"

            [image_optimizer.profile_sets.zeta_images.profiles]
            medium = "width=300"
            " medium" = "width=400"
            "#;

        for _ in 0..32 {
            assert_image_optimizer_key_collision(
                &toml,
                &[
                    r#"image_optimizer.profile_sets." alpha_images ".profiles keys " medium" and "medium" collide after trimming to "medium""#,
                ],
            );
        }
    }

    #[test]
    fn image_optimizer_normalization_preserves_non_colliding_configuration() {
        let toml = crate_test_settings_str()
            + r#"
            [image_optimizer.profile_sets." default_images "]
            base_params = " quality=70 "
            default_profile = " medium "
            profile_param = " profile "
            aspect_ratio_param = " ratio "
            debug_param = " debug "

            [image_optimizer.profile_sets." default_images ".profiles]
            " medium " = " width=100 "
            large = "width=200"
            "" = "ignored"
            " " = "also ignored"

            [image_optimizer.profile_sets." default_images ".aspect_ratios]
            allowed = [" 1-1 ", ""]
            profiles = [" medium ", ""]

            [image_optimizer.profile_sets." default_images ".crop_offsets]
            x_param = " x "
            y_param = " y "
            buckets = [90, 10, 10]

            [image_optimizer.profile_sets.other_images.profiles]
            medium = "width=300"
            default = "width=400"

            [image_optimizer.profile_sets."".profiles]
            default = "ignored"
            " default " = "also ignored"

            [image_optimizer.profile_sets." "]

            [[proxy.asset_routes]]
            prefix = "/images/"
            origin_url = "https://assets.example.com"

            [proxy.asset_routes.image_optimizer]
            region = " us_east "
            profile_set = " default_images "
            "#;
        let raw: Settings =
            toml::from_str(&toml).expect("should deserialize unnormalized settings");
        let value = serde_json::to_value(raw).expect("should serialize unnormalized settings");

        for result in [Settings::from_toml(&toml), Settings::from_json_value(value)] {
            let settings = result.expect("should accept non-colliding keys");
            assert_eq!(
                settings.image_optimizer.profile_sets.len(),
                2,
                "should discard empty profile-set names"
            );
            let profile_set = &settings.image_optimizer.profile_sets["default_images"];
            assert_eq!(
                profile_set.base_params, "quality=70",
                "should trim base parameters"
            );
            assert_eq!(
                profile_set.default_profile, "medium",
                "should trim the default profile reference"
            );
            assert_eq!(
                profile_set.profile_param, "profile",
                "should trim the profile query parameter name"
            );
            assert_eq!(
                profile_set.aspect_ratio_param, "ratio",
                "should trim the aspect ratio query parameter name"
            );
            assert_eq!(
                profile_set.debug_param, "debug",
                "should trim the debug query parameter name"
            );
            assert_eq!(
                profile_set.profiles.len(),
                2,
                "should discard empty profile names"
            );
            assert_eq!(
                profile_set.profiles["medium"], "width=100",
                "should trim profile keys and values"
            );
            assert_eq!(
                profile_set.profiles["large"], "width=200",
                "should preserve unpadded profile keys and values"
            );
            assert_eq!(
                settings.image_optimizer.profile_sets["other_images"].profiles["medium"],
                "width=300",
                "should allow the same profile name in distinct sets"
            );
            let ratios = profile_set
                .aspect_ratios
                .as_ref()
                .expect("should retain ratios");
            assert_eq!(
                ratios.allowed,
                ["1-1"],
                "should trim allowed aspect ratios and discard empty entries"
            );
            assert_eq!(
                ratios.profiles,
                ["medium"],
                "should trim aspect ratio profile references and discard empty entries"
            );
            let offsets = profile_set
                .crop_offsets
                .as_ref()
                .expect("should retain offsets");
            assert_eq!(
                offsets.x_param, "x",
                "should trim the horizontal crop offset parameter name"
            );
            assert_eq!(
                offsets.y_param, "y",
                "should trim the vertical crop offset parameter name"
            );
            assert_eq!(
                offsets.buckets,
                [10, 90],
                "should sort and deduplicate crop offset buckets"
            );
            let route = settings.proxy.asset_routes[0]
                .image_optimizer
                .as_ref()
                .expect("should retain the route's image optimizer");
            assert_eq!(
                route.region, "us_east",
                "should trim the image optimizer region"
            );
            assert_eq!(
                route.profile_set, "default_images",
                "should trim the route's profile-set reference"
            );
        }
    }

    #[test]
    fn image_optimizer_validation_rejects_unknown_aspect_ratio_profile() {
        let toml_str = crate_test_settings_str()
            + r#"
            [image_optimizer.profile_sets.default_images]
            default_profile = "default"

            [image_optimizer.profile_sets.default_images.profiles]
            default = "width=1920"

            [image_optimizer.profile_sets.default_images.aspect_ratios]
            allowed = ["1-1"]
            profiles = ["missing"]
            "#;

        let err = Settings::from_toml(&toml_str)
            .expect_err("should reject aspect-ratio profiles that are not defined");
        assert!(
            format!("{err:?}").contains("aspect ratio profile `missing` is not defined"),
            "should mention the unknown aspect-ratio profile: {err:?}"
        );
    }

    #[test]
    fn proxy_asset_route_image_optimizer_env_accepts_nested_bool_strings_and_arrays() {
        let toml_str = crate_test_settings_str();
        let separator = ENVIRONMENT_VARIABLE_SEPARATOR;
        let vars = [
            (
                format!(
                    "{ENVIRONMENT_VARIABLE_PREFIX}{separator}PROXY{separator}ASSET_ROUTES{separator}0{separator}PREFIX"
                ),
                Some("/.image/"),
            ),
            (
                format!(
                    "{ENVIRONMENT_VARIABLE_PREFIX}{separator}PROXY{separator}ASSET_ROUTES{separator}0{separator}ORIGIN_URL"
                ),
                Some("https://bucket.s3.us-west-2.amazonaws.com"),
            ),
            (
                format!(
                    "{ENVIRONMENT_VARIABLE_PREFIX}{separator}PROXY{separator}ASSET_ROUTES{separator}0{separator}AUTH{separator}TYPE"
                ),
                Some("s3_sigv4"),
            ),
            (
                format!(
                    "{ENVIRONMENT_VARIABLE_PREFIX}{separator}PROXY{separator}ASSET_ROUTES{separator}0{separator}AUTH{separator}REGION"
                ),
                Some("us-west-2"),
            ),
            (
                format!(
                    "{ENVIRONMENT_VARIABLE_PREFIX}{separator}PROXY{separator}ASSET_ROUTES{separator}0{separator}AUTH{separator}ORIGIN_QUERY"
                ),
                Some("strip"),
            ),
            (
                format!(
                    "{ENVIRONMENT_VARIABLE_PREFIX}{separator}PROXY{separator}ASSET_ROUTES{separator}0{separator}IMAGE_OPTIMIZER{separator}ENABLED"
                ),
                Some("true"),
            ),
            (
                format!(
                    "{ENVIRONMENT_VARIABLE_PREFIX}{separator}PROXY{separator}ASSET_ROUTES{separator}0{separator}IMAGE_OPTIMIZER{separator}REGION"
                ),
                Some("us_west"),
            ),
            (
                format!(
                    "{ENVIRONMENT_VARIABLE_PREFIX}{separator}PROXY{separator}ASSET_ROUTES{separator}0{separator}IMAGE_OPTIMIZER{separator}PROFILE_SET"
                ),
                Some("default_images"),
            ),
            (
                format!(
                    "{ENVIRONMENT_VARIABLE_PREFIX}{separator}IMAGE_OPTIMIZER{separator}PROFILE_SETS{separator}DEFAULT_IMAGES{separator}BASE_PARAMS"
                ),
                Some("quality=70&resize-filter=bicubic"),
            ),
            (
                format!(
                    "{ENVIRONMENT_VARIABLE_PREFIX}{separator}IMAGE_OPTIMIZER{separator}PROFILE_SETS{separator}DEFAULT_IMAGES{separator}DEFAULT_PROFILE"
                ),
                Some("w828"),
            ),
            (
                format!(
                    "{ENVIRONMENT_VARIABLE_PREFIX}{separator}IMAGE_OPTIMIZER{separator}PROFILE_SETS{separator}DEFAULT_IMAGES{separator}PROFILES{separator}W828"
                ),
                Some("format=auto&width=828"),
            ),
            (
                format!(
                    "{ENVIRONMENT_VARIABLE_PREFIX}{separator}IMAGE_OPTIMIZER{separator}PROFILE_SETS{separator}DEFAULT_IMAGES{separator}PROFILES{separator}W1536"
                ),
                Some("format=auto&width=1536"),
            ),
            (
                format!(
                    "{ENVIRONMENT_VARIABLE_PREFIX}{separator}IMAGE_OPTIMIZER{separator}PROFILE_SETS{separator}DEFAULT_IMAGES{separator}ASPECT_RATIOS{separator}ALLOWED"
                ),
                Some("[\"1-1\",\"16-9\"]"),
            ),
            (
                format!(
                    "{ENVIRONMENT_VARIABLE_PREFIX}{separator}IMAGE_OPTIMIZER{separator}PROFILE_SETS{separator}DEFAULT_IMAGES{separator}ASPECT_RATIOS{separator}PROFILES"
                ),
                Some("[\"w828\",\"w1536\"]"),
            ),
            (
                format!(
                    "{ENVIRONMENT_VARIABLE_PREFIX}{separator}IMAGE_OPTIMIZER{separator}PROFILE_SETS{separator}DEFAULT_IMAGES{separator}CROP_OFFSETS{separator}ENABLED"
                ),
                Some("true"),
            ),
            (
                format!(
                    "{ENVIRONMENT_VARIABLE_PREFIX}{separator}IMAGE_OPTIMIZER{separator}PROFILE_SETS{separator}DEFAULT_IMAGES{separator}CROP_OFFSETS{separator}BUCKETS"
                ),
                Some("[10,30,50,70,90]"),
            ),
        ];

        temp_env::with_vars(vars, || {
            let settings = Settings::from_toml_and_env(&toml_str)
                .expect("should parse image optimizer env overrides");
            let route = settings
                .asset_route_for_path("/.image/id/example.jpg")
                .expect("should match image optimizer asset route");
            assert!(route.image_optimizer_enabled());

            let image_optimizer = route
                .image_optimizer
                .as_ref()
                .expect("should configure image optimizer");
            assert!(image_optimizer.enabled);
            assert_eq!(image_optimizer.region, "us_west");
            assert_eq!(image_optimizer.profile_set, "default_images");

            let profile_set = settings
                .image_optimizer
                .profile_sets
                .get("default_images")
                .expect("should configure default image profiles");
            assert_eq!(profile_set.profiles["w828"], "format=auto&width=828");
            let aspect_ratios = profile_set
                .aspect_ratios
                .as_ref()
                .expect("should configure aspect ratios");
            assert_eq!(aspect_ratios.allowed, vec!["1-1", "16-9"]);
            assert_eq!(aspect_ratios.profiles, vec!["w828", "w1536"]);
            let crop_offsets = profile_set
                .crop_offsets
                .as_ref()
                .expect("should configure crop offsets");
            assert!(crop_offsets.enabled);
            assert_eq!(crop_offsets.buckets, vec![10, 30, 50, 70, 90]);
        });
    }

    #[test]
    fn proxy_asset_route_validation_rejects_image_optimizer_preserve_query() {
        let toml_str = crate_test_settings_str()
            + r#"
            [image_optimizer.profile_sets.default_images]
            base_params = "quality=70"

            [image_optimizer.profile_sets.default_images.profiles]
            default = "width=1920"

            [proxy]

            [[proxy.asset_routes]]
            prefix = "/.image/"
            origin_url = "https://bucket.s3.us-east-1.amazonaws.com"

            [proxy.asset_routes.image_optimizer]
            enabled = true
            region = "us_east"
            profile_set = "default_images"
            origin_query = "preserve"
            "#;
        let err = Settings::from_toml(&toml_str)
            .expect_err("should reject preserving arbitrary client query with IO enabled");

        assert!(
            format!("{err:?}")
                .contains("cannot preserve origin query while image_optimizer is enabled"),
            "should mention the rejected IO origin query policy: {err:?}"
        );
    }

    #[test]
    fn proxy_asset_route_disabled_image_optimizer_does_not_override_origin_query_policy() {
        let route = ProxyAssetRoute {
            prefix: "/.image/".to_string(),
            origin_url: "https://assets.example.com".to_string(),
            image_optimizer: Some(AssetImageOptimizerConfig {
                enabled: false,
                region: "us_east".to_string(),
                profile_set: "default_images".to_string(),
                origin_query: Some(OriginQueryPolicy::Strip),
            }),
            ..Default::default()
        };

        assert_eq!(route.origin_query_policy(), OriginQueryPolicy::Preserve);
    }

    #[test]
    fn proxy_asset_route_validation_rejects_incomplete_rewrite() {
        let toml_str = crate_test_settings_str()
            + r#"
            [proxy]

            [[proxy.asset_routes]]
            prefix = "/.image/"
            origin_url = "https://assets.example.com"
            path_pattern = "^/\\.image/(.*)$"
            "#;
        let err = Settings::from_toml(&toml_str)
            .expect_err("should reject incomplete asset route rewrite");

        assert!(
            format!("{err:?}").contains("must configure path_pattern and target_path together"),
            "should mention the incomplete rewrite configuration: {err:?}"
        );
    }

    #[test]
    fn proxy_asset_route_validation_rejects_invalid_path_pattern() {
        let toml_str = crate_test_settings_str()
            + r#"
            [proxy]

            [[proxy.asset_routes]]
            prefix = "/.image/"
            origin_url = "https://assets.example.com"
            path_pattern = "["
            target_path = "/image/upload/$1"
            "#;
        let err = Settings::from_toml(&toml_str)
            .expect_err("should reject invalid asset route path_pattern");

        assert!(
            format!("{err:?}").contains("failed to compile"),
            "should mention the invalid regex: {err:?}"
        );
    }

    #[test]
    fn proxy_asset_route_for_path_prefers_longest_prefix() {
        let proxy = Proxy {
            certificate_check: true,
            allowed_domains: vec![],
            asset_routes: vec![
                ProxyAssetRoute {
                    prefix: "/.images/".to_string(),
                    origin_url: "https://a.example.com".to_string(),
                    ..Default::default()
                },
                ProxyAssetRoute {
                    prefix: "/.images/special/".to_string(),
                    origin_url: "https://b.example.com".to_string(),
                    ..Default::default()
                },
            ],
            ..Proxy::default()
        };

        let route = proxy
            .asset_route_for_path("/.images/special/banner.png")
            .expect("should match a configured asset route");
        assert_eq!(
            route.origin_url, "https://b.example.com",
            "should prefer the most specific prefix"
        );
    }

    #[test]
    fn proxy_asset_route_for_path_keeps_first_duplicate_prefix() {
        let proxy = Proxy {
            certificate_check: true,
            allowed_domains: vec![],
            asset_routes: vec![
                ProxyAssetRoute {
                    prefix: "/.images/".to_string(),
                    origin_url: "https://first.example.com".to_string(),
                    ..Default::default()
                },
                ProxyAssetRoute {
                    prefix: "/.images/".to_string(),
                    origin_url: "https://second.example.com".to_string(),
                    ..Default::default()
                },
            ],
            ..Proxy::default()
        };

        let route = proxy
            .asset_route_for_path("/.images/banner.png")
            .expect("should match duplicate prefixes deterministically");
        assert_eq!(
            route.origin_url, "https://first.example.com",
            "should keep the first configured duplicate prefix"
        );
    }

    #[test]
    fn proxy_normalize_applied_by_from_toml() {
        let toml_str = crate_test_settings_str()
            + r#"
            [proxy]
            allowed_domains = ["  AD.EXAMPLE.COM  ", "  ", "*.CDN.Example.Com"]
            "#;
        let settings = Settings::from_toml(&toml_str).expect("should parse TOML");
        assert_eq!(
            settings.proxy.allowed_domains,
            vec![
                "ad.example.com".to_string(),
                "*.cdn.example.com".to_string()
            ],
            "from_toml should normalize allowed_domains"
        );
    }

    #[test]
    fn proxy_asset_route_validation_rejects_prefix_without_leading_slash() {
        let toml_str = crate_test_settings_str()
            + r#"
            [proxy]

            [[proxy.asset_routes]]
            prefix = ".images/"
            origin_url = "https://assets.example.com"
            "#;
        let err =
            Settings::from_toml(&toml_str).expect_err("should reject invalid asset-route prefix");
        assert!(
            format!("{err:?}").contains("asset-route prefix must start with '/'"),
            "should mention the prefix validation failure: {err:?}"
        );
    }

    #[test]
    fn proxy_asset_route_validation_rejects_non_http_origin_url() {
        let toml_str = crate_test_settings_str()
            + r#"
            [proxy]

            [[proxy.asset_routes]]
            prefix = "/.images/"
            origin_url = "ftp://assets.example.com"
            "#;
        let err = Settings::from_toml(&toml_str)
            .expect_err("should reject non-http asset-route origin_url");
        assert!(
            format!("{err:?}").contains("origin_url must use http or https"),
            "should mention the origin_url validation failure: {err:?}"
        );
    }

    #[test]
    fn proxy_asset_route_validation_rejects_origin_url_path() {
        let toml_str = crate_test_settings_str()
            + r#"
            [proxy]

            [[proxy.asset_routes]]
            prefix = "/.images/"
            origin_url = "https://assets.example.com/api"
            "#;
        let err = Settings::from_toml(&toml_str)
            .expect_err("should reject asset-route origin_url with path");
        assert!(
            format!("{err:?}").contains("origin_url must not include a path"),
            "should mention the origin_url path validation failure: {err:?}"
        );
    }

    #[test]
    fn proxy_asset_route_validation_rejects_origin_url_query() {
        let toml_str = crate_test_settings_str()
            + r#"
            [proxy]

            [[proxy.asset_routes]]
            prefix = "/.images/"
            origin_url = "https://assets.example.com?token=abc"
            "#;
        let err = Settings::from_toml(&toml_str)
            .expect_err("should reject asset-route origin_url with query");
        assert!(
            format!("{err:?}").contains("origin_url must not include a query string"),
            "should mention the origin_url query validation failure: {err:?}"
        );
    }

    #[test]
    fn proxy_asset_route_validation_rejects_origin_url_userinfo() {
        let toml_str = crate_test_settings_str()
            + r#"
            [proxy]

            [[proxy.asset_routes]]
            prefix = "/.images/"
            origin_url = "https://user:pass@assets.example.com"
            "#;
        let err = Settings::from_toml(&toml_str)
            .expect_err("should reject asset-route origin_url with userinfo");
        assert!(
            format!("{err:?}").contains("origin_url must not include username or password"),
            "should mention the origin_url userinfo validation failure: {err:?}"
        );
    }

    #[test]
    fn proxy_asset_route_validation_rejects_origin_url_fragment() {
        let toml_str = crate_test_settings_str()
            + r#"
            [proxy]

            [[proxy.asset_routes]]
            prefix = "/.images/"
            origin_url = "https://assets.example.com#fragment"
            "#;
        let err = Settings::from_toml(&toml_str)
            .expect_err("should reject asset-route origin_url with fragment");
        assert!(
            format!("{err:?}").contains("origin_url must not include a fragment"),
            "should mention the origin_url fragment validation failure: {err:?}"
        );
    }

    #[test]
    fn proxy_asset_route_validation_accepts_origin_url_host_and_port() {
        let toml_str = crate_test_settings_str()
            + r#"
            [proxy]

            [[proxy.asset_routes]]
            prefix = "/.images/"
            origin_url = "https://assets.example.com:8443"
            "#;
        let settings =
            Settings::from_toml(&toml_str).expect("should accept asset-route origin host and port");
        assert_eq!(
            settings.proxy.asset_routes[0].origin_url, "https://assets.example.com:8443",
            "should preserve valid origin URL with non-standard port"
        );
    }

    #[test]
    fn proxy_normalize_applied_by_from_toml_and_env() {
        let toml_str = crate_test_settings_str()
            + r#"
            [proxy]
            allowed_domains = ["  AD.EXAMPLE.COM  ", "  ", "*.CDN.Example.Com"]
            "#;
        let origin_key = format!(
            "{}{}PUBLISHER{}ORIGIN_URL",
            ENVIRONMENT_VARIABLE_PREFIX,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR
        );
        temp_env::with_var(
            origin_key,
            Some("https://origin.test-publisher.com"),
            || {
                let settings =
                    Settings::from_toml_and_env(&toml_str).expect("should parse TOML with env");
                assert_eq!(
                    settings.proxy.allowed_domains,
                    vec![
                        "ad.example.com".to_string(),
                        "*.cdn.example.com".to_string()
                    ],
                    "from_toml_and_env should normalize allowed_domains"
                );
            },
        );
    }

    // --- admin endpoint coverage ---

    #[test]
    fn test_publisher_rejects_cookie_domain_with_metacharacters() {
        for bad_domain in [
            "evil.com;\nSet-Cookie: bad=1",
            "evil.com\r\nX-Injected: yes",
            "evil.com;path=/",
        ] {
            let mut settings = create_test_settings();
            settings.publisher.cookie_domain = bad_domain.to_string();
            assert!(
                settings.validate().is_err(),
                "should reject cookie_domain containing metacharacters: {bad_domain:?}"
            );
        }
    }

    #[test]
    fn test_publisher_accepts_valid_cookie_domain() {
        let mut settings = create_test_settings();
        settings.publisher.cookie_domain = ".example.com".to_string();
        assert!(
            settings.validate().is_ok(),
            "should accept a valid cookie_domain"
        );
    }

    #[derive(Debug, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct LegacyProxyReader {
        #[serde(rename = "certificate_check")]
        _certificate_check: bool,
        #[serde(rename = "allowed_domains")]
        _allowed_domains: Vec<String>,
        #[serde(rename = "asset_routes")]
        _asset_routes: Vec<ProxyAssetRoute>,
    }

    #[test]
    fn proxy_identity_policy_is_prepared_and_never_serialized() {
        let mut proxy: Proxy = serde_json::from_value(serde_json::json!({
            "identity_endpoints":[{"id":"event","origin":"https://example.com:443/","path_exact":"/event"}]
        })).expect("should deserialize endpoint config");
        proxy
            .prepare_runtime()
            .expect("should prepare immutable identity policy");
        let target = Url::parse("https://example.com/event").expect("should parse target");
        assert_eq!(
            proxy
                .identity_policy()
                .matching_endpoint(&target)
                .map(|rule| rule.id.as_str()),
            Some("event"),
            "should compile endpoint during runtime preparation"
        );
        let serialized = serde_json::to_value(&proxy).expect("should serialize proxy");
        assert!(
            serialized.get("compiled_identity_policy").is_none(),
            "should omit runtime policy from stored configuration"
        );
        serde_json::from_value::<LegacyProxyReader>(serialized)
            .expect_err("should reject recipient grants in the older deny-unknown-fields reader");
        proxy.identity_endpoints.clear();
        proxy
            .prepare_runtime()
            .expect("should recompile changed configuration");
        assert!(
            proxy.identity_policy().matching_endpoint(&target).is_none(),
            "should replace previous compiled rules after mutation"
        );
        let empty = serde_json::to_value(&proxy).expect("should serialize empty policy");
        assert!(
            empty.get("identity_endpoints").is_none(),
            "should omit default-empty rules for compatible stored configuration"
        );
        serde_json::from_value::<LegacyProxyReader>(empty)
            .expect("should preserve default configuration readability for the older reader");
    }

    #[test]
    fn proxy_identity_policy_rejects_invalid_runtime_configuration() {
        let mut proxy: Proxy = serde_json::from_value(serde_json::json!({
            "identity_endpoints":[{"id":"event","origin":"http://example.com","path_exact":"/event"}]
        })).expect("should deserialize structurally valid endpoint");
        assert!(
            proxy.prepare_runtime().is_err(),
            "should reject invalid origin during runtime preparation"
        );
    }

    #[test]
    fn proxy_identity_endpoints_accept_sequence_and_map_overlays() {
        for endpoints in [
            serde_json::json!([{"id":"event","origin":"https://example.com","path_exact":"/event"}]),
            serde_json::json!({"0":{"id":"event","origin":"https://example.com","path_exact":"/event"}}),
        ] {
            let proxy: Proxy =
                serde_json::from_value(serde_json::json!({"identity_endpoints":endpoints}))
                    .expect("should accept typed identity endpoint configuration");
            assert_eq!(
                serde_json::to_value(proxy).expect("should serialize proxy")["identity_endpoints"]
                    [0]["id"],
                "event",
                "should preserve endpoint rule"
            );
        }
    }

    /// Helper that returns a settings TOML string WITHOUT any admin handler,
    /// for tests that need to verify uncovered-admin-endpoint behaviour.
    fn settings_str_without_admin_handler() -> String {
        r#"
            [[handlers]]
            path = "^/secure"
            username = "user"
            password = "pass"

            [publisher]
            domain = "test-publisher.com"
            cookie_domain = ".test-publisher.com"
            origin_url = "https://origin.test-publisher.com"
            proxy_secret = "unit-test-proxy-secret"

            [ec]
            passphrase = "test-secret-key-32-bytes-minimum"

            [request_signing]
            config_store_id = "test-config-store-id"
            secret_store_id = "test-secret-store-id"
        "#
        .to_string()
    }

    #[test]
    fn uncovered_admin_endpoints_returns_all_when_no_handler_covers_admin() {
        // Deserialize directly to bypass from_toml's admin validation,
        // since this test exercises uncovered_admin_endpoints itself.
        let settings: Settings =
            toml::from_str(&settings_str_without_admin_handler()).expect("should deserialize TOML");
        let uncovered = settings
            .uncovered_admin_endpoints()
            .expect("should check admin coverage");
        assert_eq!(
            uncovered,
            vec![
                "/_ts/admin/keys/rotate",
                "/_ts/admin/keys/deactivate",
                "/_ts/admin/ec",
                "/_ts/admin/ec/{id}",
                "/_ts/admin/eids",
                "/_ts/admin/cache/purge",
            ],
            "should report every admin endpoint as uncovered"
        );
    }

    #[test]
    fn uncovered_admin_endpoints_returns_empty_when_handler_covers_admin() {
        let settings = create_test_settings();
        let uncovered = settings
            .uncovered_admin_endpoints()
            .expect("should check admin coverage");
        assert!(
            uncovered.is_empty(),
            "should report no uncovered admin endpoints when handler covers /_ts/admin"
        );
    }

    #[test]
    fn uncovered_admin_endpoints_detects_partial_coverage() {
        let toml_str = settings_str_without_admin_handler()
            + r#"
            [[handlers]]
            path = "^/_ts/admin/keys/rotate$"
            username = "admin"
            password = "secret"
            "#;
        // Deserialize directly to bypass from_toml's admin validation,
        // since this test exercises uncovered_admin_endpoints itself.
        let settings: Settings = toml::from_str(&toml_str).expect("should deserialize TOML");
        let uncovered = settings
            .uncovered_admin_endpoints()
            .expect("should check admin coverage");
        assert_eq!(
            uncovered,
            vec![
                "/_ts/admin/keys/deactivate",
                "/_ts/admin/ec",
                "/_ts/admin/ec/{id}",
                "/_ts/admin/eids",
                "/_ts/admin/cache/purge",
            ],
            "should detect the admin endpoints not covered by the narrow handler"
        );
    }

    #[test]
    fn from_toml_rejects_literal_parameter_template_auth_coverage() {
        let toml_str = crate_test_settings_str().replace(
            r#"path = "^/_ts/admin"
            username = "admin"
            password = "admin-pass""#,
            r#"path = "^/_ts/admin/(keys/rotate|keys/deactivate|ec|eids|cache/purge)$"
            username = "admin"
            password = "strong-test-password"

            [[handlers]]
            path = "^/_ts/admin/ec/[{]id[}]$"
            username = "admin"
            password = "strong-test-password""#,
        );

        let error = Settings::from_toml(&toml_str)
            .expect_err("should reject literal parameter-template auth coverage");
        let message = format!("{error:?}");
        assert!(
            message.contains("/_ts/admin/ec/{id}"),
            "should identify the concrete EC route as uncovered, got: {message}"
        );
    }

    #[test]
    fn from_toml_rejects_lowercase_only_dynamic_admin_ec_auth_coverage() {
        let toml_str = crate_test_settings_str().replace(
            r#"path = "^/_ts/admin"
            username = "admin"
            password = "admin-pass""#,
            r#"path = "^/_ts/admin/(keys/rotate|keys/deactivate|ec|eids|cache/purge)$"
            username = "admin"
            password = "strong-test-password"

            [[handlers]]
            path = "^/_ts/admin/ec/[a-f0-9]{64}[.][a-z0-9]{6}$"
            username = "admin"
            password = "strong-test-password""#,
        );

        let error = Settings::from_toml(&toml_str)
            .expect_err("should reject lowercase-only dynamic EC auth coverage");
        let message = format!("{error:?}");
        assert!(
            message.contains("/_ts/admin/ec/{id}"),
            "should identify the mixed-case EC route as uncovered, got: {message}"
        );
    }

    #[test]
    fn from_toml_rejects_placeholder_password_on_shadowing_admin_handler() {
        // Handler selection is first-match-wins, so a narrow handler placed
        // ahead of the admin matcher governs the EC IDs it matches. No probe
        // enumerates those IDs, so the placeholder check cannot be limited to
        // handlers inferred to cover an admin endpoint.
        let toml_str = crate_test_settings_str().replace(
            r#"path = "^/_ts/admin"
            username = "admin"
            password = "admin-pass""#,
            r#"path = "^/_ts/admin/ec/[a-f0-9]{64}[.]zzzzzz$"
            username = "admin"
            password = "change-me-admin-password"

            [[handlers]]
            path = "^/_ts/admin"
            username = "admin"
            password = "strong-test-password""#,
        );

        let error = Settings::from_toml(&toml_str)
            .expect_err("should reject placeholder password on shadowing admin handler");
        let message = format!("{error:?}");
        assert!(
            message.contains("placeholder password"),
            "should identify the placeholder handler password, got: {message}"
        );
    }

    #[test]
    fn from_toml_rejects_weak_password_on_non_admin_handler() {
        let toml_str = crate_test_settings_str().replace(
            r#"path = "^/_ts/admin"
            username = "admin"
            password = "admin-pass""#,
            r#"path = "^/_ts/admin"
            username = "admin"
            password = "strong-test-password"

            [[handlers]]
            path = "^/private"
            username = "admin"
            password = "changeme""#,
        );

        let error = Settings::from_toml(&toml_str)
            .expect_err("should reject a weak password on any handler");
        let message = format!("{error:?}");
        assert!(
            message.contains("placeholder password"),
            "should identify the weak handler password, got: {message}"
        );
    }

    #[test]
    fn from_toml_rejects_sampled_id_only_dynamic_admin_ec_auth_coverage() {
        // A handler anchored to the full EC ID grammar still leaves the rest of
        // the route surface (malformed IDs, which the router accepts and the
        // admin handler rejects with 400) unauthenticated, so coverage must not
        // be inferred from ID-shaped samples.
        let toml_str = crate_test_settings_str().replace(
            r#"path = "^/_ts/admin"
            username = "admin"
            password = "admin-pass""#,
            r#"path = "^/_ts/admin/(keys/rotate|keys/deactivate|ec|eids|cache/purge)$"
            username = "admin"
            password = "strong-test-password"

            [[handlers]]
            path = "^/_ts/admin/ec/[a-f0-9]{64}[.][A-Za-z0-9]{6}$"
            username = "admin"
            password = "strong-test-password""#,
        );

        let error = Settings::from_toml(&toml_str)
            .expect_err("should reject ID-sampled dynamic EC auth coverage");
        let message = format!("{error:?}");
        assert!(
            message.contains("/_ts/admin/ec/{id}"),
            "should identify the dynamic EC route as uncovered, got: {message}"
        );
    }

    #[test]
    fn from_toml_rejects_prefix_anchored_admin_ec_auth_coverage() {
        // `^/_ts/admin/ec/$` matches the prefix probe but no actual lookup.
        let toml_str = crate_test_settings_str().replace(
            r#"path = "^/_ts/admin"
            username = "admin"
            password = "admin-pass""#,
            r#"path = "^/_ts/admin/(keys/rotate|keys/deactivate|ec|eids|cache/purge)$"
            username = "admin"
            password = "strong-test-password"

            [[handlers]]
            path = "^/_ts/admin/ec/$"
            username = "admin"
            password = "strong-test-password""#,
        );

        let error = Settings::from_toml(&toml_str)
            .expect_err("should reject prefix-anchored dynamic EC auth coverage");
        let message = format!("{error:?}");
        assert!(
            message.contains("/_ts/admin/ec/{id}"),
            "should identify the dynamic EC route as uncovered, got: {message}"
        );
    }

    #[test]
    fn from_toml_accepts_prefix_matcher_admin_ec_auth_coverage() {
        let toml_str = crate_test_settings_str().replace(
            r#"path = "^/_ts/admin"
            username = "admin"
            password = "admin-pass""#,
            r#"path = "^/_ts/admin/(keys/rotate|keys/deactivate|ec|eids|cache/purge)$"
            username = "admin"
            password = "strong-test-password"

            [[handlers]]
            path = "^/_ts/admin/ec/"
            username = "admin"
            password = "strong-test-password""#,
        );

        Settings::from_toml(&toml_str)
            .expect("should accept a prefix-level matcher for the dynamic EC route");
    }

    #[test]
    fn from_toml_and_env_rejects_config_without_admin_handler() {
        let origin_key = format!(
            "{}{}PUBLISHER{}ORIGIN_URL",
            ENVIRONMENT_VARIABLE_PREFIX,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR
        );
        temp_env::with_var(
            origin_key,
            Some("https://origin.test-publisher.com"),
            || {
                let result = Settings::from_toml_and_env(&settings_str_without_admin_handler());
                assert!(
                    result.is_err(),
                    "should reject configuration when admin endpoints are not covered"
                );
                let err = format!("{:?}", result.unwrap_err());
                assert!(
                    err.contains("No handler covers admin endpoint"),
                    "error should mention uncovered admin endpoints, got: {err}"
                );
            },
        );
    }

    #[test]
    fn from_toml_rejects_admin_handler_placeholder_password() {
        let toml_str = crate_test_settings_str()
            .replace(r#"password = "admin-pass""#, r#"password = "changeme""#);

        let result = Settings::from_toml(&toml_str);
        assert!(
            result.is_err(),
            "should reject placeholder password on admin handler"
        );
        let err = format!("{:?}", result.expect_err("should reject placeholder"));
        assert!(
            err.contains("placeholder password"),
            "error should mention placeholder admin password, got: {err}"
        );
    }

    #[test]
    fn from_toml_accepts_non_placeholder_admin_password() {
        let settings = Settings::from_toml(&crate_test_settings_str())
            .expect("should accept non-placeholder admin password");
        assert_eq!(settings.handlers.len(), 2, "should parse handlers");
    }

    #[test]
    fn from_toml_rejects_config_without_admin_handler() {
        let result = Settings::from_toml(&settings_str_without_admin_handler());
        assert!(
            result.is_err(),
            "should reject configuration when admin endpoints are not covered"
        );
        let err = format!("{:?}", result.expect_err("should be an error"));
        assert!(
            err.contains("No handler covers admin endpoint"),
            "error should mention uncovered admin endpoints, got: {err}"
        );
    }

    /// Verifies that [`Settings::ADMIN_ENDPOINTS`] stays in sync with the
    /// admin route table in `crates/trusted-server-adapter-fastly/src/app.rs`.
    ///
    /// If this test fails, a route was added or removed in the Fastly
    /// router without updating `ADMIN_ENDPOINTS` (or vice versa).
    #[test]
    fn settings_parses_creative_opportunities_section() {
        let toml = r#"
[[handlers]]
path = "^/_ts/admin"
username = "admin"
password = "unit-test-admin-secret"

[publisher]
domain = "example.com"
cookie_domain = ".example.com"
origin_url = "https://origin.example.com"
proxy_secret = "secret"

[ec]
passphrase = "test-secret-key-32-bytes-minimum"

[creative_opportunities]
gam_network_id = "21765378893"
auction_timeout_ms = 500
section_root = "home"

[[creative_opportunities.slot]]
id = "atf"
gam_unit_path = "/{network_id}/example/{section}"
page_patterns = ["/"]
formats = [{ width = 300, height = 250 }]
"#;
        let settings = Settings::from_toml(toml).expect("should parse");
        let co = settings
            .creative_opportunities
            .expect("should have creative_opportunities");
        assert!(
            co.enabled,
            "creative-opportunity templates should default to enabled"
        );
        assert_eq!(co.gam_network_id, "21765378893");
        assert_eq!(co.auction_timeout_ms, Some(500));
        assert_eq!(
            co.section_segment,
            Some(0),
            "startup finalization should materialize the dynamic-template compatibility marker"
        );
    }

    #[test]
    fn settings_disables_creative_opportunity_slots_when_configured_off() {
        let toml = format!(
            "{}\n[creative_opportunities]\nenabled = false\ngam_network_id = \"21765378893\"\n\n[[creative_opportunities.slot]]\nid = \"atf\"\npage_patterns = [\"/\"]\nformats = [{{ width = 300, height = 250 }}]\n",
            crate_test_settings_str()
        );
        let settings = Settings::from_toml(&toml).expect("should parse disabled templates");
        assert!(
            settings.creative_opportunity_slots().is_empty(),
            "disabled template delivery should expose no runtime slots"
        );
    }

    #[test]
    fn legacy_settings_loader_applies_creative_opportunity_enabled_environment_override() {
        let toml = format!(
            "{}\n[creative_opportunities]\nenabled = true\ngam_network_id = \"21765378893\"\n",
            crate_test_settings_str()
        );
        let env_key = format!(
            "{}{}CREATIVE_OPPORTUNITIES{}ENABLED",
            ENVIRONMENT_VARIABLE_PREFIX,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR
        );

        temp_env::with_var(env_key, Some("false"), || {
            let settings = Settings::from_toml_and_env(&toml)
                .expect("should parse template enabled environment override");
            assert!(
                !settings
                    .creative_opportunities
                    .expect("should have creative opportunities")
                    .enabled,
                "legacy settings loader should disable template delivery"
            );
        });
    }

    #[test]
    fn settings_rejects_invalid_creative_opportunity_slot_id() {
        let toml = r#"
[[handlers]]
path = "^/_ts/admin"
username = "admin"
password = "unit-test-admin-secret"

[publisher]
domain = "example.com"
cookie_domain = ".example.com"
origin_url = "https://origin.example.com"
proxy_secret = "secret"

[ec]
passphrase = "test-secret-key-32-bytes-minimum"

[creative_opportunities]
gam_network_id = "21765378893"

[[creative_opportunities.slot]]
id = "xss<script>"
page_patterns = ["/"]
formats = [{ width = 300, height = 250 }]
"#;
        let err = Settings::from_toml(toml).expect_err("should reject invalid slot id");
        assert!(
            format!("{err:?}").contains("Invalid creative opportunity slot config"),
            "error should mention the invalid slot id, got: {err:?}"
        );
    }

    #[test]
    fn settings_rejects_env_injected_invalid_creative_opportunity_slot_id() {
        // A TRUSTED_SERVER__CREATIVE_OPPORTUNITIES__SLOT override must go through
        // the same runtime slot validation as a TOML-defined slot, so an invalid
        // id injected via env is rejected by from_toml_and_env (the build-time
        // path uses the same validation against the merged config).
        let toml = r#"
[[handlers]]
path = "^/_ts/admin"
username = "admin"
password = "unit-test-admin-secret"

[publisher]
domain = "example.com"
cookie_domain = ".example.com"
origin_url = "https://origin.example.com"
proxy_secret = "secret"

[ec]
passphrase = "test-secret-key-32-bytes-minimum"

[creative_opportunities]
gam_network_id = "21765378893"
"#;
        let slot_key = format!(
            "{}{}CREATIVE_OPPORTUNITIES{}SLOT",
            ENVIRONMENT_VARIABLE_PREFIX,
            ENVIRONMENT_VARIABLE_SEPARATOR,
            ENVIRONMENT_VARIABLE_SEPARATOR
        );
        temp_env::with_var(
            slot_key,
            Some(
                r#"[{"id":"bad id","page_patterns":["/"],"formats":[{"width":300,"height":250}]}]"#,
            ),
            || {
                let err = Settings::from_toml_and_env(toml)
                    .expect_err("should reject env-injected invalid slot id");
                assert!(
                    format!("{err:?}").contains("Invalid creative opportunity slot config"),
                    "error should mention the invalid slot id, got: {err:?}"
                );
            },
        );
    }

    fn creative_opportunity_settings_toml(slot_body: &str) -> String {
        format!(
            r#"
[[handlers]]
path = "^/_ts/admin"
username = "admin"
password = "unit-test-admin-secret"

[publisher]
domain = "example.com"
cookie_domain = ".example.com"
origin_url = "https://origin.example.com"
proxy_secret = "secret"

[ec]
passphrase = "test-secret-key-32-bytes-minimum"

[creative_opportunities]
gam_network_id = "21765378893"

[[creative_opportunities.slot]]
{slot_body}
"#
        )
    }

    fn assert_creative_opportunity_slot_config_rejected(slot_body: &str, expected: &str) {
        let toml = creative_opportunity_settings_toml(slot_body);
        let err = Settings::from_toml(&toml)
            .expect_err("should reject malformed creative opportunity slot");
        assert!(
            format!("{err:?}").contains(expected),
            "error should contain {expected:?}, got: {err:?}"
        );
    }

    #[test]
    fn settings_rejects_creative_opportunity_slot_without_page_patterns() {
        assert_creative_opportunity_slot_config_rejected(
            r#"
id = "atf"
page_patterns = []
formats = [{ width = 300, height = 250 }]
"#,
            "must include at least one page pattern",
        );
    }

    #[test]
    fn settings_rejects_creative_opportunity_slot_without_valid_page_patterns() {
        assert_creative_opportunity_slot_config_rejected(
            r#"
id = "atf"
page_patterns = ["["]
formats = [{ width = 300, height = 250 }]
"#,
            "must include at least one valid page pattern",
        );
    }

    #[test]
    fn settings_rejects_creative_opportunity_slot_without_formats() {
        assert_creative_opportunity_slot_config_rejected(
            r#"
id = "atf"
page_patterns = ["/"]
formats = []
"#,
            "must include at least one format",
        );
    }

    #[test]
    fn settings_rejects_creative_opportunity_slot_with_zero_dimensions() {
        assert_creative_opportunity_slot_config_rejected(
            r#"
id = "atf"
page_patterns = ["/"]
formats = [{ width = 0, height = 250 }]
"#,
            "must have positive width and height",
        );
    }

    #[test]
    fn settings_rejects_creative_opportunity_slot_with_empty_gam_unit_path() {
        assert_creative_opportunity_slot_config_rejected(
            r#"
id = "atf"
gam_unit_path = ""
page_patterns = ["/"]
formats = [{ width = 300, height = 250 }]
"#,
            "gam_unit_path template must not be empty",
        );
    }

    #[test]
    fn settings_rejects_dynamic_gam_unit_path_over_byte_limit_using_configured_values() {
        let gam_unit_path = "{network_id}".repeat(10);
        let slot_body = format!(
            r#"
id = "atf"
gam_unit_path = "{gam_unit_path}"
page_patterns = ["/"]
formats = [{{ width = 300, height = 250 }}]
"#
        );

        assert_creative_opportunity_slot_config_rejected(
            &slot_body,
            "must render to at most 100 UTF-8 bytes",
        );
    }

    #[test]
    fn admin_endpoints_match_fastly_router() {
        let router_source = include_str!("../../trusted-server-adapter-fastly/src/app.rs");

        for endpoint in Settings::ADMIN_ENDPOINTS {
            assert!(
                router_source.contains(endpoint),
                "ADMIN_ENDPOINTS lists \"{endpoint}\" but it was not found in \
                 crates/trusted-server-adapter-fastly/src/app.rs — remove it from ADMIN_ENDPOINTS or \
                 add the route back to the router"
            );
        }

        // Also verify we haven't missed any admin routes in the router.
        // Best-effort: only detects string-literal routes in the NamedRoute
        // table. If you define admin routes differently (e.g. via constants),
        // add them to ADMIN_ENDPOINTS manually.
        let admin_routes_in_router: Vec<&str> = router_source
            .lines()
            .filter_map(|line| {
                let trimmed = line.trim();
                // Route entries look like: path: "/_ts/admin/...",
                if trimmed.starts_with("path: ") && trimmed.contains("\"/_ts/admin/") {
                    let start = trimmed.find("\"/_ts/admin/")?;
                    let rest = &trimmed[start + 1..];
                    let end = rest.find('"')?;
                    Some(&rest[..end])
                } else {
                    None
                }
            })
            .collect();

        for route in &admin_routes_in_router {
            assert!(
                Settings::ADMIN_ENDPOINTS.contains(route),
                "Router has admin route \"{route}\" that is missing from \
                 Settings::ADMIN_ENDPOINTS — add it to ensure auth coverage"
            );
        }
    }
}
