//! `LiveIntent` identity provider: resolves `LiveIntent`'s IDs server side.
//!
//! Calls `LiveIntent`'s identity exchange with the visitor's first-party
//! `LiveIntent` cookie (`_lc2_fpi` by default, sent as `duid`), consent and
//! network signals, and asks for the attributes the operator listed in
//! `resolve`. Each attribute maps to the `OpenRTB` source in
//! [`ATTRIBUTE_SOURCES`], which must be one of the provider's configured
//! sources. No hashed email is sent.
//!
//! As in Prebid's `LiveIntent` module, every attribute other than `nonId` is
//! a partner ID and its UID carries `ext.provider` naming `LiveIntent`. The
//! Trade Desk ID instead carries `ext.rtiPartner` and an `ext.provider`
//! naming the publisher's domain, and its EID names `LiveIntent` as
//! `matcher`. A non-empty `segments` array and a non-empty `m` value in the
//! reply go in the `nonId` EID's `ext`.
//!
//! This kind has no Lockr capability: Lockr AIM is not documented to
//! deliver `LiveIntent` IDs, so a `lockr` settings table is rejected.

use std::borrow::Cow;
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::time::{Duration, SystemTime};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use error_stack::{Report, ResultExt as _};
use http::header::{DATE, EXPIRES, ORIGIN};
use http::{HeaderMap, HeaderValue, Method, StatusCode};
use serde::Deserialize;
use serde_json::value::RawValue;
use trusted_server_core::consent::forwarded_gpp_fields;
use trusted_server_core::ec::eid_types::{MAX_EXT_BYTES, SourceDomain};
use trusted_server_core::ec::provider::{
    EidLevelFields, EidShape, IdentityProvider, LookupInput, LookupOutcome, ProviderCapabilities,
    ProviderCommon, ProviderConfigError, ProviderEid, ProviderError, ProviderExpiry, ProviderKind,
    ProviderRequest, ProviderResponse, ProviderUid, SourceCapability, SourceInput,
};
use url::Url;

use crate::common::{DEVICE_ATYPE, bounded_expiry, is_routable_ip, is_usable_id, join_section_ids};

/// Each attribute `LiveIntent` resolves and the source it carries.
pub const ATTRIBUTE_SOURCES: &[(&str, &str)] = &[
    (NON_ID_ATTRIBUTE, "liveintent.com"),
    ("bidswitch", "bidswitch.net"),
    ("medianet", "media.net"),
    ("magnite", "rubiconproject.com"),
    ("index", "liveintent.indexexchange.com"),
    ("openx", "openx.net"),
    ("pubmatic", "pubmatic.com"),
    ("sovrn", "liveintent.sovrn.com"),
    ("sharethrough", "sharethrough.com"),
    ("sonobi", "liveintent.sonobi.com"),
    ("triplelift", "liveintent.triplelift.com"),
    ("zetassp", "zeta-ssp.liveintent.com"),
    ("vidazoo", "liveintent.vidazoo.com"),
    ("nexxen", "liveintent.unrulymedia.com"),
    ("uid2", UID2_SOURCE),
    (TDID_ATTRIBUTE, "adserver.org"),
];

/// The source of UID2 tokens `LiveIntent` resolves.
const UID2_SOURCE: &str = "uidapi.com";

/// The attribute holding the Trade Desk ID `LiveIntent` resolved.
const TDID_ATTRIBUTE: &str = "thetradedesk";

/// `matcher` of the Trade Desk ID EID: `LiveIntent` matched it. It is also
/// the Trade Desk ID's `ext.provider` when the publisher domain is unknown,
/// as in Prebid.
const TDID_MATCHER: &str = "liveintent.com";

/// `LiveIntent`'s default first-party ID cookie on the publisher's domain.
const FIRST_PARTY_COOKIE: &str = "_lc2_fpi";

/// `atype` `LiveIntent` IDs carry: a person-based ID.
const LIVEINTENT_ATYPE: i32 = 3;

/// The attribute holding `LiveIntent`'s own ID; the others are partner IDs.
const NON_ID_ATTRIBUTE: &str = "nonId";

/// UID `ext` Prebid puts on partner IDs that `LiveIntent` resolved.
const PARTNER_UID_EXT: &str = r#"{"provider":"liveintent.com"}"#;

/// Prefix of a `LiveIntent`-issued distributor ID, such as `did-0123`.
const DISTRIBUTOR_ID_PREFIX: &str = "did-";

