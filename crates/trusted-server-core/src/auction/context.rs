//! Auction context values and their forwarding to auction providers.
//!
//! Provides a config-driven mechanism for ad-server / mediator providers to
//! forward integration-supplied data (e.g. audience segments) as URL query
//! parameters without hard-coding integration-specific knowledge, and the
//! typed per-bidder first-party data the Prebid Server profile forwards as
//! `ext.prebid.bidderconfig`.

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Number, Value};
use std::collections::{BTreeMap, HashMap};

use super::plan::BidderId;

/// Context key under which the Permutive integration sends each bidder's
/// first-party data, as a [`ContextValue::BidderOrtb2`].
///
/// The value reaches the auction only when the key is listed in
/// [`auction.allowed_context_keys`][`crate::settings::AuctionConfig::allowed_context_keys`].
pub const PERMUTIVE_BIDDER_ORTB2_CONTEXT_KEY: &str = "permutive_bidder_ortb2";

/// A strongly-typed context value forwarded from the JS client payload.
///
/// Replaces raw `serde_json::Value` so that consumers get compile-time
/// exhaustiveness checks. The `#[serde(untagged)]` attribute preserves
/// wire-format compatibility — the JS client sends plain JSON arrays, strings
/// or numbers which serde maps to the matching variant in declaration order.
/// Parse a client value with [`ContextValue::from_keyed_value`], which admits
/// per-bidder objects only under [`PERMUTIVE_BIDDER_ORTB2_CONTEXT_KEY`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum ContextValue {
    /// A list of string values (e.g. audience segment IDs).
    StringList(Vec<String>),
    /// A single string value.
    Text(String),
    /// A numeric value.
    Number(f64),
    /// Per-bidder `OpenRTB` first-party data keyed by Prebid.js bidder code.
    ///
    /// Never deserialized from an arbitrary value: only
    /// [`ContextValue::from_keyed_value`] builds it, and only for
    /// [`PERMUTIVE_BIDDER_ORTB2_CONTEXT_KEY`]. An object under any other key
    /// is rejected rather than read as Permutive data.
    #[serde(skip_deserializing)]
    BidderOrtb2(BidderOrtb2Fragments),
}

impl ContextValue {
    /// Parse the value a client sent under context key `key`.
    ///
    /// [`PERMUTIVE_BIDDER_ORTB2_CONTEXT_KEY`] holds per-bidder data
    /// ([`ContextValue::BidderOrtb2`]) and nothing else. Every other key
    /// accepts a string list, a string or a number.
    ///
    /// # Errors
    ///
    /// Returns an error when the value doesn't have the shape its key admits.
    pub fn from_keyed_value(key: &str, value: Value) -> Result<Self, serde_json::Error> {
        if key == PERMUTIVE_BIDDER_ORTB2_CONTEXT_KEY {
            serde_json::from_value(value).map(Self::BidderOrtb2)
        } else {
            serde_json::from_value(value)
        }
    }
}

/// Per-bidder `OpenRTB` first-party data fragments, keyed by Prebid.js bidder
/// code.
///
/// Parsing keeps only the paths Permutive's Prebid RTD provider writes:
/// `user.data` entries with a `name`, `segment[].id` and an optional numeric
/// `ext.segtax`; the `user.keywords` string; `user.ext.data.p_standard` and
/// `user.ext.data.permutive`; and `site.ext.permutive.p_standard`. Everything
/// else is dropped, as are bidder codes that are not valid [`BidderId`]s and
/// bidders left with no data. A value with no usable bidder fails to parse.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(transparent)]
pub struct BidderOrtb2Fragments(BTreeMap<String, BidderOrtb2Fragment>);

impl BidderOrtb2Fragments {
    /// Borrow one bidder's fragment by Prebid.js bidder code.
    #[must_use]
    pub fn get(&self, bidder: &str) -> Option<&BidderOrtb2Fragment> {
        self.0.get(bidder)
    }
}

