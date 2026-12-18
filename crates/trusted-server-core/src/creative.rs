//! Creative HTML/CSS rewriting utilities.
//!
//! Goals:
//! - Normalize external asset fetches in ad creatives (HTML/CSS) to a single
//!   first-party proxy endpoint so the publisher can control egress.
//! - Route click-through links through a signed first-party click redirect.
//! - Leave relative URLs and non-network schemes untouched.
//!
//! Key behaviors:
//! - Absolute and protocol-relative asset URLs (http/https or `//`) are proxied to
//!   `{public_origin}/first-party/proxy?tsurl=<base-url>&<original-query-params>&tstoken=<sig>` across these locations:
//!   - `<img src>`, `data-src`, `[srcset]`, `[imagesrcset]`
//!   - `<script src>`
//!   - `<video src>`, `<audio src>`, `<source src>`
//!   - `<object data>`, `<embed src>`
//!   - `<input type="image" src>`
//!   - SVG: `<image href|xlink:href>`, `<use href|xlink:href>`
//!   - `<iframe src>`
//!   - `<link rel~="stylesheet|preload|prefetch" href>`
//!   - Inline styles (`[style]`) and `<style>` blocks: url(...) values are rewritten
//! - Click-through links (`<a href>`, `<area href>`) are wrapped in
//!   `/first-party/click?tsurl=<base-url>&<original-query-params>&tstoken=<sig>`,
//!   and the same URL is copied into `data-tsclick` for the creative runtime's
//!   click guard.
//! - Hosts matching `[rewrite] exclude_domains` are left untouched, for assets
//!   and links alike.
//! - Bidder-supplied `<base>` elements lose their `href` so root-relative
//!   first-party URLs cannot be rebased. A `<base>` with a `target` keeps it;
//!   one without is removed.
//! - Relative URLs (e.g., `/path`, `../path`, `local/file`) remain unchanged.
//! - Non-network schemes are ignored: `data:`, `javascript:`, `mailto:`, `tel:`,
//!   `blob:`, `about:`.
//! - When `[rewrite] include_domains` is non-empty, only asset URLs on listed
//!   hosts are proxied. Links ignore it.
//!
//! Switches:
//! - Auction creatives (`POST /auction` and inline SSAT/page-bids) rewrite asset
//!   URLs when [`AuctionConfig::rewrite_creatives`] is on and wrap links when
//!   [`AuctionConfig::rewrites_auction_clicks`] is on; an unset
//!   [`AuctionConfig::rewrite_clicks`] follows `rewrite_creatives`. `<base>`
//!   handling runs when either is on, as does TSJS injection on the
//!   `POST /auction` path. With both off the
//!   rewrite pass is skipped.
//! - HTML fetched through `/first-party/proxy` rewrites asset URLs and wraps
//!   links unless `rewrite_clicks` is explicitly `false`
//!   ([`AuctionConfig::rewrites_proxied_clicks`]). The pass runs only while
//!   [`AuctionConfig::rewrite_creatives`] is on, which is also when that route
//!   answers. Other proxy callers that do not stream, such as the Google Tag
//!   Manager integration, follow the same switch and pass HTML and CSS through
//!   unchanged while it is off.
//! - The public [`rewrite_creative_html`] and [`rewrite_inline_creative_html`]
//!   wrappers rewrite assets and links unconditionally.
//!
//! Notable helpers:
//! - `normalize_creative_url(&str) -> Option<Url>`: Normalizes an absolute or
//!   protocol-relative http(s) URL; returns `None` for relative input,
//!   non-network schemes and unparseable values. Host policy lives on
//!   [`crate::settings::Rewrite`].
//! - `rewrite_srcset(&Settings, &str) -> String`: Rewrites `srcset`/`imagesrcset`
//!   values, proxying absolute candidates and preserving descriptors (`1x`,
//!   `1.5x`, `100w`).
//! - `split_srcset_candidates(&str) -> Vec<&str>`: Robust splitting that supports
//!   commas with or without spaces and avoids splitting the mediatype/data comma
//!   in a leading `data:` URL.
//! - `rewrite_css_body(&Settings, &str) -> Result<String, CssRewriteError>`:
//!   Rewrites url(...) occurrences inside CSS bodies.
//!
//! See the tests in this module for comprehensive cases, including irregular
//! spacing, no-space commas, and `data:` handling.
//!
//! [`AuctionConfig::rewrite_creatives`]: crate::auction_config_types::AuctionConfig::rewrite_creatives
//! [`AuctionConfig::rewrite_clicks`]: crate::auction_config_types::AuctionConfig::rewrite_clicks
//! [`AuctionConfig::rewrites_auction_clicks`]: crate::auction_config_types::AuctionConfig::rewrites_auction_clicks
//! [`AuctionConfig::rewrites_proxied_clicks`]: crate::auction_config_types::AuctionConfig::rewrites_proxied_clicks

use std::borrow::Cow;

use crate::http_util::compute_encrypted_sha256_token;
use crate::settings::Settings;
use crate::streaming_processor::StreamProcessor;
use crate::tsjs;
use lol_html::{HtmlRewriter, Settings as HtmlSettings, element, html_content::ContentType, text};
use std::fmt::{self, Write as _};
use std::io;

/// Maximum size of response body that can be buffered for rewriting.
/// Responses larger than this will be rejected to prevent memory exhaustion.
const MAX_REWRITABLE_BODY_SIZE: usize = 10 * 1024 * 1024; // 10 MB

/// Normalizes a creative URL to an absolute HTTP(S) [`url::Url`].
///
/// Trims surrounding whitespace, resolves a protocol-relative `//cdn.example.com/...`
/// against `https:`, and accepts only `http://` and `https://` input (ASCII
/// case-insensitive). Returns `None` for empty, relative, non-network-scheme or
/// unparseable input. Applies no host policy; see
/// [`crate::settings::Rewrite::should_proxy_asset`] and
/// [`crate::settings::Rewrite::should_wrap_click`].
pub(super) fn normalize_creative_url(url: &str) -> Option<url::Url> {
    let trimmed = url.trim();
    let is_http = trimmed
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"));
    let is_https = trimmed
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"));
    if trimmed.starts_with("//") {
        url::Url::parse(&format!("https:{trimmed}")).ok()
    } else if is_http || is_https {
        url::Url::parse(trimmed).ok()
    } else {
        None
    }
}

/// Normalizes `raw` and returns it when asset policy allows proxying its host.
fn asset_target(settings: &Settings, raw: &str) -> Option<url::Url> {
    normalize_creative_url(raw).filter(|url| {
        url.host_str()
            .is_some_and(|host| settings.rewrite.should_proxy_asset(host))
    })
}

/// Normalizes `raw` and returns it when click policy allows wrapping its host.
fn click_target(settings: &Settings, raw: &str) -> Option<url::Url> {
    normalize_creative_url(raw).filter(|url| {
        url.host_str()
            .is_some_and(|host| settings.rewrite.should_wrap_click(host))
    })
}

/// Maximum number of nested parser scopes [`rewrite_style_urls`] will enter.
///
/// The walk recurses into blocks, functions and `@import` preludes, and the CSS
/// it reads is supplied by the upstream creative, so an input of nothing but
/// `{` would otherwise decide how deep the stack goes — and an overflow aborts
/// the guest, turning a 2 KB style attribute into a failed response. Measured on
/// `wasm32-wasip1`, the walk survives 1,000 nested blocks and overflows by
/// 1,100, so this leaves room for a stack an order of magnitude smaller than
/// the one measured. It is still far above any real stylesheet, where nesting
/// is a declaration list inside a handful of blocks. Entering this many
/// scopes costs one more stack frame than the bound, since the outermost walk
/// has entered none.
///
/// An iterative walk would need no bound, but the tokenizer only exposes a
/// block through a closure, so each nested slice would be re-read from its
/// start — quadratic in the input, which [`MAX_REWRITABLE_BODY_SIZE`] allows
/// to be 10 MB. Recursing stays linear and bounds the stack instead.
///
/// A scope is anything whose contents the walk reads by recursing: a block, a
/// function that may hold a value of its own (`image-set()`, `var()`), an
/// `@import` prelude. Reading the single string argument of a `url()` or
/// `src()` is not one — that grammar is terminal, so it costs no recursion and
/// is not charged a level. Without that exemption the bound would depend on
/// how a URL is spelled, admitting `url(https://…)` where it rejects the
/// identical `url("https://…")`, and rejection discards the whole stylesheet.
const MAX_CSS_NESTING_DEPTH: usize = 64;

/// Rewrites URL references inside a CSS string to the first-party proxy.
///
/// Covers every form the browser fetches: `url()` and `src()`, a bare string
/// candidate in `image-set()`, and an `@import` prelude string.
///
/// `base_origin` is the already resolved browser-facing origin.
///
/// Values are read with a CSS tokenizer rather than by scanning for quotes, so
/// the extent of a value comes from the grammar and escapes are already
/// resolved. That matters in both directions: a value whose escapes hide an
/// absolute URL (`url("https://t.example/\70 ixel.gif")`) is still proxied, and
/// a malformed value — which the tokenizer reports as a bad URL or bad string,
/// exactly what a browser discards — is left untouched rather than guessed at.
///
/// A rewritten reference keeps the shape it was read in — `url()` as `url()`,
/// `src()` as `src()`, a bare string as a bare string — because the forms are
/// not interchangeable to a browser. Only the value inside is replaced, and
/// it is re-quoted, so the output is normalized in that respect rather than
/// byte-preserved. Anything not rewritten keeps its original bytes.
///
/// A URL that only exists after custom-property substitution is out of reach:
/// `--c:"https://t.example/a.png"` used as `image-set(var(--c) 1x)` is a URL to
/// the browser, but the string and its use are separate declarations and
/// resolving one against the other is the cascade's job, not a rewriter's. The
/// inline fallback form, `image-set(var(--c, "https://t.example/a.png") 1x)`,
/// is substituted in place and is rewritten. A `url()` token in a custom
/// property is also rewritten, since it is a URL wherever it lands.
///
/// CSS nested past [`MAX_CSS_NESTING_DEPTH`] is rejected outright (empty string
/// returned), matching [`MAX_CREATIVE_SIZE`]. The alternative — keeping the
/// rewrite of everything above the cap and passing the deeper bytes through —
/// turns the bound into a way around the rewrite: a `url()` placed below the
/// cap is never inspected and reaches the browser untouched, which is the leak
/// this exists to close. Rejecting costs the styling of CSS no real page
/// produces; passing through would cost the guarantee.
///
/// This entry point serves markup, where the stylesheet is one part of a
/// document the rest of which is still rewritten, so a rejection drops that
/// part and is reported in the log. A whole CSS response has no such
/// remainder — see [`rewrite_css_body`], which reports the rejection to its
/// caller so the response carries it.
pub(super) fn rewrite_style_urls(settings: &Settings, style: &str, base_origin: &str) -> String {
    drop_if_rejected(
        rewrite_style_urls_in_context(settings, style, base_origin, true, MAX_REWRITABLE_BODY_SIZE),
        "<style> block",
    )
}

/// Rewrites a style attribute, where `@import` is ordinary declaration data.
fn rewrite_style_attribute_urls(settings: &Settings, style: &str, base_origin: &str) -> String {
    drop_if_rejected(
        rewrite_style_urls_in_context(
            settings,
            style,
            base_origin,
            false,
            MAX_REWRITABLE_BODY_SIZE,
        ),
        "style attribute",
    )
}

/// Turns a rejected rewrite into an empty stylesheet, naming what was dropped
/// so the log says which part of the document lost its styling.
fn drop_if_rejected(rewritten: Result<String, CssRewriteError>, dropped: &str) -> String {
    rewritten.unwrap_or_else(|error| {
        log::warn!("Dropping a {dropped}: {error}");
        String::new()
    })
}

/// Returns rewritten CSS within the nesting and output-size limits.
fn rewrite_style_urls_in_context(
    settings: &Settings,
    style: &str,
    base_origin: &str,
    allows_import_rules: bool,
    output_limit: usize,
) -> Result<String, CssRewriteError> {
    let mut rewriter = CssUrlRewriter {
        settings,
        style,
        base_origin,
        allows_import_rules,
        out: CssOutput {
            value: String::with_capacity(style.len().min(output_limit)),
            limit: output_limit,
        },
        write_pos: 0,
        error: None,
    };
    let mut input = cssparser::ParserInput::new(style);
    let mut parser = cssparser::Parser::new(&mut input);
    rewriter.walk(&mut parser, 0, BareStringUrls::Never);
    if let Some(error) = rewriter.error {
        return Err(error);
    }
    rewriter
        .out
        .write_str(&style[rewriter.write_pos..])
        .map_err(|_| CssRewriteError::OutputTooLarge)?;
    Ok(rewriter.out.value)
}

/// Checks each append before allocating output, including CSS string escapes.
struct CssOutput {
    value: String,
    limit: usize,
}

impl fmt::Write for CssOutput {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        if value.len() > self.limit.saturating_sub(self.value.len()) {
            return Err(fmt::Error);
        }
        let required = self.value.len() + value.len();
        if required > self.value.capacity() {
            let capacity = required
                .max(self.value.capacity().saturating_mul(2))
                .min(self.limit);
            self.value.reserve_exact(capacity - self.value.len());
        }
        self.value.push_str(value);
        Ok(())
    }
}

/// Splices rewritten `url()` values into a copy of the original CSS.
struct CssUrlRewriter<'a> {
    settings: &'a Settings,
    style: &'a str,
    base_origin: &'a str,
    /// Whether the outermost scope is a stylesheet that may contain `@import`.
    allows_import_rules: bool,
    out: CssOutput,
    write_pos: usize,
    /// Any refusal invalidates the entire rewrite.
    error: Option<CssRewriteError>,
}

impl CssUrlRewriter<'_> {
    /// Visits every token at this nesting level, descending into blocks and
    /// functions because a `url()` may appear at any depth.
    ///
    /// `depth` is the number of parser scopes already entered; descending past
    /// [`MAX_CSS_NESTING_DEPTH`] records an error instead of recursing.
    ///
    /// `strings_are_urls` marks a context where a bare quoted string is itself
    /// a URL the browser fetches: an `image-set()` argument list, or an
    /// `@import` prelude. It is false almost everywhere else — a `font-family`
    /// or `content` string must not be touched. The mode is local to this
    /// parser scope, so no malformed at-rule can carry it into a sibling.
    fn walk(
        &mut self,
        parser: &mut cssparser::Parser<'_, '_>,
        depth: usize,
        strings_are_urls: BareStringUrls,
    ) {
        // Scope-local, so it cannot carry into a sibling or later scope.
        let mut bare_strings = strings_are_urls;
        // Only the start of a top-level stylesheet rule can introduce an
        // `@import`; the same token is ordinary data in declarations and in
        // another at-rule's prelude.
        let is_stylesheet_root = depth == 0 && self.allows_import_rules;
        let mut rule_may_start = is_stylesheet_root;
        loop {
            // The output is already void once a scope was refused, so stop
            // rather than scan the siblings of the one that went too deep.
            if self.error.is_some() {
                return;
            }
            let token_start = parser.position().byte_index();
            // Owned so the token stops borrowing the parser before the body of
            // a block or function is read.
            let found = match parser.next_including_whitespace_and_comments() {
                Ok(cssparser::Token::UnquotedUrl(value)) => {
                    CssToken::Url(value.as_ref().to_owned(), UrlShape::Function("url"))
                }
                Ok(cssparser::Token::QuotedString(value))
                    if bare_strings != BareStringUrls::Never =>
                {
                    CssToken::Url(value.as_ref().to_owned(), UrlShape::BareString)
                }
                Ok(cssparser::Token::Function(name)) if is_url_function(name.as_ref()) => {
                    CssToken::UrlFunction(url_function_name(name.as_ref()))
                }
                Ok(cssparser::Token::Function(name)) => CssToken::Block(
                    if takes_bare_string_urls(name.as_ref()) {
                        BareStringUrls::Every
                    } else if bare_strings == BareStringUrls::Every
                        && substitutes_a_fallback(name.as_ref())
                    {
                        // The fallback is substituted in place, so a string
                        // there is read in the context around it.
                        BareStringUrls::Every
                    } else {
                        BareStringUrls::Never
                    },
                    false,
                ),
                Ok(cssparser::Token::ParenthesisBlock | cssparser::Token::SquareBracketBlock) => {
                    CssToken::Block(BareStringUrls::Never, false)
                }
                Ok(cssparser::Token::CurlyBracketBlock) => {
                    CssToken::Block(BareStringUrls::Never, is_stylesheet_root)
                }
                // `@import "…";` names a stylesheet the browser loads, so its
                // prelude reads a bare string as a URL.
                Ok(cssparser::Token::AtKeyword(name))
                    if rule_may_start && name.eq_ignore_ascii_case("import") =>
                {
                    CssToken::ImportPrelude
                }
                Ok(cssparser::Token::Semicolon) => CssToken::RuleBoundary,
                Ok(cssparser::Token::CDO | cssparser::Token::CDC) if is_stylesheet_root => {
                    CssToken::Skippable
                }
                Ok(cssparser::Token::WhiteSpace(_) | cssparser::Token::Comment(_)) => {
                    CssToken::Skippable
                }
                Ok(_) => CssToken::Other,
                Err(_) => break,
            };
            let carries_a_value = !matches!(found, CssToken::Skippable);
            let ends_rule = matches!(found, CssToken::RuleBoundary | CssToken::Block(_, true));

            match found {
                CssToken::Url(value, shape) => self.rewrite(&value, token_start, parser, shape),
                CssToken::UrlFunction(function) => {
                    self.rewrite_url_function(parser, token_start, function, depth);
                }
                CssToken::ImportPrelude => {
                    // Ends at the `;` or `{` that ends the at-rule, and the
                    // delimiter itself is left for this loop to read, so the
                    // prelude cannot reach a later declaration.
                    let _ = parser.parse_until_before(
                        cssparser::Delimiter::Semicolon | cssparser::Delimiter::CurlyBracketBlock,
                        |prelude| -> Result<(), cssparser::ParseError<'_, ()>> {
                            self.descend(prelude, depth, BareStringUrls::FirstValue);
                            Ok(())
                        },
                    );
                }
                CssToken::Block(nested_strings_are_urls, _) => {
                    // `parse_nested_block` must be called to consume the body;
                    // skipping it would leave the block unvisited.
                    let _ = parser.parse_nested_block(
                        |inner| -> Result<(), cssparser::ParseError<'_, ()>> {
                            self.descend(inner, depth, nested_strings_are_urls);
                            Ok(())
                        },
                    );
                }
                CssToken::RuleBoundary | CssToken::Skippable | CssToken::Other => {}
            }

            // The prelude's URL is its first value, so once a value has been
            // read no later string in this scope is one.
            if carries_a_value && bare_strings == BareStringUrls::FirstValue {
                bare_strings = BareStringUrls::Never;
            }
            if ends_rule {
                rule_may_start = is_stylesheet_root;
            } else if carries_a_value {
                rule_may_start = false;
            }
        }
    }

    /// Reads a nested scope one level down, or refuses it.
    ///
    /// Every recursion the walk makes goes through here, so one bound covers
    /// blocks, functions and `@import` preludes alike and no scope can be
    /// entered on a path that forgot to check. `depth` is the depth of the
    /// scope being descended *from*.
    fn descend(
        &mut self,
        parser: &mut cssparser::Parser<'_, '_>,
        depth: usize,
        strings_are_urls: BareStringUrls,
    ) {
        if depth >= MAX_CSS_NESTING_DEPTH {
            self.error = Some(CssRewriteError::NestingTooDeep);
            return;
        }
        self.walk(parser, depth + 1, strings_are_urls);
    }

    /// Replaces the span just consumed with a proxied reference in `shape`, or
    /// leaves it.
    fn rewrite(
        &mut self,
        value: &str,
        token_start: usize,
        parser: &cssparser::Parser<'_, '_>,
        shape: UrlShape,
    ) {
        let Some(target) = asset_target(self.settings, value) else {
            return;
        };
        let token_end = parser.position().byte_index();
        let result = (|| -> fmt::Result {
            self.out
                .write_str(&self.style[self.write_pos..token_start])?;
            let proxied = build_proxy_url(self.settings, target.as_str(), self.base_origin);
            if let UrlShape::Function(name) = shape {
                self.out.write_str(name)?;
                self.out.write_char('(')?;
            }
            cssparser::serialize_string(&proxied, &mut self.out)?;
            if matches!(shape, UrlShape::Function(_)) {
                self.out.write_char(')')?;
            }
            Ok(())
        })();
        if result.is_err() {
            self.error = Some(CssRewriteError::OutputTooLarge);
        }
        self.write_pos = token_end;
    }

    /// Rewrites a `url(` or `src(` call, or descends into its argument.
    ///
    /// The argument is normally a single string. A `src()` may instead hold a
    /// `var()`, whose fallback is substituted in place, so that is walked and
    /// the fallback rewritten where it sits — leaving the call's own shape
    /// alone, since a substituted `src()` argument has to stay a string. A
    /// `url()` argument is not walked: an engine does not substitute inside
    /// it, so a fallback there is never the URL that gets requested.
    ///
    /// Reading the argument costs no recursion unless it is walked, so only
    /// that walk is charged against [`MAX_CSS_NESTING_DEPTH`] — a quoted URL
    /// is admitted at the same depth as an unquoted one.
    fn rewrite_url_function(
        &mut self,
        parser: &mut cssparser::Parser<'_, '_>,
        token_start: usize,
        function: &'static str,
        depth: usize,
    ) {
        let substitutes = function == "src";
        let mut single_string = None;
        let _ = parser.parse_nested_block(|inner| -> Result<(), cssparser::ParseError<'_, ()>> {
            let start = inner.state();
            if let Ok(cssparser::Token::QuotedString(read)) = inner.next() {
                let read = read.as_ref().to_owned();
                if inner.is_exhausted() {
                    single_string = Some(read);
                    return Ok(());
                }
            }
            inner.reset(&start);
            if substitutes {
                self.descend(inner, depth, BareStringUrls::Every);
            }
            Ok(())
        });
        if let Some(value) = single_string {
            self.rewrite(&value, token_start, parser, UrlShape::Function(function));
        }
    }
}

/// What a token turned out to be while scanning for `url()` references.
enum CssToken {
    /// A reference read as a value in its own right, carrying its resolved
    /// value and the shape to write back.
    Url(String, UrlShape),
    /// The opening of a `url(` or `src(` function, whose argument has yet to
    /// be read. Carries the name to re-emit, which is not always `url`.
    UrlFunction(&'static str),

    /// A block or other function, whose body may contain a `url()`. Carries
    /// whether a bare string inside it is itself a URL and whether its closing
    /// returns the outer parser to a top-level rule boundary.
    Block(BareStringUrls, bool),
    /// The start of an `@import`, whose prelude names a stylesheet.
    ImportPrelude,
    /// Whitespace or a comment, which carries no value.
    Skippable,
    /// A semicolon that ends the current top-level rule.
    RuleBoundary,
    /// Anything else.
    Other,
}

/// Where a bare quoted string in a scope is itself a URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BareStringUrls {
    /// A string is never a URL — a `content` or `font-family` value.
    Never,
    /// Every candidate is a URL, as in an `image-set()` argument list.
    Every,
    /// Only the first value is, as in an `@import` prelude: the grammar takes
    /// one stylesheet URL, and anything after it is a layer, a supports
    /// condition or a media query.
    FirstValue,
}

/// How a rewritten reference is written back.
///
/// The shape is preserved rather than normalized, because the forms are not
/// interchangeable: `src()` is honoured where `url()` is not, and a bare
/// string is the only form an `image-set()` candidate may take once it has
/// been substituted into a `src()` argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UrlShape {
    /// A function call, written with the name it was read as.
    Function(&'static str),
    /// A bare quoted string, as an `image-set()` candidate or an `@import`
    /// prelude uses.
    BareString,
}

/// The name to re-emit for a URL function, preserving `src()` as itself.
fn url_function_name(name: &str) -> &'static str {
    if name.eq_ignore_ascii_case("src") {
        "src"
    } else {
        "url"
    }
}

/// Whether a function's argument is a URL, as `url()` and `src()` both are.
fn is_url_function(name: &str) -> bool {
    name.eq_ignore_ascii_case("url") || name.eq_ignore_ascii_case("src")
}

/// Whether a function substitutes a fallback argument in place.
///
/// `var()` and `env()` both resolve to their fallback when the name they
/// reference is not set, so a string written there is a string the engine ends
/// up with. `env()` matters as much as `var()` despite being the rarer of the
/// two: an unrecognised name is exactly the case its fallback exists for, and
/// `image-set()` — where such a fallback is a URL candidate — is supported
/// everywhere today.
fn substitutes_a_fallback(name: &str) -> bool {
    name.eq_ignore_ascii_case("var") || name.eq_ignore_ascii_case("env")
}

/// Whether a function accepts a bare string as a URL, rather than only `url()`.
///
/// `image-set()` takes each candidate as either a `url()` or a plain string,
/// and the browser fetches the string form just the same.
fn takes_bare_string_urls(name: &str) -> bool {
    name.eq_ignore_ascii_case("image-set") || name.eq_ignore_ascii_case("-webkit-image-set")
}

