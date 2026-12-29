use std::sync::Arc;

use error_stack::Report;
use regex::{Regex, escape};

use crate::error::TrustedServerError;
use crate::integrations::{
    IntegrationScriptContext, IntegrationScriptRewriter, ScriptRewriteAction,
};

use super::rsc_stream::{FragmentCapture, capture_fragment, document_state};
use super::shared::strip_origin_host_with_optional_port;
use super::{NEXTJS_INTEGRATION_ID, NextJsIntegrationConfig};

pub(super) struct NextJsNextDataRewriter {
    config: Arc<NextJsIntegrationConfig>,
    rewriter: UrlRewriter,
}

impl NextJsNextDataRewriter {
    pub(super) fn new(
        config: Arc<NextJsIntegrationConfig>,
    ) -> Result<Self, Report<TrustedServerError>> {
        Ok(Self {
            rewriter: UrlRewriter::new(&config.rewrite_attributes)?,
            config,
        })
    }

    fn rewrite_structured(
        &self,
        content: &str,
        ctx: &IntegrationScriptContext<'_>,
    ) -> ScriptRewriteAction {
        if ctx.origin_host.is_empty()
            || ctx.request_host.is_empty()
            || self.config.rewrite_attributes.is_empty()
        {
            return ScriptRewriteAction::keep();
        }

        if let Some(rewritten) = self.rewriter.rewrite_embedded(
            content,
            ctx.origin_host,
            ctx.request_host,
            ctx.request_scheme,
        ) {
            ScriptRewriteAction::replace(rewritten)
        } else {
            ScriptRewriteAction::keep()
        }
    }
}

impl IntegrationScriptRewriter for NextJsNextDataRewriter {
    fn integration_id(&self) -> &'static str {
        NEXTJS_INTEGRATION_ID
    }

    fn selector(&self) -> &'static str {
        "script#__NEXT_DATA__"
    }

    fn rewrite(&self, content: &str, ctx: &IntegrationScriptContext<'_>) -> ScriptRewriteAction {
        let state = document_state(ctx.document_state);
        let mut state = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.next_data_fragment = true;
        if self.config.rewrite_attributes.is_empty() {
            return ScriptRewriteAction::keep();
        }

        match capture_fragment(
            &mut state.next_data,
            content,
            ctx.is_last_in_text_node,
            ctx.max_buffered_script_bytes,
        ) {
            FragmentCapture::CompleteBorrowed(complete) => self.rewrite_structured(complete, ctx),
            FragmentCapture::CompleteOwned(complete) => {
                let action = self.rewrite_structured(&complete, ctx);
                if matches!(action, ScriptRewriteAction::Keep) {
                    ScriptRewriteAction::replace(complete)
                } else {
                    action
                }
            }
            FragmentCapture::Suppress => ScriptRewriteAction::RemoveNode,
            FragmentCapture::Restore(content) => ScriptRewriteAction::replace(content),
            FragmentCapture::PassThrough => ScriptRewriteAction::Keep,
        }
    }
}

#[cfg(test)]
fn rewrite_nextjs_values(
    content: &str,
    origin_host: &str,
    request_host: &str,
    request_scheme: &str,
    attributes: &[String],
) -> Option<String> {
    if origin_host.is_empty() || request_host.is_empty() || attributes.is_empty() {
        return None;
    }

    UrlRewriter::new(attributes)
        .expect("should build Next.js URL rewriter")
        .rewrite_embedded(content, origin_host, request_host, request_scheme)
}

/// Rewrites URLs in structured Next.js JSON payloads (e.g., `__NEXT_DATA__`).
///
/// This rewriter uses combined regex patterns to find and replace URLs
/// in JSON content. It handles full URLs, protocol-relative URLs, and bare hostnames.
/// Patterns for all attributes are combined with alternation for efficiency.
#[derive(Clone)]
struct UrlRewriter {
    /// Single regex matching value patterns for all configured attributes.
    value_pattern: Option<Regex>,
}

