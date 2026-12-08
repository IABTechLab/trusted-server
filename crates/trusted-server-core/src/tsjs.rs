use trusted_server_js::{concatenated_hash, single_module_hash};

/// `/static` URL for the tsjs bundle with cache-busting hash based on
/// the concatenated content of the given module set.
#[must_use]
pub fn tsjs_script_src(module_ids: &[&str]) -> String {
    let hash = concatenated_hash(module_ids);
    format!("/static/tsjs=tsjs-unified.min.js?v={hash}")
}

/// Runtime tag with the configured origin used to recognize existing proxy URLs.
///
/// Dynamic source and origin values are escaped independently of trusted static attributes.
#[must_use]
pub(crate) fn tsjs_script_tag_with_public_origin(
    src: &str,
    attributes: &[(&'static str, &'static str)],
    public_origin: &str,
) -> String {
    let mut attributes = attributes
        .iter()
        .map(|(name, value)| {
            debug_assert!(
                !name.is_empty()
                    && name.bytes().all(|byte| {
                        byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'
                    }),
                "attribute name should contain only lowercase ASCII letters, digits, and hyphens"
            );
            debug_assert!(
                !value
                    .bytes()
                    .any(|byte| matches!(byte, b'"' | b'&' | b'<' | b'>')),
                "attribute value should not contain HTML-sensitive characters"
            );
            format!(" {name}=\"{value}\"")
        })
        .collect::<String>();

    attributes.push_str(&format!(
        " data-ts-public-origin=\"{}\"",
        escape_attribute_value(public_origin)
    ));

    format!(
        "<script src=\"{}\" id=\"trustedserver-js\"{attributes}></script>",
        escape_attribute_value(src),
    )
}