/// Most UIDs accepted per `LiveIntent` EID.
const MAX_UIDS_PER_EID: NonZeroUsize = NonZeroUsize::new(1).expect("should be non-zero");

/// The `LiveIntent` provider kind.
pub struct LiveIntent;

/// Settings for a `liveintent` provider.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiveIntentSettings {
    /// The `LiveIntent` publisher ID; `LiveIntent` accepts `any`.
    #[serde(default = "default_publisher_id")]
    pub publisher_id: String,
    /// The `LiveIntent`-issued distributor ID, such as `did-0123`, when the
    /// publisher has one.
    #[serde(default)]
    pub distributor_id: Option<String>,
    /// The attributes to resolve, from [`ATTRIBUTE_SOURCES`]. Each one's
    /// source must be one of the provider's configured `sources`.
    #[serde(default = "default_resolve")]
    pub resolve: Vec<String>,
    /// First-party `LiveIntent` cookies, in order; the first present one is
    /// sent as `duid`.
    #[serde(default = "default_cookie_names")]
    pub cookie_names: Vec<String>,
}

fn default_publisher_id() -> String {
    "any".to_owned()
}

fn default_resolve() -> Vec<String> {
    vec![NON_ID_ATTRIBUTE.to_owned()]
}

fn default_cookie_names() -> Vec<String> {
    vec![FIRST_PARTY_COOKIE.to_owned()]
}

/// A built `LiveIntent` provider.
#[derive(Debug)]
pub struct LiveIntentProvider {
    capabilities: ProviderCapabilities,
    url: Url,
    distributor_id: Option<String>,
    attributes: Box<[(String, SourceDomain)]>,
    cookie_names: Box<[String]>,
    partner_uid_ext: &'static RawValue,
}

