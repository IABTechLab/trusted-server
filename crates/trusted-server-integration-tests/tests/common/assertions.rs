use super::runtime::{TestError, TestResult};
use error_stack::Report;
use scraper::{Html, Selector};

/// Parse a CSS selector, mapping the error to [`TestError::InvalidSelector`]
fn parse_selector(selector: &str) -> TestResult<Selector> {
    Selector::parse(selector).map_err(|_| Report::new(TestError::InvalidSelector))
}

/// Extract the host (and port) from an absolute URL.
///
/// Strips the `http://` or `https://` scheme prefix and returns the
/// `host:port` string used for URL matching in assertion helpers.
///
/// # Panics
///
/// Panics if `url` does not begin with `http://` or `https://`. This is a
/// programming error — all proxy URLs passed to these assertion helpers must
/// be absolute HTTP URLs (e.g. `"http://127.0.0.1:12345"`). A missing or
/// unrecognized scheme indicates misconfigured test code, not a test
/// assertion failure, so the panic surfaces the problem immediately rather
/// than producing a confusing downstream assertion error.
fn extract_host(url: &str) -> &str {
    url.strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .expect("should have absolute URL with http:// or https:// scheme")
}

/// Assert that HTML contains the trustedserver-js script tag.
///
/// Looks for `<script src="/static/tsjs=...">` injected by the trusted-server
/// HTML processor. The URL format is `/static/tsjs=tsjs-unified.min.js?v={hash}`.
///
/// # Errors
///
/// Returns [`TestError::ScriptTagNotFound`] if no matching script tag exists.
pub fn assert_script_tag_present(html: &str) -> TestResult<()> {
    let document = Html::parse_document(html);
    let selector = parse_selector("script[src*='/static/tsjs=']")?;

    if document.select(&selector).next().is_some() {
        return Ok(());
    }

    Err(Report::new(TestError::ScriptTagNotFound))
}

/// Assert that exactly one `<script id="trustedserver-js">` exists in the HTML.
///
/// This is a stricter variant of [`assert_script_tag_present`] that verifies
/// uniqueness: the trusted-server must inject exactly one script tag with
/// `id="trustedserver-js"` and a `src` containing `/static/tsjs=`.
///
/// # Errors
///
/// Returns [`TestError::ScriptTagNotFound`] if no matching script tag is found.
/// Returns [`TestError::DuplicateScriptTag`] if more than one matching script
/// tag is found.
pub fn assert_unique_script_tag(html: &str) -> TestResult<()> {
    let document = Html::parse_document(html);
    let selector = parse_selector("script#trustedserver-js[src*='/static/tsjs=']")?;

    let count = document.select(&selector).count();

    if count == 0 {
        return Err(Report::new(TestError::ScriptTagNotFound)
            .attach("No script#trustedserver-js[src*='/static/tsjs='] found"));
    }

    if count > 1 {
        return Err(Report::new(TestError::DuplicateScriptTag).attach(format!(
            "Expected exactly 1 script#trustedserver-js, found {count}"
        )));
    }

    Ok(())
}

/// Assert that origin host URLs in `href`/`src` attributes have been rewritten.
///
/// Checks that the proxied HTML no longer contains the origin host in `href`
/// or `src` attributes, and that at least one attribute now contains the proxy
/// host. This verifies the HTML processor's URL rewriting behavior.
///
/// # Errors
///
/// Returns [`TestError::AttributeNotRewritten`] if origin URLs remain or if
/// no proxy URLs are found.
pub fn assert_attributes_rewritten(
    html: &str,
    origin_host: &str,
    proxy_base_url: &str,
) -> TestResult<()> {
    let document = Html::parse_document(html);

    // Extract proxy host from base_url (e.g. "http://127.0.0.1:12345" -> "127.0.0.1:12345")
    let proxy_host = extract_host(proxy_base_url);

    // Check all elements with href or src attributes
    let all_selector = parse_selector("[href], [src]")?;
    let mut found_proxy_url = false;

    for element in document.select(&all_selector) {
        for attr in ["href", "src"] {
            if let Some(value) = element.value().attr(attr) {
                // Origin host should NOT appear in any attribute
                if value.contains(origin_host) {
                    return Err(Report::new(TestError::AttributeNotRewritten)
                        .attach(format!("Origin host still present in {attr}=\"{value}\"")));
                }

                // Track whether we find at least one rewritten proxy URL
                if value.contains(proxy_host) {
                    found_proxy_url = true;
                }
            }
        }
    }

    if !found_proxy_url {
        return Err(
            Report::new(TestError::AttributeNotRewritten).attach(format!(
                "No attributes rewritten to proxy host ({proxy_host}). \
                 Check that the origin HTML contains absolute URLs with {origin_host}"
            )),
        );
    }

    Ok(())
}

