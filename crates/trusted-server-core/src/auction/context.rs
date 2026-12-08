//! Context query-parameter forwarding for auction providers.
//!
//! Provides a config-driven mechanism for ad-server / mediator providers to
//! forward integration-supplied data (e.g. audience segments) as URL query
//! parameters without hard-coding integration-specific knowledge.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

/// A strongly-typed context value forwarded from the JS client payload.
///
/// Replaces raw `serde_json::Value` so that consumers get compile-time
/// exhaustiveness checks. The `#[serde(untagged)]` attribute preserves
/// wire-format compatibility — the JS client sends plain JSON arrays, strings,
/// or numbers which serde maps to the matching variant in declaration order.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum ContextValue {
    /// A list of string values (e.g. audience segment IDs).
    StringList(Vec<String>),
    /// A single string value.
    Text(String),
    /// A numeric value.
    Number(f64),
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
/// are returned directly.
fn serialize_context_value(value: &ContextValue) -> String {
    match value {
        ContextValue::StringList(items) => items.join(","),
        ContextValue::Text(s) => s.clone(),
        ContextValue::Number(n) => n.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapped_context_is_appended_without_disturbing_the_existing_url() {
        let base = "http://localhost:6767/adserver/mediate";
        let list = |values: &[&str]| {
            ContextValue::StringList(values.iter().map(|&value| value.to_owned()).collect())
        };
        let mapping = BTreeMap::from([
            ("lockr_ids".to_owned(), "lockr".to_owned()),
            ("permutive_segments".to_owned(), "permutive".to_owned()),
            ("count".to_owned(), "n".to_owned()),
        ]);
        let list_context =
            |values: &[&str]| HashMap::from([("permutive_segments".to_owned(), list(values))]);
        for (label, query, context, expected) in [
            (
                "string list",
                "",
                list_context(&["10000001", "10000003", "adv"]),
                "?permutive=10000001%2C10000003%2Cadv",
            ),
            (
                "existing query",
                "?debug=true",
                list_context(&["123", "adv"]),
                "?debug=true&permutive=123%2Cadv",
            ),
            ("missing context", "", HashMap::new(), ""),
            ("empty list", "", list_context(&[]), ""),
            (
                "two mapped keys",
                "",
                HashMap::from([
                    ("permutive_segments".to_owned(), list(&["seg1"])),
                    (
                        "lockr_ids".to_owned(),
                        ContextValue::Text("lockr-abc-123".to_owned()),
                    ),
                ]),
                "?lockr=lockr-abc-123&permutive=seg1",
            ),
            (
                "numeric context",
                "",
                HashMap::from([("count".to_owned(), ContextValue::Number(42.0))]),
                "?n=42",
            ),
        ] {
            assert_eq!(
                build_url_with_context_params(&format!("{base}{query}"), &context, &mapping),
                format!("{base}{expected}"),
                "{label}: should use the expected wire encoding"
            );
        }
    }

    #[test]
    fn context_value_encodes_each_variant_for_the_query() {
        for (label, input, expected) in [
            (
                "list",
                ContextValue::StringList(vec!["a".into(), "b".into(), "3".into()]),
                "a,b,3",
            ),
            ("text", ContextValue::Text("hello".into()), "hello"),
            ("number", ContextValue::Number(99.0), "99"),
        ] {
            assert_eq!(
                serialize_context_value(&input),
                expected,
                "{label}: should match the expected query value"
            );
        }
    }

    #[test]
    fn context_value_deserializes_to_the_expected_variant() {
        for (label, json, expected) in [
            (
                "list",
                serde_json::json!(["a", "b"]),
                ContextValue::StringList(vec!["a".into(), "b".into()]),
            ),
            (
                "text",
                serde_json::json!("hello"),
                ContextValue::Text("hello".into()),
            ),
            ("number", serde_json::json!(42), ContextValue::Number(42.0)),
        ] {
            let value: ContextValue =
                serde_json::from_str(&json.to_string()).expect("should deserialize context value");
            assert_eq!(
                value, expected,
                "{label}: should preserve the type and value"
            );
        }
    }
}