/// Whether `id` has the `did-` form `LiveIntent` accepts; it answers any
/// other distributor ID with `400 Malformed did`.
fn is_distributor_id(id: &str) -> bool {
    id.strip_prefix(DISTRIBUTOR_ID_PREFIX).is_some_and(|rest| {
        !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}

impl ProviderKind for LiveIntent {
    const KIND: &'static str = "liveintent";
    type Settings = LiveIntentSettings;
    type Provider = LiveIntentProvider;

    fn build(
        common: &ProviderCommon<'_>,
        settings: LiveIntentSettings,
    ) -> Result<LiveIntentProvider, Report<ProviderConfigError>> {
        let attributes = settings
            .resolve
            .into_iter()
            .map(|attribute| {
                let (_, source) = ATTRIBUTE_SOURCES
                    .iter()
                    .find(|(name, _)| *name == attribute)
                    .ok_or_else(|| {
                        Report::new(ProviderConfigError::Invalid)
                            .attach(format!("unknown LiveIntent attribute `{attribute}`"))
                    })?;
                let source = common
                    .sources
                    .iter()
                    .find(|known| known.as_str() == *source)
                    .ok_or_else(|| {
                        Report::new(ProviderConfigError::Invalid).attach(format!(
                            "attribute `{attribute}` maps to `{source}`, which is not a configured source"
                        ))
                    })?;
                Ok((attribute, source.clone()))
            })
            .collect::<Result<Box<[_]>, Report<ProviderConfigError>>>()?;
        let max_eids = NonZeroUsize::new(attributes.len()).ok_or_else(|| {
            Report::new(ProviderConfigError::Invalid)
                .attach("a liveintent provider needs at least one attribute")
        })?;
        if let Some(id) = settings
            .distributor_id
            .as_deref()
            .filter(|id| !is_distributor_id(id))
        {
            return Err(Report::new(ProviderConfigError::Invalid).attach(format!(
                "distributor_id `{id}` is not a LiveIntent `did-` distributor ID"
            )));
        }
        let partner_uid_ext = serde_json::from_str::<&'static RawValue>(PARTNER_UID_EXT)
            .change_context(ProviderConfigError::Invalid)?;
        let distributor = settings.distributor_id.as_deref().unwrap_or("prebid");
        let mut url = common
            .endpoint
            .ok_or_else(|| {
                Report::new(ProviderConfigError::Invalid)
                    .attach("a liveintent provider needs an endpoint")
            })?
            .clone();
        url.path_segments_mut()
            .map_err(|()| {
                Report::new(ProviderConfigError::Invalid).attach("endpoint cannot hold a path")
            })?
            .pop_if_empty()
            .push(distributor)
            .push(&settings.publisher_id);
        Ok(LiveIntentProvider {
            capabilities: ProviderCapabilities {
                sources: attributes
                    .iter()
                    .map(|(_, source)| SourceCapability {
                        source: source.clone(),
                        input: SourceInput::Anonymous,
                    })
                    .collect(),
                shape: EidShape {
                    max_eids,
                    max_uids_per_eid: MAX_UIDS_PER_EID,
                    eid_level_fields: EidLevelFields::Preserved,
                },
            },
            url,
            distributor_id: settings.distributor_id,
            attributes,
            cookie_names: settings.cookie_names.into_boxed_slice(),
            partner_uid_ext,
        })
    }
}

/// Reads the `Expires` header as a bounded TTL.
///
/// The TTL is `Expires` minus the response's `Date`, so it needs no local
/// clock. It is bounded by [`bounded_expiry`]: a missing or unparseable
/// `Expires` or `Date` gets the default TTL, so a UID never lives forever,
/// and an `Expires` at or before `Date` keeps the UID for the minimum TTL
/// instead of dropping a valid ID.
fn expiry(headers: &HeaderMap) -> ProviderExpiry {
    let date = |name| -> Option<SystemTime> {
        let value = headers.get(name)?.to_str().ok()?;
        httpdate::parse_http_date(value).ok()
    };
    let ttl = date(EXPIRES)
        .zip(date(DATE))
        .map(|(expires, date)| expires.duration_since(date).unwrap_or(Duration::ZERO));
    bounded_expiry(ttl)
}

/// Whether a `liveintent` provider excludes `source` where GDPR applies: the
/// UID2 tokens it resolves, matching the `uid2` provider.
pub(crate) fn excludes_where_gdpr_applies(source: &str) -> bool {
    source
        .trim_end_matches('.')
        .eq_ignore_ascii_case(UID2_SOURCE)
}

impl IdentityProvider for LiveIntentProvider {
    fn capabilities(&self) -> &ProviderCapabilities {
        &self.capabilities
    }

    /// The request carries no EC ID, so it may run on the navigation that
    /// mints the EC.
    fn sends_ec_id(&self) -> bool {
        false
    }

    /// UID2 tokens `LiveIntent` resolves are not collected or kept where GDPR
    /// applies, matching the `uid2` provider.
    fn excluded_where_gdpr_applies(&self, source: &SourceDomain) -> bool {
        excludes_where_gdpr_applies(source.as_str())
    }

    fn build_request(
        &self,
        lookup: &LookupInput<'_>,
    ) -> Result<ProviderRequest, Report<ProviderError>> {
        let consent = lookup.consent;
        let origin = format!("https://{}", lookup.publisher_domain);
        let mut url = self.url.clone();
        {
            let mut query = url.query_pairs_mut();
            if let Some(distributor) = &self.distributor_id {
                query.append_pair("did", distributor);
            }
            if let Some(first_party_id) = self
                .cookie_names
                .iter()
                .find_map(|name| lookup.cookies.get(name))
            {
                query.append_pair("duid", first_party_id);
            }
            query.append_pair("gdpr", if consent.gdpr_applies { "1" } else { "0" });
            if let Some(tc_string) = &consent.raw_tc_string {
                query.append_pair("gdpr_consent", tc_string);
            }
            if let Some(us_privacy) = &consent.raw_us_privacy {
                query.append_pair("us_privacy", us_privacy);
            }
            let (gpp_string, gpp_sid) = forwarded_gpp_fields(consent);
            if let Some(gpp) = gpp_string {
                query.append_pair("gpp_s", gpp);
            }
            if let Some(ids) = gpp_sid {
                query.append_pair("gpp_as", &join_section_ids(ids));
            }
            query.append_pair("pu", &origin);
            if let Some(ip) = lookup.client.ip.filter(|ip| is_routable_ip(*ip)) {
                let name = if ip.is_ipv4() { "pip" } else { "pip6" };
                query.append_pair(name, &URL_SAFE_NO_PAD.encode(ip.to_string()));
            }
            for (attribute, source) in &self.attributes {
                if lookup.due_sources.contains(source) {
                    query.append_pair("resolve", attribute);
                }
            }
        }
        let mut headers = HeaderMap::new();
        headers.insert(
            ORIGIN,
            HeaderValue::from_str(&origin).change_context(ProviderError::Request)?,
        );
        Ok(ProviderRequest {
            method: Method::GET,
            url,
            headers,
            body: Bytes::new(),
            // The publisher domain names the Trade Desk ID's provider.
            context: Some(lookup.publisher_domain.to_owned()),
        })
    }

    fn parse_response<'body>(
        &self,
        response: ProviderResponse<'body>,
    ) -> Result<LookupOutcome<'body>, Report<ProviderError>> {
        if response.status == StatusCode::NO_CONTENT {
            return Ok(LookupOutcome::NoMatch);
        }
        if !response.status.is_success() {
            return Err(Report::new(ProviderError::InvalidResponse)
                .attach(format!("LiveIntent returned status {}", response.status)));
        }
        let reply: HashMap<String, &'body RawValue> =
            serde_json::from_slice(response.body).change_context(ProviderError::InvalidResponse)?;
        let expiry = expiry(response.headers);
        let non_id_ext = non_id_ext(&reply);
        let tdid_uid_ext = tdid_uid_ext(response.context)?;
        let eids: Vec<ProviderEid<'body>> = self
            .attributes
            .iter()
            .filter_map(|(attribute, source)| {
                let raw = reply.get(attribute.as_str())?;
                let id = Cow::<'body, str>::deserialize(*raw)
                    .ok()
                    .filter(|id| is_usable_id(id))?;
                // Prebid sends the Trade Desk ID LiveIntent resolved as a
                // device-based ID (atype 1), like Unified ID's TDID.
                let (matcher, eid_ext, uid_ext, atype) = match attribute.as_str() {
                    NON_ID_ATTRIBUTE => (
                        None,
                        non_id_ext.clone().map(Cow::Owned),
                        None,
                        LIVEINTENT_ATYPE,
                    ),
                    TDID_ATTRIBUTE => (
                        Some(Cow::Borrowed(TDID_MATCHER)),
                        None,
                        Some(Cow::Owned(tdid_uid_ext.clone())),
                        DEVICE_ATYPE,
                    ),
                    _ => (
                        None,
                        None,
                        Some(Cow::Borrowed(self.partner_uid_ext)),
                        LIVEINTENT_ATYPE,
                    ),
                };
                Some(ProviderEid {
                    source: Cow::Owned(source.as_str().to_owned()),
                    inserter: None,
                    matcher,
                    mm: None,
                    ext: eid_ext,
                    uids: vec![ProviderUid {
                        id,
                        atype: Some(atype),
                        ext: uid_ext,
                        expiry,
                        refresh: None,
                    }],
                })
            })
            .collect();
        Ok(if eids.is_empty() {
            LookupOutcome::NoMatch
        } else {
            LookupOutcome::Found(eids)
        })
    }
}