/// Assert that URL attributes inside ad-slot elements are rewritten.
///
/// Specifically checks that `href`/`src` attributes on elements *within*
/// `[data-ad-unit]` containers have been rewritten from origin to proxy host.
/// This catches regressions limited to ad markup that a page-wide scan might miss.
///
/// # Errors
///
/// Returns [`TestError::AttributeNotRewritten`] if origin URLs remain inside
/// ad slots or if no rewritten proxy URLs are found inside ad slots.
pub fn assert_ad_slot_urls_rewritten(
    html: &str,
    origin_host: &str,
    proxy_base_url: &str,
) -> TestResult<()> {
    let document = Html::parse_document(html);

    let proxy_host = extract_host(proxy_base_url);

    // Select elements with href/src that are descendants of [data-ad-unit]
    let ad_link_selector = parse_selector("[data-ad-unit] [href], [data-ad-unit] [src]")?;
    let mut found_proxy_url = false;

    for element in document.select(&ad_link_selector) {
        for attr in ["href", "src"] {
            if let Some(value) = element.value().attr(attr) {
                if value.contains(origin_host) {
                    return Err(
                        Report::new(TestError::AttributeNotRewritten).attach(format!(
                            "Origin host still present inside ad slot: {attr}=\"{value}\""
                        )),
                    );
                }
                if value.contains(proxy_host) {
                    found_proxy_url = true;
                }
            }
        }
    }

    if !found_proxy_url {
        return Err(
            Report::new(TestError::AttributeNotRewritten).attach(format!(
                "No URL attributes inside ad slots rewritten to proxy host ({proxy_host}). \
                 Ensure ad-slot fixtures contain href/src with origin host"
            )),
        );
    }

    Ok(())
}

/// Assert that `data-ad-unit` attribute values are preserved unchanged.
///
/// The trusted-server rewrites URL-bearing attributes (`href`, `src`) but must
/// NOT modify non-URL attributes like `data-ad-unit`. This assertion verifies
/// that ad-slot markup passes through the proxy intact.
///
/// # Arguments
///
/// * `html` - The proxied HTML response body.
/// * `expected_units` - The `data-ad-unit` values that must be present unchanged.
///
/// # Errors
///
/// Returns [`TestError::AttributeNotRewritten`] if any expected `data-ad-unit`
/// value is missing from the proxied HTML.
pub fn assert_data_ad_units_preserved(html: &str, expected_units: &[&str]) -> TestResult<()> {
    let document = Html::parse_document(html);
    let selector = parse_selector("[data-ad-unit]")?;

    let found_units: Vec<String> = document
        .select(&selector)
        .filter_map(|el| el.value().attr("data-ad-unit").map(String::from))
        .collect();

    for expected in expected_units {
        if !found_units.iter().any(|u| u == expected) {
            return Err(
                Report::new(TestError::AttributeNotRewritten).attach(format!(
                    "data-ad-unit=\"{expected}\" not found in proxied HTML. \
                     Found units: {found_units:?}"
                )),
            );
        }
    }

    Ok(())
}