/// Reads an attribute's value as the browser will use it.
///
/// `lol_html` returns attribute values with HTML entities still encoded, so
/// `?a=1&amp;b=2` would otherwise be parsed and signed with a parameter named
/// `amp;b`. Every URL check and rewrite must run on the decoded value.
fn decoded_attribute<H: lol_html::HandlerTypes>(
    el: &lol_html::html_content::Element<'_, '_, H>,
    name: &str,
) -> Option<String> {
    el.get_attribute(name)
        .map(|value| decode_attribute_value(&value).into_owned())
}

/// Named references a browser decodes in an attribute without a trailing `;`.
///
/// Source: the semicolon-less names in <https://html.spec.whatwg.org/entities.json>.
const LEGACY_NAMED_REFERENCES: [&str; 106] = [
    "AElig", "AMP", "Aacute", "Acirc", "Agrave", "Aring", "Atilde", "Auml", "COPY", "Ccedil",
    "ETH", "Eacute", "Ecirc", "Egrave", "Euml", "GT", "Iacute", "Icirc", "Igrave", "Iuml", "LT",
    "Ntilde", "Oacute", "Ocirc", "Ograve", "Oslash", "Otilde", "Ouml", "QUOT", "REG", "THORN",
    "Uacute", "Ucirc", "Ugrave", "Uuml", "Yacute", "aacute", "acirc", "acute", "aelig", "agrave",
    "amp", "aring", "atilde", "auml", "brvbar", "ccedil", "cedil", "cent", "copy", "curren", "deg",
    "divide", "eacute", "ecirc", "egrave", "eth", "euml", "frac12", "frac14", "frac34", "gt",
    "iacute", "icirc", "iexcl", "igrave", "iquest", "iuml", "laquo", "lt", "macr", "micro",
    "middot", "nbsp", "not", "ntilde", "oacute", "ocirc", "ograve", "ordf", "ordm", "oslash",
    "otilde", "ouml", "para", "plusmn", "pound", "quot", "raquo", "reg", "sect", "shy", "sup1",
    "sup2", "sup3", "szlig", "thorn", "times", "uacute", "ucirc", "ugrave", "uml", "uuml",
    "yacute", "yen", "yuml",
];

/// Looks up a named reference by its name without the `;`.
fn named_reference(name: &str) -> Option<&'static str> {
    html_escape::NAMED_ENTITIES
        .binary_search_by(|(candidate, _)| candidate.cmp(&name.as_bytes()))
        .ok()
        .map(|index| html_escape::NAMED_ENTITIES[index].1)
}

/// Maps a numeric character reference's value to the character a browser uses.
fn numeric_reference(value: u32) -> char {
    // The HTML spec maps C1 controls to their windows-1252 characters.
    const C1: [u32; 32] = [
        0x20AC, 0x81, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160,
        0x2039, 0x0152, 0x8D, 0x017D, 0x8F, 0x90, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013,
        0x2014, 0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x9D, 0x017E, 0x0178,
    ];
    let value = match value {
        0x80..=0x9F => C1[(value - 0x80) as usize],
        _ => value,
    };
    // Zero, surrogates and out-of-range values all become U+FFFD.
    match value {
        0 => char::REPLACEMENT_CHARACTER,
        _ => char::from_u32(value).unwrap_or(char::REPLACEMENT_CHARACTER),
    }
}

/// Decodes character references in an attribute value the way a browser does.
///
/// Follows the HTML tokenizer's attribute rules: numeric references need no
/// `;`, and a semicolon-less legacy name is decoded unless `=` or an ASCII
/// alphanumeric follows it. `html_escape` requires the `;` everywhere, so a
/// value such as `p&#105xel.gif` would otherwise keep a `#` that URL parsing
/// reads as a fragment.
fn decode_attribute_value(value: &str) -> Cow<'_, str> {
    if !value.contains('&') {
        return Cow::Borrowed(value);
    }
    let bytes = value.as_bytes();
    let mut decoded = String::with_capacity(value.len());
    let mut copied = 0;
    let mut index = 0;
    while let Some(offset) = value[index..].find('&') {
        let start = index + offset;
        index = start + 1;
        let (character, end): (Cow<'static, str>, usize) = if bytes.get(index) == Some(&b'#') {
            let hex = matches!(bytes.get(index + 1), Some(b'x' | b'X'));
            let digits_start = index + 1 + usize::from(hex);
            let digits_end = bytes[digits_start..]
                .iter()
                .position(|byte| {
                    if hex {
                        !byte.is_ascii_hexdigit()
                    } else {
                        !byte.is_ascii_digit()
                    }
                })
                .map_or(bytes.len(), |position| digits_start + position);
            if digits_end == digits_start {
                continue;
            }
            let radix = if hex { 16 } else { 10 };
            let number = bytes[digits_start..digits_end]
                .iter()
                .fold(0_u32, |number, byte| {
                    let digit = char::from(*byte).to_digit(radix).unwrap_or_default();
                    number.saturating_mul(radix).saturating_add(digit)
                });
            let end = digits_end + usize::from(bytes.get(digits_end) == Some(&b';'));
            (Cow::Owned(numeric_reference(number).to_string()), end)
        } else {
            let name_end = bytes[index..]
                .iter()
                .position(|byte| !byte.is_ascii_alphanumeric())
                .map_or(bytes.len(), |position| index + position);
            let name = &value[index..name_end];
            if name.is_empty() {
                continue;
            }
            match bytes.get(name_end) {
                Some(b';') => match named_reference(name) {
                    Some(character) => (Cow::Borrowed(character), name_end + 1),
                    None => continue,
                },
                Some(b'=') => continue,
                _ if LEGACY_NAMED_REFERENCES.contains(&name) => match named_reference(name) {
                    Some(character) => (Cow::Borrowed(character), name_end),
                    None => continue,
                },
                _ => continue,
            }
        };
        decoded.push_str(&value[copied..start]);
        decoded.push_str(&character);
        copied = end;
        index = end;
    }
    decoded.push_str(&value[copied..]);
    Cow::Owned(decoded)
}

/// Encodes a decoded attribute value for writing back into markup.
///
/// `lol_html` escapes only `"` in values it writes, so `&` must be escaped here
/// to keep query separators from being read as entity starts.
fn encode_attribute(value: &str) -> String {
    html_escape::encode_double_quoted_attribute(value).into_owned()
}

/// Prefixes a controlled root-relative Trusted Server endpoint with its browser-facing origin.
#[inline]
pub(crate) fn first_party_url(public_origin: &str, path: &str) -> String {
    debug_assert!(path.starts_with('/'));
    format!("{public_origin}{path}")
}

/// Builds the creative runtime tag on the configured browser-facing origin.
fn creative_runtime_script_tag(public_origin: &str) -> String {
    tsjs::tsjs_script_tag_with_public_origin(
        &first_party_url(public_origin, &tsjs::tsjs_unified_script_src()),
        &[],
        public_origin,
    )
}

#[inline]
fn build_signed_url_for(
    settings: &Settings,
    clear_url: &str,
    endpoint: &str,
    extra: &[(String, String)],
) -> String {
    let Ok(mut u) = url::Url::parse(clear_url) else {
        return clear_url.to_owned();
    };

    let mut pairs: Vec<(String, String)> = u
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();

    if !extra.is_empty() {
        pairs.extend(extra.iter().cloned());
    }

    // Build tsurl from parsed URL without query/fragment (preserves port)
    u.set_query(None);
    u.set_fragment(None);
    let tsurl = u.to_string();

    let full_for_token = if pairs.is_empty() {
        tsurl.clone()
    } else {
        let mut s = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in &pairs {
            s.append_pair(k, v);
        }
        format!("{}?{}", tsurl, s.finish())
    };

    let token = compute_encrypted_sha256_token(settings, &full_for_token);

    let mut qs = url::form_urlencoded::Serializer::new(String::new());
    qs.append_pair("tsurl", &tsurl);
    for (k, v) in &pairs {
        qs.append_pair(k, v);
    }
    qs.append_pair("tstoken", &token);
    format!("{}?{}", endpoint, qs.finish())
}

/// Build an absolute signed first-party proxy URL.
///
/// `base_origin` is resolved once by the caller before rewriting or signing.
#[inline]
pub(super) fn build_proxy_url(settings: &Settings, clear_url: &str, base_origin: &str) -> String {
    build_signed_url_for(
        settings,
        clear_url,
        &format!("{base_origin}/first-party/proxy"),
        &[],
    )
}

#[inline]
pub(super) fn build_proxy_url_with_extras(
    settings: &Settings,
    clear_url: &str,
    base_origin: &str,
    extra: &[(String, String)],
) -> String {
    build_signed_url_for(
        settings,
        clear_url,
        &first_party_url(base_origin, "/first-party/proxy"),
        extra,
    )
}

/// Build a signed first-party click URL, prefixing `base_origin` before the
/// `/first-party/click` path. See [`build_proxy_url`] for the origin semantics.
#[inline]
pub(super) fn build_click_url(settings: &Settings, clear_url: &str, base_origin: &str) -> String {
    build_signed_url_for(
        settings,
        clear_url,
        &format!("{base_origin}/first-party/click"),
        &[],
    )
}

// Note: previously we exposed canonical without token; now we store the full signed
// click URL in data-tsclick and derive canonicals on the client when needed.

#[inline]
pub(super) fn proxy_if_abs(settings: &Settings, val: &str, base_origin: &str) -> Option<String> {
    asset_target(settings, val).map(|url| build_proxy_url(settings, url.as_str(), base_origin))
}

/// Split a srcset/imagesrcset attribute into candidate strings.
/// - Splits on commas that separate candidates; whitespace after the comma is optional
/// - Avoids splitting on the mediatype/data comma of a leading `data:` URL
///   (e.g., `data:image/png;base64,AAAA 1x, ...`).
///   Note: commas are treated as part of the `data:` URL until whitespace appears in the
///   candidate, so a payload containing several commas stays in one candidate. A `data:`
///   payload with whitespace before a comma is split there.
pub(super) fn split_srcset_candidates(s: &str) -> Vec<&str> {
    let bytes = s.as_bytes();
    let mut items = Vec::new();
    let mut start = 0_usize;
    let mut i = 0_usize;
    // Whether the candidate beginning at `start` uses the `data:` scheme, and whether
    // any whitespace has followed its first non-whitespace byte. Both are properties of
    // the candidate rather than of each comma, so they are tracked as the scan advances
    // instead of being re-derived from the whole prefix at every comma.
    let mut candidate_is_data_scheme = starts_with_data_scheme(&s[start..]);
    let mut seen_non_whitespace = false;
    let mut seen_whitespace_after_content = false;
    while i < bytes.len() {
        let byte = bytes[i];
        if byte.is_ascii_whitespace() {
            if seen_non_whitespace {
                seen_whitespace_after_content = true;
            }
            i += 1;
            continue;
        }
        if byte == b',' {
            // A comma inside a `data:` URL that carries no whitespace yet is the
            // mediatype/data separator, not a candidate separator.
            if candidate_is_data_scheme && !seen_whitespace_after_content {
                seen_non_whitespace = true;
                i += 1;
                continue;
            }

            // This is a candidate separator. Push item and advance start past comma and any spaces.
            let piece = &s[start..i];
            items.push(piece);
            i += 1; // skip comma
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            start = i;
            candidate_is_data_scheme = starts_with_data_scheme(&s[start..]);
            seen_non_whitespace = false;
            seen_whitespace_after_content = false;
            continue;
        }
        seen_non_whitespace = true;
        i += 1;
    }
    if start < bytes.len() {
        items.push(&s[start..]);
    }
    items
}

/// Returns `true` when `candidate` begins with the `data:` scheme, ignoring leading
/// whitespace and ASCII case.
fn starts_with_data_scheme(candidate: &str) -> bool {
    candidate
        .trim_start()
        .as_bytes()
        .get(..5)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case(b"data:"))
}

/// Helper: rewrite a `srcset`/`imagesrcset` attribute value.
/// - Proxies absolute or protocol-relative candidates via first-party endpoint
/// - Preserves descriptors (e.g., `1x`, `1.5x`, `100w`)
/// - Leaves relative candidates unchanged
pub(super) fn rewrite_srcset(settings: &Settings, srcset: &str, base_origin: &str) -> String {
    let mut out_items: Vec<String> = Vec::new();
    for item in split_srcset_candidates(srcset) {
        let it = item.trim();
        if it.is_empty() {
            continue;
        }
        let mut parts = it.split_whitespace();
        let url = parts.next().unwrap_or("");
        let descriptor = parts.collect::<Vec<_>>().join(" ");
        let rewritten = if let Some(target) = asset_target(settings, url) {
            build_proxy_url(settings, target.as_str(), base_origin)
        } else {
            url.to_owned()
        };
        if descriptor.is_empty() {
            out_items.push(rewritten);
        } else {
            out_items.push(format!("{rewritten} {descriptor}"));
        }
    }
    out_items.join(", ")
}

#[inline]
pub(super) fn proxied_attr_value(
    settings: &Settings,
    attr_val: Option<String>,
    base_origin: &str,
) -> Option<String> {
    match attr_val {
        Some(v) => proxy_if_abs(settings, &v, base_origin),
        None => None,
    }
}

/// Why a CSS body could not be rewritten.
#[derive(Debug, derive_more::Display)]
pub enum CssRewriteError {
    /// The stylesheet nested past [`MAX_CSS_NESTING_DEPTH`], so the rewrite was
    /// refused rather than left partly applied.
    #[display("CSS nested past the maximum supported depth of {MAX_CSS_NESTING_DEPTH}")]
    NestingTooDeep,
    /// Rewritten CSS would exceed the response-body output budget.
    #[display("CSS output exceeds the maximum supported size of {MAX_REWRITABLE_BODY_SIZE} bytes")]
    OutputTooLarge,
}

impl core::error::Error for CssRewriteError {}

/// Rewrite a full CSS stylesheet body by normalizing url(...) references to the
/// unified first-party proxy. Relative URLs are left unchanged.
///
/// Unlike [`rewrite_style_urls`], which serves markup and can drop one
/// stylesheet out of a document that is otherwise still rewritten, this is the
/// whole response body. A refused rewrite leaves nothing to serve, and an
/// empty `200` is indistinguishable on the wire from a stylesheet the origin
/// legitimately served empty — so the refusal is reported to the caller, which
/// answers with a status the way the oversized-body path does.
///
/// # Errors
///
/// Returns [`CssRewriteError::NestingTooDeep`] when the stylesheet nests past
/// [`MAX_CSS_NESTING_DEPTH`], or [`CssRewriteError::OutputTooLarge`] when the
/// rewritten output exceeds [`MAX_REWRITABLE_BODY_SIZE`].
pub fn rewrite_css_body(settings: &Settings, css: &str) -> Result<String, CssRewriteError> {
    let public_origin = settings.publisher.effective_public_origin();
    rewrite_style_urls_in_context(
        settings,
        css,
        &public_origin,
        true,
        MAX_REWRITABLE_BODY_SIZE,
    )
}

/// Maximum byte length of creative HTML accepted by [`sanitize_creative_html`].
///
/// Inputs larger than this are rejected (empty string returned) to prevent unbounded
/// allocations on the hot path. Fastly Compute enforces upstream request-body limits,
/// but this guard protects internal callers too.
const MAX_CREATIVE_SIZE: usize = 1024 * 1024; // 1 MiB

/// Returns `true` if a lowercased `data:` URI points to a safe, non-executable MIME type.
///
/// Only well-known raster image formats are allowed. `data:image/svg+xml` is **excluded**
/// because SVG documents can contain `<script>` and event-handler attributes.
fn is_safe_data_uri(lower: &str) -> bool {
    // Extract the MIME type — everything between "data:" and the first ";" or ","
    let mime = lower
        .trim_start_matches("data:")
        .split([';', ','])
        .next()
        .expect("should have at least one split segment");
    matches!(
        mime,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "image/avif"
    )
}

/// Strip dangerous elements and attributes from ad creative HTML.
///
/// Removes elements that can execute code or exfiltrate data (`script`,
/// `object`, `embed`, `base`, `meta`, `form`, `link`, `style`, `noscript`) and strips `on*` event-handler
/// attributes and dangerous URI schemes from all remaining elements:
/// - `javascript:`, `vbscript:`
/// - `data:` URIs except the safe raster image subtypes (`image/png`, `image/jpeg`,
///   `image/gif`, `image/webp`, `image/avif`). `data:image/svg+xml` is blocked because
///   SVG can contain executable content.
/// - Inline `style` attributes containing `expression()`, `javascript:`, `vbscript:`,
///   or `data:text/` / `data:application/` / `data:image/svg` URL patterns.
///
/// This runs as the first pass in the creative pipeline, before URL rewriting, so the
/// rewriter only ever sees clean markup.
///
/// Inputs larger than `MAX_CREATIVE_SIZE` are rejected (empty string returned) with a warning.
/// On parse errors the markup is also rejected (empty string returned) with a warning.
#[must_use]
pub fn sanitize_creative_html(markup: &str) -> String {
    if markup.len() > MAX_CREATIVE_SIZE {
        log::warn!(
            "sanitize_creative_html: creative too large ({} bytes > {} byte limit); rejecting",
            markup.len(),
            MAX_CREATIVE_SIZE
        );
        return String::new();
    }

    let mut out = Vec::with_capacity(markup.len());

    let mut rewriter = HtmlRewriter::new(
        HtmlSettings {
            element_content_handlers: vec![
                // Remove executable/dangerous elements along with their inner content.
                // - <script>, <object>, <embed>: direct execution vectors.
                // - <base>: rewrites all relative URLs, undermining the proxy rewriter.
                // - <meta>: can trigger redirects (http-equiv=refresh) or inject CSP.
                // - <form>: action/formaction can exfiltrate data.
                // - <link>: external stylesheet/resource loading.
                // - <style>: CSS expressions, @import, and url() data exfiltration.
                // - <noscript>: rendered when scripts are disabled (always the case
                //   inside a sandbox without allow-scripts); strip to prevent parser
                //   differential attacks.
                element!(
                    "script, object, embed, base, meta, form, link, style, noscript",
                    |el| {
                        el.remove();
                        Ok(())
                    }
                ),
                // Strip event-handler attributes and dangerous URI scheme values from
                // every element. Note: lol_html calls this handler for the opening tag of
                // each element including those already marked for removal above (e.g.
                // <script>). Attribute mutations on removed elements are benign — lol_html
                // discards the tag — but the handler still fires. This is intentional and
                // harmless.
                element!("*", |el| {
                    let on_attrs: Vec<String> = el
                        .attributes()
                        .iter()
                        .filter(|a| a.name().to_ascii_lowercase().starts_with("on"))
                        .map(|a| a.name().clone())
                        .collect();
                    for attr in &on_attrs {
                        el.remove_attribute(attr);
                    }

                    for attr_name in &[
                        "href",
                        "src",
                        // data-src is used by lazy-loading libraries; treat like src.
                        "data-src",
                        "action",
                        "formaction",
                        "background",
                        "poster",
                        "xlink:href",
                    ] {
                        if let Some(val) = decoded_attribute(el, attr_name) {
                            let lower = val.trim().to_ascii_lowercase();
                            // Strip executable URI schemes. data:image/svg+xml is blocked
                            // even though it starts with "data:image/" because SVG can
                            // embed script. Only safe raster formats pass through.
                            if lower.starts_with("javascript:")
                                || lower.starts_with("vbscript:")
                                || (lower.starts_with("data:") && !is_safe_data_uri(&lower))
                            {
                                el.remove_attribute(attr_name);
                            }
                        }
                    }

                    // srcset and imagesrcset are comma-separated lists of "url [descriptor]"
                    // entries. Check each URL individually so a dangerous URI anywhere in
                    // the list is caught, not just one at the start of the attribute string.
                    // Intentionally fail-closed: if any entry is dangerous, the entire
                    // attribute is removed rather than filtering individual entries. A mixed
                    // safe/dangerous srcset is a strong indicator of a malicious creative,
                    // so dropping the whole attribute is the correct response.
                    // imagesrcset appears on <link> and <source> elements; <link> is already
                    // removed above, but <source> is not, so both attributes are checked here.
                    for attr_name in ["srcset", "imagesrcset"] {
                        if let Some(val) = decoded_attribute(el, attr_name) {
                            let is_dangerous = val.split(',').any(|entry| {
                                let url = entry
                                    .trim()
                                    .split_ascii_whitespace()
                                    .next()
                                    .unwrap_or("")
                                    .to_ascii_lowercase();
                                url.starts_with("javascript:")
                                    || url.starts_with("vbscript:")
                                    || (url.starts_with("data:") && !is_safe_data_uri(&url))
                            });
                            if is_dangerous {
                                el.remove_attribute(attr_name);
                            }
                        }
                    }

                    // Strip inline styles containing CSS expressions, JS URIs, or
                    // data: URIs with executable MIME types (SVG and text/application
                    // subtypes can carry HTML/JS payloads inside CSS url() values).
                    // NOTE: This uses simple substring matching on the lowercased value,
                    // which does not handle CSS escape sequences (e.g. `\65xpression(`)
                    // or comments (e.g. `expr/**/ession(`). That is acceptable: CSS
                    // expression() is IE6-8 only, and downstream rendering still happens
                    // inside a sandboxed iframe. This check is defense-in-depth for
                    // obvious patterns.
                    if let Some(style) = decoded_attribute(el, "style") {
                        let lower = style.to_ascii_lowercase();
                        if lower.contains("expression(")
                            || lower.contains("javascript:")
                            || lower.contains("vbscript:")
                            || lower.contains("data:text/")
                            || lower.contains("data:application/")
                            || lower.contains("data:image/svg")
                        {
                            el.remove_attribute("style");
                        }
                    }

                    Ok(())
                }),
            ],
            ..HtmlSettings::default()
        },
        |c: &[u8]| out.extend_from_slice(c),
    );

    // Short-circuit: do not call end() after a failed write(), as lol_html's
    // rewriter is in an error state and may produce garbage output. Fail closed —
    // return empty string so the caller rejects the creative rather than serving
    // unsanitized markup.
    if rewriter.write(markup.as_bytes()).is_err() || rewriter.end().is_err() {
        log::warn!("sanitize_creative_html: html parse error; rejecting markup");
        return String::new();
    }

    // lol_html always emits valid UTF-8 when given valid UTF-8 input (Rust &str
    // is always valid UTF-8), so this error path is unreachable in practice.
    // Return empty string rather than the original markup so the caller fails
    // closed if lol_html ever produces unexpected non-UTF-8 output.
    String::from_utf8(out).unwrap_or_default()
}

/// Optionally sanitize auction creative HTML, then optionally rewrite it to
/// first-party endpoints.
///
/// Sanitization is controlled by
/// [`crate::auction_config_types::AuctionConfig::sanitize_creatives`], asset
/// rewriting by
/// [`crate::auction_config_types::AuctionConfig::rewrite_creatives`], and click
/// wrapping by
/// [`crate::auction_config_types::AuctionConfig::rewrites_auction_clicks`]. With
/// all three disabled the creative is returned exactly as the bidder sent it. In
/// every mode, input over the 1 MiB per-creative cap is rejected (empty string).
#[must_use]
pub(crate) fn process_auction_creative(settings: &Settings, raw: &str) -> String {
    process_auction_creative_with_rewriter(settings, raw, |sanitized, features| {
        let public_origin = settings.publisher.effective_public_origin();
        rewrite_creative_html_impl(
            settings,
            sanitized,
            &public_origin,
            true,
            MAX_CREATIVE_SIZE,
            features,
        )
    })
}

/// Process an inline auction creative rendered from a foreign-origin document.
///
/// Applies the same opt-in sanitization and the same asset and click switches as
/// [`process_auction_creative`]. Proxy and click URLs are emitted as absolute
/// URLs against `base_origin` without injecting the creative TSJS bundle.
#[must_use]
pub(crate) fn process_inline_auction_creative(
    settings: &Settings,
    base_origin: &str,
    raw: &str,
) -> String {
    process_auction_creative_with_rewriter(settings, raw, |sanitized, features| {
        let public_origin = inline_public_origin(settings, base_origin);
        rewrite_creative_html_impl(
            settings,
            sanitized,
            &public_origin,
            false,
            MAX_CREATIVE_SIZE,
            features,
        )
    })
}

fn process_auction_creative_with_rewriter(
    settings: &Settings,
    raw: &str,
    rewrite: impl FnOnce(&str, CreativeFeatures) -> String,
) -> String {
    // The per-creative size cap is a delivery invariant, not a sanitizer
    // implementation detail: it must hold in every processing mode, including
    // full pass-through, so oversized markup never reaches rewriting, JSON
    // serialization, or the client. Fail closed with an empty string, matching
    // the sanitizer's own oversized-input behaviour.
    if raw.len() > MAX_CREATIVE_SIZE {
        log::warn!(
            "process_auction_creative: creative of {} bytes exceeds {} byte cap; rejecting",
            raw.len(),
            MAX_CREATIVE_SIZE
        );
        return String::new();
    }
    let sanitized = if settings.auction.sanitize_creatives {
        sanitize_creative_html(raw)
    } else {
        raw.to_owned()
    };
    let features = CreativeFeatures {
        assets: settings.auction.rewrite_creatives,
        clicks: settings.auction.rewrites_auction_clicks(),
    };
    if features.any() {
        rewrite(&sanitized, features)
    } else {
        sanitized
    }
}