impl UrlRewriter {
    fn new(attributes: &[String]) -> Result<Self, Report<TrustedServerError>> {
        let value_pattern = if attributes.is_empty() {
            None
        } else {
            let attr_alternation = attributes
                .iter()
                .map(|attr| escape(attr))
                .collect::<Vec<_>>()
                .join("|");
            let pattern = format!(
                r#"(?P<prefix>(?:\\*")?(?:{attr_alternation})(?:\\*")?\s*:\s*\\*")(?P<value>[^"\\]*)(?P<quote>\\*")"#,
            );
            Some(Regex::new(&pattern).map_err(|err| {
                super::configuration_error(format!(
                    "failed to compile __NEXT_DATA__ URL rewrite regex for attributes {attributes:?}: {err}"
                ))
            })?)
        };

        Ok(Self { value_pattern })
    }

    fn rewrite_url_value(
        &self,
        origin_host: &str,
        url: &str,
        request_host: &str,
        request_scheme: &str,
    ) -> Option<String> {
        if let Some(rest) = url.strip_prefix("https://") {
            if let Some(path) = strip_origin_host_with_optional_port(rest, origin_host) {
                return Some(format!("{request_scheme}://{request_host}{path}"));
            }
        } else if let Some(rest) = url.strip_prefix("http://") {
            if let Some(path) = strip_origin_host_with_optional_port(rest, origin_host) {
                return Some(format!("{request_scheme}://{request_host}{path}"));
            }
        } else if let Some(rest) = url.strip_prefix("//") {
            if let Some(path) = strip_origin_host_with_optional_port(rest, origin_host) {
                return Some(format!("//{request_host}{path}"));
            }
        } else if url == origin_host {
            return Some(request_host.to_owned());
        } else if let Some(path) = strip_origin_host_with_optional_port(url, origin_host) {
            return Some(format!("{request_host}{path}"));
        }
        None
    }

    fn rewrite_embedded(
        &self,
        input: &str,
        origin_host: &str,
        request_host: &str,
        request_scheme: &str,
    ) -> Option<String> {
        let Some(regex) = &self.value_pattern else {
            return None;
        };
        if origin_host.is_empty() || !input.contains(origin_host) {
            return None;
        }
        let next_value = regex.replace_all(input, |caps: &regex::Captures<'_>| {
            let prefix = &caps["prefix"];
            let value = &caps["value"];
            let quote = &caps["quote"];

            if let Some(new_url) =
                self.rewrite_url_value(origin_host, value, request_host, request_scheme)
            {
                format!("{prefix}{new_url}{quote}")
            } else {
                caps.get(0)
                    .expect("should capture matched attribute value")
                    .as_str()
                    .to_owned()
            }
        });