impl<'de> Deserialize<'de> for BidderOrtb2Fragments {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = Map::<String, Value>::deserialize(deserializer)?;
        let fragments = raw
            .iter()
            .filter(|(bidder, _)| bidder.parse::<BidderId>().is_ok())
            .filter_map(|(bidder, value)| {
                BidderOrtb2Fragment::from_value(value).map(|fragment| (bidder.clone(), fragment))
            })
            .collect::<BTreeMap<_, _>>();
        if fragments.is_empty() {
            return Err(D::Error::custom("no usable per-bidder ortb2 fragment"));
        }
        Ok(Self(fragments))
    }
}

/// One bidder's `ortb2` fragment, restricted to the admitted paths.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BidderOrtb2Fragment {
    #[serde(skip_serializing_if = "Option::is_none")]
    user: Option<BidderOrtb2User>,
    #[serde(skip_serializing_if = "Option::is_none")]
    site: Option<BidderOrtb2Site>,
}

impl BidderOrtb2Fragment {
    fn from_value(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let user = object.get("user").and_then(BidderOrtb2User::from_value);
        let site = object.get("site").and_then(BidderOrtb2Site::from_value);
        (user.is_some() || site.is_some()).then_some(Self { user, site })
    }
}

/// Admitted `user` fields of a [`BidderOrtb2Fragment`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BidderOrtb2User {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    data: Vec<BidderUserData>,
    #[serde(skip_serializing_if = "Option::is_none")]
    keywords: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ext: Option<BidderUserExt>,
}

impl BidderOrtb2User {
    fn from_value(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let data = object
            .get("data")
            .and_then(Value::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(BidderUserData::from_value)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let keywords = object
            .get("keywords")
            .and_then(Value::as_str)
            .filter(|keywords| !keywords.is_empty())
            .map(str::to_owned);
        let ext = object
            .get("ext")
            .and_then(|ext| ext.get("data"))
            .and_then(BidderUserExtData::from_value)
            .map(|data| BidderUserExt { data });
        (!data.is_empty() || keywords.is_some() || ext.is_some()).then_some(Self {
            data,
            keywords,
            ext,
        })
    }
}

/// One `user.data` entry: a named segment list with an optional taxonomy.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BidderUserData {
    name: String,
    segment: Vec<BidderSegment>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ext: Option<BidderSegtaxExt>,
}

impl BidderUserData {
    /// Entries need a string `name` and a `segment` array. An `ext` must hold a
    /// numeric `segtax`; otherwise the entry is dropped, so topic IDs never
    /// pass as untyped cohorts.
    fn from_value(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let name = object.get("name")?.as_str()?.to_owned();
        let segment = object
            .get("segment")?
            .as_array()?
            .iter()
            .filter_map(|segment| segment.get("id").and_then(segment_id))
            .map(|id| BidderSegment { id })
            .collect();
        let ext = match object.get("ext") {
            None => None,
            Some(ext) => Some(BidderSegtaxExt {
                segtax: ext.get("segtax")?.as_number()?.clone(),
            }),
        };
        Some(Self { name, segment, ext })
    }
}

/// One `user.data[].segment` entry.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BidderSegment {
    id: String,
}

/// `user.data[].ext` holding the segment taxonomy.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BidderSegtaxExt {
    segtax: Number,
}

/// `user.ext` of a [`BidderOrtb2Fragment`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BidderUserExt {
    data: BidderUserExtData,
}

/// The `user.ext.data` keys Permutive writes.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BidderUserExtData {
    #[serde(skip_serializing_if = "Option::is_none")]
    p_standard: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    permutive: Option<Vec<String>>,
}

impl BidderUserExtData {
    fn from_value(value: &Value) -> Option<Self> {
        let p_standard = value.get("p_standard").and_then(segment_ids);
        let permutive = value.get("permutive").and_then(segment_ids);
        (p_standard.is_some() || permutive.is_some()).then_some(Self {
            p_standard,
            permutive,
        })
    }
}