fn escape_attribute_value(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// `/static` URL for the unified bundle when exact module IDs are unavailable.
///
/// This intentionally omits `?v=` because the serving path can only mark a URL
/// immutable when the hash matches the exact enabled module set. Use
/// [`tsjs_script_src`] with exact module IDs when [`IntegrationRegistry`] is
/// available.
///
/// [`IntegrationRegistry`]: crate::integrations::IntegrationRegistry
#[must_use]
pub fn tsjs_unified_script_src() -> String {
    "/static/tsjs=tsjs-unified.min.js".to_string()
}

/// `/static` URL for one module with its own cache-busting hash.
#[must_use]
pub fn tsjs_single_module_script_src(module_id: &str) -> String {
    let hash = single_module_hash(module_id).unwrap_or_default();
    format!("/static/tsjs=tsjs-{module_id}.min.js?v={hash}")
}

/// `/static` URL for a single deferred module with its own cache-busting hash.
#[must_use]
pub fn tsjs_deferred_script_src(module_id: &str) -> String {
    tsjs_single_module_script_src(module_id)
}

/// `<script defer>` tag for a single deferred module.
#[must_use]
pub fn tsjs_deferred_script_tag(module_id: &str) -> String {
    format!(
        "<script src=\"{}\" defer></script>",
        tsjs_deferred_script_src(module_id)
    )
}

/// Generate all deferred `<script defer>` tags for the given module IDs.
///
/// Returns an empty string when no deferred modules are present.
#[must_use]
pub fn tsjs_deferred_script_tags(module_ids: &[&str]) -> String {
    module_ids
        .iter()
        .map(|id| tsjs_deferred_script_tag(id))
        .collect::<String>()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash_query_value(src: &str) -> &str {
        src.split_once("?v=")
            .map(|(_, hash)| hash)
            .expect("should contain cache-busting hash query")
    }

    fn assert_sha256_hex_hash(value: &str) {
        assert_eq!(value.len(), 64, "should be a SHA-256 hex digest");
        assert!(
            value.chars().all(|ch| ch.is_ascii_hexdigit()),
            "should contain only ASCII hex digits"
        );
    }

    #[test]
    fn tsjs_script_src_formats_unified_bundle_url_with_hash() {
        let cases: [(&str, &[&str], &[&str]); 4] = [
            ("creative", &["creative"], &["creative"]),
            ("empty bundle includes core", &[], &["core"]),
            (
                "explicit core is deduplicated",
                &["core", "datadome"],
                &["datadome"],
            ),
            (
                "stable composite bundle",
                &["core", "lockr", "permutive"],
                &["core", "lockr", "permutive"],
            ),
        ];
        for (case, modules, equivalent) in cases {
            let src = tsjs_script_src(modules);
            assert!(
                src.starts_with("/static/tsjs=tsjs-unified.min.js?v="),
                "{case}: should use unified static bundle path"
            );
            let hash = hash_query_value(&src);
            assert_eq!(hash.len(), 64, "{case}: should be a SHA-256 hex digest");
            assert!(
                hash.chars().all(|ch| ch.is_ascii_hexdigit()),
                "{case}: should contain only ASCII hex digits"
            );
            assert_eq!(
                src,
                tsjs_script_src(equivalent),
                "{case}: should produce the same versioned URL"
            );
        }
    }

    #[test]
    fn tsjs_script_src_hash_depends_on_modules_and_order() {
        let cases: [(&str, &[&str], &[&str]); 3] = [
            ("adding DataDome", &["creative"], &["creative", "datadome"]),
            (
                "reordering modules",
                &["creative", "datadome"],
                &["datadome", "creative"],
            ),
            ("adding Permutive", &["lockr"], &["lockr", "permutive"]),
        ];
        for (case, first, second) in cases {
            assert_ne!(
                tsjs_script_src(first),
                tsjs_script_src(second),
                "{case}: should change the cache-busting URL"
            );
        }
    }

    #[test]
    fn runtime_metadata_wraps_source_in_single_trustedserver_tag() {
        let attribution = [("data-ts-gam-attribution", "true")];
        let cases: [(&str, &[&str], &[_], &str, &str); 3] = [
            (
                "creative",
                &["creative"],
                &[],
                "https://ads.publisher.example",
                "",
            ),
            (
                "GPT with static attribution",
                &["gpt"],
                &attribution,
                "https://ads.publisher.example",
                " data-ts-gam-attribution=\"true\"",
            ),
            (
                "GPT and creative on a custom port",
                &["gpt", "creative"],
                &attribution,
                "https://ads.publisher.example:8443",
                " data-ts-gam-attribution=\"true\"",
            ),
        ];
        for (case, modules, attributes, origin, expected_attributes) in cases {
            let src = tsjs_script_src(modules);
            assert_eq!(
                tsjs_script_tag_with_public_origin(&src, attributes, origin),
                format!(
                    "<script src=\"{src}\" id=\"trustedserver-js\"{expected_attributes} data-ts-public-origin=\"{origin}\"></script>"
                ),
                "{case}: should emit one tag with the source hash, origin and static attributes"
            );
        }
    }

    #[test]
    fn runtime_metadata_escapes_dynamic_values() {
        assert_eq!(
            tsjs_script_tag_with_public_origin(
                "/static/test?v=a&b=\"<x>\"",
                &[],
                "https://example.com/\"<&>"
            ),
            "<script src=\"/static/test?v=a&amp;b=&quot;&lt;x&gt;&quot;\" id=\"trustedserver-js\" data-ts-public-origin=\"https://example.com/&quot;&lt;&amp;&gt;\"></script>",
            "should escape dynamic source and origin without introducing attributes or markup"
        );
    }

    #[test]
    #[should_panic(
        expected = "attribute name should contain only lowercase ASCII letters, digits, and hyphens"
    )]
    fn publisher_tsjs_script_tag_rejects_invalid_attribute_name() {
        let _ = tsjs_script_tag_with_public_origin(
            "/static/test",
            &[("data-bad_name", "true")],
            "https://example.com",
        );
    }

    #[test]
    #[should_panic(
        expected = "attribute name should contain only lowercase ASCII letters, digits, and hyphens"
    )]
    fn publisher_tsjs_script_tag_rejects_empty_attribute_name() {
        let _ = tsjs_script_tag_with_public_origin(
            "/static/test",
            &[("", "true")],
            "https://example.com",
        );
    }

    #[test]
    #[should_panic(expected = "attribute value should not contain HTML-sensitive characters")]
    fn publisher_tsjs_script_tag_rejects_double_quote_in_attribute_value() {
        let _ = tsjs_script_tag_with_public_origin(
            "/static/test",
            &[("data-safe-name", "bad\"value")],
            "https://example.com",
        );
    }

    #[test]
    #[should_panic(expected = "attribute value should not contain HTML-sensitive characters")]
    fn publisher_tsjs_script_tag_rejects_ampersand_in_attribute_value() {
        let _ = tsjs_script_tag_with_public_origin(
            "/static/test",
            &[("data-safe-name", "bad&value")],
            "https://example.com",
        );
    }

    #[test]
    #[should_panic(expected = "attribute value should not contain HTML-sensitive characters")]
    fn publisher_tsjs_script_tag_rejects_less_than_in_attribute_value() {
        let _ = tsjs_script_tag_with_public_origin(
            "/static/test",
            &[("data-safe-name", "bad<value")],
            "https://example.com",
        );
    }

    #[test]
    #[should_panic(expected = "attribute value should not contain HTML-sensitive characters")]
    fn publisher_tsjs_script_tag_rejects_greater_than_in_attribute_value() {
        let _ = tsjs_script_tag_with_public_origin(
            "/static/test",
            &[("data-safe-name", "bad>value")],
            "https://example.com",
        );
    }

    #[test]
    fn tsjs_unified_helpers_use_unversioned_fallback_without_registry() {
        let src = tsjs_unified_script_src();

        assert_eq!(
            src, "/static/tsjs=tsjs-unified.min.js",
            "registry-free unified helper should not emit an unverifiable hash"
        );
    }

    #[test]
    fn tsjs_single_module_script_src_formats_known_module_url_with_hash() {
        let src = tsjs_single_module_script_src("creative");

        assert!(
            src.starts_with("/static/tsjs=tsjs-creative.min.js?v="),
            "should use per-module static bundle path"
        );
        assert_sha256_hex_hash(hash_query_value(&src));
    }

    #[test]
    fn tsjs_deferred_script_src_hashes_prebid_shim_and_empties_unknown_module() {
        let prebid_src = tsjs_deferred_script_src("prebid");
        assert!(
            prebid_src.starts_with("/static/tsjs=tsjs-prebid.min.js?v="),
            "prebid shim should be served from the deferred tsjs route"
        );
        assert_sha256_hex_hash(hash_query_value(&prebid_src));
        assert_eq!(
            tsjs_deferred_script_src("unknown-module"),
            "/static/tsjs=tsjs-unknown-module.min.js?v=",
            "should document current unknown-module hash behavior"
        );
    }

    #[test]
    fn tsjs_deferred_script_tag_marks_script_defer() {
        let src = tsjs_deferred_script_src("prebid");

        assert_eq!(
            tsjs_deferred_script_tag("prebid"),
            format!("<script src=\"{src}\" defer></script>"),
            "should generate a deferred script tag"
        );
    }

    #[test]
    fn tsjs_deferred_script_tags_returns_empty_for_empty_input() {
        assert_eq!(
            tsjs_deferred_script_tags(&[]),
            "",
            "should not emit tags when no deferred modules exist"
        );
    }

    #[test]
    fn tsjs_deferred_script_tags_preserves_input_order() {
        assert_eq!(
            tsjs_deferred_script_tags(&["prebid", "creative"]),
            format!(
                "{}{}",
                tsjs_deferred_script_tag("prebid"),
                tsjs_deferred_script_tag("creative")
            ),
            "should preserve caller-provided deferred module order"
        );
    }
}