/// Builds the `nonId` EID `ext` from the reply's `segments` and `m`, as
/// Prebid's `LiveIntent` module does.
///
/// Only a non-empty `segments` array and a truthy `m` are kept. An
/// oversized `ext` would drop the whole `nonId` EID, so the segments are
/// left out first, then `m`, rather than the ID.
fn non_id_ext(reply: &HashMap<String, &RawValue>) -> Option<Box<RawValue>> {
    let field = |name: &str| -> Option<serde_json::Value> {
        serde_json::from_str(reply.get(name)?.get()).ok()
    };
    let segments = field("segments").filter(|segments| {
        segments
            .as_array()
            .is_some_and(|segments| !segments.is_empty())
    });
    let m = field("m").filter(|m| {
        !matches!(m, serde_json::Value::Null | serde_json::Value::Bool(false))
            && m.as_str() != Some("")
            && m.as_f64() != Some(0.0)
    });
    let build = |segments: Option<&serde_json::Value>| -> Option<Box<RawValue>> {
        let mut ext = serde_json::Map::new();
        if let Some(segments) = segments {
            ext.insert("segments".to_owned(), segments.clone());
        }
        if let Some(m) = &m {
            ext.insert("m".to_owned(), m.clone());
        }
        if ext.is_empty() {
            return None;
        }
        let ext = serde_json::value::to_raw_value(&ext).ok()?;
        if ext.get().len() > MAX_EXT_BYTES {
            log::debug!("LiveIntent: omitting a nonId EID ext over {MAX_EXT_BYTES} bytes");
            return None;
        }
        Some(ext)
    };
    build(segments.as_ref()).or_else(|| segments.as_ref().and_then(|_| build(None)))
}