/// `site` of a [`BidderOrtb2Fragment`]: `site.ext.permutive.p_standard`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BidderOrtb2Site {
    ext: BidderSiteExt,
}

impl BidderOrtb2Site {
    fn from_value(value: &Value) -> Option<Self> {
        let p_standard = segment_ids(value.get("ext")?.get("permutive")?.get("p_standard")?)?;
        Some(Self {
            ext: BidderSiteExt {
                permutive: BidderSitePermutive { p_standard },
            },
        })
    }
}

/// `site.ext` of a [`BidderOrtb2Fragment`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BidderSiteExt {
    permutive: BidderSitePermutive,
}

/// `site.ext.permutive` of a [`BidderOrtb2Fragment`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BidderSitePermutive {
    p_standard: Vec<String>,
}

/// A segment ID: a string, or a number written as a string.
fn segment_id(value: &Value) -> Option<String> {
    match value {
        Value::String(id) => Some(id.clone()),
        Value::Number(id) => Some(id.to_string()),
        _ => None,
    }
}

/// A non-empty list of segment IDs; other items are dropped.
fn segment_ids(value: &Value) -> Option<Vec<String>> {
    let ids = value
        .as_array()?
        .iter()
        .filter_map(segment_id)
        .collect::<Vec<_>>();
    (!ids.is_empty()).then_some(ids)
}

/// Mapping from auction-request context keys to query-parameter names.
///
/// Used by ad-server / mediator providers to forward integration-supplied data
/// (e.g. audience segments) as URL query parameters without hard-coding
/// integration-specific knowledge.
///
/// ```toml
/// [integrations.adserver_mock.context_query_params]
/// permutive_segments = "permutive"
/// lockr_ids          = "lockr"
/// ```
pub type ContextQueryParams = BTreeMap<String, String>;

/// Build a URL by appending context values as query parameters according to the
/// provided mapping.
///
/// For each entry in `mapping`, if the corresponding key exists in `context`:
/// - **Arrays** are serialised as a comma-separated string.
/// - **Strings / numbers** are serialised as-is.
/// - Other JSON types are skipped.
///
/// The [`url::Url`] crate is used for construction so all values are
/// percent-encoded, preventing query-parameter injection.
///
/// Returns the original `base_url` unchanged when no parameters are appended.
#[must_use]
pub fn build_url_with_context_params(
    base_url: &str,
    context: &HashMap<String, ContextValue>,
    mapping: &ContextQueryParams,
) -> String {
    let Ok(mut url) = url::Url::parse(base_url) else {
        log::warn!("build_url_with_context_params: failed to parse base URL, returning as-is");
        return base_url.to_owned();
    };

    let mut appended = 0_usize;

    for (context_key, param_name) in mapping {
        if let Some(value) = context.get(context_key) {
            let serialized = serialize_context_value(value);
            if !serialized.is_empty() {
                url.query_pairs_mut().append_pair(param_name, &serialized);
                appended += 1;
            }
        }
    }

    if appended > 0 {
        log::info!("build_url_with_context_params: appended {appended} context query params");
    }

    url.to_string()
}

