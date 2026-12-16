use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use async_trait::async_trait;
use base64::{
    Engine as _,
    engine::general_purpose::{
        STANDARD as BASE64_STANDARD, STANDARD_NO_PAD as BASE64_STANDARD_NO_PAD,
    },
};
use edgezero_core::body::Body as EdgeBody;
use edgezero_core::outbound::OutboundResponse;
#[cfg(test)]
use edgezero_core::outbound::{OutboundCachePolicy, ResponseDecoding};
use error_stack::{Report, ResultExt};
use http::header::{HeaderMap, HeaderValue};
use http::{Method, StatusCode, header};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use url::{Url, Url as ParsedUrl};
use validator::{Validate, ValidationError};

use crate::auction::openrtb::{
    BidDimensionIndex, BidRejectionReason, ResponseAdmissionDiagnostics, build_bid_dimension_index,
    parse_optional_bid_dimension, resolve_bid_dimensions,
};
use crate::auction::orchestrator::ERROR_TYPE_HTTP_STATUS;
use crate::auction::plan::AuctionPlan;
use crate::auction::profile::PrebidProfilePlan;
#[cfg(test)]
use crate::auction::provider::{AuctionProvider, ProviderRequestOutcome};
use crate::auction::routing::{PrebidTransportHeaders, ProviderAuctionInput};
#[cfg(test)]
use crate::auction::types::{AuctionContext, AuctionRequest, MediaType};
use crate::auction::types::{AuctionResponse, Bid as AuctionBid};
#[cfg(test)]
use crate::cache_policy::EDGE_CACHE_HEADER_NAMES;
use crate::cache_policy::{CachePolicy, EdgeCacheHeader};
use crate::consent_config::ConsentForwardingMode;
use crate::constants::{COOKIE_EUCONSENT_V2, COOKIE_GPP, COOKIE_GPP_SID, COOKIE_US_PRIVACY};
use crate::cookies::{CONSENT_COOKIE_NAMES, parse_cookies_to_jar, tcf_consent_cookie};
use crate::error::TrustedServerError;
#[cfg(test)]
use crate::http_util::RequestInfo;
use crate::integrations::{
    AttributeRewriteAction, IntegrationAttributeContext, IntegrationAttributeRewriter,
    IntegrationEndpoint, IntegrationHeadInjector, IntegrationHtmlContext, IntegrationProxy,
    IntegrationRegistration, UPSTREAM_RTB_MAX_RESPONSE_BYTES,
};
#[cfg(test)]
use crate::openrtb::{
    Banner, ConsentedProvidersSettings, Device, Format, Geo, Imp, ImpExt, ImpStoredRequest,
    JsonField, OpenRtbRequest, PrebidExt, PrebidImpExt, Publisher, Regs, RegsExt, RequestExt, Site,
    ToExt, TrustedServerExt, User, UserExt, impression_extension, regs_extension,
    request_extension, to_openrtb_i32, to_openrtb_user_eids, user_extension,
};
#[cfg(test)]
use crate::outbound::{DEFAULT_BUFFERED_RESPONSE_BYTES, buffered, outbound_request};
use crate::outbound::{OutboundRequestSource, outbound_error};
use crate::platform::RuntimeServices;
use crate::proxy::{ProxyRequestConfig, is_host_allowed, proxy_request};
#[cfg(test)]
use crate::request_signing::{RequestSigner, SIGNING_VERSION, SigningParams};
use crate::settings::{IntegrationConfig, Settings};

const PREBID_INTEGRATION_ID: &str = "prebid";
const PREBID_BUNDLE_ROUTE: &str = "/integrations/prebid/bundle.js";
const PREBID_BUNDLE_CONTENT_TYPE: &str = "application/javascript; charset=utf-8";
const PREBID_BUNDLE_IMMUTABLE_CACHE_CONTROL: &str = "public, max-age=31536000, immutable";
const PREBID_BUNDLE_REVALIDATION_CACHE_CONTROL: &str =
    "public, max-age=300, s-maxage=300, stale-while-revalidate=60, stale-if-error=86400";
const PREBID_BUNDLE_ERROR_CACHE_CONTROL: &str = "no-store";
const PREBID_BUNDLE_ERROR_CONTENT_TYPE: &str = "text/plain; charset=utf-8";
const PREBID_BUNDLE_NOSNIFF_HEADER: &str = "x-content-type-options";
const PREBID_BUNDLE_NOSNIFF_VALUE: &str = "nosniff";
#[cfg(test)]
const TRUSTED_SERVER_BIDDER: &str = "trustedServer";
#[cfg(test)]
const BIDDER_PARAMS_KEY: &str = "bidderParams";
#[cfg(test)]
const ZONE_KEY: &str = "zone";

/// Default currency for `OpenRTB` bid floors and responses.
const DEFAULT_CURRENCY: &str = "USD";

const PREBID_PUBLIC_ERROR_MESSAGE_CHARS: usize = 500;
const PREBID_ERROR_BODY_PREVIEW_CHARS: usize = 1000;
const PREBID_ERROR_BODY_PREVIEW_BYTES: usize = PREBID_ERROR_BODY_PREVIEW_CHARS * 4;
const PREBID_ERROR_JSON_MAX_DEPTH: usize = 6;
const PREBID_ERROR_JSON_KEYS: [&str; 6] =
    ["message", "error", "errors", "detail", "title", "reason"];

#[derive(Debug, Eq, PartialEq)]
struct BoundedPrebidErrorText {
    text: String,
    truncated: bool,
}

fn bounded_prebid_error_text(value: &str, max_chars: usize) -> Option<BoundedPrebidErrorText> {
    let mut text = String::new();
    let mut char_count = 0;
    let mut pending_space = false;
    let mut truncated = false;

    for character in value.chars() {
        if character.is_whitespace() || character.is_control() {
            pending_space = !text.is_empty();
            continue;
        }

        if pending_space {
            if char_count == max_chars {
                truncated = true;
                break;
            }
            text.push(' ');
            char_count += 1;
            pending_space = false;
        }

        if char_count == max_chars {
            truncated = true;
            break;
        }
        text.push(character);
        char_count += 1;
    }

    (!text.is_empty()).then_some(BoundedPrebidErrorText { text, truncated })
}

fn prebid_body_preview(body: &[u8]) -> Option<BoundedPrebidErrorText> {
    let bounded_body = &body[..body.len().min(PREBID_ERROR_BODY_PREVIEW_BYTES)];
    let mut preview = bounded_prebid_error_text(
        &String::from_utf8_lossy(bounded_body),
        PREBID_ERROR_BODY_PREVIEW_CHARS,
    )?;
    preview.truncated |= body.len() > bounded_body.len();
    Some(preview)
}

fn nested_prebid_json_error_message(
    value: &Json,
    depth: usize,
    allow_direct_string: bool,
) -> Option<&str> {
    if depth > PREBID_ERROR_JSON_MAX_DEPTH {
        return None;
    }

    match value {
        Json::String(message) if allow_direct_string => {
            (!message.trim().is_empty()).then_some(message.as_str())
        }
        Json::Array(values) => values.iter().find_map(|value| {
            nested_prebid_json_error_message(value, depth + 1, allow_direct_string)
        }),
        Json::Object(values) => PREBID_ERROR_JSON_KEYS
            .iter()
            .find_map(|key| {
                values
                    .get(*key)
                    .and_then(|value| nested_prebid_json_error_message(value, depth + 1, true))
            })
            .or_else(|| {
                values
                    .values()
                    .find_map(|value| nested_prebid_json_error_message(value, depth + 1, false))
            }),
        _ => None,
    }
}

fn prebid_json_error_message(value: &Json) -> Option<&str> {
    let Json::Object(values) = value else {
        return None;
    };

    PREBID_ERROR_JSON_KEYS.iter().find_map(|key| {
        values
            .get(*key)
            .and_then(|value| nested_prebid_json_error_message(value, 0, true))
    })
}

fn is_plain_text_content_type(content_type: Option<&str>) -> bool {
    content_type.is_some_and(|value| {
        value
            .split(';')
            .next()
            .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("text/plain"))
    })
}

fn extract_prebid_error_message(
    body: &[u8],
    content_type: Option<&str>,
) -> Option<BoundedPrebidErrorText> {
    let candidate = match serde_json::from_slice::<Json>(body) {
        Ok(value) => prebid_json_error_message(&value)?.to_owned(),
        Err(_) if is_plain_text_content_type(content_type) => {
            std::str::from_utf8(body).ok()?.to_owned()
        }
        Err(_) => return None,
    };

    // Do not expose an HTML error page even if an intermediary labels it as text/plain.
    if candidate.trim_start().starts_with('<') {
        return None;
    }

    bounded_prebid_error_text(&candidate, PREBID_PUBLIC_ERROR_MESSAGE_CHARS)
}

/// CCPA/US-privacy string sent when the `Sec-GPC` header signals opt-out.
///
/// Encodes: version `1`, notice given (`Y`), user opted out (`Y`), LSPA not
/// signed (`N`). The opt-out (position 2 = `Y`) matches GPC intent. Position 3
/// (`N` = LSPA not applicable) is a conservative default that may not hold for
/// all publishers — consider making this configurable per-publisher in the future.
#[cfg(test)]
const GPC_US_PRIVACY: &str = "1YYN";

/// Rejects a Prebid User ID identifier that Prebid.js could not address.
///
/// Applies only the constraints Prebid itself imposes on a `userSync.userIds`
/// entry name and on a storage key: a non-empty ASCII token with no
/// surrounding whitespace. Anything narrower would encode one vendor's rules
/// into core.
fn validate_prebid_user_id_token(value: &str) -> Result<(), ValidationError> {
    let is_valid = !value.is_empty()
        && value.trim() == value
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'));
    if is_valid {
        return Ok(());
    }

    let mut error = ValidationError::new("invalid_prebid_user_id_token");
    error.message = Some(
        "must be a non-empty ASCII token of letters, digits, `_`, `-`, or `.` without surrounding whitespace"
            .into(),
    );
    Err(error)
}

/// Browser storage mechanism for an operator-managed Prebid User ID module.
#[derive(Debug, Clone, Copy, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PrebidUserIdStorageType {
    /// Store the module's value in a browser cookie.
    #[default]
    Cookie,
    /// Store the module's value in browser local storage.
    Html5,
    /// Store the module's value in both a browser cookie and local storage.
    #[serde(rename = "cookie&html5")]
    CookieAndHtml5,
}

/// Browser storage settings forwarded verbatim to a Prebid User ID module.
#[derive(Debug, Clone, Deserialize, Serialize, Validate)]
#[serde(deny_unknown_fields)]
pub struct PrebidManagedUserIdStorage {
    /// Browser storage mechanism.
    #[serde(default, rename = "type")]
    pub storage_type: PrebidUserIdStorageType,
    /// Cookie or local-storage key the module reads and writes.
    #[validate(custom(function = "validate_prebid_user_id_token"))]
    pub name: String,
    /// Number of days the browser retains the stored value.
    ///
    /// Omitted leaves Prebid's own default in place. Core applies no upper
    /// bound: the ceiling is a property of the selected module, not of Trusted
    /// Server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(range(min = 1))]
    pub expires: Option<u16>,
    /// Number of seconds before the module may refresh the stored value.
    ///
    /// Omitted leaves Prebid's own default in place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(range(min = 1))]
    pub refresh_in_seconds: Option<u32>,
}

/// Rejects a managed User ID list whose names address one module twice.
///
/// Prebid matches `userSync.userIds` entry names to submodules
/// case-insensitively and takes the first matching entry, so two entries whose
/// names differ only by case give one submodule two conflicting configurations
/// with no defined winner.
fn validate_unique_managed_user_id_names(
    entries: &[PrebidManagedUserIdConfig],
) -> Result<(), ValidationError> {
    let mut seen = HashSet::with_capacity(entries.len());
    let Some(duplicate) = entries
        .iter()
        .find(|entry| !seen.insert(entry.name.to_ascii_lowercase()))
    else {
        return Ok(());
    };

    let mut error = ValidationError::new("duplicate_managed_user_id_name");
    // Name the matching rule: for a collision that differs only by case, the
    // printed name alone does not look repeated in the operator's config.
    error.message = Some(
        format!(
            "managed Prebid User ID module `{}` is configured more than once (names are matched case-insensitively)",
            duplicate.name
        )
        .into(),
    );
    Err(error)
}

/// Operator-owned Prebid User ID module entry that Trusted Server manages.
///
/// Core treats every entry as opaque: it validates only what Prebid.js needs to
/// address the module, then forwards the entry to the browser unchanged. Which
/// identity vendor an entry selects is an operator configuration choice, not a
/// property of core.
#[derive(Debug, Clone, Deserialize, Serialize, Validate)]
#[serde(deny_unknown_fields)]
pub struct PrebidManagedUserIdConfig {
    /// Prebid `userSync.userIds` entry name, for example `sharedId`.
    #[validate(custom(function = "validate_prebid_user_id_token"))]
    pub name: String,
    /// Module-specific parameters, forwarded to Prebid without inspection.
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub params: serde_json::Map<String, Json>,
    /// Optional browser storage settings for the module.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(nested)]
    pub storage: Option<PrebidManagedUserIdStorage>,
}

#[cfg(test)]
#[derive(Debug, Clone, Deserialize, Serialize, Validate)]
pub struct LegacyPrebidServerConfig {
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[validate(url)]
    pub server_url: String,
    /// Prebid Server account ID, injected into the client-side bundle via
    /// `window.__tsjs_prebid.accountId` so publishers don't need to configure
    /// it in JavaScript.
    #[serde(default)]
    pub account_id: Option<String>,
    /// Prebid User ID modules that Trusted Server installs and keeps installed.
    ///
    /// Each entry is forwarded to Prebid.js verbatim; publisher-configured
    /// entries with other names are preserved. Names must be unique.
    #[serde(default)]
    #[validate(nested, custom(function = "validate_unique_managed_user_id_names"))]
    pub managed_user_ids: Vec<PrebidManagedUserIdConfig>,
    #[serde(default = "default_timeout_ms")]
    #[validate(range(min = 1, max = 60000))]
    pub timeout_ms: u32,
    #[serde(
        default = "default_bidders",
        deserialize_with = "crate::settings::vec_from_seq_or_map"
    )]
    pub bidders: Vec<String>,
    #[serde(default)]
    pub debug: bool,
    /// Sets the `OpenRTB` `test: 1` flag on outgoing requests. When enabled,
    /// bidders treat the auction as non-billable test traffic, which can
    /// significantly reduce fill rates. Separate from `debug` so you can get
    /// debug diagnostics without suppressing real demand.
    #[serde(default)]
    pub test_mode: bool,
    #[serde(default)]
    pub debug_query_params: Option<String>,
    /// Patterns to match Prebid script URLs for serving empty JS.
    /// Supports suffix matching (e.g., "/prebid.min.js" matches any path ending with that)
    /// and wildcard patterns (e.g., "/static/prebid/*" matches paths under that prefix).
    #[serde(
        default = "default_script_patterns",
        deserialize_with = "crate::settings::vec_from_seq_or_map"
    )]
    pub script_patterns: Vec<String>,
    /// Absolute HTTPS URL of the generated external Prebid bundle.
    #[serde(default)]
    #[validate(custom(function = "validate_external_bundle_url"))]
    pub external_bundle_url: Option<String>,
    /// Optional hex SHA-256 of the exact external bundle bytes.
    #[serde(default)]
    #[validate(regex(
        path = *EXTERNAL_BUNDLE_SHA256_PATTERN,
        message = "external_bundle_sha256 must be a 64-character hex SHA-256"
    ))]
    pub external_bundle_sha256: Option<String>,
    /// Optional browser Subresource Integrity value for the first-party script.
    #[serde(default)]
    #[validate(custom(function = "validate_external_bundle_sri"))]
    pub external_bundle_sri: Option<String>,
    /// Bidders that should run client-side in the browser via native Prebid.js
    /// adapters instead of being routed through the server-side auction.
    ///
    /// These bidders are **not** absorbed into the `trustedServer` adapter and
    /// remain as standalone bids in each ad unit.  The corresponding Prebid.js
    /// adapter modules must be statically imported in the JS bundle so they are
    /// available at runtime.
    ///
    /// This list is independent of [`bidders`](Self::bidders) — the operator
    /// manages both lists explicitly.
    #[serde(default, deserialize_with = "crate::settings::vec_from_seq_or_map")]
    pub client_side_bidders: Vec<String>,
    /// GAM ad-unit-path suffixes excluded from Trusted Server refresh auctions.
    ///
    /// Matching is exact and case-sensitive. Excluded slots still refresh through
    /// GAM, but are not included in synthetic Prebid refresh ad units.
    #[serde(default, deserialize_with = "crate::settings::vec_from_seq_or_map")]
    #[validate(custom(function = "validate_excluded_gam_ad_unit_path_suffixes"))]
    pub excluded_gam_ad_unit_path_suffixes: Vec<String>,
    /// Compatibility sugar for per-bidder, per-zone param overrides.
    ///
    /// This preserves the natural `bidder -> zone -> params` config shape for
    /// the existing zone-based use case, but it is normalized into the
    /// canonical [`bid_param_override_rules`](Self::bid_param_override_rules)
    /// engine before runtime use.
    ///
    /// Example in TOML:
    /// ```toml
    /// [integrations.prebid.bid_param_zone_overrides.kargo]
    /// header       = {placementId = "_s2sHeaderId"}
    /// in_content   = {placementId = "_s2sContentId"}
    /// fixed_bottom = {placementId = "_s2sBottomId"}
    /// ```
    #[serde(default)]
    pub bid_param_zone_overrides: HashMap<String, HashMap<String, serde_json::Map<String, Json>>>,
    /// Compatibility sugar for static per-bidder parameter overrides.
    ///
    /// These rules are normalized into the canonical
    /// [`bid_param_override_rules`](Self::bid_param_override_rules) engine and
    /// therefore share the same validation and precedence behavior as explicit
    /// rules.
    ///
    /// Example in TOML:
    /// ```toml
    /// [integrations.prebid.bid_param_overrides.bidder-name]
    /// param1 = 12345
    /// param2 = "value"
    /// ```
    #[serde(default)]
    pub bid_param_overrides: HashMap<String, serde_json::Map<String, Json>>,
    /// Canonical ordered bidder-param override rules.
    ///
    /// Each rule has structured `when` matchers and a non-empty `set` object
    /// that is shallow-merged into the bidder params when every matcher
    /// matches. Compatibility fields such as [`bid_param_overrides`](Self::bid_param_overrides)
    /// and [`bid_param_zone_overrides`](Self::bid_param_zone_overrides) are
    /// normalized into the same runtime rule engine before request handling.
    ///
    /// Example in TOML:
    /// ```toml
    /// [[integrations.prebid.bid_param_override_rules]]
    /// when.bidder = "kargo"
    /// when.zone = "header"
    /// set = { placementId = "_abc" }
    /// ```
    #[serde(default)]
    pub bid_param_override_rules: Vec<BidParamOverrideRule>,
    /// How consent signals are forwarded to Prebid Server.
    ///
    /// - `openrtb_only` — consent in `OpenRTB` body only, no `Cookie` header
    /// - `cookies_only` — allowlisted consent cookies, with body fallback for unsafe values
    /// - `both` — allowlisted consent cookies and body consent (default)
    #[serde(default)]
    pub consent_forwarding: ConsentForwardingMode,
    /// Strip `nurl` and `burl` from PBS bids before they reach `window.tsjs.bids`.
    ///
    /// Set to `true` when the PBS deployment is configured to fire win/billing
    /// notifications server-side (e.g. `ext.prebid.events.enabled`), so the
    /// client does not double-fire them via `sendBeacon`. Default: `false`.
    #[serde(default)]
    pub suppress_nurl: bool,
    /// Bidder seats whose `nurl` and `burl` should be stripped before they reach
    /// `window.tsjs.bids`.
    ///
    /// Use this when only specific PBS seats fire win/billing notifications
    /// internally. The global [`suppress_nurl`](Self::suppress_nurl) switch still
    /// suppresses every bidder when set.
    #[serde(default, deserialize_with = "crate::settings::vec_from_seq_or_map")]
    pub suppress_nurl_bidders: Vec<String>,
}

#[cfg(test)]
impl IntegrationConfig for LegacyPrebidServerConfig {
    fn is_enabled(&self) -> bool {
        self.enabled
    }
}

/// CLI build inputs retained in app config but ignored safely by the runtime.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PrebidBundleBuildConfig {
    /// Typed Prebid.js module selections consumed by `ts prebid client`.
    #[serde(default)]
    pub modules: PrebidBundleModulesConfig,
}

/// Exact Prebid.js module stems selected by `ts prebid client`.
///
/// The CLI validates these values. The runtime only parses them so app config
/// carrying build inputs remains loadable.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PrebidBundleModulesConfig {
    /// Bidder adapter module stems.
    #[serde(default)]
    pub bidder: Vec<String>,
    /// User ID module stems; omission selects the generator's curated preset.
    #[serde(default)]
    pub user_id: Option<Vec<String>>,
    /// Analytics adapter module stems; omission selects no analytics adapters.
    #[serde(default)]
    pub analytics: Option<Vec<String>>,
}

/// Browser behavior installed by the Prebid integration.
#[derive(Debug, Default, Copy, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PrebidMode {
    /// Install the Trusted Server bidder and publisher auction integration.
    #[default]
    Auction,
    /// Capture native IDs and merge the server mirror into publisher auctions.
    Identity,
}

/// Prebid's consent-hash field lists, disabled-COPPA representation and
/// contribution of a consent handler without data.
///
/// Request transport for Additional Consent and Google Consent Mode is not
/// supported; publishers enabling those signals can still differ.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PrebidConsentHashFormat {
    /// Prebid.js through 11.13: two TCF fields, literal `0` for COPPA, and
    /// the hash of JSON `null` for a handler without data.
    #[default]
    Legacy,
    /// Prebid.js 11.14 through 11.40: two TCF fields, hashed COPPA `false`,
    /// and an empty contribution for a handler without data.
    WithCoppa,
    /// Prebid.js 11.41 through 11.53: three TCF fields, hashed COPPA `false`,
    /// and an empty contribution for a handler without data.
    WithAddtlConsent,
    /// Prebid.js 11.54 onward: three TCF fields, hashed COPPA `false`, and
    /// the hash of JSON `null` for a handler without data.
    WithNullHash,
}

/// Browser Prebid integration and companion-cookie compatibility settings.
#[derive(Debug, Clone, Deserialize, Serialize, Validate)]
#[serde(deny_unknown_fields)]
pub struct PrebidIntegrationConfig {
    /// Browser integration mode; defaults to [`PrebidMode::Auction`].
    #[serde(default)]
    pub mode: PrebidMode,
    /// Format used for `SharedID`'s server-written consent-hash companion.
    #[serde(default)]
    pub consent_hash_format: PrebidConsentHashFormat,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u32,
    #[serde(default)]
    pub debug: bool,
    #[serde(
        default = "default_script_patterns",
        deserialize_with = "crate::settings::vec_from_seq_or_map"
    )]
    pub script_patterns: Vec<String>,
    #[serde(default)]
    #[validate(custom(function = "validate_external_bundle_url"))]
    pub external_bundle_url: Option<String>,
    #[serde(default)]
    #[validate(regex(
        path = *EXTERNAL_BUNDLE_SHA256_PATTERN,
        message = "external_bundle_sha256 must be a 64-character hex SHA-256"
    ))]
    pub external_bundle_sha256: Option<String>,
    #[serde(default)]
    #[validate(custom(function = "validate_external_bundle_sri"))]
    pub external_bundle_sri: Option<String>,
    #[serde(default, deserialize_with = "crate::settings::vec_from_seq_or_map")]
    pub client_side_bidders: Vec<String>,
    #[serde(default, deserialize_with = "crate::settings::vec_from_seq_or_map")]
    #[validate(custom(function = "validate_excluded_gam_ad_unit_path_suffixes"))]
    pub excluded_gam_ad_unit_path_suffixes: Vec<String>,
    /// Prebid User ID modules that Trusted Server installs and keeps installed.
    ///
    /// Each entry is forwarded to Prebid.js verbatim; publisher-configured
    /// entries with other names are preserved. Names must be unique, and no two
    /// names may resolve to the same Prebid User ID submodule.
    #[serde(default)]
    #[validate(nested, custom(function = "validate_unique_managed_user_id_names"))]
    pub managed_user_ids: Vec<PrebidManagedUserIdConfig>,
    /// CLI-only external bundle build inputs; runtime registration ignores these fields.
    #[serde(default)]
    pub bundle: PrebidBundleBuildConfig,
}

impl Default for PrebidIntegrationConfig {
    fn default() -> Self {
        Self {
            mode: PrebidMode::default(),
            consent_hash_format: PrebidConsentHashFormat::default(),
            enabled: default_enabled(),
            account_id: None,
            timeout_ms: default_timeout_ms(),
            debug: false,
            script_patterns: default_script_patterns(),
            external_bundle_url: None,
            external_bundle_sha256: None,
            external_bundle_sri: None,
            client_side_bidders: Vec::new(),
            excluded_gam_ad_unit_path_suffixes: Vec::new(),
            managed_user_ids: Vec::new(),
            bundle: PrebidBundleBuildConfig::default(),
        }
    }
}

impl PrebidIntegrationConfig {
    /// Reports whether Prebid's interception removes an element with this `src` or `href` value.
    ///
    /// The query and fragment are ignored, and the URL path is matched against
    /// [`Self::script_patterns`] case-insensitively.
    pub(crate) fn matches_script_url(&self, attr_value: &str) -> bool {
        let trimmed = attr_value.trim();
        let without_query = trimmed.split(['?', '#']).next().unwrap_or(trimmed);

        if self.matches_script_pattern(without_query) {
            return true;
        }

        if !without_query.starts_with('/')
            && !without_query.starts_with("//")
            && !without_query.contains("://")
        {
            let with_slash = format!("/{without_query}");
            if self.matches_script_pattern(&with_slash) {
                return true;
            }
        }

        let parsed = if without_query.starts_with("//") {
            ParsedUrl::parse(&format!("https:{without_query}"))
        } else {
            ParsedUrl::parse(without_query)
        };

        parsed
            .ok()
            .is_some_and(|url| self.matches_script_pattern(url.path()))
    }

    /// Reports whether a request path matches one of [`Self::script_patterns`].
    fn matches_script_pattern(&self, path: &str) -> bool {
        // Normalize path to lowercase for case-insensitive matching
        let path_lower = path.to_ascii_lowercase();

        // Check if path matches any configured pattern
        for pattern in &self.script_patterns {
            let pattern_lower = pattern.to_ascii_lowercase();

            // Check for wildcard patterns: /* or {*name}
            if pattern_lower.ends_with("/*") || pattern_lower.contains("{*") {
                // Extract prefix before the wildcard
                let prefix = if pattern_lower.ends_with("/*") {
                    &pattern_lower[..pattern_lower.len() - 1] // Remove trailing *
                } else {
                    // Find {* and extract prefix before it
                    pattern_lower.split("{*").next().unwrap_or("")
                };

                if path_lower.starts_with(prefix) {
                    // Check if it ends with a known Prebid script suffix
                    if PREBID_SCRIPT_SUFFIXES
                        .iter()
                        .any(|suffix| path_lower.ends_with(suffix))
                    {
                        return true;
                    }
                }
            } else {
                // Exact match or suffix match
                if path_lower.ends_with(&pattern_lower) {
                    return true;
                }
            }
        }
        false
    }
}

impl IntegrationConfig for PrebidIntegrationConfig {
    fn is_enabled(&self) -> bool {
        self.enabled
    }
}

#[cfg(test)]
impl From<&LegacyPrebidServerConfig> for PrebidIntegrationConfig {
    fn from(config: &LegacyPrebidServerConfig) -> Self {
        Self {
            mode: PrebidMode::default(),
            consent_hash_format: PrebidConsentHashFormat::default(),
            enabled: config.enabled,
            account_id: config.account_id.clone(),
            timeout_ms: config.timeout_ms,
            debug: config.debug,
            script_patterns: config.script_patterns.clone(),
            external_bundle_url: config.external_bundle_url.clone(),
            external_bundle_sha256: config.external_bundle_sha256.clone(),
            external_bundle_sri: config.external_bundle_sri.clone(),
            client_side_bidders: config.client_side_bidders.clone(),
            excluded_gam_ad_unit_path_suffixes: config.excluded_gam_ad_unit_path_suffixes.clone(),
            managed_user_ids: config.managed_user_ids.clone(),
            bundle: PrebidBundleBuildConfig::default(),
        }
    }
}

#[cfg(test)]
fn remove_aps_bidders(config: &mut LegacyPrebidServerConfig) {
    for (field, bidders) in [
        ("bidders", &mut config.bidders),
        ("client_side_bidders", &mut config.client_side_bidders),
    ] {
        let original_len = bidders.len();
        bidders.retain(|bidder| !bidder.eq_ignore_ascii_case("aps"));
        if bidders.len() != original_len {
            log::warn!(
                "prebid: ignoring APS in integrations.prebid.{field}; configure APS under [integrations.aps]"
            );
        }
    }
}

fn excluded_gam_ad_unit_path_suffix_validation_error(message: &'static str) -> ValidationError {
    let mut error = ValidationError::new("invalid_gam_ad_unit_path_suffix");
    error.message = Some(message.into());
    error
}

fn validate_excluded_gam_ad_unit_path_suffix(value: &str) -> Result<(), ValidationError> {
    if value.trim() != value {
        return Err(excluded_gam_ad_unit_path_suffix_validation_error(
            "excluded_gam_ad_unit_path_suffixes entries must not have surrounding whitespace",
        ));
    }

    if value.is_empty() {
        return Err(excluded_gam_ad_unit_path_suffix_validation_error(
            "excluded_gam_ad_unit_path_suffixes entries must not be empty",
        ));
    }

    if !value.starts_with('/') {
        return Err(excluded_gam_ad_unit_path_suffix_validation_error(
            "excluded_gam_ad_unit_path_suffixes entries must start with '/'",
        ));
    }

    if value == "/" {
        return Err(excluded_gam_ad_unit_path_suffix_validation_error(
            "excluded_gam_ad_unit_path_suffixes entries must identify a non-root path suffix",
        ));
    }

    Ok(())
}

fn validate_excluded_gam_ad_unit_path_suffixes(values: &[String]) -> Result<(), ValidationError> {
    for value in values {
        validate_excluded_gam_ad_unit_path_suffix(value)?;
    }

    Ok(())
}

#[cfg(test)]
fn canonicalize_excluded_gam_ad_unit_path_suffixes(config: &mut LegacyPrebidServerConfig) {
    let mut canonical = Vec::with_capacity(config.excluded_gam_ad_unit_path_suffixes.len());
    for suffix in std::mem::take(&mut config.excluded_gam_ad_unit_path_suffixes) {
        if !canonical.contains(&suffix) {
            canonical.push(suffix);
        }
    }
    config.excluded_gam_ad_unit_path_suffixes = canonical;
}

#[cfg(test)]
fn load_config(
    settings: &Settings,
) -> Result<Option<LegacyPrebidServerConfig>, Report<TrustedServerError>> {
    let Some(mut config) =
        settings.integration_config::<LegacyPrebidServerConfig>(PREBID_INTEGRATION_ID)?
    else {
        return Ok(None);
    };
    canonicalize_excluded_gam_ad_unit_path_suffixes(&mut config);
    remove_aps_bidders(&mut config);
    Ok(Some(config))
}

/// Validate enabled Prebid config using the same startup-only checks as runtime registration.
///
/// # Errors
///
/// Returns a configuration error if enabled Prebid settings fail typed parsing,
/// schema validation, or bidder-param override compilation.
#[cfg(test)]
pub fn validate_config_for_startup(
    settings: &Settings,
) -> Result<Option<LegacyPrebidServerConfig>, Report<TrustedServerError>> {
    let Some(config) = load_config(settings)? else {
        return Ok(None);
    };
    BidParamOverrideEngine::try_from_config(&config)?;
    validate_external_bundle_config(&config, &settings.proxy.allowed_domains)?;
    Ok(Some(config))
}

/// Canonical bidder-param override rule.
///
/// A rule matches against the request-time facts in [`BidParamOverrideWhen`]
/// and shallow-merges [`set`](Self::set) into the bidder params when all
/// populated matchers are equal.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BidParamOverrideRule {
    /// Structured exact-match conditions for this rule.
    pub when: BidParamOverrideWhen,
    /// Parameters shallow-merged into bidder params when the rule matches.
    /// Top-level keys in this object are inserted or replaced; nested objects
    /// are replaced wholesale rather than recursed into.
    pub set: serde_json::Map<String, Json>,
}

/// Structured exact-match conditions for a [`BidParamOverrideRule`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BidParamOverrideWhen {
    /// Bidder name matcher.
    #[serde(default)]
    pub bidder: Option<String>,
    /// Zone matcher from `mediaTypes.banner.name` propagated via
    /// `trustedServer.zone`.
    #[serde(default)]
    pub zone: Option<String>,
}

fn default_timeout_ms() -> u32 {
    1000
}

#[cfg(test)]
fn default_bidders() -> Vec<String> {
    vec!["mocktioneer".to_string()]
}

fn default_enabled() -> bool {
    true
}

/// Default suffixes that identify Prebid scripts
const PREBID_SCRIPT_SUFFIXES: &[&str] = &[
    "/prebid.js",
    "/prebid.min.js",
    "/prebidjs.js",
    "/prebidjs.min.js",
];

fn default_script_patterns() -> Vec<String> {
    PREBID_SCRIPT_SUFFIXES
        .iter()
        .map(|&s| s.to_owned())
        .collect()
}

fn validate_external_bundle_url(value: &str) -> Result<(), ValidationError> {
    let url = Url::parse(value).map_err(|_| {
        let mut err = ValidationError::new("invalid_external_bundle_url");
        err.message = Some("external_bundle_url must be a valid absolute URL".into());
        err
    })?;

    if url.scheme() != "https" {
        let mut err = ValidationError::new("invalid_external_bundle_scheme");
        err.message = Some("external_bundle_url must use https".into());
        return Err(err);
    }

    if url.host_str().is_none() {
        let mut err = ValidationError::new("missing_external_bundle_host");
        err.message = Some("external_bundle_url must include a host".into());
        return Err(err);
    }

    Ok(())
}

/// Exact hex SHA-256: 64 hex digits. Used by the built-in `regex` validator on
/// [`PrebidIntegrationConfig::external_bundle_sha256`].
static EXTERNAL_BUNDLE_SHA256_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9a-fA-F]{64}$").expect("SHA-256 hex regex should compile"));

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum ExternalBundleSriAlgorithm {
    Sha256,
    Sha384,
    Sha512,
}

impl ExternalBundleSriAlgorithm {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "sha256" => Some(Self::Sha256),
            "sha384" => Some(Self::Sha384),
            "sha512" => Some(Self::Sha512),
            _ => None,
        }
    }

    fn expected_digest_len(self) -> usize {
        match self {
            Self::Sha256 => 32,
            Self::Sha384 => 48,
            Self::Sha512 => 64,
        }
    }
}

fn external_bundle_sri_validation_error(message: &'static str) -> ValidationError {
    let mut err = ValidationError::new("invalid_external_bundle_sri");
    err.message = Some(message.into());
    err
}

fn parse_external_bundle_sri(value: &str) -> Result<(), ValidationError> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed != value {
        return Err(external_bundle_sri_validation_error(
            "external_bundle_sri must be non-empty with no surrounding whitespace",
        ));
    }

    for token in trimmed.split_ascii_whitespace() {
        let Some((algorithm_raw, digest_raw)) = token.split_once('-') else {
            return Err(external_bundle_sri_validation_error(
                "external_bundle_sri entries must use algorithm-digest format",
            ));
        };

        let Some(algorithm) = ExternalBundleSriAlgorithm::parse(algorithm_raw) else {
            return Err(external_bundle_sri_validation_error(
                "external_bundle_sri must use sha256, sha384, or sha512",
            ));
        };

        if digest_raw.is_empty() {
            return Err(external_bundle_sri_validation_error(
                "external_bundle_sri digest must be non-empty",
            ));
        }

        let digest = BASE64_STANDARD
            .decode(digest_raw)
            .or_else(|_| BASE64_STANDARD_NO_PAD.decode(digest_raw))
            .map_err(|_| {
                external_bundle_sri_validation_error("external_bundle_sri digest must be base64")
            })?;

        if digest.len() != algorithm.expected_digest_len() {
            return Err(external_bundle_sri_validation_error(
                "external_bundle_sri digest length does not match its algorithm",
            ));
        }
    }

    Ok(())
}

fn validate_external_bundle_sri(value: &str) -> Result<(), ValidationError> {
    parse_external_bundle_sri(value)
}

fn validate_external_bundle_url_allowed(
    external_bundle_url: Option<&str>,
    allowed_domains: &[String],
) -> Result<(), Report<TrustedServerError>> {
    let url = external_bundle_url.ok_or_else(|| {
        Report::new(TrustedServerError::Configuration {
            message: "integrations.prebid.external_bundle_url is required when prebid is enabled"
                .to_string(),
        })
    })?;

    let parsed = Url::parse(url).map_err(|_| {
        Report::new(TrustedServerError::Configuration {
            message: "integrations.prebid.external_bundle_url must be a valid absolute URL"
                .to_string(),
        })
    })?;

    if parsed.scheme() != "https" {
        return Err(Report::new(TrustedServerError::Configuration {
            message: "integrations.prebid.external_bundle_url must use https".to_string(),
        }));
    }

    let host = parsed.host_str().ok_or_else(|| {
        Report::new(TrustedServerError::Configuration {
            message: "integrations.prebid.external_bundle_url must include a host".to_string(),
        })
    })?;

    if allowed_domains.is_empty() {
        return Err(Report::new(TrustedServerError::Configuration {
            message:
                "proxy.allowed_domains must include the external Prebid bundle host when integrations.prebid.external_bundle_url is configured"
                    .to_string(),
        }));
    }

    if !allowed_domains
        .iter()
        .any(|pattern| is_host_allowed(host, pattern))
    {
        return Err(Report::new(TrustedServerError::Configuration {
            message: format!(
                "integrations.prebid.external_bundle_url host `{host}` is not permitted by proxy.allowed_domains"
            ),
        }));
    }

    Ok(())
}

pub(crate) fn validate_browser_config_for_startup(
    config: &PrebidIntegrationConfig,
    allowed_domains: &[String],
) -> Result<(), Report<TrustedServerError>> {
    validate_external_bundle_url_allowed(config.external_bundle_url.as_deref(), allowed_domains)
}

pub(crate) fn validate_browser_bidder_ownership(
    config: &PrebidIntegrationConfig,
    plan: &AuctionPlan,
) -> Result<(), Report<TrustedServerError>> {
    if !plan.enabled() {
        return Ok(());
    }

    let server_side = plan
        .browser_bidder_codes()
        .collect::<std::collections::BTreeSet<_>>();
    let conflicts = config
        .client_side_bidders
        .iter()
        .filter(|bidder| server_side.contains(bidder.as_str()))
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    if conflicts.is_empty() {
        return Ok(());
    }

    Err(Report::new(TrustedServerError::Configuration {
        message: format!(
            "Prebid bidders must have exactly one browser owner; configured as both client-side and server-side: {}",
            conflicts.into_iter().collect::<Vec<_>>().join(", ")
        ),
    }))
}

#[cfg(test)]
fn validate_external_bundle_config(
    config: &LegacyPrebidServerConfig,
    allowed_domains: &[String],
) -> Result<(), Report<TrustedServerError>> {
    validate_external_bundle_url_allowed(config.external_bundle_url.as_deref(), allowed_domains)
}

pub struct PrebidIntegration {
    config: PrebidIntegrationConfig,
    planned_head_inserts: Option<Vec<String>>,
    #[cfg(test)]
    legacy_config: Option<LegacyPrebidServerConfig>,
    #[cfg(test)]
    engine: Arc<BidParamOverrideEngine>,
}

impl PrebidIntegration {
    #[cfg(test)]
    fn try_new(config: LegacyPrebidServerConfig) -> Result<Arc<Self>, Report<TrustedServerError>> {
        let engine = Arc::new(BidParamOverrideEngine::try_from_config(&config)?);
        Ok(Arc::new(Self {
            config: PrebidIntegrationConfig::from(&config),
            planned_head_inserts: None,
            legacy_config: Some(config),
            engine,
        }))
    }

    #[cfg(test)]
    fn new(config: LegacyPrebidServerConfig) -> Arc<Self> {
        Self::try_new(config).expect("should compile prebid bid param overrides")
    }

    fn for_browser_plan(config: &PrebidIntegrationConfig, plan: &AuctionPlan) -> Arc<Self> {
        let mut integration = Self {
            config: config.clone(),
            planned_head_inserts: None,
            #[cfg(test)]
            legacy_config: None,
            #[cfg(test)]
            engine: Arc::new(BidParamOverrideEngine::default()),
        };
        integration.planned_head_inserts = Some(integration.head_inserts_for_plan(config, plan));
        Arc::new(integration)
    }

    #[cfg(test)]
    fn auction_provider(&self) -> PrebidAuctionProvider {
        PrebidAuctionProvider {
            config: self
                .legacy_config
                .clone()
                .expect("should retain legacy config for legacy provider tests"),
            bid_param_override_engine: Arc::clone(&self.engine),
        }
    }

    fn matches_script_url(&self, attr_value: &str) -> bool {
        self.config.matches_script_url(attr_value)
    }

    fn matches_script_pattern(&self, path: &str) -> bool {
        self.config.matches_script_pattern(path)
    }

    fn handle_script_handler(
        &self,
    ) -> Result<http::Response<EdgeBody>, Report<TrustedServerError>> {
        let body = "// Script overridden by Trusted Server\n";

        let mut response = http::Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, PREBID_BUNDLE_CONTENT_TYPE)
            .body(EdgeBody::from(body))
            .change_context(TrustedServerError::Prebid {
                message: "Failed to build Prebid script handler response".to_string(),
            })?;
        // Let a late preload reuse the placeholder, but expire it quickly because
        // this URL serves the real script when Trusted Server stops handling it.
        CachePolicy {
            browser_ttl: Some(Duration::from_secs(60)),
            ..CachePolicy::private_revalidate()
        }
        .apply_to_headers(response.headers_mut(), EdgeCacheHeader::None);
        Ok(response)
    }

    fn external_bundle_script_tag(&self) -> String {
        external_bundle_script_tag(
            self.config.external_bundle_sha256.as_deref(),
            self.config.external_bundle_sri.as_deref(),
        )
    }

    /// Build the prepared browser injection from browser settings and validated routes.
    pub(crate) fn head_inserts_for_plan(
        &self,
        browser_config: &PrebidIntegrationConfig,
        plan: &AuctionPlan,
    ) -> Vec<String> {
        let payload = InjectedPrebidClientConfig {
            server_side_bidders: Some(if plan.enabled() {
                plan.browser_bidder_codes().collect()
            } else {
                Vec::new()
            }),
            auction_enabled: plan.enabled(),
            ..InjectedPrebidClientConfig::from(browser_config)
        };
        let config_json = serialize_injected_prebid_config(&payload);

        vec![
            injected_prebid_config_script(&config_json),
            external_bundle_script_tag(
                browser_config.external_bundle_sha256.as_deref(),
                browser_config.external_bundle_sri.as_deref(),
            ),
        ]
    }

    fn is_managed_external(&self) -> bool {
        self.config.external_bundle_url.is_some()
    }

    fn external_bundle_request_cache_mode(
        &self,
        req: &http::Request<EdgeBody>,
    ) -> Result<Option<ExternalBundleCacheMode>, Report<TrustedServerError>> {
        let versions = req
            .uri()
            .query()
            .map(|query| {
                url::form_urlencoded::parse(query.as_bytes())
                    .filter(|(key, _)| key == "v")
                    .map(|(_, value)| value.into_owned())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        if versions.len() > 1 {
            return Ok(None);
        }

        let requested_version = versions.first().map(String::as_str);
        match (
            self.config.external_bundle_sha256.as_deref(),
            requested_version,
        ) {
            (None, Some(_)) => Ok(None),
            (Some(expected), Some(actual)) if expected != actual => Ok(None),
            (Some(_), Some(_)) => Ok(Some(ExternalBundleCacheMode::Immutable)),
            _ => Ok(Some(ExternalBundleCacheMode::Revalidate)),
        }
    }

    fn apply_external_bundle_headers(
        &self,
        response: &mut http::Response<EdgeBody>,
        mode: ExternalBundleCacheMode,
    ) {
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static(PREBID_BUNDLE_CONTENT_TYPE),
        );
        response.headers_mut().insert(
            header::HeaderName::from_static(PREBID_BUNDLE_NOSNIFF_HEADER),
            HeaderValue::from_static(PREBID_BUNDLE_NOSNIFF_VALUE),
        );

        match mode {
            ExternalBundleCacheMode::Immutable => {
                response.headers_mut().insert(
                    header::CACHE_CONTROL,
                    HeaderValue::from_static(PREBID_BUNDLE_IMMUTABLE_CACHE_CONTROL),
                );
                if let Some(sha256) = self.config.external_bundle_sha256.as_deref() {
                    response.headers_mut().insert(
                        header::ETAG,
                        HeaderValue::from_str(&format!("\"sha256:{sha256}\""))
                            .expect("should build etag header"),
                    );
                }
            }
            ExternalBundleCacheMode::Revalidate => {
                response.headers_mut().insert(
                    header::CACHE_CONTROL,
                    HeaderValue::from_static(PREBID_BUNDLE_REVALIDATION_CACHE_CONTROL),
                );
                if let Some(sha256) = self.config.external_bundle_sha256.as_deref() {
                    response.headers_mut().insert(
                        header::ETAG,
                        HeaderValue::from_str(&format!("\"sha256:{sha256}\""))
                            .expect("should build etag header"),
                    );
                }
            }
        }
    }

    fn sanitize_external_bundle_response(
        &self,
        response: http::Response<EdgeBody>,
        mode: ExternalBundleCacheMode,
    ) -> http::Response<EdgeBody> {
        let status = response.status();
        let content_encoding = response.headers().get(header::CONTENT_ENCODING).cloned();
        let body = response.into_body();

        let mut sanitized = http::Response::builder()
            .status(status)
            .body(body)
            .expect("should build sanitized response");

        if let Some(content_encoding) = content_encoding {
            sanitized
                .headers_mut()
                .insert(header::CONTENT_ENCODING, content_encoding);
        }

        if status == StatusCode::OK {
            self.apply_external_bundle_headers(&mut sanitized, mode);
        } else {
            sanitized.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static(PREBID_BUNDLE_ERROR_CONTENT_TYPE),
            );
            sanitized.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static(PREBID_BUNDLE_ERROR_CACHE_CONTROL),
            );
            sanitized.headers_mut().insert(
                header::HeaderName::from_static(PREBID_BUNDLE_NOSNIFF_HEADER),
                HeaderValue::from_static(PREBID_BUNDLE_NOSNIFF_VALUE),
            );
        }

        sanitized
    }

    async fn handle_external_bundle(
        &self,
        settings: &Settings,
        services: &RuntimeServices,
        req: http::Request<EdgeBody>,
    ) -> Result<http::Response<EdgeBody>, Report<TrustedServerError>> {
        let Some(cache_mode) = self.external_bundle_request_cache_mode(&req)? else {
            return Ok(http::Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(EdgeBody::from("Not Found"))
                .expect("should build not found response"));
        };

        let target_url = self.config.external_bundle_url.as_deref().ok_or_else(|| {
            Report::new(TrustedServerError::Configuration {
                message:
                    "integrations.prebid.external_bundle_url is required when prebid is enabled"
                        .to_string(),
            })
        })?;

        let proxy_config = ProxyRequestConfig::new(target_url)
            .without_forward_headers()
            .with_streaming()
            .with_allowed_domains(&settings.proxy.allowed_domains)
            .with_https_only();

        let response = proxy_request(settings, req, proxy_config, services).await?;
        Ok(self.sanitize_external_bundle_response(response, cache_mode))
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum ExternalBundleCacheMode {
    Immutable,
    Revalidate,
}

fn escape_html_attr(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn external_bundle_script_src(sha256: Option<&str>) -> String {
    match sha256 {
        Some(sha256) => format!("{PREBID_BUNDLE_ROUTE}?v={sha256}"),
        None => PREBID_BUNDLE_ROUTE.to_string(),
    }
}

fn external_bundle_script_tag(sha256: Option<&str>, sri: Option<&str>) -> String {
    let src = external_bundle_script_src(sha256);
    let integrity = sri
        .map(|value| format!(" integrity=\"{}\"", escape_html_attr(value)))
        .unwrap_or_default();

    format!("<script src=\"{src}\"{integrity} defer></script>")
}

#[cfg(test)]
fn build(
    settings: &Settings,
) -> Result<Option<Arc<PrebidIntegration>>, Report<TrustedServerError>> {
    let Some(config) = load_config(settings)? else {
        return Ok(None);
    };

    validate_external_bundle_config(&config, &settings.proxy.allowed_domains)?;

    // Warn about bidders that appear in both lists — this is likely a config
    // mistake. A bidder should be in either `bidders` (server-side) or
    // `client_side_bidders` (browser-side), not both.
    for bidder in &config.client_side_bidders {
        if config.bidders.iter().any(|b| b == bidder) {
            log::warn!(
                "prebid: bidder \"{}\" is in both bidders and client_side_bidders — \
                 it will run server-side AND be left for client-side, which is likely unintended",
                bidder
            );
        }
    }

    Ok(Some(PrebidIntegration::try_new(config)?))
}

/// Register the Prebid integration when enabled.
///
/// # Errors
///
/// Returns an error when the Prebid integration is enabled with invalid
/// configuration.
pub fn register_for_plan(
    settings: &Settings,
    plan: &AuctionPlan,
) -> Result<Option<IntegrationRegistration>, Report<TrustedServerError>> {
    let Some(mut config) =
        settings.integration_config::<PrebidIntegrationConfig>(PREBID_INTEGRATION_ID)?
    else {
        return Ok(None);
    };
    let mut canonical = Vec::with_capacity(config.excluded_gam_ad_unit_path_suffixes.len());
    for suffix in std::mem::take(&mut config.excluded_gam_ad_unit_path_suffixes) {
        if !canonical.contains(&suffix) {
            canonical.push(suffix);
        }
    }
    config.excluded_gam_ad_unit_path_suffixes = canonical;
    validate_browser_config_for_startup(&config, &settings.proxy.allowed_domains)?;
    validate_browser_bidder_ownership(&config, plan)?;
    let integration = PrebidIntegration::for_browser_plan(&config, plan);
    Ok(Some(
        IntegrationRegistration::builder(PREBID_INTEGRATION_ID)
            .with_proxy(integration.clone())
            .with_attribute_rewriter(integration.clone())
            .with_head_injector(integration)
            .with_deferred_js()
            .build(),
    ))
}

#[cfg(test)]
#[allow(clippy::missing_errors_doc)]
pub fn register(
    settings: &Settings,
) -> Result<Option<IntegrationRegistration>, Report<TrustedServerError>> {
    let Some(integration) = build(settings)? else {
        return Ok(None);
    };

    Ok(Some(
        IntegrationRegistration::builder(PREBID_INTEGRATION_ID)
            .with_proxy(integration.clone())
            .with_attribute_rewriter(integration.clone())
            .with_head_injector(integration)
            .with_deferred_js()
            .build(),
    ))
}

#[async_trait(?Send)]
impl IntegrationProxy for PrebidIntegration {
    fn integration_name(&self) -> &'static str {
        PREBID_INTEGRATION_ID
    }

    fn routes(&self) -> Vec<IntegrationEndpoint> {
        let mut routes = vec![];

        routes.push(self.get("/bundle.js"));

        // Register routes for script removal patterns
        // Patterns can be exact paths (e.g., "/prebid.min.js") or use matchit wildcards
        // (e.g., "/static/prebid/{*rest}")
        for pattern in &self.config.script_patterns {
            // Intentional leak: runs once at startup and patterns are small.
            // `IntegrationEndpoint` requires `&'static str`.
            let static_path: &'static str = Box::leak(pattern.clone().into_boxed_str());
            routes.push(IntegrationEndpoint::get(static_path));
        }

        routes
    }

    async fn handle(
        &self,
        settings: &Settings,
        services: &RuntimeServices,
        req: http::Request<EdgeBody>,
    ) -> Result<http::Response<EdgeBody>, Report<TrustedServerError>> {
        let path = req.uri().path().to_string();
        let method = req.method().clone();

        match method {
            Method::GET if self.is_managed_external() && path == PREBID_BUNDLE_ROUTE => {
                self.handle_external_bundle(settings, services, req).await
            }
            // Serve empty JS for matching script patterns
            Method::GET if self.matches_script_pattern(&path) => self.handle_script_handler(),
            _ => http::Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(EdgeBody::from("Not Found"))
                .change_context(TrustedServerError::Prebid {
                    message: "Failed to build Prebid not found response".to_string(),
                }),
        }
    }
}

impl IntegrationAttributeRewriter for PrebidIntegration {
    fn integration_id(&self) -> &'static str {
        PREBID_INTEGRATION_ID
    }

    fn handles_attribute(&self, attribute: &str) -> bool {
        matches!(attribute, "src" | "href")
    }

    fn rewrite(
        &self,
        _attr_name: &str,
        attr_value: &str,
        _ctx: &IntegrationAttributeContext<'_>,
    ) -> AttributeRewriteAction {
        if self.matches_script_url(attr_value) {
            AttributeRewriteAction::remove_element()
        } else {
            AttributeRewriteAction::keep()
        }
    }
}

fn serialize_injected_prebid_config(payload: &impl Serialize) -> String {
    // JSON appears in script raw-text, where every less-than sign must be escaped.
    serde_json::to_string(payload)
        .unwrap_or_else(|error| {
            log::warn!("Prebid: failed to serialize client config: {error}");
            "{}".to_string()
        })
        .replace('<', "\\u003c")
}

fn injected_prebid_config_script(config_json: &str) -> String {
    format!(
        r#"<script>window.pbjs=window.pbjs||{{}};window.pbjs.que=window.pbjs.que||[];window.pbjs.cmd=window.pbjs.cmd||[];window.__tsjs_prebid={config_json};</script>"#
    )
}

impl IntegrationHeadInjector for PrebidIntegration {
    fn integration_id(&self) -> &'static str {
        PREBID_INTEGRATION_ID
    }

    fn head_inserts_with_identity_routes(
        &self,
        ctx: &IntegrationHtmlContext<'_>,
        can_read: bool,
        can_report: bool,
    ) -> Vec<String> {
        let mut inserts = self.head_inserts_with_ec_route(ctx, can_report);
        if can_read
            && crate::ec::sharedid::SharedIdStorage::from_managed_user_ids(
                &self.config.managed_user_ids,
            )
            .write_back_cookie()
            .is_some()
        {
            inserts.insert(
                1,
                format!(
                    r#"<script>window.__tsjs_prebid.sharedIdHashRoute="{}";</script>"#,
                    crate::ec::app::EC_PATH,
                ),
            );
        }
        inserts
    }

    fn head_inserts_with_ec_route(
        &self,
        ctx: &IntegrationHtmlContext<'_>,
        ec_route_available: bool,
    ) -> Vec<String> {
        let mut inserts = self.head_inserts(ctx);
        if self.config.mode == PrebidMode::Identity && ec_route_available {
            inserts.insert(
                1,
                format!(
                    r#"<script>window.__tsjs_prebid.ecRoute="{}";</script>"#,
                    crate::ec::app::EC_PATH,
                ),
            );
        }
        inserts
    }

    fn head_inserts(&self, _ctx: &IntegrationHtmlContext<'_>) -> Vec<String> {
        if let Some(inserts) = &self.planned_head_inserts {
            return inserts.clone();
        }
        let payload = InjectedPrebidClientConfig {
            bidders: Some({
                #[cfg(test)]
                {
                    self.legacy_config
                        .as_ref()
                        .map_or(&[][..], |config| config.bidders.as_slice())
                }
                #[cfg(not(test))]
                {
                    &[]
                }
            }),
            ..InjectedPrebidClientConfig::from(&self.config)
        };

        let config_json = serialize_injected_prebid_config(&payload);
        let mut inserts = vec![injected_prebid_config_script(&config_json)];

        inserts.push(self.external_bundle_script_tag());

        inserts
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InjectedManagedUserIdStorage<'a> {
    #[serde(rename = "type")]
    storage_type: PrebidUserIdStorageType,
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    refresh_in_seconds: Option<u32>,
}

impl<'a> From<&'a PrebidManagedUserIdStorage> for InjectedManagedUserIdStorage<'a> {
    fn from(storage: &'a PrebidManagedUserIdStorage) -> Self {
        Self {
            storage_type: storage.storage_type,
            name: &storage.name,
            expires: storage.expires,
            refresh_in_seconds: storage.refresh_in_seconds,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InjectedManagedUserId<'a> {
    name: &'a str,
    #[serde(skip_serializing_if = "serde_json::Map::is_empty")]
    params: &'a serde_json::Map<String, Json>,
    #[serde(skip_serializing_if = "Option::is_none")]
    storage: Option<InjectedManagedUserIdStorage<'a>>,
}

impl<'a> From<&'a PrebidManagedUserIdConfig> for InjectedManagedUserId<'a> {
    fn from(config: &'a PrebidManagedUserIdConfig) -> Self {
        Self {
            name: &config.name,
            params: &config.params,
            storage: config
                .storage
                .as_ref()
                .map(InjectedManagedUserIdStorage::from),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InjectedPrebidClientConfig<'a> {
    mode: PrebidMode,
    account_id: &'a str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    managed_user_ids: Vec<InjectedManagedUserId<'a>>,
    timeout: u32,
    debug: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    bidders: Option<&'a [String]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    server_side_bidders: Option<Vec<&'a str>>,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    client_side_bidders: &'a [String],
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    excluded_gam_ad_unit_path_suffixes: &'a [String],
    /// Whether the server auction is on. Declared last so it serializes last.
    auction_enabled: bool,
}

impl<'a> From<&'a PrebidIntegrationConfig> for InjectedPrebidClientConfig<'a> {
    fn from(config: &'a PrebidIntegrationConfig) -> Self {
        Self {
            mode: config.mode,
            account_id: config.account_id.as_deref().unwrap_or_default(),
            managed_user_ids: config
                .managed_user_ids
                .iter()
                .map(InjectedManagedUserId::from)
                .collect(),
            timeout: config.timeout_ms,
            debug: config.debug,
            bidders: None,
            server_side_bidders: None,
            client_side_bidders: &config.client_side_bidders,
            excluded_gam_ad_unit_path_suffixes: &config.excluded_gam_ad_unit_path_suffixes,
            auction_enabled: true,
        }
    }
}

/// Returns `true` when `params` is not a usable PBS bidder-params object — an
/// empty object `{}` or any non-object value such as `null`.
///
/// PBS rejects an imp whose `bidder.<name>` carries such a value, and it cannot
/// tell a fabricated empty from an explicitly supplied one — they are identical
/// bytes on the wire. The merge uses this to stop an unusable value from
/// clobbering real params, and the final pass uses it to drop whatever remains.
#[cfg(test)]
fn is_unusable_bidder_params(params: &Json) -> bool {
    // `None` covers non-object values (e.g. `null`); an empty map covers `{}`.
    params.as_object().is_none_or(serde_json::Map::is_empty)
}

#[cfg(test)]
fn expand_trusted_server_bidders(
    configured_bidders: &[String],
    params: &Json,
) -> HashMap<String, Json> {
    let per_bidder = params.get(BIDDER_PARAMS_KEY).and_then(Json::as_object);

    if configured_bidders.is_empty() {
        return per_bidder
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default();
    }

    configured_bidders
        .iter()
        .map(|bidder| {
            let value = per_bidder
                .and_then(|m| m.get(bidder).cloned())
                .unwrap_or_else(|| {
                    // No per-bidder map → use entire params as shared config
                    if per_bidder.is_some() {
                        Json::Object(Default::default())
                    } else {
                        params.clone()
                    }
                });
            (bidder.clone(), value)
        })
        .collect()
}

/// Shallow-merges `override_obj` into `params`.
///
/// When `params` is a JSON object, each top-level key in `override_obj` is
/// inserted or replaced in `params`. Nested objects are replaced wholesale —
/// they are not recursed into. When `params` is not an object, it is left
/// untouched to preserve pre-existing behavior.
///
/// Returns whether `params` was an object and the merge path ran.
fn merge_bidder_param_object(
    params: &mut Json,
    override_obj: &serde_json::Map<String, Json>,
) -> bool {
    if let Json::Object(base) = params {
        for (k, v) in override_obj {
            base.insert(k.clone(), v.clone());
        }

        true
    } else {
        false
    }
}

// ============================================================================
// Generic bid-parameter override engine
// ============================================================================

#[cfg(test)]
fn warn_unconfigured_bidder(config: &LegacyPrebidServerConfig, bidder: &str, field: &str) {
    if !config.bidders.iter().any(|b| b == bidder) {
        if config.client_side_bidders.iter().any(|b| b == bidder) {
            log::warn!(
                "prebid: {field} entry targets client-side-only bidder \
                 '{bidder}' — server-side override will never apply"
            );
        } else {
            log::warn!(
                "prebid: {field} entry references unconfigured bidder \
                 '{bidder}' — rule will never fire"
            );
        }
    }
}

#[derive(Debug, Default, Clone)]
pub(crate) struct BidParamOverrideEngine {
    rules: Vec<CompiledBidParamOverrideRule>,
    // Maps bidder name to the indices (into `rules`) of rules that constrain on that bidder.
    // Rules with no bidder constraint (zone-only or catch-all) are kept in `wildcard_indices`.
    // Both slices are in declaration order; `apply` merges them without allocation.
    bidder_index: HashMap<String, Vec<usize>>,
    wildcard_indices: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CompiledBidParamOverrideRule {
    bidder: Option<String>,
    zone: Option<String>,
    set: serde_json::Map<String, Json>,
}

#[derive(Debug, Copy, Clone)]
struct BidParamOverrideFacts<'a> {
    bidder: &'a str,
    zone: Option<&'a str>,
}

impl BidParamOverrideEngine {
    #[cfg(test)]
    fn try_from_config(
        config: &LegacyPrebidServerConfig,
    ) -> Result<Self, Report<TrustedServerError>> {
        let mut rules = Vec::new();

        let mut bidder_overrides = config.bid_param_overrides.iter().collect::<Vec<_>>();
        bidder_overrides.sort_by(|(left, _), (right, _)| left.as_str().cmp(right.as_str()));

        for (bidder, set) in bidder_overrides {
            warn_unconfigured_bidder(config, bidder, "bid_param_overrides");
            rules.push(CompiledBidParamOverrideRule::from_bidder_override(
                bidder.as_str(),
                set,
            )?);
        }

        let mut zone_overrides = config.bid_param_zone_overrides.iter().collect::<Vec<_>>();
        zone_overrides.sort_by(|(left, _), (right, _)| left.as_str().cmp(right.as_str()));

        for (bidder, zone_override_sets) in zone_overrides {
            warn_unconfigured_bidder(config, bidder, "bid_param_zone_overrides");
            let mut sorted_zone_overrides = zone_override_sets.iter().collect::<Vec<_>>();
            sorted_zone_overrides
                .sort_by(|(left, _), (right, _)| left.as_str().cmp(right.as_str()));

            for (zone, set) in sorted_zone_overrides {
                rules.push(CompiledBidParamOverrideRule::from_zone_override(
                    bidder.as_str(),
                    zone.as_str(),
                    set,
                )?);
            }
        }

        for rule in &config.bid_param_override_rules {
            if let Some(bidder) = &rule.when.bidder {
                warn_unconfigured_bidder(config, bidder, "bid_param_override_rules");
            }
            rules.push(CompiledBidParamOverrideRule::try_from(rule)?);
        }

        let mut bidder_index: HashMap<String, Vec<usize>> = HashMap::new();
        let mut wildcard_indices: Vec<usize> = Vec::new();
        for (idx, rule) in rules.iter().enumerate() {
            match &rule.bidder {
                Some(bidder) => bidder_index.entry(bidder.clone()).or_default().push(idx),
                None => wildcard_indices.push(idx),
            }
        }

        Ok(Self {
            rules,
            bidder_index,
            wildcard_indices,
        })
    }

    fn try_from_profile_config(
        bid_param_zone_overrides: &std::collections::BTreeMap<
            String,
            std::collections::BTreeMap<String, serde_json::Map<String, Json>>,
        >,
        bid_param_overrides: &std::collections::BTreeMap<String, serde_json::Map<String, Json>>,
        bid_param_override_rules: &[BidParamOverrideRule],
    ) -> Result<Self, Report<TrustedServerError>> {
        let mut rules = Vec::new();
        for (bidder, set) in bid_param_overrides {
            rules.push(CompiledBidParamOverrideRule::from_bidder_override(
                bidder, set,
            )?);
        }
        for (bidder, zone_override_sets) in bid_param_zone_overrides {
            for (zone, set) in zone_override_sets {
                rules.push(CompiledBidParamOverrideRule::from_zone_override(
                    bidder, zone, set,
                )?);
            }
        }
        for rule in bid_param_override_rules {
            rules.push(CompiledBidParamOverrideRule::try_from(rule)?);
        }
        let mut bidder_index: HashMap<String, Vec<usize>> = HashMap::new();
        let mut wildcard_indices = Vec::new();
        for (index, rule) in rules.iter().enumerate() {
            match &rule.bidder {
                Some(bidder) => bidder_index.entry(bidder.clone()).or_default().push(index),
                None => wildcard_indices.push(index),
            }
        }
        Ok(Self {
            rules,
            bidder_index,
            wildcard_indices,
        })
    }

    fn apply(&self, facts: BidParamOverrideFacts<'_>, params: &mut Json) {
        let bidder_indices = self.bidder_index.get(facts.bidder).map(Vec::as_slice);
        for idx in merged_rule_indices(&self.wildcard_indices, bidder_indices) {
            let rule = &self.rules[idx];
            if rule.matches(facts) {
                if merge_bidder_param_object(params, &rule.set) {
                    log::debug!(
                        "prebid: applying bidder param override for bidder '{}' zone {:?}: keys {:?}",
                        facts.bidder,
                        facts.zone,
                        rule.set.keys().collect::<Vec<_>>()
                    );
                } else {
                    log::debug!(
                        "prebid: skipping bidder param override for bidder '{}' zone {:?}: params is not a JSON object",
                        facts.bidder,
                        facts.zone
                    );
                }
            }
        }
    }

    /// Apply compiled profile rules to already centrally routed bidder params.
    pub(crate) fn apply_routed(&self, bidder: &str, zone: Option<&str>, params: &mut Json) {
        self.apply(BidParamOverrideFacts { bidder, zone }, params);
    }
}

/// Validate and compile server-side Prebid profile override fields.
///
/// This narrow hook shares the existing override compiler without coupling
/// auction-profile availability to the browser integration's enablement.
pub(crate) fn compile_profile_override_rules(
    bid_param_zone_overrides: &std::collections::BTreeMap<
        String,
        std::collections::BTreeMap<String, serde_json::Map<String, Json>>,
    >,
    bid_param_overrides: &std::collections::BTreeMap<String, serde_json::Map<String, Json>>,
    bid_param_override_rules: &[BidParamOverrideRule],
) -> Result<BidParamOverrideEngine, Report<TrustedServerError>> {
    BidParamOverrideEngine::try_from_profile_config(
        bid_param_zone_overrides,
        bid_param_overrides,
        bid_param_override_rules,
    )
}

fn merged_rule_indices<'a>(
    wildcard_indices: &'a [usize],
    bidder_indices: Option<&'a [usize]>,
) -> impl Iterator<Item = usize> + 'a {
    let mut wildcard = wildcard_indices.iter().copied().peekable();
    let mut bidder = bidder_indices.unwrap_or(&[]).iter().copied().peekable();

    std::iter::from_fn(move || match (wildcard.peek(), bidder.peek()) {
        (Some(wildcard_idx), Some(bidder_idx)) if wildcard_idx <= bidder_idx => wildcard.next(),
        (Some(_), Some(_)) => bidder.next(),
        (Some(_), None) => wildcard.next(),
        (None, Some(_)) => bidder.next(),
        (None, None) => None,
    })
}

impl CompiledBidParamOverrideRule {
    fn from_bidder_override(
        bidder: &str,
        set: &serde_json::Map<String, Json>,
    ) -> Result<Self, Report<TrustedServerError>> {
        Self::new(
            Some(bidder),
            None,
            set,
            &format!("integrations.prebid.bid_param_overrides.{bidder}"),
            false,
        )
    }

    fn from_zone_override(
        bidder: &str,
        zone: &str,
        set: &serde_json::Map<String, Json>,
    ) -> Result<Self, Report<TrustedServerError>> {
        Self::new(
            Some(bidder),
            Some(zone),
            set,
            &format!("integrations.prebid.bid_param_zone_overrides.{bidder}.{zone}"),
            false,
        )
    }

    fn new(
        bidder: Option<&str>,
        zone: Option<&str>,
        set: &serde_json::Map<String, Json>,
        source: &str,
        is_canonical: bool,
    ) -> Result<Self, Report<TrustedServerError>> {
        let bidder = bidder
            .map(|value| validate_override_matcher_string(value, "when.bidder", source))
            .transpose()?;
        let zone = zone
            .map(|value| validate_override_matcher_string(value, "when.zone", source))
            .transpose()?;

        if bidder.is_none() && zone.is_none() {
            return Err(Report::new(TrustedServerError::Configuration {
                message: format!("{source} must include at least one matcher"),
            }));
        }

        Ok(Self {
            bidder,
            zone,
            set: non_empty_override_object(set, source, is_canonical)?,
        })
    }

    fn matches(&self, facts: BidParamOverrideFacts<'_>) -> bool {
        if let Some(expected_bidder) = self.bidder.as_deref()
            && expected_bidder != facts.bidder
        {
            return false;
        }

        if let Some(expected_zone) = self.zone.as_deref()
            && facts.zone != Some(expected_zone)
        {
            return false;
        }

        true
    }
}

impl TryFrom<BidParamOverrideRule> for CompiledBidParamOverrideRule {
    type Error = Report<TrustedServerError>;

    fn try_from(rule: BidParamOverrideRule) -> Result<Self, Self::Error> {
        Self::try_from(&rule)
    }
}

impl TryFrom<&BidParamOverrideRule> for CompiledBidParamOverrideRule {
    type Error = Report<TrustedServerError>;

    fn try_from(rule: &BidParamOverrideRule) -> Result<Self, Self::Error> {
        Self::new(
            rule.when.bidder.as_deref(),
            rule.when.zone.as_deref(),
            &rule.set,
            "integrations.prebid.bid_param_override_rules[*]",
            true,
        )
    }
}

// Trims leading/trailing whitespace from config-side matcher strings so that
// accidental padding in TOML/JSON does not produce a silently non-matching rule.
// Runtime facts (bidder name, zone) are not trimmed — they come from controlled
// internal sources (bidder-map keys, trustedServer.zone) where whitespace is
// never expected. Matching is exact and case-sensitive after this normalisation.
fn validate_override_matcher_string(
    value: &str,
    field: &str,
    source: &str,
) -> Result<String, Report<TrustedServerError>> {
    let trimmed = value.trim();

    if trimmed.is_empty() {
        return Err(Report::new(TrustedServerError::Configuration {
            message: format!("{source}.{field} must not be empty"),
        }));
    }

    Ok(trimmed.to_string())
}

fn non_empty_override_object(
    value: &serde_json::Map<String, Json>,
    source: &str,
    is_canonical: bool,
) -> Result<serde_json::Map<String, Json>, Report<TrustedServerError>> {
    if value.is_empty() {
        let message = if is_canonical {
            format!("{source}.set must not be empty")
        } else {
            format!("{source} entry must not be empty")
        };
        return Err(Report::new(TrustedServerError::Configuration { message }));
    }

    Ok(value.clone())
}

/// Copies browser headers to the outgoing Prebid Server request.
///
/// The inbound `X-Forwarded-For` header is never copied: on the server-side
/// publisher auction path `from` is the browser navigation request, so its
/// XFF value is client-supplied and spoofable. Instead the header is
/// synthesized from `client_ip` — the platform-attested client address —
/// matching the trusted IP already sent in `OpenRTB` `device.ip`.
///
/// Only allowlisted consent cookies can reach PBS. In
/// [`ConsentForwardingMode::OpenrtbOnly`] mode, the `Cookie` header is omitted.
#[cfg(test)]
fn copy_request_headers(
    from: &http::Request<EdgeBody>,
    to: &mut HeaderMap,
    consent_forwarding: ConsentForwardingMode,
    client_ip: Option<std::net::IpAddr>,
) {
    apply_prebid_header_values(
        &PrebidConsentCookies::from_header(from.headers().get(header::COOKIE)),
        from.headers().get(header::USER_AGENT),
        from.headers().get(header::REFERER),
        from.headers().get(header::ACCEPT_LANGUAGE),
        to,
        consent_forwarding,
        client_ip,
    );
}

/// Applies the common browser-header and consent-cookie policy for PBS.
pub(crate) fn apply_prebid_transport_headers(
    from: &PrebidTransportHeaders,
    to: &mut HeaderMap,
    consent_forwarding: ConsentForwardingMode,
    client_ip: Option<std::net::IpAddr>,
) {
    apply_prebid_header_values(
        from.consent_cookies(),
        from.user_agent(),
        from.referer(),
        from.accept_language(),
        to,
        consent_forwarding,
        client_ip,
    );
}

#[allow(
    clippy::too_many_arguments,
    reason = "the helper preserves selected consent cookies, three independently optional raw headers, and transport policy"
)]
fn apply_prebid_header_values(
    consent_cookies: &PrebidConsentCookies,
    user_agent: Option<&HeaderValue>,
    referer: Option<&HeaderValue>,
    accept_language: Option<&HeaderValue>,
    to: &mut HeaderMap,
    consent_forwarding: ConsentForwardingMode,
    client_ip: Option<std::net::IpAddr>,
) {
    for (name, value) in [
        (header::USER_AGENT, user_agent),
        (header::REFERER, referer),
        (header::ACCEPT_LANGUAGE, accept_language),
    ] {
        if let Some(value) = value {
            to.insert(name, value.clone());
        }
    }

    if let Some(ip) = client_ip
        && let Ok(value) = HeaderValue::from_str(&ip.to_string())
    {
        to.insert(header::HeaderName::from_static("x-forwarded-for"), value);
    }

    // Rebuild the destination header so no stale or arbitrary cookies survive.
    to.remove(header::COOKIE);
    if consent_forwarding == ConsentForwardingMode::OpenrtbOnly {
        return;
    }
    if let Some(value) = consent_cookies.header() {
        to.insert(header::COOKIE, value.clone());
    }
}

/// Consent cookies selected with the same parser used during consent extraction.
///
/// Unsafe values remain available only through the JSON body fallback. No raw
/// cookie bytes are forwarded on a parsing or framing failure.
#[derive(Debug, Clone, Default)]
pub(crate) struct PrebidConsentCookies {
    header: Option<HeaderValue>,
    unsafe_tc: bool,
    unsafe_gpp: bool,
    unsafe_us_privacy: bool,
}

impl PrebidConsentCookies {
    pub(crate) fn from_header(header: Option<&HeaderValue>) -> Self {
        let mut result = Self::default();
        let Some(header) = header else {
            return result;
        };
        let Ok(header) = header.to_str() else {
            result.unsafe_tc = true;
            result.unsafe_gpp = true;
            result.unsafe_us_privacy = true;
            return result;
        };
        let jar = parse_cookies_to_jar(header);
        let mut pairs = Vec::new();
        for name in CONSENT_COOKIE_NAMES {
            let selected = if *name == COOKIE_EUCONSENT_V2 {
                // Use the canonical name on the wire, including in cookies-only mode.
                tcf_consent_cookie(&jar)
            } else {
                jar.get(name)
            };
            let Some(cookie) = selected else {
                continue;
            };
            if let Some(value) = prebid_cookie_value(name, cookie.value()) {
                pairs.push(format!("{name}={value}"));
            } else {
                match *name {
                    COOKIE_EUCONSENT_V2 => result.unsafe_tc = true,
                    COOKIE_GPP | COOKIE_GPP_SID => result.unsafe_gpp = true,
                    COOKIE_US_PRIVACY => result.unsafe_us_privacy = true,
                    _ => {
                        log::warn!(
                            "Preserves body consent for unrecognized allowlisted cookie {name}"
                        );
                        result.unsafe_tc = true;
                        result.unsafe_gpp = true;
                        result.unsafe_us_privacy = true;
                    }
                }
            }
        }
        if !pairs.is_empty() {
            result.header = HeaderValue::from_str(&pairs.join("; ")).ok();
            if result.header.is_none() {
                result.unsafe_tc = true;
                result.unsafe_gpp = true;
                result.unsafe_us_privacy = true;
            }
        }
        result
    }

    /// The allowlisted consent `Cookie` header, if any consent cookie is safe to forward.
    pub(crate) fn header(&self) -> Option<&HeaderValue> {
        self.header.as_ref()
    }

    fn requires_body(&self) -> bool {
        self.unsafe_tc || self.unsafe_gpp || self.unsafe_us_privacy
    }

    /// Selects only the consent signals whose cookies need a JSON fallback.
    ///
    /// GPP and its section IDs travel together. This subset is used only for
    /// serialization; the original context remains intact for consent gating.
    pub(crate) fn body_consent<'a>(
        &self,
        context: Option<&'a crate::consent::ConsentContext>,
        mode: ConsentForwardingMode,
    ) -> Option<Cow<'a, crate::consent::ConsentContext>> {
        let context = context?;
        if mode.includes_body_consent()
            || !matches!(context.source, crate::consent::ConsentSource::Cookie)
        {
            return Some(Cow::Borrowed(context));
        }
        if !self.requires_body() {
            return None;
        }
        let carries_gdpr = self.unsafe_tc || self.unsafe_gpp;
        Some(Cow::Owned(crate::consent::ConsentContext {
            raw_tc_string: self
                .unsafe_tc
                .then(|| context.raw_tc_string.clone())
                .flatten(),
            raw_gpp_string: self
                .unsafe_gpp
                .then(|| context.raw_gpp_string.clone())
                .flatten(),
            gpp_section_ids: self
                .unsafe_gpp
                .then(|| context.gpp_section_ids.clone())
                .flatten(),
            raw_us_privacy: self
                .unsafe_us_privacy
                .then(|| context.raw_us_privacy.clone())
                .flatten(),
            gdpr_applies: carries_gdpr && context.gdpr_applies,
            jurisdiction: if carries_gdpr {
                context.jurisdiction.clone()
            } else {
                crate::consent::jurisdiction::Jurisdiction::Unknown
            },
            source: crate::consent::ConsentSource::Cookie,
            ..Default::default()
        }))
    }
}

/// Returns whether a trimmed `__gpp_sid` token is a valid decimal or `-1` sentinel.
fn is_valid_gpp_sid_token(section: &str) -> bool {
    section == "-1" || (!section.is_empty() && section.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Preserves safe values and normalizes decimal GPP section whitespace.
fn prebid_cookie_value<'a>(name: &str, value: &'a str) -> Option<Cow<'a, str>> {
    if valid_prebid_cookie_value(name, value) {
        return Some(Cow::Borrowed(value));
    }
    if name != COOKIE_GPP_SID {
        return None;
    }
    let quoted = value.len() >= 2 && value.starts_with('"') && value.ends_with('"');
    let unquoted = if quoted {
        &value[1..value.len() - 1]
    } else {
        value
    };
    let sections = unquoted.split(',').map(str::trim).collect::<Vec<_>>();
    if sections
        .iter()
        .any(|section| !is_valid_gpp_sid_token(section))
    {
        return None;
    }
    let normalized = sections.join(",");
    Some(Cow::Owned(if quoted {
        format!("\"{normalized}\"")
    } else {
        normalized
    }))
}

/// Validates cookie framing without interpreting or modifying consent signals.
fn valid_prebid_cookie_value(name: &str, value: &str) -> bool {
    let value = value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .unwrap_or(value);
    // GPP section IDs use comma-separated decimals (plus `-1` sentinel), already accepted by consent extraction.
    if name == COOKIE_GPP_SID && value.contains(',') {
        return value.split(',').all(is_valid_gpp_sid_token);
    }
    // RFC 6265 cookie-octet excludes whitespace, quotes, commas, semicolons and backslashes.
    value
        .bytes()
        .all(|byte| matches!(byte, 0x21 | 0x23..=0x2b | 0x2d..=0x3a | 0x3c..=0x5b | 0x5d..=0x7e))
}

/// Appends query parameters to a URL, handling both URLs with and without existing query strings.
/// Returns the original URL unchanged if params are empty or already present.
#[cfg(test)]
fn append_query_params(url: &str, params: &str) -> String {
    if params.is_empty() || url.contains(params) {
        return url.to_string();
    }
    if url.contains('?') {
        format!("{}&{}", url, params)
    } else {
        format!("{}?{}", url, params)
    }
}

/// Parse a planned PBS response with the configured profile behavior.
///
/// This preserves the legacy PBS status, body, bid, cache, and metadata
/// semantics while allowing each planned provider to retain its own identity.
pub(crate) async fn parse_planned_prebid_response(
    provider_id: &str,
    profile: &PrebidProfilePlan,
    input: &ProviderAuctionInput,
    response: OutboundResponse,
    response_time_ms: u64,
    auction_id: &str,
) -> Result<AuctionResponse, Report<TrustedServerError>> {
    let status = response.status();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    // The request buffered the response under the same cap.
    let body_bytes = response
        .into_bytes_bounded(UPSTREAM_RTB_MAX_RESPONSE_BYTES)
        .await
        .map_err(|error| {
            outbound_error(
                error,
                TrustedServerError::Prebid {
                    message: "Failed to read Prebid response body".to_string(),
                },
                OutboundRequestSource::Internal,
            )
        });

    if !status.is_success() {
        log::warn!("Prebid auction {auction_id:?} returned non-success status: {status}");
        let body_bytes = match body_bytes {
            Ok(body_bytes) => Some(body_bytes),
            Err(error) => {
                log::warn!(
                    "Provider '{provider_id}' Prebid auction {auction_id:?} failed to read non-success response body: {error:?}"
                );
                None
            }
        };
        if profile.debug
            && let Some(body_bytes) = body_bytes.as_deref()
        {
            match prebid_body_preview(body_bytes) {
                Some(preview) => {
                    let truncation = if preview.truncated {
                        " (truncated)"
                    } else {
                        ""
                    };
                    log::warn!(
                        "Prebid auction {auction_id:?} error response body preview{truncation}: {}",
                        preview.text
                    );
                }
                None => log::warn!(
                    "Prebid auction {auction_id:?} returned an empty error response body"
                ),
            }
        }

        let status_code = status.as_u16();
        let mut parsed = AuctionResponse::error(provider_id, response_time_ms)
            .with_metadata("error_type", serde_json::json!(ERROR_TYPE_HTTP_STATUS))
            .with_metadata("http_status", serde_json::json!(status_code))
            .with_metadata(
                "message",
                serde_json::json!(format!("Prebid Server returned HTTP {status_code}")),
            );
        if profile.debug
            && let Some(message) = body_bytes
                .as_deref()
                .and_then(|body| extract_prebid_error_message(body, content_type.as_deref()))
        {
            parsed.metadata.insert(
                "upstream_message".to_string(),
                serde_json::json!(message.text),
            );
            parsed.metadata.insert(
                "upstream_message_truncated".to_string(),
                serde_json::json!(message.truncated),
            );
        }
        return Ok(parsed);
    }

    let body_bytes = body_bytes?;
    let response_json: Json =
        serde_json::from_slice(&body_bytes).change_context(TrustedServerError::Prebid {
            message: "Failed to parse Prebid response".to_string(),
        })?;
    if profile.debug && log::log_enabled!(log::Level::Trace) {
        match serde_json::to_string_pretty(&response_json) {
            Ok(json) => log::trace!("Prebid OpenRTB response:\n{json}"),
            Err(error) => log::warn!("Prebid: failed to serialize response for logging: {error}"),
        }
    }

    let mut parsed =
        parse_planned_prebid_openrtb(provider_id, input, &response_json, response_time_ms);
    enrich_planned_prebid_metadata(profile, &response_json, &mut parsed);
    log::info!(
        "Prebid provider {provider_id} returned {} bids in {}ms",
        parsed.bids.len(),
        response_time_ms
    );
    Ok(parsed)
}

fn parse_planned_prebid_openrtb(
    provider_id: &str,
    input: &ProviderAuctionInput,
    response_json: &Json,
    response_time_ms: u64,
) -> AuctionResponse {
    let Some(response) = response_json.as_object() else {
        return AuctionResponse::error(provider_id, response_time_ms)
            .with_metadata("error_type", serde_json::json!("parse_response"));
    };
    match response.get("cur") {
        None => {}
        Some(Json::String(currency)) if currency.eq_ignore_ascii_case(DEFAULT_CURRENCY) => {}
        Some(Json::String(currency)) => {
            return AuctionResponse::no_bid(provider_id, response_time_ms)
                .with_metadata("unsupported_currency", serde_json::json!(currency));
        }
        Some(_) => {
            return AuctionResponse::error(provider_id, response_time_ms)
                .with_metadata("error_type", serde_json::json!("parse_response"));
        }
    }

    let dimensions_by_slot = build_bid_dimension_index(input);
    let mut diagnostics = ResponseAdmissionDiagnostics::default();
    let mut bids = Vec::new();
    if let Some(seatbids) = response_json.get("seatbid").and_then(Json::as_array) {
        for seatbid in seatbids {
            let returned_seat = seatbid
                .get("seat")
                .and_then(Json::as_str)
                .filter(|seat| !seat.is_empty());
            let delivery_bidder = returned_seat.unwrap_or("unknown");
            if let Some(entries) = seatbid.get("bid").and_then(Json::as_array) {
                for entry in entries {
                    match parse_planned_prebid_bid(
                        entry,
                        delivery_bidder,
                        returned_seat,
                        &dimensions_by_slot,
                    ) {
                        Ok(bid) => bids.push(bid),
                        Err(reason) => {
                            diagnostics.record(reason);
                            if reason == BidRejectionReason::InvalidBid {
                                let impression = entry
                                    .get("impid")
                                    .and_then(Json::as_str)
                                    .unwrap_or("<missing>");
                                log::warn!(
                                    "Prebid: failed to parse bid from seat '{delivery_bidder}' for imp '{impression}'"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
    let mut parsed = if bids.is_empty() {
        AuctionResponse::no_bid(provider_id, response_time_ms)
    } else {
        AuctionResponse::success(provider_id, bids, response_time_ms)
    };
    diagnostics.attach_to(&mut parsed);
    parsed
}

fn enrich_planned_prebid_metadata(
    profile: &PrebidProfilePlan,
    response_json: &Json,
    parsed: &mut AuctionResponse,
) {
    let ext = response_json.get("ext");
    for key in ["responsetimemillis", "errors", "warnings"] {
        if let Some(value) = ext.and_then(|ext| ext.get(key)) {
            parsed.metadata.insert(key.to_string(), value.clone());
        }
    }
    if profile.debug {
        if let Some(value) = ext.and_then(|ext| ext.get("debug")) {
            parsed.metadata.insert("debug".to_string(), value.clone());
        }
        if let Some(value) = ext
            .and_then(|ext| ext.get("prebid"))
            .and_then(|prebid| prebid.get("bidstatus"))
        {
            parsed
                .metadata
                .insert("bidstatus".to_string(), value.clone());
        }
    }
}

fn parse_planned_prebid_bid(
    bid: &Json,
    delivery_bidder: &str,
    returned_seat: Option<&str>,
    dimensions_by_slot: &BidDimensionIndex,
) -> Result<AuctionBid, BidRejectionReason> {
    let slot_id = bid
        .get("impid")
        .and_then(Json::as_str)
        .filter(|slot_id| !slot_id.is_empty())
        .ok_or(BidRejectionReason::InvalidBid)?
        .to_string();
    let width = parse_optional_bid_dimension(bid, "w")?;
    let height = parse_optional_bid_dimension(bid, "h")?;
    let (width, height) = resolve_bid_dimensions(dimensions_by_slot, &slot_id, width, height)?;
    let price = bid
        .get("price")
        .and_then(Json::as_f64)
        .filter(|price| price.is_finite() && *price >= 0.0)
        .ok_or(BidRejectionReason::InvalidBid)?;
    let creative = bid.get("adm").and_then(Json::as_str).map(String::from);
    let cache_entry = bid
        .get("ext")
        .and_then(|ext| ext.get("prebid"))
        .and_then(|prebid| prebid.get("cache"))
        .and_then(|cache| cache.get("bids"));
    let cache_id = cache_entry
        .and_then(|cache| cache.get("cacheId"))
        .and_then(Json::as_str)
        .map(String::from);
    let (cache_host, cache_path) = cache_entry
        .and_then(|cache| cache.get("url"))
        .and_then(Json::as_str)
        .and_then(|value| {
            ParsedUrl::parse(value)
                .map_err(|error| log::debug!("PBS cache URL parse failed: {error}"))
                .ok()
        })
        .map(|url| {
            let host = url.host_str().map(String::from);
            let path = url.path().to_string();
            let path = (!path.is_empty() && path != "/").then_some(path);
            (host, path)
        })
        .unwrap_or((None, None));
    if cache_id.is_some() && cache_host.is_none() {
        log::warn!(
            "PBS bid has cache UUID but cache URL could not be parsed — creative will fail to render for slot '{slot_id}'"
        );
    }

    Ok(AuctionBid {
        slot_id,
        price: Some(price),
        currency: DEFAULT_CURRENCY.to_string(),
        creative,
        adomain: bid.get("adomain").and_then(Json::as_array).map(|domains| {
            domains
                .iter()
                .filter_map(Json::as_str)
                .map(String::from)
                .collect()
        }),
        bidder: delivery_bidder.to_string(),
        returned_seat: returned_seat.map(str::to_string),
        width,
        height,
        nurl: bid.get("nurl").and_then(Json::as_str).map(String::from),
        burl: bid.get("burl").and_then(Json::as_str).map(String::from),
        bid_id: bid
            .get("id")
            .and_then(Json::as_str)
            .filter(|value| !value.is_empty())
            .map(String::from),
        ad_id: bid.get("adid").and_then(Json::as_str).map(String::from),
        creative_id: bid.get("crid").and_then(Json::as_str).map(String::from),
        renderer: None,
        cache_id,
        cache_host,
        cache_path,
        metadata: HashMap::new(),
    })
}

// ============================================================================
// Prebid Auction Provider
// ============================================================================

/// Legacy Prebid Server auction provider retained only for parity tests.
#[cfg(test)]
pub struct PrebidAuctionProvider {
    config: LegacyPrebidServerConfig,
    bid_param_override_engine: Arc<BidParamOverrideEngine>,
}

#[cfg(test)]
#[derive(Default)]
struct PrebidImpressionDisposition {
    aps_only: usize,
    invalid: usize,
}

#[cfg(test)]
struct PrebidRequestBuild {
    request: OpenRtbRequest,
    disposition: PrebidImpressionDisposition,
}

#[cfg(test)]
impl PrebidAuctionProvider {
    #[cfg(test)]
    fn new(config: LegacyPrebidServerConfig) -> Self {
        Self::try_new(config).expect("should compile prebid bid param overrides")
    }

    /// Create a new Prebid auction provider with validated override rules.
    ///
    /// # Errors
    ///
    /// Returns an error when the configured bidder-param override rules are invalid.
    pub fn try_new(config: LegacyPrebidServerConfig) -> Result<Self, Report<TrustedServerError>> {
        Ok(Self {
            bid_param_override_engine: Arc::new(BidParamOverrideEngine::try_from_config(&config)?),
            config,
        })
    }

    /// Returns the full Prebid Server `OpenRTB2` auction endpoint URL.
    ///
    /// Backward-compatible normalization: `server_url` may be configured as
    /// either the PBS origin (path is appended here) or the full endpoint
    /// already ending in `/openrtb2/auction` (used as-is, ignoring a trailing
    /// slash) — both shapes produce the same request URL.
    fn auction_endpoint_url(&self) -> String {
        let base = self.config.server_url.trim_end_matches('/');
        if base.ends_with("/openrtb2/auction") {
            base.to_string()
        } else {
            format!("{base}/openrtb2/auction")
        }
    }

    /// Build an enriched `OpenRTB` request and retain impression drop provenance.
    fn build_openrtb(
        &self,
        request: &AuctionRequest,
        context: &AuctionContext<'_>,
        signer: Option<(&RequestSigner, String, &SigningParams)>,
        request_info: RequestInfo,
    ) -> PrebidRequestBuild {
        let mut disposition = PrebidImpressionDisposition::default();
        let imps = request
            .slots
            .iter()
            .filter_map(|slot| {
                let slot_context = format!("slot '{}'", slot.id);
                let formats: Vec<_> = slot
                    .formats
                    .iter()
                    .filter(|f| f.media_type == MediaType::Banner)
                    .filter_map(|f| {
                        let width = to_openrtb_i32(f.width, "format.w", &slot_context);
                        let height = to_openrtb_i32(f.height, "format.h", &slot_context);

                        match (width, height) {
                            (Some(width), Some(height)) => Some(Format {
                                w: width,
                                h: height,
                                ..Default::default()
                            }),
                            _ => None,
                        }
                    })
                    .collect();

                if formats.is_empty() {
                    disposition.invalid += 1;
                    log::warn!(
                        "prebid: dropping imp '{}' — no valid banner formats after filtering",
                        slot.id
                    );
                    return None;
                }

                // Extract zone from trustedServer params (sent by the JS
                // adapter from `mediaTypes.banner.name`, e.g. "header", "fixed_bottom").
                let zone: Option<&str> = slot
                    .bidders
                    .get(TRUSTED_SERVER_BIDDER)
                    .and_then(|p| p.get(ZONE_KEY))
                    .and_then(Json::as_str);

                // Build the bidder map for PBS from two sources:
                //   1. the `trustedServer` orchestrator entry, expanded into the
                //      configured PBS bidders (`expand_trusted_server_bidders`);
                //   2. direct entries naming a configured PBS bidder.
                // The JS adapter sends "trustedServer" as the bidder (our
                // orchestrator adapter name); provider-specific keys like "aps"
                // run their own auction and are skipped here.
                //
                // The two sources are collected separately so the merge below is
                // deterministic regardless of `slot.bidders` HashMap iteration
                // order: direct entries win, but an unusable direct value (`{}` or
                // a non-object) must not clobber real params from the expansion.
                let mut expanded: HashMap<String, Json> = HashMap::new();
                let mut direct: Vec<(String, Json)> = Vec::new();
                let mut excluded_aps = false;
                for (name, params) in &slot.bidders {
                    if name.eq_ignore_ascii_case("aps") {
                        // APS is a separate OpenRTB provider. Never send native
                        // APS demand through PBS for the same cohort.
                        excluded_aps = true;
                    } else if name == TRUSTED_SERVER_BIDDER {
                        for (bidder, params) in
                            expand_trusted_server_bidders(&self.config.bidders, params)
                        {
                            if bidder.eq_ignore_ascii_case("aps") {
                                excluded_aps = true;
                            } else {
                                expanded.insert(bidder, params);
                            }
                        }
                    } else if self.config.bidders.iter().any(|bidder| bidder == name) {
                        direct.push((name.clone(), params.clone()));
                    } else {
                        // Any unrecognized key is likely a misconfiguration (a
                        // slot bidder absent from `config.bidders`) that silently
                        // yields an empty bidder map and a stored-request no-bid —
                        // log it so the drop is diagnosable.
                        log::debug!(
                            "prebid: dropping slot '{}' bidder '{}' — not in config.bidders and not a known provider key",
                            slot.id,
                            name
                        );
                    }
                }

                let mut bidder = expanded;
                // Bidders whose params came from the slot itself rather than from
                // `trustedServer` expansion. Only these can represent a publisher
                // misconfiguration if they are dropped below; a dropped fabricated
                // entry is the designed stored-request path.
                let mut slot_supplied: HashSet<String> = HashSet::new();
                for (name, params) in direct {
                    // Direct entries win over the expansion — except when an
                    // unusable direct value (`{}` or a non-object) would overwrite
                    // real params the expansion already supplied. PBS cannot tell a
                    // fabricated empty from an explicit one, so real params must not
                    // be discarded in favour of either.
                    let clobbers_real = is_unusable_bidder_params(&params)
                        && bidder
                            .get(&name)
                            .is_some_and(|existing| !is_unusable_bidder_params(existing));
                    if !clobbers_real {
                        slot_supplied.insert(name.clone());
                        bidder.insert(name, params);
                    }
                }

                // Apply canonical and compatibility-derived rules in normalized
                // order. An override rule can populate a bidder that arrived with
                // empty params, promoting a fabricated empty into a valid bidder.
                for (name, params) in &mut bidder {
                    self.bid_param_override_engine
                        .apply(BidParamOverrideFacts { bidder: name, zone }, params);
                }

                // Drop any bidder whose params are still unusable after overrides —
                // an empty `{}` or a non-object like `null`. Both are byte-identical
                // to PBS regardless of whether they were fabricated or supplied
                // explicitly, and shipping either gets the imp rejected; a single
                // non-2xx then collapses into an auction-wide bid wipeout (see
                // `parse_response`), so one misconfigured slot must never reach the
                // wire.
                //
                // The two drop sources get different levels, one line per slot. A
                // slot that supplied unusable params inline is a publisher mistake
                // an operator can act on, so it warns — the PBS 400 body is
                // otherwise discarded unless trace logging is enabled. Fabricated
                // empties that no override rule filled are the designed
                // creative-opportunity path (see `CreativeOpportunitySlot::to_ad_slot`),
                // so they log at debug and do not bury the warn.
                let mut dropped_slot_supplied: Vec<String> = Vec::new();
                let mut dropped_fabricated: Vec<String> = Vec::new();
                bidder.retain(|name, params| {
                    if is_unusable_bidder_params(params) {
                        if slot_supplied.contains(name) {
                            dropped_slot_supplied.push(name.clone());
                        } else {
                            dropped_fabricated.push(name.clone());
                        }
                        return false;
                    }
                    true
                });
                if !dropped_slot_supplied.is_empty() {
                    // Sorted so the line is stable across `HashMap` iteration order.
                    dropped_slot_supplied.sort();
                    log::warn!(
                        "prebid: dropping slot '{}' bidders [{}] — slot supplied empty or non-object params; slot falls back to its stored request",
                        slot.id,
                        dropped_slot_supplied.join(", ")
                    );
                }
                if !dropped_fabricated.is_empty() {
                    dropped_fabricated.sort();
                    log::debug!(
                        "prebid: dropping slot '{}' bidders [{}] — expansion fabricated empty params and no override rule filled them; slot falls back to its stored request",
                        slot.id,
                        dropped_fabricated.join(", ")
                    );
                }

                if excluded_aps && bidder.is_empty() {
                    disposition.aps_only += 1;
                    log::warn!(
                        "prebid: dropping imp '{}' because it contains only APS demand; refusing PBS stored-request fallback",
                        slot.id
                    );
                    return None;
                }

                // When no eligible PBS bidder params remain, tell PBS to resolve
                // bidder config from the stored request keyed by this slot ID. This
                // covers creative-opportunity slots whose PBS params live in stored
                // requests, and slots whose configured bidders all resolved to
                // unusable params and were dropped above.
                //
                // Note the fallback set is wider than "slots with no inline params":
                // a slot carrying real inline params for a bidder absent from
                // `config.bidders` also lands here — that bidder is never expanded,
                // the configured bidders fabricate empties, the drop clears them, and
                // the real params are lost. That param loss is pre-existing (see the
                // debug log in the build loop); it is called out here because it
                // means an operator with `config.bidders` set but no stored request
                // provisioned for such a slot gets a no-bid.
                let storedrequest = if bidder.is_empty() {
                    Some(ImpStoredRequest {
                        id: slot.id.clone(),
                    })
                } else {
                    None
                };

                Some(Imp {
                    id: slot.id.clone(),
                    banner: Some(Banner {
                        format: formats,
                        ..Default::default()
                    }),
                    bidfloor: slot.floor_price,
                    // NOTE: Currency defaults to DEFAULT_CURRENCY. If
                    // multi-currency support is needed, this should come from
                    // config or the AdSlot itself.
                    bidfloorcur: slot.floor_price.map(|_| DEFAULT_CURRENCY.to_string()),
                    // Require HTTPS creatives.
                    secure: Some(1),
                    other: [("tagid".to_string(), Json::String(slot.id.clone()))].into_iter().collect(),
                    ext: ImpExt {
                        prebid: PrebidImpExt {
                            bidder,
                            storedrequest,
                        },
                    }
                    .to_ext().map(impression_extension),
                    ..Default::default()
                })
            })
            .collect();

        // Build page URL with debug query params if configured
        let page_url = request.publisher.page_url.as_ref().map(|url| {
            if let Some(ref params) = self.config.debug_query_params {
                append_query_params(url, params)
            } else {
                url.clone()
            }
        });

        // Select consent independently per signal: safely forwarded cookies
        // remain omitted in cookies_only, while unsafe GPP and its IDs fall
        // back together. Identity gating still uses the original context.
        let body_consent =
            PrebidConsentCookies::from_header(context.request.headers().get(header::COOKIE))
                .body_consent(
                    request.user.consent.as_ref(),
                    self.config.consent_forwarding,
                );
        let consent_ctx = body_consent.as_deref();
        let raw_tc = consent_ctx.and_then(|c| c.raw_tc_string.clone());
        let user = Some(User {
            id: request.user.id.clone(),
            // OpenRTB 2.6 top-level consent field
            consent: raw_tc.clone(),
            ext: UserExt {
                // Prebid ext-based consent field
                consent: raw_tc,
                consented_providers_settings: consent_ctx
                    .and_then(|c| c.raw_ac_string.as_ref())
                    .map(|ac| ConsentedProvidersSettings {
                        consented_providers: Some(ac.clone()),
                    }),
            }
            .to_ext()
            .map(user_extension),
            // EIDs resolved from the KV identity graph and consent-gated
            // in `handle_auction` via `gate_eids_by_consent`.
            eids: to_openrtb_user_eids(request.user.eids.as_deref()),
            ..Default::default()
        });

        // Extract DNT header and Accept-Language from the original request
        let dnt = context
            .request
            .headers()
            .get("DNT")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| {
                if value.trim() == "1" {
                    Some(true)
                } else {
                    None
                }
            });

        let language = context
            .request
            .headers()
            .get(header::ACCEPT_LANGUAGE)
            .and_then(|value| value.to_str().ok())
            .and_then(|v| {
                // Extract the primary ISO-639 language tag (e.g., "en" from
                // "en-US,en;q=0.9"). Strip the region subtag so bidders get a
                // normalised two-letter code that maximises match quality.
                v.split(',')
                    .next()
                    .and_then(|tag| tag.split(';').next())
                    .map(|tag| {
                        tag.split('-')
                            .next()
                            .expect("should have at least one split segment")
                            .trim()
                            .to_string()
                    })
                    .filter(|s| !s.is_empty())
            });

        // Build device object with user-agent, client IP, geo, DNT, and language.
        // Forwarding the real client IP is critical: without it PBS infers the
        // IP from the incoming connection (a data-center / edge IP), causing
        // bidders like PubMatic to filter the traffic as non-human.
        //
        // When `request.device` is `None` we still construct a minimal `Device`
        // if DNT or language were extracted from HTTP headers, so those signals
        // are never silently discarded.
        let device = request
            .device
            .as_ref()
            .map(|d| Device {
                ua: d.user_agent.clone(),
                ip: d.ip.clone(),
                geo: d.geo.as_ref().map(|geo| Geo {
                    country: Some(geo.country.clone()),
                    lat: geo.coordinates.map(|coordinates| coordinates.latitude),
                    lon: geo.coordinates.map(|coordinates| coordinates.longitude),
                    other: [
                        ("type", Some(serde_json::json!(2))),
                        (
                            "city",
                            geo.city.as_ref().map(|city| serde_json::json!(city)),
                        ),
                        (
                            "region",
                            geo.region.as_ref().map(|region| serde_json::json!(region)),
                        ),
                        (
                            "metro",
                            geo.metro_code
                                .filter(|code| *code > 0)
                                .map(|code| serde_json::json!(code.to_string())),
                        ),
                    ]
                    .into_iter()
                    .filter_map(|(name, value)| value.map(|value| (name.to_owned(), value)))
                    .collect(),
                    ..Default::default()
                }),
                dnt: dnt.map(i32::from),
                // Clone needed: `language` is also used in the `or_else`
                // fallback below when `request.device` is `None`.
                language: language
                    .clone()
                    .map_or(JsonField::Missing, JsonField::Value),
                ..Default::default()
            })
            .or_else(|| {
                if dnt.is_some() || language.is_some() {
                    Some(Device {
                        dnt: dnt.map(i32::from),
                        language: language.map_or(JsonField::Missing, JsonField::Value),
                        ..Default::default()
                    })
                } else {
                    None
                }
            });

        // Build regs object from ConsentContext, populating both OpenRTB 2.6
        // top-level fields and `regs.ext` for Prebid Server compatibility.
        let regs = Self::build_regs(consent_ctx);

        // Build ext object
        let (version, signature, kid, ts) = signer
            .map(|(s, sig, params)| {
                (
                    Some(SIGNING_VERSION.to_string()),
                    Some(sig),
                    Some(s.kid.clone()),
                    Some(params.timestamp),
                )
            })
            .unwrap_or((None, None, None, None));

        let debug_enabled = self.config.debug;

        let ext = RequestExt {
            prebid: Some(PrebidExt {
                debug: debug_enabled.then_some(true),
                returnallbidstatus: debug_enabled.then_some(true),
            }),
            trusted_server: Some(TrustedServerExt {
                version,
                signature,
                kid,
                request_host: Some(request_info.host),
                request_scheme: Some(request_info.scheme),
                ts,
            }),
        }
        .to_ext()
        .map(request_extension);

        // Extract Referer header for site.ref
        let referer = context
            .request
            .headers()
            .get(header::REFERER)
            .and_then(|value| value.to_str().ok())
            .map(std::string::ToString::to_string);

        // Advertise the effective auction budget, not the raw provider config:
        // the orchestrator caps `context.timeout_ms` to the remaining auction
        // budget, and the edge backend stops waiting after that long. Telling
        // PBS it has more time than the edge will wait turns partial bids into
        // edge timeouts.
        let tmax = to_openrtb_i32(context.timeout_ms, "tmax", "request").map(i64::from);

        let request = OpenRtbRequest {
            id: request.id.clone(),
            imp: imps,
            site: Some(Site {
                domain: Some(request.publisher.domain.clone()),
                page: page_url,
                other: referer
                    .map(|reference| ("ref".to_string(), Json::String(reference)))
                    .into_iter()
                    .collect(),
                publisher: Some(Publisher {
                    domain: Some(request.publisher.domain.clone()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            user,
            device,
            regs,
            test: self.config.test_mode.then_some(1),
            tmax,
            cur: vec![DEFAULT_CURRENCY.to_string()],
            ext,
            ..Default::default()
        };

        PrebidRequestBuild {
            request,
            disposition,
        }
    }

    /// Convert an auction request to `OpenRTB` format with all enrichments.
    #[cfg(test)]
    fn to_openrtb(
        &self,
        request: &AuctionRequest,
        context: &AuctionContext<'_>,
        signer: Option<(&RequestSigner, String, &SigningParams)>,
        request_info: RequestInfo,
    ) -> OpenRtbRequest {
        self.build_openrtb(request, context, signer, request_info)
            .request
    }

    /// Builds the `regs` object from a [`ConsentContext`].
    ///
    /// Populates consent fields at **both** `OpenRTB` 2.6 top-level locations
    /// and the `regs.ext.*` locations that Prebid Server reads today.
    ///
    /// Returns [`None`] if no consent-relevant data is present (avoids sending
    /// an empty `regs` object to Prebid Server).
    fn build_regs(consent_ctx: Option<&crate::consent::ConsentContext>) -> Option<Regs> {
        let ctx = consent_ctx?;

        let has_data = ctx.gdpr_applies
            || ctx.raw_us_privacy.is_some()
            || ctx.raw_gpp_string.is_some()
            || ctx.gpp_section_ids.is_some()
            || ctx.gpc;

        if !has_data {
            return None;
        }

        // Use jurisdiction to inform the GDPR flag: if we know the user is in
        // a GDPR jurisdiction, signal that even without a TCF string (e.g.,
        // GPC-only requests from EU users). When jurisdiction is unknown and
        // no TCF signal exists, omit the field rather than falsely signaling
        // "GDPR does not apply."
        let in_gdpr_jurisdiction = matches!(
            ctx.jurisdiction,
            crate::consent::jurisdiction::Jurisdiction::Gdpr
        );
        let gdpr = if ctx.gdpr_applies || in_gdpr_jurisdiction {
            Some(true)
        } else if matches!(
            ctx.jurisdiction,
            crate::consent::jurisdiction::Jurisdiction::Unknown
        ) {
            None
        } else {
            Some(false)
        };

        // Dual-placement: OpenRTB 2.6 top-level fields AND `regs.ext` for
        // backward compatibility with older exchanges. Extract top-level
        // values first, then clone once into the ext to avoid extra copies.
        let us_privacy = ctx.raw_us_privacy.clone();
        let (gpp, gpp_sid) = crate::consent::regs_gpp_fields(ctx, gdpr);

        // Preserve integer GDPR signals in both wire locations.
        let gdpr_u8 = gdpr.map(u8::from);
        let ext = RegsExt {
            gdpr: gdpr_u8,
            us_privacy: us_privacy.clone(),
            gpp: gpp.clone(),
            gpp_sid: gpp_sid.clone(),
        };

        Some(Regs {
            coppa: None,
            gdpr: gdpr.map(i32::from),
            us_privacy,
            gpp,
            gpp_sid: gpp_sid.filter(|ids| !ids.is_empty()),
            ext: ext.to_ext().map(regs_extension),
            ..Default::default()
        })
    }

    /// Parse `OpenRTB` response into auction response.
    fn parse_openrtb_response(&self, json: &Json, response_time_ms: u64) -> AuctionResponse {
        let mut bids = Vec::new();

        if let Some(seatbids) = json.get("seatbid").and_then(|v| v.as_array()) {
            for seatbid in seatbids {
                let seat = seatbid
                    .get("seat")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");

                if let Some(bid_array) = seatbid.get("bid").and_then(|v| v.as_array()) {
                    for bid_obj in bid_array {
                        match self.parse_bid(bid_obj, seat) {
                            Ok(bid) => bids.push(bid),
                            Err(()) => {
                                let impid = bid_obj
                                    .get("impid")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("<missing>");
                                log::warn!(
                                    "Prebid: failed to parse bid from seat '{seat}' for imp '{impid}'"
                                );
                            }
                        }
                    }
                }
            }
        }

        if bids.is_empty() {
            AuctionResponse::no_bid(PREBID_INTEGRATION_ID, response_time_ms)
        } else {
            AuctionResponse::success(PREBID_INTEGRATION_ID, bids, response_time_ms)
        }
    }

    /// Enrich an [`AuctionResponse`] with metadata extracted from the Prebid
    /// Server response `ext`.
    ///
    /// Always-on fields: `responsetimemillis`, `errors`, `warnings`.
    /// Debug-only fields (gated on `config.debug`): `debug`, `bidstatus`.
    fn enrich_response_metadata(
        &self,
        response_json: &Json,
        auction_response: &mut AuctionResponse,
    ) {
        let ext = response_json.get("ext");

        // Always attach per-bidder timing and diagnostics.
        if let Some(rtm) = ext.and_then(|e| e.get("responsetimemillis")) {
            auction_response
                .metadata
                .insert("responsetimemillis".to_string(), rtm.clone());
        }
        if let Some(errors) = ext.and_then(|e| e.get("errors")) {
            auction_response
                .metadata
                .insert("errors".to_string(), errors.clone());
        }
        if let Some(warnings) = ext.and_then(|e| e.get("warnings")) {
            auction_response
                .metadata
                .insert("warnings".to_string(), warnings.clone());
        }

        // When debug is enabled, surface httpcalls, resolvedrequest, and
        // per-bid status from the Prebid Server response.
        if self.config.debug {
            if let Some(debug) = ext.and_then(|e| e.get("debug")) {
                auction_response
                    .metadata
                    .insert("debug".to_string(), debug.clone());
            }
            if let Some(bidstatus) = ext
                .and_then(|e| e.get("prebid"))
                .and_then(|p| p.get("bidstatus"))
            {
                auction_response
                    .metadata
                    .insert("bidstatus".to_string(), bidstatus.clone());
            }
        }
    }

    async fn parse_response_inner(
        &self,
        response: OutboundResponse,
        response_time_ms: u64,
        auction_id: Option<&str>,
    ) -> Result<AuctionResponse, Report<TrustedServerError>> {
        let status = response.status();
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);

        let body_bytes = response
            .into_bytes_bounded(UPSTREAM_RTB_MAX_RESPONSE_BYTES)
            .await
            .map_err(|error| {
                outbound_error(
                    error,
                    TrustedServerError::Prebid {
                        message: "Failed to read Prebid response body".to_string(),
                    },
                    OutboundRequestSource::Internal,
                )
            });

        if !status.is_success() {
            let auction_id = auction_id.unwrap_or("<unavailable>");
            log::warn!("Prebid auction {auction_id:?} returned non-success status: {status}");

            let body_bytes = match body_bytes {
                Ok(body_bytes) => Some(body_bytes),
                Err(error) => {
                    log::warn!(
                        "Prebid auction {auction_id:?} failed to read non-success response body: {error:?}"
                    );
                    None
                }
            };

            if self.config.debug
                && let Some(body_bytes) = body_bytes.as_deref()
            {
                match prebid_body_preview(body_bytes) {
                    Some(preview) => {
                        let truncation = if preview.truncated {
                            " (truncated)"
                        } else {
                            ""
                        };
                        log::warn!(
                            "Prebid auction {auction_id:?} error response body preview{truncation}: {}",
                            preview.text
                        );
                    }
                    None => log::warn!(
                        "Prebid auction {auction_id:?} returned an empty error response body"
                    ),
                }
            }

            let status_code = status.as_u16();
            let mut auction_response =
                AuctionResponse::error(PREBID_INTEGRATION_ID, response_time_ms)
                    .with_metadata("error_type", serde_json::json!(ERROR_TYPE_HTTP_STATUS))
                    .with_metadata("http_status", serde_json::json!(status_code))
                    .with_metadata(
                        "message",
                        serde_json::json!(format!("Prebid Server returned HTTP {status_code}")),
                    );

            let upstream_message = if self.config.debug {
                body_bytes.as_deref().and_then(|body_bytes| {
                    extract_prebid_error_message(body_bytes, content_type.as_deref())
                })
            } else {
                None
            };
            if let Some(message) = upstream_message {
                auction_response.metadata.insert(
                    "upstream_message".to_string(),
                    serde_json::json!(message.text),
                );
                auction_response.metadata.insert(
                    "upstream_message_truncated".to_string(),
                    serde_json::json!(message.truncated),
                );
            }

            return Ok(auction_response);
        }

        let body_bytes = body_bytes?;
        let response_json: Json =
            serde_json::from_slice(&body_bytes).change_context(TrustedServerError::Prebid {
                message: "Failed to parse Prebid response".to_string(),
            })?;

        // Log the full response body when debug is enabled to surface
        // ext.debug.httpcalls, resolvedrequest, bidstatus, errors, etc.
        if self.config.debug && log::log_enabled!(log::Level::Trace) {
            match serde_json::to_string_pretty(&response_json) {
                Ok(json) => log::trace!("Prebid OpenRTB response:\n{json}"),
                Err(e) => {
                    log::warn!("Prebid: failed to serialize response for logging: {e}");
                }
            }
        }

        let mut auction_response = self.parse_openrtb_response(&response_json, response_time_ms);
        self.enrich_response_metadata(&response_json, &mut auction_response);

        log::info!(
            "Prebid returned {} bids in {}ms",
            auction_response.bids.len(),
            response_time_ms
        );

        Ok(auction_response)
    }

    fn should_suppress_bid_notifications(&self, bidder: &str) -> bool {
        self.config.suppress_nurl
            || self
                .config
                .suppress_nurl_bidders
                .iter()
                .any(|suppressed_bidder| suppressed_bidder == bidder)
    }

    /// Parse a single bid from `OpenRTB` response.
    fn parse_bid(&self, bid_obj: &Json, seat: &str) -> Result<AuctionBid, ()> {
        let slot_id = bid_obj
            .get("impid")
            .and_then(|v| v.as_str())
            .ok_or(())?
            .to_string();

        let price = bid_obj
            .get("price")
            .and_then(serde_json::Value::as_f64)
            .ok_or(())?;

        let creative = bid_obj
            .get("adm")
            .and_then(|v| v.as_str())
            .map(std::string::ToString::to_string);

        let width = bid_obj
            .get("w")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);
        let height = bid_obj
            .get("h")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);

        let suppress_bid_notifications = self.should_suppress_bid_notifications(seat);
        let nurl = if suppress_bid_notifications {
            None
        } else {
            bid_obj
                .get("nurl")
                .and_then(|v| v.as_str())
                .map(std::string::ToString::to_string)
        };

        let burl = if suppress_bid_notifications {
            None
        } else {
            bid_obj
                .get("burl")
                .and_then(|v| v.as_str())
                .map(std::string::ToString::to_string)
        };

        // `adid` is the creative/ad identifier. The OpenRTB `id` is the bid ID,
        // not an ad ID, so it is not used as a fallback: surfacing it as `ad_id`
        // (which is exposed raw in the debug bid) would mislead any consumer that
        // treats `ad_id` as a creative identifier. Absent `adid`, `ad_id` is None.
        // The bid ID is carried separately in `bid_id` instead. An empty `id` is
        // treated as absent — a blank hb_adid is falsey on the page, so it would
        // be no better than omitting the key.
        let bid_id = bid_obj
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|id| !id.is_empty())
            .map(String::from);
        let ad_id = bid_obj
            .get("adid")
            .and_then(|v| v.as_str())
            .map(String::from);
        let creative_id = bid_obj
            .get("crid")
            .and_then(|v| v.as_str())
            .map(String::from);

        let adomain = bid_obj
            .get("adomain")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(std::string::ToString::to_string))
                    .collect()
            });

        // Extract PBS Cache coordinates from ext.prebid.cache.bids
        let cache_entry = bid_obj
            .get("ext")
            .and_then(|e| e.get("prebid"))
            .and_then(|p| p.get("cache"))
            .and_then(|c| c.get("bids"));

        let cache_id = cache_entry
            .and_then(|c| c.get("cacheId"))
            .and_then(|v| v.as_str())
            .map(String::from);

        let (cache_host, cache_path) = cache_entry
            .and_then(|c| c.get("url"))
            .and_then(|v| v.as_str())
            .and_then(|url_str| {
                ParsedUrl::parse(url_str)
                    .map_err(|e| log::debug!("PBS cache URL parse failed: {}", e))
                    .ok()
            })
            .map(|u| {
                let host = u.host_str().map(String::from);
                // path() returns "/" for root — only use if non-trivial
                let path = u.path().to_string();
                let path = if path.is_empty() || path == "/" {
                    None
                } else {
                    Some(path)
                };
                (host, path)
            })
            .unwrap_or((None, None));

        // Guard: if we extracted a cache UUID but couldn't extract the host,
        // the bid will have hb_adid set but no endpoint to fetch from — creative will fail.
        if cache_id.is_some() && cache_host.is_none() {
            log::warn!(
                "PBS bid has cache UUID but cache URL could not be parsed — \
                 creative will fail to render for slot '{}'",
                slot_id
            );
        }

        Ok(AuctionBid {
            slot_id,
            price: Some(price), // Prebid provides decoded prices
            currency: DEFAULT_CURRENCY.to_string(),
            creative,
            adomain,
            bidder: seat.to_string(),
            returned_seat: None,
            width,
            height,
            nurl,
            burl,
            bid_id,
            ad_id,
            creative_id,
            renderer: None,
            cache_id,
            cache_host,
            cache_path,
            metadata: std::collections::HashMap::new(),
        })
    }
}

#[cfg(test)]
#[async_trait(?Send)]
impl AuctionProvider for PrebidAuctionProvider {
    fn provider_name(&self) -> &str {
        PREBID_INTEGRATION_ID
    }

    async fn request_bids(
        &self,
        request: &AuctionRequest,
        context: &AuctionContext<'_>,
    ) -> Result<ProviderRequestOutcome, Report<TrustedServerError>> {
        let request_start = web_time::Instant::now();
        log::info!("Prebid: requesting bids for {} slots", request.slots.len());

        // `ext.trusted_server.request_host` must be the publisher's own domain
        // (matching `site.domain`/`publisher.domain` below), not the raw edge
        // `Host` header of the incoming `/auction` request. On the SSAT proxy
        // path the browser calls `/auction` against the trusted-server edge
        // domain (e.g. `ts.example.com`), which is not what PBS's
        // `trusted_server` verification module expects — see the "Host header
        // value expected by the receiving service" doc on `SigningParams`.
        // `scheme` is canonical `"https"` rather than detected from the
        // incoming request: the publisher origin is always https in
        // production, and PBS verification is expected to match on that,
        // not on the edge's local scheme (e.g. http under `fastly compute
        // serve`).
        let request_info = RequestInfo {
            host: request.publisher.domain.clone(),
            scheme: "https".to_owned(),
        };

        // Create signer and compute signature if request signing is enabled
        let signer_with_signature =
            if let Some(request_signing_config) = &context.settings.request_signing {
                if request_signing_config.enabled {
                    let signer = RequestSigner::from_services(context.services)?;
                    let params = SigningParams::new(
                        request.id.clone(),
                        request_info.host.clone(),
                        request_info.scheme.clone(),
                    );
                    let signature = signer.sign_request(&params)?;
                    Some((signer, signature, params))
                } else {
                    None
                }
            } else {
                None
            };

        let PrebidRequestBuild {
            request: openrtb,
            disposition,
        } = self.build_openrtb(
            request,
            context,
            signer_with_signature
                .as_ref()
                .map(|(signer, signature, params)| (signer, signature.clone(), params)),
            request_info,
        );

        if openrtb.imp.is_empty() {
            let all_slots_are_aps_only = !request.slots.is_empty()
                && disposition.invalid == 0
                && disposition.aps_only == request.slots.len();
            if all_slots_are_aps_only {
                log::info!(
                    "Prebid: returning no-bid because all {} valid impressions are APS-only",
                    disposition.aps_only
                );
                return Ok(ProviderRequestOutcome::Immediate(AuctionResponse::no_bid(
                    PREBID_INTEGRATION_ID,
                    request_start.elapsed().as_millis() as u64,
                )));
            }

            log::info!("Prebid: skipping request — no valid impressions after filtering");
            return Err(Report::new(TrustedServerError::Prebid {
                message: "No valid impressions after filtering".to_string(),
            }));
        }

        // Log the outgoing OpenRTB request for debugging.
        if log::log_enabled!(log::Level::Debug) {
            match serde_json::to_string_pretty(&openrtb) {
                Ok(json) => log::debug!(
                    "Prebid OpenRTB request to {}:\n{}",
                    self.auction_endpoint_url(),
                    json
                ),
                Err(e) => {
                    log::warn!("Prebid: failed to serialize OpenRTB request for logging: {e}")
                }
            }
        }

        let pbs_body = serde_json::to_vec(&openrtb).change_context(TrustedServerError::Prebid {
            message: "Failed to serialize Prebid request body".to_string(),
        })?;
        let target = outbound_request(http::Method::POST, &self.auction_endpoint_url()).map_err(
            |error| {
                outbound_error(
                    error,
                    TrustedServerError::Prebid {
                        message: "Failed to build Prebid request".to_string(),
                    },
                    OutboundRequestSource::Internal,
                )
            },
        )?;
        // Uses context.timeout_ms (auction-scoped) rather than the 15 s fixed
        // timeout proxy endpoints use.
        let mut pbs_req = buffered(
            target,
            Duration::from_millis(u64::from(context.timeout_ms)),
            DEFAULT_BUFFERED_RESPONSE_BYTES,
            ResponseDecoding::Decode,
        )
        .cache_policy(OutboundCachePolicy::Bypass)
        .body(pbs_body);
        copy_request_headers(
            context.request,
            pbs_req.headers_mut(),
            self.config.consent_forwarding,
            context.services.client_info().client_ip,
        );
        pbs_req.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );

        Ok(ProviderRequestOutcome::ready(pbs_req))
    }

    async fn parse_response(
        &self,
        response: OutboundResponse,
        response_time_ms: u64,
    ) -> Result<AuctionResponse, Report<TrustedServerError>> {
        self.parse_response_inner(response, response_time_ms, None)
            .await
    }

    async fn parse_response_with_context(
        &self,
        response: OutboundResponse,
        response_time_ms: u64,
        request: &AuctionRequest,
        _context: &AuctionContext<'_>,
    ) -> Result<AuctionResponse, Report<TrustedServerError>> {
        self.parse_response_inner(response, response_time_ms, Some(request.id.as_str()))
            .await
    }

    fn supports_media_type(&self, media_type: &MediaType) -> bool {
        matches!(media_type, MediaType::Banner)
    }

    fn timeout_ms(&self) -> u32 {
        self.config.timeout_ms
    }

    fn is_enabled(&self) -> bool {
        self.config.enabled
    }
}

// ============================================================================
// Provider Auto-Registration
// ============================================================================

/// Auto-register Prebid provider based on settings configuration.
///
/// This function checks the settings for Prebid configuration and returns
/// the provider if enabled.
///
/// # Errors
///
/// Returns an error when the Prebid provider is enabled with invalid
/// configuration.
#[cfg(test)]
pub fn register_auction_provider(
    settings: &Settings,
) -> Result<Vec<Arc<dyn AuctionProvider>>, Report<TrustedServerError>> {
    let Some(integration) = build(settings)? else {
        log::info!("Prebid auction provider not registered: integration not found or disabled");
        return Ok(Vec::new());
    };

    if let Some(config) = integration.legacy_config.as_ref() {
        log::info!(
            "Registering Prebid auction provider (server_url={})",
            config.server_url
        );
    }
    if integration.config.debug {
        log::warn!(
            "Prebid debug mode is ON — debug data (httpcalls, resolvedrequest, \
             bidstatus) will be included in /auction responses"
        );
    }

    Ok(vec![Arc::new(integration.auction_provider())])
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::auction::formats::convert_to_openrtb_response;
    use crate::auction::orchestrator::OrchestrationResult;
    use crate::auction::plan::{
        AuctionPlanConfig, BidderId, BidderRouteConfig, NotificationConfig, ProviderConfig,
        ProviderId, RoutingMode,
    };
    use crate::auction::test_support::{
        assert_no_user_eids, canonical_parity_auction_request,
        create_test_auction_context as shared_test_auction_context, user_eids,
    };
    use crate::auction::types::{
        AdFormat, AdSlot, AuctionContext, AuctionRequest, DeviceInfo, PublisherInfo, UserInfo,
    };

    use crate::consent::{ConsentContext, ConsentSource};
    use crate::ec::app::{IdentityApp, IdentityPlatform};
    use crate::ec::kv_backend::test_support::InMemoryEcKv;
    use crate::geo::GeoInfo;
    use crate::html_processor::{HtmlProcessorConfig, create_html_processor};
    use crate::integrations::{
        AttributeRewriteAction, IntegrationDocumentState, IntegrationRegistry,
    };
    use crate::outbound::{
        BUFFERED_TIMEOUT, DEFAULT_BUFFERED_RESPONSE_BYTES, REDIRECT_CHAIN_DEADLINE,
    };
    use crate::platform::test_support::build_services_with_outbound_client;
    use crate::platform::test_support::{
        HashMapConfigStore, HashMapSecretStore, build_services_with_config_and_secret,
    };

    use crate::settings::Settings;
    use crate::streaming_processor::{Compression, PipelineConfig, StreamingPipeline};
    use crate::test_support::scripted_client::{
        ExpectedTransport, ScriptedHttpClient, ScriptedReply, TestClock, outbound_response,
    };
    use crate::test_support::tests::create_test_settings;
    use base64::engine::general_purpose::STANDARD as TEST_BASE64_STANDARD;
    use bytes::Bytes;
    use edgezero_core::outbound::{
        OutboundCachePolicy, OutboundRequest, ResponseDecoding, ResponseMode,
    };
    use http::Method;
    use serde_json::json;
    use std::collections::{BTreeMap, HashMap};
    use std::io::Cursor;
    use std::str::FromStr as _;

    #[test]
    fn external_bundle_sha256_validation_matches_hex_pattern() {
        use validator::Validate as _;

        let config = |sha: &str| -> PrebidIntegrationConfig {
            serde_json::from_value(serde_json::json!({
                "external_bundle_sha256": sha,
            }))
            .expect("should deserialize prebid config")
        };

        // Exactly 64 hex digits (either case) passes.
        config(&"a".repeat(64))
            .validate()
            .expect("64-char lowercase hex sha256 should pass");
        config("ABCDEF0123456789abcdef0123456789ABCDEF0123456789abcdef0123456789")
            .validate()
            .expect("mixed-case 64-char hex sha256 should pass");

        // Wrong length or non-hex characters are rejected.
        for bad in [
            "a".repeat(63),
            "a".repeat(65),
            "g".repeat(64),
            String::new(),
        ] {
            config(&bad)
                .validate()
                .expect_err(&format!("invalid sha256 {bad:?} should be rejected"));
        }
    }

    fn make_settings() -> Settings {
        create_test_settings()
    }

    #[test]
    fn injected_prebid_config_escapes_every_less_than_sign() {
        let config_json = serialize_injected_prebid_config(&json!({
            "accountId": "x<!--<script",
        }));
        let script = injected_prebid_config_script(&config_json);

        assert!(
            config_json.contains(r#"x\u003c!--\u003cscript"#),
            "should escape every less-than sign in JSON script data: {config_json}"
        );
        assert_eq!(
            script.matches('<').count(),
            2,
            "should leave less-than signs only in the outer script element: {script}"
        );
    }

    fn base_config() -> LegacyPrebidServerConfig {
        LegacyPrebidServerConfig {
            enabled: true,
            server_url: "https://prebid.example".to_string(),
            account_id: Some("test-account".to_string()),
            managed_user_ids: Vec::new(),
            timeout_ms: 1000,
            bidders: vec!["exampleBidder".to_string()],
            debug: false,
            test_mode: false,
            debug_query_params: None,
            script_patterns: default_script_patterns(),
            external_bundle_url: Some(
                "https://assets.example/prebid/trusted-prebid.js".to_string(),
            ),
            external_bundle_sha256: None,
            external_bundle_sri: None,
            client_side_bidders: Vec::new(),
            excluded_gam_ad_unit_path_suffixes: Vec::new(),
            bid_param_zone_overrides: HashMap::default(),
            bid_param_overrides: HashMap::default(),
            bid_param_override_rules: Vec::new(),
            consent_forwarding: ConsentForwardingMode::Both,
            suppress_nurl: false,
            suppress_nurl_bidders: Vec::new(),
        }
    }

    fn valid_managed_user_id() -> PrebidManagedUserIdConfig {
        PrebidManagedUserIdConfig {
            name: "exampleId".to_string(),
            params: serde_json::Map::from_iter([("pid".to_string(), json!("999"))]),
            storage: Some(PrebidManagedUserIdStorage {
                storage_type: PrebidUserIdStorageType::Cookie,
                name: "example_env".to_string(),
                expires: Some(15),
                refresh_in_seconds: Some(1800),
            }),
        }
    }

    fn test_sri(algorithm: &str, digest: &[u8]) -> String {
        format!("{algorithm}-{}", TEST_BASE64_STANDARD.encode(digest))
    }

    fn test_request(url: impl AsRef<str>) -> http::Request<EdgeBody> {
        http::Request::builder()
            .method(http::Method::GET)
            .uri(url.as_ref())
            .body(EdgeBody::empty())
            .expect("should build request")
    }

    fn header_value_str(response: &http::Response<EdgeBody>, name: &str) -> Option<String> {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok().map(std::string::ToString::to_string))
    }

    fn response_header_is_present(response: &http::Response<EdgeBody>, name: &str) -> bool {
        response.headers().contains_key(name)
    }

    fn response_body_string(response: http::Response<EdgeBody>) -> String {
        String::from_utf8(
            response
                .into_body()
                .into_bytes()
                .unwrap_or_default()
                .to_vec(),
        )
        .expect("should parse response body as utf-8")
    }

    /// The RTB response cap as a body length.
    fn rtb_cap_len() -> usize {
        usize::try_from(UPSTREAM_RTB_MAX_RESPONSE_BYTES).expect("should fit the RTB cap in usize")
    }

    fn prebid_platform_response(
        status: StatusCode,
        content_type: Option<&str>,
        body: impl Into<Vec<u8>>,
    ) -> OutboundResponse {
        prebid_platform_response_with_body(status, content_type, EdgeBody::from(body.into()))
    }

    fn prebid_platform_response_with_body(
        status: StatusCode,
        content_type: Option<&str>,
        body: EdgeBody,
    ) -> OutboundResponse {
        let mut builder = http::Response::builder().status(status);
        if let Some(content_type) = content_type {
            builder = builder.header(header::CONTENT_TYPE, content_type);
        }

        outbound_response(
            builder
                .body(body)
                .expect("should build Prebid platform response"),
        )
    }

    fn create_test_auction_request() -> AuctionRequest {
        AuctionRequest {
            id: "auction-123".to_string(),
            slots: vec![AdSlot {
                id: "slot-1".to_string(),
                formats: vec![AdFormat {
                    media_type: MediaType::Banner,
                    width: 300,
                    height: 250,
                }],
                floor_price: None,
                targeting: HashMap::new(),
                bidders: HashMap::new(),
            }],
            publisher: PublisherInfo {
                domain: "pub.example".to_string(),
                page_url: Some("https://pub.example/article".to_string()),
            },
            user: UserInfo {
                id: Some("user-123".to_string()),
                consent: None,
                eids: None,
            },
            device: None,
            site: None,
            context: HashMap::new(),
        }
    }

    fn build_test_request() -> http::Request<EdgeBody> {
        http::Request::builder()
            .method(http::Method::GET)
            .uri("https://pub.example/auction")
            .body(EdgeBody::empty())
            .expect("should build request")
    }

    #[test]
    fn prebid_provider_returns_an_unsent_bid_request() {
        let services = crate::platform::test_support::noop_services();
        let settings = make_settings();
        let provider = PrebidAuctionProvider::new(base_config());
        let auction_request = create_test_auction_request();
        let http_req = http::Request::builder()
            .method(http::Method::POST)
            .uri("https://publisher.example/auction")
            .body(EdgeBody::empty())
            .expect("should build request");
        let context = AuctionContext {
            settings: &settings,
            request: &http_req,
            timeout_ms: 500,
            provider_responses: None,
            services: &services,
        };

        let outcome =
            futures::executor::block_on(provider.request_bids(&auction_request, &context))
                .expect("should start request");
        let ProviderRequestOutcome::Ready { request, .. } = outcome else {
            panic!("should return an unsent Prebid request");
        };

        assert_eq!(
            (request.method(), request.uri().to_string()),
            (&http::Method::POST, provider.auction_endpoint_url()),
            "should build one POST to the auction endpoint"
        );
        assert_eq!(
            request.into_parts().cache_policy,
            OutboundCachePolicy::Bypass,
            "should bypass caches for personalized bid traffic"
        );
    }

    #[test]
    fn request_bids_sets_trusted_server_request_host_to_publisher_domain_not_edge_host() {
        let services = crate::platform::test_support::noop_services();
        let settings = make_settings();
        let provider = PrebidAuctionProvider::new(base_config());
        let auction_request = create_test_auction_request();
        // The incoming `/auction` call arrives on the trusted-server edge
        // domain (SSAT proxy pattern), which must NOT leak into
        // `ext.trusted_server.request_host` — that field must track the
        // publisher's own domain instead.
        let http_req = http::Request::builder()
            .method(http::Method::POST)
            .uri("https://ts.pub.example/auction")
            .header(header::HOST, "ts.pub.example")
            .body(EdgeBody::empty())
            .expect("should build request");
        let context = AuctionContext {
            settings: &settings,
            request: &http_req,
            timeout_ms: 500,
            provider_responses: None,
            services: &services,
        };

        let request = unsent_bid_request(&provider, &auction_request, &context);
        let sent: Json = serde_json::from_slice(&request_body(request))
            .expect("should parse sent OpenRTB request body");
        let request_host = sent["ext"]["trusted_server"]["request_host"]
            .as_str()
            .expect("should set ext.trusted_server.request_host");
        assert_eq!(
            request_host, auction_request.publisher.domain,
            "request_host should be the publisher domain, not the edge Host header"
        );
    }

    /// Runs the provider's `request_bids` and returns the request it built, unsent.
    fn unsent_bid_request(
        provider: &PrebidAuctionProvider,
        request: &AuctionRequest,
        context: &AuctionContext<'_>,
    ) -> OutboundRequest {
        let outcome = futures::executor::block_on(provider.request_bids(request, context))
            .expect("should build the PBS request");
        let ProviderRequestOutcome::Ready { request, .. } = outcome else {
            panic!("should return an unsent PBS request");
        };
        request
    }

    /// The buffered body of an unsent request.
    fn request_body(request: OutboundRequest) -> Bytes {
        request
            .into_parts()
            .body
            .into_bytes()
            .expect("should buffer the PBS request body")
    }

    fn create_test_auction_context<'a>(
        settings: &'a Settings,
        request: &'a http::Request<EdgeBody>,
    ) -> AuctionContext<'a> {
        shared_test_auction_context(settings, request, 1000)
    }

    fn make_request_info(context: &AuctionContext<'_>) -> RequestInfo {
        RequestInfo::from_request(context.request, context.services.client_info())
            .expect("should extract valid test request info")
    }

    fn config_from_settings(
        settings: &Settings,
        registry: &IntegrationRegistry,
    ) -> HtmlProcessorConfig {
        HtmlProcessorConfig::from_settings(
            settings,
            registry,
            "origin.example.com",
            "test.example.com",
            "https",
        )
    }

    /// Shared TOML prefix for config-parsing tests (publisher + ec sections).
    const TOML_BASE: &str = r#"
[[handlers]]
path = "^/_ts/admin"
username = "admin"
password = "admin-pass"

[publisher]
domain = "test-publisher.com"
cookie_domain = ".test-publisher.com"
origin_url = "https://origin.test-publisher.com"
proxy_secret = "test-secret"

[ec]
passphrase = "test-secret-key-32-bytes-minimum"
"#;

    fn parse_browser_prebid_toml_result(
        prebid_section: &str,
    ) -> Result<Option<PrebidIntegrationConfig>, Report<TrustedServerError>> {
        let toml_str = format!("{}{}", TOML_BASE, prebid_section);
        let settings = Settings::from_toml(&toml_str)?;
        settings.integration_config::<PrebidIntegrationConfig>(PREBID_INTEGRATION_ID)
    }

    #[test]
    fn browser_config_accepts_strict_nested_bundle_modules() {
        let config = parse_browser_prebid_toml_result(
            r#"
[integrations.prebid]
enabled = true

[integrations.prebid.bundle.modules]
bidder = ["rubiconBidAdapter"]
user_id = ["sharedIdSystem"]
analytics = ["atsAnalyticsAdapter"]
"#,
        )
        .expect("should parse nested Prebid bundle modules")
        .expect("should enable Prebid browser config");
        let bundle = serde_json::to_value(config.bundle).expect("should serialize bundle config");

        assert_eq!(
            bundle,
            json!({
                "modules": {
                    "bidder": ["rubiconBidAdapter"],
                    "user_id": ["sharedIdSystem"],
                    "analytics": ["atsAnalyticsAdapter"]
                }
            }),
            "should retain nested Prebid bundle module stems"
        );
    }

    #[test]
    fn browser_config_rejects_removed_and_unknown_bundle_fields() {
        for enabled in [true, false] {
            for (section, field, value) in [
                ("bundle", "adapters", "[\"rubicon\"]"),
                ("bundle", "user_id_modules", "[\"sharedIdSystem\"]"),
                ("bundle", "analytics_adapters", "[\"atsAnalyticsAdapter\"]"),
                ("bundle.modules", "unsupported_kind", "[]"),
            ] {
                let error = parse_browser_prebid_toml_result(&format!(
                    r#"
[integrations.prebid]
enabled = {enabled}

[integrations.prebid.{section}]
{field} = {value}
"#
                ))
                .expect_err("should reject a removed or unknown Prebid bundle field");

                let error = format!("{error:?}");
                assert!(
                    error.contains(field),
                    "should identify rejected field {field:?} when enabled is {enabled}: {error}"
                );
            }
        }
    }

    /// Parse a TOML string containing only the `[integrations.prebid]` section
    /// (plus any sub-tables) into a [`LegacyPrebidServerConfig`].
    fn parse_prebid_toml(prebid_section: &str) -> LegacyPrebidServerConfig {
        let toml_str = format!("{}{}", TOML_BASE, prebid_section);
        let settings = Settings::from_toml(&toml_str).expect("should parse TOML");
        settings
            .integration_config::<LegacyPrebidServerConfig>("prebid")
            .expect("should get config")
            .expect("should be enabled")
    }

    fn parse_prebid_toml_result(
        prebid_section: &str,
    ) -> Result<LegacyPrebidServerConfig, Report<TrustedServerError>> {
        let toml_str = format!("{}{}", TOML_BASE, prebid_section);
        let settings = Settings::from_toml(&toml_str)?;
        settings
            .integration_config::<LegacyPrebidServerConfig>("prebid")?
            .ok_or_else(|| {
                Report::new(TrustedServerError::Configuration {
                    message: "prebid integration config should be present and enabled".to_string(),
                })
            })
    }

    fn json_object(value: Json) -> serde_json::Map<String, Json> {
        serde_json::from_value(value).expect("should build JSON object")
    }

    #[test]
    fn excluded_gam_ad_unit_path_suffixes_default_to_empty() {
        let config = parse_prebid_toml(
            r#"
[integrations.prebid]
server_url = "https://prebid.example/openrtb2/auction"
"#,
        );

        assert!(
            config.excluded_gam_ad_unit_path_suffixes.is_empty(),
            "should default to no refresh-auction exclusions"
        );
    }

    #[test]
    fn ec_route_injection_requires_identity_mode_and_a_bound_record_store() {
        for mode in ["identity", "auction"] {
            for (sourcepoint_enabled, rewrite_sdk) in [
                (None, true),
                (Some(false), true),
                (Some(true), true),
                (Some(true), false),
            ] {
                let mut settings = make_settings();
                if let Some(enabled) = sourcepoint_enabled {
                    settings
                        .integrations
                        .insert_config(
                            "sourcepoint",
                            &json!({
                                "enabled": enabled, "rewrite_sdk": rewrite_sdk,
                            }),
                        )
                        .expect("should configure Sourcepoint consent synchronization");
                }
                settings
                    .integrations
                    .insert_config(
                        PREBID_INTEGRATION_ID,
                        &json!({
                            "enabled": true,
                            "mode": mode,
                            "managed_user_ids": [{"name":"sharedId","storage":{"type":"cookie","name":"_pubcid"}}],
                            "external_bundle_url": "https://assets.example/prebid/trusted-prebid.js"
                        }),
                    )
                    .expect("should configure Prebid mode");
                let plan = Arc::new(
                    crate::auction::compile_auction_plan(&settings)
                        .expect("should compile auction plan"),
                );
                let mut registry = IntegrationRegistry::with_plan(&settings, plan)
                    .expect("should build integration registry");
                let mut identity =
                    IdentityApp::build(Arc::new(settings), IdentityPlatform::default())
                        .expect("should build unsupported identity app");
                let document_state = IntegrationDocumentState::default();
                let context = IntegrationHtmlContext {
                    request_host: "pub.example",
                    request_scheme: "https",
                    origin_host: "origin.example",
                    document_state: &document_state,
                };
                registry = registry
                    .clone()
                    .with_identity_graph_available(identity.identity_graph().is_some());
                assert!(
                    !registry.head_inserts(&context).join("").contains("ecRoute"),
                    "should omit route when the app returns 501, even in identity mode"
                );
                Arc::get_mut(&mut identity)
                    .expect("should own identity app")
                    .bind_record_store(Arc::new(InMemoryEcKv::new("prebid-injection")));
                registry = registry
                    .clone()
                    .with_identity_graph_available(identity.identity_graph().is_some());
                let inserts = registry.head_inserts(&context);
                assert!(
                    inserts
                        .iter()
                        .any(|snippet| snippet.contains("sharedIdHashRoute")),
                    "should allow read-only hash completion in either mode and with either consent writer"
                );
                let route = inserts.iter().position(|insert| insert.contains("ecRoute"));
                assert_eq!(
                    route.is_some(),
                    mode == "identity" && sourcepoint_enabled != Some(true),
                    "should inject only identity mode with a real bound store and no Sourcepoint writer"
                );
                if let Some(index) = route {
                    assert!(
                        index > 0 && inserts[0].contains("window.__tsjs_prebid="),
                        "should create the config before assigning its EC route"
                    );
                    assert!(
                        inserts[index].contains("/_ts/api/v1/ec"),
                        "should inject the mounted same-origin route path"
                    );
                    assert!(
                        inserts[index + 1].contains("src="),
                        "should assign the route before loading the external bundle"
                    );
                }
            }
        }
    }

    #[test]
    fn planned_registration_canonicalizes_excluded_gam_ad_unit_path_suffixes() {
        let mut settings = make_settings();
        settings
            .integrations
            .insert_config(
                PREBID_INTEGRATION_ID,
                &json!({
                    "enabled": true,
                    "external_bundle_url": "https://assets.example/prebid/trusted-prebid.js",
                    "excluded_gam_ad_unit_path_suffixes": [
                        "/trackingonly",
                        "/measurement-only",
                        "/trackingonly"
                    ]
                }),
            )
            .expect("should replace Prebid test configuration");
        let plan = Arc::new(
            crate::auction::compile_auction_plan(&settings).expect("should compile auction plan"),
        );
        let registry = IntegrationRegistry::with_plan(&settings, plan)
            .expect("should build integration registry");
        let document_state = IntegrationDocumentState::default();
        let context = IntegrationHtmlContext {
            request_host: "pub.example",
            request_scheme: "https",
            origin_host: "origin.example",
            document_state: &document_state,
        };

        let inserts = registry.head_inserts(&context);
        let config_insert = inserts
            .iter()
            .find(|insert| insert.contains("window.__tsjs_prebid"))
            .expect("should inject planned Prebid config");

        assert!(
            config_insert.contains(
                r#""excludedGamAdUnitPathSuffixes":["/trackingonly","/measurement-only"]"#
            ),
            "should inject the canonical suffix list: {config_insert}"
        );
    }
    #[test]
    fn managed_user_ids_parse_with_opaque_params() {
        let config = parse_prebid_toml(
            r#"
[integrations.prebid]
server_url = "https://prebid.example/openrtb2/auction"

[[integrations.prebid.managed_user_ids]]
name = "exampleId"
params = { pid = "999", notUse3P = false, nested = { depth = 2 } }

[integrations.prebid.managed_user_ids.storage]
type = "html5"
name = "example_env"
expires = 30
refresh_in_seconds = 3600
"#,
        );

        let [entry] = config.managed_user_ids.as_slice() else {
            panic!("should parse exactly one managed User ID entry");
        };
        assert_eq!(entry.name, "exampleId", "should preserve the module name");
        assert_eq!(
            Json::Object(entry.params.clone()),
            json!({"pid": "999", "notUse3P": false, "nested": {"depth": 2}}),
            "should carry module parameters through without inspecting them"
        );

        let storage = entry.storage.as_ref().expect("should parse storage");
        assert_eq!(
            storage.storage_type,
            PrebidUserIdStorageType::Html5,
            "should preserve the configured storage mechanism"
        );
        assert_eq!(storage.name, "example_env", "should preserve storage key");
        assert_eq!(storage.expires, Some(30), "should preserve expiry");
        assert_eq!(
            storage.refresh_in_seconds,
            Some(3600),
            "should preserve refresh interval"
        );
    }

    #[test]
    fn managed_user_ids_accept_prebid_cookie_and_html5_storage() {
        let config = parse_prebid_toml(
            r#"
[integrations.prebid]
server_url = "https://prebid.example/openrtb2/auction"

[[integrations.prebid.managed_user_ids]]
name = "exampleId"

[integrations.prebid.managed_user_ids.storage]
type = "cookie&html5"
name = "example_env"
"#,
        );

        let [entry] = config.managed_user_ids.as_slice() else {
            panic!("should parse exactly one managed User ID entry");
        };
        let storage = entry.storage.as_ref().expect("should parse storage");

        assert_eq!(
            storage.storage_type,
            PrebidUserIdStorageType::CookieAndHtml5,
            "should accept Prebid's combined storage mechanism"
        );
        assert_eq!(
            serde_json::to_value(storage.storage_type).expect("should serialize storage type"),
            json!("cookie&html5"),
            "should forward the combined mechanism to Prebid unchanged"
        );
    }

    #[test]
    fn managed_user_ids_leave_prebid_defaults_in_place_when_unset() {
        let config = parse_prebid_toml(
            r#"
[integrations.prebid]
server_url = "https://prebid.example/openrtb2/auction"

[[integrations.prebid.managed_user_ids]]
name = "exampleId"

[integrations.prebid.managed_user_ids.storage]
name = "example_env"
"#,
        );

        let [entry] = config.managed_user_ids.as_slice() else {
            panic!("should parse exactly one managed User ID entry");
        };
        assert!(
            entry.params.is_empty(),
            "should treat parameters as optional"
        );

        let storage = entry.storage.as_ref().expect("should parse storage");
        assert_eq!(
            storage.storage_type,
            PrebidUserIdStorageType::Cookie,
            "should default to cookie storage"
        );
        assert_eq!(
            storage.expires, None,
            "should leave Prebid's own expiry default in place"
        );
        assert_eq!(
            storage.refresh_in_seconds, None,
            "should leave Prebid's own refresh default in place"
        );
    }

    #[test]
    fn managed_user_ids_allow_an_entry_without_storage() {
        let config = parse_prebid_toml(
            r#"
[integrations.prebid]
server_url = "https://prebid.example/openrtb2/auction"

[[integrations.prebid.managed_user_ids]]
name = "exampleId"
"#,
        );

        let [entry] = config.managed_user_ids.as_slice() else {
            panic!("should parse exactly one managed User ID entry");
        };
        assert!(
            entry.storage.is_none(),
            "should treat storage as optional for modules that need none"
        );
    }

    #[test]
    fn managed_user_ids_reject_invalid_values() {
        for (name, entry_section) in [
            ("missing name", "params = { pid = \"999\" }"),
            ("empty name", "name = \"\""),
            ("padded name", "name = \" exampleId \""),
            ("name with a space", "name = \"example id\""),
            (
                "unknown entry field",
                "name = \"exampleId\"\nunsupported = true",
            ),
            (
                "empty storage name",
                "name = \"exampleId\"\n\n[integrations.prebid.managed_user_ids.storage]\nname = \"\"",
            ),
            (
                "missing storage name",
                "name = \"exampleId\"\n\n[integrations.prebid.managed_user_ids.storage]\ntype = \"cookie\"",
            ),
            (
                "zero expiry",
                "name = \"exampleId\"\n\n[integrations.prebid.managed_user_ids.storage]\nname = \"example_env\"\nexpires = 0",
            ),
            (
                "zero refresh",
                "name = \"exampleId\"\n\n[integrations.prebid.managed_user_ids.storage]\nname = \"example_env\"\nrefresh_in_seconds = 0",
            ),
            (
                "unknown storage mechanism",
                "name = \"exampleId\"\n\n[integrations.prebid.managed_user_ids.storage]\nname = \"example_env\"\ntype = \"session\"",
            ),
            (
                "unknown storage field",
                "name = \"exampleId\"\n\n[integrations.prebid.managed_user_ids.storage]\nname = \"example_env\"\nunsupported = true",
            ),
        ] {
            let result = parse_prebid_toml_result(&format!(
                r#"
[integrations.prebid]
server_url = "https://prebid.example/openrtb2/auction"

[[integrations.prebid.managed_user_ids]]
{entry_section}
"#
            ));

            assert!(result.is_err(), "should reject {name}");
        }
    }

    #[test]
    fn managed_user_ids_reject_a_repeated_module_name() {
        let result = parse_prebid_toml_result(
            r#"
[integrations.prebid]
server_url = "https://prebid.example/openrtb2/auction"

[[integrations.prebid.managed_user_ids]]
name = "exampleId"
params = { pid = "1" }

[[integrations.prebid.managed_user_ids]]
name = "exampleId"
params = { pid = "2" }
"#,
        );

        assert!(
            result.is_err(),
            "should reject the same module configured twice"
        );
    }

    #[test]
    fn managed_user_ids_reject_a_case_variant_module_name() {
        let result = parse_prebid_toml_result(
            r#"
[integrations.prebid]
server_url = "https://prebid.example/openrtb2/auction"

[[integrations.prebid.managed_user_ids]]
name = "exampleId"
params = { pid = "1" }

[[integrations.prebid.managed_user_ids]]
name = "exampleid"
params = { pid = "2" }
"#,
        );

        assert!(
            result.is_err(),
            "should reject two names that address the same submodule under Prebid's case-insensitive match"
        );
    }

    #[test]
    fn managed_user_ids_accept_distinct_module_names() {
        let config = parse_prebid_toml(
            r#"
[integrations.prebid]
server_url = "https://prebid.example/openrtb2/auction"

[[integrations.prebid.managed_user_ids]]
name = "exampleId"

[[integrations.prebid.managed_user_ids]]
name = "otherExampleId"
"#,
        );

        assert_eq!(
            config.managed_user_ids.len(),
            2,
            "should keep every distinctly named module"
        );
    }

    #[test]
    fn managed_user_ids_default_to_none_configured() {
        let config = parse_prebid_toml(
            r#"
[integrations.prebid]
server_url = "https://prebid.example/openrtb2/auction"
"#,
        );

        assert!(
            config.managed_user_ids.is_empty(),
            "should manage no User ID modules by default"
        );
    }

    #[test]
    fn excluded_gam_ad_unit_path_suffixes_reject_invalid_values() {
        for (suffix, expected_message) in [
            ("", "must not be empty"),
            (" /trackingonly", "must not have surrounding whitespace"),
            ("trackingonly", "must start with '/'"),
            ("/", "must identify a non-root path suffix"),
        ] {
            let error = parse_prebid_toml_result(&format!(
                r#"
[integrations.prebid]
server_url = "https://prebid.example/openrtb2/auction"
excluded_gam_ad_unit_path_suffixes = ["{suffix}"]
"#
            ))
            .expect_err("should reject an invalid refresh-auction exclusion suffix");

            assert!(
                error.to_string().contains(expected_message),
                "should report why suffix {suffix:?} is invalid: {error}"
            );
        }
    }

    #[test]
    fn attribute_rewriter_removes_prebid_scripts() {
        let integration = PrebidIntegration::new(base_config());
        let ctx = IntegrationAttributeContext {
            attribute_name: "src",
            element_name: "script",
            request_host: "pub.example",
            request_scheme: "https",
            origin_host: "origin.example",
        };

        let rewritten = integration.rewrite("src", "https://cdn.prebid.org/prebid.min.js", &ctx);
        assert!(matches!(rewritten, AttributeRewriteAction::RemoveElement));

        let untouched = integration.rewrite("src", "https://cdn.example.com/app.js", &ctx);
        assert!(matches!(untouched, AttributeRewriteAction::Keep));
    }

    #[test]
    fn attribute_rewriter_handles_query_strings_and_links() {
        let integration = PrebidIntegration::new(base_config());
        let ctx = IntegrationAttributeContext {
            attribute_name: "href",
            element_name: "a",
            request_host: "pub.example",
            request_scheme: "https",
            origin_host: "origin.example",
        };

        let rewritten =
            integration.rewrite("href", "https://cdn.prebid.org/prebid.js?v=1.2.3", &ctx);
        assert!(matches!(rewritten, AttributeRewriteAction::RemoveElement));
    }

    #[test]
    fn html_processor_keeps_prebid_scripts_when_no_patterns() {
        let html = r#"<html><head>
            <script src="https://cdn.prebid.org/prebid.min.js"></script>
            <link rel="preload" as="script" href="https://cdn.prebid.org/prebid.js" />
        </head><body></body></html>"#;

        let mut settings = make_settings();
        settings
            .integrations
            .insert_config(
                "prebid",
                &json!({
                    "enabled": true,
                    "external_bundle_url": "https://assets.example/prebid/trusted-prebid.js",
                    "timeout_ms": 1000,
                    "script_patterns": [],
                    "debug": false
                }),
            )
            .expect("should update prebid config");
        let registry = IntegrationRegistry::with_plan(
            &settings,
            Arc::new(
                crate::auction::compile_auction_plan(&settings)
                    .expect("should compile auction plan"),
            ),
        )
        .expect("should create registry");
        let config = config_from_settings(&settings, &registry);
        let processor = create_html_processor(config);
        let pipeline_config = PipelineConfig {
            input_compression: Compression::None,
            output_compression: Compression::None,
            chunk_size: 8192,
        };
        let mut pipeline = StreamingPipeline::new(pipeline_config, processor);

        let mut output = Vec::new();
        let result = pipeline.process(Cursor::new(html.as_bytes()), &mut output);
        assert!(result.is_ok());
        let processed = String::from_utf8_lossy(&output);
        assert!(
            processed.contains("tsjs-unified"),
            "Unified bundle should be injected"
        );
        assert!(
            processed.contains("prebid.min.js"),
            "Prebid script should remain when no script patterns configured"
        );
        assert!(
            processed.contains("cdn.prebid.org/prebid.js"),
            "Prebid preload should remain when no script patterns configured"
        );
    }

    #[test]
    fn html_processor_removes_prebid_scripts_when_patterns_match() {
        let html = r#"<html><head>
            <script src="https://cdn.prebid.org/prebid.min.js"></script>
            <link rel="preload" as="script" href="https://cdn.prebid.org/prebid.js" />
        </head><body></body></html>"#;

        let mut settings = make_settings();
        settings
            .integrations
            .insert_config(
                "prebid",
                &json!({
                    "enabled": true,
                    "external_bundle_url": "https://assets.example/prebid/trusted-prebid.js",
                    "timeout_ms": 1000,
                    "script_patterns": ["/prebid.js", "/prebid.min.js"],
                    "debug": false
                }),
            )
            .expect("should update prebid config");
        let registry = IntegrationRegistry::with_plan(
            &settings,
            Arc::new(
                crate::auction::compile_auction_plan(&settings)
                    .expect("should compile auction plan"),
            ),
        )
        .expect("should create registry");
        let config = config_from_settings(&settings, &registry);
        let processor = create_html_processor(config);
        let pipeline_config = PipelineConfig {
            input_compression: Compression::None,
            output_compression: Compression::None,
            chunk_size: 8192,
        };
        let mut pipeline = StreamingPipeline::new(pipeline_config, processor);

        let mut output = Vec::new();
        let result = pipeline.process(Cursor::new(html.as_bytes()), &mut output);
        assert!(result.is_ok());
        let processed = String::from_utf8_lossy(&output);
        assert!(
            processed.contains("tsjs-unified"),
            "Unified bundle should be injected"
        );
        assert!(
            !processed.contains("cdn.prebid.org/prebid.min.js"),
            "Publisher prebid script should be removed when auto-config is enabled"
        );
        assert!(
            !processed.contains("cdn.prebid.org/prebid.js"),
            "Prebid preload should be removed when auto-config is enabled"
        );
        // Both scripts are `defer`, so they execute in document order. The
        // bundle must run first: the shim disables the whole integration when
        // it finds no Prebid.js API on window.pbjs.
        let bundle_index = processed
            .find(PREBID_BUNDLE_ROUTE)
            .expect("should inject external prebid bundle route");
        let shim_index = processed
            .find("tsjs-prebid.min.js")
            .expect("should inject deferred tsjs prebid shim");
        assert!(
            bundle_index < shim_index,
            "external prebid bundle must execute before the deferred tsjs shim"
        );
    }

    #[test]
    fn matches_script_url_matches_common_variants() {
        let integration = PrebidIntegration::new(base_config());
        assert!(integration.matches_script_url("https://cdn.com/prebid.js"));
        assert!(integration.matches_script_url("https://cdn.com/prebid.min.js?version=1"));
        assert!(!integration.matches_script_url("https://cdn.com/app.js"));
    }

    #[test]
    fn script_patterns_config_parsing() {
        let config = parse_prebid_toml(
            r#"
[integrations.prebid]
enabled = true
server_url = "https://prebid.example"
script_patterns = ["/prebid.js", "/custom/prebid.min.js"]
"#,
        );

        assert_eq!(config.script_patterns.len(), 2);
        assert!(config.script_patterns.contains(&"/prebid.js".to_string()));
        assert!(
            config
                .script_patterns
                .contains(&"/custom/prebid.min.js".to_string())
        );
    }

    #[test]
    fn script_patterns_defaults() {
        let config = parse_prebid_toml(
            r#"
[integrations.prebid]
enabled = true
server_url = "https://prebid.example"
"#,
        );

        assert!(!config.script_patterns.is_empty());
        assert!(config.script_patterns.contains(&"/prebid.js".to_string()));
        assert!(
            config
                .script_patterns
                .contains(&"/prebid.min.js".to_string())
        );
    }

    #[test]
    fn external_bundle_config_parses_with_optional_hash_metadata() {
        let config = parse_prebid_toml(
            r#"
[integrations.prebid]
enabled = true
server_url = "https://prebid.example"
external_bundle_url = "https://assets.example/prebid/trusted-prebid.js"
"#,
        );

        assert_eq!(
            config.external_bundle_url.as_deref(),
            Some("https://assets.example/prebid/trusted-prebid.js"),
            "should preserve configured external bundle URL"
        );
        assert!(
            config.external_bundle_sha256.is_none(),
            "SHA-256 should be optional"
        );
    }

    #[test]
    fn external_bundle_config_rejects_malformed_hash_metadata() {
        let err = parse_prebid_toml_result(
            r#"
[integrations.prebid]
enabled = true
server_url = "https://prebid.example"
external_bundle_url = "https://assets.example/prebid/trusted-prebid.js"
external_bundle_sha256 = "not-a-sha"
"#,
        )
        .expect_err("should reject malformed SHA-256");

        assert!(
            err.to_string().contains("external_bundle_sha256"),
            "error should mention malformed SHA-256: {err:?}"
        );
    }

    #[test]
    fn external_bundle_config_rejects_non_https_bundle_url() {
        let err = parse_prebid_toml_result(
            r#"
[integrations.prebid]
enabled = true
server_url = "https://prebid.example"
external_bundle_url = "http://assets.example/prebid/trusted-prebid.js"
"#,
        )
        .expect_err("should reject non-HTTPS external bundle URL");

        assert!(
            err.to_string().contains("external_bundle_url"),
            "error should mention external bundle URL: {err:?}"
        );
    }

    #[test]
    fn external_bundle_config_rejects_invalid_sri_base64() {
        let err = parse_prebid_toml_result(
            r#"
[integrations.prebid]
enabled = true
server_url = "https://prebid.example"
external_bundle_url = "https://assets.example/prebid/trusted-prebid.js"
external_bundle_sri = "sha384-not-valid!!!"
"#,
        )
        .expect_err("should reject invalid SRI base64");

        assert!(
            err.to_string().contains("external_bundle_sri"),
            "error should mention external bundle SRI: {err:?}"
        );
    }

    #[test]
    fn external_bundle_config_rejects_sri_with_wrong_digest_length() {
        let err = parse_prebid_toml_result(
            r#"
[integrations.prebid]
enabled = true
server_url = "https://prebid.example"
external_bundle_url = "https://assets.example/prebid/trusted-prebid.js"
external_bundle_sri = "sha384-AAAA"
"#,
        )
        .expect_err("should reject SRI with wrong digest length");

        assert!(
            err.to_string().contains("external_bundle_sri"),
            "error should mention external bundle SRI: {err:?}"
        );
    }

    #[test]
    fn external_bundle_registration_requires_bundle_url() {
        let mut settings = make_settings();
        settings
            .integrations
            .insert_config("prebid", &json!({ "enabled": true }))
            .expect("should update prebid config");
        let plan = Arc::new(
            crate::auction::compile_auction_plan(&settings).expect("should compile auction plan"),
        );

        let error = match IntegrationRegistry::with_plan(&settings, plan) {
            Ok(_) => panic!("should reject missing external bundle URL"),
            Err(error) => error,
        };

        assert!(
            error.to_string().contains("external_bundle_url"),
            "error should mention missing external bundle URL: {error:?}"
        );
    }

    #[test]
    fn external_bundle_registration_allows_sha256_without_sri() {
        let mut settings = make_settings();
        settings
            .integrations
            .insert_config(
                "prebid",
                &json!({
                    "enabled": true,
                    "external_bundle_url": "https://assets.example/prebid/trusted-prebid.js",
                    "external_bundle_sha256": "0".repeat(64)
                }),
            )
            .expect("should update prebid config");

        let registry = IntegrationRegistry::with_plan(
            &settings,
            Arc::new(
                crate::auction::compile_auction_plan(&settings)
                    .expect("should compile auction plan"),
            ),
        )
        .expect("should create registry with valid SHA-256 and no SRI");

        assert!(
            registry.has_route(&Method::GET, PREBID_BUNDLE_ROUTE),
            "should register external bundle route"
        );
    }

    #[test]
    fn external_bundle_registration_allows_sha256_with_valid_sha384_sri() {
        let mut settings = make_settings();
        settings
            .integrations
            .insert_config(
                "prebid",
                &json!({
                    "enabled": true,
                    "external_bundle_url": "https://assets.example/prebid/trusted-prebid.js",
                    "external_bundle_sha256": "0".repeat(64),
                    "external_bundle_sri": test_sri("sha384", &[0; 48])
                }),
            )
            .expect("should update prebid config");

        let registry = IntegrationRegistry::with_plan(
            &settings,
            Arc::new(
                crate::auction::compile_auction_plan(&settings)
                    .expect("should compile auction plan"),
            ),
        )
        .expect("should create registry with valid SHA-256 and SHA-384 SRI");

        assert!(
            registry.has_route(&Method::GET, PREBID_BUNDLE_ROUTE),
            "should register external bundle route"
        );
    }

    #[test]
    fn external_bundle_registration_uses_proxy_allowed_domains() {
        let mut settings = make_settings();
        settings.proxy.allowed_domains = vec!["allowed.example".to_string()];
        settings
            .integrations
            .insert_config(
                "prebid",
                &json!({
                    "enabled": true,
                    "external_bundle_url": "https://blocked.example/prebid/trusted-prebid.js"
                }),
            )
            .expect("should update prebid config");

        let err = match IntegrationRegistry::with_plan(
            &settings,
            Arc::new(
                crate::auction::compile_auction_plan(&settings)
                    .expect("should compile auction plan"),
            ),
        ) {
            Ok(_) => panic!("should reject bundle host outside proxy.allowed_domains"),
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("proxy.allowed_domains"),
            "error should mention proxy.allowed_domains: {err:?}"
        );
    }

    #[test]
    fn script_handler_returns_empty_js() {
        let integration = PrebidIntegration::new(base_config());

        let response = integration
            .handle_script_handler()
            .expect("should return response");

        assert_eq!(response.status(), StatusCode::OK);

        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .expect("should have content-type");
        assert_eq!(content_type, "application/javascript; charset=utf-8");

        let cache_control = response
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok())
            .expect("should have cache-control");
        assert_eq!(
            cache_control, "private, max-age=60",
            "should cache the placeholder briefly in the browser only"
        );
        for header_name in EDGE_CACHE_HEADER_NAMES {
            assert!(
                !response.headers().contains_key(*header_name),
                "should not emit shared-cache header {header_name} for the placeholder"
            );
        }

        let body = String::from_utf8(
            response
                .into_body()
                .into_bytes()
                .unwrap_or_default()
                .to_vec(),
        )
        .expect("should parse script body as utf-8");
        assert!(body.contains("// Script overridden by Trusted Server"));
    }

    #[test]
    fn external_bundle_request_cache_mode_validates_version_query() {
        let sha256 = "a".repeat(64);
        let mut config = base_config();
        config.external_bundle_url =
            Some("https://assets.example/prebid/trusted-prebid.js".to_string());
        config.external_bundle_sha256 = Some(sha256.clone());
        let integration = PrebidIntegration::new(config);

        let versioned_req = test_request(format!(
            "https://pub.example{PREBID_BUNDLE_ROUTE}?v={sha256}"
        ));
        let missing_version_req = test_request(format!("https://pub.example{PREBID_BUNDLE_ROUTE}"));
        let mismatched_req = test_request(format!(
            "https://pub.example{PREBID_BUNDLE_ROUTE}?v={}",
            "b".repeat(64)
        ));

        assert_eq!(
            integration
                .external_bundle_request_cache_mode(&versioned_req)
                .expect("should parse versioned request"),
            Some(ExternalBundleCacheMode::Immutable),
            "matching v query should use immutable cache mode"
        );
        assert_eq!(
            integration
                .external_bundle_request_cache_mode(&missing_version_req)
                .expect("should parse unversioned request"),
            Some(ExternalBundleCacheMode::Revalidate),
            "missing v query should use revalidation cache mode"
        );
        assert_eq!(
            integration
                .external_bundle_request_cache_mode(&mismatched_req)
                .expect("should parse mismatched request"),
            None,
            "mismatched v query should 404"
        );
    }

    #[test]
    fn external_bundle_request_cache_mode_rejects_version_when_hash_is_absent() {
        let mut config = base_config();
        config.external_bundle_url =
            Some("https://assets.example/prebid/trusted-prebid.js".to_string());
        let integration = PrebidIntegration::new(config);

        let versioned_req = test_request(format!(
            "https://pub.example{PREBID_BUNDLE_ROUTE}?v={}",
            "a".repeat(64)
        ));
        let unversioned_req = test_request(format!("https://pub.example{PREBID_BUNDLE_ROUTE}"));

        assert_eq!(
            integration
                .external_bundle_request_cache_mode(&versioned_req)
                .expect("should parse versioned request"),
            None,
            "v query should 404 when SHA-256 is omitted"
        );
        assert_eq!(
            integration
                .external_bundle_request_cache_mode(&unversioned_req)
                .expect("should parse unversioned request"),
            Some(ExternalBundleCacheMode::Revalidate),
            "unversioned request should be served with revalidation cache mode"
        );
    }

    #[test]
    fn external_bundle_headers_use_cache_policy_for_mode() {
        let sha256 = "a".repeat(64);
        let mut config = base_config();
        config.external_bundle_url =
            Some("https://assets.example/prebid/trusted-prebid.js".to_string());
        config.external_bundle_sha256 = Some(sha256.clone());
        config.external_bundle_sri = Some(test_sri("sha384", &[0; 48]));
        let integration = PrebidIntegration::new(config);

        let mut immutable = http::Response::builder()
            .status(StatusCode::OK)
            .body(EdgeBody::empty())
            .expect("should build response");
        integration
            .apply_external_bundle_headers(&mut immutable, ExternalBundleCacheMode::Immutable);
        assert_eq!(
            header_value_str(&immutable, "content-type"),
            Some(PREBID_BUNDLE_CONTENT_TYPE.to_string()),
            "should normalize JS content type"
        );
        assert_eq!(
            header_value_str(&immutable, PREBID_BUNDLE_NOSNIFF_HEADER),
            Some(PREBID_BUNDLE_NOSNIFF_VALUE.to_string()),
            "should disable content sniffing"
        );
        assert_eq!(
            header_value_str(&immutable, "cache-control"),
            Some(PREBID_BUNDLE_IMMUTABLE_CACHE_CONTROL.to_string()),
            "versioned responses should be immutable"
        );
        assert_eq!(
            header_value_str(&immutable, "etag"),
            Some(format!("\"sha256:{sha256}\"")),
            "should emit configured hash ETag"
        );

        let mut revalidate = http::Response::builder()
            .status(StatusCode::OK)
            .body(EdgeBody::empty())
            .expect("should build response");
        integration
            .apply_external_bundle_headers(&mut revalidate, ExternalBundleCacheMode::Revalidate);
        assert_eq!(
            header_value_str(&revalidate, "cache-control"),
            Some(PREBID_BUNDLE_REVALIDATION_CACHE_CONTROL.to_string()),
            "unversioned responses should use short-lived revalidation"
        );
    }

    #[test]
    fn external_bundle_response_sanitization_uses_header_whitelist_for_ok_response() {
        let sha256 = "a".repeat(64);
        let mut config = base_config();
        config.external_bundle_url =
            Some("https://assets.example/prebid/trusted-prebid.js".to_string());
        config.external_bundle_sha256 = Some(sha256.clone());
        config.external_bundle_sri = Some(test_sri("sha384", &[0; 48]));
        let integration = PrebidIntegration::new(config);

        let mut upstream = http::Response::builder()
            .status(StatusCode::OK)
            .body(EdgeBody::from("console.log('ok');"))
            .expect("should build upstream response");
        upstream
            .headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html"));
        upstream.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, max-age=0"),
        );
        upstream.headers_mut().insert(
            header::SET_COOKIE,
            HeaderValue::from_static("bad=1; Path=/"),
        );
        upstream
            .headers_mut()
            .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        upstream
            .headers_mut()
            .insert(header::CONTENT_LENGTH, HeaderValue::from_static("16"));
        upstream.headers_mut().insert(
            header::HeaderName::from_static("x-upstream"),
            HeaderValue::from_static("leak"),
        );

        let sanitized = integration
            .sanitize_external_bundle_response(upstream, ExternalBundleCacheMode::Immutable);

        assert_eq!(
            header_value_str(&sanitized, "content-type"),
            Some(PREBID_BUNDLE_CONTENT_TYPE.to_string()),
            "should normalize JS content type"
        );
        assert_eq!(
            header_value_str(&sanitized, PREBID_BUNDLE_NOSNIFF_HEADER),
            Some(PREBID_BUNDLE_NOSNIFF_VALUE.to_string()),
            "should disable content sniffing"
        );
        assert_eq!(
            header_value_str(&sanitized, "cache-control"),
            Some(PREBID_BUNDLE_IMMUTABLE_CACHE_CONTROL.to_string()),
            "should apply trusted cache policy"
        );
        assert_eq!(
            header_value_str(&sanitized, "etag"),
            Some(format!("\"sha256:{sha256}\"")),
            "should emit trusted ETag"
        );
        assert_eq!(
            header_value_str(&sanitized, "content-encoding"),
            Some("gzip".to_string()),
            "should preserve body encoding metadata"
        );
        assert!(
            !response_header_is_present(&sanitized, "content-length"),
            "should strip upstream content length so the platform can derive it from the body"
        );
        assert!(
            !response_header_is_present(&sanitized, "set-cookie"),
            "should strip upstream Set-Cookie"
        );
        assert!(
            !response_header_is_present(&sanitized, "x-upstream"),
            "should strip arbitrary upstream headers"
        );
        assert_eq!(
            response_body_string(sanitized),
            "console.log('ok');",
            "should preserve body bytes"
        );
    }

    #[test]
    fn external_bundle_response_sanitization_strips_headers_for_error_response() {
        let mut config = base_config();
        config.external_bundle_url =
            Some("https://assets.example/prebid/trusted-prebid.js".to_string());
        let integration = PrebidIntegration::new(config);

        let mut upstream = http::Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(EdgeBody::from("missing"))
            .expect("should build upstream response");
        upstream
            .headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html"));
        upstream.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=31536000"),
        );
        upstream.headers_mut().insert(
            header::SET_COOKIE,
            HeaderValue::from_static("bad=1; Path=/"),
        );
        upstream.headers_mut().insert(
            header::HeaderName::from_static("x-upstream"),
            HeaderValue::from_static("leak"),
        );

        let sanitized = integration
            .sanitize_external_bundle_response(upstream, ExternalBundleCacheMode::Revalidate);

        assert_eq!(
            sanitized.status(),
            StatusCode::NOT_FOUND,
            "should preserve upstream status"
        );
        assert_eq!(
            header_value_str(&sanitized, "cache-control"),
            Some(PREBID_BUNDLE_ERROR_CACHE_CONTROL.to_string()),
            "should prevent caching upstream error responses"
        );
        assert_eq!(
            header_value_str(&sanitized, "content-type"),
            Some(PREBID_BUNDLE_ERROR_CONTENT_TYPE.to_string()),
            "should replace upstream content type on error responses"
        );
        assert_eq!(
            header_value_str(&sanitized, PREBID_BUNDLE_NOSNIFF_HEADER),
            Some(PREBID_BUNDLE_NOSNIFF_VALUE.to_string()),
            "should disable content sniffing on error responses"
        );
        assert!(
            !response_header_is_present(&sanitized, "set-cookie"),
            "should strip upstream Set-Cookie on error responses"
        );
        assert!(
            !response_header_is_present(&sanitized, "x-upstream"),
            "should strip arbitrary upstream headers on error responses"
        );
    }

    #[test]
    fn external_bundle_registration_requires_proxy_allowed_domains() {
        let mut settings = make_settings();
        settings.proxy.allowed_domains.clear();
        let plan = Arc::new(
            crate::auction::compile_auction_plan(&settings).expect("should compile auction plan"),
        );

        let error = match IntegrationRegistry::with_plan(&settings, plan) {
            Ok(_) => panic!("should reject external bundle without proxy allowlist"),
            Err(error) => error,
        };

        assert!(
            error.to_string().contains("proxy.allowed_domains"),
            "error should mention proxy.allowed_domains: {error:?}"
        );
    }
    #[test]
    fn external_bundle_handler_fetches_and_sanitizes_the_bundle() {
        futures::executor::block_on(async {
            let sha256 = "a".repeat(64);
            let mut config = base_config();
            config.external_bundle_sha256 = Some(sha256.clone());
            let integration = PrebidIntegration::new(config);
            let mut settings = make_settings();
            settings.proxy.allowed_domains = vec!["assets.example".to_string()];

            let clock = TestClock::new();
            let upstream = ScriptedHttpClient::new(&clock);
            upstream.respond_to(
                Method::GET,
                "https://assets.example/prebid/trusted-prebid.js",
                ScriptedReply::status(StatusCode::OK)
                    .header(header::CONTENT_TYPE.as_str(), "text/html")
                    .header(header::CACHE_CONTROL.as_str(), "private, max-age=0")
                    .header(header::SET_COOKIE.as_str(), "bad=1; Path=/")
                    .header("x-upstream", "leak")
                    .body("console.log('bundle');"),
            );
            let services = build_services_with_outbound_client(&upstream, &clock);
            let req = http::Request::builder()
                .method(Method::GET)
                .uri(format!(
                    "https://pub.example{PREBID_BUNDLE_ROUTE}?v={sha256}"
                ))
                .header(header::COOKIE, "ts-ec=should-not-forward")
                .header(header::ACCEPT, "*/*")
                .body(EdgeBody::empty())
                .expect("should build external bundle request");

            let response = integration
                .handle_external_bundle(&settings, &services, req)
                .await
                .expect("should proxy external bundle");

            assert_eq!(response.status(), StatusCode::OK, "should preserve status");
            assert_eq!(
                header_value_str(&response, header::CONTENT_TYPE.as_str()),
                Some(PREBID_BUNDLE_CONTENT_TYPE.to_string()),
                "should normalize JS content type"
            );
            assert_eq!(
                header_value_str(&response, header::CACHE_CONTROL.as_str()),
                Some(PREBID_BUNDLE_IMMUTABLE_CACHE_CONTROL.to_string()),
                "versioned bundle response should be immutable"
            );
            assert_eq!(
                header_value_str(&response, header::ETAG.as_str()),
                Some(format!("\"sha256:{sha256}\"")),
                "should emit configured hash ETag"
            );
            assert!(
                !response_header_is_present(&response, header::SET_COOKIE.as_str()),
                "should strip upstream Set-Cookie"
            );
            assert!(
                !response_header_is_present(&response, "x-upstream"),
                "should strip arbitrary upstream headers"
            );
            assert_eq!(
                response_body_string(response),
                "console.log('bundle');",
                "should preserve bundle bytes"
            );

            let requests = upstream.requests();
            assert_eq!(requests.len(), 1, "should make one upstream request");
            let sent = &requests[0];
            assert_eq!(
                sent.uri.to_string(),
                "https://assets.example/prebid/trusted-prebid.js",
                "should fetch the configured external bundle URL without adding EC query params"
            );
            // Neither the client's cookies nor its other headers reach the bundle host.
            sent.assert_headers(&[]);
            sent.assert_followed_transport(
                ExpectedTransport {
                    timeout: BUFFERED_TIMEOUT,
                    response_mode: ResponseMode::Buffered {
                        max_bytes: DEFAULT_BUFFERED_RESPONSE_BYTES,
                    },
                    response_decoding: ResponseDecoding::Original,
                    cache_policy: OutboundCachePolicy::PlatformDefault,
                },
                clock
                    .monotonic_clock()
                    .deadline_after(REDIRECT_CHAIN_DEADLINE),
            );
        });
    }

    #[test]
    fn routes_include_script_patterns() {
        let integration = PrebidIntegration::new(base_config());

        let routes = integration.routes();

        // Should have routes for default script patterns
        assert!(!routes.is_empty());

        let has_prebid_js_route = routes
            .iter()
            .any(|r| r.path == "/prebid.js" && r.method == Method::GET);
        assert!(has_prebid_js_route, "should register /prebid.js route");

        let has_prebid_min_js_route = routes
            .iter()
            .any(|r| r.path == "/prebid.min.js" && r.method == Method::GET);
        assert!(
            has_prebid_min_js_route,
            "should register /prebid.min.js route"
        );
        assert!(
            routes
                .iter()
                .any(|r| r.path == PREBID_BUNDLE_ROUTE && r.method == Method::GET),
            "should register the bundle route"
        );
    }

    #[test]
    fn consent_hash_format_defaults_and_validates() {
        let config: PrebidIntegrationConfig =
            serde_json::from_value(json!({})).expect("should parse default browser config");
        assert_eq!(
            serde_json::to_value(&config).expect("should serialize browser config")["consent_hash_format"],
            json!("legacy"),
            "should preserve the legacy hash format by default"
        );
        for format in [
            "legacy",
            "with-coppa",
            "with-addtl-consent",
            "with-null-hash",
        ] {
            let config: PrebidIntegrationConfig =
                serde_json::from_value(json!({"consent_hash_format": format}))
                    .expect("should parse a supported consent hash format");
            assert_eq!(
                serde_json::to_value(&config).expect("should serialize browser config")["consent_hash_format"],
                json!(format),
                "should preserve the selected format"
            );
        }
        assert!(
            serde_json::from_value::<PrebidIntegrationConfig>(
                json!({"consent_hash_format": "unknown"})
            )
            .is_err(),
            "should reject an unknown consent hash format"
        );
    }

    #[test]
    fn browser_mode_defaults_and_validates() {
        let config: PrebidIntegrationConfig =
            serde_json::from_value(json!({})).expect("should parse default browser config");
        assert_eq!(
            config.mode,
            PrebidMode::Auction,
            "should default to auction mode"
        );
        let config: PrebidIntegrationConfig = serde_json::from_value(json!({"mode": "identity"}))
            .expect("should parse identity mode");
        assert_eq!(
            config.mode,
            PrebidMode::Identity,
            "should select identity mode"
        );
        assert!(
            serde_json::from_value::<PrebidIntegrationConfig>(json!({"mode": "other"})).is_err(),
            "should reject an unknown mode"
        );
        let payload = serialize_injected_prebid_config(&InjectedPrebidClientConfig::from(&config));
        assert!(
            payload.contains(r#""mode":"identity""#),
            "should inject identity mode"
        );
    }

    #[test]
    fn head_injector_emits_config_script() {
        let integration = PrebidIntegration::new(base_config());
        let document_state = IntegrationDocumentState::default();
        let ctx = IntegrationHtmlContext {
            request_host: "pub.example",
            request_scheme: "https",
            origin_host: "origin.example",
            document_state: &document_state,
        };

        let inserts = integration.head_inserts(&ctx);
        assert_eq!(inserts.len(), 2, "should produce config and bundle inserts");

        let script = &inserts[0];
        assert!(
            script.starts_with("<script>") && script.ends_with("</script>"),
            "should be wrapped in script tags"
        );
        assert!(
            script.contains(r#""accountId":"test-account""#),
            "should include accountId from config: {}",
            script
        );
        assert!(
            script.contains(r#""timeout":1000"#),
            "should include timeout: {}",
            script
        );
        assert!(
            script.contains(r#""debug":false"#),
            "should include debug flag: {}",
            script
        );
        assert!(
            script.contains(r#""bidders":["exampleBidder"]"#),
            "should include bidders array: {}",
            script
        );
        assert!(
            !script.contains("excludedGamAdUnitPathSuffixes"),
            "should omit empty refresh-auction exclusions: {}",
            script
        );
    }

    #[test]
    fn planned_registration_injects_managed_user_ids() {
        let mut settings = make_settings();
        settings
            .integrations
            .insert_config(
                "prebid",
                &json!({
                    "enabled": true,
                    "external_bundle_url": "https://assets.example/prebid/trusted-prebid.js",
                    "managed_user_ids": [{
                        "name": "exampleId",
                        "params": {"nested": {"value": "</script>"}},
                        "storage": {"name": "example_env", "refresh_in_seconds": 3600}
                    }, {"name": "anotherId"}]
                }),
            )
            .expect("should configure prebid");
        let plan =
            crate::auction::compile_auction_plan(&settings).expect("should compile auction plan");
        let document_state = IntegrationDocumentState::default();
        let ctx = IntegrationHtmlContext {
            request_host: "pub.example",
            request_scheme: "https",
            origin_host: "origin.example",
            document_state: &document_state,
        };
        for enabled in [true, false] {
            let registration = register_for_plan(&settings, &plan.clone().with_enabled(enabled))
                .expect("should register prebid")
                .expect("should enable prebid");
            let inserts = registration.head_injectors[0].head_inserts(&ctx);
            let script = &inserts[0];
            assert!(
                script.contains(r#""managedUserIds":[{"name":"exampleId""#),
                "should inject managed IDs: {script}"
            );
            assert!(
                script.contains(r#""refreshInSeconds":3600"#),
                "should use browser storage keys: {script}"
            );
            assert!(
                script.contains(r#"{"name":"anotherId"}"#),
                "should omit unset fields: {script}"
            );
            assert!(
                !script.contains("</script>\""),
                "should escape script breakout: {script}"
            );
        }
    }

    #[test]
    fn head_injector_includes_managed_user_ids() {
        let mut config = base_config();
        config.managed_user_ids = vec![PrebidManagedUserIdConfig {
            name: "exampleId".to_string(),
            params: serde_json::Map::from_iter([
                ("pid".to_string(), json!("999")),
                ("notUse3P".to_string(), json!(true)),
            ]),
            storage: Some(PrebidManagedUserIdStorage {
                storage_type: PrebidUserIdStorageType::Html5,
                name: "example_env".to_string(),
                expires: Some(30),
                refresh_in_seconds: Some(3600),
            }),
        }];
        let integration = PrebidIntegration::new(config);
        let document_state = IntegrationDocumentState::default();
        let ctx = IntegrationHtmlContext {
            request_host: "pub.example",
            request_scheme: "https",
            origin_host: "origin.example",
            document_state: &document_state,
        };

        let inserts = integration.head_inserts(&ctx);
        let script = &inserts[0];

        assert!(
            script.contains(
                r#""managedUserIds":[{"name":"exampleId","params":{"notUse3P":true,"pid":"999"},"storage":{"type":"html5","name":"example_env","expires":30,"refreshInSeconds":3600}}]"#
            ),
            "should inject the managed User ID entry verbatim: {script}"
        );
    }

    #[test]
    fn head_injector_omits_optional_managed_user_id_fields_when_unset() {
        let mut config = base_config();
        config.managed_user_ids = vec![PrebidManagedUserIdConfig {
            name: "exampleId".to_string(),
            params: serde_json::Map::new(),
            storage: None,
        }];
        let integration = PrebidIntegration::new(config);
        let document_state = IntegrationDocumentState::default();
        let ctx = IntegrationHtmlContext {
            request_host: "pub.example",
            request_scheme: "https",
            origin_host: "origin.example",
            document_state: &document_state,
        };

        let inserts = integration.head_inserts(&ctx);
        let script = &inserts[0];

        assert!(
            script.contains(r#""managedUserIds":[{"name":"exampleId"}]"#),
            "should omit empty parameters and absent storage: {script}"
        );
    }

    #[test]
    fn head_injector_omits_managed_user_ids_when_none_configured() {
        let integration = PrebidIntegration::new(base_config());
        let document_state = IntegrationDocumentState::default();
        let ctx = IntegrationHtmlContext {
            request_host: "pub.example",
            request_scheme: "https",
            origin_host: "origin.example",
            document_state: &document_state,
        };

        let inserts = integration.head_inserts(&ctx);
        let script = &inserts[0];

        assert!(
            !script.contains("managedUserIds"),
            "should omit managed User IDs when none are configured: {script}"
        );
    }

    #[test]
    #[allow(clippy::field_reassign_with_default)]
    fn prepared_browser_injection_uses_only_plan_routes_and_browser_timeout_debug() {
        let integration = PrebidIntegration::new(base_config());
        let mut browser_config = PrebidIntegrationConfig::default();
        browser_config.account_id = Some("browser-account".to_string());
        browser_config.mode = PrebidMode::Identity;
        browser_config.timeout_ms = 1750;
        browser_config.debug = false;
        let plan = AuctionPlan::compile(AuctionPlanConfig {
            timeout_ms: 2500,
            providers: BTreeMap::from([
                (
                    ProviderId::from_str("pbs-primary").expect("should parse provider ID"),
                    ProviderConfig {
                        allow_insecure_http: false,
                        mtls: false,
                        protocol: "openrtb-2.6".to_string(),
                        profile: "prebid-server".to_string(),
                        endpoint: "https://primary.example.test/openrtb".to_string(),
                        timeout_ms: Some(3000),
                        routing: RoutingMode::Explicit,
                        notifications: NotificationConfig::default(),
                        profile_config: json!({"debug": true}),
                    },
                ),
                (
                    ProviderId::from_str("pbs-secondary").expect("should parse provider ID"),
                    ProviderConfig {
                        allow_insecure_http: false,
                        mtls: false,
                        protocol: "openrtb-2.6".to_string(),
                        profile: "prebid-server".to_string(),
                        endpoint: "https://secondary.example.test/openrtb".to_string(),
                        timeout_ms: Some(4000),
                        routing: RoutingMode::Explicit,
                        notifications: NotificationConfig::default(),
                        profile_config: json!({"debug": true}),
                    },
                ),
            ]),
            bidders: BTreeMap::from([
                (
                    BidderId::from_str("secondaryRoute").expect("should parse bidder ID"),
                    BidderRouteConfig {
                        provider: ProviderId::from_str("pbs-secondary")
                            .expect("should parse provider ID"),
                    },
                ),
                (
                    BidderId::from_str("primaryRoute").expect("should parse bidder ID"),
                    BidderRouteConfig {
                        provider: ProviderId::from_str("pbs-primary")
                            .expect("should parse provider ID"),
                    },
                ),
            ]),
            mediator: None,
            request_signing: None,
            mtls_slot: Default::default(),
        })
        .expect("should compile plan while browser integration is not part of compilation");

        let inserts = integration.head_inserts_for_plan(&browser_config, &plan);
        let script = &inserts[0];

        assert!(
            script.contains(r#""mode":"identity""#),
            "should inject planned browser mode"
        );
        assert!(script.contains(r#""timeout":1750,"debug":false"#));
        assert!(
            script.contains(r#""serverSideBidders":["primaryRoute","secondaryRoute"]"#),
            "should inject deterministic browser route codes: {script}"
        );
        assert!(!script.contains("pbs-primary"));
        assert!(!script.contains("pbs-secondary"));
        assert!(!script.contains("3000"));
        assert!(!script.contains("4000"));
        assert!(
            script.contains(r#""auctionEnabled":true"#),
            "should mark an enabled auction: {script}"
        );

        let disabled_plan = plan.clone().with_enabled(false);
        let disabled_inserts = integration.head_inserts_for_plan(&browser_config, &disabled_plan);
        assert!(
            disabled_inserts[0].contains(r#""serverSideBidders":[]"#),
            "auction kill switch should suppress browser server-side bidders: {}",
            disabled_inserts[0]
        );
        assert!(
            disabled_inserts[0].contains(r#""auctionEnabled":false"#),
            "should mark a disabled auction: {}",
            disabled_inserts[0]
        );

        // An empty `serverSideBidders` is not the signal: an enabled auction
        // whose providers have no browser routes stays on.
        let routeless_plan = AuctionPlan::compile(AuctionPlanConfig {
            timeout_ms: 2500,
            providers: BTreeMap::from([(
                ProviderId::from_str("pbs-primary").expect("should parse provider ID"),
                ProviderConfig {
                    allow_insecure_http: false,
                    mtls: false,
                    protocol: "openrtb-2.6".to_string(),
                    profile: "prebid-server".to_string(),
                    endpoint: "https://primary.example.test/openrtb".to_string(),
                    timeout_ms: Some(3000),
                    routing: RoutingMode::Explicit,
                    notifications: NotificationConfig::default(),
                    profile_config: json!({"debug": true}),
                },
            )]),
            bidders: BTreeMap::new(),
            mediator: None,
            request_signing: None,
            mtls_slot: Default::default(),
        })
        .expect("should compile an enabled plan without browser routes");
        let routeless_inserts = integration.head_inserts_for_plan(&browser_config, &routeless_plan);
        assert!(
            routeless_inserts[0].contains(r#""serverSideBidders":[]"#),
            "should inject no browser route codes: {}",
            routeless_inserts[0]
        );
        assert!(
            routeless_inserts[0].contains(r#""auctionEnabled":true"#),
            "should keep an enabled auction on without browser routes: {}",
            routeless_inserts[0]
        );
    }

    #[test]
    fn head_injector_escapes_script_breakout_in_managed_user_ids() {
        let mut config = base_config();
        config.managed_user_ids = vec![PrebidManagedUserIdConfig {
            params: serde_json::Map::from_iter([(
                "pid".to_string(),
                json!("1</script><script>alert(1)</script>"),
            )]),
            ..valid_managed_user_id()
        }];
        let integration = PrebidIntegration::new(config);
        let document_state = IntegrationDocumentState::default();
        let ctx = IntegrationHtmlContext {
            request_host: "pub.example",
            request_scheme: "https",
            origin_host: "origin.example",
            document_state: &document_state,
        };

        let inserts = integration.head_inserts(&ctx);
        let script = &inserts[0];

        assert!(
            script.contains(r#""pid":"1\u003c/script>\u003cscript>alert(1)\u003c/script>""#),
            "should retain the escaped module parameter: {script}"
        );
        assert_eq!(
            script.matches("</script>").count(),
            1,
            "should contain only the legitimate outer closing script tag"
        );
    }

    #[test]
    fn browser_only_config_defaults_are_independent_and_can_be_disabled() {
        let config = PrebidIntegrationConfig {
            enabled: false,
            ..PrebidIntegrationConfig::default()
        };

        assert!(!config.enabled);
        assert_eq!(config.timeout_ms, 1000);
        assert!(!config.debug);
    }

    #[test]
    fn head_injector_includes_excluded_gam_ad_unit_path_suffixes() {
        let mut config = base_config();
        config.excluded_gam_ad_unit_path_suffixes =
            vec!["/trackingonly".to_string(), "/measurement-only".to_string()];
        let integration = PrebidIntegration::new(config);
        let document_state = IntegrationDocumentState::default();
        let ctx = IntegrationHtmlContext {
            request_host: "pub.example",
            request_scheme: "https",
            origin_host: "origin.example",
            document_state: &document_state,
        };

        let inserts = integration.head_inserts(&ctx);
        let script = &inserts[0];
        assert!(
            script.contains(
                r#""excludedGamAdUnitPathSuffixes":["/trackingonly","/measurement-only"]"#
            ),
            "should inject refresh-auction exclusion suffixes: {}",
            script
        );
    }

    #[test]
    fn head_injector_handles_missing_account_id() {
        let mut config = base_config();
        config.account_id = None;
        let integration = PrebidIntegration::new(config);
        let document_state = IntegrationDocumentState::default();
        let ctx = IntegrationHtmlContext {
            request_host: "pub.example",
            request_scheme: "https",
            origin_host: "origin.example",
            document_state: &document_state,
        };

        let inserts = integration.head_inserts(&ctx);
        let script = &inserts[0];
        assert!(
            script.contains(r#""accountId":"""#),
            "should emit empty accountId when not configured: {}",
            script
        );
    }

    #[test]
    fn head_injector_emits_external_bundle_script_with_hash_and_integrity() {
        let sha256 = "a".repeat(64);
        let mut config = base_config();
        config.external_bundle_url =
            Some("https://assets.example/prebid/trusted-prebid.js".to_string());
        config.external_bundle_sha256 = Some(sha256.clone());
        config.external_bundle_sri = Some(test_sri("sha384", &[0; 48]));
        let integration = PrebidIntegration::new(config);
        let document_state = IntegrationDocumentState::default();
        let ctx = IntegrationHtmlContext {
            request_host: "pub.example",
            request_scheme: "https",
            origin_host: "origin.example",
            document_state: &document_state,
        };

        let inserts = integration.head_inserts(&ctx);

        assert_eq!(inserts.len(), 2, "should emit config and bundle scripts");
        assert!(
            inserts[1].contains(&format!("src=\"{PREBID_BUNDLE_ROUTE}?v={sha256}\"")),
            "bundle script should use content-addressed first-party URL: {}",
            inserts[1]
        );
        assert!(
            inserts[1].contains("integrity=\"sha384-"),
            "bundle script should include configured SRI: {}",
            inserts[1]
        );
        assert!(
            !inserts[1].contains("crossorigin"),
            "same-origin bundle script should not include crossorigin: {}",
            inserts[1]
        );
    }

    #[test]
    fn head_injector_emits_external_bundle_script_without_hash_query_when_unhashed() {
        let mut config = base_config();
        config.external_bundle_url =
            Some("https://assets.example/prebid/trusted-prebid.js".to_string());
        let integration = PrebidIntegration::new(config);
        let document_state = IntegrationDocumentState::default();
        let ctx = IntegrationHtmlContext {
            request_host: "pub.example",
            request_scheme: "https",
            origin_host: "origin.example",
            document_state: &document_state,
        };

        let inserts = integration.head_inserts(&ctx);

        assert_eq!(inserts.len(), 2, "should emit config and bundle scripts");
        assert!(
            inserts[1].contains(&format!("src=\"{PREBID_BUNDLE_ROUTE}\"")),
            "bundle script should use first-party route without hash query: {}",
            inserts[1]
        );
        assert!(
            !inserts[1].contains("?v="),
            "unhashed bundle script should not include version query: {}",
            inserts[1]
        );
    }

    #[test]
    fn head_injector_escapes_less_than_signs_in_values() {
        let mut config = base_config();
        config.account_id = Some("</script><script>alert(1)</script>".to_string());
        let integration = PrebidIntegration::new(config);
        let document_state = IntegrationDocumentState::default();
        let ctx = IntegrationHtmlContext {
            request_host: "pub.example",
            request_scheme: "https",
            origin_host: "origin.example",
            document_state: &document_state,
        };

        let inserts = integration.head_inserts(&ctx);
        let script = &inserts[0];
        assert!(
            script.contains(r#""accountId":"\u003c/script>\u003cscript>alert(1)\u003c/script>""#),
            "should escape every less-than sign inside JSON values: {}",
            script
        );
    }

    #[test]
    fn head_injector_omits_client_side_bidders_when_empty() {
        let integration = PrebidIntegration::new(base_config());
        let document_state = IntegrationDocumentState::default();
        let ctx = IntegrationHtmlContext {
            request_host: "pub.example",
            request_scheme: "https",
            origin_host: "origin.example",
            document_state: &document_state,
        };

        let inserts = integration.head_inserts(&ctx);
        let script = &inserts[0];
        assert!(
            !script.contains("clientSideBidders"),
            "should omit clientSideBidders when empty: {}",
            script
        );
    }

    #[test]
    fn head_injector_includes_client_side_bidders_when_configured() {
        let mut config = base_config();
        config.client_side_bidders = vec!["rubicon".to_string(), "magnite".to_string()];
        let integration = PrebidIntegration::new(config);
        let document_state = IntegrationDocumentState::default();
        let ctx = IntegrationHtmlContext {
            request_host: "pub.example",
            request_scheme: "https",
            origin_host: "origin.example",
            document_state: &document_state,
        };

        let inserts = integration.head_inserts(&ctx);
        let script = &inserts[0];
        assert!(
            script.contains(r#""clientSideBidders":["rubicon","magnite"]"#),
            "should include clientSideBidders array: {}",
            script
        );
    }

    #[test]
    fn to_openrtb_includes_debug_flags_when_enabled() {
        let mut config = base_config();
        config.debug = true;

        let provider = PrebidAuctionProvider::new(config);
        let auction_request = create_test_auction_request();
        let settings = make_settings();
        let request = build_test_request();
        let context = create_test_auction_context(&settings, &request);

        let openrtb = provider.to_openrtb(
            &auction_request,
            &context,
            None,
            make_request_info(&context),
        );

        assert_eq!(
            openrtb.test, None,
            "debug alone should not set top-level OpenRTB test field"
        );

        let prebid_ext = get_prebid_ext(&openrtb);
        assert_eq!(
            prebid_ext.debug,
            Some(true),
            "should include ext.prebid.debug when debug is enabled"
        );
        assert_eq!(
            prebid_ext.returnallbidstatus,
            Some(true),
            "should include ext.prebid.returnallbidstatus when debug is enabled"
        );

        let serialized = serde_json::to_value(&openrtb).expect("should serialize OpenRTB request");
        assert!(
            serialized.get("test").is_none(),
            "debug alone should not serialize top-level test"
        );
        assert_eq!(
            serialized["ext"]["prebid"]["debug"],
            json!(true),
            "should serialize ext.prebid.debug when debug is enabled"
        );
        assert_eq!(
            serialized["ext"]["prebid"]["returnallbidstatus"],
            json!(true),
            "should serialize ext.prebid.returnallbidstatus when debug is enabled"
        );
    }

    #[test]
    fn to_openrtb_sets_test_flag_when_test_mode_enabled() {
        let mut config = base_config();
        config.test_mode = true;

        let provider = PrebidAuctionProvider::new(config);
        let auction_request = create_test_auction_request();
        let settings = make_settings();
        let request = build_test_request();
        let context = create_test_auction_context(&settings, &request);

        let openrtb = provider.to_openrtb(
            &auction_request,
            &context,
            None,
            make_request_info(&context),
        );

        assert_eq!(
            openrtb.test,
            Some(1),
            "should set top-level OpenRTB test field when test_mode is enabled"
        );

        let serialized = serde_json::to_value(&openrtb).expect("should serialize OpenRTB request");
        assert_eq!(
            serialized["test"],
            json!(1),
            "should serialize top-level test as 1 when test_mode is enabled"
        );
    }

    #[test]
    fn to_openrtb_serializes_device_ip_when_present() {
        let provider = PrebidAuctionProvider::new(base_config());
        let mut auction_request = create_test_auction_request();
        auction_request.device = Some(DeviceInfo {
            user_agent: Some("test-agent".to_string()),
            ip: Some("203.0.113.42".to_string()),
            geo: None,
        });
        let settings = make_settings();
        let request = build_test_request();
        let context = create_test_auction_context(&settings, &request);

        let openrtb = provider.to_openrtb(
            &auction_request,
            &context,
            None,
            make_request_info(&context),
        );

        assert_eq!(
            openrtb
                .device
                .as_ref()
                .and_then(|device| device.ip.as_deref()),
            Some("203.0.113.42"),
            "should propagate client IP into OpenRTB device.ip"
        );

        let serialized = serde_json::to_value(&openrtb).expect("should serialize OpenRTB request");
        assert_eq!(
            serialized["device"]["ip"],
            json!("203.0.113.42"),
            "should serialize device.ip when client IP is available"
        );
    }

    #[test]
    fn to_openrtb_omits_debug_flags_when_disabled() {
        let provider = PrebidAuctionProvider::new(base_config());
        let auction_request = create_test_auction_request();
        let settings = make_settings();
        let request = build_test_request();
        let context = create_test_auction_context(&settings, &request);

        let openrtb = provider.to_openrtb(
            &auction_request,
            &context,
            None,
            make_request_info(&context),
        );

        assert_eq!(
            openrtb.test, None,
            "should omit top-level OpenRTB test field when test_mode is disabled"
        );

        let prebid_ext = get_prebid_ext(&openrtb);
        assert_eq!(
            prebid_ext.debug, None,
            "should omit ext.prebid.debug when debug is disabled"
        );
        assert_eq!(
            prebid_ext.returnallbidstatus, None,
            "should omit ext.prebid.returnallbidstatus when debug is disabled"
        );

        let serialized = serde_json::to_value(&openrtb).expect("should serialize OpenRTB request");
        assert!(
            serialized.get("test").is_none(),
            "should not serialize top-level test when test_mode is disabled"
        );

        let prebid = serialized["ext"]["prebid"]
            .as_object()
            .expect("should serialize ext.prebid object");
        assert!(
            !prebid.contains_key("debug"),
            "should not serialize ext.prebid.debug when debug is disabled"
        );
        assert!(
            !prebid.contains_key("returnallbidstatus"),
            "should not serialize ext.prebid.returnallbidstatus when debug is disabled"
        );
    }

    // ========================================================================
    // OpenRTB field enrichment tests
    // ========================================================================

    #[test]
    fn to_openrtb_sets_bidfloor_from_slot_floor_price() {
        let provider = PrebidAuctionProvider::new(base_config());
        let mut auction_request = create_test_auction_request();
        auction_request.slots[0].floor_price = Some(1.5);

        let settings = make_settings();
        let request = build_test_request();
        let context = create_test_auction_context(&settings, &request);

        let openrtb = provider.to_openrtb(
            &auction_request,
            &context,
            None,
            make_request_info(&context),
        );
        let imp = &openrtb.imp[0];

        assert_eq!(imp.bidfloor, Some(1.5), "should set bidfloor from slot");
        assert_eq!(
            imp.bidfloorcur.as_deref(),
            Some("USD"),
            "should set bidfloorcur when floor is present"
        );
    }

    #[test]
    fn to_openrtb_omits_bidfloor_when_no_floor_price() {
        let provider = PrebidAuctionProvider::new(base_config());
        let auction_request = create_test_auction_request(); // floor_price is None

        let settings = make_settings();
        let request = build_test_request();
        let context = create_test_auction_context(&settings, &request);

        let openrtb = provider.to_openrtb(
            &auction_request,
            &context,
            None,
            make_request_info(&context),
        );
        let imp = &openrtb.imp[0];

        assert_eq!(imp.bidfloor, None, "should omit bidfloor when not set");
        assert_eq!(
            imp.bidfloorcur, None,
            "should omit bidfloorcur when floor not set"
        );
    }

    #[test]
    fn to_openrtb_sets_secure_and_tagid() {
        let provider = PrebidAuctionProvider::new(base_config());
        let auction_request = create_test_auction_request();

        let settings = make_settings();
        let request = build_test_request();
        let context = create_test_auction_context(&settings, &request);

        let openrtb = provider.to_openrtb(
            &auction_request,
            &context,
            None,
            make_request_info(&context),
        );
        let imp = &openrtb.imp[0];

        assert_eq!(imp.secure, Some(1), "should require HTTPS creatives");
        assert_eq!(
            imp.other.get("tagid").and_then(Json::as_str),
            Some("slot-1"),
            "should set tagid from slot id"
        );
    }

    #[test]
    fn to_openrtb_includes_consent_and_gdpr_flag_from_geo() {
        let provider = PrebidAuctionProvider::new(base_config());
        let mut auction_request = create_test_auction_request();
        auction_request.user.consent = Some(ConsentContext {
            raw_tc_string: Some("BOtest-consent-string".to_string()),
            gdpr_applies: true,
            ..Default::default()
        });
        // Set device with EU geo so GDPR applies from geo check
        auction_request.device = Some(DeviceInfo {
            user_agent: Some("TestAgent".to_string()),
            ip: None,
            geo: Some(GeoInfo {
                city: Some("Berlin".to_string()),
                country: "DE".to_string(),
                continent: Some("EU".to_string()),
                coordinates: Some(crate::platform::GeoCoordinates {
                    latitude: 52.52,
                    longitude: 13.405,
                }),
                metro_code: Some(0),
                region: None,
                asn: None,
            }),
        });

        let settings = make_settings();
        let request = build_test_request();
        let context = create_test_auction_context(&settings, &request);

        let openrtb = provider.to_openrtb(
            &auction_request,
            &context,
            None,
            make_request_info(&context),
        );

        assert_eq!(
            openrtb.user.as_ref().and_then(|u| u.consent.as_deref()),
            Some("BOtest-consent-string"),
            "should forward consent string to user.consent"
        );
        assert_eq!(
            openrtb.regs.as_ref().and_then(|r| r.gdpr),
            Some(1),
            "should set regs.gdpr=true for EU country"
        );
    }

    #[test]
    fn to_openrtb_includes_policy_default_consent_when_cookies_only_has_no_cookie_to_forward() {
        let mut config = base_config();
        config.consent_forwarding = ConsentForwardingMode::CookiesOnly;
        let provider = PrebidAuctionProvider::new(config);
        let mut auction_request = create_test_auction_request();
        auction_request.user.consent = Some(ConsentContext {
            raw_tc_string: Some("BOpolicy-consent-string".to_string()),
            raw_us_privacy: Some("1YNN".to_string()),
            gdpr_applies: true,
            source: ConsentSource::PolicyDefault,
            ..Default::default()
        });

        let settings = make_settings();
        let request = build_test_request();
        assert!(
            !request.headers().contains_key(header::COOKIE),
            "test request should not carry a consent cookie to forward"
        );
        let context = create_test_auction_context(&settings, &request);

        let openrtb = provider.to_openrtb(
            &auction_request,
            &context,
            None,
            make_request_info(&context),
        );

        assert_eq!(
            openrtb.user.as_ref().and_then(|u| u.consent.as_deref()),
            Some("BOpolicy-consent-string"),
            "cookies_only should carry policy-sourced consent in the body"
        );
        let regs = openrtb.regs.as_ref().expect("should include consent regs");
        assert_eq!(regs.gdpr, Some(1), "should carry GDPR applicability");
        assert_eq!(
            regs.us_privacy.as_deref(),
            Some("1YNN"),
            "should carry policy-sourced consent strings"
        );
    }

    #[test]
    fn to_openrtb_sets_gdpr_true_for_non_eu_country_with_consent() {
        // When geo says non-GDPR but a consent string is present, the consent
        // string is the stronger signal (VPN / carrier IP / geo-DB drift can
        // cause false negatives).
        let provider = PrebidAuctionProvider::new(base_config());
        let mut auction_request = create_test_auction_request();
        auction_request.user.consent = Some(ConsentContext {
            raw_tc_string: Some("BOtest-consent-string".to_string()),
            gdpr_applies: true,
            ..Default::default()
        });
        // US geo — but consent string overrides
        auction_request.device = Some(DeviceInfo {
            user_agent: Some("TestAgent".to_string()),
            ip: None,
            geo: Some(GeoInfo {
                city: Some("New York".to_string()),
                country: "US".to_string(),
                continent: Some("NA".to_string()),
                coordinates: Some(crate::platform::GeoCoordinates {
                    latitude: 40.7128,
                    longitude: -74.006,
                }),
                metro_code: Some(501),
                region: Some("NY".to_string()),
                asn: None,
            }),
        });

        let settings = make_settings();
        let request = build_test_request();
        let context = create_test_auction_context(&settings, &request);

        let openrtb = provider.to_openrtb(
            &auction_request,
            &context,
            None,
            make_request_info(&context),
        );

        assert_eq!(
            openrtb.regs.as_ref().and_then(|r| r.gdpr),
            Some(1),
            "should set regs.gdpr=true when consent string present, even for non-EU geo"
        );
    }

    #[test]
    fn to_openrtb_omits_regs_for_non_eu_country_without_consent() {
        let provider = PrebidAuctionProvider::new(base_config());
        let mut auction_request = create_test_auction_request();
        auction_request.user.consent = None;
        // US geo, no consent string — no consent data to forward
        auction_request.device = Some(DeviceInfo {
            user_agent: Some("TestAgent".to_string()),
            ip: None,
            geo: Some(GeoInfo {
                city: Some("New York".to_string()),
                country: "US".to_string(),
                continent: Some("NA".to_string()),
                coordinates: Some(crate::platform::GeoCoordinates {
                    latitude: 40.7128,
                    longitude: -74.006,
                }),
                metro_code: Some(501),
                region: Some("NY".to_string()),
                asn: None,
            }),
        });

        let settings = make_settings();
        let request = build_test_request();
        let context = create_test_auction_context(&settings, &request);

        let openrtb = provider.to_openrtb(
            &auction_request,
            &context,
            None,
            make_request_info(&context),
        );

        assert!(
            openrtb.regs.is_none(),
            "should omit regs when no consent context is present"
        );
    }

    #[test]
    fn to_openrtb_falls_back_to_consent_when_no_geo() {
        let provider = PrebidAuctionProvider::new(base_config());
        let mut auction_request = create_test_auction_request();
        auction_request.user.consent = Some(ConsentContext {
            raw_tc_string: Some("BOtest-consent-string".to_string()),
            gdpr_applies: true,
            ..Default::default()
        });
        // No device/geo

        let settings = make_settings();
        let request = build_test_request();
        let context = create_test_auction_context(&settings, &request);

        let openrtb = provider.to_openrtb(
            &auction_request,
            &context,
            None,
            make_request_info(&context),
        );

        assert_eq!(
            openrtb.regs.as_ref().and_then(|r| r.gdpr),
            Some(1),
            "should conservatively assume GDPR when geo is absent but consent exists"
        );
    }

    #[test]
    fn to_openrtb_omits_regs_when_no_consent_or_gpc() {
        let provider = PrebidAuctionProvider::new(base_config());
        let auction_request = create_test_auction_request(); // consent=None, no geo

        let settings = make_settings();
        let request = build_test_request();
        let context = create_test_auction_context(&settings, &request);

        let openrtb = provider.to_openrtb(
            &auction_request,
            &context,
            None,
            make_request_info(&context),
        );

        assert!(openrtb.regs.is_none(), "should omit regs entirely");
    }

    #[test]
    fn to_openrtb_sets_gpc_us_privacy() {
        let provider = PrebidAuctionProvider::new(base_config());
        let mut auction_request = create_test_auction_request();
        // GPC signal is carried via ConsentContext, populated by the
        // consent extraction pipeline from the Sec-GPC header.
        auction_request.user.consent = Some(ConsentContext {
            gpc: true,
            raw_us_privacy: Some(GPC_US_PRIVACY.to_string()),
            ..Default::default()
        });

        let settings = make_settings();
        let request = build_test_request();
        let context = create_test_auction_context(&settings, &request);

        let openrtb = provider.to_openrtb(
            &auction_request,
            &context,
            None,
            make_request_info(&context),
        );
        let regs = openrtb.regs.as_ref().expect("should have regs");

        assert_eq!(
            regs.us_privacy.as_deref(),
            Some(GPC_US_PRIVACY),
            "should set us_privacy from GPC consent signal"
        );
    }

    // ========================================================================
    // build_regs unit tests
    // ========================================================================

    #[test]
    fn build_regs_returns_none_when_no_consent_context() {
        let result = PrebidAuctionProvider::build_regs(None);
        assert!(
            result.is_none(),
            "should return None when consent context is absent"
        );
    }

    #[test]
    fn build_regs_returns_none_when_consent_context_is_empty() {
        let ctx = ConsentContext::default();
        let result = PrebidAuctionProvider::build_regs(Some(&ctx));
        assert!(
            result.is_none(),
            "should return None when consent context has no actionable data"
        );
    }

    #[test]
    fn build_regs_populates_gpp_and_section_ids() {
        let ctx = ConsentContext {
            raw_gpp_string: Some("DBACNYA~CPXxRfA".to_string()),
            gpp_section_ids: Some(vec![2, 6]),
            ..Default::default()
        };

        let regs = PrebidAuctionProvider::build_regs(Some(&ctx))
            .expect("should produce regs for GPP data");

        assert_eq!(
            regs.gpp.as_deref(),
            Some("DBACNYA~CPXxRfA"),
            "should set top-level regs.gpp"
        );
        assert_eq!(
            regs.gpp_sid,
            Some(vec![2i32, 6i32]),
            "should convert gpp_sid u16 to i32"
        );

        // Verify dual-placement in ext
        let ext = regs
            .ext
            .as_ref()
            .expect("should have ext for dual-placement");
        assert_eq!(
            ext.other.get("gpp").and_then(|v| v.as_str()),
            Some("DBACNYA~CPXxRfA"),
            "should mirror gpp in regs.ext"
        );
        assert_eq!(
            ext.other.get("gpp_sid"),
            Some(&serde_json::json!([2, 6])),
            "should mirror gpp_sid in regs.ext"
        );
    }

    #[test]
    fn build_regs_forwards_applicable_us_section_without_gdpr_true() {
        let gpp_string = crate::consent::gpp::tests::gpp_with_sections(&[
            (2, "CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
            (7, "BVQqAAAAAgA.QA"),
        ]);
        let mut ctx =
            crate::consent::build_context_from_signals(&crate::consent::RawConsentSignals {
                raw_gpp_string: Some(gpp_string.clone()),
                raw_gpp_sid: Some("7".to_owned()),
                ..Default::default()
            });
        ctx.jurisdiction = crate::consent::jurisdiction::Jurisdiction::UsState("CA".to_owned());

        let regs = PrebidAuctionProvider::build_regs(Some(&ctx))
            .expect("should produce regs for US GPP context");

        assert_eq!(
            regs.gdpr,
            Some(0),
            "US request with __gpp_sid=7 should emit gdpr=false, not gdpr=true"
        );
        assert_eq!(regs.gpp.as_deref(), Some(gpp_string.as_str()));
        assert_eq!(
            regs.gpp_sid,
            Some(vec![7i32]),
            "should forward applicable [7]"
        );

        let ext = regs
            .ext
            .as_ref()
            .expect("should mirror fields into regs.ext");
        assert_eq!(ext.other.get("gdpr"), Some(&serde_json::json!(0)));
        assert_eq!(ext.other.get("gpp_sid"), Some(&serde_json::json!([7])));
    }

    #[test]
    fn build_regs_forwards_not_applicable_gpp_sid_sentinel() {
        let ctx = ConsentContext {
            raw_gpp_string: Some("DBACNYA~CPXxRfA".to_string()),
            applicable_sections: Some(vec![-1]),
            gpp_section_ids: Some(vec![-1]),
            jurisdiction: crate::consent::jurisdiction::Jurisdiction::NonRegulated,
            ..Default::default()
        };

        let regs = PrebidAuctionProvider::build_regs(Some(&ctx))
            .expect("should produce regs for GPP [-1] sentinel");

        assert_eq!(regs.gdpr, Some(0));
        assert_eq!(
            regs.gpp_sid,
            Some(vec![-1i32]),
            "should forward -1 in top-level regs.gpp_sid"
        );
        let ext = regs
            .ext
            .as_ref()
            .expect("should mirror fields into regs.ext");
        assert_eq!(
            ext.other.get("gpp_sid"),
            Some(&serde_json::json!([-1])),
            "should mirror -1 in regs.ext.gpp_sid"
        );
    }

    #[test]
    fn build_regs_omits_gpp_fields_when_gdpr_applies_but_gpp_sid_excludes_tcf() {
        // PBS-Go treats a non-empty regs.gpp_sid without section 2 as "GDPR
        // does not apply" and ignores regs.gdpr = 1, which would disable its
        // per-vendor TCF enforcement. Omit both GPP fields in that case.
        for (sids, jurisdiction, gdpr_applies) in [
            (
                vec![-1],
                crate::consent::jurisdiction::Jurisdiction::Gdpr,
                true,
            ),
            (
                vec![7],
                crate::consent::jurisdiction::Jurisdiction::Gdpr,
                true,
            ),
            (
                vec![0],
                crate::consent::jurisdiction::Jurisdiction::Gdpr,
                true,
            ),
            (
                vec![7],
                crate::consent::jurisdiction::Jurisdiction::Gdpr,
                false,
            ),
            (
                vec![7],
                crate::consent::jurisdiction::Jurisdiction::Unknown,
                true,
            ),
            (
                vec![-1],
                crate::consent::jurisdiction::Jurisdiction::NonRegulated,
                true,
            ),
        ] {
            let ctx = ConsentContext {
                raw_tc_string: gdpr_applies.then(|| "CPXxRfA".to_string()),
                raw_gpp_string: Some("DBACNYA~CPXxRfA".to_string()),
                gpp_section_ids: Some(sids.clone()),
                gdpr_applies,
                jurisdiction: jurisdiction.clone(),
                ..Default::default()
            };

            let regs = PrebidAuctionProvider::build_regs(Some(&ctx))
                .expect("should produce regs for GDPR context");

            assert_eq!(
                regs.gdpr,
                Some(1),
                "should keep gdpr=1 for {sids:?} {jurisdiction:?}"
            );
            assert!(
                regs.gpp.is_none(),
                "should omit regs.gpp for {sids:?} {jurisdiction:?}"
            );
            assert!(
                regs.gpp_sid.is_none(),
                "should omit regs.gpp_sid for {sids:?} {jurisdiction:?}"
            );
            let ext = regs
                .ext
                .as_ref()
                .expect("should mirror fields into regs.ext");
            assert_eq!(ext.other.get("gdpr"), Some(&serde_json::json!(1)));
            assert!(
                ext.other.get("gpp").is_none() && ext.other.get("gpp_sid").is_none(),
                "should omit regs.ext GPP fields for {sids:?} {jurisdiction:?}"
            );
        }

        // US-state requests with a standalone TC cookie (CMPs using TCF in the
        // US) keep the CMP-declared US section so PBS applies US rules.
        for sids in [vec![7], vec![-1]] {
            let us_tcf = ConsentContext {
                raw_tc_string: Some("CPXxRfA".to_string()),
                raw_gpp_string: Some("DBACNYA~CPXxRfA".to_string()),
                gpp_section_ids: Some(sids.clone()),
                gdpr_applies: true,
                jurisdiction: crate::consent::jurisdiction::Jurisdiction::UsState("CA".to_owned()),
                ..Default::default()
            };
            let regs = PrebidAuctionProvider::build_regs(Some(&us_tcf))
                .expect("should produce regs for US TCF context");
            assert_eq!(regs.gdpr, Some(1));
            assert_eq!(
                regs.gpp.as_deref(),
                Some("DBACNYA~CPXxRfA"),
                "US-state request should keep regs.gpp for {sids:?}"
            );
            assert_eq!(
                regs.gpp_sid.as_ref(),
                Some(&sids),
                "US-state request should keep regs.gpp_sid for {sids:?}"
            );
        }

        let tcf_applicable = ConsentContext {
            raw_tc_string: Some("CPXxRfA".to_string()),
            raw_gpp_string: Some("DBACNYA~CPXxRfA".to_string()),
            gpp_section_ids: Some(vec![2, 7]),
            gdpr_applies: true,
            jurisdiction: crate::consent::jurisdiction::Jurisdiction::Gdpr,
            ..Default::default()
        };
        let regs = PrebidAuctionProvider::build_regs(Some(&tcf_applicable))
            .expect("should produce regs for TCF-applicable GPP");
        assert_eq!(regs.gpp.as_deref(), Some("DBACNYA~CPXxRfA"));
        assert_eq!(
            regs.gpp_sid,
            Some(vec![2, 7]),
            "should forward gpp_sid that includes section 2"
        );
    }

    #[test]
    fn build_regs_sets_gdpr_true_from_jurisdiction() {
        // EU user with GPC but no TCF string — GDPR should still be flagged
        // based on jurisdiction alone.
        let ctx = ConsentContext {
            gpc: true,
            raw_us_privacy: Some("1YYN".to_string()),
            jurisdiction: crate::consent::jurisdiction::Jurisdiction::Gdpr,
            ..Default::default()
        };

        let regs = PrebidAuctionProvider::build_regs(Some(&ctx))
            .expect("should produce regs for GDPR jurisdiction");

        assert_eq!(
            regs.gdpr,
            Some(1),
            "should set gdpr=true from GDPR jurisdiction even without TCF string"
        );
    }

    #[test]
    fn build_regs_omits_gdpr_for_unknown_jurisdiction_without_tcf() {
        // GPC-only request with no geo — jurisdiction is Unknown, no TCF
        // signal. GDPR field should be None (omitted) rather than false.
        let ctx = ConsentContext {
            gpc: true,
            raw_us_privacy: Some("1YYN".to_string()),
            jurisdiction: crate::consent::jurisdiction::Jurisdiction::Unknown,
            ..Default::default()
        };

        let regs = PrebidAuctionProvider::build_regs(Some(&ctx))
            .expect("should produce regs for GPC signal");

        assert!(
            regs.gdpr.is_none(),
            "should omit gdpr when jurisdiction is unknown and no TCF signal exists"
        );
    }

    #[test]
    fn build_regs_sets_gdpr_false_for_non_regulated_jurisdiction() {
        // Non-EU, non-US-state user with a US privacy string.
        let ctx = ConsentContext {
            raw_us_privacy: Some("1NNN".to_string()),
            jurisdiction: crate::consent::jurisdiction::Jurisdiction::NonRegulated,
            ..Default::default()
        };

        let regs = PrebidAuctionProvider::build_regs(Some(&ctx))
            .expect("should produce regs for us_privacy");

        assert_eq!(
            regs.gdpr,
            Some(0),
            "should set gdpr=false for non-regulated jurisdiction"
        );
    }

    #[test]
    fn build_regs_dual_placement_mirrors_all_fields() {
        let ctx = ConsentContext {
            gdpr_applies: true,
            raw_us_privacy: Some("1YNN".to_string()),
            raw_gpp_string: Some("DBACNYA~CPXxRfA".to_string()),
            gpp_section_ids: Some(vec![2, 7]),
            jurisdiction: crate::consent::jurisdiction::Jurisdiction::Gdpr,
            ..Default::default()
        };

        let regs = PrebidAuctionProvider::build_regs(Some(&ctx))
            .expect("should produce regs with full consent data");

        let ext = regs
            .ext
            .as_ref()
            .expect("should have ext for dual-placement");

        // Top-level uses bool (OpenRTB proto); ext uses integer (Prebid convention).
        // Both serialize to the same JSON value (1).
        assert_eq!(regs.gdpr, Some(1), "top-level gdpr should be true");
        assert_eq!(
            ext.other.get("gdpr").and_then(serde_json::Value::as_u64),
            Some(1),
            "ext.gdpr should be 1 (mirroring top-level)"
        );

        assert_eq!(regs.us_privacy.as_deref(), Some("1YNN"));
        assert_eq!(
            ext.other.get("us_privacy").and_then(|v| v.as_str()),
            Some("1YNN"),
            "ext.us_privacy should mirror top-level"
        );

        assert_eq!(regs.gpp.as_deref(), Some("DBACNYA~CPXxRfA"));
        assert_eq!(
            ext.other.get("gpp").and_then(|v| v.as_str()),
            Some("DBACNYA~CPXxRfA"),
            "ext.gpp should mirror top-level"
        );

        assert_eq!(regs.gpp_sid, Some(vec![2i32, 7i32]));
        assert_eq!(
            ext.other.get("gpp_sid"),
            Some(&serde_json::json!([2, 7])),
            "ext.gpp_sid should mirror top-level"
        );
    }

    #[test]
    fn build_regs_ext_omitted_when_all_fields_none() {
        // gdpr_applies=true but no strings — only gdpr flag is set.
        // RegsExt should serialize to an object with only gdpr, which is
        // non-empty, so ext should still be present.
        let ctx = ConsentContext {
            gdpr_applies: true,
            ..Default::default()
        };

        let regs = PrebidAuctionProvider::build_regs(Some(&ctx))
            .expect("should produce regs for gdpr_applies");

        assert_eq!(regs.gdpr, Some(1));
        // ext should exist because RegsExt has gdpr=Some(1)
        let ext = regs.ext.as_ref().expect("should have ext when gdpr is set");
        assert_eq!(
            ext.other.get("gdpr").and_then(serde_json::Value::as_u64),
            Some(1)
        );
    }

    #[test]
    fn to_openrtb_sets_dnt_from_header() {
        let provider = PrebidAuctionProvider::new(base_config());
        let mut auction_request = create_test_auction_request();
        auction_request.device = Some(DeviceInfo {
            user_agent: Some("TestAgent".to_string()),
            ip: None,
            geo: None,
        });

        let settings = make_settings();
        let mut request = build_test_request();
        request
            .headers_mut()
            .insert("DNT", http::header::HeaderValue::from_static("1"));
        let context = create_test_auction_context(&settings, &request);

        let openrtb = provider.to_openrtb(
            &auction_request,
            &context,
            None,
            make_request_info(&context),
        );
        let device = openrtb.device.as_ref().expect("should have device");

        assert_eq!(device.dnt, Some(1), "should set dnt from DNT header");
    }

    #[test]
    fn to_openrtb_sets_language_from_accept_language() {
        let provider = PrebidAuctionProvider::new(base_config());
        let mut auction_request = create_test_auction_request();
        auction_request.device = Some(DeviceInfo {
            user_agent: Some("TestAgent".to_string()),
            ip: None,
            geo: None,
        });

        let settings = make_settings();
        let mut request = build_test_request();
        request.headers_mut().insert(
            "Accept-Language",
            http::header::HeaderValue::from_static("en-US,en;q=0.9,fr;q=0.8"),
        );
        let context = create_test_auction_context(&settings, &request);

        let openrtb = provider.to_openrtb(
            &auction_request,
            &context,
            None,
            make_request_info(&context),
        );
        let device = openrtb.device.as_ref().expect("should have device");

        assert_eq!(
            device.language.as_ref().map(String::as_str),
            Some("en"),
            "should extract primary ISO-639 language tag (stripped of locale subtag)"
        );
    }

    #[test]
    fn to_openrtb_omits_language_for_empty_accept_language() {
        let provider = PrebidAuctionProvider::new(base_config());
        let mut auction_request = create_test_auction_request();
        auction_request.device = Some(DeviceInfo {
            user_agent: Some("TestAgent".to_string()),
            ip: None,
            geo: None,
        });

        let settings = make_settings();
        let mut request = build_test_request();
        request.headers_mut().insert(
            "Accept-Language",
            http::header::HeaderValue::from_static(""),
        );
        let context = create_test_auction_context(&settings, &request);

        let openrtb = provider.to_openrtb(
            &auction_request,
            &context,
            None,
            make_request_info(&context),
        );
        let device = openrtb.device.as_ref().expect("should have device");

        assert!(
            device.language.is_missing(),
            "empty Accept-Language header should not produce Some(\"\")"
        );
    }

    #[test]
    fn to_openrtb_drops_imp_with_no_valid_banner_formats() {
        let provider = PrebidAuctionProvider::new(base_config());
        let mut auction_request = create_test_auction_request();
        // Set dimensions that overflow i32 — they will be filtered out,
        // leaving an empty format list.
        auction_request.slots = vec![AdSlot {
            id: "oversized-slot".to_string(),
            formats: vec![AdFormat {
                media_type: MediaType::Banner,
                width: i32::MAX as u32 + 1,
                height: 250,
            }],
            floor_price: None,
            targeting: HashMap::new(),
            bidders: HashMap::new(),
        }];

        let settings = make_settings();
        let request = build_test_request();
        let context = create_test_auction_context(&settings, &request);

        let openrtb = provider.to_openrtb(
            &auction_request,
            &context,
            None,
            make_request_info(&context),
        );

        assert!(
            openrtb.imp.is_empty(),
            "imp with no valid banner formats should be dropped entirely"
        );
    }

    #[test]
    fn to_openrtb_sets_geo_lat_lon_metro() {
        let provider = PrebidAuctionProvider::new(base_config());
        let mut auction_request = create_test_auction_request();
        auction_request.device = Some(DeviceInfo {
            user_agent: Some("TestAgent".to_string()),
            ip: Some("1.2.3.4".to_string()),
            geo: Some(GeoInfo {
                city: Some("New York".to_string()),
                country: "US".to_string(),
                continent: Some("NA".to_string()),
                coordinates: Some(crate::platform::GeoCoordinates {
                    latitude: 40.7128,
                    longitude: -74.006,
                }),
                metro_code: Some(501),
                region: Some("NY".to_string()),
                asn: None,
            }),
        });

        let settings = make_settings();
        let request = build_test_request();
        let context = create_test_auction_context(&settings, &request);

        let openrtb = provider.to_openrtb(
            &auction_request,
            &context,
            None,
            make_request_info(&context),
        );
        let geo = openrtb
            .device
            .as_ref()
            .and_then(|d| d.geo.as_ref())
            .expect("should have geo");

        assert_eq!(geo.lat, Some(40.7128), "should set latitude");
        assert_eq!(geo.lon, Some(-74.006), "should set longitude");
        assert_eq!(
            geo.other.get("metro").and_then(Json::as_str),
            Some("501"),
            "should set metro (DMA code)"
        );
        assert_eq!(
            geo.country.as_deref(),
            Some("US"),
            "should export the supplied US country to Prebid"
        );
        assert_eq!(
            geo.other.get("city").and_then(Json::as_str),
            Some("New York"),
            "should export the supplied New York city to Prebid"
        );
        assert_eq!(
            geo.other.get("region").and_then(Json::as_str),
            Some("NY"),
            "should export the supplied NY region to Prebid"
        );
    }

    #[test]
    fn to_openrtb_partial_geo_omits_missing_detail_and_preserves_supplied_zero() {
        let provider = PrebidAuctionProvider::new(base_config());
        let settings = make_settings();
        let request = build_test_request();
        let context = create_test_auction_context(&settings, &request);
        for coordinates in [
            None,
            Some(crate::platform::GeoCoordinates {
                latitude: 0.0,
                longitude: 0.0,
            }),
        ] {
            let mut auction_request = create_test_auction_request();
            let mut geo = GeoInfo::country_region("US", Some("CA".to_owned()));
            geo.coordinates = coordinates;
            auction_request.device = Some(DeviceInfo {
                user_agent: None,
                ip: None,
                geo: Some(geo),
            });
            let openrtb = provider.to_openrtb(
                &auction_request,
                &context,
                None,
                make_request_info(&context),
            );
            let serialized = serde_json::to_value(openrtb).expect("should serialize request");
            let geo = &serialized["device"]["geo"];
            let mut expected = serde_json::json!({"country": "US", "region": "CA", "type": 2});
            if coordinates.is_some() {
                expected["lat"] = serde_json::json!(0.0);
                expected["lon"] = serde_json::json!(0.0);
            }
            assert_eq!(
                *geo, expected,
                "should export only supplied US/CA Geo detail to Prebid with coordinates {coordinates:?}"
            );
        }
    }

    #[test]
    fn to_openrtb_sets_tmax_and_cur() {
        let provider = PrebidAuctionProvider::new(base_config());
        let auction_request = create_test_auction_request();

        let settings = make_settings();
        let request = build_test_request();
        let context = create_test_auction_context(&settings, &request);

        let openrtb = provider.to_openrtb(
            &auction_request,
            &context,
            None,
            make_request_info(&context),
        );

        assert_eq!(
            openrtb.tmax,
            Some(1000),
            "should set tmax from the effective auction context timeout"
        );
        assert_eq!(
            openrtb.cur,
            vec!["USD".to_string()],
            "should set cur to USD"
        );
    }

    #[test]
    fn auction_endpoint_url_appends_path_to_base_origin() {
        let provider = PrebidAuctionProvider::new(base_config());
        assert_eq!(
            provider.auction_endpoint_url(),
            "https://prebid.example/openrtb2/auction",
            "should append /openrtb2/auction to a base origin"
        );
    }

    #[test]
    fn auction_endpoint_url_does_not_double_append_full_endpoint() {
        let mut config = base_config();
        config.server_url = "https://prebid.example/openrtb2/auction".to_string();
        let provider = PrebidAuctionProvider::new(config);
        assert_eq!(
            provider.auction_endpoint_url(),
            "https://prebid.example/openrtb2/auction",
            "should use a full endpoint URL as-is"
        );

        let mut config = base_config();
        config.server_url = "https://prebid.example/openrtb2/auction/".to_string();
        let provider = PrebidAuctionProvider::new(config);
        assert_eq!(
            provider.auction_endpoint_url(),
            "https://prebid.example/openrtb2/auction",
            "should normalize a trailing slash on a full endpoint URL"
        );
    }

    #[test]
    fn to_openrtb_tmax_uses_effective_context_timeout_not_provider_config() {
        // Provider config says 1000ms but the auction budget is only 500ms —
        // PBS must be told the tighter effective deadline, otherwise the edge
        // gives up before PBS responds.
        let config = base_config();
        assert_eq!(config.timeout_ms, 1000, "should start from 1000ms config");
        let provider = PrebidAuctionProvider::new(config);
        let auction_request = create_test_auction_request();

        let settings = make_settings();
        let request = build_test_request();
        let context = shared_test_auction_context(&settings, &request, 500);

        let openrtb = provider.to_openrtb(
            &auction_request,
            &context,
            None,
            make_request_info(&context),
        );

        assert_eq!(
            openrtb.tmax,
            Some(500),
            "should set tmax from the effective auction context timeout, not provider config"
        );
    }

    #[test]
    fn to_openrtb_omits_tmax_when_timeout_exceeds_i32_max() {
        let provider = PrebidAuctionProvider::new(base_config());
        let auction_request = create_test_auction_request();

        let settings = make_settings();
        let request = build_test_request();
        let context = shared_test_auction_context(&settings, &request, i32::MAX as u32 + 1);

        let openrtb = provider.to_openrtb(
            &auction_request,
            &context,
            None,
            make_request_info(&context),
        );

        assert_eq!(
            openrtb.tmax, None,
            "should omit tmax when timeout_ms exceeds i32::MAX"
        );
    }

    #[test]
    fn to_openrtb_drops_banner_format_with_out_of_range_dimensions() {
        let provider = PrebidAuctionProvider::new(base_config());
        let mut auction_request = create_test_auction_request();
        auction_request.slots[0].formats.push(AdFormat {
            media_type: MediaType::Banner,
            width: i32::MAX as u32 + 1,
            height: 250,
        });

        let settings = make_settings();
        let request = build_test_request();
        let context = create_test_auction_context(&settings, &request);

        let openrtb = provider.to_openrtb(
            &auction_request,
            &context,
            None,
            make_request_info(&context),
        );
        let formats = &openrtb.imp[0]
            .banner
            .as_ref()
            .expect("should have banner")
            .format;

        assert_eq!(
            formats.len(),
            1,
            "should keep only valid banner formats when one is out of range"
        );
        assert_eq!(formats[0].w, 300, "should preserve valid width");
        assert_eq!(formats[0].h, 250, "should preserve valid height");
    }

    #[test]
    fn to_openrtb_drops_imp_when_all_banner_formats_exceed_i32_max() {
        // The build-time bound: every banner format's u32 dimensions pass through
        // `to_openrtb_i32`, which omits any value above i32::MAX. When a slot's
        // only format is out of range (here u32::MAX), no valid formats remain, so
        // the whole imp must be dropped rather than emitted with an empty format
        // list — a sizeless imp is unbiddable and would only waste an SSP call.
        let provider = PrebidAuctionProvider::new(base_config());
        let mut auction_request = create_test_auction_request();
        auction_request.slots[0].formats = vec![AdFormat {
            media_type: MediaType::Banner,
            width: u32::MAX,
            height: u32::MAX,
        }];

        let settings = make_settings();
        let request = build_test_request();
        let context = create_test_auction_context(&settings, &request);

        let openrtb = provider.to_openrtb(
            &auction_request,
            &context,
            None,
            make_request_info(&context),
        );

        assert!(
            openrtb.imp.is_empty(),
            "should drop the imp entirely when every banner format exceeds i32::MAX"
        );
    }

    #[test]
    fn to_openrtb_sets_site_ref_from_referer_header() {
        let provider = PrebidAuctionProvider::new(base_config());
        let auction_request = create_test_auction_request();

        let settings = make_settings();
        let mut request = build_test_request();
        request.headers_mut().insert(
            "Referer",
            http::header::HeaderValue::from_static("https://google.com/search?q=test"),
        );
        let context = create_test_auction_context(&settings, &request);

        let openrtb = provider.to_openrtb(
            &auction_request,
            &context,
            None,
            make_request_info(&context),
        );
        let site = openrtb.site.as_ref().expect("should have site");

        assert_eq!(
            site.other.get("ref").and_then(Json::as_str),
            Some("https://google.com/search?q=test"),
            "should set site.ref from Referer header"
        );
    }

    #[test]
    fn to_openrtb_sets_site_publisher() {
        let provider = PrebidAuctionProvider::new(base_config());
        let auction_request = create_test_auction_request();

        let settings = make_settings();
        let request = build_test_request();
        let context = create_test_auction_context(&settings, &request);

        let openrtb = provider.to_openrtb(
            &auction_request,
            &context,
            None,
            make_request_info(&context),
        );
        let publisher = openrtb
            .site
            .as_ref()
            .and_then(|s| s.publisher.as_ref())
            .expect("should have site.publisher");

        assert_eq!(
            publisher.domain.as_deref(),
            Some("pub.example"),
            "should set publisher domain"
        );
    }

    #[test]
    fn to_openrtb_includes_eids_from_auction_request() {
        let provider = PrebidAuctionProvider::new(base_config());
        let mut auction_request = create_test_auction_request();
        auction_request.user.eids = Some(vec![
            crate::openrtb::Eid::new(
                "liveramp.com".to_owned(),
                vec![crate::openrtb::Uid {
                    id: "LR_xyz".to_owned(),
                    atype: Some(3),
                    ext: None,
                }],
            ),
            crate::openrtb::Eid::new(
                "id5-sync.com".to_owned(),
                vec![crate::openrtb::Uid {
                    id: "ID5_abc".to_owned(),
                    atype: Some(1),
                    ext: None,
                }],
            ),
            crate::openrtb::Eid::new(
                "google.com".to_owned(),
                vec![crate::openrtb::Uid {
                    id: "pair-id".to_owned(),
                    atype: Some(571187),
                    ext: None,
                }],
            ),
        ]);

        let settings = make_settings();
        let request = build_test_request();
        let context = create_test_auction_context(&settings, &request);

        let openrtb = provider.to_openrtb(
            &auction_request,
            &context,
            None,
            make_request_info(&context),
        );

        let serialized = serde_json::to_value(&openrtb).expect("should serialize OpenRTB request");
        let eids = user_eids(&serialized, "prebid");
        assert_eq!(eids.len(), 3, "should have 3 EIDs");
        assert_eq!(
            eids[0]["source"], "liveramp.com",
            "should include liveramp EID"
        );
        assert_eq!(eids[1]["source"], "id5-sync.com", "should include id5 EID");
        assert_eq!(eids[2]["source"], "google.com", "should include PAIR EID");
        assert_eq!(
            eids[2]["uids"][0]["atype"], 571187,
            "should preserve PAIR's vendor-specific atype"
        );
    }

    #[test]
    fn to_openrtb_omits_eids_when_none() {
        let provider = PrebidAuctionProvider::new(base_config());
        let auction_request = create_test_auction_request();

        let settings = make_settings();
        let request = build_test_request();
        let context = create_test_auction_context(&settings, &request);

        let openrtb = provider.to_openrtb(
            &auction_request,
            &context,
            None,
            make_request_info(&context),
        );

        let serialized = serde_json::to_value(&openrtb).expect("should serialize OpenRTB request");
        assert_no_user_eids(&serialized, "prebid without EIDs");
    }

    #[test]
    fn expand_trusted_server_bidders_uses_per_bidder_map_when_present() {
        let params = json!({
            "bidderParams": {
                "appnexus": { "placementId": 123 },
                "rubicon": { "accountId": "abc" }
            }
        });

        let expanded = expand_trusted_server_bidders(
            &[
                "appnexus".to_string(),
                "rubicon".to_string(),
                "openx".to_string(),
            ],
            &params,
        );

        assert_eq!(
            expanded.get("appnexus"),
            Some(&json!({ "placementId": 123 })),
            "should map appnexus-specific params"
        );
        assert_eq!(
            expanded.get("rubicon"),
            Some(&json!({ "accountId": "abc" })),
            "should map rubicon-specific params"
        );
        assert_eq!(
            expanded.get("openx"),
            Some(&json!({})),
            "should default missing bidder params to empty object"
        );
    }

    #[test]
    fn expand_trusted_server_bidders_falls_back_to_shared_params() {
        let params = json!({ "placementId": 999 });
        let expanded = expand_trusted_server_bidders(
            &["appnexus".to_string(), "rubicon".to_string()],
            &params,
        );

        assert_eq!(
            expanded.get("appnexus"),
            Some(&params),
            "should reuse shared params when bidderParams map is absent"
        );
        assert_eq!(
            expanded.get("rubicon"),
            Some(&params),
            "should reuse shared params when bidderParams map is absent"
        );
    }

    #[test]
    fn routes_with_empty_script_patterns() {
        let mut config = base_config();
        config.script_patterns = vec![];
        let integration = PrebidIntegration::new(config);

        let routes = integration.routes();

        assert_eq!(
            routes.len(),
            1,
            "should keep bundle route when no script patterns configured"
        );
        assert!(
            routes
                .iter()
                .any(|route| route.path == PREBID_BUNDLE_ROUTE && route.method == Method::GET),
            "should register the bundle route"
        );
    }

    #[test]
    fn bounded_prebid_error_text_normalizes_control_characters_and_whitespace() {
        let message = bounded_prebid_error_text("\n invalid\trequest\0  payload \r\n", 100)
            .expect("should extract bounded text");

        assert_eq!(
            message.text, "invalid request payload",
            "should make upstream text safe for one-line responses and logs"
        );
        assert!(!message.truncated, "should retain the complete message");
    }

    #[test]
    fn prebid_body_preview_truncates_to_character_limit() {
        let body = "x".repeat(PREBID_ERROR_BODY_PREVIEW_CHARS + 100);

        let preview = prebid_body_preview(body.as_bytes()).expect("should build body preview");

        assert_eq!(
            preview.text.chars().count(),
            PREBID_ERROR_BODY_PREVIEW_CHARS,
            "should cap the upstream body preview"
        );
        assert!(preview.truncated, "should report body preview truncation");
    }

    #[test]
    fn prebid_body_preview_handles_non_utf8_lossily() {
        let preview =
            prebid_body_preview(&[b'o', b'k', 0xff, b'!']).expect("should build body preview");

        assert_eq!(
            preview.text, "ok\u{fffd}!",
            "should replace invalid UTF-8 bytes without panicking"
        );
        assert!(!preview.truncated, "should retain the complete preview");
    }

    #[test]
    fn prebid_body_preview_ignores_bytes_after_bounded_slice() {
        let mut body = vec![b'x'; PREBID_ERROR_BODY_PREVIEW_BYTES];
        body.extend_from_slice(&[0xff, b't', b'a', b'i', b'l']);

        let preview = prebid_body_preview(&body).expect("should build body preview");

        assert_eq!(
            preview.text.chars().count(),
            PREBID_ERROR_BODY_PREVIEW_CHARS,
            "should keep the log preview capped"
        );
        assert!(
            !preview.text.contains('\u{fffd}') && !preview.text.contains("tail"),
            "should not process bytes beyond the bounded preview slice"
        );
        assert!(preview.truncated, "should report bounded-slice truncation");
    }

    #[test]
    fn prebid_body_preview_bounds_partial_utf8_at_byte_boundary() {
        let mut body = vec![b'a'; PREBID_ERROR_BODY_PREVIEW_BYTES - 1];
        body.extend_from_slice("\u{2603}".as_bytes());
        body.extend_from_slice(b"tail");

        let preview = prebid_body_preview(&body).expect("should build body preview");

        assert_eq!(
            preview.text.chars().count(),
            PREBID_ERROR_BODY_PREVIEW_CHARS,
            "should keep the log preview capped"
        );
        assert!(
            !preview.text.contains("tail"),
            "should not include bytes beyond the bounded preview slice"
        );
        assert!(preview.truncated, "should report partial-body truncation");
    }

    #[test]
    fn extract_prebid_error_message_reads_nested_json_message() {
        let body = br#"{
            "errors": {
                "exampleBidder": [{"code": 1, "message": " invalid\nrequest "}]
            }
        }"#;

        let message = extract_prebid_error_message(body, Some("application/json"))
            .expect("should extract nested JSON error message");

        assert_eq!(message.text, "invalid request");
        assert!(!message.truncated, "should retain the complete message");
    }

    #[test]
    fn extract_prebid_error_message_reads_plain_text() {
        let message = extract_prebid_error_message(
            b" request rejected\r\nby Prebid Server ",
            Some("Text/Plain; charset=utf-8"),
        )
        .expect("should extract plain-text error message");

        assert_eq!(message.text, "request rejected by Prebid Server");
        assert!(!message.truncated, "should retain the complete message");
    }

    #[test]
    fn extract_prebid_error_message_rejects_html_and_unknown_json_fields() {
        assert!(
            extract_prebid_error_message(
                b"<html><body>internal proxy error</body></html>",
                Some("text/plain"),
            )
            .is_none(),
            "should not expose HTML error pages"
        );

        for body in [
            br#"{"resolvedrequest":{"account":"internal"}}"#.as_slice(),
            br#"{"errors":{"resolvedrequest":{"account":"internal"}}}"#.as_slice(),
            br#""internal""#.as_slice(),
            br#"["internal"]"#.as_slice(),
        ] {
            assert!(
                extract_prebid_error_message(body, Some("application/json")).is_none(),
                "should only expose strings associated with allowlisted JSON error fields"
            );
        }
    }

    #[test]
    fn extract_prebid_error_message_truncates_public_message() {
        let body = serde_json::to_vec(&json!({
            "message": "x".repeat(PREBID_PUBLIC_ERROR_MESSAGE_CHARS + 100),
        }))
        .expect("should serialize test error response");

        let message = extract_prebid_error_message(&body, Some("application/json"))
            .expect("should extract JSON error message");

        assert_eq!(
            message.text.chars().count(),
            PREBID_PUBLIC_ERROR_MESSAGE_CHARS,
            "should cap the browser-visible upstream message"
        );
        assert!(message.truncated, "should report public message truncation");
    }

    #[test]
    fn non_success_prebid_response_always_includes_safe_http_metadata() {
        let provider = PrebidAuctionProvider::new(base_config());
        let response = prebid_platform_response(
            StatusCode::BAD_REQUEST,
            Some("application/json"),
            br#"{"message":"request details should remain hidden"}"#.to_vec(),
        );

        let auction_response = futures::executor::block_on(provider.parse_response(response, 42))
            .expect("should convert upstream HTTP failure to auction response");

        assert_eq!(
            auction_response.status,
            crate::auction::types::BidStatus::Error
        );
        assert_eq!(
            auction_response.metadata["error_type"],
            json!(ERROR_TYPE_HTTP_STATUS)
        );
        assert_eq!(auction_response.metadata["http_status"], json!(400));
        assert_eq!(
            auction_response.metadata["message"],
            json!("Prebid Server returned HTTP 400")
        );
        assert!(
            !auction_response.metadata.contains_key("upstream_message"),
            "should hide upstream text when Prebid debug is disabled"
        );
    }

    #[test]
    fn debug_non_success_prebid_response_includes_bounded_upstream_message() {
        let mut config = base_config();
        config.debug = true;
        let provider = PrebidAuctionProvider::new(config);
        let response = prebid_platform_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            Some("application/json; charset=utf-8"),
            br#"{"error":{"message":"imp[0] has no valid bidders"}}"#.to_vec(),
        );
        let settings = make_settings();
        let http_request = build_test_request();
        let context = create_test_auction_context(&settings, &http_request);
        let auction_request = create_test_auction_request();

        let auction_response = futures::executor::block_on(provider.parse_response_with_context(
            response,
            66,
            &auction_request,
            &context,
        ))
        .expect("should convert upstream HTTP failure to debug auction response");

        assert_eq!(auction_response.metadata["http_status"], json!(422));
        assert_eq!(
            auction_response.metadata["upstream_message"],
            json!("imp[0] has no valid bidders")
        );
        assert_eq!(
            auction_response.metadata["upstream_message_truncated"],
            json!(false)
        );
    }

    fn assert_oversized_http_error_is_classified(
        auction_response: &AuctionResponse,
        expected_status: u16,
    ) {
        assert_eq!(
            auction_response.status,
            crate::auction::types::BidStatus::Error
        );
        assert_eq!(
            auction_response.metadata["error_type"],
            json!(ERROR_TYPE_HTTP_STATUS)
        );
        assert_eq!(
            auction_response.metadata["http_status"],
            json!(expected_status)
        );
        assert_eq!(
            auction_response.metadata["message"],
            json!(format!("Prebid Server returned HTTP {expected_status}"))
        );
        assert!(
            !auction_response.metadata.contains_key("upstream_message"),
            "should not expose a body that could not be collected safely"
        );
    }

    #[test]
    fn oversized_once_non_success_prebid_response_preserves_http_classification() {
        let mut config = base_config();
        config.debug = true;
        let provider = PrebidAuctionProvider::new(config);
        let response = prebid_platform_response(
            StatusCode::BAD_GATEWAY,
            Some("text/plain"),
            vec![b'x'; rtb_cap_len() + 1],
        );

        let auction_response = futures::executor::block_on(provider.parse_response(response, 42))
            .expect("should preserve HTTP classification for oversized one-shot body");

        assert_oversized_http_error_is_classified(
            &auction_response,
            StatusCode::BAD_GATEWAY.as_u16(),
        );
    }

    #[test]
    fn oversized_streaming_non_success_prebid_response_preserves_http_classification() {
        let mut config = base_config();
        config.debug = true;
        let provider = PrebidAuctionProvider::new(config);
        let stream = futures::stream::iter([
            Bytes::from(vec![b'x'; rtb_cap_len()]),
            Bytes::from_static(b"x"),
        ]);
        let response = prebid_platform_response_with_body(
            StatusCode::SERVICE_UNAVAILABLE,
            Some("text/plain"),
            EdgeBody::stream(stream),
        );

        let auction_response = futures::executor::block_on(provider.parse_response(response, 42))
            .expect("should preserve HTTP classification for oversized streaming body");

        assert_oversized_http_error_is_classified(
            &auction_response,
            StatusCode::SERVICE_UNAVAILABLE.as_u16(),
        );
    }

    fn public_prebid_error_metadata(debug: bool, upstream_message: &str) -> Json {
        let mut config = base_config();
        config.debug = debug;
        let provider = PrebidAuctionProvider::new(config);
        let body = serde_json::to_vec(&json!({ "message": upstream_message }))
            .expect("should serialize upstream error response");
        let response =
            prebid_platform_response(StatusCode::BAD_REQUEST, Some("application/json"), body);
        let provider_response = futures::executor::block_on(provider.parse_response(response, 42))
            .expect("should classify upstream HTTP error");
        let result = OrchestrationResult {
            provider_responses: vec![provider_response],
            mediator_response: None,
            winning_bids: HashMap::new(),
            total_time_ms: 42,
            metadata: HashMap::new(),
        };
        let response = convert_to_openrtb_response(
            &result,
            &make_settings(),
            &create_test_auction_request(),
            false,
        )
        .expect("should serialize public auction response");
        let body = response.into_body().into_bytes().unwrap_or_default();
        let response_json: Json =
            serde_json::from_slice(&body).expect("should parse public auction response");

        response_json["ext"]["orchestrator"]["provider_details"][0]["metadata"].clone()
    }

    #[test]
    fn public_auction_response_gates_and_bounds_prebid_upstream_message() {
        let trailing_marker = "trailing-private-marker";
        let upstream_message = format!(
            " \nprivate-details\t{}\n{trailing_marker}",
            "x".repeat(PREBID_PUBLIC_ERROR_MESSAGE_CHARS)
        );

        let no_debug_metadata = public_prebid_error_metadata(false, &upstream_message);
        assert_eq!(
            no_debug_metadata["error_type"],
            json!(ERROR_TYPE_HTTP_STATUS)
        );
        assert_eq!(no_debug_metadata["http_status"], json!(400));
        assert_eq!(
            no_debug_metadata["message"],
            json!("Prebid Server returned HTTP 400")
        );
        assert!(
            no_debug_metadata.get("upstream_message").is_none(),
            "should hide upstream text in the public response when debug is disabled"
        );
        assert!(
            !no_debug_metadata.to_string().contains("private-details"),
            "should not serialize upstream-only text when debug is disabled"
        );

        let debug_metadata = public_prebid_error_metadata(true, &upstream_message);
        let expected_message = format!(
            "private-details {}",
            "x".repeat(PREBID_PUBLIC_ERROR_MESSAGE_CHARS - "private-details ".chars().count())
        );
        assert_eq!(
            debug_metadata["upstream_message"],
            json!(expected_message),
            "should serialize only the normalized, bounded upstream message"
        );
        assert_eq!(debug_metadata["upstream_message_truncated"], json!(true));
        let serialized_debug_metadata = debug_metadata.to_string();
        assert!(
            !serialized_debug_metadata.contains(trailing_marker),
            "should omit upstream text beyond the public message bound"
        );
        assert!(
            !debug_metadata["upstream_message"]
                .as_str()
                .is_some_and(|message| message.contains(['\n', '\t'])),
            "should normalize control characters in the public response"
        );
    }

    fn make_auction_request(slots: Vec<AdSlot>) -> AuctionRequest {
        AuctionRequest {
            id: "test-auction-1".to_string(),
            slots,
            publisher: PublisherInfo {
                domain: "example.com".to_string(),
                page_url: Some("https://example.com/page".to_string()),
            },
            user: UserInfo {
                id: Some("synth-123".to_string()),
                consent: None,
                eids: None,
            },
            device: Some(DeviceInfo {
                user_agent: Some("test-agent".to_string()),
                ip: None,
                geo: None,
            }),
            site: None,
            context: HashMap::new(),
        }
    }

    fn make_slot(id: &str, bidders: HashMap<String, Json>) -> AdSlot {
        AdSlot {
            id: id.to_string(),
            formats: vec![AdFormat {
                media_type: MediaType::Banner,
                width: 300,
                height: 250,
            }],
            floor_price: None,
            targeting: HashMap::new(),
            bidders,
        }
    }

    fn call_to_openrtb(
        config: LegacyPrebidServerConfig,
        request: &AuctionRequest,
    ) -> OpenRtbRequest {
        use crate::platform::test_support::noop_services;
        let provider = PrebidAuctionProvider::new(config);
        let settings = make_settings();
        let http_req = http::Request::builder()
            .method(http::Method::POST)
            .uri("https://example.com/auction")
            .body(EdgeBody::empty())
            .expect("should build request");
        let services = noop_services();
        let context = AuctionContext {
            settings: &settings,
            request: &http_req,
            timeout_ms: 1000,
            provider_responses: None,
            services: &services,
        };
        let request_info = make_request_info(&context);
        provider.to_openrtb(request, &context, None, request_info)
    }

    fn bidder_params(ortb: &OpenRtbRequest) -> &serde_json::Map<String, Json> {
        let ext = ortb.imp[0].ext.as_ref().expect("should have imp ext");
        ext.other
            .get("prebid")
            .and_then(|p| p.get("bidder"))
            .and_then(|b| b.as_object())
            .expect("should have prebid.bidder in imp ext")
    }

    /// Typed helper to extract `ext.prebid` from an `OpenRTB` request,
    /// deserialising into [`PrebidExt`] so test assertions catch field name
    /// typos at compile time.
    fn get_prebid_ext(req: &OpenRtbRequest) -> PrebidExt {
        let ext = req.ext.as_ref().expect("should have request ext");
        serde_json::from_value(ext.other["prebid"].clone()).expect("should deserialise ext.prebid")
    }

    // ========================================================================
    // bid_param_overrides tests
    // ========================================================================

    #[test]
    fn bidder_param_override_replaces_and_merges_client_params() {
        let config = parse_prebid_toml(
            r#"
[integrations.prebid]
enabled = true
server_url = "https://prebid.example"
bidders = ["criteo"]

[integrations.prebid.bid_param_overrides.criteo]
networkId = 99999
pubid = "server-pub"
"#,
        );

        let slot = make_ts_slot(
            "ad-header-0",
            &json!({
                "criteo": {
                    "networkId": 11111,
                    "pubid": "client-pub",
                    "keep": "present"
                }
            }),
            None,
        );
        let request = make_auction_request(vec![slot]);

        let ortb = call_to_openrtb(config, &request);
        let params = bidder_params(&ortb);

        assert_eq!(
            params["criteo"]["networkId"], 99999,
            "override should replace the client-side networkId"
        );
        assert_eq!(
            params["criteo"]["pubid"], "server-pub",
            "override should replace the client-side pubid"
        );
        assert_eq!(
            params["criteo"]["keep"], "present",
            "override should preserve unrelated bidder params"
        );
    }

    #[test]
    fn bidder_param_override_replaces_nested_objects() {
        let config = parse_prebid_toml(
            r#"
[integrations.prebid]
enabled = true
server_url = "https://prebid.example"
bidders = ["appnexus"]

[[integrations.prebid.bid_param_override_rules]]
when = { bidder = "appnexus" }
set = { keywords = { genre = "news" } }
"#,
        );

        // Client sends a nested `keywords` object; shallow merge replaces the
        // entire `keywords` value with the override object.
        let slot = make_ts_slot(
            "ad-header-0",
            &json!({
                "appnexus": {
                    "placementId": 12345,
                    "keywords": { "sport": "football", "genre": "sports" }
                }
            }),
            None,
        );
        let request = make_auction_request(vec![slot]);

        let ortb = call_to_openrtb(config, &request);
        let params = bidder_params(&ortb);
        let keywords = &params["appnexus"]["keywords"];

        assert_eq!(
            keywords["genre"], "news",
            "override should replace the client-side keywords object"
        );
        assert_eq!(
            keywords["sport"],
            Json::Null,
            "shallow merge should replace the entire keywords object, not preserve stale sub-keys"
        );
        assert_eq!(
            params["appnexus"]["placementId"], 12345,
            "shallow merge should preserve unrelated top-level bidder params"
        );
    }

    // ========================================================================
    // bid_param_zone_overrides tests
    // ========================================================================

    /// Helper: build a slot whose bidders entry is a trustedServer payload
    /// with per-bidder params and an optional zone.
    fn make_ts_slot(id: &str, bidder_params: &Json, zone: Option<&str>) -> AdSlot {
        let mut ts_params = json!({ BIDDER_PARAMS_KEY: bidder_params });
        if let Some(z) = zone {
            ts_params[ZONE_KEY] = json!(z);
        }
        make_slot(
            id,
            HashMap::from([(TRUSTED_SERVER_BIDDER.to_string(), ts_params)]),
        )
    }

    #[test]
    fn bid_param_override_numeric_strings_survive_runtime_config_roundtrip() {
        let toml_str = format!(
            r#"{}

[integrations.prebid]
enabled = true
server_url = "https://prebid.example"
bidders = ["pubmatic"]

[integrations.prebid.bid_param_overrides.pubmatic]
publisherId = "12345"
adSlot = "67890"

[integrations.prebid.bid_param_zone_overrides.pubmatic]
header = {{ placementId = "24680" }}

[[integrations.prebid.bid_param_override_rules]]
when = {{ bidder = "pubmatic", zone = "in_content" }}
set = {{ placementId = "13579" }}
"#,
            TOML_BASE
        );
        let settings = Settings::from_toml(&toml_str).expect("should parse TOML settings");

        // This mirrors the typed data transition beneath `ts config push`:
        // `BlobEnvelope` data is deserialized by `settings_from_config_blob`.
        let serialized = serde_json::to_value(&settings).expect("should serialize settings");
        let runtime_settings =
            Settings::from_json_value(serialized).expect("should parse runtime JSON settings");
        let config = runtime_settings
            .integration_config::<LegacyPrebidServerConfig>(PREBID_INTEGRATION_ID)
            .expect("should parse Prebid config")
            .expect("should enable Prebid config");

        let static_request = make_auction_request(vec![make_ts_slot(
            "ad-static-0",
            &json!({ "pubmatic": { "keep": "client" } }),
            None,
        )]);
        let static_ortb = call_to_openrtb(config.clone(), &static_request);
        let static_params = bidder_params(&static_ortb);
        assert_eq!(
            static_params["pubmatic"]["publisherId"],
            json!("12345"),
            "static override publisherId should remain a string"
        );
        assert_eq!(
            static_params["pubmatic"]["adSlot"],
            json!("67890"),
            "static override adSlot should remain a string"
        );
        assert_eq!(
            static_params["pubmatic"]["keep"],
            json!("client"),
            "static override should preserve client parameters"
        );

        let header_request = make_auction_request(vec![make_ts_slot(
            "ad-header-0",
            &json!({ "pubmatic": {} }),
            Some("header"),
        )]);
        let header_ortb = call_to_openrtb(config.clone(), &header_request);
        let header_params = bidder_params(&header_ortb);
        assert_eq!(
            header_params["pubmatic"]["placementId"],
            json!("24680"),
            "zone override placementId should remain a string"
        );

        let in_content_request = make_auction_request(vec![make_ts_slot(
            "ad-in-content-0",
            &json!({ "pubmatic": {} }),
            Some("in_content"),
        )]);
        let in_content_ortb = call_to_openrtb(config, &in_content_request);
        let in_content_params = bidder_params(&in_content_ortb);
        assert_eq!(
            in_content_params["pubmatic"]["placementId"],
            json!("13579"),
            "canonical rule placementId should remain a string"
        );
    }

    #[test]
    fn zone_override_replaces_placement_id() {
        let mut config = base_config();
        config.bidders = vec!["kargo".to_string()];
        config.bid_param_zone_overrides.insert(
            "kargo".to_string(),
            HashMap::from([(
                "header".to_string(),
                json_object(json!({ "placementId": "s2s_header_id" })),
            )]),
        );

        let slot = make_ts_slot(
            "ad-header-0",
            &json!({ "kargo": { "placementId": "client_side_123" } }),
            Some("header"),
        );
        let request = make_auction_request(vec![slot]);

        let ortb = call_to_openrtb(config, &request);
        assert_eq!(
            bidder_params(&ortb)["kargo"]["placementId"],
            "s2s_header_id",
            "zone override should replace the client-side placementId"
        );
    }

    #[test]
    fn zone_override_noop_for_unknown_zone() {
        let mut config = base_config();
        config.bidders = vec!["kargo".to_string()];
        config.bid_param_zone_overrides.insert(
            "kargo".to_string(),
            HashMap::from([(
                "header".to_string(),
                json_object(json!({ "placementId": "zone_header_id" })),
            )]),
        );

        // Zone "sidebar" is NOT in the zone overrides map
        let slot = make_ts_slot(
            "ad-sidebar-0",
            &json!({ "kargo": { "placementId": "client_123" } }),
            Some("sidebar"),
        );
        let request = make_auction_request(vec![slot]);

        let ortb = call_to_openrtb(config, &request);
        assert_eq!(
            bidder_params(&ortb)["kargo"]["placementId"],
            "client_123",
            "unrecognised zone should pass through original params"
        );
    }

    #[test]
    fn zone_override_noop_when_no_zone() {
        let mut config = base_config();
        config.bidders = vec!["kargo".to_string()];
        config.bid_param_zone_overrides.insert(
            "kargo".to_string(),
            HashMap::from([(
                "header".to_string(),
                json_object(json!({ "placementId": "zone_header_id" })),
            )]),
        );

        // No zone in the trustedServer params
        let slot = make_ts_slot(
            "slot1",
            &json!({ "kargo": { "placementId": "client_123" } }),
            None,
        );
        let request = make_auction_request(vec![slot]);

        let ortb = call_to_openrtb(config, &request);
        assert_eq!(
            bidder_params(&ortb)["kargo"]["placementId"],
            "client_123",
            "missing zone should pass through original params"
        );
    }

    #[test]
    fn zone_override_only_affects_configured_bidders() {
        let mut config = base_config();
        config.bidders = vec!["kargo".to_string(), "rubicon".to_string()];
        config.bid_param_zone_overrides.insert(
            "kargo".to_string(),
            HashMap::from([(
                "header".to_string(),
                json_object(json!({ "placementId": "s2s_header_id" })),
            )]),
        );

        let slot = make_ts_slot(
            "ad-header-0",
            &json!({
                "kargo": { "placementId": "client_kargo" },
                "rubicon": { "accountId": 100 }
            }),
            Some("header"),
        );
        let request = make_auction_request(vec![slot]);

        let ortb = call_to_openrtb(config, &request);
        let params = bidder_params(&ortb);
        assert_eq!(
            params["kargo"]["placementId"], "s2s_header_id",
            "kargo should get zone override"
        );
        assert_eq!(
            params["rubicon"]["accountId"], 100,
            "rubicon should be untouched"
        );
    }

    #[test]
    fn zone_override_merges_with_existing_params() {
        let mut config = base_config();
        config.bidders = vec!["kargo".to_string()];
        config.bid_param_zone_overrides.insert(
            "kargo".to_string(),
            HashMap::from([(
                "header".to_string(),
                json_object(json!({ "placementId": "s2s_header" })),
            )]),
        );

        // Client sends extra field alongside placementId
        let slot = make_ts_slot(
            "ad-header-0",
            &json!({ "kargo": { "placementId": "client_123", "extra": "keep_me" } }),
            Some("header"),
        );
        let request = make_auction_request(vec![slot]);

        let ortb = call_to_openrtb(config, &request);
        let params = bidder_params(&ortb);
        let kargo = &params["kargo"];
        assert_eq!(
            kargo["placementId"], "s2s_header",
            "overridden field should have the zone value"
        );
        assert_eq!(
            kargo["extra"], "keep_me",
            "non-overridden fields should be preserved"
        );
    }

    #[test]
    fn zone_overrides_config_parsing_from_toml() {
        let config = parse_prebid_toml(
            r#"
[integrations.prebid]
enabled = true
server_url = "https://prebid.example"

[integrations.prebid.bid_param_zone_overrides.kargo]
header = {placementId = "_s2sHeader"}
in_content = {placementId = "_s2sContent"}
fixed_bottom = {placementId = "_s2sBottom"}
"#,
        );

        let kargo_zones = &config.bid_param_zone_overrides["kargo"];
        assert_eq!(kargo_zones.len(), 3, "should have three zone entries");
        assert_eq!(
            kargo_zones["header"]["placementId"], "_s2sHeader",
            "should parse header zone"
        );
        assert_eq!(
            kargo_zones["in_content"]["placementId"], "_s2sContent",
            "should parse in_content zone"
        );
        assert_eq!(
            kargo_zones["fixed_bottom"]["placementId"], "_s2sBottom",
            "should parse fixed_bottom zone"
        );
    }

    #[test]
    fn bid_param_override_rules_config_parsing_from_toml() {
        let config = parse_prebid_toml(
            r#"
[integrations.prebid]
enabled = true
server_url = "https://prebid.example"

[[integrations.prebid.bid_param_override_rules]]
when.bidder = "kargo"
when.zone = "header"
set = { placementId = "_s2sHeader", extra = "x" }
"#,
        );

        assert_eq!(
            config.bid_param_override_rules.len(),
            1,
            "should parse one canonical override rule"
        );
        assert_eq!(
            config.bid_param_override_rules[0].when.bidder.as_deref(),
            Some("kargo"),
            "should parse bidder matcher"
        );
        assert_eq!(
            config.bid_param_override_rules[0].when.zone.as_deref(),
            Some("header"),
            "should parse zone matcher"
        );
        assert_eq!(
            config.bid_param_override_rules[0].set["placementId"], "_s2sHeader",
            "should parse canonical set object"
        );
    }

    #[test]
    fn bid_param_overrides_config_rejects_non_object_bidder_value() {
        let result = parse_prebid_toml_result(
            r#"
[integrations.prebid]
enabled = true
server_url = "https://prebid.example"

[integrations.prebid.bid_param_overrides]
criteo = "not-an-object"
"#,
        );

        assert!(result.is_err(), "should reject non-object bidder overrides");
    }

    #[test]
    fn zone_overrides_config_rejects_non_object_zone_value() {
        let result = parse_prebid_toml_result(
            r#"
[integrations.prebid]
enabled = true
server_url = "https://prebid.example"

[integrations.prebid.bid_param_zone_overrides.kargo]
header = "not-an-object"
"#,
        );

        assert!(result.is_err(), "should reject non-object zone overrides");
    }

    #[test]
    fn bid_param_override_rules_config_rejects_non_object_set() {
        let result = parse_prebid_toml_result(
            r#"
[integrations.prebid]
enabled = true
server_url = "https://prebid.example"

[[integrations.prebid.bid_param_override_rules]]
when.bidder = "kargo"
set = "not-an-object"
"#,
        );

        assert!(
            result.is_err(),
            "should reject canonical override rules with non-object sets"
        );
    }

    #[test]
    fn explicit_bid_param_override_rule_applies_for_bidder_and_zone() {
        let config = parse_prebid_toml(
            r#"
[integrations.prebid]
enabled = true
server_url = "https://prebid.example"
bidders = ["kargo"]

[[integrations.prebid.bid_param_override_rules]]
when.bidder = "kargo"
when.zone = "header"
set = { placementId = "rule_header", keep = "server" }
"#,
        );

        let slot = make_ts_slot(
            "ad-header-0",
            &json!({
                "kargo": {
                    "placementId": "client",
                    "keep": "client",
                    "other": "present"
                }
            }),
            Some("header"),
        );
        let request = make_auction_request(vec![slot]);

        let ortb = call_to_openrtb(config, &request);
        let params = bidder_params(&ortb);

        assert_eq!(
            params["kargo"]["placementId"], "rule_header",
            "canonical rule should override placementId"
        );
        assert_eq!(
            params["kargo"]["keep"], "server",
            "canonical rule should replace overlapping keys"
        );
        assert_eq!(
            params["kargo"]["other"], "present",
            "canonical rule should preserve unrelated keys"
        );
    }

    #[test]
    fn explicit_bid_param_override_rule_wins_over_zone_compatibility_rule() {
        let config = parse_prebid_toml(
            r#"
[integrations.prebid]
enabled = true
server_url = "https://prebid.example"
bidders = ["kargo"]

[integrations.prebid.bid_param_zone_overrides.kargo]
header = { placementId = "compat_header" }

[[integrations.prebid.bid_param_override_rules]]
when.bidder = "kargo"
when.zone = "header"
set = { placementId = "explicit_header" }
"#,
        );

        let slot = make_ts_slot(
            "ad-header-0",
            &json!({ "kargo": { "placementId": "client" } }),
            Some("header"),
        );
        let request = make_auction_request(vec![slot]);

        let ortb = call_to_openrtb(config, &request);
        assert_eq!(
            bidder_params(&ortb)["kargo"]["placementId"],
            "explicit_header",
            "canonical rules should run after compatibility-derived rules"
        );
    }

    // ========================================================================
    // BidParamOverrideEngine unit tests
    // ========================================================================

    mod bid_param_override_engine {
        use super::*;

        fn empty_params() -> Json {
            Json::Object(serde_json::Map::new())
        }

        fn params_with(key: &str, value: Json) -> Json {
            let mut map = serde_json::Map::new();
            map.insert(key.to_string(), value);
            Json::Object(map)
        }

        fn rule_signature(rule: &CompiledBidParamOverrideRule) -> String {
            format!(
                "{}:{}",
                rule.bidder.as_deref().unwrap_or("*"),
                rule.zone.as_deref().unwrap_or("*")
            )
        }

        #[test]
        fn engine_normalizes_static_compatibility_rule() {
            let mut config = base_config();
            config.bid_param_overrides.insert(
                "criteo".to_string(),
                json_object(json!({ "networkId": 99 })),
            );

            let engine = BidParamOverrideEngine::try_from_config(&config)
                .expect("should compile static compatibility overrides");

            assert_eq!(engine.rules.len(), 1, "should compile one static rule");
            assert_eq!(
                engine.rules[0].bidder.as_deref(),
                Some("criteo"),
                "should set bidder matcher"
            );
            assert_eq!(
                engine.rules[0].zone, None,
                "should not set zone matcher for static overrides"
            );
            assert_eq!(
                engine.rules[0].set.get("networkId"),
                Some(&json!(99)),
                "should preserve set object"
            );
        }

        #[test]
        fn engine_normalizes_zone_compatibility_rule() {
            let mut config = base_config();
            config.bid_param_zone_overrides.insert(
                "kargo".to_string(),
                HashMap::from([(
                    "header".to_string(),
                    json_object(json!({ "placementId": "zone-header" })),
                )]),
            );

            let engine = BidParamOverrideEngine::try_from_config(&config)
                .expect("should compile zone compatibility overrides");

            assert_eq!(engine.rules.len(), 1, "should compile one zone rule");
            assert_eq!(
                engine.rules[0].bidder.as_deref(),
                Some("kargo"),
                "should set bidder matcher"
            );
            assert_eq!(
                engine.rules[0].zone.as_deref(),
                Some("header"),
                "should set zone matcher"
            );
            assert_eq!(
                engine.rules[0].set.get("placementId"),
                Some(&json!("zone-header")),
                "should preserve zone set object"
            );
        }

        #[test]
        fn engine_applies_bidder_only_rule() {
            let mut config = base_config();
            config.bid_param_overrides.insert(
                "criteo".to_string(),
                json_object(json!({ "networkId": 42 })),
            );

            let engine = BidParamOverrideEngine::try_from_config(&config)
                .expect("should compile bidder-only override");
            let mut params = empty_params();

            engine.apply(
                BidParamOverrideFacts {
                    bidder: "criteo",
                    zone: Some("header"),
                },
                &mut params,
            );

            assert_eq!(
                params["networkId"], 42,
                "bidder-only override should apply regardless of zone"
            );
        }

        #[test]
        fn engine_applies_bidder_and_zone_rule() {
            let mut config = base_config();
            config.bid_param_zone_overrides.insert(
                "kargo".to_string(),
                HashMap::from([(
                    "header".to_string(),
                    json_object(json!({ "placementId": "s2s_h" })),
                )]),
            );

            let engine = BidParamOverrideEngine::try_from_config(&config)
                .expect("should compile bidder-and-zone override");
            let mut params = params_with("placementId", json!("client"));
            engine.apply(
                BidParamOverrideFacts {
                    bidder: "kargo",
                    zone: Some("header"),
                },
                &mut params,
            );
            assert_eq!(
                params["placementId"], "s2s_h",
                "bidder-and-zone override should apply when both facts match"
            );
        }

        #[test]
        fn engine_noop_when_facts_do_not_match() {
            let mut config = base_config();
            config.bid_param_zone_overrides.insert(
                "kargo".to_string(),
                HashMap::from([(
                    "header".to_string(),
                    json_object(json!({ "placementId": "s2s_h" })),
                )]),
            );

            let engine = BidParamOverrideEngine::try_from_config(&config)
                .expect("should compile unmatched override");
            let mut params = params_with("placementId", json!("client"));

            engine.apply(
                BidParamOverrideFacts {
                    bidder: "kargo",
                    zone: Some("sidebar"),
                },
                &mut params,
            );

            assert_eq!(
                params["placementId"], "client",
                "should leave params unchanged when facts do not match"
            );
        }

        #[test]
        fn merge_reports_skip_for_non_object_params() {
            let mut params = json!("client-string");
            let override_obj = json_object(json!({ "placementId": "server" }));

            let merged = merge_bidder_param_object(&mut params, &override_obj);

            assert!(
                !merged,
                "should report skip when bidder params are not an object"
            );
            assert_eq!(
                params,
                json!("client-string"),
                "should leave non-object bidder params unchanged"
            );
        }

        #[test]
        fn engine_apply_is_noop_for_non_object_params() {
            let mut config = base_config();
            config.bid_param_overrides.insert(
                "criteo".to_string(),
                json_object(json!({ "networkId": 42 })),
            );

            let engine = BidParamOverrideEngine::try_from_config(&config).expect("should compile");
            let mut params = json!("client-string");

            engine.apply(
                BidParamOverrideFacts {
                    bidder: "criteo",
                    zone: None,
                },
                &mut params,
            );

            assert_eq!(
                params,
                json!("client-string"),
                "should leave non-object params unchanged when a matching rule exists"
            );
        }

        #[test]
        fn engine_applies_later_rule_last_write_wins() {
            let mut config = base_config();
            config.bid_param_overrides.insert(
                "kargo".to_string(),
                json_object(json!({ "placementId": "compat" })),
            );
            config.bid_param_override_rules.push(BidParamOverrideRule {
                when: BidParamOverrideWhen {
                    bidder: Some("kargo".to_string()),
                    zone: Some("header".to_string()),
                },
                set: json_object(json!({ "placementId": "explicit", "extra": "x" })),
            });

            let engine = BidParamOverrideEngine::try_from_config(&config)
                .expect("should compile ordered overrides");
            let mut params = params_with("keep", json!("yes"));

            engine.apply(
                BidParamOverrideFacts {
                    bidder: "kargo",
                    zone: Some("header"),
                },
                &mut params,
            );

            assert_eq!(
                params["placementId"], "explicit",
                "later canonical rule should override earlier compatibility rule"
            );
            assert_eq!(
                params["extra"], "x",
                "should merge additional explicit keys"
            );
            assert_eq!(params["keep"], "yes", "should preserve unrelated params");
        }

        #[test]
        fn merged_rule_indices_preserve_declaration_order() {
            let wildcard_indices = [0, 3, 6];
            let bidder_indices = [1, 2, 5, 7];

            let actual =
                merged_rule_indices(&wildcard_indices, Some(&bidder_indices)).collect::<Vec<_>>();

            assert_eq!(
                actual,
                vec![0, 1, 2, 3, 5, 6, 7],
                "merged indices should preserve global declaration order"
            );
        }

        #[test]
        fn compile_rule_trims_matcher_whitespace() {
            let rule = BidParamOverrideRule {
                when: BidParamOverrideWhen {
                    bidder: Some(" kargo ".to_string()),
                    zone: Some(" header ".to_string()),
                },
                set: json_object(json!({ "placementId": "trimmed" })),
            };

            let compiled = CompiledBidParamOverrideRule::try_from(rule)
                .expect("should compile rule with surrounding whitespace");

            assert_eq!(
                compiled.bidder.as_deref(),
                Some("kargo"),
                "should store trimmed bidder matcher"
            );
            assert_eq!(
                compiled.zone.as_deref(),
                Some("header"),
                "should store trimmed zone matcher"
            );
            assert!(
                compiled.matches(BidParamOverrideFacts {
                    bidder: "kargo",
                    zone: Some("header"),
                }),
                "trimmed matchers should match normalized request facts"
            );
        }

        #[test]
        fn engine_compiles_compatibility_rules_in_sorted_matcher_order() {
            let expected = [
                "alpha:*",
                "beta:*",
                "gamma:*",
                "kargo:footer",
                "kargo:header",
                "openx:sidebar",
            ];

            for iteration in 0..16 {
                let mut config = base_config();
                config.bid_param_overrides = HashMap::from([
                    ("gamma".to_string(), json_object(json!({ "networkId": 3 }))),
                    ("alpha".to_string(), json_object(json!({ "networkId": 1 }))),
                    ("beta".to_string(), json_object(json!({ "networkId": 2 }))),
                ]);
                config.bid_param_zone_overrides = HashMap::from([
                    (
                        "openx".to_string(),
                        HashMap::from([(
                            "sidebar".to_string(),
                            json_object(json!({ "placementId": "openx-sidebar" })),
                        )]),
                    ),
                    (
                        "kargo".to_string(),
                        HashMap::from([
                            (
                                "header".to_string(),
                                json_object(json!({ "placementId": "kargo-header" })),
                            ),
                            (
                                "footer".to_string(),
                                json_object(json!({ "placementId": "kargo-footer" })),
                            ),
                        ]),
                    ),
                ]);

                let engine = BidParamOverrideEngine::try_from_config(&config)
                    .expect("should compile compatibility overrides");
                let actual = engine.rules.iter().map(rule_signature).collect::<Vec<_>>();

                assert_eq!(
                    actual, expected,
                    "compatibility rules should compile in sorted matcher order on iteration {iteration}"
                );
            }
        }

        #[test]
        fn compile_rule_rejects_empty_when() {
            let rule = BidParamOverrideRule {
                when: BidParamOverrideWhen::default(),
                set: json_object(json!({ "placementId": "x" })),
            };

            let result = CompiledBidParamOverrideRule::try_from(rule);
            assert!(result.is_err(), "should reject empty when");
        }

        #[test]
        fn compile_rule_rejects_empty_object_set() {
            let rule = BidParamOverrideRule {
                when: BidParamOverrideWhen {
                    bidder: Some("kargo".to_string()),
                    zone: None,
                },
                set: serde_json::Map::new(),
            };

            let result = CompiledBidParamOverrideRule::try_from(rule);
            assert!(result.is_err(), "should reject empty set object");
        }
    }

    #[test]
    fn enrich_response_metadata_attaches_always_on_fields() {
        let provider = PrebidAuctionProvider::new(base_config());

        let response_json = json!({
            "seatbid": [{
                "seat": "kargo",
                "bid": [{
                    "impid": "slot-1",
                    "price": 2.50,
                    "adm": "<div>ad</div>"
                }]
            }],
            "ext": {
                "responsetimemillis": {
                    "kargo": 98,
                    "appnexus": 0,
                    "ix": 120
                },
                "errors": {
                    "openx": [{"code": 1, "message": "timeout"}]
                },
                "warnings": {
                    "kargo": [{"code": 10, "message": "bid floor"}]
                },
                "debug": {
                    "httpcalls": {"kargo": []}
                },
                "prebid": {
                    "bidstatus": [{"bidder": "kargo", "status": "bid"}]
                }
            }
        });

        let mut auction_response = provider.parse_openrtb_response(&response_json, 150);
        provider.enrich_response_metadata(&response_json, &mut auction_response);

        assert_eq!(auction_response.bids.len(), 1, "should parse one bid");

        // Always-on fields should be present.
        let rtm = auction_response
            .metadata
            .get("responsetimemillis")
            .expect("should have responsetimemillis");
        assert_eq!(rtm["kargo"], 98);
        assert_eq!(rtm["appnexus"], 0);
        assert_eq!(rtm["ix"], 120);

        let errors = auction_response
            .metadata
            .get("errors")
            .expect("should have errors");
        assert_eq!(errors["openx"][0]["code"], 1);

        let warnings = auction_response
            .metadata
            .get("warnings")
            .expect("should have warnings");
        assert_eq!(warnings["kargo"][0]["code"], 10);

        // Debug-gated fields should NOT be present (base_config has debug: false).
        assert!(
            !auction_response.metadata.contains_key("debug"),
            "should not include debug when config.debug is false"
        );
        assert!(
            !auction_response.metadata.contains_key("bidstatus"),
            "should not include bidstatus when config.debug is false"
        );
    }

    #[test]
    fn enrich_response_metadata_includes_debug_fields_when_enabled() {
        let mut config = base_config();
        config.debug = true;
        let provider = PrebidAuctionProvider::new(config);

        let response_json = json!({
            "seatbid": [],
            "ext": {
                "responsetimemillis": {"kargo": 50},
                "debug": {
                    "httpcalls": {"kargo": [{"uri": "https://pbs.example/bid", "status": 200}]},
                    "resolvedrequest": {"id": "resolved-123"}
                },
                "prebid": {
                    "bidstatus": [
                        {"bidder": "kargo", "status": "bid"},
                        {"bidder": "openx", "status": "timeout"}
                    ]
                }
            }
        });

        let mut auction_response = provider.parse_openrtb_response(&response_json, 100);
        provider.enrich_response_metadata(&response_json, &mut auction_response);

        // Always-on field should still be present.
        assert!(
            auction_response.metadata.contains_key("responsetimemillis"),
            "should have responsetimemillis"
        );

        // Debug-gated fields should now be present.
        let debug = auction_response
            .metadata
            .get("debug")
            .expect("should have debug when config.debug is true");
        assert_eq!(
            debug["httpcalls"]["kargo"][0]["status"], 200,
            "should include httpcalls from PBS debug response"
        );
        assert_eq!(
            debug["resolvedrequest"]["id"], "resolved-123",
            "should include resolvedrequest from PBS debug response"
        );

        let bidstatus = auction_response
            .metadata
            .get("bidstatus")
            .expect("should have bidstatus when config.debug is true");
        let statuses = bidstatus.as_array().expect("bidstatus should be array");
        assert_eq!(statuses.len(), 2);
        assert_eq!(statuses[0]["bidder"], "kargo");
        assert_eq!(statuses[1]["status"], "timeout");
    }

    // ========================================================================
    // PBS stored request tests
    // ========================================================================

    #[test]
    fn to_openrtb_uses_stored_request_when_slot_has_empty_bidders() {
        let slot = make_slot("homepage_header_ad", HashMap::new());
        let request = make_auction_request(vec![slot]);

        let ortb = call_to_openrtb(base_config(), &request);
        let ext = ortb.imp[0].ext.as_ref().expect("should have imp ext");
        let prebid = ext.other.get("prebid").expect("should have prebid in ext");

        assert_eq!(
            prebid["storedrequest"]["id"], "homepage_header_ad",
            "should use slot id as stored request id for slot with no bidder map"
        );
    }

    #[test]
    fn to_openrtb_uses_inline_bidder_params_not_stored_request_for_trusted_server_slots() {
        let mut config = base_config();
        config.bidders = vec!["kargo".to_string()];

        let slot = make_ts_slot(
            "in_content_ad",
            &json!({ "kargo": { "placementId": "client_123" } }),
            None,
        );
        let request = make_auction_request(vec![slot]);

        let ortb = call_to_openrtb(config, &request);
        let ext = ortb.imp[0].ext.as_ref().expect("should have imp ext");
        let prebid = ext.other.get("prebid").expect("should have prebid in ext");

        assert!(
            prebid.get("storedrequest").is_none(),
            "should not use stored request when inline bidder params are present"
        );
        assert_eq!(
            prebid["bidder"]["kargo"]["placementId"], "client_123",
            "should use inline bidder params from trustedServer expansion"
        );
    }

    #[test]
    fn to_openrtb_drops_fabricated_empty_bidder_params() {
        // config.bidders lists three, but the slot supplies inline params only
        // for kargo. Without a matching override, triplelift and criteo would
        // expand to empty `{}` objects — invalid bidder entries PBS rejects.
        // They must be dropped; the valid kargo bidder must still ship.
        let config = parse_prebid_toml(
            r#"
[integrations.prebid]
enabled = true
server_url = "https://prebid.example"
bidders = ["kargo", "triplelift", "criteo"]
"#,
        );

        let slot = make_ts_slot(
            "ad-header-0",
            &json!({ "kargo": { "placementId": "kn1" } }),
            None,
        );
        let request = make_auction_request(vec![slot]);

        let ortb = call_to_openrtb(config, &request);
        let params = bidder_params(&ortb);

        assert_eq!(
            params["kargo"]["placementId"], "kn1",
            "should keep the valid inline bidder"
        );
        assert!(
            !params.contains_key("triplelift"),
            "should drop a fabricated empty bidder with no inline params or override"
        );
        assert!(
            !params.contains_key("criteo"),
            "should drop a fabricated empty bidder with no inline params or override"
        );
    }

    #[test]
    fn to_openrtb_prefers_direct_bidder_params_over_fabricated_empty() {
        // A slot can carry BOTH a direct bidder entry (valid inline params) and a
        // `trustedServer` entry whose `bidderParams` omits that bidder — the
        // expansion fabricates an empty `{}` for the omitted bidder. Direct real
        // params must win over that fabricated empty, and the trustedServer-supplied
        // params for the other bidder must still ship.
        //
        // Looped because `slot.bidders` HashMap iteration order is randomized per
        // map; the merge must be order-independent every time.
        let config = parse_prebid_toml(
            r#"
[integrations.prebid]
enabled = true
server_url = "https://prebid.example"
bidders = ["kargo", "triplelift"]
"#,
        );

        for _ in 0..64 {
            let slot = make_slot(
                "ad-header-0",
                HashMap::from([
                    ("kargo".to_string(), json!({ "placementId": "direct-1" })),
                    (
                        TRUSTED_SERVER_BIDDER.to_string(),
                        json!({ BIDDER_PARAMS_KEY: { "triplelift": { "inventoryCode": "tl-1" } } }),
                    ),
                ]),
            );
            let request = make_auction_request(vec![slot]);

            let ortb = call_to_openrtb(config.clone(), &request);
            let params = bidder_params(&ortb);

            assert_eq!(
                params["kargo"]["placementId"], "direct-1",
                "direct bidder params must win over a fabricated empty from trustedServer expansion"
            );
            assert_eq!(
                params["triplelift"]["inventoryCode"], "tl-1",
                "trustedServer-supplied bidder params must still ship"
            );
        }
    }

    #[test]
    fn to_openrtb_drops_an_explicitly_empty_bidder() {
        // PBS cannot distinguish a publisher-supplied empty `{}` from a fabricated
        // one — they are identical bytes on the wire and PBS rejects both. So an
        // explicit empty is dropped just like a fabricated one, rather than shipped
        // as `"bidder": {"kargo": {}}` (which would fail the whole auction). With no
        // eligible bidder left, the slot falls back to its stored request.
        let config = parse_prebid_toml(
            r#"
[integrations.prebid]
enabled = true
server_url = "https://prebid.example"
bidders = ["kargo"]
"#,
        );

        let slot = make_ts_slot("ad-header-0", &json!({ "kargo": {} }), None);
        let request = make_auction_request(vec![slot]);

        let ortb = call_to_openrtb(config, &request);
        let ext = ortb.imp[0].ext.as_ref().expect("should have imp ext");
        let prebid = ext.other.get("prebid").expect("should have prebid in ext");

        assert!(
            prebid.get("bidder").is_none(),
            "should drop an explicitly supplied empty bidder object, not ship it"
        );
        assert_eq!(
            prebid["storedrequest"]["id"], "ad-header-0",
            "should fall back to the stored request once the empty bidder is dropped"
        );
    }

    #[test]
    fn to_openrtb_direct_empty_does_not_clobber_trusted_server_params() {
        // A slot can carry BOTH a direct empty entry and a `trustedServer` entry
        // whose `bidderParams` supplies real params for the same bidder. The direct
        // empty must NOT overwrite the real params — otherwise the slot ships
        // `"bidder": {"kargo": {}}`, the exact invalid payload this path removes.
        // Looped because `slot.bidders` HashMap iteration order is randomized.
        let config = parse_prebid_toml(
            r#"
[integrations.prebid]
enabled = true
server_url = "https://prebid.example"
bidders = ["kargo"]
"#,
        );

        for _ in 0..64 {
            let slot = make_slot(
                "ad-header-0",
                HashMap::from([
                    ("kargo".to_string(), json!({})),
                    (
                        TRUSTED_SERVER_BIDDER.to_string(),
                        json!({ BIDDER_PARAMS_KEY: { "kargo": { "placementId": "ts-1" } } }),
                    ),
                ]),
            );
            let request = make_auction_request(vec![slot]);

            let ortb = call_to_openrtb(config.clone(), &request);
            let params = bidder_params(&ortb);

            assert_eq!(
                params["kargo"]["placementId"], "ts-1",
                "a direct empty must not clobber real trustedServer-supplied params"
            );
        }
    }

    #[test]
    fn to_openrtb_drops_non_object_bidder_params() {
        // Non-object params (e.g. `null`, reachable via a POST that omits `params`
        // because `BidConfig.params` is `#[serde(default)]`) are as invalid to PBS
        // as `{}` and must be dropped, not shipped as `"bidder": {"kargo": null}`.
        let config = parse_prebid_toml(
            r#"
[integrations.prebid]
enabled = true
server_url = "https://prebid.example"
bidders = ["kargo"]
"#,
        );

        let slot = make_slot(
            "ad-header-0",
            HashMap::from([("kargo".to_string(), Json::Null)]),
        );
        let request = make_auction_request(vec![slot]);

        let ortb = call_to_openrtb(config, &request);
        let ext = ortb.imp[0].ext.as_ref().expect("should have imp ext");
        let prebid = ext.other.get("prebid").expect("should have prebid in ext");

        assert!(
            prebid.get("bidder").is_none(),
            "should drop a null (non-object) bidder params value"
        );
        assert_eq!(
            prebid["storedrequest"]["id"], "ad-header-0",
            "should fall back to the stored request once the null bidder is dropped"
        );
    }

    #[test]
    fn to_openrtb_falls_back_to_stored_request_for_real_params_of_unconfigured_bidder() {
        // Real inline params naming a bidder absent from `config.bidders` do NOT
        // ship: the bidder is never expanded, the configured bidders fabricate
        // empties, and the drop clears them — so the slot falls back to its stored
        // request and the real params are lost. Pins the corrected comment that this
        // fallback can fire even when a slot carries real inline params.
        let config = parse_prebid_toml(
            r#"
[integrations.prebid]
enabled = true
server_url = "https://prebid.example"
bidders = ["appnexus"]
"#,
        );

        let slot = make_ts_slot(
            "ad-header-0",
            &json!({ "kargo": { "placementId": "kn1" } }),
            None,
        );
        let request = make_auction_request(vec![slot]);

        let ortb = call_to_openrtb(config, &request);
        let ext = ortb.imp[0].ext.as_ref().expect("should have imp ext");
        let prebid = ext.other.get("prebid").expect("should have prebid in ext");

        assert!(
            prebid.get("bidder").is_none(),
            "real params for an unconfigured bidder are not shipped"
        );
        assert_eq!(
            prebid["storedrequest"]["id"], "ad-header-0",
            "slot falls back to its stored request when the only inline params name an unconfigured bidder"
        );
    }

    #[test]
    fn to_openrtb_keeps_a_fabricated_bidder_that_an_override_populates() {
        // criteo has no inline params (fabricated empty), but an override rule
        // fills it — so it is valid and must ship, not be dropped.
        let config = parse_prebid_toml(
            r#"
[integrations.prebid]
enabled = true
server_url = "https://prebid.example"
bidders = ["criteo"]

[integrations.prebid.bid_param_overrides.criteo]
networkId = 99999
"#,
        );

        let slot = make_ts_slot("ad-header-0", &json!({}), None);
        let request = make_auction_request(vec![slot]);

        let ortb = call_to_openrtb(config, &request);
        let params = bidder_params(&ortb);

        assert_eq!(
            params["criteo"]["networkId"], 99999,
            "override should populate the fabricated empty bidder, keeping it"
        );
    }

    #[test]
    fn to_openrtb_falls_back_to_stored_request_when_all_bidders_are_fabricated_empty() {
        // config.bidders present, but the slot supplies no inline params and no
        // override matches — every configured bidder resolves to a fabricated
        // empty and is dropped, leaving PBS to resolve via the stored request.
        let config = parse_prebid_toml(
            r#"
[integrations.prebid]
enabled = true
server_url = "https://prebid.example"
bidders = ["kargo", "triplelift"]
"#,
        );

        let slot = make_ts_slot("ad-header-0", &json!({}), None);
        let request = make_auction_request(vec![slot]);

        let ortb = call_to_openrtb(config, &request);
        let ext = ortb.imp[0].ext.as_ref().expect("should have imp ext");
        let prebid = ext.other.get("prebid").expect("should have prebid in ext");

        assert!(
            prebid.get("bidder").is_none(),
            "should drop all fabricated empty bidders"
        );
        assert_eq!(
            prebid["storedrequest"]["id"], "ad-header-0",
            "should fall back to stored request when no eligible bidders remain"
        );
    }

    #[test]
    fn to_openrtb_drops_aps_only_demand_instead_of_using_stored_request() {
        let slot = make_slot(
            "atf_sidebar_ad",
            HashMap::from([("aps".to_string(), json!({"slotID": "aps-slot-atf-sidebar"}))]),
        );
        let request = make_auction_request(vec![slot]);

        let ortb = call_to_openrtb(base_config(), &request);
        assert!(
            ortb.imp.is_empty(),
            "should not fall back to a PBS stored request after excluding APS-only demand"
        );
    }

    #[test]
    fn config_accepts_aps_in_prebid_bidder_lists_for_upgrade_compatibility() {
        for (field, bidder) in [
            ("bidders", "aps"),
            ("bidders", "APS"),
            ("client_side_bidders", "Aps"),
        ] {
            let result = parse_prebid_toml_result(&format!(
                r#"
[integrations.prebid]
enabled = true
server_url = "https://prebid.example"
{field} = ["{bidder}"]
"#
            ));
            assert!(result.is_ok(), "should accept legacy APS in {field}");
        }
    }

    #[test]
    fn register_rejects_invalid_bid_param_override_rule() {
        let toml = format!(
            "{}\n{}",
            TOML_BASE,
            r#"
[integrations.prebid]
enabled = true
server_url = "https://prebid.example"
bidders = ["criteo"]

[[integrations.prebid.bid_param_override_rules]]
when = {}
set = { networkId = 42 }
"#
        );
        let settings = Settings::from_toml(&toml).expect("should parse TOML");
        let result = register(&settings);
        assert!(
            result.is_err(),
            "should fail fast when a canonical rule has no matcher fields"
        );
    }

    #[test]
    fn register_auction_provider_rejects_invalid_bid_param_override_rule() {
        let toml = format!(
            "{}\n{}",
            TOML_BASE,
            r#"
[integrations.prebid]
enabled = true
server_url = "https://prebid.example"
bidders = ["criteo"]

[[integrations.prebid.bid_param_override_rules]]
when = {}
set = { networkId = 42 }
"#
        );
        let settings = Settings::from_toml(&toml).expect("should parse TOML");
        let result = register_auction_provider(&settings);
        assert!(
            result.is_err(),
            "should fail fast when a canonical rule has no matcher fields"
        );
    }

    fn planned_prebid_profile(debug: bool) -> PrebidProfilePlan {
        PrebidProfilePlan {
            debug,
            test_mode: false,
            debug_query_params: None,
            override_engine: BidParamOverrideEngine::default(),
            consent_forwarding: ConsentForwardingMode::default(),
        }
    }

    fn planned_prebid_input_with_formats(
        slot_ids: &[&str],
        formats: &[AdFormat],
    ) -> ProviderAuctionInput {
        let provider_id = ProviderId::from_str("pbs-instance").expect("should parse provider ID");
        let bidder_id = BidderId::from_str("exampleBidder").expect("should parse bidder ID");
        let plan = crate::auction::plan::AuctionPlan::compile(AuctionPlanConfig {
            timeout_ms: 1_000,
            providers: BTreeMap::from([(
                provider_id.clone(),
                ProviderConfig {
                    allow_insecure_http: false,
                    mtls: false,
                    protocol: "openrtb-2.6".to_string(),
                    profile: "prebid-server".to_string(),
                    endpoint: "https://pbs.example/openrtb2/auction".to_string(),
                    timeout_ms: None,
                    routing: RoutingMode::Explicit,
                    notifications: NotificationConfig::default(),
                    profile_config: json!({}),
                },
            )]),
            bidders: BTreeMap::from([(
                bidder_id,
                BidderRouteConfig {
                    provider: provider_id,
                },
            )]),
            mediator: None,
            request_signing: None,
            mtls_slot: Default::default(),
        })
        .expect("should compile planned PBS test plan");
        let inbound = http::Request::new(EdgeBody::empty());
        let request = make_auction_request(
            slot_ids
                .iter()
                .map(|slot_id| {
                    let mut slot = make_slot(
                        slot_id,
                        HashMap::from([(
                            "exampleBidder".to_string(),
                            json!({"placement": "example-placement"}),
                        )]),
                    );
                    slot.formats = formats.to_vec();
                    slot
                })
                .collect(),
        );
        crate::auction::routing::route_auction(request, &inbound, &plan, None)
            .inputs()
            .first()
            .expect("should route planned PBS test slots")
            .clone()
    }

    fn planned_prebid_input(slot_ids: &[&str]) -> ProviderAuctionInput {
        planned_prebid_input_with_formats(
            slot_ids,
            &[AdFormat {
                media_type: MediaType::Banner,
                width: 300,
                height: 250,
            }],
        )
    }

    #[test]
    fn planned_parser_preserves_non_success_debug_and_204_json_parity() {
        let profile = planned_prebid_profile(true);
        let error = futures::executor::block_on(parse_planned_prebid_response(
            "pbs-instance",
            &profile,
            &planned_prebid_input(&["fictional-slot"]),
            prebid_platform_response(
                StatusCode::BAD_GATEWAY,
                Some("application/json"),
                br#"{"errors":{"example":[{"message":" fictional rejection "}]}}"#.to_vec(),
            ),
            42,
            "auction-1",
        ))
        .expect("should classify non-success response");
        assert_eq!(error.provider, "pbs-instance");
        assert_eq!(error.status, crate::auction::types::BidStatus::Error);
        assert_eq!(error.metadata["error_type"], ERROR_TYPE_HTTP_STATUS);
        assert_eq!(error.metadata["http_status"], 502);
        assert_eq!(error.metadata["upstream_message"], "fictional rejection");
        assert_eq!(error.metadata["upstream_message_truncated"], false);

        let no_content = futures::executor::block_on(parse_planned_prebid_response(
            "pbs-instance",
            &profile,
            &planned_prebid_input(&["fictional-slot"]),
            prebid_platform_response(StatusCode::NO_CONTENT, None, Vec::new()),
            7,
            "auction-2",
        ));
        assert!(
            no_content.is_err(),
            "PBS must attempt JSON parsing for every successful status including 204"
        );
    }

    #[test]
    fn planned_parser_validates_top_level_currency_and_preserves_debug_metadata() {
        let profile = planned_prebid_profile(true);
        let input = planned_prebid_input(&["fictional-slot"]);
        let cases = [
            (
                "omitted",
                None,
                crate::auction::types::BidStatus::Success,
                None,
                None,
            ),
            (
                "usd",
                Some(json!("USD")),
                crate::auction::types::BidStatus::Success,
                None,
                None,
            ),
            (
                "lowercase-usd",
                Some(json!("usd")),
                crate::auction::types::BidStatus::Success,
                None,
                None,
            ),
            (
                "eur",
                Some(json!("EUR")),
                crate::auction::types::BidStatus::NoBid,
                Some("EUR"),
                None,
            ),
            (
                "malformed",
                Some(json!(["USD"])),
                crate::auction::types::BidStatus::Error,
                None,
                Some("parse_response"),
            ),
        ];

        for (name, currency, expected_status, unsupported_currency, error_type) in cases {
            let mut body = json!({
                "seatbid": [{
                    "seat": "exampleBidder",
                    "bid": [{
                        "impid": "fictional-slot",
                        "price": 1.25,
                        "w": 300,
                        "h": 250
                    }]
                }],
                "ext": {
                    "responsetimemillis": {"exampleBidder": 12},
                    "errors": {"fictional": []},
                    "warnings": {"fictional": ["warning"]},
                    "debug": {"httpcalls": {"exampleBidder": []}},
                    "prebid": {"bidstatus": [{"bidder": "exampleBidder"}]}
                }
            });
            if let Some(currency) = currency {
                body.as_object_mut()
                    .expect("should build response object")
                    .insert("cur".to_string(), currency);
            }
            let parsed = futures::executor::block_on(parse_planned_prebid_response(
                "pbs-instance",
                &profile,
                &input,
                prebid_platform_response(
                    StatusCode::OK,
                    Some("application/json"),
                    serde_json::to_vec(&body).expect("should serialize planned PBS response"),
                ),
                9,
                name,
            ))
            .expect("currency classification should return a materialized provider response");

            assert_eq!(parsed.status, expected_status, "{name}");
            assert_eq!(
                parsed
                    .metadata
                    .get("unsupported_currency")
                    .and_then(Json::as_str),
                unsupported_currency,
                "{name}"
            );
            assert_eq!(
                parsed.metadata.get("error_type").and_then(Json::as_str),
                error_type,
                "{name}"
            );
            assert_eq!(parsed.metadata["responsetimemillis"]["exampleBidder"], 12);
            assert!(parsed.metadata.contains_key("errors"), "{name}");
            assert!(parsed.metadata.contains_key("warnings"), "{name}");
            assert_eq!(
                parsed.metadata["debug"]["httpcalls"]["exampleBidder"],
                json!([]),
                "{name}"
            );
            assert_eq!(
                parsed.metadata["bidstatus"][0]["bidder"], "exampleBidder",
                "{name}"
            );

            if expected_status == crate::auction::types::BidStatus::Success {
                assert_eq!(parsed.bids.len(), 1, "{name}");
                assert_eq!(parsed.bids[0].currency, DEFAULT_CURRENCY, "{name}");
            } else {
                assert!(parsed.bids.is_empty(), "{name}");
            }
        }
    }

    #[test]
    fn planned_parser_preserves_seat_identity_and_suppression() {
        let profile = planned_prebid_profile(false);
        let mut parsed = futures::executor::block_on(parse_planned_prebid_response(
            "pbs-instance",
            &profile,
            &planned_prebid_input(&["literal", "missing", "non-string"]),
            prebid_platform_response(
                StatusCode::OK,
                Some("application/json"),
                br#"{"seatbid":[{"seat":"unknown","bid":[{"impid":"literal","price":1.0,"w":300,"h":250,"nurl":"https://notify.example/literal","burl":"https://notify.example/literal"}]},{"bid":[{"impid":"missing","price":2.0,"w":300,"h":250,"nurl":"https://notify.example/missing","burl":"https://notify.example/missing"}]},{"seat":4,"bid":[{"impid":"non-string","price":3.0,"w":300,"h":250,"nurl":"https://notify.example/non-string","burl":"https://notify.example/non-string"}]}]}"#.to_vec(),
            ),
            8,
            "auction-3",
        ))
        .expect("should parse seats and fallback delivery bidders");

        assert_eq!(parsed.bids[0].bidder, "unknown");
        assert_eq!(parsed.bids[0].returned_seat.as_deref(), Some("unknown"));
        for bid in &parsed.bids[1..] {
            assert_eq!(bid.bidder, "unknown");
            assert!(bid.returned_seat.is_none());
        }

        crate::auction::openrtb::apply_notification_policy(
            &mut parsed.bids,
            &crate::auction::plan::NotificationPolicy {
                suppress_all: false,
                suppress_seats: std::collections::BTreeSet::from(["unknown".to_string()]),
            },
        );
        assert!(parsed.bids[0].nurl.is_none());
        assert!(parsed.bids[0].burl.is_none());
        for bid in &parsed.bids[1..] {
            assert!(
                bid.nurl.is_some(),
                "fallback bidder must not match seat suppression"
            );
            assert!(
                bid.burl.is_some(),
                "fallback bidder must not match seat suppression"
            );
        }
    }

    #[test]
    fn planned_parser_rejects_unrequested_mismatched_and_negative_bids() {
        let profile = planned_prebid_profile(false);
        let input = planned_prebid_input(&["requested"]);
        let parsed = futures::executor::block_on(parse_planned_prebid_response(
            "pbs-instance",
            &profile,
            &input,
            prebid_platform_response(
                StatusCode::OK,
                Some("application/json"),
                br#"{"seatbid":[{"bid":[{"impid":"requested","price":1.0,"w":300,"h":250},{"impid":"unrequested","price":2.0,"w":300,"h":250},{"impid":"requested","price":3.0,"w":1,"h":1},{"impid":"requested","price":-1.0,"w":300,"h":250}]}]}"#.to_vec(),
            ),
            42,
            "auction-validation",
        ))
        .expect("should parse planned PBS response");

        assert_eq!(parsed.bids.len(), 1, "should retain only the admitted bid");
        assert_eq!(
            parsed.bids[0].slot_id, "requested",
            "should retain the requested impression"
        );
        assert_eq!(
            parsed.bids[0].price,
            Some(1.0),
            "should retain the admitted price"
        );
        assert_eq!(
            parsed.metadata["response_admission"]["rejected_bid_count"], 3,
            "should report all rejected bids"
        );
        assert_eq!(
            parsed.metadata["response_admission"]["rejection_reasons"]["unrequested_impression"], 1,
            "should report the unrequested impression"
        );
        assert_eq!(
            parsed.metadata["response_admission"]["rejection_reasons"]["dimension_mismatch"], 1,
            "should report the dimension mismatch"
        );
        assert_eq!(
            parsed.metadata["response_admission"]["rejection_reasons"]["invalid_bid"], 1,
            "should report the invalid bid"
        );
    }

    #[test]
    fn openrtb_shared_types_admission_prebid_preserves_cache_and_siblings() {
        let provider = PrebidAuctionProvider::new(base_config());
        let input = planned_prebid_input(&["fictional-slot"]);
        let profile = planned_prebid_profile(false);
        let wire = json!({
            "id": "unrelated-response",
            "seatbid": [{
                "seat": "fictional-seat",
                "bid": [{
                    "id": null,
                    "impid": "fictional-slot",
                    "price": 1.5,
                    "adm": "<div>Fictional ad</div>",
                    "w": 300,
                    "h": 250,
                    "adomain": ["advertiser.example", 42],
                    "nurl": "https://notifications.example/win",
                    "burl": "https://notifications.example/bill",
                    "adid": "fictional-ad",
                    "crid": "fictional-creative",
                    "ext": {
                        "prebid": {"cache": {"bids": {
                            "cacheId": "fictional-cache",
                            "url": "https://cache.example/cache?discard=query"
                        }}},
                        "unknown": {"private": "do-not-forward"}
                    }
                }, {
                    "id": "malformed",
                    "impid": "fictional-slot",
                    "price": "invalid",
                    "w": 300,
                    "h": 250
                }]
            }],
            "ext": {
                "responsetimemillis": {"fictional-seat": 9},
                "errors": {"fictional-seat": []},
                "warnings": {"fictional-seat": ["fictional-warning"]},
                "debug": {"private": "do-not-forward"},
                "prebid": {"bidstatus": [{"private": "do-not-forward"}]}
            }
        });
        for malformed_first in [false, true] {
            let mut wire = wire.clone();
            if malformed_first {
                wire["seatbid"][0]["bid"]
                    .as_array_mut()
                    .expect("should contain PBS sibling fixtures")
                    .reverse();
            }
            let mut legacy = provider.parse_openrtb_response(&wire, 9);
            provider.enrich_response_metadata(&wire, &mut legacy);
            let mut planned = parse_planned_prebid_openrtb("pbs-instance", &input, &wire, 9);
            enrich_planned_prebid_metadata(&profile, &wire, &mut planned);

            assert_eq!(
                legacy.bids.len(),
                1,
                "should retain the valid legacy PBS sibling"
            );
            assert_eq!(
                planned.bids.len(),
                1,
                "should retain the valid planned PBS sibling"
            );
            assert!(
                legacy.bids[0].returned_seat.is_none(),
                "should preserve the legacy seat contract"
            );
            assert_eq!(
                planned.bids[0].returned_seat.as_deref(),
                Some("fictional-seat"),
                "should retain the planned upstream seat"
            );
            for response in [&legacy, &planned] {
                assert_eq!(
                    response.status,
                    crate::auction::types::BidStatus::Success,
                    "should retain the valid PBS sibling"
                );
                assert_eq!(
                    serde_json::to_value(&response.bids)
                        .expect("should serialize admitted PBS bids"),
                    json!([{
                        "slot_id": "fictional-slot",
                        "price": 1.5,
                        "currency": "USD",
                        "creative": "<div>Fictional ad</div>",
                        "adomain": ["advertiser.example"],
                        "bidder": "fictional-seat",
                        "width": 300,
                        "height": 250,
                        "nurl": "https://notifications.example/win",
                        "burl": "https://notifications.example/bill",
                        "ad_id": "fictional-ad",
                        "creative_id": "fictional-creative",
                        "cache_id": "fictional-cache",
                        "cache_host": "cache.example",
                        "cache_path": "/cache",
                        "metadata": {}
                    }]),
                    "should preserve the complete PBS projection without inventing an ID or forwarding extensions"
                );
            }
            let metadata = json!({
                "responsetimemillis": {"fictional-seat": 9},
                "errors": {"fictional-seat": []},
                "warnings": {"fictional-seat": ["fictional-warning"]}
            });
            assert_eq!(
                serde_json::to_value(&legacy.metadata)
                    .expect("should serialize legacy PBS metadata"),
                metadata,
                "should retain permitted metadata and exclude debug data"
            );
            let mut planned_metadata = metadata;
            planned_metadata["response_admission"] = json!({
                "rejected_bid_count": 1,
                "rejection_reasons": {"invalid_bid": 1}
            });
            assert_eq!(
                serde_json::to_value(&planned.metadata)
                    .expect("should serialize planned PBS metadata"),
                planned_metadata,
                "should also account for the rejected planned sibling"
            );
        }
    }

    #[test]
    fn planned_parser_infers_only_unambiguous_missing_dimensions() {
        let profile = planned_prebid_profile(false);
        let input = planned_prebid_input(&["requested"]);
        let inferred = futures::executor::block_on(parse_planned_prebid_response(
            "pbs-instance",
            &profile,
            &input,
            prebid_platform_response(
                StatusCode::OK,
                Some("application/json"),
                br#"{"seatbid":[{"bid":[{"impid":"requested","price":1.0}]}]}"#.to_vec(),
            ),
            42,
            "auction-inferred",
        ))
        .expect("should parse planned PBS response");
        assert_eq!(
            inferred.status,
            crate::auction::types::BidStatus::Success,
            "should admit a bid with inferable dimensions"
        );
        assert_eq!(
            inferred.bids[0].width, 300,
            "should infer the requested width"
        );
        assert_eq!(
            inferred.bids[0].height, 250,
            "should infer the requested height"
        );

        let formats = vec![
            AdFormat {
                media_type: MediaType::Banner,
                width: 300,
                height: 250,
            },
            AdFormat {
                media_type: MediaType::Banner,
                width: 320,
                height: 50,
            },
        ];
        let input = planned_prebid_input_with_formats(&["requested"], &formats);
        let ambiguous = futures::executor::block_on(parse_planned_prebid_response(
            "pbs-instance",
            &profile,
            &input,
            prebid_platform_response(
                StatusCode::OK,
                Some("application/json"),
                br#"{"seatbid":[{"bid":[{"impid":"requested","price":1.0}]}]}"#.to_vec(),
            ),
            42,
            "auction-ambiguous",
        ))
        .expect("should parse planned PBS response");
        assert_eq!(
            ambiguous.status,
            crate::auction::types::BidStatus::NoBid,
            "should reject a bid with ambiguous dimensions"
        );
        assert_eq!(
            ambiguous.metadata["response_admission"]["rejected_bid_count"], 1,
            "should report the rejected bid"
        );
        assert_eq!(
            ambiguous.metadata["response_admission"]["rejection_reasons"]["ambiguous_dimensions"],
            1,
            "should report the ambiguous dimensions"
        );
    }

    #[test]
    fn planned_parser_matches_legacy_error_content_type_and_debug_metadata() {
        let debug_profile = planned_prebid_profile(true);
        for (content_type, body, expected_message) in [
            (
                Some("application/json"),
                br#"{"message":" JSON rejection "}"#.as_slice(),
                Some("JSON rejection"),
            ),
            (
                Some("text/plain; charset=utf-8"),
                b" plain text rejection ".as_slice(),
                Some("plain text rejection"),
            ),
            (
                Some("text/html"),
                b"<html><body>proxy failure</body></html>".as_slice(),
                None,
            ),
            (
                Some("application/octet-stream"),
                b"unsupported plain text".as_slice(),
                None,
            ),
        ] {
            let parsed = futures::executor::block_on(parse_planned_prebid_response(
                "pbs-instance",
                &debug_profile,
                &planned_prebid_input(&["fictional-slot"]),
                prebid_platform_response(StatusCode::BAD_REQUEST, content_type, body.to_vec()),
                42,
                "auction-content-type",
            ))
            .expect("should classify non-success response");
            assert_eq!(
                parsed
                    .metadata
                    .get("upstream_message")
                    .and_then(Json::as_str),
                expected_message,
                "should match legacy error content-type handling"
            );
        }

        let no_debug = planned_prebid_profile(false);
        let parsed = futures::executor::block_on(parse_planned_prebid_response(
            "pbs-instance",
            &no_debug,
            &planned_prebid_input(&["fictional-slot"]),
            prebid_platform_response(
                StatusCode::BAD_REQUEST,
                Some("application/json"),
                br#"{"message":"must stay hidden"}"#.to_vec(),
            ),
            42,
            "auction-no-debug",
        ))
        .expect("should classify non-success response without debug metadata");
        assert!(
            !parsed.metadata.contains_key("upstream_message")
                && !parsed.metadata.contains_key("upstream_message_truncated"),
            "debug-disabled planned PBS must not expose upstream error metadata"
        );
    }

    #[test]
    fn parse_bid_extracts_cache_id_from_ext_prebid_cache_bids() {
        let bid_json = serde_json::json!({
            "id": "bid-id-123",
            "impid": "atf_sidebar_ad",
            "price": 1.50,
            "adm": "<div>ad</div>",
            "w": 300,
            "h": 250,
            "ext": {
                "prebid": {
                    "cache": {
                        "bids": {
                            "url": "https://openads.adsrvr.org/cache?uuid=f47447a0-b759-4f2f-9887-af458b79b570",
                            "cacheId": "f47447a0-b759-4f2f-9887-af458b79b570"
                        }
                    }
                }
            }
        });
        let provider = PrebidAuctionProvider::new(base_config());
        let bid = provider
            .parse_bid(&bid_json, "thetradedesk")
            .expect("should parse bid");
        assert_eq!(
            bid.cache_id.as_deref(),
            Some("f47447a0-b759-4f2f-9887-af458b79b570"),
            "should extract cacheId as cache_id"
        );
        assert_eq!(
            bid.cache_host.as_deref(),
            Some("openads.adsrvr.org"),
            "should extract host from cache URL"
        );
        assert_eq!(
            bid.cache_path.as_deref(),
            Some("/cache"),
            "should extract path from cache URL"
        );
    }

    #[test]
    fn parse_bid_sets_cache_fields_to_none_when_no_cache_entry() {
        let bid_json = serde_json::json!({
            "id": "bid-id-456",
            "impid": "atf_sidebar_ad",
            "price": 0.50,
            "w": 300,
            "h": 250
        });
        let provider = PrebidAuctionProvider::new(base_config());
        let bid = provider
            .parse_bid(&bid_json, "appnexus")
            .expect("should parse bid");
        assert!(bid.cache_id.is_none(), "should be None when cache absent");
        assert!(bid.cache_host.is_none(), "should be None when cache absent");
        assert!(bid.cache_path.is_none(), "should be None when cache absent");
    }

    #[test]
    fn parse_bid_handles_malformed_cache_url_gracefully() {
        let bid_json = serde_json::json!({
            "id": "bid-id-789",
            "impid": "atf_sidebar_ad",
            "price": 0.50,
            "w": 300,
            "h": 250,
            "ext": {
                "prebid": {
                    "cache": {
                        "bids": {
                            "url": "not-a-valid-url",
                            "cacheId": "some-uuid"
                        }
                    }
                }
            }
        });
        let provider = PrebidAuctionProvider::new(base_config());
        let bid = provider
            .parse_bid(&bid_json, "appnexus")
            .expect("should parse bid without panicking");
        assert_eq!(
            bid.cache_id.as_deref(),
            Some("some-uuid"),
            "should still extract cacheId even if URL is malformed"
        );
        assert!(
            bid.cache_host.is_none(),
            "should be None when URL parse fails"
        );
        assert!(
            bid.cache_path.is_none(),
            "should be None when URL parse fails"
        );
    }

    #[test]
    fn parse_bid_includes_nurl_and_burl_by_default() {
        let bid_json = serde_json::json!({
            "impid": "atf_sidebar_ad",
            "price": 1.50,
            "w": 300,
            "h": 250,
            "nurl": "https://ssp.example/win?id=abc123",
            "burl": "https://ssp.example/bill?id=abc123"
        });
        let provider = PrebidAuctionProvider::new(base_config());
        let bid = provider
            .parse_bid(&bid_json, "appnexus")
            .expect("should parse bid");
        assert_eq!(
            bid.nurl.as_deref(),
            Some("https://ssp.example/win?id=abc123"),
            "should include nurl when suppress_nurl is false"
        );
        assert_eq!(
            bid.burl.as_deref(),
            Some("https://ssp.example/bill?id=abc123"),
            "should include burl when suppress_nurl is false"
        );
    }

    #[test]
    fn parse_bid_strips_nurl_and_burl_when_suppress_nurl_enabled() {
        let bid_json = serde_json::json!({
            "impid": "atf_sidebar_ad",
            "price": 1.50,
            "w": 300,
            "h": 250,
            "nurl": "https://ssp.example/win?id=abc123",
            "burl": "https://ssp.example/bill?id=abc123"
        });
        let config = LegacyPrebidServerConfig {
            suppress_nurl: true,
            ..base_config()
        };
        let provider = PrebidAuctionProvider::new(config);
        let bid = provider
            .parse_bid(&bid_json, "appnexus")
            .expect("should parse bid");
        assert_eq!(
            bid.nurl, None,
            "should strip nurl when suppress_nurl is true"
        );
        assert_eq!(
            bid.burl, None,
            "should strip burl when suppress_nurl is true"
        );
    }

    #[test]
    fn parse_bid_strips_nurl_and_burl_for_configured_suppressed_bidder_only() {
        let bid_json = serde_json::json!({
            "impid": "atf_sidebar_ad",
            "price": 1.50,
            "w": 300,
            "h": 250,
            "nurl": "https://ssp.example/win?id=abc123",
            "burl": "https://ssp.example/bill?id=abc123"
        });
        let config = LegacyPrebidServerConfig {
            suppress_nurl_bidders: vec!["appnexus".to_string()],
            ..base_config()
        };
        let provider = PrebidAuctionProvider::new(config);

        let suppressed_bid = provider
            .parse_bid(&bid_json, "appnexus")
            .expect("should parse suppressed bidder bid");
        let preserved_bid = provider
            .parse_bid(&bid_json, "openx")
            .expect("should parse unsuppressed bidder bid");

        assert_eq!(
            suppressed_bid.nurl, None,
            "should strip nurl only for the configured bidder"
        );
        assert_eq!(
            suppressed_bid.burl, None,
            "should strip burl only for the configured bidder"
        );
        assert_eq!(
            preserved_bid.nurl.as_deref(),
            Some("https://ssp.example/win?id=abc123"),
            "should preserve nurl for bidders not configured for suppression"
        );
        assert_eq!(
            preserved_bid.burl.as_deref(),
            Some("https://ssp.example/bill?id=abc123"),
            "should preserve burl for bidders not configured for suppression"
        );
    }

    #[test]
    fn parse_bid_preserves_ad_id_alongside_cache_id() {
        let bid_json = serde_json::json!({
            "id": "bid-impression-id",
            "impid": "atf_sidebar_ad",
            "adid": "bidder-ad-id-abc",
            "price": 1.0,
            "w": 300,
            "h": 250,
            "ext": {
                "prebid": {
                    "cache": {
                        "bids": {
                            "url": "https://cache.example.com/cache",
                            "cacheId": "cache-uuid-xyz"
                        }
                    }
                }
            }
        });
        let provider = PrebidAuctionProvider::new(base_config());
        let bid = provider
            .parse_bid(&bid_json, "appnexus")
            .expect("should parse bid");
        assert_eq!(
            bid.ad_id.as_deref(),
            Some("bidder-ad-id-abc"),
            "should keep ad_id from adid field"
        );
        assert_eq!(
            bid.cache_id.as_deref(),
            Some("cache-uuid-xyz"),
            "should extract cache UUID separately"
        );
        assert_eq!(
            bid.bid_id.as_deref(),
            Some("bid-impression-id"),
            "should keep the OpenRTB bid id separate from ad_id"
        );
    }

    #[test]
    fn parse_bid_keeps_bid_id_when_adid_and_cache_are_absent() {
        // The shape that leaves hb_adid with no other source: `id` is mandatory
        // per OpenRTB, `adid` is optional and omitted by some bidders, and no
        // Prebid Cache entry exists because the creative ships inline.
        let bid_json = serde_json::json!({
            "id": "019f7e2a-b45b-70b0-a2d1-b651c430700b",
            "impid": "atf_sidebar_ad",
            "price": 1.0,
            "w": 300,
            "h": 250,
        });
        let provider = PrebidAuctionProvider::new(base_config());
        let bid = provider
            .parse_bid(&bid_json, "example-bidder")
            .expect("should parse bid");
        assert!(
            bid.returned_seat.is_none(),
            "legacy PBS parsing must not attach planned telemetry identity"
        );
        assert_eq!(
            bid.bid_id.as_deref(),
            Some("019f7e2a-b45b-70b0-a2d1-b651c430700b"),
            "should populate bid_id from the OpenRTB bid id"
        );
        assert!(bid.ad_id.is_none(), "should not synthesize ad_id from id");
        assert!(
            bid.cache_id.is_none(),
            "should not synthesize cache_id from id"
        );
    }

    #[test]
    fn parse_bid_treats_blank_bid_id_as_absent() {
        // A blank hb_adid is falsey on the page, so carrying an empty `id`
        // forward would be no better than omitting the field.
        let bid_json = serde_json::json!({
            "id": "",
            "impid": "atf_sidebar_ad",
            "price": 1.0,
            "w": 300,
            "h": 250,
        });
        let provider = PrebidAuctionProvider::new(base_config());
        let bid = provider
            .parse_bid(&bid_json, "example-bidder")
            .expect("should parse bid");
        assert!(
            bid.bid_id.is_none(),
            "should treat an empty OpenRTB bid id as absent"
        );
    }

    #[test]
    fn planned_transport_omits_malformed_cookie_bytes_and_preserves_attested_xff() {
        let inbound = http::Request::builder()
            .uri("https://publisher.example/auction")
            .header(
                header::COOKIE,
                HeaderValue::from_bytes(b"session=fictional;\xffbroken")
                    .expect("should build malformed cookie header"),
            )
            .header(header::USER_AGENT, "Fictional Browser/2")
            .header("x-forwarded-for", "198.51.100.8")
            .body(EdgeBody::empty())
            .expect("should build inbound request");
        let plan =
            crate::auction::plan::AuctionPlan::compile(crate::auction::plan::AuctionPlanConfig {
                timeout_ms: 321,
                providers: std::collections::BTreeMap::new(),
                bidders: std::collections::BTreeMap::new(),
                mediator: None,
                request_signing: None,
                mtls_slot: Default::default(),
            })
            .expect("should compile empty plan");
        let routed = crate::auction::routing::route_auction(
            canonical_parity_auction_request(),
            &inbound,
            &plan,
            Some(std::net::IpAddr::from([203, 0, 113, 9])),
        );
        let mut outbound = http::Request::builder()
            .uri("https://pbs.example.test/openrtb2/auction")
            .body(EdgeBody::empty())
            .expect("should build outbound request");

        apply_prebid_transport_headers(
            routed.prebid_transport_headers(),
            outbound.headers_mut(),
            ConsentForwardingMode::OpenrtbOnly,
            routed.attested_client_ip(),
        );

        assert_eq!(
            outbound
                .headers()
                .get(header::COOKIE)
                .map(HeaderValue::as_bytes),
            None,
            "should omit malformed cookie bytes"
        );
        assert_eq!(
            outbound
                .headers()
                .get("x-forwarded-for")
                .and_then(|value| value.to_str().ok()),
            Some("203.0.113.9"),
            "should use only attested XFF"
        );
    }

    #[test]
    fn prebid_cookie_policy_rebuilds_only_valid_consent_pairs() {
        for mode in [
            ConsentForwardingMode::Both,
            ConsentForwardingMode::CookiesOnly,
            ConsentForwardingMode::OpenrtbOnly,
        ] {
            for (input, allowed) in [
                (None, None),
                (Some(""), None),
                (
                    Some("ts-ec=secret; ts-eids=secret; sharedId=secret; session=secret"),
                    None,
                ),
                (
                    Some(
                        "EUCONSENT-V2=secret; x__gpp=secret; __gpp_sid_extra=secret; us_privacy_extra=secret",
                    ),
                    None,
                ),
                (
                    Some(
                        "euconsent-v2; =secret; __gpp=bad value; __gpp_sid=2,session=secret; us_privacy=bad,session=secret; __gpp_sid=\"unterminated",
                    ),
                    None,
                ),
                (
                    Some("euconsent-v2=bad\\value; __gpp=bad\"quote; us_privacy=bad\tvalue"),
                    None,
                ),
                (
                    Some(
                        " session=secret ; euconsent-v2=TC==; __gpp=GPP; __gpp_sid=2,6; us_privacy=1YNN",
                    ),
                    Some("euconsent-v2=TC==; __gpp=GPP; __gpp_sid=2,6; us_privacy=1YNN"),
                ),
                (
                    Some("euconsent-v2=\"TC==\"; __gpp=; __gpp_sid=2; us_privacy=1YNN"),
                    Some("euconsent-v2=\"TC==\"; __gpp=; __gpp_sid=2; us_privacy=1YNN"),
                ),
                (
                    Some("__gpp=first; session=secret; __gpp=second"),
                    Some("__gpp=second"),
                ),
            ] {
                let mut inbound = http::Request::new(EdgeBody::empty());
                if let Some(input) = input {
                    inbound.headers_mut().insert(
                        header::COOKIE,
                        HeaderValue::from_str(input).expect("should build cookie header"),
                    );
                }
                let mut outbound = http::Request::new(EdgeBody::empty());
                outbound
                    .headers_mut()
                    .append(header::COOKIE, HeaderValue::from_static("stale=secret"));
                outbound
                    .headers_mut()
                    .append(header::COOKIE, HeaderValue::from_static("another=secret"));

                copy_request_headers(&inbound, outbound.headers_mut(), mode, None);

                let expected = if mode == ConsentForwardingMode::OpenrtbOnly {
                    None
                } else {
                    allowed
                };
                assert_eq!(
                    outbound
                        .headers()
                        .get(header::COOKIE)
                        .and_then(|value| value.to_str().ok()),
                    expected,
                    "should rebuild only valid allowed pairs for {mode:?} with {input:?}"
                );
                assert_eq!(
                    outbound.headers().get_all(header::COOKIE).iter().count(),
                    usize::from(expected.is_some()),
                    "should remove stale destination cookies"
                );
            }
            for bytes in [
                b"euconsent-v2=TC; session=secret;\xffbroken".as_slice(),
                b"__gpp=GPP;\xc3\xa9=secret".as_slice(),
            ] {
                let mut inbound = http::Request::new(EdgeBody::empty());
                inbound.headers_mut().insert(
                    header::COOKIE,
                    HeaderValue::from_bytes(bytes).expect("should build non-ASCII header"),
                );
                let mut outbound = http::Request::new(EdgeBody::empty());

                copy_request_headers(&inbound, outbound.headers_mut(), mode, None);

                assert!(
                    !outbound.headers().contains_key(header::COOKIE),
                    "should omit unreadable headers in {mode:?}"
                );
            }
        }
    }

    #[test]
    fn prebid_cookie_selection_matches_extraction_and_preserves_safe_framing() {
        for (input, expected, requires_body) in [
            ("us_privacy = 1YYN", Some("us_privacy=1YYN"), false),
            (
                "__Host-ts-tcf=TC-example",
                Some("euconsent-v2=TC-example"),
                false,
            ),
            (
                "__Host-ts-tcf=bridge; euconsent-v2=publisher",
                Some("euconsent-v2=publisher"),
                false,
            ),
            (
                "euconsent-v2=\"TC==\"; __gpp_sid=\"2, 6\"",
                Some("euconsent-v2=\"TC==\"; __gpp_sid=\"2,6\""),
                false,
            ),
            (
                "__gpp_sid=2, 6; __gpp_sid=7, 8",
                Some("__gpp_sid=7,8"),
                false,
            ),
            ("__gpp_sid=-1", Some("__gpp_sid=-1"), false),
            ("__gpp_sid=\" -1 \"", Some("__gpp_sid=\"-1\""), false),
            ("__gpp_sid=0", Some("__gpp_sid=0"), false),
            ("__gpp_sid=-1, 7", Some("__gpp_sid=-1,7"), false),
            (
                "__gpp_sid=-2, 7; us_privacy=1YYN",
                Some("us_privacy=1YYN"),
                true,
            ),
            (
                "__gpp=first; __gpp=bad\\value; us_privacy=1YYN",
                Some("us_privacy=1YYN"),
                true,
            ),
            ("__gpp_sid=\"", None, true),
            (
                "__gpp_sid=2, session=secret; us_privacy=1YYN",
                Some("us_privacy=1YYN"),
                true,
            ),
            (
                "__gpp_sid=2,; us_privacy=1YYN",
                Some("us_privacy=1YYN"),
                true,
            ),
            (
                "__gpp=bad\"quote; us_privacy=1YYN",
                Some("us_privacy=1YYN"),
                true,
            ),
        ] {
            let header = HeaderValue::from_str(input).expect("should build cookie header");
            let selected = PrebidConsentCookies::from_header(Some(&header));
            assert_eq!(
                selected
                    .header
                    .as_ref()
                    .and_then(|value| value.to_str().ok()),
                expected,
                "should select safe last consent values from {input:?}"
            );
            assert_eq!(
                selected.requires_body(),
                requires_body,
                "should retain unrepresentable consent in the body for {input:?}"
            );
        }
    }

    #[test]
    fn prebid_cookie_fallback_carries_gdpr_applicability_only_with_tc_or_gpp() {
        let context = crate::consent::ConsentContext {
            raw_tc_string: Some("fictional-tcf".to_string()),
            raw_gpp_string: Some("fictional-gpp".to_string()),
            gpp_section_ids: Some(vec![2]),
            raw_us_privacy: Some("1YNN".to_string()),
            gdpr_applies: true,
            jurisdiction: crate::consent::jurisdiction::Jurisdiction::Gdpr,
            source: crate::consent::ConsentSource::Cookie,
            ..Default::default()
        };
        for (input, carries_gdpr) in [
            ("euconsent-v2=bad\\value; __gpp=GPP; us_privacy=1YNN", true),
            ("euconsent-v2=TC; __gpp=bad\\value; us_privacy=1YNN", true),
            ("euconsent-v2=TC; __gpp_sid=2,; us_privacy=1YNN", true),
            ("euconsent-v2=TC; __gpp=GPP; us_privacy=bad\\value", false),
        ] {
            let header = HeaderValue::from_str(input).expect("should build cookie header");
            let selected = PrebidConsentCookies::from_header(Some(&header))
                .body_consent(Some(&context), ConsentForwardingMode::CookiesOnly)
                .expect("should fall back for the unsafe signal");

            assert_eq!(
                selected.gdpr_applies, carries_gdpr,
                "should carry GDPR applicability only with TC or GPP for {input:?}"
            );
            assert_eq!(
                selected.jurisdiction,
                if carries_gdpr {
                    crate::consent::jurisdiction::Jurisdiction::Gdpr
                } else {
                    crate::consent::jurisdiction::Jurisdiction::Unknown
                },
                "should carry jurisdiction only with TC or GPP for {input:?}"
            );
        }
    }

    #[test]
    fn copy_request_headers_replaces_client_supplied_xff_with_attested_ip() {
        let from = http::Request::builder()
            .uri("https://publisher.example.com/")
            .header("x-forwarded-for", "6.6.6.6")
            .header(header::USER_AGENT, "test-agent")
            .body(EdgeBody::empty())
            .expect("should build inbound request");
        let mut to = http::Request::builder()
            .uri("https://pbs.example.com/openrtb2/auction")
            .body(EdgeBody::empty())
            .expect("should build outbound request");

        copy_request_headers(
            &from,
            to.headers_mut(),
            ConsentForwardingMode::Both,
            Some(std::net::IpAddr::from([203, 0, 113, 7])),
        );

        assert_eq!(
            to.headers()
                .get("x-forwarded-for")
                .and_then(|v| v.to_str().ok()),
            Some("203.0.113.7"),
            "should synthesize XFF from the platform-attested client IP, not the spoofable inbound header"
        );
        assert_eq!(
            to.headers()
                .get(header::USER_AGENT)
                .and_then(|v| v.to_str().ok()),
            Some("test-agent"),
            "should still copy the browser User-Agent"
        );
    }

    #[test]
    fn copy_request_headers_omits_xff_without_attested_client_ip() {
        let from = http::Request::builder()
            .uri("https://publisher.example.com/")
            .header("x-forwarded-for", "6.6.6.6")
            .body(EdgeBody::empty())
            .expect("should build inbound request");
        let mut to = http::Request::builder()
            .uri("https://pbs.example.com/openrtb2/auction")
            .body(EdgeBody::empty())
            .expect("should build outbound request");

        copy_request_headers(&from, to.headers_mut(), ConsentForwardingMode::Both, None);

        assert!(
            !to.headers().contains_key("x-forwarded-for"),
            "should not forward the client-supplied XFF when no attested IP exists"
        );
    }

    fn header_value<'a>(headers: &'a [(String, Vec<u8>)], name: &str) -> Option<&'a [u8]> {
        headers
            .iter()
            .find(|(header_name, _)| header_name.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_slice())
    }

    #[test]
    fn dispatch_preserves_pbs_transport_header_and_cookie_matrix() {
        for (mode, cookie, expected_cookie) in [
            (
                ConsentForwardingMode::Both,
                HeaderValue::from_static("session=fictional; euconsent-v2=fictional-tcf"),
                Some(b"euconsent-v2=fictional-tcf".as_slice()),
            ),
            (
                ConsentForwardingMode::CookiesOnly,
                HeaderValue::from_static("session=fictional; euconsent-v2=fictional-tcf"),
                Some(b"euconsent-v2=fictional-tcf".as_slice()),
            ),
            (
                ConsentForwardingMode::OpenrtbOnly,
                HeaderValue::from_static("session=fictional; euconsent-v2=fictional-tcf"),
                None,
            ),
            (
                ConsentForwardingMode::OpenrtbOnly,
                HeaderValue::from_static("euconsent-v2=fictional-tcf; us_privacy=1YNN"),
                None,
            ),
            (
                ConsentForwardingMode::OpenrtbOnly,
                HeaderValue::from_bytes(b"session=fictional;\xffbroken")
                    .expect("should build malformed cookie header"),
                None,
            ),
        ] {
            let services = crate::platform::test_support::noop_services_with_client_ip(
                std::net::IpAddr::from([203, 0, 113, 9]),
            );
            let settings = make_settings();
            let mut config = base_config();
            config.consent_forwarding = mode;
            let provider = PrebidAuctionProvider::new(config);
            let auction_request = create_test_auction_request();
            let inbound = http::Request::builder()
                .uri("https://pub.example/auction")
                .header(
                    header::REFERER,
                    "https://referrer.example/story?fictional=1",
                )
                .header(header::USER_AGENT, "Fictional Browser/1.0")
                .header(header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
                .header("x-forwarded-for", "198.51.100.8")
                .header(header::COOKIE, cookie)
                .body(EdgeBody::empty())
                .expect("should build inbound request");
            let context = AuctionContext {
                settings: &settings,
                request: &inbound,
                timeout_ms: 321,
                provider_responses: None,
                services: &services,
            };

            let request = unsent_bid_request(&provider, &auction_request, &context);
            let headers = request
                .headers()
                .iter()
                .map(|(name, value)| (name.as_str().to_owned(), value.as_bytes().to_vec()))
                .collect::<Vec<_>>();
            let headers = &headers;
            assert_eq!(
                header_value(headers, "referer"),
                Some(b"https://referrer.example/story?fictional=1".as_slice())
            );
            assert_eq!(
                header_value(headers, "user-agent"),
                Some(b"Fictional Browser/1.0".as_slice())
            );
            assert_eq!(
                header_value(headers, "accept-language"),
                Some(b"en-US,en;q=0.9".as_slice())
            );
            assert_eq!(
                header_value(headers, "x-forwarded-for"),
                Some(b"203.0.113.9".as_slice()),
                "should replace spoofable XFF with platform-attested IP"
            );
            assert_eq!(header_value(headers, "cookie"), expected_cookie);

            let body: Json = serde_json::from_slice(&request_body(request))
                .expect("should parse PBS request body");
            assert_eq!(
                body["site"]["ref"], "https://referrer.example/story?fictional=1",
                "should place the raw Referer in PBS site.ref as well as forwarding it"
            );
        }
    }

    #[test]
    fn pbs_request_serialization_goldens_cover_disabled_and_deterministic_enabled_signing() {
        let provider = PrebidAuctionProvider::new(base_config());
        let auction_request = canonical_parity_auction_request();
        let settings = make_settings();
        let inbound = http::Request::builder()
            .uri("https://edge.example/auction")
            .header(
                header::REFERER,
                "https://referrer.example/story?fictional=1",
            )
            .header(header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
            .body(EdgeBody::empty())
            .expect("should build inbound request");
        let services = crate::platform::test_support::noop_services();
        let context = AuctionContext {
            settings: &settings,
            request: &inbound,
            timeout_ms: 321,
            provider_responses: None,
            services: &services,
        };
        let request_info = RequestInfo {
            host: "publisher.example".to_string(),
            scheme: "https".to_string(),
        };
        let disabled = provider.to_openrtb(&auction_request, &context, None, request_info.clone());
        let disabled =
            serde_json::to_string(&disabled).expect("should serialize disabled PBS request");
        let disabled_value: Json =
            serde_json::from_str(&disabled).expect("should parse disabled PBS golden request");
        assert_eq!(
            disabled_value["user"]["ext"]["ConsentedProvidersSettings"]["consented_providers"],
            json!("fictional-ac"),
            "should retain Google Additional Consent only in PBS's existing extension"
        );
        assert_eq!(
            disabled_value,
            r#"{"id":"fictional-auction","imp":[{"id":"fictional-slot","banner":{"format":[{"w":300,"h":250},{"w":728,"h":90}]},"tagid":"fictional-slot","bidfloor":1.0,"bidfloorcur":"USD","secure":1,"ext":{"prebid":{"bidder":{"exampleBidder":{"placement":"fictional-placement"}}}}}],"site":{"domain":"publisher.example","page":"https://publisher.example/article","ref":"https://referrer.example/story?fictional=1","publisher":{"domain":"publisher.example"}},"device":{"geo":{"lat":12.34,"lon":56.78,"type":2,"country":"US","region":"CA","metro":"501","city":"Example City"},"ua":"Fictional Browser","ip":"192.0.2.10","language":"en"},"user":{"id":"fictional-user","consent":"fictional-tcf","eids":[{"source":"identity.example","uids":[{"id":"fictional-uid","atype":1}]}],"ext":{"ConsentedProvidersSettings":{"consented_providers":"fictional-ac"},"consent":"fictional-tcf"}},"tmax":321,"cur":["USD"],"regs":{"gdpr":1,"us_privacy":"1YNN","gpp":"fictional-gpp","gpp_sid":[2,6],"ext":{"gdpr":1,"gpp":"fictional-gpp","gpp_sid":[2,6],"us_privacy":"1YNN"}},"ext":{"prebid":{},"trusted_server":{"request_host":"publisher.example","request_scheme":"https"}}}"#.parse::<serde_json::Value>().expect("should parse the current wire fixture"),
            "should preserve the complete disabled PBS wire shape"
        );

        let mut config_data = HashMap::new();
        config_data.insert("current-kid".to_string(), "fictional-kid".to_string());
        let mut secret_data = HashMap::new();
        secret_data.insert(
            "fictional-kid".to_string(),
            base64::engine::general_purpose::STANDARD
                .encode([7_u8; 32])
                .into_bytes(),
        );
        let signing_services = build_services_with_config_and_secret(
            HashMapConfigStore::new(config_data),
            HashMapSecretStore::new(secret_data),
        );
        let signer = RequestSigner::from_services(&signing_services)
            .expect("should load deterministic test signer");
        let signing = SigningParams {
            request_id: "fictional-auction".to_string(),
            request_host: "publisher.example".to_string(),
            request_scheme: "https".to_string(),
            timestamp: 1_706_900_000,
        };
        let signature = signer
            .sign_request(&signing)
            .expect("should sign deterministic PBS request");
        let enabled = provider.to_openrtb(
            &auction_request,
            &context,
            Some((&signer, signature, &signing)),
            request_info,
        );
        let enabled = serde_json::to_value(&enabled).expect("should serialize enabled PBS request");
        assert_eq!(
            enabled,
            r#"{"id":"fictional-auction","imp":[{"id":"fictional-slot","banner":{"format":[{"w":300,"h":250},{"w":728,"h":90}]},"tagid":"fictional-slot","bidfloor":1.0,"bidfloorcur":"USD","secure":1,"ext":{"prebid":{"bidder":{"exampleBidder":{"placement":"fictional-placement"}}}}}],"site":{"domain":"publisher.example","page":"https://publisher.example/article","ref":"https://referrer.example/story?fictional=1","publisher":{"domain":"publisher.example"}},"device":{"geo":{"lat":12.34,"lon":56.78,"type":2,"country":"US","region":"CA","metro":"501","city":"Example City"},"ua":"Fictional Browser","ip":"192.0.2.10","language":"en"},"user":{"id":"fictional-user","consent":"fictional-tcf","eids":[{"source":"identity.example","uids":[{"id":"fictional-uid","atype":1}]}],"ext":{"ConsentedProvidersSettings":{"consented_providers":"fictional-ac"},"consent":"fictional-tcf"}},"tmax":321,"cur":["USD"],"regs":{"gdpr":1,"us_privacy":"1YNN","gpp":"fictional-gpp","gpp_sid":[2,6],"ext":{"gdpr":1,"gpp":"fictional-gpp","gpp_sid":[2,6],"us_privacy":"1YNN"}},"ext":{"prebid":{},"trusted_server":{"kid":"fictional-kid","request_host":"publisher.example","request_scheme":"https","signature":"LU_JUIA1BT80ShZNjSa4PIF5T-uMjEeodwKrV_6bXgh0hi1SYVtCKn9g_DTW62krmjCOFgoFYPHsu6L0nAcuDg","ts":1706900000,"version":"1.1"}}}"#.parse::<serde_json::Value>().expect("should parse the current wire fixture"),
            "should preserve the complete enabled PBS wire shape"
        );
    }
}