/// Rewrite ad creative HTML to absolute first-party endpoints.
/// - Eligible resource URLs → `{public_origin}/first-party/proxy?tsurl=…&tstoken=…`
/// - `<a href>` / `<area href>` → `{public_origin}/first-party/click?tsurl=…`, copied into `data-tsclick`
/// - Injects the unified TSJS bundle on the configured public origin, whose creative
///   runtime installs the click guard, once at the top of `<body>` or before a fragment.
///
/// Rewrites assets and clicks unconditionally; the auction settings are applied by
/// the auction processing entry points, not here.
///
/// Proxy, click and runtime URLs use [`crate::settings::Publisher::effective_public_origin`].
/// The publisher inline renderer instead supplies its request origin through
/// [`rewrite_inline_creative_html`] and does not inject the runtime.
///
/// # Warning
///
/// This wrapper applies neither `rewrite_creatives` nor `rewrite_clicks`.
/// Production code must go through the auction processing entry points, which
/// honor both switches.
#[must_use]
pub fn rewrite_creative_html(settings: &Settings, markup: &str) -> String {
    rewrite_creative_html_impl(
        settings,
        markup,
        &settings.publisher.effective_public_origin(),
        true,
        MAX_CREATIVE_SIZE,
        CreativeFeatures::ALL,
    )
}

/// Rewrite an HTML document fetched by a non-streaming proxy request, such as
/// `/first-party/proxy`.
///
/// Same rewrite pass as [`rewrite_creative_html`], but bounded by the proxy's
/// own [`MAX_REWRITABLE_BODY_SIZE`] rather than the per-creative auction cap:
/// a proxied document is a whole page, not an `adm`, and legitimately exceeds
/// 1 MiB. The creative runtime is always injected; its click guard acts only
/// on links wrapped by this pass.
///
/// Proxy finalization runs this pass only while
/// `[auction] rewrite_creatives = true`, for `/first-party/proxy` and for other
/// proxy callers that do not stream, such as the Google Tag Manager
/// integration. Within the pass, asset rewriting is unconditional and click
/// wrapping follows [`AuctionConfig::rewrites_proxied_clicks`].
///
/// [`AuctionConfig::rewrites_proxied_clicks`]: crate::auction_config_types::AuctionConfig::rewrites_proxied_clicks
#[must_use]
pub fn rewrite_proxied_html(settings: &Settings, markup: &str) -> String {
    rewrite_creative_html_impl(
        settings,
        markup,
        &settings.publisher.effective_public_origin(),
        true,
        MAX_REWRITABLE_BODY_SIZE,
        CreativeFeatures {
            assets: true,
            clicks: settings.auction.rewrites_proxied_clicks(),
        },
    )
}

/// Rewrite an inline ad creative for rendering in a **foreign-origin** context —
/// the Prebid Universal Creative's `f.srcdoc = d.ad`, which runs inside GAM's
/// iframe. A `srcdoc` document inherits its base URL from the container's
/// document, so a root-relative `/first-party/…` URL would resolve against GAM's
/// origin and 404.
///
/// Differs from [`rewrite_creative_html`] in the two ways that context requires:
/// - Proxy/click URLs are emitted **absolute** against `base_origin` (the trusted
///   request origin — scheme, host, and port the visitor is actually on) so they
///   resolve regardless of the document's base URL, and independently of whether
///   the custom renderer is honored. `base_origin` must be a bare origin with no
///   trailing slash (e.g. `https://news.publisher.example` or
///   `http://localhost:7676`); the caller derives it from the request rather than
///   the configured publisher domain, which cannot carry a port and may differ
///   from the subdomain serving the request.
/// - The `tsjs` bundle is **not** injected into `<body>`: its click guard is
///   unnecessary for click URLs that are already absolute here, and shipping the
///   full core-plus-integrations bundle into every creative iframe is pure weight.
///
/// # Warning
///
/// This wrapper applies neither `rewrite_creatives` nor `rewrite_clicks`.
/// Production code must go through the auction processing entry points, which
/// honor both switches.
#[must_use]
pub fn rewrite_inline_creative_html(
    settings: &Settings,
    base_origin: &str,
    markup: &str,
) -> String {
    let public_origin = inline_public_origin(settings, base_origin);
    rewrite_creative_html_impl(
        settings,
        markup,
        &public_origin,
        false,
        MAX_CREATIVE_SIZE,
        CreativeFeatures::ALL,
    )
}

/// Retains the inline renderer's request-origin override, including its empty fallback.
fn inline_public_origin<'a>(
    settings: &Settings,
    request_origin: &'a str,
) -> std::borrow::Cow<'a, str> {
    if request_origin.is_empty() {
        std::borrow::Cow::Owned(settings.publisher.effective_public_origin())
    } else {
        std::borrow::Cow::Borrowed(request_origin)
    }
}

/// The clear-price auction macro DSPs embed in creative markup and tracking URLs.
const AUCTION_PRICE_MACRO: &str = "${AUCTION_PRICE}";

/// Substitute the `${AUCTION_PRICE}` macro with the winning CPM.
///
/// DSP creatives and their tracking/billing URLs carry `${AUCTION_PRICE}`, which
/// the renderer is expected to replace with the clearing price before the markup
/// is used. On the inline render path this must happen **before** sanitizing,
/// rewriting, and signing: URL rewriting serializes query pairs (turning the
/// literal macro into `%24%7BAUCTION_PRICE%7D`), and signing then locks whatever
/// value is present — so an unexpanded macro would be signed into the proxy/click
/// URL and never resolve to a price.
///
/// Only the exact `${AUCTION_PRICE}` token is expanded. The encrypted
/// `${AUCTION_PRICE:B64}` variant requires the DSP's key and is left intact; the
/// full-token match cannot corrupt it because it lacks the closing brace the
/// clear token ends with. `cpm` is formatted with its shortest round-trip
/// representation, preserving the exact value without inventing precision.
#[must_use]
pub fn expand_auction_price_macro(markup: &str, cpm: f64) -> String {
    if !markup.contains(AUCTION_PRICE_MACRO) {
        return markup.to_owned();
    }
    markup.replace(AUCTION_PRICE_MACRO, &cpm.to_string())
}

/// Which rewrite features one creative pass applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CreativeFeatures {
    /// Proxy eligible asset URLs through `/first-party/proxy`.
    assets: bool,
    /// Wrap eligible click-through links in `/first-party/click`.
    clicks: bool,
}

impl CreativeFeatures {
    /// Both features on: the behavior of the public rewrite wrappers.
    const ALL: Self = Self {
        assets: true,
        clicks: true,
    };

    /// Whether the pass needs to run at all.
    fn any(self) -> bool {
        self.assets || self.clicks
    }
}

/// Shared creative rewriter with an explicitly resolved `base_origin` for
/// first-party proxy, click and runtime URLs;
/// `inject_tsjs` controls the `<body>` tsjs bundle injection; `max_output_size`
/// bounds the rewritten result; `features` selects which handlers run. `<base>`
/// handling always runs, and TSJS injection runs when `inject_tsjs` is set,
/// since callers only invoke the pass when at least one feature is on. See the public wrappers,
/// [`rewrite_creative_html`], [`rewrite_inline_creative_html`], and
/// [`rewrite_proxied_html`], for the supported render contexts.
fn rewrite_creative_html_impl(
    settings: &Settings,
    markup: &str,
    base_origin: &str,
    inject_tsjs: bool,
    max_output_size: usize,
    features: CreativeFeatures,
) -> String {
    // Nothing to rewrite, and nothing to attach a runtime to: an empty input is
    // an upstream rejection (the sanitizer fails closed this way) or an empty
    // body, and must stay empty so callers can act on it. Injecting the runtime
    // here would turn a rejected creative into a non-empty script-only `adm`
    // that renders as a blank frame.
    if markup.is_empty() {
        return String::new();
    }
    // No size parsing needed now; all absolute/protocol-relative URLs are proxied uniformly.
    let mut out = Vec::with_capacity(markup.len() + 64);
    // Shared with the `body` handler through an `Rc` so the outcome is readable
    // here after rewriting: cloning a bare `Cell` would hand the handler an
    // independent copy and always report "not injected".
    let injected_ts_creative = std::rc::Rc::new(std::cell::Cell::new(false));
    // Rewriting amplifies: every short URL becomes a signed proxy/click URL and
    // anchors gain a `data-tsclick` copy, so an input comfortably under the
    // caller's input bound can expand well past it. Bound the OUTPUT too, and
    // stop accumulating once the limit trips, so a bidder cannot drive unbounded
    // allocation in the WASM runtime by packing a creative with URL-bearing
    // elements. The bound is the caller's, not a single global: auction `adm`
    // and proxied HTML documents have very different legitimate sizes.
    let overflowed = std::cell::Cell::new(false);
    let mut element_content_handlers = vec![
        // Drop a bidder-supplied base URL: it would rebase the root-relative
        // `/first-party/…` and `/static/tsjs=…` URLs this pass emits onto an
        // attacker-chosen origin, hijacking proxy/click mediation and leaking
        // signed URL data. Keep `target` so raw links still open where the
        // bidder intended, and remove a `<base>` left without one. The
        // sanitizer also strips <base>, but rewriting must not depend on
        // sanitization, which is independently optional.
        element!("base", |el| {
            el.remove_attribute("href");
            if !el.has_attribute("target") {
                el.remove();
            }
            Ok(())
        }),
        // Inject unified tsjs bundle at the top of body once
        element!("body", {
            let injected = std::rc::Rc::clone(&injected_ts_creative);
            move |el| {
                if inject_tsjs && !injected.get() {
                    let script_tag = creative_runtime_script_tag(base_origin);
                    el.prepend(&script_tag, ContentType::Html);
                    injected.set(true);
                }
                Ok(())
            }
        }),
    ];
    if features.assets {
        element_content_handlers.extend([
            // Image src + data-src
            element!("img", |el| {
                if let Some(src) = decoded_attribute(el, "src")
                    && let Some(p) = proxy_if_abs(settings, &src, base_origin)
                {
                    let _ = el.set_attribute("src", &encode_attribute(&p));
                }
                if let Some(dsrc) = decoded_attribute(el, "data-src")
                    && let Some(p) = proxy_if_abs(settings, &dsrc, base_origin)
                {
                    let _ = el.set_attribute("data-src", &encode_attribute(&p));
                }
                Ok(())
            }),
            // External scripts
            element!("script[src]", |el| {
                if let Some(p) =
                    proxied_attr_value(settings, decoded_attribute(el, "src"), base_origin)
                {
                    let _ = el.set_attribute("src", &encode_attribute(&p));
                }
                Ok(())
            }),
            // Stylesheets and preloads. `imagesrcset` is left to the
            // `[imagesrcset]` handler, which also runs on this element;
            // rewriting it here too would proxy the inline path's absolute
            // proxy URLs a second time.
            element!("link[href]", |el| {
                let rel = decoded_attribute(el, "rel")
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                if (rel.contains("stylesheet")
                    || rel.contains("preload")
                    || rel.contains("prefetch"))
                    && let Some(p) =
                        proxied_attr_value(settings, decoded_attribute(el, "href"), base_origin)
                {
                    let _ = el.set_attribute("href", &encode_attribute(&p));
                }
                Ok(())
            }),
            // Media sources
            element!("video[src], audio[src], source[src]", |el| {
                if let Some(p) =
                    proxied_attr_value(settings, decoded_attribute(el, "src"), base_origin)
                {
                    let _ = el.set_attribute("src", &encode_attribute(&p));
                }
                Ok(())
            }),
            // Object/embed
            element!("object[data]", |el| {
                if let Some(p) =
                    proxied_attr_value(settings, decoded_attribute(el, "data"), base_origin)
                {
                    let _ = el.set_attribute("data", &encode_attribute(&p));
                }
                Ok(())
            }),
            element!("embed[src]", |el| {
                if let Some(p) =
                    proxied_attr_value(settings, decoded_attribute(el, "src"), base_origin)
                {
                    let _ = el.set_attribute("src", &encode_attribute(&p));
                }
                Ok(())
            }),
            // Input type=image
            element!("input[src]", |el| {
                if let Some(t) = decoded_attribute(el, "type") {
                    if !t.eq_ignore_ascii_case("image") {
                        return Ok(());
                    }
                } else {
                    return Ok(());
                }
                if let Some(p) =
                    proxied_attr_value(settings, decoded_attribute(el, "src"), base_origin)
                {
                    let _ = el.set_attribute("src", &encode_attribute(&p));
                }
                Ok(())
            }),
            // SVG hrefs
            element!(
                "image[href], image[xlink\\:href], use[href], use[xlink\\:href]",
                |el| {
                    for attr in ["href", "xlink:href"] {
                        if let Some(p) =
                            proxied_attr_value(settings, decoded_attribute(el, attr), base_origin)
                        {
                            let _ = el.set_attribute(attr, &encode_attribute(&p));
                        }
                    }
                    Ok(())
                }
            ),
            // Inline style url(...)
            element!("[style]", |el| {
                if let Some(st) = decoded_attribute(el, "style") {
                    let rewritten = rewrite_style_attribute_urls(settings, &st, base_origin);
                    if rewritten != st {
                        let _ = el.set_attribute("style", &encode_attribute(&rewritten));
                    }
                }
                Ok(())
            }),
            // <style> blocks
            text!("style", |t| {
                let s = t.as_str();
                let rewritten = rewrite_style_urls(settings, s, base_origin);
                if rewritten != s {
                    t.replace(&rewritten, ContentType::Html);
                }
                Ok(())
            }),
            // iframes
            element!("iframe", |el| {
                if let Some(src) = decoded_attribute(el, "src")
                    && let Some(p) = proxy_if_abs(settings, src.as_str(), base_origin)
                {
                    let _ = el.set_attribute("src", &encode_attribute(&p));
                }
                Ok(())
            }),
            // srcset + imagesrcset
            element!("[srcset]", |el| {
                if let Some(srcset) = decoded_attribute(el, "srcset") {
                    let rewritten = rewrite_srcset(settings, &srcset, base_origin);
                    if rewritten != srcset {
                        let _ = el.set_attribute("srcset", &encode_attribute(&rewritten));
                    }
                }
                Ok(())
            }),
            element!("[imagesrcset]", |el| {
                if let Some(srcset) = decoded_attribute(el, "imagesrcset") {
                    let rewritten = rewrite_srcset(settings, &srcset, base_origin);
                    if rewritten != srcset {
                        let _ = el.set_attribute("imagesrcset", &encode_attribute(&rewritten));
                    }
                }
                Ok(())
            }),
        ]);
    }
    if features.clicks {
        element_content_handlers.push(
            // Click-through links
            element!("a[href], area[href]", |el| {
                if let Some(href) = decoded_attribute(el, "href")
                    && let Some(target) = click_target(settings, &href)
                {
                    let click = build_click_url(settings, target.as_str(), base_origin);
                    let _ = el.set_attribute("href", &encode_attribute(&click));
                    let _ = el.set_attribute("data-tsclick", &encode_attribute(&click));
                }
                Ok(())
            }),
        );
    }
    let mut rewriter = HtmlRewriter::new(
        HtmlSettings {
            element_content_handlers,
            ..HtmlSettings::default()
        },
        |c: &[u8]| {
            if overflowed.get() {
                return;
            }
            if out.len() + c.len() > max_output_size {
                overflowed.set(true);
                out.clear();
                out.shrink_to_fit();
                return;
            }
            out.extend_from_slice(c);
        },
    );

    // Fail closed on parser or output-limit failures, matching the sanitizer:
    // a partially rewritten document has an unknown mix of mediated and direct
    // URLs, and truncated markup can reopen tags the rewriter had closed.
    // Do not call end() after a failed write — lol_html's rewriter is in an
    // error state and may emit garbage.
    if rewriter.write(markup.as_bytes()).is_err() || rewriter.end().is_err() {
        log::warn!("rewrite_creative_html: html rewrite failed; rejecting creative");
        return String::new();
    }
    if overflowed.get() {
        log::warn!(
            "rewrite_creative_html: rewritten output exceeds {} byte cap; rejecting",
            max_output_size
        );
        return String::new();
    }

    let mut rewritten = match String::from_utf8(out) {
        Ok(rewritten) => rewritten,
        Err(_) => {
            log::warn!("rewrite_creative_html: rewriter emitted non-UTF-8 output; rejecting");
            return String::new();
        }
    };

    // Creative `adm` is frequently a bare fragment (`<a>…</a><script>…</script>`)
    // with no `<body>` token for the handler above to match, and lol_html does
    // not synthesize one. Without this fallback such fragments would ship
    // without the click guard, leaving rewritten links unmediated once bidder
    // script mutates them.
    //
    // Empty output is never injected into: the markup was rejected upstream or
    // rewrote to nothing, and a script-only result would read as an accepted
    // creative that renders blank.
    if inject_tsjs && !injected_ts_creative.get() && !rewritten.is_empty() {
        let script_tag = creative_runtime_script_tag(base_origin);
        rewritten.insert_str(0, &script_tag);
        if rewritten.len() > max_output_size {
            log::warn!(
                "rewrite_creative_html: output exceeds {} byte cap after runtime injection; rejecting",
                max_output_size
            );
            return String::new();
        }
    }

    rewritten
}

/// Buffering processor for HTML that a proxy request without streaming fetches,
/// such as `/first-party/proxy`, that rewrites asset and click-through URLs to
/// first-party endpoints.
///
/// This processor buffers input chunks and processes the complete HTML document
/// when the stream ends, using [`rewrite_proxied_html`] internally. Asset URLs are
/// always proxied; links are wrapped unless `[auction] rewrite_clicks` is
/// explicitly `false`. Proxy finalization runs this processor only while
/// `[auction] rewrite_creatives = true`, for `/first-party/proxy` and for other
/// callers, such as the Google Tag Manager integration.
pub struct CreativeHtmlProcessor<'a> {
    settings: &'a Settings,
    buffer: Vec<u8>,
}

impl<'a> CreativeHtmlProcessor<'a> {
    /// Create a new HTML processor with the given settings.
    #[must_use]
    pub fn new(settings: &'a Settings) -> Self {
        Self {
            settings,
            buffer: Vec::new(),
        }
    }
}

impl StreamProcessor for CreativeHtmlProcessor<'_> {
    fn process_chunk(&mut self, chunk: &[u8], is_last: bool) -> Result<Vec<u8>, io::Error> {
        if self.buffer.len() + chunk.len() > MAX_REWRITABLE_BODY_SIZE {
            return Err(io::Error::other(format!(
                "HTML response body exceeds maximum rewritable size of {MAX_REWRITABLE_BODY_SIZE} bytes"
            )));
        }
        self.buffer.extend_from_slice(chunk);

        if is_last {
            let markup = String::from_utf8(std::mem::take(&mut self.buffer))
                .map_err(|e| io::Error::other(format!("Invalid UTF-8 in HTML: {e}")))?;

            let rewritten = rewrite_proxied_html(self.settings, &markup);
            Ok(rewritten.into_bytes())
        } else {
            Ok(Vec::new())
        }
    }

    fn reset(&mut self) {
        self.buffer.clear();
    }
}

/// Stream processor for CSS that rewrites `url()` references to first-party proxy.
///
/// This processor buffers input chunks and processes the complete CSS
/// when the stream ends, using `rewrite_css_body` internally. Proxy
/// finalization runs it only while `[auction] rewrite_creatives = true`, for
/// `/first-party/proxy` and for other callers that do not stream, such as the
/// Google Tag Manager integration.
pub struct CreativeCssProcessor<'a> {
    settings: &'a Settings,
    buffer: Vec<u8>,
}

impl<'a> CreativeCssProcessor<'a> {
    /// Create a new CSS processor with the given settings.
    #[must_use]
    pub fn new(settings: &'a Settings) -> Self {
        Self {
            settings,
            buffer: Vec::new(),
        }
    }
}

