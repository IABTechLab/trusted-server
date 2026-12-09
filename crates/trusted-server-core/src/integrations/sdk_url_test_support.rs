//! Shared SDK URL corpus and attribute-rewrite assertions.

use lol_html::{RewriteStrSettings, element, rewrite_str};
use serde::Deserialize;

use super::{AttributeRewriteAction, IntegrationAttributeContext, IntegrationAttributeRewriter};

/// One raw URL and its expected integration owner from the shared corpus.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SdkUrlCase {
    /// Descriptive case name for assertion failures.
    pub(super) name: String,
    /// Input before browser DOM URL resolution.
    pub(super) url: String,
    /// Expected integration ID, or none for an unowned URL.
    pub(super) owner: Option<String>,
    /// Owner once `lol_html` has read the attribute, when that differs from `owner`.
    pub(super) server_html_owner: Option<String>,
    /// First-party route and query both GPT rewriters produce for a bootstrap URL.
    pub(super) bootstrap_route: Option<String>,
}

impl SdkUrlCase {
    /// Whether `integration_id` owns the raw URL.
    pub(super) fn owned_by(&self, integration_id: &str) -> bool {
        self.owner.as_deref() == Some(integration_id)
    }

    /// Whether `integration_id` owns the URL once `lol_html` has read it from markup.
    pub(super) fn server_html_owned_by(&self, integration_id: &str) -> bool {
        self.server_html_owner
            .as_ref()
            .or(self.owner.as_ref())
            .map(String::as_str)
            == Some(integration_id)
    }
}

/// Load the URL ownership cases used by both Rust and browser tests.
///
/// # Panics
///
/// Panics if the committed fixture is invalid.
pub(super) fn sdk_url_cases() -> Vec<SdkUrlCase> {
    serde_json::from_str(include_str!(
        "../../../trusted-server-js/lib/test/fixtures/sdk-url-ownership.json"
    ))
    .expect("should parse shared SDK URL ownership corpus")
}

/// Assert that an SDK integration rewrites exactly the corpus URLs it owns to `sdk_path`.
///
/// Checks the raw URL against [`SdkUrlCase::owned_by`] and the markup rewrite
/// against [`SdkUrlCase::server_html_owned_by`].
///
/// # Panics
///
/// Panics if either rewrite disagrees with the case's owner.
pub(super) fn assert_sdk_owner_rewrites(
    integration: &dyn IntegrationAttributeRewriter,
    case: &SdkUrlCase,
    sdk_path: &str,
) {
    let integration_id = integration.integration_id();
    assert_sdk_url_rewrite(
        integration,
        case,
        case.owned_by(integration_id).then_some(sdk_path),
    );
    assert_sdk_html_attribute_rewrite(
        integration,
        case,
        case.server_html_owned_by(integration_id)
            .then_some(sdk_path),
    );
}

/// Assert SDK rewriting for both script and link attribute contexts.
///
/// `expected` is the replacement the integration should produce for this case,
/// or `None` when it should keep the URL.
///
/// # Panics
///
/// Panics if the rewrite result disagrees with `expected`.
pub(super) fn assert_sdk_url_rewrite(
    integration: &dyn IntegrationAttributeRewriter,
    case: &SdkUrlCase,
    expected: Option<&str>,
) {
    let expected = expected.map_or(AttributeRewriteAction::Keep, |path| {
        AttributeRewriteAction::Replace(path.to_string())
    });
    for (attribute, element) in [("src", "script"), ("href", "link")] {
        assert!(
            integration.handles_attribute(attribute),
            "should route {attribute} to the {} rewriter",
            integration.integration_id()
        );
        let context = IntegrationAttributeContext {
            attribute_name: attribute,
            element_name: element,
            request_host: "edge.example.com",
            request_scheme: "https",
            origin_host: "origin.example.com",
        };
        assert_eq!(
            integration.rewrite(attribute, &case.url, &context),
            expected,
            "should apply expected {} {attribute} rewrite for {}: {}",
            integration.integration_id(),
            case.name,
            case.url
        );
    }
}

/// Assert the SDK rewrite of a corpus URL after `lol_html` reads it from markup.
///
/// `expected` is the replacement the integration should write into the markup,
/// or `None` when it should leave the markup unchanged.
///
/// # Panics
///
/// Panics if HTML processing fails or the output disagrees with `expected`.
pub(super) fn assert_sdk_html_attribute_rewrite(
    integration: &dyn IntegrationAttributeRewriter,
    case: &SdkUrlCase,
    expected: Option<&str>,
) {
    for (attribute, tag) in [("src", "script"), ("href", "link")] {
        let html = format!(
            "<{tag} {attribute}=\"{}\"></{tag}>",
            case.url.replace('"', "&quot;")
        );
        let output = rewrite_markup_attribute(integration, &html, tag, attribute);
        let expected_html = expected.map_or(html, |path| {
            format!("<{tag} {attribute}=\"{path}\"></{tag}>")
        });
        assert_eq!(
            output, expected_html,
            "should apply expected HTML {attribute} rewrite for {}",
            case.name
        );
    }
}

/// Run `integration` over the `attribute` of each `tag` element in `html`, as
/// the HTML processor does, and return the rewritten markup.
///
/// `lol_html` passes the attribute value with its character references intact
/// and writes the replacement back without escaping anything but quotes.
///
/// # Panics
///
/// Panics if HTML processing fails or a matched element lacks `attribute`.
pub(super) fn rewrite_markup_attribute(
    integration: &dyn IntegrationAttributeRewriter,
    html: &str,
    tag: &str,
    attribute: &str,
) -> String {
    let context = IntegrationAttributeContext {
        attribute_name: attribute,
        element_name: tag,
        request_host: "edge.example.com",
        request_scheme: "https",
        origin_host: "origin.example.com",
    };
    rewrite_str(
        html,
        RewriteStrSettings {
            element_content_handlers: vec![element!(tag, |element| {
                let value = element
                    .get_attribute(attribute)
                    .expect("should read the rewritten attribute");
                if let AttributeRewriteAction::Replace(next) =
                    integration.rewrite(attribute, &value, &context)
                {
                    element.set_attribute(attribute, &next)?;
                }
                Ok(())
            })],
            ..RewriteStrSettings::default()
        },
    )
    .expect("should process markup")
}