/// Serialise a single [`ContextValue`] into a string suitable for a query
/// parameter value.  String lists are joined with commas; strings and numbers
/// are returned directly. Per-bidder data is never a query parameter, so it
/// serialises to an empty string, which callers skip.
fn serialize_context_value(value: &ContextValue) -> String {
    match value {
        ContextValue::StringList(items) => items.join(","),
        ContextValue::Text(s) => s.clone(),
        ContextValue::Number(n) => n.to_string(),
        ContextValue::BidderOrtb2(_) => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_build_url_with_context_params_appends_array() {
        let context = HashMap::from([(
            "permutive_segments".to_owned(),
            ContextValue::StringList(vec!["10000001".into(), "10000003".into(), "adv".into()]),
        )]);
        let mapping = BTreeMap::from([("permutive_segments".to_owned(), "permutive".to_owned())]);

        let url = build_url_with_context_params(
            "http://localhost:6767/adserver/mediate",
            &context,
            &mapping,
        );
        assert_eq!(
            url,
            "http://localhost:6767/adserver/mediate?permutive=10000001%2C10000003%2Cadv"
        );
    }

    #[test]
    fn test_build_url_with_context_params_preserves_existing_query() {
        let context = HashMap::from([(
            "permutive_segments".to_owned(),
            ContextValue::StringList(vec!["123".into(), "adv".into()]),
        )]);
        let mapping = BTreeMap::from([("permutive_segments".to_owned(), "permutive".to_owned())]);

        let url = build_url_with_context_params(
            "http://localhost:6767/adserver/mediate?debug=true",
            &context,
            &mapping,
        );
        assert_eq!(
            url,
            "http://localhost:6767/adserver/mediate?debug=true&permutive=123%2Cadv"
        );
    }

    #[test]
    fn test_build_url_with_context_params_no_matching_keys() {
        let context = HashMap::new();
        let mapping = BTreeMap::from([("permutive_segments".to_owned(), "permutive".to_owned())]);

        let url = build_url_with_context_params(
            "http://localhost:6767/adserver/mediate",
            &context,
            &mapping,
        );
        assert_eq!(url, "http://localhost:6767/adserver/mediate");
    }

    #[test]
    fn test_build_url_with_context_params_empty_array_skipped() {
        let context = HashMap::from([(
            "permutive_segments".to_owned(),
            ContextValue::StringList(vec![]),
        )]);
        let mapping = BTreeMap::from([("permutive_segments".to_owned(), "permutive".to_owned())]);

        let url = build_url_with_context_params(
            "http://localhost:6767/adserver/mediate",
            &context,
            &mapping,
        );
        assert!(!url.contains("permutive="));
    }

    #[test]
    fn test_build_url_with_context_params_multiple_mappings() {
        let context = HashMap::from([
            (
                "permutive_segments".to_owned(),
                ContextValue::StringList(vec!["seg1".into()]),
            ),
            (
                "lockr_ids".to_owned(),
                ContextValue::Text("lockr-abc-123".into()),
            ),
        ]);
        let mapping = BTreeMap::from([
            ("lockr_ids".to_owned(), "lockr".to_owned()),
            ("permutive_segments".to_owned(), "permutive".to_owned()),
        ]);

        let url = build_url_with_context_params(
            "http://localhost:6767/adserver/mediate",
            &context,
            &mapping,
        );
        assert!(url.contains("permutive=seg1"));
        assert!(url.contains("lockr=lockr-abc-123"));
    }

    #[test]
    fn test_build_url_with_context_params_scalar_number() {
        let context = HashMap::from([("count".to_owned(), ContextValue::Number(42.0))]);
        let mapping = BTreeMap::from([("count".to_owned(), "n".to_owned())]);

        let url = build_url_with_context_params(
            "http://localhost:6767/adserver/mediate",
            &context,
            &mapping,
        );
        assert_eq!(url, "http://localhost:6767/adserver/mediate?n=42");
    }

    #[test]
    fn test_serialize_context_value_string_list() {
        assert_eq!(
            serialize_context_value(&ContextValue::StringList(vec![
                "a".into(),
                "b".into(),
                "3".into()
            ])),
            "a,b,3"
        );
    }

    #[test]
    fn test_serialize_context_value_text() {
        assert_eq!(
            serialize_context_value(&ContextValue::Text("hello".into())),
            "hello"
        );
    }

    #[test]
    fn test_serialize_context_value_number() {
        assert_eq!(serialize_context_value(&ContextValue::Number(99.0)), "99");
    }

    #[test]
    fn test_context_value_deserialize_array() {
        let v: ContextValue =
            serde_json::from_str(r#"["a","b"]"#).expect("should deserialize string list");
        assert_eq!(v, ContextValue::StringList(vec!["a".into(), "b".into()]));
    }

    #[test]
    fn test_context_value_deserialize_string() {
        let v: ContextValue = serde_json::from_str(r#""hello""#).expect("should deserialize text");
        assert_eq!(v, ContextValue::Text("hello".into()));
    }

    #[test]
    fn test_context_value_deserialize_number() {
        let v: ContextValue = serde_json::from_str("42").expect("should deserialize number");
        assert_eq!(v, ContextValue::Number(42.0));
    }

    fn permutive_fragment(cohorts: &[&str]) -> serde_json::Value {
        let keywords = cohorts
            .iter()
            .map(|cohort| format!("p_standard={cohort}"))
            .collect::<Vec<_>>()
            .join(",");
        json!({
            "user": {
                "data": [
                    {
                        "name": "permutive.com",
                        "segment": cohorts.iter().map(|id| json!({"id": id})).collect::<Vec<_>>()
                    },
                    {"name": "permutive.com", "ext": {"segtax": 4}, "segment": [{"id": "9"}]},
                    {"name": "permutive", "segment": [{"id": "custom-1"}]},
                    {"name": "permutive.com", "ext": {"segtax": 600}, "segment": [{"id": "101"}]}
                ],
                "keywords": keywords,
                "ext": {"data": {"p_standard": cohorts, "permutive": ["custom-1"]}}
            },
            "site": {"ext": {"permutive": {"p_standard": cohorts}}}
        })
    }

    fn parse_bidder_ortb2(value: serde_json::Value) -> BidderOrtb2Fragments {
        match ContextValue::from_keyed_value(PERMUTIVE_BIDDER_ORTB2_CONTEXT_KEY, value)
            .expect("should parse context value")
        {
            ContextValue::BidderOrtb2(fragments) => fragments,
            other => panic!("should parse as per-bidder ortb2, got {other:?}"),
        }
    }

    #[test]
    fn bidder_ortb2_parses_permutive_output() {
        let input = json!({
            "appnexus": permutive_fragment(&["20000001", "20000002"]),
            "ix": permutive_fragment(&["40000001"]),
        });

        let fragments = parse_bidder_ortb2(input.clone());

        assert_eq!(
            serde_json::to_value(&fragments).expect("should serialize fragments"),
            input,
            "should keep every path Permutive writes"
        );
        assert!(
            fragments.get("appnexus").is_some() && fragments.get("ix").is_some(),
            "should look fragments up by bidder code"
        );
        assert!(
            fragments.get("rubicon").is_none(),
            "should have no fragment for an absent bidder"
        );
    }

    #[test]
    fn bidder_ortb2_drops_disallowed_paths() {
        let fragments = parse_bidder_ortb2(json!({
            "appnexus": {
                "user": {
                    "id": "user-id",
                    "buyeruid": "buyer-id",
                    "eids": [{"source": "id.example", "uids": [{"id": "x"}]}],
                    "data": [
                        {
                            "name": "permutive.com",
                            "id": "data-id",
                            "segment": [{"id": "1", "value": "v"}, {"id": 2}, {"id": {}}, "3"],
                            "ext": {"segtax": 4, "other": true}
                        },
                        {"name": "permutive.com", "ext": {"segtax": "600"}, "segment": [{"id": "4"}]},
                        {"name": "permutive.com", "ext": {}, "segment": [{"id": "5"}]},
                        {"segment": [{"id": "6"}]},
                        {"name": "permutive"},
                        "not-an-entry"
                    ],
                    "keywords": "p_standard=1",
                    "ext": {
                        "eids": [],
                        "consent": "consent-string",
                        "data": {"p_standard": ["1", 2, null], "other": ["x"]}
                    }
                },
                "site": {
                    "page": "https://publisher.example/",
                    "ext": {"permutive": {"p_standard": ["1"], "other": ["x"]}, "other": {}}
                },
                "device": {"ip": "192.0.2.1"},
                "regs": {"gdpr": 0}
            },
            "emptyBidder": {"user": {"id": "user-id", "keywords": ""}, "site": {"page": "x"}},
            "": permutive_fragment(&["1"]),
            "bad\nbidder": permutive_fragment(&["1"]),
            "notAnObject": ["1"],
        }));

        assert_eq!(
            serde_json::to_value(&fragments).expect("should serialize fragments"),
            json!({
                "appnexus": {
                    "user": {
                        "data": [
                            {
                                "name": "permutive.com",
                                "segment": [{"id": "1"}, {"id": "2"}],
                                "ext": {"segtax": 4}
                            }
                        ],
                        "keywords": "p_standard=1",
                        "ext": {"data": {"p_standard": ["1", "2"]}}
                    },
                    "site": {"ext": {"permutive": {"p_standard": ["1"]}}}
                }
            }),
            "should keep only admitted paths and bidders with data"
        );
    }

    #[test]
    fn bidder_ortb2_rejects_objects_without_usable_bidders() {
        for value in [
            json!({}),
            json!({"nested": true}),
            json!({"appnexus": {"user": {"id": "x"}, "device": {}}}),
        ] {
            assert!(
                ContextValue::from_keyed_value(PERMUTIVE_BIDDER_ORTB2_CONTEXT_KEY, value.clone())
                    .is_err(),
                "should reject {value}"
            );
        }
    }

    #[test]
    fn only_the_permutive_key_admits_per_bidder_objects() {
        let fragments = json!({"appnexus": permutive_fragment(&["1"])});
        for key in ["permutive_segments", "other_integration"] {
            assert!(
                ContextValue::from_keyed_value(key, fragments.clone()).is_err(),
                "should reject an object under {key}"
            );
        }
        assert!(
            serde_json::from_value::<ContextValue>(fragments).is_err(),
            "should never deserialize an object without its key"
        );
        for value in [json!(["1"]), json!("1"), json!(1)] {
            assert!(
                ContextValue::from_keyed_value(PERMUTIVE_BIDDER_ORTB2_CONTEXT_KEY, value.clone())
                    .is_err(),
                "should reject {value} under the per-bidder key"
            );
        }
    }

    #[test]
    fn bidder_ortb2_variant_does_not_shadow_scalar_variants() {
        let cases = [
            (
                json!(["a", "b"]),
                ContextValue::StringList(vec!["a".into(), "b".into()]),
            ),
            (json!([]), ContextValue::StringList(vec![])),
            (json!("hello"), ContextValue::Text("hello".into())),
            (json!(42), ContextValue::Number(42.0)),
            (json!(1.5), ContextValue::Number(1.5)),
        ];
        for (value, expected) in cases {
            assert_eq!(
                ContextValue::from_keyed_value("segments", value.clone()).expect("should parse"),
                expected,
                "should parse {value} as before"
            );
        }
        assert!(
            serde_json::from_value::<ContextValue>(json!([1, 2])).is_err(),
            "should still reject non-string lists"
        );
        assert!(
            serde_json::from_value::<ContextValue>(json!(true)).is_err(),
            "should still reject booleans"
        );
    }

    #[test]
    fn bidder_ortb2_is_never_a_query_param() {
        let context = HashMap::from([(
            PERMUTIVE_BIDDER_ORTB2_CONTEXT_KEY.to_owned(),
            ContextValue::BidderOrtb2(parse_bidder_ortb2(json!({
                "appnexus": permutive_fragment(&["1"])
            }))),
        )]);
        let mapping = BTreeMap::from([(
            PERMUTIVE_BIDDER_ORTB2_CONTEXT_KEY.to_owned(),
            "permutive".to_owned(),
        )]);

        let url = build_url_with_context_params(
            "http://localhost:6767/adserver/mediate",
            &context,
            &mapping,
        );

        assert_eq!(
            url, "http://localhost:6767/adserver/mediate",
            "should not append per-bidder data"
        );
    }
}