/// Builds the Trade Desk ID's UID `ext`: Prebid names the page's domain as
/// its `provider`, falling back to `LiveIntent`'s domain.
///
/// # Errors
///
/// Returns [`ProviderError::InvalidResponse`] if the `ext` cannot be
/// serialized.
fn tdid_uid_ext(publisher_domain: Option<&str>) -> Result<Box<RawValue>, Report<ProviderError>> {
    let provider = publisher_domain
        .filter(|domain| !domain.is_empty())
        .unwrap_or(TDID_MATCHER);
    serde_json::value::to_raw_value(&serde_json::json!({
        "rtiPartner": "TDID",
        "provider": provider,
    }))
    .change_context(ProviderError::InvalidResponse)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use trusted_server_core::consent::types::ConsentContext;
    use trusted_server_core::ec::provider::{
        ClientSignals, OwnedEntries, RequestCookies, build_kind,
    };
    use trusted_server_core::settings::{IdentityProviderConfig, ProviderSecrets};

    use super::*;

    const SOURCES: [&str; 3] = ["liveintent.com", "adserver.org", "pubmatic.com"];

    fn config(resolve: &serde_json::Value) -> IdentityProviderConfig {
        serde_json::from_value(json!({
            "id": "liveintent",
            "kind": "liveintent",
            "endpoint": "https://li.example.com/idex",
            "allowed_domains": ["li.example.com"],
            "sources": SOURCES,
            "settings": { "publisher_id": "12345", "resolve": resolve },
        }))
        .expect("should parse provider config")
    }

    fn provider() -> Box<dyn IdentityProvider> {
        build_kind::<LiveIntent>(
            &config(&json!(["nonId", "thetradedesk", "pubmatic"])),
            &ProviderSecrets::default(),
        )
        .expect("should build provider")
    }

    fn due() -> Vec<SourceDomain> {
        SOURCES
            .into_iter()
            .map(|source| SourceDomain::try_from(source).expect("should parse source"))
            .collect()
    }

    #[test]
    fn rejects_an_unknown_attribute_or_one_whose_source_is_not_configured() {
        for resolve in [json!(["unknown"]), json!(["bidswitch"])] {
            let error = build_kind::<LiveIntent>(&config(&resolve), &ProviderSecrets::default())
                .err()
                .expect("should reject the config");

            assert!(
                matches!(error.current_context(), ProviderConfigError::Invalid),
                "should report invalid config for {resolve}"
            );
        }
    }

    #[test]
    fn excludes_only_uid2_where_gdpr_applies() {
        let provider = provider();
        let uid2 = SourceDomain::try_from("uidapi.com").expect("should build source");
        let nonid = SourceDomain::try_from("liveintent.com").expect("should build source");

        assert!(
            provider.excluded_where_gdpr_applies(&uid2),
            "should exclude UID2 tokens where GDPR applies"
        );
        assert!(
            !provider.excluded_where_gdpr_applies(&nonid),
            "should keep LiveIntent's own ID where GDPR applies"
        );
    }

    #[test]
    fn sends_the_first_present_first_party_cookie_as_duid() {
        let provider = provider();
        let consent = ConsentContext::default();
        let due = due();
        let lookup = |cookies| LookupInput {
            ec_id: "ec-example",
            consent: &consent,
            client: ClientSignals {
                ip: None,
                user_agent: None,
                referer: None,
                accept_language: None,
            },
            publisher_domain: "www.example.com",
            due_sources: &due,
            current: OwnedEntries::empty(),
            cookies,
            hashed_email: None,
            now: trusted_server_core::ec::eid_types::UnixSeconds::new(1_700_000_000),
        };

        for (header, expected) in [
            ("other=1; _lc2_fpi=fpi-example", vec!["fpi-example"]),
            ("other=1; _lc2_fpi=", vec![]),
            ("", vec![]),
        ] {
            let request = provider
                .build_request(&lookup(RequestCookies::new(header)))
                .expect("should build request");
            let duid: Vec<String> = request
                .url
                .query_pairs()
                .filter(|(key, _)| key == "duid")
                .map(|(_, value)| value.into_owned())
                .collect();

            assert_eq!(duid, expected, "should send duid for `{header}`");
        }
    }

    #[test]
    fn calls_the_exchange_with_consent_ip_and_due_attributes() {
        let provider = provider();
        let consent = ConsentContext {
            raw_us_privacy: Some("1YNN".to_owned()),
            ..ConsentContext::default()
        };
        let due = due();
        let lookup = LookupInput {
            ec_id: "ec-example",
            consent: &consent,
            client: ClientSignals {
                ip: Some("11.22.33.44".parse().expect("should parse ip")),
                user_agent: None,
                referer: None,
                accept_language: None,
            },
            publisher_domain: "www.example.com",
            due_sources: &due[..1],
            current: OwnedEntries::empty(),
            cookies: RequestCookies::default(),
            hashed_email: None,
            now: trusted_server_core::ec::eid_types::UnixSeconds::new(1_700_000_000),
        };

        let request = provider
            .build_request(&lookup)
            .expect("should build request");
        let query: Vec<(String, String)> = request
            .url
            .query_pairs()
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect();
        let value = |name: &str| {
            query
                .iter()
                .filter(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
                .collect::<Vec<_>>()
        };

        assert_eq!(request.method, Method::GET, "should use GET");
        assert_eq!(
            request.url.path(),
            "/idex/prebid/12345",
            "should call the distributor and publisher path"
        );
        assert_eq!(value("gdpr"), ["0"], "should send that GDPR does not apply");
        assert_eq!(value("us_privacy"), ["1YNN"], "should send US privacy");
        assert_eq!(
            value("pu"),
            ["https://www.example.com"],
            "should send the origin"
        );
        assert_eq!(
            value("pip"),
            [URL_SAFE_NO_PAD.encode("11.22.33.44").as_str()],
            "should send the encoded IP"
        );
        assert_eq!(
            value("resolve"),
            ["nonId"],
            "should ask only for due attributes"
        );
    }

    #[test]
    fn omits_empty_or_null_segments() {
        let provider = provider();
        let headers = HeaderMap::new();

        for segments in [json!([]), json!(null), json!("s1")] {
            let body = json!({ "nonId": "li-example", "segments": segments })
                .to_string()
                .into_bytes();
            let outcome = provider
                .parse_response(ProviderResponse {
                    status: StatusCode::OK,
                    headers: &headers,
                    body: &body,
                    context: None,
                })
                .expect("should parse response");
            let LookupOutcome::Found(eids) = outcome else {
                panic!("should find the nonId EID");
            };

            assert!(
                eids[0].ext.is_none(),
                "should omit segments {segments} from the nonId EID ext"
            );
        }
    }

    #[test]
    fn omits_oversized_segments_but_keeps_the_non_id() {
        let provider = provider();
        let headers = HeaderMap::new();
        let segments: Vec<String> = (0..120).map(|n| format!("seg{n:04}")).collect();
        let body = json!({ "nonId": "li-example", "segments": segments })
            .to_string()
            .into_bytes();

        let outcome = provider
            .parse_response(ProviderResponse {
                status: StatusCode::OK,
                headers: &headers,
                body: &body,
                context: None,
            })
            .expect("should parse response");
        let LookupOutcome::Found(eids) = outcome else {
            panic!("should find the nonId EID");
        };

        assert_eq!(eids[0].uids[0].id, "li-example", "should keep the ID");
        assert!(
            eids[0].ext.is_none(),
            "should omit segments that exceed the ext limit"
        );
    }

    #[test]
    fn maps_returned_attributes_to_sources_with_the_expires_header() {
        let provider = provider();
        let mut headers = HeaderMap::new();
        headers.insert(
            EXPIRES,
            HeaderValue::from_static("Sun, 06 Nov 1994 10:49:37 GMT"),
        );
        headers.insert(
            DATE,
            HeaderValue::from_static("Sun, 06 Nov 1994 08:49:37 GMT"),
        );
        // Escape the `nonId` key as `LiveIntent` may, which a borrowed key
        // cannot hold.
        let body = json!({
            "nonId": "li-example",
            "segments": ["s1", "s2"],
            "thetradedesk": "tdid-example",
            "pubmatic": "pubmatic-example",
            "unknown": "x",
        })
        .to_string()
        .replace("\"nonId\"", "\"non\\u0049d\"")
        .into_bytes();

        let outcome = provider
            .parse_response(ProviderResponse {
                status: StatusCode::OK,
                headers: &headers,
                body: &body,
                context: None,
            })
            .expect("should parse response");
        let LookupOutcome::Found(eids) = outcome else {
            panic!("should find EIDs");
        };

        assert_eq!(eids.len(), 3, "should return each configured attribute");
        assert_eq!(eids[0].source, "liveintent.com", "should map nonId");
        assert_eq!(eids[0].uids[0].id, "li-example", "should keep the ID");
        assert_eq!(eids[0].uids[0].atype, Some(3), "should set atype 3");
        assert!(
            matches!(eids[0].uids[0].expiry, ProviderExpiry::After(d) if d == Duration::from_secs(7200)),
            "should use Expires relative to Date"
        );
        assert!(
            eids[0].uids[0].ext.is_none(),
            "should keep nonId without ext"
        );
        assert_eq!(
            eids[0].ext.as_deref().map(RawValue::get),
            Some(r#"{"segments":["s1","s2"]}"#),
            "should keep segments as the nonId EID ext"
        );
        assert!(
            eids[0].matcher.is_none(),
            "should keep nonId without matcher"
        );
        assert_eq!(eids[1].source, "adserver.org", "should map the TDID");
        assert_eq!(
            eids[1].uids[0].atype,
            Some(1),
            "should send the TDID as device-based, as Prebid does"
        );
        assert_eq!(
            eids[1].matcher.as_deref(),
            Some("liveintent.com"),
            "should name LiveIntent as the TDID matcher"
        );
        assert_eq!(
            eids[1].uids[0]
                .ext
                .as_deref()
                .map(|ext| serde_json::from_str::<serde_json::Value>(ext.get())
                    .expect("should parse TDID ext")),
            Some(json!({ "rtiPartner": "TDID", "provider": "liveintent.com" })),
            "should fall back to LiveIntent as the TDID provider without a publisher domain"
        );
        assert!(eids[1].ext.is_none(), "should keep segments on nonId only");
        assert_eq!(eids[2].source, "pubmatic.com", "should map a partner ID");
        assert_eq!(
            eids[2].uids[0].ext.as_deref().map(RawValue::get),
            Some(r#"{"provider":"liveintent.com"}"#),
            "should name LiveIntent as the provider of a partner ID"
        );
    }

    #[test]
    fn names_the_publisher_domain_as_the_tdid_provider() {
        let provider = provider();
        let headers = HeaderMap::new();
        let consent = ConsentContext::default();
        let due = due();
        let lookup = LookupInput {
            ec_id: "ec-example",
            consent: &consent,
            client: ClientSignals {
                ip: None,
                user_agent: None,
                referer: None,
                accept_language: None,
            },
            publisher_domain: "www.example.com",
            due_sources: &due,
            current: OwnedEntries::empty(),
            cookies: RequestCookies::default(),
            hashed_email: None,
            now: trusted_server_core::ec::eid_types::UnixSeconds::new(1_700_000_000),
        };
        let request = provider
            .build_request(&lookup)
            .expect("should build request");
        let body = json!({ "thetradedesk": "tdid-example" })
            .to_string()
            .into_bytes();

        let outcome = provider
            .parse_response(ProviderResponse {
                status: StatusCode::OK,
                headers: &headers,
                body: &body,
                context: request.context.as_deref(),
            })
            .expect("should parse response");
        let LookupOutcome::Found(eids) = outcome else {
            panic!("should find the TDID EID");
        };

        let ext: serde_json::Value = serde_json::from_str(
            eids[0].uids[0]
                .ext
                .as_deref()
                .expect("should set the TDID ext")
                .get(),
        )
        .expect("should parse TDID ext");
        assert_eq!(
            ext,
            json!({ "rtiPartner": "TDID", "provider": "www.example.com" }),
            "should name the publisher domain as the TDID provider, as Prebid does"
        );
        assert_eq!(
            eids[0].matcher.as_deref(),
            Some("liveintent.com"),
            "should keep LiveIntent as the TDID matcher"
        );
    }

    #[test]
    fn copies_m_into_the_non_id_ext() {
        let provider = provider();
        let headers = HeaderMap::new();
        let cases = [
            (
                json!({ "nonId": "li-example", "segments": ["s1"], "m": "m-example" }),
                Some(json!({ "segments": ["s1"], "m": "m-example" })),
            ),
            (
                json!({ "nonId": "li-example", "m": "m-example" }),
                Some(json!({ "m": "m-example" })),
            ),
            (json!({ "nonId": "li-example", "m": "" }), None),
            (json!({ "nonId": "li-example", "m": null }), None),
            (
                json!({
                    "nonId": "li-example",
                    "segments": (0..120).map(|n| format!("seg{n:04}")).collect::<Vec<_>>(),
                    "m": "m-example",
                }),
                Some(json!({ "m": "m-example" })),
            ),
        ];

        for (reply, expected) in cases {
            let body = reply.to_string().into_bytes();
            let outcome = provider
                .parse_response(ProviderResponse {
                    status: StatusCode::OK,
                    headers: &headers,
                    body: &body,
                    context: None,
                })
                .expect("should parse response");
            let LookupOutcome::Found(eids) = outcome else {
                panic!("should find the nonId EID");
            };

            let ext = eids[0].ext.as_deref().map(|ext| {
                serde_json::from_str::<serde_json::Value>(ext.get())
                    .expect("should parse nonId ext")
            });
            assert_eq!(ext, expected, "should build the nonId ext for {reply}");
        }
    }

    #[test]
    fn rejects_a_distributor_id_liveintent_did_not_issue() {
        for distributor_id in ["prebid", "did-", "did-01/2"] {
            let mut config = config(&json!(["nonId"]));
            config
                .settings
                .insert("distributor_id".to_owned(), json!(distributor_id));

            let error = build_kind::<LiveIntent>(&config, &ProviderSecrets::default())
                .err()
                .expect("should reject the distributor ID");

            assert!(
                matches!(error.current_context(), ProviderConfigError::Invalid),
                "should report invalid config for `{distributor_id}`"
            );
        }
    }

    #[test]
    fn calls_the_distributor_path_with_a_did_distributor_id() {
        let mut config = config(&json!(["nonId"]));
        config
            .settings
            .insert("distributor_id".to_owned(), json!("did-0123"));
        let provider = build_kind::<LiveIntent>(&config, &ProviderSecrets::default())
            .expect("should build provider");
        let consent = ConsentContext::default();
        let due = due();
        let lookup = LookupInput {
            ec_id: "ec-example",
            consent: &consent,
            client: ClientSignals {
                ip: None,
                user_agent: None,
                referer: None,
                accept_language: None,
            },
            publisher_domain: "www.example.com",
            due_sources: &due,
            current: OwnedEntries::empty(),
            cookies: RequestCookies::default(),
            hashed_email: None,
            now: trusted_server_core::ec::eid_types::UnixSeconds::new(1_700_000_000),
        };

        let request = provider
            .build_request(&lookup)
            .expect("should build request");

        assert_eq!(
            request.url.path(),
            "/idex/did-0123/12345",
            "should call the distributor path"
        );
        assert!(
            request
                .url
                .query_pairs()
                .any(|(key, value)| key == "did" && value == "did-0123"),
            "should send the distributor ID"
        );
    }

    #[test]
    fn bounds_a_missing_or_past_expires() {
        let mut past = HeaderMap::new();
        past.insert(
            EXPIRES,
            HeaderValue::from_static("Sun, 06 Nov 1994 08:49:37 GMT"),
        );
        past.insert(
            DATE,
            HeaderValue::from_static("Mon, 07 Nov 1994 08:49:37 GMT"),
        );

        for (headers, expected) in [
            (HeaderMap::new(), crate::common::DEFAULT_TTL),
            (past, crate::common::MIN_TTL),
        ] {
            assert!(
                matches!(expiry(&headers), ProviderExpiry::After(d) if d == expected),
                "should bound the expiry to {expected:?}"
            );
        }
    }

    #[test]
    fn reports_no_match_for_no_content_and_empty_ids() {
        let provider = provider();
        let headers = HeaderMap::new();

        let empty_id = serde_json::to_vec(&json!({ "nonId": "" })).expect("should encode body");
        let blank_id = serde_json::to_vec(&json!({ "nonId": "  " })).expect("should encode body");
        let zero_id = serde_json::to_vec(&json!({ "nonId": "0" })).expect("should encode body");
        for (status, body) in [
            (StatusCode::NO_CONTENT, &b""[..]),
            (StatusCode::OK, &empty_id[..]),
            (StatusCode::OK, &blank_id[..]),
            (StatusCode::OK, &zero_id[..]),
        ] {
            let outcome = provider
                .parse_response(ProviderResponse {
                    status,
                    headers: &headers,
                    body,
                    context: None,
                })
                .expect("should parse response");
            assert!(
                matches!(outcome, LookupOutcome::NoMatch),
                "should report no match"
            );
        }
    }

    #[test]
    fn rejects_an_error_status_and_a_malformed_body() {
        let provider = provider();
        let headers = HeaderMap::new();

        for (status, body) in [
            (StatusCode::BAD_GATEWAY, &b"{}"[..]),
            (StatusCode::OK, b"not json"),
        ] {
            let error = provider
                .parse_response(ProviderResponse {
                    status,
                    headers: &headers,
                    body,
                    context: None,
                })
                .expect_err("should reject the response");
            assert!(
                matches!(error.current_context(), ProviderError::InvalidResponse),
                "should report an invalid response"
            );
        }
    }
}