/// Assert that a form's `action` attribute has been rewritten from origin to proxy.
///
/// Finds a `<form>` matching the given CSS selector and verifies its `action`
/// attribute no longer contains the origin host and instead points to the proxy.
///
/// # Errors
///
/// Returns [`TestError::AttributeNotRewritten`] if the form is not found, has
/// no `action`, or the `action` still contains the origin host.
pub fn assert_form_action_rewritten(
    html: &str,
    form_selector: &str,
    origin_host: &str,
    proxy_base_url: &str,
) -> TestResult<()> {
    let document = Html::parse_document(html);
    let selector = parse_selector(form_selector)?;

    let proxy_host = extract_host(proxy_base_url);

    let form = document.select(&selector).next().ok_or_else(|| {
        Report::new(TestError::AttributeNotRewritten)
            .attach(format!("No form matching '{form_selector}' found in HTML"))
    })?;

    let action = form.value().attr("action").ok_or_else(|| {
        Report::new(TestError::AttributeNotRewritten)
            .attach(format!("Form '{form_selector}' has no action attribute"))
    })?;

    if action.contains(origin_host) {
        return Err(
            Report::new(TestError::AttributeNotRewritten).attach(format!(
                "Form action still contains origin host: action=\"{action}\""
            )),
        );
    }

    if !action.contains(proxy_host) {
        return Err(
            Report::new(TestError::AttributeNotRewritten).attach(format!(
                "Form action not rewritten to proxy host ({proxy_host}): action=\"{action}\""
            )),
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TSJS: &str = r#"<script src="/static/tsjs=tsjs-unified.min.js?v=abc123" id="trustedserver-js"></script>"#;
    const ORIGIN: &str = "127.0.0.1:8888";
    const PROXY: &str = "http://127.0.0.1:9999";

    #[test]
    fn extract_host_strips_supported_schemes() {
        for (case, url, host) in [
            ("HTTP", "http://127.0.0.1:9999", "127.0.0.1:9999"),
            ("HTTPS", "https://example.com:443", "example.com:443"),
        ] {
            assert_eq!(extract_host(url), host, "{case}: should keep host and port");
        }
    }

    #[test]
    #[should_panic(expected = "should have absolute URL with http:// or https:// scheme")]
    fn extract_host_panics_on_relative_url() {
        extract_host("127.0.0.1:9999");
    }

    #[test]
    fn detects_the_unified_script() {
        for (case, html, valid) in [
            ("unified script", TSJS, true),
            ("missing script", "<head></head>", false),
            (
                "other script",
                r#"<script src="/some/other/script.js"></script>"#,
                false,
            ),
        ] {
            let result = assert_script_tag_present(html);
            assert_eq!(
                result.is_ok(),
                valid,
                "{case}: unexpected script check: {result:?}"
            );
        }
    }

    #[test]
    fn distinguishes_proxy_attributes_from_origin_and_relative_urls() {
        for (case, html, valid) in [
            (
                "proxy URLs",
                r#"<a href="http://127.0.0.1:9999/page">Link</a><img src="http://127.0.0.1:9999/images/test.png">"#,
                true,
            ),
            (
                "origin URL",
                r#"<a href="http://127.0.0.1:8888/page">Link</a>"#,
                false,
            ),
            (
                "relative URL",
                r#"<a href="/relative/path">Link</a>"#,
                false,
            ),
        ] {
            let result = assert_attributes_rewritten(html, ORIGIN, PROXY);
            assert_eq!(
                result.is_ok(),
                valid,
                "{case}: unexpected attribute check: {result:?}"
            );
        }
    }

    #[test]
    fn checks_rewritten_ad_slot_urls() {
        for (case, slot, valid) in [
            (
                "proxy URLs",
                r#"<a href="http://127.0.0.1:9999/ad/banner-landing">Banner</a><img src="http://127.0.0.1:9999/ad/banner.png">"#,
                true,
            ),
            (
                "origin URL",
                r#"<a href="http://127.0.0.1:8888/ad/banner-landing">Banner</a>"#,
                false,
            ),
            ("no URLs", "<p>No links here</p>", false),
        ] {
            let html = format!(r#"<div data-ad-unit="/test/banner">{slot}</div>"#);
            let result = assert_ad_slot_urls_rewritten(&html, ORIGIN, PROXY);
            assert_eq!(
                result.is_ok(),
                valid,
                "{case}: unexpected ad-slot URL check: {result:?}"
            );
        }
    }

    #[test]
    fn requires_exactly_one_identified_unified_script() {
        let duplicate = TSJS.repeat(2);
        for (case, html, valid) in [
            ("unique script", TSJS, true),
            ("missing script", "<head></head>", false),
            ("duplicate script", duplicate.as_str(), false),
            (
                "script without ID",
                r#"<script src="/static/tsjs=tsjs-unified.min.js?v=abc"></script>"#,
                false,
            ),
        ] {
            let result = assert_unique_script_tag(html);
            assert_eq!(
                result.is_ok(),
                valid,
                "{case}: unexpected uniqueness check: {result:?}"
            );
        }
    }

    #[test]
    fn checks_expected_ad_units_are_preserved() {
        let banner = r#"<div data-ad-unit="/test/banner">Ad</div>"#;
        let both = format!(r#"{banner}<div data-ad-unit="/test/sidebar">Ad</div>"#);
        for (case, html, valid) in [
            ("both ad units", both.as_str(), true),
            ("missing sidebar", banner, false),
        ] {
            let result = assert_data_ad_units_preserved(html, &["/test/banner", "/test/sidebar"]);
            assert_eq!(
                result.is_ok(),
                valid,
                "{case}: unexpected ad-unit check: {result:?}"
            );
        }
    }

    #[test]
    fn checks_form_action_reaches_the_proxy() {
        for (case, html, valid) in [
            (
                "proxy action",
                r#"<form id="contact-form" action="http://127.0.0.1:9999/api/contact" method="POST"><input name="name"></form>"#,
                true,
            ),
            (
                "origin action",
                r#"<form id="contact-form" action="http://127.0.0.1:8888/api/contact" method="POST"><input name="name"></form>"#,
                false,
            ),
            ("missing form", "<p>No form here</p>", false),
        ] {
            let result = assert_form_action_rewritten(html, "form#contact-form", ORIGIN, PROXY);
            assert_eq!(
                result.is_ok(),
                valid,
                "{case}: unexpected form action check: {result:?}"
            );
        }
    }
}