        (next_value.as_ref() != input).then(|| next_value.into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integrations::IntegrationDocumentState;
    use crate::integrations::ScriptRewriteAction;

    fn test_config() -> Arc<NextJsIntegrationConfig> {
        Arc::new(NextJsIntegrationConfig {
            enabled: true,
            rewrite_attributes: vec!["href".into(), "link".into(), "url".into()],
            max_combined_payload_bytes: 10 * 1024 * 1024,
        })
    }

    fn ctx<'a>(
        selector: &'static str,
        document_state: &'a IntegrationDocumentState,
    ) -> IntegrationScriptContext<'a> {
        IntegrationScriptContext {
            selector,
            request_host: "ts.example.com",
            request_scheme: "https",
            origin_host: "origin.example.com",
            is_last_in_text_node: true,
            max_buffered_script_bytes: 16 * 1024 * 1024,
            document_state,
        }
    }

    #[test]
    fn an_interrupted_document_leaves_no_residue_for_the_next_document() {
        // One rewriter serves every document the registry serves, so both
        // documents below share it and only the document state differs. With
        // the buffer owned by the rewriter this test fails: document two
        // emits document one's payload.
        let rewriter = NextJsNextDataRewriter::new(test_config())
            .expect("should build Next.js structured rewriter");

        // Document one: cut off before its final fragment arrives.
        let first_document = IntegrationDocumentState::default();
        let interrupted = IntegrationScriptContext {
            is_last_in_text_node: false,
            ..ctx("script#__NEXT_DATA__", &first_document)
        };
        let secret = r#"{"props":{"pageProps":{"sessionToken":"SESSION-ONE-SECRET","href":"#;

        let action = rewriter.rewrite(secret, &interrupted);
        assert_eq!(
            action,
            ScriptRewriteAction::RemoveNode,
            "the partial fragment should be withheld, which is what strands it"
        );

        // Document two: fresh document state, same rewriter.
        let second_document = IntegrationDocumentState::default();
        let fresh = ctx("script#__NEXT_DATA__", &second_document);
        let benign = r#"{"props":{"pageProps":{"href":"https://origin.example.com/reviews"}}}"#;

        let action = rewriter.rewrite(benign, &fresh);

        let emitted = match action {
            ScriptRewriteAction::Replace(value) => value,
            ScriptRewriteAction::Keep => benign.to_owned(),
            other => panic!("expected the second document to be emitted, got {other:?}"),
        };

        assert!(
            !emitted.contains("SESSION-ONE-SECRET"),
            "the interrupted document's content must not reach the next document, got: {emitted}"
        );
        assert!(
            emitted.contains("ts.example.com"),
            "the second document should still be rewritten correctly, got: {emitted}"
        );
    }

    #[test]
    fn structured_rewriter_updates_next_data_payload() {
        let payload = r#"{"props":{"pageProps":{"primary":{"href":"https://origin.example.com/reviews"},"secondary":{"href":"http://origin.example.com/sign-in"},"fallbackHref":"http://origin.example.com/legacy","protoRelative":"//origin.example.com/assets/logo.png"}}}"#;
        let rewriter = NextJsNextDataRewriter::new(test_config())
            .expect("should build Next.js structured rewriter");
        let document_state = IntegrationDocumentState::default();
        let result = rewriter.rewrite(payload, &ctx("script#__NEXT_DATA__", &document_state));

        match result {
            ScriptRewriteAction::Replace(value) => {
                assert!(value.contains("ts.example.com") && value.contains("/reviews"));
                assert!(value.contains("ts.example.com") && value.contains("/sign-in"));
                assert!(value.contains(r#""fallbackHref":"http://origin.example.com/legacy""#));
                assert!(
                    value.contains(r#""protoRelative":"//origin.example.com/assets/logo.png""#)
                );
            }
            _ => panic!("Expected rewrite to update payload"),
        }
    }

    #[test]
    fn structured_script_rewrites_only_complete_owned_url_values() {
        let formatted = r#"{
            "props": {
                "pageProps": {
                    "siteProductionDomain": "origin.example.com",
                    "siteBaseUrl": "https://origin.example.com",
                    "href": "https://origin.example.com/reviews"
                }
            }
        }"#;
        let formatted_expected = formatted.replace("origin.example.com", "ts.example.com");
        let cases: [(_, _, _, _, &[&str], Option<&str>); 8] = [
            (
                "protocol-relative link",
                r#"{"props":{"pageProps":{"link":"//origin.example.com/image.png"}}}"#,
                "ts.example.com",
                "https",
                &["link"],
                Some(r#"{"props":{"pageProps":{"link":"//ts.example.com/image.png"}}}"#),
            ),
            (
                "whitespace around fields",
                formatted,
                "ts.example.com",
                "https",
                &["href", "siteBaseUrl", "siteProductionDomain"],
                Some(&formatted_expected),
            ),
            (
                "explicit ports",
                r#"{"props":{"pageProps":{"url":"https://origin.example.com:8443/news","link":"//origin.example.com:9443/image.png"}}}"#,
                "ts.example.com",
                "https",
                &["url", "link"],
                Some(
                    r#"{"props":{"pageProps":{"url":"https://ts.example.com:8443/news","link":"//ts.example.com:9443/image.png"}}}"#,
                ),
            ),
            (
                "incomplete string with no URL",
                r#"self.__next_f.push([
  1,
  '430:I[6061,["749","static/chunks/16bf9003-553c36acd7d8a04b.js","4669","static/chun'
]);"#,
                "proxy.example.com",
                "http",
                &["url"],
                None,
            ),
            (
                "complete URL in script string",
                r#"self.__next_f.push([
  1,
  '{"url":"https://origin.example.com/path/to/resource"}'
]);"#,
                "proxy.example.com",
                "http",
                &["url"],
                Some(
                    r#"self.__next_f.push([
  1,
  '{"url":"http://proxy.example.com/path/to/resource"}'
]);"#,
                ),
            ),
            (
                "incomplete escaped URL",
                r#"self.__next_f.push([
  1,
  '\"url\":\"https://origin.example.com/rss?title=%20'
]);"#,
                "proxy.example.com",
                "http",
                &["url"],
                None,
            ),
            (
                "literal escaped newlines",
                r#"self.__next_f.push([1, 'foo\n{"url":"https://origin.example.com/test"}\nbar']);"#,
                "proxy.example.com",
                "http",
                &["url"],
                Some(
                    r#"self.__next_f.push([1, 'foo\n{"url":"http://proxy.example.com/test"}\nbar']);"#,
                ),
            ),
            (
                "bare siteProductionDomain and full URL",
                r#"self.__next_f.push([1, '{"siteProductionDomain":"origin.example.com","url":"https://origin.example.com/news"}']);"#,
                "proxy.example.com",
                "http",
                &["url", "siteProductionDomain"],
                Some(
                    r#"self.__next_f.push([1, '{"siteProductionDomain":"proxy.example.com","url":"http://proxy.example.com/news"}']);"#,
                ),
            ),
        ];
        for (case, input, request_host, scheme, attributes, expected) in cases {
            let attributes = attributes
                .iter()
                .map(|s| (*s).to_owned())
                .collect::<Vec<_>>();
            let output = rewrite_nextjs_values(
                input,
                "origin.example.com",
                request_host,
                scheme,
                &attributes,
            );
            assert_eq!(
                output.as_deref(),
                expected,
                "{case}: should rewrite only complete owned values and preserve the surrounding bytes"
            );
        }
    }

    #[test]
    fn url_rewriter_rewrites_to_the_request_scheme_and_preserves_ports() {
        let rewriter = UrlRewriter::new(&["url".into()]).expect("should build URL rewriter");
        for (case, input, expected) in [
            (
                "standard port",
                "https://origin.example.com/news",
                "http://proxy.example.com/news",
            ),
            (
                "explicit port",
                "https://origin.example.com:8443/news",
                "http://proxy.example.com:8443/news",
            ),
        ] {
            let url = rewriter.rewrite_url_value(
                "origin.example.com",
                input,
                "proxy.example.com",
                "http",
            );
            assert_eq!(
                url.as_deref(),
                Some(expected),
                "{case}: should preserve the destination path and port"
            );
        }
    }

    #[test]
    fn url_rewriter_does_not_rewrite_partial_hostname_matches() {
        let rewriter = UrlRewriter::new(&["url".into(), "siteProductionDomain".into()])
            .expect("should build URL rewriter");
        let input = r#"{"url":"https://origin.example.com.evil/news","siteProductionDomain":"origin.example.com.evil"}"#;

        let rewritten =
            rewriter.rewrite_embedded(input, "origin.example.com", "proxy.example.com", "https");

        assert!(
            rewritten.is_none(),
            "should not rewrite partial hostname matches"
        );
    }

    #[test]
    fn url_rewriter_supports_regex_metacharacters_in_literals() {
        let rewriter = UrlRewriter::new(&["href(".into(), "u|rl".into()])
            .expect("should build URL rewriter with metacharacters");
        let input = r#"{"href(":"https://origin.(example).com/news","u|rl":"//origin.(example).com/assets/logo.png"}"#;

        let rewritten = rewriter
            .rewrite_embedded(input, "origin.(example).com", "proxy.example.com", "https")
            .expect("should rewrite metacharacter-heavy literals");

        assert!(rewritten.contains("https://proxy.example.com/news"));
        assert!(rewritten.contains("//proxy.example.com/assets/logo.png"));
    }

    #[test]
    fn fragmented_next_data_is_accumulated_and_rewritten() {
        let rewriter = NextJsNextDataRewriter::new(test_config()).expect("should build rewriter");
        let document_state = IntegrationDocumentState::default();

        let fragment1 = r#"{"props":{"pageProps":{"href":"https://origin."#;
        let fragment2 = r#"example.com/reviews"}}}"#;

        let ctx_intermediate = IntegrationScriptContext {
            selector: "script#__NEXT_DATA__",
            request_host: "ts.example.com",
            request_scheme: "https",
            origin_host: "origin.example.com",
            is_last_in_text_node: false,
            max_buffered_script_bytes: 16 * 1024 * 1024,
            document_state: &document_state,
        };
        let ctx_last = IntegrationScriptContext {
            is_last_in_text_node: true,
            ..ctx_intermediate
        };

        let action1 = rewriter.rewrite(fragment1, &ctx_intermediate);
        assert_eq!(
            action1,
            ScriptRewriteAction::RemoveNode,
            "should suppress intermediate fragment"
        );

        let action2 = rewriter.rewrite(fragment2, &ctx_last);
        match action2 {
            ScriptRewriteAction::Replace(rewritten) => {
                assert!(
                    rewritten.contains("ts.example.com"),
                    "should rewrite origin to proxy host. Got: {rewritten}"
                );
                assert!(
                    rewritten.contains("/reviews"),
                    "should preserve path. Got: {rewritten}"
                );
                assert!(
                    !rewritten.contains("origin.example.com"),
                    "should not contain original host. Got: {rewritten}"
                );
            }
            other => panic!("expected Replace, got {other:?}"),
        }
    }

    #[test]
    fn unfragmented_next_data_works_without_accumulation() {
        let rewriter = NextJsNextDataRewriter::new(test_config()).expect("should build rewriter");
        let document_state = IntegrationDocumentState::default();
        let payload = r#"{"props":{"pageProps":{"href":"https://origin.example.com/page"}}}"#;

        let ctx_single = IntegrationScriptContext {
            selector: "script#__NEXT_DATA__",
            request_host: "ts.example.com",
            request_scheme: "https",
            origin_host: "origin.example.com",
            is_last_in_text_node: true,
            max_buffered_script_bytes: 16 * 1024 * 1024,
            document_state: &document_state,
        };

        let action = rewriter.rewrite(payload, &ctx_single);
        match action {
            ScriptRewriteAction::Replace(rewritten) => {
                assert!(
                    rewritten.contains("ts.example.com"),
                    "should rewrite. Got: {rewritten}"
                );
            }
            other => panic!("expected Replace, got {other:?}"),
        }
    }

    #[test]
    fn fragmented_next_data_without_rewritable_urls_preserves_content() {
        let rewriter = NextJsNextDataRewriter::new(test_config()).expect("should build rewriter");
        let document_state = IntegrationDocumentState::default();

        // __NEXT_DATA__ JSON with no origin URLs — rewrite_structured returns Keep.
        let fragment1 = r#"{"props":{"pageProps":{"title":"Hello"#;
        let fragment2 = r#" World","count":42}}}"#;

        let ctx_intermediate = IntegrationScriptContext {
            selector: "script#__NEXT_DATA__",
            request_host: "ts.example.com",
            request_scheme: "https",
            origin_host: "origin.example.com",
            is_last_in_text_node: false,
            max_buffered_script_bytes: 16 * 1024 * 1024,
            document_state: &document_state,
        };
        let ctx_last = IntegrationScriptContext {
            is_last_in_text_node: true,
            ..ctx_intermediate
        };

        let action1 = rewriter.rewrite(fragment1, &ctx_intermediate);
        assert_eq!(action1, ScriptRewriteAction::RemoveNode);

        // Last fragment: even though no URLs to rewrite, must emit full content
        // because intermediate fragments were removed.
        let action2 = rewriter.rewrite(fragment2, &ctx_last);
        match action2 {
            ScriptRewriteAction::Replace(content) => {
                let expected = format!("{fragment1}{fragment2}");
                assert_eq!(
                    content, expected,
                    "should emit full accumulated content unchanged"
                );
            }
            other => panic!("expected Replace with passthrough, got {other:?}"),
        }
    }

    #[test]
    fn fragmented_next_data_releases_suppressed_prefix_on_overflow_and_resets() {
        let rewriter = NextJsNextDataRewriter::new(test_config()).expect("should build rewriter");
        let document_state = IntegrationDocumentState::default();
        let first = IntegrationScriptContext {
            selector: "script#__NEXT_DATA__",
            request_host: "ts.example.com",
            request_scheme: "https",
            origin_host: "origin.example.com",
            is_last_in_text_node: false,
            max_buffered_script_bytes: 8,
            document_state: &document_state,
        };

        assert_eq!(
            rewriter.rewrite("prefix", &first),
            ScriptRewriteAction::RemoveNode,
            "should suppress a bounded prefix",
        );
        assert_eq!(
            rewriter.rewrite("-overflow", &first),
            ScriptRewriteAction::Replace("prefix-overflow".to_owned()),
            "should restore the prefix before crossing the limit",
        );
        assert_eq!(
            rewriter.rewrite(
                "-tail",
                &IntegrationScriptContext {
                    is_last_in_text_node: true,
                    ..first
                },
            ),
            ScriptRewriteAction::Keep,
            "should pass through the rest of an overflowing script",
        );
        assert_eq!(
            rewriter.rewrite("small", &first),
            ScriptRewriteAction::RemoveNode,
            "should reset for the next script",
        );
    }

    #[test]
    fn next_data_fragment_state_is_isolated_between_documents() {
        let rewriter = NextJsNextDataRewriter::new(test_config()).expect("should build rewriter");
        let first_state = IntegrationDocumentState::default();
        let second_state = IntegrationDocumentState::default();
        let first_context = IntegrationScriptContext {
            selector: "script#__NEXT_DATA__",
            request_host: "ts.example.com",
            request_scheme: "https",
            origin_host: "origin.example.com",
            is_last_in_text_node: false,
            max_buffered_script_bytes: 64,
            document_state: &first_state,
        };
        let second_context = IntegrationScriptContext {
            document_state: &second_state,
            ..first_context
        };

        assert_eq!(
            rewriter.rewrite("first-", &first_context),
            ScriptRewriteAction::RemoveNode,
            "should buffer the first document",
        );
        assert_eq!(
            rewriter.rewrite("second-", &second_context),
            ScriptRewriteAction::RemoveNode,
            "should buffer the second document independently",
        );

        let ScriptRewriteAction::Replace(first_output) = rewriter.rewrite(
            "done",
            &IntegrationScriptContext {
                is_last_in_text_node: true,
                ..first_context
            },
        ) else {
            panic!("should restore the first document");
        };
        assert_eq!(
            first_output, "first-done",
            "should not combine request state"
        );
    }
}