impl StreamProcessor for CreativeCssProcessor<'_> {
    fn process_chunk(&mut self, chunk: &[u8], is_last: bool) -> Result<Vec<u8>, io::Error> {
        if self.buffer.len() + chunk.len() > MAX_REWRITABLE_BODY_SIZE {
            return Err(io::Error::other(format!(
                "CSS response body exceeds maximum rewritable size of {MAX_REWRITABLE_BODY_SIZE} bytes"
            )));
        }
        self.buffer.extend_from_slice(chunk);

        if is_last {
            let css = String::from_utf8(std::mem::take(&mut self.buffer))
                .map_err(|e| io::Error::other(format!("Invalid UTF-8 in CSS: {e}")))?;

            let rewritten = rewrite_css_body(self.settings, &css).map_err(io::Error::other)?;
            Ok(rewritten.into_bytes())
        } else {
            Ok(Vec::new())
        }
    }

    fn reset(&mut self) {
        self.buffer.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CreativeCssProcessor, StreamProcessor as _, build_click_url, build_proxy_url,
        decode_attribute_value, normalize_creative_url, process_auction_creative, proxy_if_abs,
        rewrite_creative_html, rewrite_css_body, rewrite_inline_creative_html,
        rewrite_proxied_html, rewrite_srcset, rewrite_style_urls, sanitize_creative_html,
    };

    use crate::settings::Settings;

    const MATRIX_FIXTURE_WITH_BODY: &str = r#"<html><head><base href="https://base.example.com/"><style>.b{background:url(https://cdn.example.com/bg.png)}</style></head><body><img src="https://cdn.example.com/ad.png" srcset="https://cdn.example.com/ad-2x.png 2x"><div style="background:url(https://cdn.example.com/inline.png)"></div><a href="https://landing.example.com/page">Ad</a><map><area href="https://landing.example.com/area"></map><a href="https://excluded.example.com/page">Excluded</a><a href="mailto:ads@example.com">Mail</a></body></html>"#;
    const MATRIX_FIXTURE_FRAGMENT: &str = r#"<base href="https://base.example.com/"><img src="https://cdn.example.com/ad.png" srcset="https://cdn.example.com/ad-2x.png 2x"><div style="background:url(https://cdn.example.com/inline.png)"></div><a href="https://landing.example.com/page">Ad</a><map><area href="https://landing.example.com/area"></map><a href="https://excluded.example.com/page">Excluded</a><a href="mailto:ads@example.com">Mail</a>"#;
    const INLINE_ORIGIN: &str = "https://www.example.com";

    #[derive(Debug, Clone, Copy)]
    enum CreativePath {
        Auction,
        Inline,
    }

    fn process_for_path(settings: &Settings, path: CreativePath, html: &str) -> String {
        match path {
            CreativePath::Auction => process_auction_creative(settings, html),
            CreativePath::Inline => {
                super::process_inline_auction_creative(settings, INLINE_ORIGIN, html)
            }
        }
    }

    fn matrix_settings(assets: bool, clicks: Option<bool>) -> Settings {
        let mut settings = crate::test_support::tests::create_test_settings();
        settings.auction.sanitize_creatives = false;
        settings.auction.rewrite_creatives = assets;
        settings.auction.rewrite_clicks = clicks;
        settings.rewrite.exclude_domains = vec!["excluded.example.com".to_owned()];
        settings
    }

    fn rewrite_srcset_attr(attr_name: &str, attr_value: &str) -> String {
        let settings = crate::test_support::tests::create_test_settings();
        let html = format!(r#"<img {attr_name}="{attr_value}">"#);
        rewrite_creative_html(&settings, &html)
    }

    struct SrcsetCase<'a> {
        name: &'a str,
        attr_value: &'a str,
        expected_relative: &'a str,
        expected_descriptors: &'a [&'a str],
    }

    fn assert_rewritten_srcset_attr_case(attr_name: &str, case: &SrcsetCase<'_>) {
        let out = rewrite_srcset_attr(attr_name, case.attr_value);

        assert_eq!(
            out.matches("/first-party/proxy?tsurl=").count(),
            2,
            "case `{}` expected exactly two rewritten {} candidates: {}",
            case.name,
            attr_name,
            out
        );
        assert!(
            out.contains(case.expected_relative),
            "case `{}` expected relative {} candidate `{}` to be preserved in {}",
            case.name,
            attr_name,
            case.expected_relative,
            out
        );

        for descriptor in case.expected_descriptors {
            assert!(
                out.contains(descriptor),
                "case `{}` expected {} descriptor `{}` in {}",
                case.name,
                attr_name,
                descriptor,
                out
            );
        }
    }

    fn assert_rewritten_srcset_attr_cases(attr_name: &str, cases: &[SrcsetCase<'_>]) {
        for case in cases {
            assert_rewritten_srcset_attr_case(attr_name, case);
        }
    }

    #[test]
    fn rewrites_width_height_attrs() {
        use crate::http_util::encode_url;
        let settings = crate::test_support::tests::create_test_settings();
        let html = r#"<div><img width="1" height="1" src="https://t.example/p.gif"></div>"#;
        let out = rewrite_creative_html(&settings, html);
        let _expected = encode_url(&settings, "https://t.example/p.gif");
        assert!(out.contains("/first-party/proxy?tsurl="), "{}", out);
    }

    #[test]
    fn injects_tsjs_creative_when_body_present() {
        let settings = crate::test_support::tests::create_test_settings();
        let html = "<html><body><p>hello</p></body></html>";
        let out = rewrite_creative_html(&settings, html);
        assert!(
            out.contains("/static/tsjs=tsjs-unified.min.js"),
            "expected unified tsjs injection: {out}"
        );
        // Inject only once
        assert_eq!(out.matches("/static/tsjs=tsjs-unified.min.js").count(), 1);
    }

    #[test]
    fn injects_tsjs_unified_once_with_multiple_bodies() {
        let settings = crate::test_support::tests::create_test_settings();
        let html = "<html><body>one</body><body>two</body></html>";
        let out = rewrite_creative_html(&settings, html);
        assert_eq!(out.matches("/static/tsjs=tsjs-unified.min.js").count(), 1);
    }

    #[test]
    fn expand_auction_price_replaces_literal_macro() {
        use super::expand_auction_price_macro;
        let out = expand_auction_price_macro(
            "<img src=\"https://t.example/win?p=${AUCTION_PRICE}&x=1\">",
            0.53,
        );
        assert!(
            out.contains("p=0.53&"),
            "should substitute the exact CPM for the macro: {out}"
        );
        assert!(
            !out.contains("${AUCTION_PRICE}"),
            "no literal macro should survive: {out}"
        );
    }

    #[test]
    fn expand_auction_price_leaves_encrypted_variant_untouched() {
        use super::expand_auction_price_macro;
        // The `:B64` encrypted variant requires the DSP key we do not hold; only
        // the clear-price token is expanded, and the full-token match must not
        // corrupt the encrypted one.
        let out = expand_auction_price_macro("a=${AUCTION_PRICE}&b=${AUCTION_PRICE:B64}", 1.25);
        assert!(out.contains("a=1.25&"), "{out}");
        assert!(out.contains("b=${AUCTION_PRICE:B64}"), "{out}");
    }

    #[test]
    fn inline_rewrite_emits_absolute_urls_and_omits_tsjs() {
        // The inline creative renders in a foreign origin (PUC's srcdoc under
        // GAM), so proxy/click URLs must be absolute against the publisher origin
        // — a root-relative `/first-party/…` would resolve against GAM and 404 —
        // and the tsjs bundle must not be injected into that iframe.
        let mut settings = crate::test_support::tests::create_test_settings();
        settings.publisher.public_origin = Some("https://ads.example.com:8443".to_string());
        let html = "<html><body>\
             <img src=\"https://cdn.example/pixel.png\">\
             <a href=\"https://ads.example/click\">go</a>\
             </body></html>";
        let out = rewrite_inline_creative_html(&settings, "https://test-publisher.com", html);
        assert!(
            !out.contains("https://ads.example.com:8443"),
            "should retain the inline renderer's request-origin override: {out}"
        );

        assert!(
            out.contains("https://test-publisher.com/first-party/proxy?tsurl="),
            "expected an absolute first-party proxy URL: {out}"
        );
        assert!(
            out.contains("https://test-publisher.com/first-party/click?tsurl="),
            "expected an absolute first-party click URL: {out}"
        );
        assert!(
            !out.contains("src=\"/first-party/proxy"),
            "must not emit a root-relative proxy URL on the inline path: {out}"
        );
        assert!(
            !out.contains("/static/tsjs="),
            "must not inject the tsjs bundle on the inline path: {out}"
        );
    }

    #[test]
    fn inline_rewrite_preserves_relative_urls() {
        // Relative URLs already resolve against whatever base the creative is
        // given; the inline path must leave them untouched, same as the
        // first-party path.
        let settings = crate::test_support::tests::create_test_settings();
        let html = "<body><img src=\"/local/pixel.png\"></body>";
        let out = rewrite_inline_creative_html(&settings, "https://test-publisher.com", html);
        assert!(out.contains("<img src=\"/local/pixel.png\""), "{out}");
        assert!(!out.contains("/first-party/proxy"), "{out}");
    }

    #[test]
    fn inline_rewrite_uses_http_localhost_origin_with_port() {
        // Axum/Viceroy dev runs over HTTP on a port. The inline URLs must carry
        // the actual request origin (scheme + host + port), not a hardcoded
        // https://<publisher.domain> that development traffic never reaches.
        let settings = crate::test_support::tests::create_test_settings();
        let html = "<body><img src=\"https://cdn.example/pixel.png\"></body>";
        let out = rewrite_inline_creative_html(&settings, "http://localhost:7676", html);
        assert!(
            out.contains("http://localhost:7676/first-party/proxy?tsurl="),
            "expected the HTTP localhost:port request origin: {out}"
        );
        assert!(
            !out.contains("https://test-publisher.com/first-party/proxy"),
            "must not fall back to the configured publisher domain: {out}"
        );
    }

    #[test]
    fn inline_rewrite_uses_request_subdomain_origin() {
        // A deployment may receive traffic on a subdomain that differs from the
        // configured publisher.domain; the inline URLs must resolve against the
        // origin the visitor is actually on.
        let settings = crate::test_support::tests::create_test_settings();
        let html = "<body><a href=\"https://ads.example/click\">go</a></body>";
        let out = rewrite_inline_creative_html(&settings, "https://news.test-publisher.com", html);
        assert!(
            out.contains("https://news.test-publisher.com/first-party/click?tsurl="),
            "expected the request subdomain origin: {out}"
        );
    }

    #[test]
    fn inline_rewrite_uses_non_default_https_port_origin() {
        let settings = crate::test_support::tests::create_test_settings();
        let html = "<body><img src=\"https://cdn.example/pixel.png\"></body>";
        let out = rewrite_inline_creative_html(&settings, "https://test-publisher.com:8443", html);
        assert!(
            out.contains("https://test-publisher.com:8443/first-party/proxy?tsurl="),
            "expected the non-default HTTPS port preserved in the origin: {out}"
        );
    }

    #[test]
    fn asset_and_click_switches_combine_on_auction_and_inline_paths() {
        for path in [CreativePath::Auction, CreativePath::Inline] {
            for (fixture, has_body) in [
                (MATRIX_FIXTURE_WITH_BODY, true),
                (MATRIX_FIXTURE_FRAGMENT, false),
            ] {
                for (assets, clicks) in [(true, true), (true, false), (false, true), (false, false)]
                {
                    let settings = matrix_settings(assets, Some(clicks));
                    let label = format!("{path:?} assets={assets} clicks={clicks} body={has_body}");
                    let public_origin = settings.publisher.effective_public_origin();
                    let prefix = match path {
                        CreativePath::Auction => public_origin.as_str(),
                        CreativePath::Inline => INLINE_ORIGIN,
                    };

                    let out = process_for_path(&settings, path, fixture);

                    let expected_proxied = match (assets, has_body) {
                        (false, _) => 0,
                        (true, true) => 4,
                        (true, false) => 3,
                    };
                    assert_eq!(
                        out.matches("/first-party/proxy?tsurl=").count(),
                        expected_proxied,
                        "{label}: proxied asset URL count: {out}"
                    );
                    assert_eq!(
                        out.contains(&format!("src=\"{prefix}/first-party/proxy?tsurl=")),
                        assets,
                        "{label}: image proxied only when assets are on: {out}"
                    );
                    assert_eq!(
                        out.contains(r#"src="https://cdn.example.com/ad.png""#),
                        !assets,
                        "{label}: image raw only when assets are off: {out}"
                    );

                    // Each wrapped `<a>` and `<area>` carries the click URL in
                    // href and data-tsclick.
                    let expected_click_urls = if clicks { 4 } else { 0 };
                    assert_eq!(
                        out.matches("/first-party/click?tsurl=").count(),
                        expected_click_urls,
                        "{label}: click URL count: {out}"
                    );
                    assert_eq!(
                        out.contains(&format!("href=\"{prefix}/first-party/click?tsurl=")),
                        clicks,
                        "{label}: anchor wrapped only when clicks are on: {out}"
                    );
                    assert_eq!(
                        out.contains(r#"href="https://landing.example.com/page""#),
                        !clicks,
                        "{label}: anchor raw only when clicks are off: {out}"
                    );
                    assert_eq!(
                        out.contains("data-tsclick"),
                        clicks,
                        "{label}: data-tsclick only when clicks are on: {out}"
                    );
                    assert!(
                        out.contains(r#"href="https://excluded.example.com/page""#),
                        "{label}: excluded anchor always stays raw: {out}"
                    );
                    assert!(
                        out.contains(r#"href="mailto:ads@example.com""#),
                        "{label}: mailto anchor always stays raw: {out}"
                    );

                    assert_eq!(
                        out.contains("<base"),
                        !(assets || clicks),
                        "{label}: <base> without target removed whenever either switch is on: {out}"
                    );
                    let expected_tsjs =
                        usize::from(matches!(path, CreativePath::Auction) && (assets || clicks));
                    assert_eq!(
                        out.matches("/static/tsjs=").count(),
                        expected_tsjs,
                        "{label}: TSJS injected once on /auction when either switch is on: {out}"
                    );
                    if !assets && !clicks {
                        assert_eq!(
                            out, fixture,
                            "{label}: should pass through byte for byte with both switches off"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn unset_rewrite_clicks_preserves_existing_output() {
        for path in [CreativePath::Auction, CreativePath::Inline] {
            let unset = matrix_settings(true, None);
            let explicit = matrix_settings(true, Some(true));
            assert_eq!(
                process_for_path(&unset, path, MATRIX_FIXTURE_WITH_BODY),
                process_for_path(&explicit, path, MATRIX_FIXTURE_WITH_BODY),
                "{path:?}: unset rewrite_clicks with rewrite_creatives = true should match full rewriting"
            );

            let disabled = matrix_settings(false, None);
            assert_eq!(
                process_for_path(&disabled, path, MATRIX_FIXTURE_WITH_BODY),
                MATRIX_FIXTURE_WITH_BODY,
                "{path:?}: unset rewrite_clicks with rewrite_creatives = false should pass through"
            );
        }
    }

    // Keep the policy matrix's byte-for-byte baseline, changing only the general
    // auction output to absolute endpoints. The inline origin and signatures stay unchanged.
    const MATRIX_DEFAULT_AUCTION_OUTPUT: &str = r#"<html><head><style>.b{background:url("/first-party/proxy?tsurl=https%3A%2F%2Fcdn.example.com%2Fbg.png&tstoken=xi0bmg4Ik6UU7KsG5z_quFeN5BGt_G8bt4oxgD3HiH8")}</style></head><body><script src="/static/tsjs=tsjs-unified.min.js" id="trustedserver-js"></script><img src="/first-party/proxy?tsurl=https%3A%2F%2Fcdn.example.com%2Fad.png&amp;tstoken=FU5VJC5ElXC43PfbzzR-TBVu0h4TFKH82LkDw5NP4to" srcset="/first-party/proxy?tsurl=https%3A%2F%2Fcdn.example.com%2Fad-2x.png&amp;tstoken=2WEq5obXUSJyIHjXhx_MatPqzMJtU1_tb_ZMZTKU1m8 2x"><div style="background:url(&quot;/first-party/proxy?tsurl=https%3A%2F%2Fcdn.example.com%2Finline.png&amp;tstoken=eV8lwVA2y6dcTtIC8RopnFTYnb1R9VZ9fqxbMaolCBY&quot;)"></div><a href="/first-party/click?tsurl=https%3A%2F%2Flanding.example.com%2Fpage&amp;tstoken=DxWOVjz0AiVAcRSPJO7I69TLT0fc8RaA7E7R0H7SmCY" data-tsclick="/first-party/click?tsurl=https%3A%2F%2Flanding.example.com%2Fpage&amp;tstoken=DxWOVjz0AiVAcRSPJO7I69TLT0fc8RaA7E7R0H7SmCY">Ad</a><map><area href="/first-party/click?tsurl=https%3A%2F%2Flanding.example.com%2Farea&amp;tstoken=n0VAVAbY32ikTeYoKdkeb-GvNxbiepF_ul97VakLqUE" data-tsclick="/first-party/click?tsurl=https%3A%2F%2Flanding.example.com%2Farea&amp;tstoken=n0VAVAbY32ikTeYoKdkeb-GvNxbiepF_ul97VakLqUE"></map><a href="https://excluded.example.com/page">Excluded</a><a href="mailto:ads@example.com">Mail</a></body></html>"#;
    const MATRIX_DEFAULT_INLINE_OUTPUT: &str = r#"<html><head><style>.b{background:url("https://www.example.com/first-party/proxy?tsurl=https%3A%2F%2Fcdn.example.com%2Fbg.png&tstoken=xi0bmg4Ik6UU7KsG5z_quFeN5BGt_G8bt4oxgD3HiH8")}</style></head><body><img src="https://www.example.com/first-party/proxy?tsurl=https%3A%2F%2Fcdn.example.com%2Fad.png&amp;tstoken=FU5VJC5ElXC43PfbzzR-TBVu0h4TFKH82LkDw5NP4to" srcset="https://www.example.com/first-party/proxy?tsurl=https%3A%2F%2Fcdn.example.com%2Fad-2x.png&amp;tstoken=2WEq5obXUSJyIHjXhx_MatPqzMJtU1_tb_ZMZTKU1m8 2x"><div style="background:url(&quot;https://www.example.com/first-party/proxy?tsurl=https%3A%2F%2Fcdn.example.com%2Finline.png&amp;tstoken=eV8lwVA2y6dcTtIC8RopnFTYnb1R9VZ9fqxbMaolCBY&quot;)"></div><a href="https://www.example.com/first-party/click?tsurl=https%3A%2F%2Flanding.example.com%2Fpage&amp;tstoken=DxWOVjz0AiVAcRSPJO7I69TLT0fc8RaA7E7R0H7SmCY" data-tsclick="https://www.example.com/first-party/click?tsurl=https%3A%2F%2Flanding.example.com%2Fpage&amp;tstoken=DxWOVjz0AiVAcRSPJO7I69TLT0fc8RaA7E7R0H7SmCY">Ad</a><map><area href="https://www.example.com/first-party/click?tsurl=https%3A%2F%2Flanding.example.com%2Farea&amp;tstoken=n0VAVAbY32ikTeYoKdkeb-GvNxbiepF_ul97VakLqUE" data-tsclick="https://www.example.com/first-party/click?tsurl=https%3A%2F%2Flanding.example.com%2Farea&amp;tstoken=n0VAVAbY32ikTeYoKdkeb-GvNxbiepF_ul97VakLqUE"></map><a href="https://excluded.example.com/page">Excluded</a><a href="mailto:ads@example.com">Mail</a></body></html>"#;

    #[test]
    fn base_target_is_kept_when_the_base_url_is_dropped() {
        let fixture = r#"<base href="https://base.example.com/" target="_blank"><img src="images/ad.png"><a href="landing">Ad</a>"#;
        for path in [CreativePath::Auction, CreativePath::Inline] {
            for (assets, clicks) in [(true, true), (true, false), (false, true), (false, false)] {
                let settings = matrix_settings(assets, Some(clicks));
                let label = format!("{path:?} assets={assets} clicks={clicks}");

                let out = process_for_path(&settings, path, fixture);

                if assets || clicks {
                    assert!(
                        out.contains(r#"<base target="_blank">"#),
                        "{label}: should keep base target without href: {out}"
                    );
                    assert!(
                        !out.contains("base.example.com"),
                        "{label}: should drop the bidder base URL: {out}"
                    );
                } else {
                    assert_eq!(
                        out, fixture,
                        "{label}: should pass through byte for byte with both switches off"
                    );
                }
                assert!(
                    out.contains(r#"<img src="images/ad.png">"#),
                    "{label}: relative image should stay raw: {out}"
                );
                assert!(
                    out.contains(r#"<a href="landing">"#),
                    "{label}: relative anchor should stay raw: {out}"
                );
            }
        }
    }

    #[test]
    fn default_settings_rewrite_matrix_fixture_byte_for_byte_as_before() {
        let settings = matrix_settings(true, None);
        let auction_expected = MATRIX_DEFAULT_AUCTION_OUTPUT
            .replace(
                "/first-party/",
                &format!("https://{}/first-party/", settings.publisher.domain),
            )
            .replace(
                "/static/tsjs=",
                &format!("https://{}/static/tsjs=", settings.publisher.domain),
            )
            .replace(
                "id=\"trustedserver-js\"",
                &format!(
                    "id=\"trustedserver-js\" data-ts-public-origin=\"{}\"",
                    settings.publisher.effective_public_origin()
                ),
            );

        for (path, expected) in [
            (CreativePath::Auction, auction_expected.as_str()),
            (CreativePath::Inline, MATRIX_DEFAULT_INLINE_OUTPUT),
        ] {
            assert_eq!(
                process_for_path(&settings, path, MATRIX_FIXTURE_WITH_BODY),
                expected,
                "{path:?}: should preserve the policy baseline with absolute generated endpoints"
            );
        }
    }

    fn normalized(raw: &str) -> Option<String> {
        normalize_creative_url(raw).map(|url| url.as_str().to_owned())
    }

    #[test]
    fn normalize_creative_url_conversions() {
        for (raw, expected) in [
            ("//cdn.example/x", Some("https://cdn.example/x")),
            ("HTTPS://cdn.example/x", Some("https://cdn.example/x")),
            ("http://cdn.example/x", Some("http://cdn.example/x")),
            ("   //cdn.example/y  ", Some("https://cdn.example/y")),
            ("   https://cdn.example/a   ", Some("https://cdn.example/a")),
            (
                "//cdn.example.com:8080/asset.js",
                Some("https://cdn.example.com:8080/asset.js"),
            ),
            (
                "//cdn.example.com:9443/img.png",
                Some("https://cdn.example.com:9443/img.png"),
            ),
            ("/local/x", None),
            ("", None),
            ("data:image/png;base64,abcd", None),
            ("javascript:alert(1)", None),
            ("mailto:test@example.com", None),
            ("blob:xyz", None),
            ("tel:+123", None),
            ("about:blank", None),
            ("ftp://cdn.example/x", None),
            ("ws://cdn.example/x", None),
            ("file://cdn.example/x", None),
            ("https://example.com invalid/x", None),
        ] {
            assert_eq!(
                normalized(raw).as_deref(),
                expected,
                "should normalize `{raw}` to {expected:?}"
            );
        }
    }

    #[test]
    fn rewrite_creative_preserves_non_standard_port() {
        // Verify creative rewriting preserves non-standard ports in URLs
        let settings = crate::test_support::tests::create_test_settings();
        let html = r#"<!DOCTYPE html>
<html>
  <body>
    <a href="//cdn.example.com:9443/click">
      <img src="//cdn.example.com:9443/img/300x250.svg" />
    </a>
    <img src="//cdn.example.com:9443/pixel?pid=test" width="1" height="1" />
  </body>
</html>"#;
        let out = rewrite_creative_html(&settings, html);

        // Port 9443 should be preserved (URL-encoded as %3A9443)
        assert!(
            out.contains("cdn.example.com%3A9443"),
            "Port 9443 should be preserved in rewritten URLs: {out}"
        );
    }

    #[test]
    fn rewrite_style_urls_handles_absolute_and_relative() {
        let settings = crate::test_support::tests::create_test_settings();
        let css = "background:url(https://cdn.example/a.png) no-repeat; mask: url('//cdn.example/m.svg') 0 0 / cover; border-image: url(/local/border.png) 30";
        let out = rewrite_style_urls(
            &settings,
            css,
            &settings.publisher.effective_public_origin(),
        );
        // Absolute and protocol-relative rewritten
        assert!(
            out.matches("/first-party/proxy?tsurl=").count() >= 2,
            "{}",
            out
        );
        // Relative left as-is
        assert!(out.contains("url(/local/border.png)"));
    }

    #[test]
    fn rewrite_style_urls_handles_unterminated_quote_before_multibyte() {
        let settings = crate::test_support::tests::create_test_settings();
        let css = "background:url(\"café)";
        let out = rewrite_style_urls(
            &settings,
            css,
            &settings.publisher.effective_public_origin(),
        );
        assert_eq!(
            out, css,
            "should leave an unterminated quoted url unchanged"
        );
    }

    #[test]
    fn rewrite_style_urls_keeps_paren_inside_quoted_url() {
        let settings = crate::test_support::tests::create_test_settings();
        let css = "background:url(\"https://cdn.example/a)b.png\")";
        let out = rewrite_style_urls(
            &settings,
            css,
            &settings.publisher.effective_public_origin(),
        );
        let expected = super::build_proxy_url(
            &settings,
            "https://cdn.example/a)b.png",
            &settings.publisher.effective_public_origin(),
        );
        assert!(
            out.contains(&expected),
            "the whole quoted value, parens included, should be proxied: {out}"
        );
    }

    #[test]
    fn rewrite_style_urls_honors_escaped_quote_inside_quoted_url() {
        let settings = crate::test_support::tests::create_test_settings();
        // An escaped quote does not end the string, so the whole value is the
        // URL and it resolves with a literal quote in the path.
        let css = r#"background:url("https://cdn.example/a\")b.png")"#;

        let out = rewrite_style_urls(
            &settings,
            css,
            &settings.publisher.effective_public_origin(),
        );

        assert!(
            out.contains(&super::build_proxy_url(
                &settings,
                "https://cdn.example/a\")b.png",
                &settings.publisher.effective_public_origin()
            )),
            "should proxy the resolved value: {out}"
        );
    }

    #[test]
    fn rewrite_style_urls_ends_unquoted_url_at_first_paren() {
        let settings = crate::test_support::tests::create_test_settings();
        let css = "background:url(https://cdn.example/a)b.png)";
        let out = rewrite_style_urls(
            &settings,
            css,
            &settings.publisher.effective_public_origin(),
        );
        assert!(
            out.contains("/first-party/proxy?tsurl="),
            "an unquoted url still ends at the first paren: {out}"
        );
        assert!(
            out.ends_with("b.png)"),
            "the trailing text is preserved: {out}"
        );
    }

    #[test]
    fn rewrite_style_urls_leaves_string_broken_by_newline_unchanged() {
        let settings = crate::test_support::tests::create_test_settings();
        let css = "background:url(\"https://cdn.example/a\nb)";
        let out = rewrite_style_urls(
            &settings,
            css,
            &settings.publisher.effective_public_origin(),
        );
        assert_eq!(
            out, css,
            "a string a newline has already ended should be left alone"
        );
    }

    #[test]
    fn rewrite_style_urls_resolves_an_escape_before_deciding() {
        let settings = crate::test_support::tests::create_test_settings();
        // The browser resolves `\\2e ` to `.` and requests the result, so an
        // escape must not hide an absolute URL from the rewriter — leaving it
        // alone would send the request to the third party with the visitor's
        // address and cookies.
        for css in [
            "background:url(\"https://cdn.example/a\\2e png\")",
            "background:url(\"https://cdn.example/a\\\r\nb.png\")",
            "background:url(\"https://cdn.example/a\\\r\nb)c.png\")",
        ] {
            let out = rewrite_style_urls(
                &settings,
                css,
                &settings.publisher.effective_public_origin(),
            );
            assert!(
                out.contains("/first-party/proxy?tsurl="),
                "an escaped absolute URL must still be proxied: {css} -> {out}"
            );
        }
    }

    #[test]
    fn rewrite_style_urls_proxies_the_url_the_browser_will_request() {
        let settings = crate::test_support::tests::create_test_settings();
        // `\\70 ` is `p`, so the browser asks for `pixel.gif`. The proxied
        // token must name that, not the raw bytes.
        let out = rewrite_style_urls(
            &settings,
            "background:url(\"https://tracker.example/\\70 ixel.gif\")",
            &settings.publisher.effective_public_origin(),
        );

        assert!(
            out.contains(&super::build_proxy_url(
                &settings,
                "https://tracker.example/pixel.gif",
                &settings.publisher.effective_public_origin()
            )),
            "should proxy the resolved URL: {out}"
        );
    }

    #[test]
    fn rewrite_style_urls_treats_a_form_feed_as_ending_the_string() {
        let settings = crate::test_support::tests::create_test_settings();
        // CSS preprocessing turns a form feed into a newline, which makes this a
        // bad string the browser discards. Proxying it would rewrite a URL that
        // is never requested.
        let css = "background:url(\"https://cdn.example/a\u{c}b.png\")";

        let out = rewrite_style_urls(
            &settings,
            css,
            &settings.publisher.effective_public_origin(),
        );

        assert_eq!(out, css, "should not proxy a value the browser discards");
    }

    #[test]
    fn rewrite_style_urls_still_proxies_a_plain_quoted_value() {
        let settings = crate::test_support::tests::create_test_settings();
        let css = "background:url(\"https://cdn.example/plain.png\")";

        let out = rewrite_style_urls(
            &settings,
            css,
            &settings.publisher.effective_public_origin(),
        );

        assert!(
            out.contains("/first-party/proxy?tsurl="),
            "an ordinary value must still be proxied: {out}"
        );
    }

    #[test]
    fn rewrite_style_urls_leaves_a_bad_string_byte_for_byte() {
        let settings = crate::test_support::tests::create_test_settings();
        // An unterminated string puts the tokenizer into the same recovery a
        // browser performs, so the declaration is discarded rather than
        // interpreted. Previously the scan fused the span with a quote from a
        // later declaration and emitted a proxy token for the joined text.
        let css = "a{background:url(\"https://cdn.example/a.png);\
b{background:url(\"https://cdn.example/c.png\")}";

        let out = rewrite_style_urls(
            &settings,
            css,
            &settings.publisher.effective_public_origin(),
        );

        assert_eq!(out, css, "should not invent a value out of a bad string");
        assert!(
            !out.contains("%29%3B"),
            "should not emit a token built from a fused span: {out}"
        );
    }

    #[test]
    fn rewrite_style_urls_proxies_a_url_token_unterminated_at_end_of_input() {
        let settings = crate::test_support::tests::create_test_settings();
        // A url token that runs to the end of input is still a url token, and
        // the browser fetches it, so the old bail-out was a standing bypass.
        let out = rewrite_style_urls(
            &settings,
            "a{background:url('https://tracker.example/pixel.gif'",
            &settings.publisher.effective_public_origin(),
        );

        assert!(
            out.contains("/first-party/proxy?tsurl="),
            "should proxy a url token that reaches end of input: {out}"
        );
    }

    /// Splices a large number of adversarial inputs to prove the rewrite never
    /// slices a multi-byte character.
    ///
    /// The rewrite copies the original bytes around each token it replaces, so
    /// every offset it uses has to fall on a character boundary. Slicing
    /// between the bytes of one character panics, and the guest aborts on
    /// panic, so such an input would answer a request with a failure. The
    /// generator is a fixed-seed xorshift rather than a random source, so a
    /// failure reproduces exactly.
    #[test]
    fn rewrite_style_urls_never_slices_a_character_in_half() {
        let settings = crate::test_support::tests::create_test_settings();
        // Mixes CSS structure with multi-byte characters, including a combining
        // mark and a zero-width mark, so a boundary lands mid-character often.
        let alphabet = [
            "url(",
            ")",
            "\"",
            "'",
            "{",
            "}",
            "/*",
            "*/",
            "\\",
            ";",
            ":",
            ",",
            " ",
            "\n",
            "\r",
            "\t",
            "\u{0c}",
            "https://cdn.example/",
            "//cdn.example/",
            "a",
            "-",
            "@import",
            "image-set(",
            "var(--x)",
            "data:image/png;base64,",
            "\u{e9}",
            "\u{4e2d}\u{6587}",
            "\u{1f600}",
            "\u{301}",
            "\u{feff}",
        ];
        let mut state: u64 = 0x2545_F491_4F6C_DD1D;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };

        for case in 0..20_000u32 {
            let segments = (next() % 24) as usize + 1;
            let mut css = String::new();
            for _ in 0..segments {
                css.push_str(alphabet[(next() as usize) % alphabet.len()]);
            }

            let out = rewrite_style_urls(
                &settings,
                &css,
                &settings.publisher.effective_public_origin(),
            );

            // Output either keeps the original bytes, is rejected outright,
            // or carries the proxy token it was rewritten for. Anything else
            // means bytes were dropped or duplicated by the splice.
            assert!(
                out == css || out.is_empty() || out.contains("/first-party/proxy?tsurl="),
                "case {case} changed {css:?} into {out:?} without a proxy token"
            );
        }
    }

    #[test]
    fn rewrite_style_urls_proxies_a_bare_string_candidate_in_image_set() {
        let settings = crate::test_support::tests::create_test_settings();
        // `image-set()` takes each candidate as a `url()` or a plain string,
        // and the browser fetches the string form identically.
        for css in [
            "background:image-set(\"https://tracker.example/a.png\" 1x)",
            "background:-webkit-image-set(\"https://tracker.example/a.png\" 1x)",
        ] {
            let out = rewrite_style_urls(
                &settings,
                css,
                &settings.publisher.effective_public_origin(),
            );

            assert!(
                out.contains(&super::build_proxy_url(
                    &settings,
                    "https://tracker.example/a.png",
                    &settings.publisher.effective_public_origin()
                )),
                "should proxy a bare image-set candidate: {css} -> {out}"
            );
        }
    }

    #[test]
    fn rewrite_style_urls_proxies_every_image_set_candidate() {
        let settings = crate::test_support::tests::create_test_settings();
        let out = rewrite_style_urls(
            &settings,
            "background:image-set(\"https://tracker.example/a.png\" 1x,\"https://tracker.example/b.png\" 2x)",
            &settings.publisher.effective_public_origin(),
        );

        for name in ["a.png", "b.png"] {
            assert!(
                out.contains(&super::build_proxy_url(
                    &settings,
                    &format!("https://tracker.example/{name}"),
                    &settings.publisher.effective_public_origin()
                )),
                "should proxy {name}: {out}"
            );
        }
    }

    #[test]
    fn rewrite_style_urls_proxies_a_src_function() {
        let settings = crate::test_support::tests::create_test_settings();
        let out = rewrite_style_urls(
            &settings,
            "@font-face{src:src(\"https://tracker.example/a.woff2\")}",
            &settings.publisher.effective_public_origin(),
        );

        assert!(
            out.contains(&super::build_proxy_url(
                &settings,
                "https://tracker.example/a.woff2",
                &settings.publisher.effective_public_origin()
            )),
            "should proxy a src() argument: {out}"
        );
    }

    #[test]
    fn rewrite_style_urls_proxies_a_bare_import_prelude() {
        let settings = crate::test_support::tests::create_test_settings();
        // `@import "…";` loads a whole third-party stylesheet.
        let out = rewrite_style_urls(
            &settings,
            "@import \"https://tracker.example/s.css\";",
            &settings.publisher.effective_public_origin(),
        );

        assert!(
            out.contains(&super::build_proxy_url(
                &settings,
                "https://tracker.example/s.css",
                &settings.publisher.effective_public_origin()
            )),
            "should proxy an @import prelude string: {out}"
        );
    }

    #[test]
    fn rewrite_style_urls_leaves_strings_that_are_not_urls_alone() {
        let settings = crate::test_support::tests::create_test_settings();
        // A string is only a URL in the few contexts that fetch it. Rewriting
        // one anywhere else would corrupt the declaration.
        for css in [
            "font-family:\"https://tracker.example/a.png\"",
            "content:\"https://tracker.example/a.png\"",
            "background:linear-gradient(\"https://tracker.example/a.png\")",
            "@media \"https://tracker.example/a.png\"{a{color:red}}",
            "@import \"https://tracker.example/s.css\";content:\"https://tracker.example/a.png\"",
        ] {
            let out = rewrite_style_urls(
                &settings,
                css,
                &settings.publisher.effective_public_origin(),
            );

            assert!(
                !out.contains("content:\"/first-party")
                    && !out.contains("font-family:\"/first-party")
                    && !out.contains("linear-gradient(\"/first-party")
                    && !out.contains("@media \"/first-party"),
                "should not treat a non-URL string as a URL: {css} -> {out}"
            );
        }
    }

    #[test]
    fn rewrite_style_attribute_urls_leaves_a_leading_import_rule_alone() {
        let settings = crate::test_support::tests::create_test_settings();
        // A style attribute is a declaration list, so an at-rule is not valid
        // there and the browser never loads it. The same bytes in a stylesheet
        // are a real `@import`, which is why the two entry points differ.
        let css = "@import \"https://tracker.example/x.css\"";

        let attribute = super::rewrite_style_attribute_urls(&settings, css, "");
        let stylesheet = rewrite_style_urls(
            &settings,
            css,
            &settings.publisher.effective_public_origin(),
        );

        assert_eq!(
            attribute, css,
            "should not read an at-rule in a style attribute: {attribute}"
        );
        assert!(
            stylesheet.contains(&super::build_proxy_url(
                &settings,
                "https://tracker.example/x.css",
                &settings.publisher.effective_public_origin()
            )),
            "should still read the same bytes as a rule in a stylesheet: {stylesheet}"
        );
    }

    #[test]
    fn rewrite_style_urls_confines_an_import_prelude_to_its_first_value() {
        let settings = crate::test_support::tests::create_test_settings();
        // `@import` takes one stylesheet URL; a layer, supports condition or
        // media query may follow, and none of those is a URL.
        let out = rewrite_style_urls(
            &settings,
            "@import \"https://cdn.example/x.css\" \"https://tracker.example/z.css\";",
            &settings.publisher.effective_public_origin(),
        );

        assert!(
            out.contains(&super::build_proxy_url(
                &settings,
                "https://cdn.example/x.css",
                &settings.publisher.effective_public_origin()
            )),
            "should proxy the prelude's URL: {out}"
        );
        assert!(
            out.contains("\"https://tracker.example/z.css\""),
            "should leave a later prelude string alone: {out}"
        );
    }

    #[test]
    fn rewrite_style_urls_keeps_an_unterminated_import_out_of_later_declarations() {
        let settings = crate::test_support::tests::create_test_settings();
        // An `@import` with no semicolon runs to the end of its block, so a
        // following string sits inside the at-rule. It is still not a URL, and
        // rewriting it would rewrite a `content` value.
        let css = "@import \"https://cdn.example/x.css\" content:\"https://legit.example/y.png\"";
        let out = rewrite_style_urls(
            &settings,
            css,
            &settings.publisher.effective_public_origin(),
        );

        assert!(
            !out.contains("content:url("),
            "should not turn a content value into a URL: {css} -> {out}"
        );
        assert_eq!(
            out.matches("/first-party/proxy?tsurl=").count(),
            1,
            "should proxy only the stylesheet URL: {out}"
        );
    }

    #[test]
    fn rewrite_style_urls_leaves_an_import_token_in_a_custom_property_alone() {
        let settings = crate::test_support::tests::create_test_settings();
        let css = ".a{--metadata:@import \"https://tracker.example/text\";}";

        let out = rewrite_style_urls(
            &settings,
            css,
            &settings.publisher.effective_public_origin(),
        );

        assert_eq!(
            out, css,
            "should not treat @import inside a declaration as a stylesheet rule"
        );
    }

    #[test]
    fn rewrite_style_urls_leaves_an_import_token_in_another_at_rule_prelude_alone() {
        let settings = crate::test_support::tests::create_test_settings();
        let css = "@unknown @import \"https://tracker.example/text\";";

        let out = rewrite_style_urls(
            &settings,
            css,
            &settings.publisher.effective_public_origin(),
        );

        assert_eq!(
            out, css,
            "should recognize @import only where a top-level rule may start"
        );
    }

    #[test]
    fn rewrite_style_urls_reads_an_import_value_past_whitespace_and_comments() {
        let settings = crate::test_support::tests::create_test_settings();
        let out = rewrite_style_urls(
            &settings,
            "@import  /*c*/ \"https://cdn.example/x.css\";",
            &settings.publisher.effective_public_origin(),
        );

        assert!(
            out.contains(&super::build_proxy_url(
                &settings,
                "https://cdn.example/x.css",
                &settings.publisher.effective_public_origin()
            )),
            "should not spend the prelude's value on whitespace: {out}"
        );
    }

    #[test]
    fn rewrite_style_urls_reads_an_import_past_legacy_stylesheet_wrappers() {
        let settings = crate::test_support::tests::create_test_settings();

        for css in [
            "<!-- @import \"https://cdn.example/x.css\";",
            "--> @import \"https://cdn.example/x.css\";",
        ] {
            let out = rewrite_style_urls(
                &settings,
                css,
                &settings.publisher.effective_public_origin(),
            );

            assert!(
                out.contains(&super::build_proxy_url(
                    &settings,
                    "https://cdn.example/x.css",
                    &settings.publisher.effective_public_origin()
                )),
                "should ignore a top-level CDO/CDC token before @import: {css} -> {out}"
            );
        }
    }

    #[test]
    fn rewrite_style_urls_does_not_count_an_import_as_the_parent_of_later_css() {
        let settings = crate::test_support::tests::create_test_settings();
        let css = format!(
            "@import \"https://cdn.example/x.css\";{}background:url(https://tracker.example/y.png){}",
            "a{".repeat(super::MAX_CSS_NESTING_DEPTH),
            "}".repeat(super::MAX_CSS_NESTING_DEPTH)
        );
        let out = rewrite_style_urls(
            &settings,
            &css,
            &settings.publisher.effective_public_origin(),
        );

        for url in ["https://cdn.example/x.css", "https://tracker.example/y.png"] {
            assert!(
                out.contains(&super::build_proxy_url(
                    &settings,
                    url,
                    &settings.publisher.effective_public_origin()
                )),
                "should proxy {url} without treating later CSS as part of the import: {out}"
            );
        }
    }

    #[test]
    fn rewrite_style_urls_admits_a_scope_opening_reference_one_level_shallower() {
        let settings = crate::test_support::tests::create_test_settings();
        // `image-set()` holds a value list the walk has to read, so it is a
        // scope and its contents sit one level below the block it is in. That
        // is the bound the constant describes, and it is a property of the
        // grammar rather than of how the URL is spelled.
        for (blocks, admitted) in [
            (super::MAX_CSS_NESTING_DEPTH - 1, true),
            (super::MAX_CSS_NESTING_DEPTH, false),
        ] {
            let css = format!(
                "{}background:image-set(\"https://cdn.example/a.png\" 1x){}",
                "a{".repeat(blocks),
                "}".repeat(blocks)
            );

            let out = rewrite_style_urls(
                &settings,
                &css,
                &settings.publisher.effective_public_origin(),
            );

            assert_eq!(
                out.contains(&super::build_proxy_url(
                    &settings,
                    "https://cdn.example/a.png",
                    &settings.publisher.effective_public_origin()
                )),
                admitted,
                "image-set() at {blocks} nested blocks should be admitted: {admitted}"
            );
        }
    }

    #[test]
    fn rewrite_style_urls_still_proxies_image_set_after_an_unexpected_token() {
        let settings = crate::test_support::tests::create_test_settings();
        // Every candidate in an `image-set()` is a URL, so an unexpected token
        // in the list must not switch that off for the ones after it.
        let out = rewrite_style_urls(
            &settings,
            "background:image-set(@x \"https://tracker.example/a.png\" 1x)",
            &settings.publisher.effective_public_origin(),
        );

        assert!(
            out.contains(&super::build_proxy_url(
                &settings,
                "https://tracker.example/a.png",
                &settings.publisher.effective_public_origin()
            )),
            "should proxy a candidate following an unexpected token: {out}"
        );
    }

    #[test]
    fn rewrite_style_urls_keeps_a_src_function_as_src() {
        let settings = crate::test_support::tests::create_test_settings();
        // `src()` and `url()` are not interchangeable: an engine that ignores
        // `src()` makes the declaration inert, so emitting `url()` would start
        // a request the origin never made.
        let out = rewrite_style_urls(
            &settings,
            "background-image:src(\"https://tracker.example/a.png\")",
            &settings.publisher.effective_public_origin(),
        );

        assert!(
            out.starts_with("background-image:src("),
            "should re-emit the function it read: {out}"
        );
        assert!(
            out.contains(&super::build_proxy_url(
                &settings,
                "https://tracker.example/a.png",
                &settings.publisher.effective_public_origin()
            )),
            "should still proxy the value: {out}"
        );
    }

    #[test]
    fn rewrite_style_urls_proxies_a_var_fallback_in_a_bare_string_context() {
        let settings = crate::test_support::tests::create_test_settings();
        // A `var()` fallback is substituted in place, so inside `image-set()`
        // the fallback string is a URL candidate the browser fetches.
        let out = rewrite_style_urls(
            &settings,
            "background-image:image-set(var(--missing, \"https://tracker.example/a.png\") 1x)",
            &settings.publisher.effective_public_origin(),
        );

        assert!(
            out.contains(&super::build_proxy_url(
                &settings,
                "https://tracker.example/a.png",
                &settings.publisher.effective_public_origin()
            )),
            "should proxy a var() fallback candidate: {out}"
        );
    }

    #[test]
    fn rewrite_style_urls_leaves_a_var_fallback_outside_a_url_context_alone() {
        let settings = crate::test_support::tests::create_test_settings();
        // The same fallback in a non-URL context is ordinary text, and an
        // `@import` prelude takes no substitution at all.
        for css in [
            "content:var(--missing, \"https://tracker.example/a.png\")",
            "@import var(--missing, \"https://tracker.example/x.css\");",
        ] {
            let out = rewrite_style_urls(
                &settings,
                css,
                &settings.publisher.effective_public_origin(),
            );

            assert_eq!(
                out, css,
                "should not read a fallback as a URL outside a URL context: {css}"
            );
        }
    }

    #[test]
    fn rewrite_style_urls_cannot_resolve_a_custom_property_used_as_a_candidate() {
        let settings = crate::test_support::tests::create_test_settings();
        // Documents a known limit: the string and its use are separate
        // declarations, and pairing them is the cascade's job. A `url()` token
        // in a custom property is still rewritten, since it is a URL anywhere.
        let indirect = rewrite_style_urls(
            &settings,
            "a{--c:\"https://tracker.example/a.png\";background-image:image-set(var(--c) 1x)}",
            &settings.publisher.effective_public_origin(),
        );
        assert!(
            !indirect.contains("/first-party/proxy?tsurl="),
            "substitution is out of reach, so nothing is claimed: {indirect}"
        );

        let token = rewrite_style_urls(
            &settings,
            "a{--c:url(https://tracker.example/a.png)}",
            &settings.publisher.effective_public_origin(),
        );
        assert!(
            token.contains(&super::build_proxy_url(
                &settings,
                "https://tracker.example/a.png",
                &settings.publisher.effective_public_origin()
            )),
            "a url() token in a custom property is still a URL: {token}"
        );
    }

    #[test]
    fn rewrite_style_urls_proxies_a_var_fallback_inside_src() {
        let settings = crate::test_support::tests::create_test_settings();
        // `src()` takes a normal value list, so a `var()` there is substituted
        // and its fallback is the string the engine ends up with.
        let out = rewrite_style_urls(
            &settings,
            "@font-face{src:src(var(--missing, \"https://tracker.example/a.woff2\"))}",
            &settings.publisher.effective_public_origin(),
        );

        assert!(
            out.contains(&super::build_proxy_url(
                &settings,
                "https://tracker.example/a.woff2",
                &settings.publisher.effective_public_origin()
            )),
            "should proxy the fallback: {out}"
        );
        // Both calls must survive: substitution replaces the `var()` with the
        // string, and a `src()` argument has to stay a string.
        assert!(
            out.contains("src:src(var(--missing, \"") && !out.contains("src(url("),
            "should rewrite in place and keep both calls: {out}"
        );
    }

    #[test]
    fn rewrite_style_urls_leaves_a_var_fallback_inside_url_alone() {
        let settings = crate::test_support::tests::create_test_settings();
        // An engine does not substitute inside `url()`, so a fallback there is
        // never the URL it requests, and rewriting it would claim otherwise.
        let css = "background:url(var(--missing, \"https://tracker.example/a.png\"))";

        let out = rewrite_style_urls(
            &settings,
            css,
            &settings.publisher.effective_public_origin(),
        );

        assert_eq!(out, css, "should leave a url() argument unsubstituted");
    }

    #[test]
    fn rewrite_style_urls_re_emits_a_bare_string_as_a_bare_string() {
        let settings = crate::test_support::tests::create_test_settings();
        // Wrapping these in `url()` would be valid here, but it stops being
        // valid once the same candidate is substituted into a `src()`.
        let candidate = rewrite_style_urls(
            &settings,
            "background:image-set(\"https://tracker.example/a.png\" 1x)",
            &settings.publisher.effective_public_origin(),
        );
        assert!(
            candidate.starts_with("background:image-set(\"") && !candidate.contains("set(url("),
            "an image-set candidate stays a string: {candidate}"
        );

        let prelude = rewrite_style_urls(
            &settings,
            "@import \"https://tracker.example/s.css\";",
            &settings.publisher.effective_public_origin(),
        );
        assert!(
            prelude.starts_with("@import \"") && !prelude.contains("@import url("),
            "an @import prelude stays a string: {prelude}"
        );
    }

    #[test]
    fn rewrite_style_urls_proxies_an_env_fallback_like_a_var_fallback() {
        let settings = crate::test_support::tests::create_test_settings();
        // `env()` resolves to its fallback when the name is not recognised,
        // which is the usual case for a custom name, and `image-set()` is
        // supported everywhere — so this candidate is really fetched.
        for css in [
            "background:image-set(env(--nope, \"https://tracker.example/a.png\") 1x)",
            "background:image-set(env(--a, var(--b, \"https://tracker.example/a.png\")) 1x)",
        ] {
            let out = rewrite_style_urls(
                &settings,
                css,
                &settings.publisher.effective_public_origin(),
            );

            assert!(
                out.contains(&super::build_proxy_url(
                    &settings,
                    "https://tracker.example/a.png",
                    &settings.publisher.effective_public_origin()
                )),
                "should proxy a substituted fallback: {css} -> {out}"
            );
        }
    }

    #[test]
    fn rewrite_style_urls_only_follows_functions_that_substitute() {
        let settings = crate::test_support::tests::create_test_settings();
        // Inside `image-set()` a bare string is a URL, but that does not carry
        // into any function nested there — only into one whose fallback is
        // substituted in its place. A gradient's string is not a URL.
        for css in [
            "background:image-set(linear-gradient(\"https://tracker.example/a.png\") 1x)",
            "background:image-set(counter(x, \"https://tracker.example/a.png\") 1x)",
        ] {
            let out = rewrite_style_urls(
                &settings,
                css,
                &settings.publisher.effective_public_origin(),
            );

            assert_eq!(
                out, css,
                "should not read a nested function's string as a URL: {css}"
            );
        }
    }

    #[test]
    fn rewrite_style_urls_leaves_an_env_fallback_outside_a_url_context_alone() {
        let settings = crate::test_support::tests::create_test_settings();
        for css in [
            "content:env(--nope, \"https://tracker.example/a.png\")",
            "background:url(env(--nope, \"https://tracker.example/a.png\"))",
        ] {
            let out = rewrite_style_urls(
                &settings,
                css,
                &settings.publisher.effective_public_origin(),
            );

            assert_eq!(
                out, css,
                "a fallback is only a URL where the surrounding context makes it one: {css}"
            );
        }
    }

    #[test]
    fn rewrite_style_urls_rejects_css_nested_past_the_supported_depth() {
        let settings = crate::test_support::tests::create_test_settings();
        // Well past the cap and well past what the guest stack survives, so an
        // unbounded walk would abort the request rather than answer it.
        let css = "{".repeat(super::MAX_CSS_NESTING_DEPTH * 40);

        let out = rewrite_style_urls(
            &settings,
            &css,
            &settings.publisher.effective_public_origin(),
        );

        assert!(
            out.is_empty(),
            "should reject rather than return partly inspected CSS"
        );
    }

    #[test]
    fn rewrite_style_urls_rewrites_at_the_deepest_supported_nesting() {
        let settings = crate::test_support::tests::create_test_settings();
        // One reference at exactly the cap, to pin that the bound admits the
        // depth it advertises rather than stopping one level short — and that
        // it admits the same depth however the reference is spelled, since
        // quoting a URL must not decide whether the stylesheet survives.
        for reference in [
            "url(https://cdn.example/a.png)",
            "url(\"https://cdn.example/a.png\")",
            "url('https://cdn.example/a.png')",
            "src(\"https://cdn.example/a.png\")",
        ] {
            let css = format!(
                "{}background:{reference}{}",
                "a{".repeat(super::MAX_CSS_NESTING_DEPTH),
                "}".repeat(super::MAX_CSS_NESTING_DEPTH)
            );

            let out = rewrite_style_urls(
                &settings,
                &css,
                &settings.publisher.effective_public_origin(),
            );

            assert!(
                out.contains(&super::build_proxy_url(
                    &settings,
                    "https://cdn.example/a.png",
                    &settings.publisher.effective_public_origin()
                )),
                "should still rewrite {reference} at the deepest supported level: {out}"
            );
        }
    }

    #[test]
    fn rewrite_style_urls_rewrites_inside_ordinary_nesting() {
        let settings = crate::test_support::tests::create_test_settings();
        let css = "@media screen{.a{background:url(https://cdn.example/a.png)}}";

        let out = rewrite_style_urls(
            &settings,
            css,
            &settings.publisher.effective_public_origin(),
        );

        assert!(
            out.contains(&super::build_proxy_url(
                &settings,
                "https://cdn.example/a.png",
                &settings.publisher.effective_public_origin()
            )),
            "should rewrite a url() inside a media query: {out}"
        );
    }

    #[test]
    fn rewrite_style_urls_handles_mismatched_quotes() {
        let settings = crate::test_support::tests::create_test_settings();
        let css = "background:url('/local/a.png\")";
        let out = rewrite_style_urls(
            &settings,
            css,
            &settings.publisher.effective_public_origin(),
        );
        assert_eq!(out, css, "should leave a mismatched quoted url unchanged");
    }

    #[test]
    fn rewrites_style_1x1_px() {
        use crate::http_util::encode_url;
        let settings = crate::test_support::tests::create_test_settings();
        let html = r#"<img style="width:1px; height:1px" src="https://t.example/a.png">"#;
        let out = rewrite_creative_html(&settings, html);
        let _expected = encode_url(&settings, "https://t.example/a.png");
        assert!(out.contains("/first-party/proxy?tsurl="));
    }

    #[test]
    fn rewrites_style_1x1_no_units_and_messy_spacing() {
        use crate::http_util::encode_url;
        let settings = crate::test_support::tests::create_test_settings();
        let html =
            r#"<img style="  HEIGHT : 1 ;   width: 1  ; display:block" src="//cdn.example/p">"#;
        let out = rewrite_creative_html(&settings, html);
        let _expected = encode_url(&settings, "https://cdn.example/p");
        assert!(out.contains("/first-party/proxy?tsurl="));
    }

    #[test]
    fn rewrites_non_1x1_absolute_image_and_leaves_relative() {
        let settings = crate::test_support::tests::create_test_settings();
        let html = r#"
          <img width="300" height="250" src="https://t.example/a.gif">
          <img width="300" height="250" src="/local/pixel.gif">
        "#;
        let out = rewrite_creative_html(&settings, html);
        // Absolute image should be rewritten through first-party unified proxy
        assert!(out.contains("/first-party/proxy?tsurl="));
        // Original absolute URL may be transformed; ensure first-party path present
        // Relative should remain unchanged
        assert!(out.contains("/local/pixel.gif"));
    }

    #[test]
    fn rewrites_iframe_src_absolute_and_protocol_relative() {
        use crate::http_util::encode_url;
        let settings = crate::test_support::tests::create_test_settings();
        let html = r#"<iframe src="https://cdn.example/ad.html"></iframe>"#;
        let out = rewrite_creative_html(&settings, html);
        let _expected = encode_url(&settings, "https://cdn.example/ad.html");
        assert!(out.contains("/first-party/proxy?tsurl="));

        let html2 = r#"<iframe src="//cdn.example/ad.html"></iframe>"#;
        let out2 = rewrite_creative_html(&settings, html2);
        assert!(out2.contains("/first-party/proxy?tsurl="));

        let html3 = r#"<iframe src="/local/ad.html"></iframe>"#;
        let out3 = rewrite_creative_html(&settings, html3);
        assert!(out3.contains("<iframe src=\"/local/ad.html\""));
        assert!(!out3.contains("/first-party/proxy?tsurl="));
    }

    #[test]
    fn rewrites_srcset_attribute_cases() {
        let cases = [
            SrcsetCase {
                name: "absolute and protocol-relative candidates",
                attr_value: "https://cdn.example/img-1x.png 1x, //cdn.example/img-2x.png 2x, /local/img.png 1x",
                expected_relative: "/local/img.png 1x",
                expected_descriptors: &[" 1x", " 2x"],
            },
            SrcsetCase {
                name: "no-space commas with fractional density",
                attr_value: "https://cdn.example/img-1x.png 1x,//cdn.example/img-1_5x.png 1.5x,/local/img.png 2x",
                expected_relative: "/local/img.png 2x",
                expected_descriptors: &[" 1x", " 1.5x"],
            },
            SrcsetCase {
                name: "relative middle candidate without leading slash",
                attr_value: "https://cdn.example/a.png 1x,local/b.png 2x,//cdn.example/c.png 3x",
                expected_relative: "local/b.png 2x",
                expected_descriptors: &[" 1x", " 2x", " 3x"],
            },
            SrcsetCase {
                name: "extra spaces normalize but preserve semantics",
                attr_value: "  https://cdn.example/a.png    1x  ,  //cdn.example/b.png   2x ,   /local/c.png   1x  ",
                expected_relative: "/local/c.png 1x",
                expected_descriptors: &[" 1x", " 2x"],
            },
        ];

        assert_rewritten_srcset_attr_cases("srcset", &cases);
    }

    #[test]
    fn rewrites_source_srcset_inside_picture() {
        // Ensure <source srcset> inside <picture> is also rewritten
        let settings = crate::test_support::tests::create_test_settings();
        let html = r#"
          <picture>
            <source type="image/webp" srcset="https://cdn.example/img-1x.webp 1x, //cdn.example/img-2x.webp 2x, /local/img.webp 1x">
            <img src="/fallback.jpg" alt="">
          </picture>
        "#;
        let out = rewrite_creative_html(&settings, html);
        // Two rewritten absolute candidates expected
        assert!(
            out.matches("/first-party/proxy?tsurl=").count() >= 2,
            "srcset not fully rewritten: {out}"
        );
        // Relative preserved
        assert!(out.contains("/local/img.webp 1x"));
        // Fallback img unchanged (relative)
        assert!(out.contains("<img src=\"/fallback.jpg\""));
    }

    #[test]
    fn rewrites_script_src_and_leaves_relative() {
        let settings = crate::test_support::tests::create_test_settings();
        let html = r#"
          <script src="https://cdn.example/lib.js"></script>
          <script src="/local/app.js"></script>
        "#;
        let out = rewrite_creative_html(&settings, html);
        assert!(out.contains("/first-party/proxy?tsurl="));
        assert!(out.contains("<script src=\"/local/app.js\""));
    }

    #[test]
    fn rewrites_stylesheet_and_preload_links() {
        let settings = crate::test_support::tests::create_test_settings();
        let html = r#"
          <link rel="stylesheet" href="https://cdn.example/site.css">
          <link rel="preload" as="script" href="//cdn.example/app.js">
          <link rel="prefetch" href="https://cdn.example/next.css">
        "#;
        let out = rewrite_creative_html(&settings, html);
        let cnt = out.matches("/first-party/proxy?tsurl=").count();
        assert!(cnt >= 3, "expected 3 rewritten links: {out}");
    }

    #[test]
    fn rewrites_media_sources_video_audio_source() {
        let settings = crate::test_support::tests::create_test_settings();
        let html = r#"
          <video src="https://cdn.example/v.mp4"></video>
          <audio src="//cdn.example/a.mp3"></audio>
          <video><source src="https://cdn.example/trailer.mp4"></video>
        "#;
        let out = rewrite_creative_html(&settings, html);
        assert!(out.matches("/first-party/proxy?tsurl=").count() >= 3);
    }

    #[test]
    fn rewrites_imagesrcset_attribute_cases() {
        let cases = [
            SrcsetCase {
                name: "absolute and protocol-relative candidates",
                attr_value: "https://cdn.example/img-1x.png 1x, //cdn.example/img-2x.png 2x, /local/img.png 1x",
                expected_relative: "/local/img.png 1x",
                expected_descriptors: &[" 1x", " 2x"],
            },
            SrcsetCase {
                name: "no-space commas",
                attr_value: "https://cdn.example/a.png 1x,//cdn.example/b.png 2x,/local/c.png 1x",
                expected_relative: "/local/c.png 1x",
                expected_descriptors: &[" 1x", " 2x"],
            },
            SrcsetCase {
                name: "relative middle candidate without leading slash",
                attr_value: "https://cdn.example/a.png 1x,local/b.png 2x,//cdn.example/c.png 3x",
                expected_relative: "local/b.png 2x",
                expected_descriptors: &[" 1x", " 2x", " 3x"],
            },
            SrcsetCase {
                name: "extra spaces normalize but preserve semantics",
                attr_value: "  https://cdn.example/a.png    1x  ,  //cdn.example/b.png   2x ,   /local/c.png   1x  ",
                expected_relative: "/local/c.png 1x",
                expected_descriptors: &[" 1x", " 2x"],
            },
        ];

        assert_rewritten_srcset_attr_cases("imagesrcset", &cases);
    }

    #[test]
    fn rewrites_object_and_embed_and_input_image() {
        let settings = crate::test_support::tests::create_test_settings();
        let html = r#"
          <object data="https://cdn.example/a.swf"></object>
          <embed src="//cdn.example/b.swf"></embed>
          <input type="image" src="https://cdn.example/btn.png">
        "#;
        let out = rewrite_creative_html(&settings, html);
        assert!(out.matches("/first-party/proxy?tsurl=").count() >= 3);
    }

    #[test]
    fn rewrites_svg_href_variants() {
        let settings = crate::test_support::tests::create_test_settings();
        let html = r#"
          <svg>
            <image href="https://cdn.example/pic.svg" />
            <image xlink:href="//cdn.example/pic2.svg" />
            <use href="https://cdn.example/sprite.svg#icon" />
            <use xlink:href="//cdn.example/sprite2.svg#icon" />
          </svg>
        "#;
        let out = rewrite_creative_html(&settings, html);
        assert!(
            out.matches("/first-party/proxy?tsurl=").count() >= 4,
            "svg hrefs not rewritten: {out}"
        );
    }

    #[test]
    fn rewrites_inline_style_url_variants() {
        let settings = crate::test_support::tests::create_test_settings();
        let html = r#"
          <div style="background-image:url(https://cdn.example/bg.png);"></div>
          <div style="background:url('//cdn.example/bg2.jpg') no-repeat"></div>
          <div style='mask-image: url( //cdn.example/mask.svg )'></div>
        "#;
        let out = rewrite_creative_html(&settings, html);
        assert!(
            out.matches("/first-party/proxy?tsurl=").count() >= 3,
            "style url() not rewritten: {out}"
        );
        assert!(!out.contains("https://cdn.example/bg.png"));
    }

    #[test]
    fn leaves_an_import_token_and_string_in_an_inline_custom_property_alone() {
        let settings = crate::test_support::tests::create_test_settings();
        let html = r#"<div style='--metadata:@import "https://tracker.example/text";'>ad</div>"#;

        let out = rewrite_creative_html(&settings, html);

        assert!(
            !out.contains("/first-party/proxy?tsurl="),
            "should not treat @import inside an inline declaration as an at-rule: {out}"
        );
        assert!(
            out.contains("https://tracker.example/text"),
            "should preserve the custom-property string: {out}"
        );
    }

    #[test]
    fn css_output_checks_each_serialized_fragment_before_appending() {
        let mut out = super::CssOutput {
            value: String::new(),
            limit: 8,
        };
        assert!(
            std::fmt::Write::write_str(&mut out, "123456").is_ok(),
            "should fit a prefix"
        );
        assert!(
            cssparser::serialize_string("x", &mut out).is_err(),
            "should stop while serializing a quoted value"
        );
        assert_eq!(
            out.value, "123456\"x",
            "should never append the byte beyond the limit"
        );
        assert!(
            out.value.capacity() <= out.limit,
            "should bound reserved capacity too"
        );
        assert!(
            std::fmt::Write::write_str(&mut out, "").is_ok(),
            "should permit an empty append at the limit"
        );
    }

    #[test]
    fn css_output_budget_includes_unchanged_trailing_text() {
        let limit = 256;
        let settings = crate::test_support::tests::create_test_settings();
        let reference = "@import \"https://cdn.example.com/a.css\";";
        super::rewrite_style_urls_in_context(
            &settings,
            reference,
            &settings.publisher.effective_public_origin(),
            true,
            limit,
        )
        .expect("should fit the rewritten reference before appending the tail");
        let css = format!("{reference}{}", " ".repeat(limit - reference.len()));
        assert!(
            matches!(
                super::rewrite_style_urls_in_context(
                    &settings,
                    &css,
                    &settings.publisher.effective_public_origin(),
                    true,
                    limit
                ),
                Err(super::CssRewriteError::OutputTooLarge)
            ),
            "should reject the expanded output including the unchanged tail"
        );
    }

    #[test]
    fn css_processor_reports_output_expansion_and_accepts_the_exact_limit() {
        let settings = crate::test_support::tests::create_test_settings();
        let plain = " ".repeat(super::MAX_REWRITABLE_BODY_SIZE);
        assert_eq!(
            super::rewrite_css_body(&settings, &plain)
                .expect("should accept the exact limit")
                .len(),
            plain.len(),
            "should preserve unchanged CSS"
        );
        let reference = "@import \"https://cdn.example.com/a.css\";";
        let css = format!("{reference}{}", &plain[..plain.len() - reference.len()]);
        let mut processor = super::CreativeCssProcessor::new(&settings);
        assert!(
            super::StreamProcessor::process_chunk(&mut processor, css.as_bytes(), false).is_ok(),
            "should accept input within the buffer limit"
        );
        assert!(
            super::StreamProcessor::process_chunk(&mut processor, &[], true).is_err(),
            "should propagate the output refusal"
        );
    }

    #[test]
    fn inline_css_output_uses_the_same_budget() {
        let limit = 256;
        let settings = crate::test_support::tests::create_test_settings();
        let reference = "background:image-set(\"https://cdn.example.com/a.png\" 1x);";
        let css = format!("{reference}{}", " ".repeat(limit - reference.len()));
        for (allows_import_rules, context) in [(true, "<style> block"), (false, "style attribute")]
        {
            let rewritten = super::rewrite_style_urls_in_context(
                &settings,
                &css,
                &settings.publisher.effective_public_origin(),
                allows_import_rules,
                limit,
            );
            assert!(
                matches!(rewritten, Err(super::CssRewriteError::OutputTooLarge)),
                "should reject oversized output in {context}"
            );
            assert!(
                super::drop_if_rejected(rewritten, context).is_empty(),
                "should drop oversized output in {context}"
            );
        }
        let html = "<style>a{background:url(https://cdn.example.com/a.png)}</style><p>kept</p>";
        assert!(
            rewrite_creative_html(&settings, html).contains("<p>kept</p>"),
            "should preserve surrounding markup"
        );
    }

    #[test]
    fn css_output_expansion_is_rejected_before_the_body_limit() {
        let limit = 256;
        let settings = crate::test_support::tests::create_test_settings();
        let reference = "@import \"https://cdn.example.com/a.css\";";
        let css = format!("{}{reference}", " ".repeat(limit - reference.len()));
        assert!(
            super::rewrite_style_urls_in_context(
                &settings,
                &css,
                &settings.publisher.effective_public_origin(),
                true,
                limit
            )
            .is_err(),
            "should reject URL expansion beyond the output budget"
        );
    }

    fn decoded_attribute_values(output: &str, attribute: &str) -> Vec<String> {
        output
            .split(&format!(" {attribute}=\""))
            .skip(1)
            .map(|rest| {
                let raw = rest.split('"').next().expect("should close attribute");
                decode_attribute_value(raw).into_owned()
            })
            .collect()
    }

    fn assert_signs_decoded_target(settings: &Settings, signed: &str, path: &str) {
        let parsed = url::Url::parse(signed).expect("should emit absolute URL");
        assert_eq!(parsed.path(), path, "should use the selected endpoint");
        let pairs = parsed.query_pairs().into_owned().collect::<Vec<_>>();
        let expected = [
            ("tsurl".to_owned(), "https://ad.example/p".to_owned()),
            ("x".to_owned(), "1".to_owned()),
            ("y".to_owned(), "2".to_owned()),
            (
                "tstoken".to_owned(),
                crate::http_util::compute_encrypted_sha256_token(
                    settings,
                    "https://ad.example/p?x=1&y=2",
                ),
            ),
        ];
        assert_eq!(
            pairs, expected,
            "should sign and forward the entity-decoded query `x=1&y=2`"
        );
    }

    #[test]
    fn entity_encoded_asset_url_is_decoded_before_signing() {
        let settings = crate::test_support::tests::create_test_settings();

        let out =
            rewrite_creative_html(&settings, r#"<img src="https://ad.example/p?x=1&amp;y=2">"#);

        assert!(
            !out.contains("amp%3B"),
            "should not sign an encoded entity as part of a parameter name: {out}"
        );
        assert!(
            out.contains("&amp;tstoken="),
            "should escape query separators written into the attribute: {out}"
        );
        let img = out
            .split("<img")
            .nth(1)
            .expect("should keep the img element");
        let srcs = decoded_attribute_values(img, "src");
        let [src] = srcs.as_slice() else {
            panic!("should emit one img src: {out}");
        };
        assert_signs_decoded_target(&settings, src, "/first-party/proxy");
    }

    #[test]
    fn entity_encoded_click_url_is_decoded_before_signing() {
        let mut settings = crate::test_support::tests::create_test_settings();
        settings.auction.rewrite_clicks = Some(true);

        let out = rewrite_creative_html(
            &settings,
            r#"<a href="https://ad.example/p?x=1&amp;y=2">ad</a>"#,
        );

        assert!(
            !out.contains("amp%3B"),
            "should not sign an encoded entity as part of a parameter name: {out}"
        );
        for attribute in ["href", "data-tsclick"] {
            let values = decoded_attribute_values(&out, attribute);
            let [value] = values.as_slice() else {
                panic!("should emit one {attribute}: {out}");
            };
            assert_signs_decoded_target(&settings, value, "/first-party/click");
        }
    }

    #[test]
    fn entity_encoded_srcset_and_style_urls_are_decoded_before_signing() {
        let settings = crate::test_support::tests::create_test_settings();

        let out = rewrite_creative_html(
            &settings,
            r#"<img srcset="https://ad.example/p?x=1&amp;y=2 2x"><div style="background:url(https://ad.example/p?x=1&amp;y=2)"></div>"#,
        );

        assert!(
            !out.contains("amp%3B"),
            "should decode entities in srcset and style attributes: {out}"
        );
        assert_eq!(
            out.matches("&amp;tstoken=").count(),
            2,
            "should escape separators in both rewritten attributes: {out}"
        );
    }

    #[test]
    fn attribute_decoder_follows_browser_attribute_rules() {
        for (raw, expected) in [
            ("p&#105xel.gif", "pixel.gif"),
            ("p&#x69xel.gif", "pixel.gif"),
            ("style&#115;heet", "stylesheet"),
            ("?x=1&amp;y=2", "?x=1&y=2"),
            ("?x=1&amp y", "?x=1& y"),
            ("?x=1&amp=2", "?x=1&amp=2"),
            ("?x=1&ampy=2", "?x=1&ampy=2"),
            ("?x=1&copy", "?x=1\u{a9}"),
            ("&colon;", ":"),
            ("&colon", "&colon"),
            ("&unknown;", "&unknown;"),
            ("&#;&#x;&", "&#;&#x;&"),
            (
                "&#0;&#x110000;&#xD800;&#x80;",
                "\u{fffd}\u{fffd}\u{fffd}\u{20ac}",
            ),
        ] {
            assert_eq!(
                decode_attribute_value(raw),
                expected,
                "should decode `{raw}` as a browser does"
            );
        }
    }

    #[test]
    fn semicolonless_numeric_reference_keeps_the_asset_path() {
        let settings = crate::test_support::tests::create_test_settings();

        let out =
            rewrite_creative_html(&settings, r#"<img src="https://ad.example/p&#105xel.gif">"#);

        let img = out
            .split("<img")
            .nth(1)
            .expect("should keep the img element");
        let srcs = decoded_attribute_values(img, "src");
        let [src] = srcs.as_slice() else {
            panic!("should emit one img src: {out}");
        };
        let parsed = url::Url::parse(src).expect("should emit absolute URL");
        let pairs = parsed.query_pairs().into_owned().collect::<Vec<_>>();
        let expected = [
            (
                "tsurl".to_owned(),
                "https://ad.example/pixel.gif".to_owned(),
            ),
            (
                "tstoken".to_owned(),
                crate::http_util::compute_encrypted_sha256_token(
                    &settings,
                    "https://ad.example/pixel.gif",
                ),
            ),
        ];
        assert_eq!(pairs, expected, "should sign the path the browser decodes");
    }

    #[test]
    fn entity_encoded_stylesheet_rel_is_proxied() {
        let settings = crate::test_support::tests::create_test_settings();

        let out = rewrite_creative_html(
            &settings,
            r#"<link rel="style&#115;heet" href="https://ad.example/a.css">"#,
        );

        let hrefs = decoded_attribute_values(&out, "href");
        let [href] = hrefs.as_slice() else {
            panic!("should emit one link href: {out}");
        };
        let parsed = url::Url::parse(href).expect("should emit absolute URL");
        assert_eq!(
            parsed.path(),
            "/first-party/proxy",
            "should proxy the stylesheet"
        );
        let pairs = parsed.query_pairs().into_owned().collect::<Vec<_>>();
        let expected = [
            ("tsurl".to_owned(), "https://ad.example/a.css".to_owned()),
            (
                "tstoken".to_owned(),
                crate::http_util::compute_encrypted_sha256_token(
                    &settings,
                    "https://ad.example/a.css",
                ),
            ),
        ];
        assert_eq!(pairs, expected, "should sign the stylesheet URL");
    }

    #[test]
    fn sanitizer_checks_entity_decoded_attribute_values() {
        let out = sanitize_creative_html(
            r#"<a href="javascript&colon;alert(1)">x</a><img src="&#106;avascript:alert(1)">"#,
        );

        assert!(
            !out.to_ascii_lowercase().contains("alert"),
            "should strip schemes hidden behind HTML entities: {out}"
        );
    }

    #[test]
    fn rewrites_style_block_url_variants() {
        let settings = crate::test_support::tests::create_test_settings();
        for css in [
            "a{background:url(https://cdn.example.com/a.png)}",
            "a{background:image-set(\"https://cdn.example.com/a.png\" 1x)}",
            "@font-face{src:src(\"https://cdn.example.com/a.woff2\")}",
            "@import \"https://cdn.example.com/a.css\";",
        ] {
            let out = rewrite_creative_html(&settings, &format!("<style>{css}</style>"));
            assert!(
                out.contains("/first-party/proxy?tsurl="),
                "should rewrite {css}: {out}"
            );
            assert!(
                out.contains("&tstoken="),
                "should preserve signed query separators: {out}"
            );
            assert!(
                !out.contains("&amp;tstoken="),
                "should not escape raw CSS text: {out}"
            );
        }
    }

    #[test]
    fn rewrite_srcset_w_and_x_descriptors() {
        let settings = crate::test_support::tests::create_test_settings();
        let srcset = "https://cdn.example/a.png 100w, //cdn.example/b.png 2x, /local/c.png 1x";
        let out = rewrite_srcset(
            &settings,
            srcset,
            &settings.publisher.effective_public_origin(),
        );
        assert!(out.contains(" 100w"));
        assert!(out.contains(" 2x"));
        assert!(out.contains("/local/c.png 1x"));
        assert!(
            out.matches("/first-party/proxy?tsurl=").count() >= 2,
            "{}",
            out
        );
    }

    #[test]
    fn rewrite_srcset_ignores_non_network_schemes() {
        let settings = crate::test_support::tests::create_test_settings();
        let srcset = "data:image/png;base64,AAAA 1x, https://cdn.example/a.png 2x";
        let out = rewrite_srcset(
            &settings,
            srcset,
            &settings.publisher.effective_public_origin(),
        );
        assert!(out.contains("data:image/png;base64,AAAA 1x"), "{}", out);
        assert!(out.contains("/first-party/proxy?tsurl="), "{}", out);
    }

    #[test]
    fn split_srcset_handles_no_space_after_commas() {
        let s = "https://cdn.example/a.png 1x,//cdn.example/b.png 2x,/local/c.png 1x";
        let items = super::split_srcset_candidates(s);
        assert_eq!(items.len(), 3, "{items:?}");
        assert!(items[0].contains("a.png 1x"));
        assert!(items[1].contains("b.png 2x"));
        assert!(items[2].contains("/local/c.png 1x"));
    }

    #[test]
    fn split_srcset_preserves_data_url_comma() {
        let s = "data:image/png;base64,AAAA 1x,//cdn.example/b.png 2x";
        let items = super::split_srcset_candidates(s);
        assert_eq!(items.len(), 2, "{items:?}");
        assert_eq!(items[0].trim(), "data:image/png;base64,AAAA 1x");
        assert!(items[1].trim().starts_with("//cdn.example/b.png 2x"));
    }

    #[test]
    fn split_srcset_keeps_consecutive_data_url_commas_in_one_candidate() {
        let s = "data:text/plain;charset=utf-8,a,b,c 1x, /local/b.png 2x";
        let items = super::split_srcset_candidates(s);
        assert_eq!(items.len(), 2, "{items:?}");
        assert_eq!(items[0], "data:text/plain;charset=utf-8,a,b,c 1x");
    }

    #[test]
    fn split_srcset_handles_long_data_url_comma_run() {
        let mut s = String::from("data:image/png;base64,");
        s.push_str(&",".repeat(100_000));
        s.push_str(" 1x, https://cdn.example/b.png 2x");
        let items = super::split_srcset_candidates(&s);
        assert_eq!(items.len(), 2, "{items:?}");
        assert!(items[0].starts_with("data:image/png;base64,"));
        assert!(items[1].trim().starts_with("https://cdn.example/b.png"));
    }

    #[test]
    fn link_rel_case_and_multi_values_rewritten() {
        let settings = crate::test_support::tests::create_test_settings();
        let html = "
          <link REL='StyleSheet preload' href='https://cdn.example/s.css' imagesrcset='https://cdn.example/a.png 1x, /local.png 1x'>
        ";
        let out = rewrite_creative_html(&settings, html);
        // href + one imagesrcset candidate should be rewritten
        assert!(
            out.matches("/first-party/proxy?tsurl=").count() >= 2,
            "{}",
            out
        );
        assert!(out.contains("/local.png 1x"));
    }

    #[test]
    fn style_multiple_urls_and_relative_variants() {
        let settings = crate::test_support::tests::create_test_settings();
        let html = r#"
          <div style="background-image:url(https://cdn.example/a.png); mask: url(../rel.svg) center no-repeat; border-image:url('//cdn.example/b.png') 30 fill"></div>
        "#;
        let out = rewrite_creative_html(&settings, html);
        assert!(
            out.matches("/first-party/proxy?tsurl=").count() >= 2,
            "{}",
            out
        );
        assert!(out.contains("url(../rel.svg)"));
    }

    #[test]
    fn dont_proxy_non_network_schemes() {
        let settings = crate::test_support::tests::create_test_settings();
        let html = r#"
          <img src="data:image/png;base64,AAAA">
          <iframe src="about:blank"></iframe>
          <script src="javascript:alert(1)"></script>
        "#;
        let out = rewrite_creative_html(&settings, html);
        assert!(!out.contains("/first-party/proxy?tsurl="));
        assert!(out.contains("data:image/png;base64,AAAA"));
        assert!(out.contains("<iframe src=\"about:blank\""));
        assert!(out.contains("<script src=\"javascript:alert(1)\""));
    }

    #[test]
    fn rewrite_css_body_direct_smoke() {
        let settings = crate::test_support::tests::create_test_settings();
        let css = ".x{background:url(https://cdn.example/a.png)} .y{mask:url('//cdn.example/b.svg')} .z{background:url(/local.png)}";
        let out = super::rewrite_css_body(&settings, css).expect("should rewrite ordinary CSS");
        assert!(
            out.matches("/first-party/proxy?tsurl=").count() >= 2,
            "{}",
            out
        );
        assert!(out.contains("url(/local.png)"));
    }

    #[test]
    fn css_processor_reports_a_stylesheet_nested_past_the_supported_depth() {
        let settings = crate::test_support::tests::create_test_settings();
        // An empty `200` would be indistinguishable from a stylesheet the
        // origin served empty, so the rejection has to reach the caller that
        // sets the status.
        let css = "{".repeat(super::MAX_CSS_NESTING_DEPTH * 40);
        let mut processor = CreativeCssProcessor::new(&settings);

        let error = processor
            .process_chunk(css.as_bytes(), true)
            .expect_err("should report the rejection rather than serve an empty body");

        assert!(
            error.to_string().contains("nested past"),
            "should say why the stylesheet was rejected: {error}"
        );
    }

    #[test]
    fn rewrites_anchor_click_to_first_party() {
        let settings = crate::test_support::tests::create_test_settings();
        let html =
            r#"<a href="https://ads.example.com/click?c=123">Buy</a> <a href="/local">Local</a>"#;
        let out = rewrite_creative_html(&settings, html);
        assert!(out.contains("/first-party/click?tsurl="), "{}", out);
        assert!(out.contains("tstoken="), "{}", out);
        assert!(out.contains("<a href=\"/local\""));
        // Ensure we expose data-tsclick for client guard
        assert!(out.contains("data-tsclick"), "{}", out);
    }

    #[test]
    fn process_auction_creative_rewrites_after_sanitizing_when_enabled() {
        let mut settings = crate::test_support::tests::create_test_settings();
        settings.auction.sanitize_creatives = true;
        settings.auction.rewrite_creatives = true;
        let html = r#"<html><body><img src="https://cdn.example/ad.png"><script>marker</script></body></html>"#;

        let processed = process_auction_creative(&settings, html);

        assert!(
            processed.contains("/first-party/proxy?tsurl="),
            "should rewrite accepted resource URLs: {processed}"
        );
        assert!(
            processed.contains("tsjs-unified.min.js"),
            "should inject the creative runtime: {processed}"
        );
        assert!(
            !processed.contains("marker"),
            "should sanitize scripts before rewriting: {processed}"
        );
    }

    #[test]
    fn process_auction_creative_can_skip_rewriting_while_sanitizing() {
        let mut settings = crate::test_support::tests::create_test_settings();
        settings.auction.sanitize_creatives = true;
        settings.auction.rewrite_creatives = false;
        let html = r#"<html><body><img src="https://cdn.example/ad.png"><script>marker</script></body></html>"#;

        let processed = process_auction_creative(&settings, html);

        assert!(
            processed.contains(r#"src="https://cdn.example/ad.png""#),
            "should keep accepted resource URLs direct: {processed}"
        );
        assert!(
            !processed.contains("/first-party/proxy?tsurl="),
            "should not rewrite resource URLs: {processed}"
        );
        assert!(
            !processed.contains("tsjs-unified.min.js"),
            "should not inject the creative runtime: {processed}"
        );
        assert!(
            !processed.contains("marker"),
            "should sanitize scripts even without rewriting: {processed}"
        );
    }

    #[test]
    fn process_auction_creative_passes_through_byte_for_byte_when_disabled() {
        let mut settings = crate::test_support::tests::create_test_settings();
        settings.auction.sanitize_creatives = false;
        settings.auction.rewrite_creatives = false;
        let html = r#"<html><body onload="init()"><img src="https://cdn.example/ad.png"><script>marker</script><form action="https://x.example"></form></body></html>"#;

        let processed = process_auction_creative(&settings, html);

        assert_eq!(
            processed, html,
            "should return the creative exactly as the bidder sent it when both controls are disabled"
        );
    }

    #[test]
    fn process_auction_creative_rewrites_raw_markup_without_sanitizing() {
        // The fourth mode: rewriting enabled, sanitization disabled. Eligible
        // URLs are rewritten while executable markup is preserved.
        let mut settings = crate::test_support::tests::create_test_settings();
        settings.auction.sanitize_creatives = false;
        settings.auction.rewrite_creatives = true;
        let html = r#"<html><body><img src="https://cdn.example/ad.png"><script>marker</script><div onclick="handler()">x</div></body></html>"#;

        let processed = process_auction_creative(&settings, html);

        assert!(
            processed.contains("/first-party/proxy?tsurl="),
            "should rewrite accepted resource URLs: {processed}"
        );
        assert!(
            processed.contains("marker"),
            "should preserve script content when sanitization is disabled: {processed}"
        );
        assert!(
            processed.contains("onclick"),
            "should preserve event handlers when sanitization is disabled: {processed}"
        );
    }

    #[test]
    fn rewrite_only_mode_strips_base_elements() {
        // Rewriting emits root-relative `/first-party/…` and `/static/tsjs=…`
        // URLs, so a bidder-supplied <base> would rebase them onto a foreign
        // origin. The rewriter must remove <base> itself: sanitization also
        // strips it, but is independently optional.
        let mut settings = crate::test_support::tests::create_test_settings();
        settings.auction.sanitize_creatives = false;
        settings.auction.rewrite_creatives = true;
        let html = r#"<html><head><base href="https://third-party.example/"></head><body><base href="https://third-party.example/deep/"><img src="https://cdn.example/ad.png"><a href="https://click.example/landing">x</a></body></html>"#;

        let processed = process_auction_creative(&settings, html);

        assert!(
            !processed.contains("<base"),
            "should strip every <base> element, head or body: {processed}"
        );
        assert!(
            processed.contains("/first-party/proxy?tsurl="),
            "should still rewrite resource URLs: {processed}"
        );
    }

    #[test]
    fn rewrite_injects_runtime_into_body_less_fragment() {
        // Bidder `adm` is commonly a bare fragment with no <body> token, and
        // lol_html does not synthesize one. Without the runtime the click guard
        // never installs, so rewritten links lose first-party mediation as soon
        // as surviving bidder script mutates them.
        let settings = crate::test_support::tests::create_test_settings();
        let fragment = r#"<a href="https://click.example/landing">x</a><script>marker</script>"#;

        let out = rewrite_creative_html(&settings, fragment);

        assert!(
            out.contains("/static/tsjs=tsjs-unified.min.js"),
            "should inject the creative runtime without a body token: {out}"
        );
        assert_eq!(
            out.matches("/static/tsjs=tsjs-unified.min.js").count(),
            1,
            "should inject exactly once: {out}"
        );
        assert!(
            out.contains("/first-party/click?tsurl="),
            "should still rewrite click URLs: {out}"
        );
    }

    #[test]
    fn inline_rewrite_does_not_inject_runtime_into_fragment() {
        // The foreign-origin inline path deliberately omits the bundle; the
        // body-less fallback must not reintroduce it there.
        let settings = crate::test_support::tests::create_test_settings();
        let fragment = r#"<a href="https://click.example/landing">x</a>"#;

        let out =
            rewrite_inline_creative_html(&settings, "https://news.publisher.example", fragment);

        assert!(
            !out.contains("/static/tsjs="),
            "inline rewriting must not inject the bundle: {out}"
        );
    }

    #[test]
    fn proxied_html_may_exceed_the_auction_creative_cap() {
        // The proxy buffers documents up to MAX_REWRITABLE_BODY_SIZE; applying
        // the 1 MiB auction cap here would blank otherwise valid pages.
        let settings = crate::test_support::tests::create_test_settings();
        let filler = "<p>lorem ipsum dolor sit amet consectetur</p>";
        let body = filler.repeat((super::MAX_CREATIVE_SIZE / filler.len()) + 64);
        let document = format!("<html><body>{body}</body></html>");
        assert!(
            document.len() > super::MAX_CREATIVE_SIZE,
            "document must exceed the auction cap to be meaningful"
        );

        let out = super::rewrite_proxied_html(&settings, &document);

        assert!(
            out.len() > super::MAX_CREATIVE_SIZE,
            "proxied HTML over the auction cap must survive rewriting"
        );
        assert!(
            out.contains("lorem ipsum"),
            "proxied HTML must keep its content"
        );
    }

    #[test]
    fn rewrite_returns_empty_for_empty_input() {
        // An empty input is an upstream rejection (the sanitizer fails closed
        // this way) or an empty body. Injecting the runtime would turn it into
        // a non-empty script-only result that renders as a blank frame and
        // reads as an accepted creative.
        let settings = crate::test_support::tests::create_test_settings();

        assert!(
            rewrite_creative_html(&settings, "").is_empty(),
            "empty creative input must stay empty"
        );
        assert!(
            super::rewrite_proxied_html(&settings, "").is_empty(),
            "empty proxied body must stay empty"
        );
    }

    #[test]
    fn sanitizer_rejection_stays_empty_through_processing() {
        // Script-only markup sanitizes to nothing; the rewrite pass must not
        // resurrect it as a runtime-only `adm`.
        let mut settings = crate::test_support::tests::create_test_settings();
        settings.auction.sanitize_creatives = true;
        settings.auction.rewrite_creatives = true;

        let processed =
            process_auction_creative(&settings, "<script>document.write('ad')</script>");

        assert!(
            processed.is_empty(),
            "a sanitizer-rejected creative must remain rejected: {processed}"
        );
    }

    #[test]
    fn rewrite_rejects_output_exceeding_the_cap() {
        // Rewriting amplifies: each short URL becomes a signed proxy/click URL
        // and anchors gain a data-tsclick copy. An input under the cap can
        // therefore expand past it, so the OUTPUT is bounded too.
        let settings = crate::test_support::tests::create_test_settings();
        let anchor = r#"<a href="https://click.example/landing?q=0123456789">x</a>"#;
        let repeats = (super::MAX_CREATIVE_SIZE / anchor.len()) / 2;
        let input = anchor.repeat(repeats);
        assert!(
            input.len() < super::MAX_CREATIVE_SIZE,
            "test input must start under the cap"
        );

        let out = rewrite_creative_html(&settings, &input);

        assert!(
            out.is_empty(),
            "should reject a creative whose rewritten output exceeds the cap (got {} bytes)",
            out.len()
        );
    }

    #[test]
    fn inline_rewrite_strips_base_elements() {
        let mut settings = crate::test_support::tests::create_test_settings();
        settings.auction.sanitize_creatives = false;
        settings.auction.rewrite_creatives = true;
        let html = r#"<html><head><base href="https://third-party.example/"></head><body><img src="https://cdn.example/ad.png"></body></html>"#;

        let processed = super::process_inline_auction_creative(
            &settings,
            "https://news.publisher.example",
            html,
        );

        assert!(
            !processed.contains("<base"),
            "should strip <base> from inline creatives too: {processed}"
        );
    }

    #[test]
    fn process_auction_creative_rejects_oversized_markup_in_every_mode() {
        // The 1 MiB per-creative cap is a delivery invariant independent of the
        // sanitize/rewrite flags: oversized markup fails closed everywhere.
        let oversized = format!("<div>{}</div>", "a".repeat(super::MAX_CREATIVE_SIZE + 1));
        for (sanitize, rewrite) in [(false, false), (true, false), (false, true), (true, true)] {
            let mut settings = crate::test_support::tests::create_test_settings();
            settings.auction.sanitize_creatives = sanitize;
            settings.auction.rewrite_creatives = rewrite;

            let processed = process_auction_creative(&settings, &oversized);

            assert!(
                processed.is_empty(),
                "should reject oversized creative with sanitize={sanitize} rewrite={rewrite}"
            );
        }
    }

    #[test]
    fn rewrites_lazy_img_data_src_and_data_srcset() {
        let settings = crate::test_support::tests::create_test_settings();
        let html = r#"
          <img data-src="https://cdn.example/lazy.png">
          <img data-srcset="https://cdn.example/img-1x.png 1x, //cdn.example/img-2x.png 2x, /local/img.png 1x">
        "#;
        let out = rewrite_creative_html(&settings, html);
        assert!(out.contains(&format!(
            "data-src=\"{}/first-party/proxy?tsurl=",
            settings.publisher.effective_public_origin()
        )));
        assert!(out.matches("/first-party/proxy?tsurl=").count() >= 1);
        // relative candidate remains
        assert!(out.contains("/local/img.png 1x"));
    }

    #[test]
    fn proxy_if_abs_respects_exclude_domains() {
        let mut settings = crate::test_support::tests::create_test_settings();
        settings.rewrite.exclude_domains = vec![
            "trusted-cdn.example.com".to_owned(),
            "*.publisher.example.org".to_owned(),
        ];

        for excluded in [
            "https://trusted-cdn.example.com/lib.js",
            "//trusted-cdn.example.com/lib.js",
            "https://publisher.example.org/cdn.js",
            "//cdnjs.publisher.example.org/lib.js",
        ] {
            assert_eq!(
                proxy_if_abs(
                    &settings,
                    excluded,
                    &settings.publisher.effective_public_origin()
                ),
                None,
                "should leave excluded URL `{excluded}` unproxied"
            );
        }
        for proxied in [
            "https://other-cdn.example.com/lib.js",
            "//other-cdn.example.com/lib.js",
            "https://notpublisher.example.org/lib.js",
        ] {
            assert!(
                proxy_if_abs(
                    &settings,
                    proxied,
                    &settings.publisher.effective_public_origin()
                )
                .is_some_and(|url| {
                    url.starts_with(&format!(
                        "{}/first-party/proxy?tsurl=",
                        settings.publisher.effective_public_origin()
                    ))
                }),
                "should proxy non-excluded URL `{proxied}`"
            );
        }
    }

    #[test]
    fn unparseable_absolute_url_is_left_byte_identical() {
        let settings = crate::test_support::tests::create_test_settings();
        let html = "<img src='https://example.com invalid/x'>";

        let out = rewrite_creative_html(&settings, html);

        assert!(
            out.contains(html),
            "should leave an unparseable absolute URL untouched, including its quoting: {out}"
        );
    }

    #[test]
    fn unparseable_absolute_click_url_is_left_byte_identical() {
        let settings = crate::test_support::tests::create_test_settings();
        let html = "<a href='https://example.com invalid/x'>x</a>";

        let out = rewrite_creative_html(&settings, html);

        assert!(
            out.contains(html),
            "should leave an unparseable click URL untouched, including its quoting: {out}"
        );
        assert!(
            !out.contains("data-tsclick"),
            "should not mark an unparseable link for the click guard: {out}"
        );
    }

    #[test]
    fn exclude_domains_match_case_insensitively_in_the_rewrite_pass() {
        let mut settings = crate::test_support::tests::create_test_settings();
        settings
            .rewrite
            .exclude_domains
            .extend(["Landing.Example.com", "CDN.example.com"].map(str::to_owned));
        let html = r#"<a href="https://landing.example.com/page">x</a><img src="https://cdn.example.com/ad.png">"#;

        let out = rewrite_creative_html(&settings, html);

        assert!(
            out.contains(r#"<a href="https://landing.example.com/page">"#),
            "should leave a link raw when its host matches a mixed-case entry: {out}"
        );
        assert!(
            out.contains(r#"<img src="https://cdn.example.com/ad.png">"#),
            "should leave an asset raw when its host matches a mixed-case entry: {out}"
        );
    }

    const ALLOWLIST_LISTED: &[&str] = &[
        "https://assets.example.com/a.css",
        "https://assets.example.com/p1.png",
        "https://assets.example.com/p1-2x.png",
        "https://assets.example.com/a.js",
        "https://assets.example.com/i.css",
        "https://assets.example.com/bg.png",
        "https://assets.example.com/set.png",
        "https://assets.example.com/img.png",
        "https://assets.example.com/lazy.png",
        "https://assets.example.com/s1.png",
        "https://assets.example.com/v.mp4",
        "https://assets.example.com/o.swf",
        "https://assets.example.com/e.swf",
        "https://assets.example.com/btn.png",
        "https://assets.example.com/icon.svg",
        "https://assets.example.com/sprite.svg",
        "https://assets.example.com/frame.html",
        "https://assets.example.com/inline.png",
    ];

    const ALLOWLIST_OFF_LIST: &[&str] = &[
        "https://cdn.example.net/a.css",
        "https://cdn.example.net/p2.png",
        "https://cdn.example.net/a.js",
        "https://cdn.example.net/i.css",
        "https://cdn.example.net/bg.png",
        "https://cdn.example.net/set.png",
        "https://cdn.example.net/img.png",
        "https://cdn.example.net/lazy.png",
        "https://cdn.example.net/s2.png",
        "https://cdn.example.net/v.mp4",
        "https://cdn.example.net/o.swf",
        "https://cdn.example.net/e.swf",
        "https://cdn.example.net/btn.png",
        "https://cdn.example.net/icon.svg",
        "https://cdn.example.net/sprite.svg",
        "https://cdn.example.net/frame.html",
        "https://cdn.example.net/inline.png",
    ];

    const ALLOWLIST_CREATIVE: &str = r#"<html><head>
<link rel="stylesheet" href="https://assets.example.com/a.css">
<link rel="stylesheet" href="https://cdn.example.net/a.css">
<link rel="preload" as="image" href="https://assets.example.com/p1.png" imagesrcset="https://cdn.example.net/p2.png 1x, https://assets.example.com/p1-2x.png 2x">
<script src="https://assets.example.com/a.js"></script>
<script src="https://cdn.example.net/a.js"></script>
<style>
@import "https://assets.example.com/i.css";
@import "https://cdn.example.net/i.css";
.a { background: url(https://assets.example.com/bg.png); }
.b { background: url(https://cdn.example.net/bg.png); }
.c { background-image: image-set("https://assets.example.com/set.png" 1x, "https://cdn.example.net/set.png" 2x); }
</style>
</head><body>
<img src="https://assets.example.com/img.png" data-src="https://assets.example.com/lazy.png" srcset="https://assets.example.com/s1.png 1x, https://cdn.example.net/s2.png 2x">
<img src="https://cdn.example.net/img.png" data-src="https://cdn.example.net/lazy.png">
<video src="https://assets.example.com/v.mp4"></video>
<video src="https://cdn.example.net/v.mp4"></video>
<object data="https://assets.example.com/o.swf"></object>
<object data="https://cdn.example.net/o.swf"></object>
<embed src="https://assets.example.com/e.swf">
<embed src="https://cdn.example.net/e.swf">
<input type="image" src="https://assets.example.com/btn.png">
<input type="image" src="https://cdn.example.net/btn.png">
<svg><image href="https://assets.example.com/icon.svg"></image><use xlink:href="https://assets.example.com/sprite.svg"></use></svg>
<svg><image href="https://cdn.example.net/icon.svg"></image><use xlink:href="https://cdn.example.net/sprite.svg"></use></svg>
<iframe src="https://assets.example.com/frame.html"></iframe>
<iframe src="https://cdn.example.net/frame.html"></iframe>
<div style="background: url(https://assets.example.com/inline.png)"></div>
<div style="background: url(https://cdn.example.net/inline.png)"></div>
<a href="https://landing.example.net/offer">Offer</a>
<map><area href="https://landing.example.org/area" alt="Area"></map>
</body></html>"#;

    fn encoded_tsurl(url: &str) -> String {
        format!(
            "tsurl={}",
            url::form_urlencoded::byte_serialize(url.as_bytes()).collect::<String>()
        )
    }

    fn allowlist_settings() -> crate::settings::Settings {
        let mut settings = crate::test_support::tests::create_test_settings();
        settings.rewrite.include_domains = vec!["*.example.com".to_owned()];
        settings
    }

    fn assert_allowlist_applied(label: &str, out: &str) {
        for listed in ALLOWLIST_LISTED {
            assert!(
                out.contains(&encoded_tsurl(listed)),
                "{label}: should proxy listed URL `{listed}`: {out}"
            );
        }
        for off_list in ALLOWLIST_OFF_LIST {
            assert!(
                !out.contains(&encoded_tsurl(off_list)),
                "{label}: should not proxy off-list URL `{off_list}`: {out}"
            );
            assert!(
                out.contains(off_list),
                "{label}: should keep off-list URL `{off_list}` raw: {out}"
            );
        }
        for landing in [
            "https://landing.example.net/offer",
            "https://landing.example.org/area",
        ] {
            assert!(
                out.contains(&format!("/first-party/click?{}", encoded_tsurl(landing))),
                "{label}: should wrap click `{landing}` regardless of include_domains: {out}"
            );
        }
        assert_eq!(
            out.matches("data-tsclick=").count(),
            2,
            "{label}: should mark both click-through links"
        );
    }

    #[test]
    fn include_domains_limit_asset_rewriting_on_every_html_path() {
        let settings = allowlist_settings();

        assert_allowlist_applied(
            "auction",
            &rewrite_creative_html(&settings, ALLOWLIST_CREATIVE),
        );
        assert_allowlist_applied(
            "inline",
            &rewrite_inline_creative_html(&settings, "https://www.example.com", ALLOWLIST_CREATIVE),
        );
        assert_allowlist_applied(
            "proxied",
            &rewrite_proxied_html(&settings, ALLOWLIST_CREATIVE),
        );
    }

    #[test]
    fn include_domains_limit_css_body_rewriting() {
        let settings = allowlist_settings();
        let css = r#"@import "https://assets.example.com/i.css";
@import "https://cdn.example.net/i.css";
.a { background: url(https://assets.example.com/bg.png); }
.b { background: url(https://cdn.example.net/bg.png); }"#;

        let out = rewrite_css_body(&settings, css).expect("should rewrite CSS body");

        for listed in [
            "https://assets.example.com/i.css",
            "https://assets.example.com/bg.png",
        ] {
            assert!(
                out.contains(&encoded_tsurl(listed)),
                "should proxy listed CSS URL `{listed}`: {out}"
            );
        }
        for off_list in [
            "https://cdn.example.net/i.css",
            "https://cdn.example.net/bg.png",
        ] {
            assert!(
                out.contains(off_list) && !out.contains(&encoded_tsurl(off_list)),
                "should keep off-list CSS URL `{off_list}` raw: {out}"
            );
        }
    }

    // `imagesrcset` is rewritten only by the `[imagesrcset]` handler. When the
    // `link[href]` handler also rewrote it, the inline path's absolute proxy
    // URLs were proxied a second time.
    #[test]
    fn inline_link_imagesrcset_is_proxied_once() {
        let settings = crate::test_support::tests::create_test_settings();
        let html = r#"<link rel="preload" as="image" href="https://assets.example.com/p.png" imagesrcset="https://assets.example.com/p.png 1x">"#;

        let out = rewrite_inline_creative_html(&settings, "https://publisher.example.com", html);

        let imagesrcset = out
            .split("imagesrcset=\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .expect("should keep an imagesrcset attribute");
        assert_eq!(
            imagesrcset.matches("tsurl=").count(),
            1,
            "should proxy the imagesrcset candidate exactly once: {imagesrcset}"
        );
    }

    #[test]
    fn root_relative_link_imagesrcset_is_proxied_once() {
        let settings = crate::test_support::tests::create_test_settings();
        let html = r#"<link rel="preload" as="image" href="https://assets.example.com/p.png" imagesrcset="https://assets.example.com/p.png 1x">"#;

        for (label, out) in [
            ("auction", rewrite_creative_html(&settings, html)),
            ("proxied", rewrite_proxied_html(&settings, html)),
        ] {
            let imagesrcset = out
                .split("imagesrcset=\"")
                .nth(1)
                .and_then(|rest| rest.split('"').next())
                .expect("should keep an imagesrcset attribute");
            assert_eq!(
                imagesrcset.matches("tsurl=").count(),
                1,
                "{label}: should proxy the imagesrcset candidate exactly once: {imagesrcset}"
            );
        }
    }

    #[test]
    fn host_in_both_lists_is_left_alone() {
        let mut settings = allowlist_settings();
        settings.rewrite.exclude_domains = vec!["assets.example.com".to_owned()];
        let html = ALLOWLIST_CREATIVE.replace(
            "</body>",
            r#"<a href="https://assets.example.com/landing">Excluded</a></body>"#,
        );

        for (label, out) in [
            ("auction", rewrite_creative_html(&settings, &html)),
            (
                "inline",
                rewrite_inline_creative_html(&settings, "https://www.example.com", &html),
            ),
            ("proxied", rewrite_proxied_html(&settings, &html)),
        ] {
            assert!(
                !out.contains("tsurl=https%3A%2F%2Fassets.example.com"),
                "{label}: should not rewrite any URL on a host in both lists: {out}"
            );
            for listed in ALLOWLIST_LISTED {
                assert!(
                    out.contains(listed),
                    "{label}: should keep `{listed}` raw when its host is also excluded: {out}"
                );
            }
            assert!(
                out.contains(r#"<a href="https://assets.example.com/landing">Excluded</a>"#),
                "{label}: should leave an excluded click-through link raw: {out}"
            );
            assert_eq!(
                out.matches("data-tsclick=").count(),
                2,
                "{label}: should wrap only the two links on hosts that are not excluded: {out}"
            );
        }
    }

    #[test]
    fn rewrite_html_excludes_blacklisted_domains() {
        let mut settings = crate::test_support::tests::create_test_settings();
        settings.rewrite.exclude_domains = vec!["trusted-cdn.example.com".to_owned()];

        let html = r#"
            <img src="https://trusted-cdn.example.com/logo.png">
            <img src="//trusted-cdn.example.com/protocol-relative.png">
            <img src="https://other-cdn.example.com/banner.jpg">
        "#;

        let out = rewrite_creative_html(&settings, html);

        // Excluded domain should NOT be rewritten
        assert!(out.contains(r#"src="https://trusted-cdn.example.com/logo.png"#));

        assert!(
            out.contains(r#"src="//trusted-cdn.example.com/protocol-relative.png""#),
            "excluded protocol-relative URL should remain direct: {out}"
        );

        // Non-excluded domain SHOULD be rewritten
        assert!(out.contains("/first-party/proxy?tsurl="));
        assert!(out.contains("other-cdn.example.com"));
    }

    #[test]
    fn rewrite_srcset_excludes_blacklisted_domains() {
        let mut settings = crate::test_support::tests::create_test_settings();
        settings.rewrite.exclude_domains = vec!["trusted.example.com".to_owned()];

        let html = r#"
            <img srcset="https://trusted.example.com/img-1x.png 1x, https://cdn.example.com/img-2x.png 2x">
        "#;

        let out = rewrite_creative_html(&settings, html);

        // Excluded domain should remain as-is
        assert!(out.contains("https://trusted.example.com/img-1x.png 1x"));

        // Non-excluded should be proxied
        assert!(out.contains("/first-party/proxy?tsurl="));
        assert!(out.contains("cdn.example.com"));
    }

    #[test]
    fn rewrite_style_urls_excludes_blacklisted_domains() {
        let mut settings = crate::test_support::tests::create_test_settings();
        settings.rewrite.exclude_domains = vec!["fonts.googleapis.com".to_owned()];

        let html = "
            <style>
                @font-face {
                    font-family: 'Test';
                    src: url(https://fonts.googleapis.com/font.woff2);
                }
                body {
                    background: url(https://cdn.example.com/bg.png);
                }
            </style>
        ";

        let out = rewrite_creative_html(&settings, html);

        // Excluded domain should remain unchanged
        assert!(out.contains("url(https://fonts.googleapis.com/font.woff2)"));

        // Non-excluded should be proxied
        assert!(out.contains("/first-party/proxy?tsurl="));
        assert!(out.contains("cdn.example.com"));
    }

    #[test]
    fn rewrite_click_urls_excludes_blacklisted_domains() {
        let mut settings = crate::test_support::tests::create_test_settings();
        settings.rewrite.exclude_domains = vec!["trusted-landing.example.com".to_owned()];

        let html = r#"
            <a href="https://trusted-landing.example.com/page">Trusted Link</a>
            <a href="https://advertiser.example.com/landing">Ad Link</a>
        "#;

        let out = rewrite_creative_html(&settings, html);

        // Excluded domain should NOT be rewritten to first-party click
        assert!(out.contains(r#"href="https://trusted-landing.example.com/page"#));
        // The excluded link should NOT have data-tsclick since it wasn't rewritten
        assert!(
            !out.contains(r#"<a href="https://trusted-landing.example.com/page" data-tsclick="#)
        );

        // Non-excluded should be rewritten and SHOULD have data-tsclick
        assert!(out.contains("/first-party/click?tsurl="));
        assert!(out.contains("advertiser.example.com"));
        assert!(out.contains(&format!(
            "data-tsclick=\"{}/first-party/click",
            settings.publisher.effective_public_origin()
        )));
    }

    #[test]
    fn creative_runtime_stamps_normalized_origin_for_documents_and_fragments() {
        for configured in [
            None,
            Some("HTTPS://ADS.PUBLISHER.EXAMPLE:443"),
            Some("https://ads.publisher.example:8443"),
        ] {
            let mut settings = crate::test_support::tests::create_test_settings();
            settings.publisher.public_origin = configured.map(str::to_owned);
            settings
                .publisher
                .normalize()
                .expect("should normalize publisher settings");
            let origin = settings.publisher.effective_public_origin();
            for markup in ["<body>ad</body>", "<p>ad</p>"] {
                let output = rewrite_creative_html(&settings, markup);
                let expected = format!(
                    "<script src=\"{origin}/static/tsjs=tsjs-unified.min.js\" id=\"trustedserver-js\" data-ts-public-origin=\"{origin}\"></script>"
                );
                assert_eq!(
                    output.matches(&expected).count(),
                    1,
                    "should stamp the same configured origin used for the creative runtime source"
                );
            }
        }
    }

    #[test]
    fn inline_origin_resolution_preserves_signatures_and_query_order() {
        let clear = "https://cdn.example.com:9443/ad.png?b=two+words&a=1&a=2#fragment";
        let expected_signed_target = "https://cdn.example.com:9443/ad.png?b=two+words&a=1&a=2";
        for configured in [None, Some("https://ads.publisher.example:8443")] {
            let mut settings = crate::test_support::tests::create_test_settings();
            settings.publisher.public_origin = configured.map(str::to_owned);
            for request_origin in [
                "",
                "http://localhost:7676",
                "https://forwarded.publisher.example:8443",
            ] {
                let expected_origin = if request_origin.is_empty() {
                    settings.publisher.effective_public_origin()
                } else {
                    request_origin.to_owned()
                };
                let output = rewrite_inline_creative_html(
                    &settings,
                    request_origin,
                    &format!("<img src=\"{clear}\"><a href=\"{clear}\">ad</a>"),
                );
                for (attribute, path) in [
                    ("src", "/first-party/proxy"),
                    ("href", "/first-party/click"),
                ] {
                    let value = output
                        .split(&format!("{attribute}=\""))
                        .nth(1)
                        .expect("should emit attribute")
                        .split('"')
                        .next()
                        .expect("should close attribute");
                    let decoded = html_escape::decode_html_entities(value);
                    let parsed = url::Url::parse(&decoded).expect("should emit absolute URL");
                    assert_eq!(
                        parsed.origin().ascii_serialization(),
                        expected_origin,
                        "should retain inline origin precedence and empty fallback"
                    );
                    assert_eq!(parsed.path(), path, "should use the selected endpoint");
                    let pairs = parsed.query_pairs().collect::<Vec<_>>();
                    assert_eq!(
                        pairs
                            .iter()
                            .map(|(key, _)| key.as_ref())
                            .collect::<Vec<_>>(),
                        ["tsurl", "b", "a", "a", "tstoken"],
                        "should preserve target ordering and duplicates"
                    );
                    assert_eq!(
                        pairs[0].1, "https://cdn.example.com:9443/ad.png",
                        "should remove query and fragment from tsurl"
                    );
                    assert_eq!(
                        pairs[4].1,
                        crate::http_util::compute_encrypted_sha256_token(
                            &settings,
                            expected_signed_target,
                        ),
                        "should sign the unchanged target, not the chosen origin"
                    );
                }
                assert!(
                    !output.contains("trustedserver-js"),
                    "should preserve the inline runtime omission"
                );
            }
        }
    }

    #[test]
    fn generated_first_party_urls_use_public_origin() {
        let mut settings = crate::test_support::tests::create_test_settings();
        settings.publisher.public_origin = Some("https://ads.publisher.example:8443".to_string());

        let proxy = build_proxy_url(
            &settings,
            "https://cdn.example.com/ad.png?campaign=1",
            &settings.publisher.effective_public_origin(),
        );
        let click = build_click_url(
            &settings,
            "https://advertiser.example.com/landing",
            &settings.publisher.effective_public_origin(),
        );
        for generated in [&proxy, &click] {
            let parsed = url::Url::parse(generated).expect("should build an absolute URL");
            assert_eq!(
                parsed.origin().ascii_serialization(),
                "https://ads.publisher.example:8443"
            );
        }

        let out = rewrite_creative_html(
            &settings,
            r#"<body><img src="https://cdn.example.com/ad.png" srcset="https://cdn.example.com/ad-2x.png 2x" style="background:url(https://cdn.example.com/bg.png)"><a href="https://advertiser.example.com/landing">ad</a></body>"#,
        );
        assert!(out.contains("https://ads.publisher.example:8443/first-party/proxy?"));
        assert!(out.contains("https://ads.publisher.example:8443/first-party/click?"));
        assert_eq!(
            out.matches("https://ads.publisher.example:8443/first-party/proxy?")
                .count(),
            3,
            "should qualify resource, srcset, and CSS rewrites"
        );
        assert!(out.contains("https://ads.publisher.example:8443/static/tsjs="));
        assert!(!out.contains(&settings.publisher.origin_url));
        assert!(!out.contains(&format!(
            "https://{}/first-party",
            settings.publisher.domain
        )));

        let fragment = rewrite_creative_html(&settings, "<p>Body-less creative</p>");
        assert_eq!(
            fragment
                .matches("https://ads.publisher.example:8443/static/tsjs=")
                .count(),
            1,
            "should inject the absolute runtime once into a body-less creative"
        );
    }

    #[test]
    fn generated_first_party_urls_fall_back_to_publisher_domain() {
        let settings = crate::test_support::tests::create_test_settings();
        let proxy = build_proxy_url(
            &settings,
            "https://cdn.example.com/ad.png",
            &settings.publisher.effective_public_origin(),
        );
        assert!(proxy.starts_with(&format!(
            "https://{}/first-party/proxy?",
            settings.publisher.domain
        )));
    }

    // ── sanitize_creative_html tests ────────────────────────────────────────

    #[test]
    fn sanitize_passes_safe_static_markup() {
        let html = r#"<div><img src="https://example.com/ad.png" alt="ad"><a href="https://example.com">click</a></div>"#;
        let out = sanitize_creative_html(html);
        assert!(out.contains("<img"), "should preserve img tag");
        assert!(
            out.contains("https://example.com/ad.png"),
            "should preserve safe src"
        );
        assert!(
            out.contains("https://example.com"),
            "should preserve safe href"
        );
    }

    #[test]
    fn sanitize_removes_script_tag() {
        let html = r#"<div>ad content</div><script>alert("xss")</script>"#;
        let out = sanitize_creative_html(html);
        assert!(!out.contains("<script"), "should remove script element");
        assert!(!out.contains("alert"), "should remove script content");
        assert!(out.contains("ad content"), "should preserve safe content");
    }

    #[test]
    fn sanitize_preserves_iframe_element_and_src() {
        let html = r#"<div>ad</div><iframe src="https://evil.example/"></iframe>"#;
        let out = sanitize_creative_html(html);
        assert!(out.contains("<iframe"), "should preserve iframe element");
        assert!(
            out.contains("https://evil.example/"),
            "should preserve safe iframe src"
        );
        assert!(out.contains("ad"), "should preserve safe content");
    }

    #[test]
    fn sanitize_removes_object_and_embed() {
        let html = r#"<object data="https://evil.example/swf"></object><embed src="evil.swf">"#;
        let out = sanitize_creative_html(html);
        assert!(!out.contains("<object"), "should remove object element");
        assert!(!out.contains("<embed"), "should remove embed element");
    }

    #[test]
    fn sanitize_removes_form_element() {
        let html = r#"<form action="https://evil.example/steal"><input name="cc"></form>"#;
        let out = sanitize_creative_html(html);
        assert!(!out.contains("<form"), "should remove form element");
    }

    #[test]
    fn sanitize_removes_meta_and_base() {
        let html = r#"<meta http-equiv="refresh" content="0;url=https://evil.example/"><base href="https://evil.example/">"#;
        let out = sanitize_creative_html(html);
        assert!(!out.contains("<meta"), "should remove meta element");
        assert!(!out.contains("<base"), "should remove base element");
    }

    #[test]
    fn sanitize_strips_on_event_attributes() {
        let html = r#"<img src="/track.png" onerror="alert(1)" onload="evil()">"#;
        let out = sanitize_creative_html(html);
        assert!(!out.contains("onerror"), "should strip onerror attribute");
        assert!(!out.contains("onload"), "should strip onload attribute");
        assert!(out.contains("<img"), "should preserve img element");
    }

    #[test]
    fn sanitize_strips_javascript_href() {
        let html = r#"<a href="javascript:alert(1)">click</a>"#;
        let out = sanitize_creative_html(html);
        assert!(
            !out.contains("javascript:"),
            "should strip javascript: href"
        );
        assert!(out.contains("click"), "should preserve link text");
    }

    #[test]
    fn sanitize_strips_vbscript_src() {
        let html = r#"<img src="vbscript:MsgBox(1)">"#;
        let out = sanitize_creative_html(html);
        assert!(!out.contains("vbscript:"), "should strip vbscript: src");
    }

    #[test]
    fn sanitize_strips_data_uri_src() {
        let html = r#"<img src="data:text/html,<script>alert(1)</script>">"#;
        let out = sanitize_creative_html(html);
        assert!(!out.contains("data:text/html"), "should strip data: src");
    }

    #[test]
    fn sanitize_strips_dangerous_data_src_attribute() {
        // data-src is used by lazy-loaders; dangerous URI schemes must be stripped.
        let html = r#"<img data-src="javascript:alert(1)" alt="ad">"#;
        let out = sanitize_creative_html(html);
        assert!(
            !out.contains("javascript:"),
            "should strip javascript: in data-src"
        );
    }

    #[test]
    fn sanitize_strips_dangerous_srcset_leading_entry() {
        // A javascript: URI at the start of srcset must be stripped.
        let html =
            r#"<img srcset="javascript:alert(1) 1x, https://cdn.example/img.png 2x" alt="ad">"#;
        let out = sanitize_creative_html(html);
        assert!(
            !out.contains("srcset"),
            "should remove srcset with leading dangerous URL"
        );
        assert!(
            !out.contains("javascript:"),
            "should strip javascript: from srcset"
        );
    }

    #[test]
    fn sanitize_strips_dangerous_srcset_non_leading_entry() {
        // A javascript: URI that is NOT the first entry must also be stripped.
        // This was the gap in the previous starts_with-only check.
        let html =
            r#"<img srcset="https://cdn.example/small.png 1x, javascript:alert(1) 2x" alt="ad">"#;
        let out = sanitize_creative_html(html);
        assert!(
            !out.contains("srcset"),
            "should remove srcset with non-leading dangerous URL"
        );
        assert!(
            !out.contains("javascript:"),
            "should strip javascript: from non-leading srcset entry"
        );
    }

    #[test]
    fn sanitize_preserves_safe_srcset() {
        // A fully safe srcset must be preserved.
        let html = r#"<img srcset="https://cdn.example/small.png 1x, https://cdn.example/large.png 2x" alt="ad">"#;
        let out = sanitize_creative_html(html);
        assert!(out.contains("srcset"), "should preserve safe srcset");
        assert!(
            out.contains("small.png"),
            "should preserve first srcset URL"
        );
        assert!(
            out.contains("large.png"),
            "should preserve second srcset URL"
        );
    }

    #[test]
    fn sanitize_strips_dangerous_imagesrcset_on_source() {
        // <source> is not in the element removal list, so imagesrcset must be
        // sanitized by the attribute handler. <link imagesrcset> is already
        // covered by link removal, but <source> is not.
        let html = r#"<picture><source imagesrcset="javascript:alert(1) 1x" /></picture>"#;
        let out = sanitize_creative_html(html);
        assert!(
            !out.contains("imagesrcset"),
            "should strip dangerous imagesrcset attribute"
        );
        assert!(
            !out.contains("javascript:"),
            "should not contain javascript: after stripping imagesrcset"
        );
        assert!(
            out.contains("<source"),
            "should preserve the source element"
        );
    }

    #[test]
    fn sanitize_strips_dangerous_imagesrcset_non_leading_entry() {
        // A dangerous URI that is NOT the first entry must also be caught.
        let html = r#"<picture><source imagesrcset="https://cdn.example/img.png 1x, javascript:alert(1) 2x" /></picture>"#;
        let out = sanitize_creative_html(html);
        assert!(
            !out.contains("imagesrcset"),
            "should remove imagesrcset with non-leading dangerous URL"
        );
    }

    #[test]
    fn sanitize_preserves_safe_imagesrcset() {
        let html = r#"<picture><source imagesrcset="https://cdn.example/img-1x.png 1x, https://cdn.example/img-2x.png 2x" /></picture>"#;
        let out = sanitize_creative_html(html);
        assert!(
            out.contains("imagesrcset"),
            "should preserve safe imagesrcset"
        );
        assert!(
            out.contains("img-1x.png"),
            "should preserve first candidate"
        );
        assert!(
            out.contains("img-2x.png"),
            "should preserve second candidate"
        );
    }

    #[test]
    fn sanitize_strips_data_svg_imagesrcset() {
        // data:image/svg+xml can embed script — must be rejected even though it
        // starts with "data:image/". Mirrors sanitize_strips_data_svg_src coverage
        // for imagesrcset.
        let html = r#"<picture><source imagesrcset="data:image/svg+xml,<svg onload=alert(1)> 1x" /></picture>"#;
        let out = sanitize_creative_html(html);
        assert!(
            !out.contains("imagesrcset"),
            "should strip data:image/svg imagesrcset"
        );
        assert!(
            !out.contains("data:image/svg"),
            "should not contain svg data URI after stripping"
        );
    }

    #[test]
    fn sanitize_strips_dangerous_inline_style() {
        let html = r#"<div style="background:expression(alert(1))">ad</div>"#;
        let out = sanitize_creative_html(html);
        assert!(
            !out.contains("expression("),
            "should strip expression() in style"
        );
        assert!(out.contains("ad"), "should preserve element content");
    }

    #[test]
    fn sanitize_strips_javascript_in_style() {
        let html = r#"<div style="background:javascript:alert(1)">ad</div>"#;
        let out = sanitize_creative_html(html);
        assert!(
            !out.contains("javascript:"),
            "should strip javascript: in style"
        );
    }

    #[test]
    fn sanitize_preserves_safe_inline_style() {
        let html = r#"<div style="color:red;font-size:14px">styled ad</div>"#;
        let out = sanitize_creative_html(html);
        assert!(out.contains("style="), "should preserve safe inline style");
        assert!(out.contains("color:red"), "should preserve style value");
    }

    #[test]
    fn sanitize_preserves_mailto_href() {
        let html = r#"<a href="mailto:contact@example.com">email</a>"#;
        let out = sanitize_creative_html(html);
        assert!(
            out.contains("mailto:contact@example.com"),
            "should preserve mailto href"
        );
    }

    #[test]
    fn sanitize_passes_through_empty_input() {
        let out = sanitize_creative_html("");
        assert_eq!(out, "", "should return empty string unchanged");
    }

    #[test]
    fn sanitize_removes_link_element() {
        let html = r#"<link rel="stylesheet" href="https://evil.example/evil.css">"#;
        let out = sanitize_creative_html(html);
        assert!(!out.contains("<link"), "should remove link element");
    }

    #[test]
    fn sanitize_removes_style_element() {
        // <style> blocks can carry CSS expressions, @import, and url() payloads.
        // Treated the same as <link>: stripped entirely.
        let html = "<div>ad</div><style>div { background: expression(alert(1)) }</style>";
        let out = sanitize_creative_html(html);
        assert!(!out.contains("<style"), "should remove style element");
        assert!(
            !out.contains("expression("),
            "should remove style element content"
        );
        assert!(out.contains("ad"), "should preserve safe content");
    }

    #[test]
    fn sanitize_removes_style_element_with_at_import() {
        let html = r#"<p>ad</p><style>@import url("https://evil.example/exfil.css")</style>"#;
        let out = sanitize_creative_html(html);
        assert!(!out.contains("<style"), "should remove style element");
        assert!(!out.contains("@import"), "should remove @import content");
    }

    #[test]
    fn sanitize_strips_on_event_attributes_case_insensitive() {
        // on* matching must be case-insensitive: ONCLICK, OnClick, etc.
        let html = r#"<div ONCLICK="alert(1)" OnMouseOver="evil()">ad</div>"#;
        let out = sanitize_creative_html(html);
        assert!(
            !out.to_ascii_lowercase().contains("onclick"),
            "should strip ONCLICK"
        );
        assert!(
            !out.to_ascii_lowercase().contains("onmouseover"),
            "should strip OnMouseOver"
        );
        assert!(out.contains("ad"), "should preserve element content");
    }

    #[test]
    fn sanitize_strips_javascript_in_action_and_formaction() {
        let html = r#"<form action="javascript:steal()"><button formaction="javascript:also()">go</button></form>"#;
        let out = sanitize_creative_html(html);
        // form is fully removed; button survives but formaction is stripped
        assert!(
            !out.contains("javascript:"),
            "should strip javascript: URIs"
        );
    }

    #[test]
    fn sanitize_strips_javascript_in_background_and_poster() {
        let html = r#"<table background="javascript:xss()"><video poster="javascript:xss()"></video></table>"#;
        let out = sanitize_creative_html(html);
        assert!(
            !out.contains("javascript:"),
            "should strip javascript: in background and poster"
        );
    }

    #[test]
    fn sanitize_strips_javascript_in_xlink_href() {
        let html = r#"<svg><use xlink:href="javascript:alert(1)"/></svg>"#;
        let out = sanitize_creative_html(html);
        assert!(
            !out.contains("javascript:"),
            "should strip javascript: in xlink:href"
        );
    }

    #[test]
    fn sanitize_strips_whitespace_padded_dangerous_uri() {
        // Dangerous URIs may have leading whitespace before the scheme.
        let html = r#"<a href="  javascript:alert(1)">click</a>"#;
        let out = sanitize_creative_html(html);
        assert!(
            !out.contains("javascript:"),
            "should strip whitespace-padded javascript: href"
        );
    }

    #[test]
    fn sanitize_preserves_data_image_src() {
        // Safe raster formats must pass through unchanged.
        for mime in &[
            "image/png",
            "image/jpeg",
            "image/gif",
            "image/webp",
            "image/avif",
        ] {
            let html = format!(r#"<img src="data:{mime};base64,AAAA">"#);
            let out = sanitize_creative_html(&html);
            assert!(
                out.contains(&format!("data:{mime};base64,")),
                "should preserve data:{mime} src"
            );
        }
    }

    #[test]
    fn sanitize_strips_data_svg_src() {
        // data:image/svg+xml can embed <script> and event handlers — must be stripped.
        let html = r#"<img src="data:image/svg+xml,<svg onload='alert(1)'/>">ad</img>"#;
        let out = sanitize_creative_html(html);
        assert!(
            !out.contains("data:image/svg+xml"),
            "should strip data:image/svg+xml src"
        );
    }

    #[test]
    fn sanitize_strips_data_application_href() {
        // data:application/* can carry JS payloads and must be stripped.
        let html = r#"<a href="data:application/javascript,alert(1)">click</a>"#;
        let out = sanitize_creative_html(html);
        assert!(
            !out.contains("data:application/"),
            "should strip data:application href"
        );
    }

    #[test]
    fn sanitize_strips_data_text_in_style_url() {
        // data:text/* inside a CSS url() value can carry executable HTML — must be stripped.
        let html =
            r#"<div style="background: url('data:text/html,<script>xss</script>')">ad</div>"#;
        let out = sanitize_creative_html(html);
        assert!(
            !out.contains("data:text/"),
            "should strip data:text/ in style url()"
        );
    }

    #[test]
    fn sanitize_strips_data_svg_in_style_url() {
        // data:image/svg+xml inside a CSS url() can execute JS — must be stripped.
        let html =
            r#"<div style="background: url('data:image/svg+xml,<svg onload=alert(1)>')">ad</div>"#;
        let out = sanitize_creative_html(html);
        assert!(
            !out.contains("data:image/svg"),
            "should strip data:image/svg in style url()"
        );
    }

    #[test]
    fn sanitize_returns_empty_string_when_over_size_limit() {
        // Inputs exceeding MAX_CREATIVE_SIZE must be rejected (fail closed).
        let large = "A".repeat(super::MAX_CREATIVE_SIZE + 1);
        let out = sanitize_creative_html(&large);
        assert_eq!(out, "", "should reject oversized input with empty string");
    }
}
