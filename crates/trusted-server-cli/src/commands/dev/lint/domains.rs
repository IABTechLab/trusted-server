//! `ts dev lint domains` — URL-host linter.
//!
//! Design: docs/superpowers/specs/2026-05-18-check-domains-design.md

use core::error::Error;
use core::ops::ControlFlow;
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeSet, HashSet};
use std::env;
use std::fs;
use std::io::{self, ErrorKind};
use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};
use std::str::from_utf8;
use std::sync::OnceLock;

use derive_more::Display;
use error_stack::{Report, ResultExt as _};
use gix::ObjectId;
use gix::diff::Rewrites;
use gix::diff::blob::{Algorithm, Diff, InternedInput};
use gix::index::entry::Mode as IndexEntryMode;
use gix::index::entry::Stage;
use gix::object::tree::EntryKind;
use gix::object::tree::diff::Change;
use regex::Regex;
use serde::Serialize;
use serde_json::json;
use url::Url;

use crate::commands::dev::lint::{DomainsArgs, OutputFormat};
use crate::error::CliError;
use crate::output::{write_json, write_stderr_line, write_stdout_line};

/// Integration proxies and loopback hosts that must match exactly.
/// Subdomains are NOT allowed (e.g., `anything.api.privacy-center.org`
/// is disallowed). See spec §"Exact-match hosts" for the policy.
pub const EXACT_HOSTS: &[&str] = &[
    // Loopback
    "127.0.0.1",
    "::1",
    "localhost",
    // didomi
    "api.privacy-center.org",
    "sdk.privacy-center.org",
    // sourcepoint
    "cdn.privacy-mgmt.com",
    // lockr
    "aim.loc.kr",
    "identity.loc.kr",
    // datadome
    "js.datadome.co",
    "api-js.datadome.co",
    // aps / Amazon
    "aax.amazon-adsystem.com",
    "aax-events.amazon-adsystem.com",
    // permutive
    "api.permutive.com",
    "secure-signals.permutive.app",
    "cdn.permutive.com",
    // Google Tag Manager / Analytics
    "www.googletagmanager.com",
    "www.google-analytics.com",
    "analytics.google.com",
    // adserver mock
    "securepubads.g.doubleclick.net",
    "origin-mocktioneer.cdintel.com",
    // Prebid CDN
    "cdn.prebid.org",
    // Fastly platform
    "api.fastly.com",
    // Identity provider kind defaults (ec/provider_defaults.rs): the fixed
    // vendor lookup endpoints of the `id5` and `liveintent` kinds.
    "api.id5-sync.com",
    "idx.liadm.com",
];

/// Hosts where exact match AND any subdomain (`*.host`) is allowed.
/// See spec §"Subdomain-permitting hosts" and §"Allowlist
/// Maintenance Policy" for the bar to add an entry here.
pub const SUBDOMAIN_HOSTS: &[&str] = &[
    // IANA RFC 2606 reserved
    "example.com",
    "example.net",
    "example.org",
    // Permutive: runtime host is {organization_id}.edge.permutive.app
    "edge.permutive.app",
];

/// Well-known documentation and specification sources. Exact-match,
/// allowed in every scanned file. See spec §"Reference / doc hosts"
/// for the curated list (seeded from a sampling; expected to grow
/// during Stage 1 doc cleanup).
pub const REFERENCE_HOSTS: &[&str] = &[
    // Git / GitHub
    "github.com",
    "docs.github.com",
    "help.github.com",
    "token.actions.githubusercontent.com",
    // Git commit conventions
    "chris.beams.io",
    // Rust
    "docs.rs",
    "doc.rust-lang.org",
    "crates.io",
    // Web / W3C standards
    "www.w3.org",
    "schema.org",
    // Versioning / changelogs
    "semver.org",
    "keepachangelog.com",
    // IAB Tech Lab
    "iab.com",
    "iabtechlab.com",
    "iabtechlab.github.io",
    "iabeurope.github.io",
    // GitHub CLI: canonical verification command documentation.
    "cli.github.com",
    // Specs (supply chain)
    "in-toto.io",
    "rslstandard.org",
    // SLSA: canonical provenance predicate in the release verification guide.
    "slsa.dev",
    // SPDX: canonical document predicate in the release verification guide.
    "spdx.dev",
    // Specs (other)
    "webassembly.org",
    // Fastly docs
    "www.fastly.com",
    "developer.fastly.com",
    "manage.fastly.com",
    // Cloudflare docs
    "developers.cloudflare.com",
    // Vendor docs
    "docs.datadome.co",
    "docs.prebid.org",
    // Tooling docs
    "vitepress.dev",
    "playwright.dev",
    "testcontainers.com",
    "grafana.com",
    "docsearch.algolia.com",
];

/// IANA RFC 2606 reserved TLDs. Any host ending in one of these is allowed.
pub const RESERVED_TLDS: &[&str] = &[".example", ".test", ".invalid", ".localhost"];

/// Errors raised by the domains linter.
#[derive(Debug, Display)]
pub enum DomainsLintError {
    /// Opening the git repository failed.
    #[display("failed to open git repository")]
    OpenRepo,
    /// Reading the git index failed.
    #[display("failed to read git index")]
    Index,
    /// Computing a blob or tree diff failed.
    #[display("failed to compute diff")]
    Diff,
    /// A git reference could not be resolved.
    #[display("failed to resolve reference `{_0}`")]
    Reference(String),
    /// No merge-base exists between the base ref and HEAD.
    #[display("failed to compute merge-base of `{base}` and HEAD")]
    MergeBase {
        /// The base reference that was requested.
        base: String,
    },
    /// A file could not be read.
    #[display("failed to read file `{}`", _0.display())]
    ReadFile(PathBuf),
    /// An explicitly-named path does not exist.
    #[display("path not found: `{}`", _0.display())]
    PathNotFound(PathBuf),
    /// An explicitly-named path could not be read for permission reasons.
    #[display("permission denied reading `{}`", _0.display())]
    PermissionDenied(PathBuf),
    /// Failure writing a warning to stderr (broken pipe, etc.).
    ///
    /// Used by the in-module [`warn`] helper so collectors can call
    /// [`crate::output::write_stderr_line`] and still return
    /// `Report<DomainsLintError>` consistently.
    #[display("I/O error writing warning to stderr")]
    WriteWarning,
}

impl Error for DomainsLintError {}

/// In-module warning helper.
///
/// Wraps the CLI's [`crate::output::write_stderr_line`] (which
/// returns `Report<CliError>`) so callers inside `domains` can stay
/// on `Report<DomainsLintError>` without inventing custom `?`
/// conversions at every call site.
///
/// # Errors
///
/// Returns [`DomainsLintError::WriteWarning`] if writing to stderr
/// fails (e.g., a broken pipe).
fn warn(msg: impl Into<String>) -> Result<(), Report<DomainsLintError>> {
    write_stderr_line(msg.into()).change_context(DomainsLintError::WriteWarning)
}

/// Normalise an extracted URL host: strip bracketed-IPv6 `[ ]`,
/// drop any trailing FQDN dot, and lowercase. Pure function; no I/O.
fn normalise_host(raw: &str) -> String {
    let trimmed = raw
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.');
    trimmed.to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalises_dns_and_ip_spellings() {
        let cases: &[(&str, &str)] = &[
            ("EXAMPLE.COM", "example.com"),
            ("Foo.Example.Com", "foo.example.com"),
            ("[::1]", "::1"),
            ("[2001:DB8::1]", "2001:db8::1"),
            ("test.com", "test.com"),
            ("127.0.0.1", "127.0.0.1"),
            ("example.com.", "example.com"),
            ("Example.Com.", "example.com"),
        ];
        for &(input, expected) in cases {
            assert_eq!(
                normalise_host(input),
                expected,
                "{input:?}: should produce the expected result"
            );
        }
    }
}

/// Decide whether a normalised host is allowed.
///
/// Order: per-line suppression set, reserved-TLD suffix, exact match
/// against [`EXACT_HOSTS`] and [`REFERENCE_HOSTS`], then the subdomain
/// rule against [`SUBDOMAIN_HOSTS`].
fn is_allowed(host: &str, suppressed_on_line: &HashSet<String>) -> bool {
    if suppressed_on_line.contains(host) {
        return true;
    }
    if RESERVED_TLDS.iter().any(|t| host.ends_with(t)) {
        return true;
    }
    if EXACT_HOSTS.contains(&host) {
        return true;
    }
    if REFERENCE_HOSTS.contains(&host) {
        return true;
    }
    if SUBDOMAIN_HOSTS
        .iter()
        .any(|e| host == *e || host.ends_with(&format!(".{e}")))
    {
        return true;
    }
    false
}

#[cfg(test)]
mod allow_check_tests {
    use super::*;

    #[test]
    fn allowlist_respects_exact_subdomain_and_reference_rules() {
        let unsuppressed = HashSet::new();
        for (host, allowed) in [
            ("api.fastly.com", true),
            ("127.0.0.1", true),
            ("v2.api.fastly.com", false),
            ("anything.api.privacy-center.org", false),
            ("example.com", true),
            ("foo.example.com", true),
            ("a.b.example.com", true),
            ("example.net", true),
            ("assets.example.net", true),
            ("example.com.evil.com", false),
            ("notexample.com", false),
            ("testlight.example", true),
            ("something.test", true),
            ("thing.invalid", true),
            ("my.localhost", true),
            ("github.com", true),
            ("docs.rs", true),
            ("slsa.dev", true),
            ("spdx.dev", true),
            ("cli.github.com", true),
            ("unapproved.slsa.dev", false),
            ("other.github.com", false),
            ("test.com", false),
            ("1.2.3.4", false),
            ("192.168.1.1", false),
        ] {
            assert_eq!(
                is_allowed(host, &unsuppressed),
                allowed,
                "{host}: should enforce the normal allowlist"
            );
        }
        let suppressed = HashSet::from(["evil.com".to_owned()]);
        assert!(
            is_allowed("evil.com", &suppressed),
            "per-line override: should allow the explicitly suppressed host"
        );
    }
}

/// Characters that can form a URL authority (host and optional port)
/// as browsers and resolvers read it.
///
/// This is a *delimiter* class, not an allow-list: the authority runs
/// to the first character that genuinely ends it in a URL or in
/// surrounding source (`/`, `?`, `#`, whitespace, quotes, brackets,
/// backslash, and the like). An allow-list of "host-ish" characters
/// stops early on anything it forgot -- an IDNA-mapped symbol, a
/// percent escape -- and hands the allowlist a prefix of the real
/// host, so the full token is taken here and judged after
/// canonicalisation by [`canonical_host`].
///
/// For the same reason the class holds only characters that end an
/// authority for *every* reader of the line. `!`, `$`, `&`, `=`, `*`,
/// `;`, `,`, `(`, and `)` are not among them: the WHATWG parser accepts
/// all of them inside a hostname, so
/// `https://github.com!unapproved.internal/` and
/// `https://example.com;unapproved.internal/` name hosts a browser will
/// really resolve. Terminating on them handed the allowlist the
/// `github.com` / `example.com` prefix and passed the URL.
///
/// `'` is the exception, and it is a terminator despite being legal in a
/// hostname. Leaving it out of the class let one match run past the end
/// of its own string and consume the *next* URL's scheme:
/// `['https://example.com','https://unapproved.internal']` captured
/// `example.com','https:` as a single authority. Trimming at the quote
/// afterwards recovered `example.com`, but `captures_iter` cannot
/// revisit input an earlier match already consumed, so the second host
/// was never examined at all -- a silent false negative, which is the
/// one outcome this linter must not have. A URL inside a quoted string
/// cannot contain the quote anyway, so terminating there loses nothing
/// real.
///
/// What remains are the characters that genuinely cannot be in a host
/// (`/`, `?`, `#`, whitespace, `<`, `>`, `|`, `\`, `"`, backtick) plus
/// the bracket and brace pairs. `[` and `]` are kept because the URL
/// parser rejects them outright outside an IPv6 literal, which the
/// regex captures with a dedicated branch. `{` and `}` are kept because
/// they enclose interpolation rather than appearing in hosts: dropping
/// them turned every `format!("https://{host}{path}")` in the workspace
/// into a violation (measured: 115 new false positives across a
/// full-repo scan, against 3 real hosts recovered).
///
/// The characters that were removed are instead trimmed from the *end*
/// of a capture by [`trim_trailing_source_punctuation`], which is where
/// source punctuation lands, so an embedded one still reaches the
/// allowlist while a trailing one does not become part of the host.
///
/// The inner text of that class (no enclosing brackets), so callers can
/// splice it into either a negated or a positive character class.
const AUTHORITY_TERMINATOR_INNER: &str = r#"/?\#\s"'`{}\[\]<>|\\"#;

/// Optional RFC 3986 `userinfo@` prefix, as an inner regex fragment.
///
/// Skipping this span is what makes the captured authority the real one
/// rather than a deceiving `user@` part: without it,
/// `https://github.com@test.example/path` extracts the allowlisted
/// `github.com` and misses `test.example`.
///
/// The span stops at the characters that close a source string, so it
/// cannot reach out of the URL token it belongs to and swallow a later
/// field. `{"url":"https://192.0.2.1","email":"a@example.com"}` used to
/// match through `","email":"a@` and check only the allowlisted
/// `example.com`, hiding the IP address entirely.
const USERINFO_INNER: &str = r#"(?:[^/?\s#"'`<>\\]+@)?"#;

/// Regex for absolute `http(s)://` URLs. Captures the whole authority
/// (bracketed IPv6, or a host that starts with a letter or digit so
/// placeholders like `https://...` are rejected) for
/// [`canonical_host`] to parse; matching never stops early inside a
/// host.
///
/// [`USERINFO_INNER`] skips any RFC 3986 `userinfo@` prefix so the
/// captured authority is the real one, not a deceiving `user@` part.
///
/// The bracketed branch admits `.` as well as hex and `:` so an IPv6
/// literal with an embedded IPv4 part -- `https://[::ffff:192.0.2.1]/`
/// -- is captured and left for the URL parser to validate and
/// canonicalise. A hex-and-colon-only branch skipped those URLs
/// outright, since the other branch cannot begin with `[`.
fn absolute_url_regex() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(&format!(
            r"(?i)https?://{USERINFO}(\[[0-9a-fA-F:.]+\]|[^{TERM}]+)",
            USERINFO = USERINFO_INNER,
            TERM = AUTHORITY_TERMINATOR_INNER
        ))
        .expect("should compile absolute URL regex")
    })
}

/// Undo JSON's optional solidus escape so `https:\/\/host` is seen as
/// the URL it decodes to.
fn unescape_solidus(line: &str) -> Cow<'_, str> {
    if line.contains("\\/") {
        Cow::Owned(line.replace("\\/", "/"))
    } else {
        Cow::Borrowed(line)
    }
}

/// Strip a leading `*.` wildcard label from a captured authority.
///
/// `*` is legal in a WHATWG hostname, so it cannot terminate the
/// authority capture without reopening the prefix bypass. A leading
/// `*.` in source is a config pattern rather than a host, though:
/// `"https://*.googletagmanager.com"` names the allowlisted host it
/// patterns over, and reporting it verbatim flagged a string the
/// allowlist already covers. Judging the wildcard by the host it
/// expands to also keeps `*.disallowed.test` reportable.
///
/// Only a leading label is stripped; a `*` elsewhere in the authority
/// stays, so `github.com*unapproved.internal` is still reported whole.
fn strip_wildcard_label(authority: &str) -> &str {
    authority.strip_prefix("*.").unwrap_or(authority)
}

/// Punctuation trimmed from the end of a captured authority.
///
/// Every one of these is legal inside a WHATWG hostname, so none can
/// terminate the authority capture without handing the allowlist a
/// prefix of the real host. In source, though, they overwhelmingly
/// appear *after* a URL rather than inside one:
///
/// - `$` opens a `${...}` interpolation whose brace stops the capture,
///   leaving the `$` stranded (`http://127.0.0.1:${PORT}`).
/// - `)` closes a Markdown link or a call (`[docs](https://a.example)`).
/// - `,` and `;` separate list items and statements.
/// - `(` and `*` round out the pairs so a trailing one is not read as
///   part of the host.
///
/// Trimming is deliberately restricted to the *end* of the capture: an
/// occurrence inside the authority is preserved and still reaches the
/// allowlist, so `example.com;unapproved.internal` is reported whole
/// and the prefix bypass stays closed.
const TRAILING_SOURCE_PUNCTUATION: &[char] = &['$', '#', '*', '(', ')', ',', ';', '!', '&', '='];

/// Trim trailing source punctuation from a captured authority.
///
/// See [`TRAILING_SOURCE_PUNCTUATION`] for why each character is
/// admitted into the capture and then removed here rather than being
/// treated as a terminator.
///
/// `'` needs no handling here: it is an [`AUTHORITY_TERMINATOR_INNER`]
/// character, so a capture never contains one. An earlier revision cut
/// the authority at the first quote instead of terminating there, which
/// left the regex free to run past the end of its own string and swallow
/// the next URL's scheme.
fn trim_trailing_source_punctuation(authority: &str) -> &str {
    authority.trim_end_matches(TRAILING_SOURCE_PUNCTUATION)
}

/// Reduce a captured authority to the canonical hostname a browser
/// would connect to: percent-decoded, IDNA-mapped to ASCII,
/// lowercased, port dropped, brackets and trailing dot stripped. An
/// authority the WHATWG parser rejects is reported as written rather
/// than trimmed to an allowlisted prefix.
fn canonical_host(authority: &str) -> String {
    let authority = strip_wildcard_label(trim_trailing_source_punctuation(authority));
    let parsed = Url::parse(&format!("http://{authority}"));
    match parsed.as_ref().ok().and_then(Url::host_str) {
        Some(host) => normalise_host(host),
        None => normalise_host(authority),
    }
}

/// Extract and normalise every host from absolute URLs on `line`.
///
/// The scheme itself marks these as URLs, so an authority that merely
/// fails to parse is still reported as written (a bare prefix would be
/// worse). Only tokens with no alphanumeric start -- `https://...` and
/// friends -- are dropped as placeholders.
fn extract_absolute_hosts(line: &str) -> Vec<String> {
    let line = unescape_solidus(line);
    absolute_url_regex()
        .captures_iter(&line)
        .filter_map(|c| c.get(1).map(|m| canonical_host(m.as_str())))
        .filter(|host| host.chars().any(char::is_alphanumeric))
        .collect()
}

#[cfg(test)]
mod absolute_url_tests {
    use super::*;

    #[test]
    fn extracts_absolute_hosts_from_source_text() {
        let cases: &[(&str, &[&str])] = &[
            ("see https://example.com/path here", &["example.com"]),
            ("dial http://[::1]:8080/", &["::1"]),
            ("HTTPS://Example.COM/x", &["example.com"]),
            (
                "see [a](https://github.com/x) and [b](https://example.com/y)",
                &["github.com", "example.com"],
            ),
            ("https://example.com:8080/path", &["example.com"]),
            (r#"{"url": "https:\/\/partner.com\/v1"}"#, &["partner.com"]),
            ("see https://example.com. Then", &["example.com"]),
            ("https://example.com:", &["example.com"]),
            (
                "const a = \"https://[::ffff:192.0.2.1]/\";",
                &["::ffff:c000:201"],
            ),
            ("https://[::ffff:127.0.0.1]/", &["::ffff:7f00:1"]),
            (
                "u('https://service.\u{6d4b}\u{8bd5}').href",
                &["service.xn--0zwm56d"],
            ),
            (
                "https://service.\u{6d4b}\u{8bd5}/path",
                &["service.xn--0zwm56d"],
            ),
            ("https://github.com%zz/x", &["github.com%zz"]),
            ("see https://... for an example", &[]),
            ("\"https://example.com\",", &["example.com"]),
            ("(https://example.com)", &["example.com"]),
            ("<https://example.com>", &["example.com"]),
            (
                "see [the console](https://example.com) for details",
                &["example.com"],
            ),
            (
                r#"let hosts = ["https://example.com", "x"];"#,
                &["example.com"],
            ),
            ("let u = \"https://example.com\";", &["example.com"]),
            (
                "expect(new URL('https://example.com').href).toBe(x)",
                &["example.com"],
            ),
            (
                "expect(u('https://example.com')).toBeDefined()",
                &["example.com"],
            ),
        ];
        for &(input, expected) in cases {
            assert_eq!(
                extract_absolute_hosts(input),
                expected,
                "{input:?}: should produce the expected result"
            );
        }
    }

    /// Regression for the userinfo-bypass: an allowlisted host placed
    /// in the userinfo position must not hide the real authority.
    #[test]
    fn userinfo_bypass_extracts_real_host() {
        assert_eq!(
            extract_absolute_hosts("fetch(\"https://github.com@test.com/path\")"),
            vec!["test.com"]
        );
        // user:password@host form
        assert_eq!(
            extract_absolute_hosts("fetch(\"https://user:pw@evil.example/path\")"),
            vec!["evil.example"]
        );
        // Multiple @ in userinfo — last @ is the authority boundary.
        assert_eq!(
            extract_absolute_hosts("fetch(\"https://a@b@c.evil/path\")"),
            vec!["c.evil"]
        );
    }

    /// The authority must be canonicalised as a whole: every form
    /// below resolves to a host under `evil.com`, and a prefix match
    /// on `github.com` would have let each one through.
    #[test]
    fn lookalike_authorities_are_canonicalised_not_prefix_matched() {
        for (input, expected) in [
            ("https://github.com.evil.com/x", "github.com.evil.com"),
            ("https://github.com%2eevil.com/x", "github.com.evil.com"),
            ("https://github.com%2Eevil.com/x", "github.com.evil.com"),
            ("https://GITHUB.COM%2Eevil.com/x", "github.com.evil.com"),
            (
                "https://github.com\u{3002}evil.com/x",
                "github.com.evil.com",
            ),
            (
                "https://github.com\u{FF0E}evil.com/x",
                "github.com.evil.com",
            ),
            ("https://github.com_evil.com/x", "github.com_evil.com"),
            (
                "https://example.com;unapproved.internal/",
                "example.com;unapproved.internal",
            ),
            (
                "https://example.com,unapproved.internal/",
                "example.com,unapproved.internal",
            ),
            (
                "https://example.com(unapproved.internal/",
                "example.com(unapproved.internal",
            ),
            (
                "https://example.com)unapproved.internal/",
                "example.com)unapproved.internal",
            ),
            (
                "https://github.com!unapproved.internal/path",
                "github.com!unapproved.internal",
            ),
            (
                "https://github.com$unapproved.internal/path",
                "github.com$unapproved.internal",
            ),
            (
                "https://github.com&unapproved.internal/path",
                "github.com&unapproved.internal",
            ),
            (
                "https://github.com=unapproved.internal/path",
                "github.com=unapproved.internal",
            ),
            (
                "https://github.com*unapproved.internal/path",
                "github.com*unapproved.internal",
            ),
            // `%65vil` is `evil`: the authority starts with a percent escape, so a
            // first-character letter or digit requirement would miss it.
            (r#"const url = "https://%65vil.com/x";"#, "evil.com"),
            // The pile-of-poo symbol is `So`, outside any host-ish letter class.
            // Stopping there would report only the allowlisted prefix.
            (
                "const url = \"https://github.com\u{1F4A9}.com/x\";",
                "github.xn--com-md23b.com",
            ),
            // A dotless i looks like the allowlisted name in many fonts, so the host
            // must be reported as punycode.
            ("https://g\u{131}thub.com/x", "xn--gthub-n4a.com"),
        ] {
            assert_eq!(
                extract_absolute_hosts(input),
                vec![expected],
                "input: {input}"
            );
        }
    }

    /// Regression: the userinfo span must not reach past the end of the
    /// URL's own source string. It used to match through
    /// `","email":"a@` and check only the allowlisted `example.com`,
    /// hiding the IP address.
    #[test]
    fn userinfo_does_not_cross_source_string_boundary() {
        assert_eq!(
            extract_absolute_hosts(r#"{"url":"https://192.0.2.1","email":"a@example.com"}"#),
            vec!["192.0.2.1"]
        );
        assert_eq!(
            extract_absolute_hosts("const u = 'https://192.0.2.1'; const e = 'a@example.com';"),
            vec!["192.0.2.1"]
        );
        // A backtick template and an angle-bracketed attribute close
        // the span too.
        assert_eq!(
            extract_absolute_hosts("`https://192.0.2.1`, mail a@example.com"),
            vec!["192.0.2.1"]
        );
    }

    /// Regression: a match must not run past the end of its own source
    /// string. With `'` outside the terminator class the first capture
    /// swallowed the next URL's scheme
    /// (`example.com','https:`), and because `captures_iter` cannot
    /// revisit consumed input the second host was never examined -- the
    /// linter exited 0 on a disallowed host.
    #[test]
    fn consecutive_single_quoted_urls_are_all_examined() {
        assert_eq!(
            extract_absolute_hosts(
                "const urls = ['https://example.com','https://unapproved.internal'];"
            ),
            vec!["example.com", "unapproved.internal"]
        );
        // Every host in the list must be reported, not just the first.
        assert_eq!(
            extract_absolute_hosts(
                "const a = ['https://one.internal','https://two.internal','https://three.internal'];"
            ),
            vec!["one.internal", "two.internal", "three.internal"]
        );
        // Double quotes were already safe; keep them that way.
        assert_eq!(
            extract_absolute_hosts(
                "const b = [\"https://one.internal\",\"https://two.internal\"];"
            ),
            vec!["one.internal", "two.internal"]
        );
        // Mixed quoting styles on one line.
        assert_eq!(
            extract_absolute_hosts("const c = ['https://one.internal', \"https://two.internal\"];"),
            vec!["one.internal", "two.internal"]
        );
    }

    /// A `$` or `*` that opens source interpolation or a config
    /// wildcard is not part of the host, but one inside the authority
    /// still is -- otherwise trimming would reopen the prefix bypass.
    #[test]
    fn interpolation_and_wildcard_prefixes_do_not_become_hosts() {
        // `${...}`: the capture stops at `{`, stranding the `$`.
        assert_eq!(
            extract_absolute_hosts("await ready(`http://127.0.0.1:${ORIGIN_PORT}`);"),
            vec!["127.0.0.1"]
        );
        assert_eq!(
            extract_absolute_hosts("`http://publisher.example${RENDER_PATH}`"),
            vec!["publisher.example"]
        );
        // A leading `*.` is a config pattern for the host it expands to.
        assert_eq!(
            extract_absolute_hosts(r#"let u = "https://*.unapproved.internal";"#),
            vec!["unapproved.internal"]
        );
        // But neither trim may swallow an interior character.
        assert_eq!(
            extract_absolute_hosts("https://github.com$unapproved.internal/path"),
            vec!["github.com$unapproved.internal"]
        );
        assert_eq!(
            extract_absolute_hosts("https://github.com*unapproved.internal/path"),
            vec!["github.com*unapproved.internal"]
        );
    }
}

/// Regex for protocol-relative `//host/...` URLs. The `//` must be
/// preceded by a boundary character (start-of-line, whitespace,
/// quote, paren, `=`, `<`, `>`, `{`, `,`, `[`, `]`, backtick) — but
/// NOT `:`, which would double-match the `//` in an absolute URL.
/// [`USERINFO_INNER`] skips any RFC 3986 userinfo so a deceiving
/// `//user@evil.example` pattern reports `evil.example`, not `user`.
/// The authority takes the same two branches as absolute URLs --
/// bracketed IPv6, or a run up to the first
/// [`AUTHORITY_TERMINATOR_INNER`] character -- and the dotted
/// TLD-like suffix that filters out code comment dividers is applied
/// afterwards, by [`is_reportable_host`], where an address literal can
/// be recognised instead.
fn protocol_relative_regex() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(&format!(
            r#"(?i)(?:^|[\s"'(=<>{{,\[\]`])//{USERINFO}(\[[0-9a-fA-F:.]+\]|[^{TERM}]+)"#,
            USERINFO = USERINFO_INNER,
            TERM = AUTHORITY_TERMINATOR_INNER
        ))
        .expect("should compile protocol-relative URL regex")
    })
}

/// Whether a canonical host is an IP address literal rather than a
/// name.
///
/// [`normalise_host`] has already stripped the brackets from an IPv6
/// literal, so the IPv6 form arrives here bare.
fn is_address_literal(host: &str) -> bool {
    host.parse::<IpAddr>().is_ok()
}

/// Whether a canonical host is a real registrable name rather than a
/// code-comment divider or a placeholder.
///
/// The protocol-relative pattern cannot demand a dotted suffix while
/// matching: a trailing `\.[A-Za-z]{2,}` backtracks into an allowlisted
/// prefix when the real suffix is percent-encoded (`//github.com%2eevil%2ecom`
/// would report `github.com`). So the whole token is captured and the
/// dotted-suffix rule is applied here, to the canonical host, where
/// `%2e` has already become `.`.
///
/// Address literals are exempt from that rule and always reportable.
/// `//192.0.2.1/path` and `//[2001:db8::1]/path` are valid
/// protocol-relative URLs naming a direct endpoint, but an IPv4 address
/// has no alphabetic suffix and an IPv6 literal has no dot at all, so
/// the dotted-suffix filter dropped both -- letting exactly the kind of
/// hardcoded non-loopback endpoint this linter exists to catch pass
/// every scan mode.
///
/// An IDNA top-level domain is reportable too. Canonicalisation maps a
/// Unicode TLD to its punycode form, which carries `xn--` and so
/// contains hyphens and digits: an ASCII-alphabetic-only test discarded
/// it, and `//service.<unicode-tld>/path` and its
/// `//service.xn--<label>/path` spelling both passed every scan mode
/// while the same host prefixed with `https:` was correctly rejected.
fn is_reportable_host(host: &str) -> bool {
    if is_address_literal(host) {
        return true;
    }
    match host.rsplit_once('.') {
        Some((label, tld)) => {
            !label.is_empty()
                && tld.len() >= 2
                && (tld.chars().all(|c| c.is_ascii_alphabetic()) || tld.starts_with("xn--"))
                && host.chars().next().is_some_and(char::is_alphanumeric)
        }
        None => false,
    }
}

/// Extract and normalise every host from protocol-relative URLs.
fn extract_protocol_relative_hosts(line: &str) -> Vec<String> {
    let line = unescape_solidus(line);
    protocol_relative_regex()
        .captures_iter(&line)
        .filter_map(|c| c.get(1).map(|m| canonical_host(m.as_str())))
        .filter(|host| is_reportable_host(host))
        .collect()
}

#[cfg(test)]
mod protocol_relative_tests {
    use super::*;

    #[test]
    fn extracts_protocol_relative_hosts_from_source_text() {
        let cases: &[(&str, &[&str])] = &[
            (
                "src=\"//www.googletagmanager.com/gtm.js\"",
                &["www.googletagmanager.com"],
            ),
            ("//cdn.example.evil/foo", &["cdn.example.evil"]),
            ("`//cdn.example.evil/${path}`", &["cdn.example.evil"]),
            ("{\"src\": \"//cdn.example.evil/x\"}", &["cdn.example.evil"]),
            (
                "src=\"//example.com;unapproved.internal/x\"",
                &["example.com;unapproved.internal"],
            ),
            ("see [cdn](//cdn.example.evil) here", &["cdn.example.evil"]),
            // Accepted limitation: an email after a comment marker reads as a
            // protocol-relative URL with userinfo; suppress real emails per line.
            ("//support@test.com", &["test.com"]),
            (
                r#"{"src": "\/\/cdn.example.evil\/x"}"#,
                &["cdn.example.evil"],
            ),
            // The `//` follows `:`, which is not in the boundary class.
            ("http://foo.com/x", &[]),
            // The trailing TLD-like constraint filters a comment divider: its text
            // has no dotted suffix.
            ("// comment text", &[]),
        ];
        for &(input, expected) in cases {
            assert_eq!(
                extract_protocol_relative_hosts(input),
                expected,
                "{input:?}: should produce the expected result"
            );
        }
    }

    /// Regression: protocol-relative URLs naming an address literal
    /// were dropped -- IPv4 by the dotted alphabetic-suffix filter,
    /// IPv6 by the authority capture -- so a direct non-loopback
    /// endpoint passed every scan mode.
    #[test]
    fn extracts_address_literals() {
        assert_eq!(
            extract_protocol_relative_hosts("const c = \"//192.0.2.1/path\";"),
            vec!["192.0.2.1"]
        );
        assert_eq!(
            extract_protocol_relative_hosts("const d = \"//[2001:db8::1]/path\";"),
            vec!["2001:db8::1"]
        );
        // Loopback is extracted here and allowed later by `is_allowed`,
        // so extraction must not silently drop it either.
        assert_eq!(
            extract_protocol_relative_hosts("src=\"//127.0.0.1:8080/x\""),
            vec!["127.0.0.1"]
        );
        assert_eq!(
            extract_protocol_relative_hosts("src=\"//[::1]:8080/x\""),
            vec!["::1"]
        );
    }

    /// Regression: canonicalisation maps a Unicode TLD to punycode,
    /// whose `xn--` prefix carries hyphens and digits. An
    /// ASCII-alphabetic-only suffix test discarded it, so both
    /// spellings passed every scan mode while the `https:` form of the
    /// same host was correctly rejected.
    #[test]
    fn extracts_idna_top_level_domains() {
        let unicode =
            extract_protocol_relative_hosts("const d = \"//service.\u{6d4b}\u{8bd5}/path\";");
        assert_eq!(unicode, vec!["service.xn--0zwm56d"]);
        // The ASCII punycode spelling of the same host.
        assert_eq!(
            extract_protocol_relative_hosts("const d = \"//service.xn--0zwm56d/path\";"),
            vec!["service.xn--0zwm56d"]
        );
        // Both spellings must agree with the absolute form.
        assert_eq!(
            extract_absolute_hosts("const d = \"https://service.xn--0zwm56d/path\";"),
            unicode
        );
    }

    #[test]
    fn lookalike_authorities_are_canonicalised_not_prefix_matched() {
        for (input, expected) in [
            ("src=\"//github.com%2eevil.com/x\"", "github.com.evil.com"),
            (
                "src=\"//github.com\u{3002}evil.com/x\"",
                "github.com.evil.com",
            ),
            ("src=\"//github.com_evil.com/x\"", "github.com_evil.com"),
            (
                r#"const url = "//github.com%2eevil%2ecom/x";"#,
                "github.com.evil.com",
            ),
            (
                r#"{"src":"//192.0.2.1","email":"a@example.com"}"#,
                "192.0.2.1",
            ),
            ("src=\"//github.com@evil.example/x\"", "evil.example"),
        ] {
            assert_eq!(
                extract_protocol_relative_hosts(input),
                vec![expected],
                "input: {input}"
            );
        }
    }
}

/// Regex for the per-line suppression marker. The comment introducer
/// (`//`, `#`, `<!--`, or `*` + whitespace) must be preceded by
/// start-of-line or whitespace — this is what makes the marker
/// bypass-resistant against `allow-domain` substrings inside URLs.
fn suppression_marker_regex() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?im)(?:^|\s)(?://|\#|<!--|\*\s)\s*allow-domain:\s*([A-Za-z0-9.\-:\[\],\s]+?)(?:-->|$)",
        )
        .expect("should compile suppression marker regex")
    })
}

/// Result of parsing a line for a suppression marker.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct LineSuppression {
    /// Hosts listed in the marker (post-trim, lowercased).
    pub suppressed: HashSet<String>,
}

/// Parse the `allow-domain:` marker on `line`, if present. Splits the
/// captured host list on `,`, trims each entry, lowercases, and
/// drops empties.
fn parse_suppression_marker(line: &str) -> LineSuppression {
    let mut out = LineSuppression::default();
    let Some(caps) = suppression_marker_regex().captures(line) else {
        return out;
    };
    let Some(m) = caps.get(1) else {
        return out;
    };
    for host in m.as_str().split(',') {
        let host = host.trim();
        if !host.is_empty() {
            out.suppressed.insert(normalise_host(host));
        }
    }
    out
}

#[cfg(test)]
mod suppression_tests {
    use super::*;

    #[test]
    fn parses_only_comment_based_suppression_markers() {
        let cases: &[(&str, &[&str])] = &[
            (
                r#"let x = "https://evil.com"; // allow-domain: evil.com"#,
                &["evil.com"],
            ),
            ("<!-- allow-domain: test.com   -->", &["test.com"]),
            (
                r#"upstream = "https://evil.com"  # allow-domain: evil.com"#,
                &["evil.com"],
            ),
            (
                "// allow-domain: a.com ,  b.com , c.com",
                &["a.com", "b.com", "c.com"],
            ),
            (r#"fetch("https://evil.com/allow-domain")"#, &[]),
            (r#"let x = "https://allow-domain:8080/path";"#, &[]),
            (
                r#"fetch("https://[2001:db8::1]/x") // allow-domain: [2001:db8::1]"#,
                &["2001:db8::1"],
            ),
        ];
        for &(line, hosts) in cases {
            let expected: HashSet<_> = hosts.iter().map(|host| (*host).to_owned()).collect();
            assert_eq!(
                parse_suppression_marker(line).suppressed,
                expected,
                "{line:?}: should parse the expected suppressions"
            );
        }
    }
}

/// One reported violation on a scanned line.
#[derive(Debug, PartialEq, Eq)]
pub struct LineViolation {
    /// The disallowed host.
    pub host: String,
}

/// Result of scanning one source line.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct LineScanOutcome {
    /// Disallowed hosts found on the line (after suppression).
    pub violations: Vec<LineViolation>,
    /// Hosts the line's `allow-domain:` marker listed but that would
    /// not have been a violation anyway. The caller emits these as a
    /// stderr warning.
    pub unused_suppressions: Vec<String>,
}

/// Scan one source line; return violations and any unused
/// suppression-marker entries.
///
/// Composes [`parse_suppression_marker`], [`extract_absolute_hosts`],
/// [`extract_protocol_relative_hosts`], and [`is_allowed`].
#[must_use]
pub fn scan_line(line: &str) -> LineScanOutcome {
    let suppression = parse_suppression_marker(line);
    let mut hosts = extract_absolute_hosts(line);
    hosts.extend(extract_protocol_relative_hosts(line));

    // Deduplicate hosts while preserving first-occurrence order. An
    // `href` and a visible URL on the same line for the same host
    // should not be reported twice.
    {
        let mut seen: HashSet<String> = HashSet::new();
        hosts.retain(|h| seen.insert(h.clone()));
    }

    // Hosts that WOULD be flagged WITHOUT any suppression. A marker
    // entry that does not match one of these is "unused" — it
    // suppresses nothing and warrants a warning.
    let empty_suppression: HashSet<String> = HashSet::new();
    let disallowed_without_suppression: HashSet<&String> = hosts
        .iter()
        .filter(|h| !is_allowed(h, &empty_suppression))
        .collect();

    let mut unused: Vec<String> = suppression
        .suppressed
        .iter()
        .filter(|listed| {
            !disallowed_without_suppression
                .iter()
                .any(|h| h.as_str() == listed.as_str())
        })
        .cloned()
        .collect();
    unused.sort();

    let violations = hosts
        .into_iter()
        .filter(|h| !is_allowed(h, &suppression.suppressed))
        .map(|host| LineViolation { host })
        .collect();

    LineScanOutcome {
        violations,
        unused_suppressions: unused,
    }
}

#[cfg(test)]
mod scan_line_tests {
    use super::*;

    fn hosts(outcome: LineScanOutcome) -> Vec<String> {
        outcome
            .violations
            .into_iter()
            .map(|violation| violation.host)
            .collect()
    }

    #[test]
    fn scan_line_reports_each_unapproved_host_once_in_source_order() {
        let cases: &[(&str, &[&str])] = &[
            ("see https://example.com", &[]),
            ("see https://foo.example.com", &[]),
            ("see https://api.privacy-center.org", &[]),
            ("dial http://127.0.0.1:8080/", &[]),
            ("see https://github.com/x/y", &[]),
            ("see https://testlight.example", &[]),
            ("//www.googletagmanager.com/gtm.js", &[]),
            ("see https://test.com", &["test.com"]),
            ("see https://partner.com", &["partner.com"]),
            (
                r#"<a href="https://test.com">x</a><a href="https://partner.com">y</a>"#,
                &["test.com", "partner.com"],
            ),
            (
                r#"<a href="https://test.com">https://test.com</a>"#,
                &["test.com"],
            ),
            (r#"fetch("https://evil.com/allow-domain")"#, &["evil.com"]),
        ];
        for &(line, expected) in cases {
            assert_eq!(
                hosts(scan_line(line)),
                expected,
                "{line:?}: should report exactly the unapproved hosts"
            );
        }
    }

    #[test]
    fn scan_line_honors_matching_markers_and_warns_on_unused_hosts() {
        type Hosts<'a> = &'a [&'a str];
        let cases: &[(&str, Hosts<'_>, Hosts<'_>)] = &[
            ("https://evil.com // allow-domain: evil.com", &[], &[]),
            (
                "https://evil.com // allow-domain: other.com",
                &["evil.com"],
                &["other.com"],
            ),
            (
                r#"x = "https://evil.com"; y = "https://bad.org"; // allow-domain: evil.com, bad.org"#,
                &[],
                &[],
            ),
            (
                r#""https://evil.com" // allow-domain: evil.com, ghost.com"#,
                &[],
                &["ghost.com"],
            ),
            (
                r#" * fetch("https://evil.com") * allow-domain: evil.com"#,
                &[],
                &[],
            ),
            ("see https://example.com", &[], &[]),
            (
                "see https://example.com // allow-domain: example.com",
                &[],
                &["example.com"],
            ),
        ];
        for &(line, expected, unused) in cases {
            let outcome = scan_line(line);
            assert_eq!(
                outcome.unused_suppressions, unused,
                "{line:?}: should warn only about unused marker entries"
            );
            assert_eq!(
                hosts(outcome),
                expected,
                "{line:?}: should report every unsuppressed violation"
            );
        }
    }
}

// === Diff and path collectors (Phase 4) ===

/// One added line collected from a diff or file scan.
#[derive(Debug)]
pub(crate) struct DiffLine {
    /// Path for display and reporting. Built via
    /// `String::from_utf8_lossy` for non-UTF-8 sources.
    pub path: PathBuf,
    /// 1-based line number within the new-side file.
    pub line_no: usize,
    /// The line's text content.
    pub content: String,
}

/// File extensions whose contents are scanned. See spec
/// §"File extensions scanned".
const SCANNED_EXTENSIONS: &[&str] = &[
    "rs", "ts", "tsx", "js", "mjs", "cjs", "toml", "yml", "yaml", "json", "md", "css", "html",
];

/// Lockfile basenames excluded by exact match. See spec
/// §"Always excluded (paths)".
const EXCLUDED_LOCKFILES: &[&str] = &[
    "Cargo.lock",
    "package-lock.json",
    "pnpm-lock.yaml",
    "pnpm-lock.json",
    "yarn.lock",
    "npm-shrinkwrap.json",
];

/// Path components that exclude any path containing them.
const EXCLUDED_DIR_COMPONENTS: &[&str] = &["node_modules", "target", "dist", ".git", ".worktrees"];

/// The linter's own source, E2E test file, design spec, and
/// implementation plan, excluded so the intentionally disallowed
/// hosts in their allowlist constants, doc comments, fixtures, and
/// worked examples cannot self-flag. Nothing else is exempt: every
/// other document under `docs/` is subject to the Markdown policy.
/// This list and spec §"Always excluded (paths)" must stay in sync.
const SELF_EXCLUDED_PATHS: &[&str] = &[
    "crates/trusted-server-cli/src/commands/dev/lint/domains.rs",
    "crates/trusted-server-cli/tests/lint_domains_cli.rs",
    "docs/superpowers/specs/2026-05-18-check-domains-design.md",
    "docs/superpowers/plans/2026-05-18-ts-dev-lint-domains.md",
];

/// Whether a path should be scanned. Accepts either a repo-relative
/// path (with `/` separators) or an absolute path; the
/// `Path::ends_with` self-exclusion is component-aware so an
/// explicit-mode invocation like `ts dev lint domains
/// /abs/.../crates/trusted-server-cli/src/commands/dev/lint/domains.rs`
/// still skips the linter's own source file. See spec §"File extensions
/// scanned" and §"Always excluded (paths)".
fn path_is_scanned(rel_path: &str) -> bool {
    // Self-exclude. `Path::ends_with` matches whole path components,
    // so the suffix can be an absolute path or a repo-relative path
    // without false positives (e.g., `barcrates/.../domains.rs`).
    if SELF_EXCLUDED_PATHS
        .iter()
        .any(|p| Path::new(rel_path).ends_with(p))
    {
        return false;
    }
    // Excluded directory components (whole-segment match).
    let components: Vec<&str> = rel_path.split('/').collect();
    if components
        .iter()
        .any(|c| EXCLUDED_DIR_COMPONENTS.contains(c))
    {
        return false;
    }
    // `.claude/worktrees/` — two-segment exclusion.
    if components.windows(2).any(|w| w == [".claude", "worktrees"]) {
        return false;
    }
    // Publisher-capture HTML fixtures: the narrow
    // trusted-server-core/src/integrations/**/fixtures/** path.
    if rel_path.contains("crates/trusted-server-core/src/integrations/")
        && rel_path.contains("/fixtures/")
    {
        return false;
    }

    let basename = components.last().copied().unwrap_or("");
    // Excluded lockfiles (exact basename). Name comparisons below are
    // ASCII case-insensitive: macOS and Windows checkouts are
    // case-insensitive, so `README.MD` must not slip out of scope.
    if EXCLUDED_LOCKFILES
        .iter()
        .any(|lockfile| lockfile.eq_ignore_ascii_case(basename))
    {
        return false;
    }
    // Dockerfile and Dockerfile.* are scanned (no extension).
    if basename == "Dockerfile" || basename.starts_with("Dockerfile.") {
        return true;
    }
    // `.env*` files are scanned.
    if basename.starts_with(".env") {
        return true;
    }
    // Otherwise scan by extension.
    match basename.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => {
            SCANNED_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str())
        }
        _ => false,
    }
}

/// Read a blob's bytes from the object database.
fn read_blob(repo: &gix::Repository, id: ObjectId) -> Result<Vec<u8>, Report<DomainsLintError>> {
    let obj = repo
        .find_object(id)
        .change_context(DomainsLintError::Diff)?;
    Ok(obj.data.clone())
}

/// Compute the new-side added lines between two blob contents.
///
/// Returns `(1-based line number, content)` for every inserted line.
///
/// A non-UTF-8 new blob is treated as binary and skipped (empty result),
/// matching full-repo mode's binary skip — otherwise `from_utf8_lossy`
/// would fabricate line numbers and host matches from raw bytes.
fn added_lines(old: Option<&[u8]>, new: &[u8]) -> Vec<(usize, String)> {
    let Ok(new_text) = from_utf8(new) else {
        return Vec::new();
    };
    let new_text = new_text.to_owned();
    let old_text = old
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .unwrap_or_default();

    let input = InternedInput::new(old_text.as_str(), new_text.as_str());
    let diff = Diff::compute(Algorithm::Myers, &input);

    let new_lines: Vec<&str> = new_text.lines().collect();
    let mut out = Vec::new();
    for hunk in diff.hunks() {
        for token_idx in hunk.after.clone() {
            let content = new_lines
                .get(token_idx as usize)
                .copied()
                .unwrap_or("")
                .to_string();
            out.push((token_idx as usize + 1, content));
        }
    }
    out
}

/// Convert a raw byte path to a display `PathBuf`, lossy-decoding
/// non-UTF-8 bytes. Returns `(path, was_lossy)`.
fn bytes_to_pathbuf(raw: &[u8]) -> (PathBuf, bool) {
    match from_utf8(raw) {
        Ok(s) => (PathBuf::from(s), false),
        Err(_) => {
            let lossy = String::from_utf8_lossy(raw).into_owned();
            (PathBuf::from(&lossy), true)
        }
    }
}

/// Collect added lines staged in the index relative to the HEAD tree.
///
/// # Errors
///
/// Returns [`DomainsLintError`] if the repository, its index, or a
/// blob cannot be read.
pub(crate) fn staged_added_lines(
    repo_path: &Path,
) -> Result<Vec<DiffLine>, Report<DomainsLintError>> {
    let repo = gix::discover(repo_path).change_context(DomainsLintError::OpenRepo)?;

    // HEAD tree — or the empty tree on an unborn HEAD (fresh repo
    // with no commits), in which case every staged file is genuinely
    // added.
    let head_tree = match repo.head_commit() {
        Ok(commit) => {
            let tree_id = commit
                .tree_id()
                .change_context(DomainsLintError::OpenRepo)?
                .detach();
            repo.find_tree(tree_id)
                .change_context(DomainsLintError::OpenRepo)?
        }
        Err(_) => repo.empty_tree(),
    };

    // Materialise the index as a tree so we can use the same tree-vs-
    // tree diff machinery (with rename detection) as changed-vs mode.
    let index_tree_id = write_index_to_tree(&repo)?;
    let index_tree = repo
        .find_tree(index_tree_id)
        .change_context(DomainsLintError::Index)?;

    collect_added_from_trees(&repo, &head_tree, &index_tree)
}

/// Build an in-memory tree object from the current index and write it
/// to the object database. The returned `ObjectId` can be loaded as a
/// `gix::Tree` for tree-vs-tree diffing.
// NOTE: `editor.write()` persists a real tree object into `.git/objects`,
// so `--staged` writes one unreferenced (gc-able) tree per run, including
// on every pre-commit invocation. Nothing references it and `git gc`
// reclaims it, but a future move to a memory-backed ODB would keep the
// linter read-only. See spec §"Staged mode".
fn write_index_to_tree(repo: &gix::Repository) -> Result<ObjectId, Report<DomainsLintError>> {
    // Git points `GIT_INDEX_FILE` at a temporary index when it runs hooks
    // for `git commit -a` and `git commit -- <path>`; the commit being
    // created lives there, not in `<git dir>/index`. Honour it so the
    // hook inspects the commit it is gating rather than the old index.
    let index_path = env::var_os("GIT_INDEX_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| repo.index_path());
    let index = gix::index::File::at(
        index_path,
        repo.object_hash(),
        false,
        gix::index::decode::Options::default(),
    )
    .change_context(DomainsLintError::Index)?;
    let empty_tree_id = repo.empty_tree().id;
    let mut editor = repo
        .edit_tree(empty_tree_id)
        .change_context(DomainsLintError::Index)?;
    // Only resolved (stage 0) entries: during an unresolved merge the
    // index holds stages 1/2/3 for the same path, and `upsert` is keyed
    // on path, so admitting them would scan whichever side came last.
    for entry in index.entries() {
        if entry.stage() != Stage::Unconflicted || !entry.mode.contains(IndexEntryMode::FILE) {
            continue;
        }
        let kind = if entry.mode.contains(IndexEntryMode::FILE_EXECUTABLE) {
            EntryKind::BlobExecutable
        } else {
            EntryKind::Blob
        };
        let path = entry.path(&index);
        editor
            .upsert(path, kind, entry.id)
            .change_context(DomainsLintError::Index)?;
    }
    Ok(editor
        .write()
        .change_context(DomainsLintError::Index)?
        .detach())
}

/// Diff `old_tree` against `new_tree` with rename tracking and return
/// the added new-side lines for every Addition / Modification /
/// Rename. A rename diffs old-blob vs new-blob, so a pure rename adds
/// nothing, unless its source path was outside the scanned set: then
/// every line is newly in scope and the destination is diffed against
/// an empty source. Copies and Deletions are skipped.
///
/// Shared by [`staged_added_lines`] (HEAD-tree vs index-tree) and
/// [`changed_vs_added_lines`] (merge-base tree vs HEAD tree). Both
/// modes report non-UTF-8 paths lossily with a stderr warning
/// (full-repo mode skips them — see [`full_repo_lines`]).
fn collect_added_from_trees(
    repo: &gix::Repository,
    old_tree: &gix::Tree<'_>,
    new_tree: &gix::Tree<'_>,
) -> Result<Vec<DiffLine>, Report<DomainsLintError>> {
    // The gix tree-diff callback returns `Result<ControlFlow, E>` where
    // `E: Into<Box<dyn Error + Send + Sync>>`. `Report<DomainsLintError>`
    // does not satisfy that bound directly, so we capture the first
    // failure in a `RefCell` and break out of the traversal.
    let out: RefCell<Vec<DiffLine>> = RefCell::new(Vec::new());
    let deferred: RefCell<Option<Report<DomainsLintError>>> = RefCell::new(None);

    let mut platform = old_tree.changes().change_context(DomainsLintError::Diff)?;
    platform.options(|opts| {
        opts.track_rewrites(Some(Rewrites {
            copies: None,
            percentage: Some(0.5),
            limit: 1000,
            track_empty: false,
        }));
    });

    let traverse = platform.for_each_to_obtain_tree::<std::convert::Infallible>(
        new_tree,
        |change: Change<'_, '_, '_>| {
            let (raw_path, old_id, new_id) = match change {
                Change::Addition { location, id, .. } => (location, None, id.detach()),
                Change::Modification {
                    location,
                    previous_id,
                    id,
                    ..
                } => (location, Some(previous_id.detach()), id.detach()),
                Change::Rewrite {
                    location,
                    source_location,
                    source_id,
                    id,
                    copy: false,
                    ..
                } => {
                    let source_bytes: &[u8] = source_location.as_ref();
                    let (source_path, _) = bytes_to_pathbuf(source_bytes);
                    let old_id =
                        path_is_scanned(&source_path.to_string_lossy()).then(|| source_id.detach());
                    (location, old_id, id.detach())
                }
                Change::Rewrite { copy: true, .. } | Change::Deletion { .. } => {
                    return Ok(ControlFlow::Continue(()));
                }
            };

            let raw_bytes: &[u8] = raw_path.as_ref();
            let (path, was_lossy) = bytes_to_pathbuf(raw_bytes);
            let path_str = path.to_string_lossy();
            if !path_is_scanned(&path_str) {
                return Ok(ControlFlow::Continue(()));
            }
            if was_lossy
                && let Err(e) = warn(format!(
                    "warning: path is not valid UTF-8; displaying lossy: {}",
                    path.display()
                ))
            {
                *deferred.borrow_mut() = Some(e);
                return Ok(ControlFlow::Break(()));
            }

            let old_bytes = match old_id.map(|id| read_blob(repo, id)).transpose() {
                Ok(b) => b,
                Err(e) => {
                    *deferred.borrow_mut() = Some(e);
                    return Ok(ControlFlow::Break(()));
                }
            };
            let new_bytes = match read_blob(repo, new_id) {
                Ok(b) => b,
                Err(e) => {
                    *deferred.borrow_mut() = Some(e);
                    return Ok(ControlFlow::Break(()));
                }
            };

            let mut out_mut = out.borrow_mut();
            for (line_no, content) in added_lines(old_bytes.as_deref(), &new_bytes) {
                out_mut.push(DiffLine {
                    path: path.clone(),
                    line_no,
                    content,
                });
            }
            Ok(ControlFlow::Continue(()))
        },
    );
    traverse.change_context(DomainsLintError::Diff)?;
    if let Some(e) = deferred.into_inner() {
        return Err(e);
    }
    Ok(out.into_inner())
}

/// Resolve a base reference to an object id, trying four named-ref
/// forms in order: the name as given, then `refs/heads/<name>`,
/// `refs/remotes/origin/<name>`, and `refs/tags/<name>`. If none
/// resolves, the argument is parsed as a full revspec so raw object ids
/// (`$GITHUB_SHA`, `github.event.pull_request.base.sha`) and revision
/// expressions (`HEAD~1`, `main@{upstream}`) work too. The revspec is
/// tried last so the remote-tracking fallback keeps priority over
/// revspec disambiguation for a bare branch name.
///
/// # Errors
///
/// Returns [`DomainsLintError::Reference`] if nothing resolves.
fn resolve_base_ref(
    repo: &gix::Repository,
    reference: &str,
) -> Result<ObjectId, Report<DomainsLintError>> {
    let candidates = [
        reference.to_string(),
        format!("refs/heads/{reference}"),
        format!("refs/remotes/origin/{reference}"),
        format!("refs/tags/{reference}"),
    ];
    for candidate in &candidates {
        if let Ok(mut r) = repo.find_reference(candidate.as_str())
            && let Ok(id) = r.peel_to_id()
        {
            return Ok(id.detach());
        }
    }
    if let Ok(id) = repo.rev_parse_single(reference) {
        return Ok(id.detach());
    }
    Err(Report::new(DomainsLintError::Reference(
        reference.to_string(),
    )))
}

/// Collect added lines on `HEAD` relative to the merge-base of
/// `reference` and `HEAD` — the CI/PR scan mode.
///
/// # Errors
///
/// Returns [`DomainsLintError`] if the repository cannot be opened,
/// the base ref does not resolve, no merge-base exists, or a tree or
/// blob cannot be read.
pub(crate) fn changed_vs_added_lines(
    repo_path: &Path,
    reference: &str,
) -> Result<Vec<DiffLine>, Report<DomainsLintError>> {
    let repo = gix::discover(repo_path).change_context(DomainsLintError::OpenRepo)?;
    let head_id = repo
        .head_id()
        .change_context(DomainsLintError::OpenRepo)?
        .detach();
    let base_id = resolve_base_ref(&repo, reference)?;
    let merge_base = repo
        .merge_base(base_id, head_id)
        .change_context_lazy(|| DomainsLintError::MergeBase {
            base: reference.to_string(),
        })?
        .detach();

    let base_tree = commit_tree(&repo, merge_base)?;
    let head_tree = commit_tree(&repo, head_id)?;
    collect_added_from_trees(&repo, &base_tree, &head_tree)
}

/// Resolve a commit id to its tree object.
fn commit_tree(
    repo: &gix::Repository,
    commit_id: ObjectId,
) -> Result<gix::Tree<'_>, Report<DomainsLintError>> {
    let tree_id = repo
        .find_commit(commit_id)
        .change_context(DomainsLintError::Diff)?
        .tree_id()
        .change_context(DomainsLintError::Diff)?
        .detach();
    repo.find_tree(tree_id)
        .change_context(DomainsLintError::Diff)
}

#[cfg(test)]
mod staged_added_lines_tests {
    use super::*;
    use crate::commands::dev::lint::test_support;

    #[test]
    fn staged_diff_reports_only_added_lines_at_their_new_locations() {
        struct Case {
            label: &'static str,
            before: &'static [(&'static str, &'static str)],
            remove: &'static [&'static str],
            write: &'static [(&'static str, &'static str)],
            expected: &'static [(&'static str, usize, &'static str)],
        }
        const VIOLATION: &str = "let bad = \"https://test.com\";\n";
        const SHARED: &str = "fn shared() {}\nfn also_shared() {}\nfn third() {}\n";
        for case in [
            Case {
                label: "inserted line",
                before: &[("a.rs", "alpha\nbeta\ngamma\n")],
                remove: &[],
                write: &[("a.rs", "alpha\nNEW LINE\nbeta\ngamma\n")],
                expected: &[("a.rs", 2, "NEW LINE")],
            },
            // Regression for the rename bug: a pure rename (same blob OID, new path)
            // must not report every line as added. The old map-walk implementation
            // diffed the renamed path against an empty blob.
            Case {
                label: "pure rename",
                before: &[("old.rs", VIOLATION)],
                remove: &["old.rs"],
                write: &[("new.rs", VIOLATION)],
                expected: &[],
            },
            Case {
                label: "rename and edit",
                before: &[("old.rs", SHARED)],
                remove: &["old.rs"],
                write: &[(
                    "new.rs",
                    "fn shared() {}\nfn also_shared() {}\nfn third() {}\nlet added = 1;\n",
                )],
                expected: &[("new.rs", 4, "let added = 1;")],
            },
            Case {
                label: "deletion",
                before: &[("doomed.rs", VIOLATION), ("keep.rs", "let ok = 1;\n")],
                remove: &["doomed.rs"],
                write: &[],
                expected: &[],
            },
            Case {
                label: "unrelated edit",
                before: &[("legacy.rs", "let pre_existing = \"https://test.com\";\n")],
                remove: &[],
                write: &[("new.rs", "let ok = 1;\n")],
                expected: &[("new.rs", 1, "let ok = 1;")],
            },
            Case {
                label: "multiple hunks",
                before: &[("a.rs", "alpha\nbeta\ngamma\ndelta\nepsilon\n")],
                remove: &[],
                write: &[(
                    "a.rs",
                    "alpha\nNEW_EARLY\nbeta\ngamma\ndelta\nNEW_LATE\nepsilon\n",
                )],
                expected: &[("a.rs", 2, "NEW_EARLY"), ("a.rs", 6, "NEW_LATE")],
            },
        ] {
            let temp = tempfile::tempdir().expect("should create tempdir");
            let repo = test_support::init_repo(temp.path());
            for (path, content) in case.before {
                fs::write(temp.path().join(path), content).expect("should write original file");
            }
            test_support::stage_all(&repo);
            test_support::commit_all(&repo, "initial");
            for path in case.remove {
                fs::remove_file(temp.path().join(path)).expect("should remove staged file");
            }
            for (path, content) in case.write {
                fs::write(temp.path().join(path), content).expect("should write changed file");
            }
            test_support::stage_all(&repo);

            let lines = staged_added_lines(temp.path()).expect("should collect staged lines");
            let added: Vec<_> = lines
                .iter()
                .map(|line| {
                    (
                        line.path.to_str().expect("should use test filename"),
                        line.line_no,
                        line.content.as_str(),
                    )
                })
                .collect();

            assert_eq!(
                added, case.expected,
                "{}: should report exact added lines",
                case.label
            );
        }
    }

    /// A pure rename out of an unscanned path (`.txt`) into a scanned
    /// one must report every line: none of them was ever checked.
    #[test]
    fn rename_from_unscanned_path_reports_every_line() {
        let temp = tempfile::tempdir().expect("should create tempdir");
        let repo = test_support::init_repo(temp.path());
        fs::write(
            temp.path().join("legacy.txt"),
            "let bad = \"https://test.com\";\n",
        )
        .expect("should write legacy file");
        test_support::stage_all(&repo);
        test_support::commit_all(&repo, "initial");

        fs::remove_file(temp.path().join("legacy.txt")).expect("should remove legacy");
        fs::create_dir_all(temp.path().join("src")).expect("should create src");
        fs::write(
            temp.path().join("src/endpoint.ts"),
            "let bad = \"https://test.com\";\n",
        )
        .expect("should write endpoint file");
        test_support::stage_all(&repo);

        let lines = staged_added_lines(temp.path()).expect("should collect staged lines");
        let added: Vec<_> = lines.iter().map(|l| (l.path.clone(), l.line_no)).collect();
        assert_eq!(
            added,
            vec![(PathBuf::from("src/endpoint.ts"), 1)],
            "every line of the newly in-scope file should be reported"
        );
    }

    /// Spec test case 25: staged scan must NOT skip non-UTF-8 paths.
    ///
    /// Gated to Linux: macOS (APFS/HFS+) rejects non-UTF-8 byte
    /// sequences in filenames with `EILSEQ`, so the scenario cannot
    /// be constructed there. Linux ext4/CI runners permit it.
    #[cfg(target_os = "linux")]
    #[test]
    fn reports_non_utf8_staged_path_lossy() {
        use std::os::unix::ffi::OsStrExt;

        let temp = tempfile::tempdir().expect("should create tempdir");
        let repo = test_support::init_repo(temp.path());

        fs::write(temp.path().join("readme.txt"), "hi\n").expect("should write readme");
        test_support::stage_all(&repo);
        test_support::commit_all(&repo, "initial");

        let non_utf8_name =
            std::ffi::OsStr::from_bytes(&[0x66, 0x6f, 0xff, 0x6f, 0x2e, 0x72, 0x73]);
        let bad_file = temp.path().join(non_utf8_name);
        fs::write(&bad_file, "let x = \"https://test.com\";\n")
            .expect("should write non-utf8-named file");
        test_support::stage_all(&repo);

        let lines = staged_added_lines(temp.path())
            .expect("should collect staged lines even with non-UTF-8 path");
        assert!(
            !lines.is_empty(),
            "non-UTF-8 staged paths must be reported, not skipped"
        );
        assert!(
            lines.iter().any(|l| l.content.contains("https://test.com")),
            "must surface the URL for scanning: {lines:?}"
        );
    }

    /// The synthesized index tree records the executable bit and
    /// ignores conflict stages, so it stands in for `git write-tree`.
    #[test]
    fn index_tree_keeps_executable_bit_and_skips_conflict_stages() {
        let temp = tempfile::tempdir().expect("should create tempdir");
        let repo = test_support::init_repo(temp.path());
        let blob = repo
            .write_blob(b"let bad = \"https://test.com\";\n")
            .expect("should write blob")
            .detach();
        let mut state = gix::index::State::new(repo.object_hash());
        let mut push = |flags: gix::index::entry::Flags, mode: IndexEntryMode, path: &str| {
            state.dangerously_push_entry(
                gix::index::entry::Stat::default(),
                blob,
                flags,
                mode,
                path.into(),
            );
        };
        push(
            gix::index::entry::Flags::empty(),
            IndexEntryMode::FILE_EXECUTABLE,
            "run.rs",
        );
        for stage in [Stage::Base, Stage::Ours, Stage::Theirs] {
            push(
                gix::index::entry::Flags::from_stage(stage),
                IndexEntryMode::FILE,
                "merge.rs",
            );
        }
        state.sort_entries();
        gix::index::File::from_state(state, repo.index_path())
            .write(gix::index::write::Options::default())
            .expect("should write index");

        let tree_id = write_index_to_tree(&repo).expect("should synthesize tree");
        let tree = repo.find_tree(tree_id).expect("should load tree");
        let run = tree
            .find_entry("run.rs")
            .expect("executable entry should be in the tree");
        assert_eq!(run.mode().kind(), EntryKind::BlobExecutable);
        assert!(
            tree.find_entry("merge.rs").is_none(),
            "conflicted entries must not enter the tree"
        );

        let lines = staged_added_lines(temp.path()).expect("should collect staged lines");
        let paths: Vec<_> = lines.iter().map(|l| l.path.clone()).collect();
        assert_eq!(paths, vec![PathBuf::from("run.rs")]);
    }
}

#[cfg(test)]
mod changed_vs_tests {
    use gix::refs::transaction::{Change, RefEdit, RefLog};

    use super::*;
    use crate::commands::dev::lint::test_support;

    /// Build a two-branch fixture: `main` with a base commit, then a
    /// `feature` branch that adds a line containing a disallowed URL.
    /// Returns the tempdir (kept alive by the caller).
    fn two_branch_fixture() -> tempfile::TempDir {
        let temp = tempfile::tempdir().expect("should create tempdir");
        let repo = test_support::init_repo(temp.path());

        fs::write(temp.path().join("a.rs"), "let ok = 1;\n").expect("should write base file");
        test_support::stage_all(&repo);
        test_support::commit_all(&repo, "base");

        test_support::create_and_checkout_branch(&repo, "feature");
        fs::write(
            temp.path().join("a.rs"),
            "let ok = 1;\nlet bad = \"https://test.com\";\n",
        )
        .expect("should write feature change");
        test_support::stage_all(&repo);
        test_support::commit_all(&repo, "feature change");

        temp
    }

    #[test]
    fn resolves_base_references_to_the_same_feature_diff() {
        let temp = two_branch_fixture();
        let repo = gix::open(temp.path()).expect("should open repo");
        let main_id = repo
            .find_reference("refs/heads/main")
            .expect("should find main")
            .peel_to_id()
            .expect("should peel main")
            .detach();
        let assert_feature_diff = |case: &str, reference: &str| {
            let lines = changed_vs_added_lines(temp.path(), reference)
                .unwrap_or_else(|error| panic!("{case}: should resolve reference: {error:?}"));
            let added: Vec<_> = lines
                .iter()
                .map(|line| (line.line_no, line.content.as_str()))
                .collect();
            assert_eq!(
                added,
                [(2, "let bad = \"https://test.com\";")],
                "{case}: should report only the feature branch line"
            );
        };

        for (case, reference) in [
            ("named branch", "main".to_owned()),
            ("object ID", main_id.to_string()),
            ("revision expression", "HEAD~1".to_owned()),
        ] {
            assert_feature_diff(case, &reference);
        }

        let error = changed_vs_added_lines(temp.path(), "no-such-ref")
            .expect_err("should reject unknown ref");
        assert!(
            matches!(error.current_context(), DomainsLintError::Reference(_)),
            "unknown ref: should report the resolution error"
        );

        // With the local ref removed, the same name must find the remote-tracking ref.
        repo.reference(
            "refs/remotes/origin/main",
            main_id,
            gix::refs::transaction::PreviousValue::Any,
            "seed remote-tracking ref",
        )
        .expect("should create remote-tracking ref");

        let delete = RefEdit {
            change: Change::Delete {
                expected: gix::refs::transaction::PreviousValue::Any,
                log: RefLog::AndReference,
            },
            name: "refs/heads/main".try_into().expect("valid ref name"),
            deref: false,
        };
        repo.edit_reference(delete)
            .expect("should delete refs/heads/main");

        assert_feature_diff("remote tracking fallback", "main");
    }

    /// The scope-boundary rename rule applies to `--changed-vs` too: a
    /// feature branch that moves `legacy.txt` to `endpoint.ts` unchanged
    /// has brought every line into scope.
    #[test]
    fn rename_from_unscanned_path_reports_every_line() {
        let temp = tempfile::tempdir().expect("should create tempdir");
        let repo = test_support::init_repo(temp.path());
        fs::write(
            temp.path().join("legacy.txt"),
            "let bad = \"https://test.com\";\n",
        )
        .expect("should write legacy file");
        test_support::stage_all(&repo);
        test_support::commit_all(&repo, "base");

        test_support::create_and_checkout_branch(&repo, "feature");
        fs::remove_file(temp.path().join("legacy.txt")).expect("should remove legacy");
        fs::write(
            temp.path().join("endpoint.ts"),
            "let bad = \"https://test.com\";\n",
        )
        .expect("should write endpoint file");
        test_support::stage_all(&repo);
        test_support::commit_all(&repo, "move into scope");

        let lines = changed_vs_added_lines(temp.path(), "main")
            .expect("should compute changed-vs added lines");
        let added: Vec<_> = lines.iter().map(|l| (l.path.clone(), l.line_no)).collect();
        assert_eq!(added, vec![(PathBuf::from("endpoint.ts"), 1)]);
    }
}

/// Emit a "skipping" warning for a path that is being excluded from
/// a full-repo scan.
fn warn_skip(path: &Path, reason: &str) -> Result<(), Report<DomainsLintError>> {
    warn(format!("note: skipping {}: {reason}", path.display()))
}

/// Like [`warn_skip`] but for a raw byte path that is not valid UTF-8.
fn warn_skip_bytes(bytes: &[u8], reason: &str) -> Result<(), Report<DomainsLintError>> {
    warn(format!(
        "note: skipping {}: {reason}",
        String::from_utf8_lossy(bytes)
    ))
}

/// Scan every line of every tracked file in the working tree —
/// the full-repo audit mode.
///
/// Reads working-tree content (not committed blobs), so it reports
/// the current local state including unstaged edits. Tracked files
/// that are missing, symlinks, non-regular, non-UTF-8-named, or
/// binary are skipped with a stderr warning.
///
/// # Errors
///
/// Returns [`DomainsLintError`] if the repository or its index
/// cannot be opened, the repository has no work directory, or a
/// scanned file fails to read for a reason other than binary
/// content.
pub(crate) fn full_repo_lines(repo_path: &Path) -> Result<Vec<DiffLine>, Report<DomainsLintError>> {
    let repo = gix::discover(repo_path).change_context(DomainsLintError::OpenRepo)?;
    let work_dir = repo
        .workdir()
        .ok_or_else(|| Report::new(DomainsLintError::OpenRepo))?
        .to_path_buf();
    let index = repo.index().change_context(DomainsLintError::Index)?;

    let mut out = Vec::new();
    for entry in index.entries() {
        let raw = entry.path(&index);

        // Case 4: non-UTF-8 path — skip (full-repo mode does not
        // lossy-report; that is staged/changed-vs behavior).
        let Ok(rel_str) = from_utf8(raw) else {
            warn_skip_bytes(raw, "non-UTF-8 path")?;
            continue;
        };
        if !path_is_scanned(rel_str) {
            continue;
        }

        let path = work_dir.join(rel_str);
        // Case 1: tracked but missing from the working tree.
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                warn_skip(&path, "tracked but missing from working tree")?;
                continue;
            }
            Err(e) => {
                warn_skip(&path, &format!("metadata error: {e}"))?;
                continue;
            }
        };
        // Case 2: symlink — not followed.
        if meta.file_type().is_symlink() {
            warn_skip(&path, "symlink not followed")?;
            continue;
        }
        // Case 3: non-regular file (FIFO, socket, device).
        if !meta.file_type().is_file() {
            warn_skip(&path, "non-regular file")?;
            continue;
        }
        // Case 5: binary content.
        let content = match fs::read_to_string(&path) {
            Ok(c) => c,
            Err(e) if e.kind() == ErrorKind::InvalidData => {
                warn_skip(&path, "binary content")?;
                continue;
            }
            Err(e) => {
                return Err(
                    Report::new(DomainsLintError::ReadFile(path.clone())).attach(e.to_string())
                );
            }
        };

        for (i, line) in content.lines().enumerate() {
            out.push(DiffLine {
                path: PathBuf::from(rel_str),
                line_no: i + 1,
                content: line.to_string(),
            });
        }
    }
    Ok(out)
}

#[cfg(test)]
mod full_repo_tests {
    use super::*;
    use crate::commands::dev::lint::test_support;

    /// A clean tracked file is scanned line-by-line.
    #[test]
    fn scans_tracked_file_lines() {
        let temp = tempfile::tempdir().expect("should create tempdir");
        let repo = test_support::init_repo(temp.path());
        let nested = temp.path().join("crates/trusted-server-cli/src");
        fs::create_dir_all(&nested).expect("should create nested dir");
        fs::write(temp.path().join("a.rs"), "one\ntwo\nthree\n").expect("should write text file");
        fs::write(temp.path().join("gone.rs"), "removed\n").expect("should write file to remove");
        fs::write(temp.path().join("data.json"), b"{\"x\":\xff\xfe}")
            .expect("should write invalid UTF-8 file");
        test_support::stage_all(&repo);
        fs::remove_file(temp.path().join("gone.rs")).expect("should remove a tracked file");

        for (case, cwd) in [
            ("repository root", temp.path()),
            ("nested cwd", nested.as_path()),
        ] {
            let lines = full_repo_lines(cwd).expect("should scan despite missing and binary files");
            let texts: Vec<_> = lines.iter().map(|line| line.content.as_str()).collect();
            assert_eq!(
                texts,
                ["one", "two", "three"],
                "{case}: should return only readable tracked text"
            );
        }
    }

    /// Case 2: a tracked path that became a symlink is skipped.
    #[cfg(unix)]
    #[test]
    fn skips_symlink() {
        let temp = tempfile::tempdir().expect("should create tempdir");
        let repo = test_support::init_repo(temp.path());
        fs::write(temp.path().join("real.rs"), "real\n").expect("should write real");
        fs::write(temp.path().join("link.rs"), "placeholder\n").expect("should write placeholder");
        test_support::stage_all(&repo);

        // Replace link.rs on disk with a symlink; the index entry
        // stays a regular file.
        fs::remove_file(temp.path().join("link.rs")).expect("should remove placeholder");
        std::os::unix::fs::symlink("real.rs", temp.path().join("link.rs"))
            .expect("should create symlink");

        let lines = full_repo_lines(temp.path()).expect("should scan repo");
        let texts: Vec<_> = lines.iter().map(|l| l.content.clone()).collect();
        assert_eq!(texts, vec!["real"], "symlink is skipped, real file scanned");
    }
}

#[cfg(test)]
mod path_is_scanned_tests {
    use super::*;

    #[test]
    fn path_scope_distinguishes_sources_from_exclusions() {
        for (path, scanned) in [
            ("foo.rs", true),
            ("foo.html", true),
            ("foo.css", true),
            ("Dockerfile", true),
            ("Dockerfile.prod", true),
            (
                "crates/trusted-server-core/src/html_processor.test.html",
                true,
            ),
            ("crates/js/lib/src/core/templates/iframe.html", true),
            (".env.dev", true),
            (
                "crates/integration-tests/fixtures/frameworks/nextjs/app/page.tsx",
                true,
            ),
            (
                "crates/integration-tests/fixtures/frameworks/nextjs/Dockerfile",
                true,
            ),
            (
                "crates/integration-tests/fixtures/frameworks/wordpress/Dockerfile",
                true,
            ),
            ("README.md", true),
            ("CHANGELOG.md", true),
            ("CONTRIBUTING.md", true),
            ("docs/guide/onboarding.md", true),
            ("docs/superpowers/specs/unrelated-design.md", true),
            ("docs/superpowers/plans/unrelated-plan.md", true),
            ("README.MD", true),
            ("config.JSON", true),
            ("App.TSX", true),
            (
                "crates/trusted-server-core/src/integrations/nextjs/fixtures/inlined-data-escaped.html",
                false,
            ),
            (
                "crates/trusted-server-core/src/integrations/google_tag_manager/fixtures/captured.html",
                false,
            ),
            ("node_modules/foo.js", false),
            (".worktrees/x/y.rs", false),
            (".claude/worktrees/x/y.rs", false),
            ("package-lock.json", false),
            ("PACKAGE-LOCK.JSON", false),
            ("pnpm-lock.yaml", false),
            ("Cargo.lock", false),
            (
                "crates/trusted-server-cli/src/commands/dev/lint/domains.rs",
                false,
            ),
            ("crates/trusted-server-cli/tests/lint_domains_cli.rs", false),
            (
                "docs/superpowers/specs/2026-05-18-check-domains-design.md",
                false,
            ),
            (
                "docs/superpowers/plans/2026-05-18-ts-dev-lint-domains.md",
                false,
            ),
            ("foo.markdown", false),
            ("target/debug/build.rs", false),
            ("image.png", false),
            (
                "/Users/anyone/checkout/crates/trusted-server-cli/src/commands/dev/lint/domains.rs",
                false,
            ),
            (
                "crates/notrusted-server-cli/src/commands/dev/lint/domains.rs",
                true,
            ),
        ] {
            assert_eq!(
                path_is_scanned(path),
                scanned,
                "{path}: should apply scope using whole path components"
            );
        }
    }
}

/// The path spelling the scope rules are applied to, for a path the
/// user named on the command line.
///
/// Exclusions are written as repo-relative paths, so judging the
/// caller's raw spelling made scope depend on the current directory:
/// `crates/.../lint/domains.rs` from the repo root self-excluded, while
/// `domains.rs` from that same file's directory was scanned and
/// reported its own fixtures, and an excluded `node_modules/pkg.js`
/// scanned when named as `pkg.js` from inside `node_modules`. This
/// resolves every spelling of a file to the same answer.
///
/// The result is repo-relative when the path is inside a Git worktree
/// and the absolutised path otherwise -- [`path_is_scanned`] accepts
/// either -- and always uses `/` separators, which is what that
/// function splits components on. It is used only for the scope
/// decision; the caller's own spelling is kept for reading and
/// reporting the file.
///
/// Lexical only: `..` and `.` are folded without touching the
/// filesystem, and symlinks are left unresolved, so a missing path or a
/// symlink still reaches the checks in [`explicit_path_lines`] that
/// report it.
fn policy_path(path: &Path) -> String {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        match env::current_dir() {
            Ok(cwd) => cwd.join(path),
            // With no readable cwd there is nothing to resolve
            // against; fall back to the caller's spelling.
            Err(_) => return to_slash_separated(path),
        }
    };
    let absolute = lexically_normalise(&absolute);

    // `gix::discover` walks up from the path's own directory, so a file
    // in a different repository than the cwd is judged against its own.
    let start = absolute.parent().unwrap_or(&absolute);
    let relative = gix::discover(start)
        .ok()
        .and_then(|repo| repo.workdir().map(Path::to_path_buf))
        .map(|workdir| lexically_normalise(&workdir))
        .and_then(|workdir| absolute.strip_prefix(&workdir).ok().map(Path::to_path_buf));

    to_slash_separated(&relative.unwrap_or(absolute))
}

/// Render a path with `/` separators, whatever the platform's own are.
fn to_slash_separated(path: &Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Fold `.` and `..` components without consulting the filesystem.
///
/// [`Path::canonicalize`] would resolve symlinks and fail on a missing
/// path, both of which [`explicit_path_lines`] has to see for itself.
fn lexically_normalise(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                // Keep a leading `..` that has nothing to pop: there is
                // no parent recorded to cancel it against.
                if !out.pop() {
                    out.push(component);
                }
            }
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod policy_path_tests {
    use super::*;

    /// Every spelling of the linter's own source must resolve to the
    /// same self-excluded policy path. Only absolute inputs are used:
    /// they need no current directory, so these tests do not race the
    /// process-wide cwd that relative spellings depend on. The
    /// cwd-relative spellings are covered end-to-end in
    /// `tests/lint_domains_cli.rs`. The table also pins slash separators and
    /// path scope for paths outside a repo.
    #[test]
    fn folds_dot_segments_and_preserves_separators_and_scope() {
        let plain = policy_path(Path::new("/repo/crates/cli/src/domains.rs"));
        assert_eq!(
            policy_path(Path::new("/repo/crates/cli/./src/domains.rs")),
            plain,
            "should fold `.`"
        );
        assert_eq!(
            policy_path(Path::new("/repo/crates/cli/src/lint/../domains.rs")),
            plain,
            "should fold `..`"
        );
        assert_eq!(
            policy_path(Path::new("/repo/other/../crates/cli/src/domains.rs")),
            plain,
            "should fold `..` mid-path"
        );
        for (case, path, suffix, scanned) in [
            (
                "path separators",
                "/repo/node_modules/pkg.js",
                "node_modules/pkg.js",
                false,
            ),
            (
                "excluded path outside a repo",
                "/nowhere/target/build.rs",
                "target/build.rs",
                false,
            ),
            (
                "included path outside a repo",
                "/nowhere/src/lib.rs",
                "src/lib.rs",
                true,
            ),
        ] {
            let output = policy_path(Path::new(path));
            assert!(
                output.contains(suffix),
                "{case}: should retain slash-separated suffix, got {output}"
            );
            assert_eq!(
                path_is_scanned(&output),
                scanned,
                "{case}: should apply path scope"
            );
        }
    }

    /// A `..` with nothing to cancel against has to survive: dropping
    /// it would silently rewrite the path to a different file.
    #[test]
    fn keeps_a_leading_dotdot() {
        assert_eq!(
            lexically_normalise(Path::new("../a/b.rs")),
            Path::new("../a/b.rs")
        );
        assert_eq!(
            lexically_normalise(Path::new("a/../../b.rs")),
            Path::new("../b.rs")
        );
    }
}

/// Scan explicitly-named paths in full.
///
/// Policy filters (extension/path exclusion, symlink, non-regular,
/// binary content) warn and skip. Access failures on a user-named
/// path are hard errors: a missing path or a permission failure
/// almost always means a typo or a real environment problem the
/// user should know about.
///
/// # Errors
///
/// Returns [`DomainsLintError::PathNotFound`] /
/// [`DomainsLintError::PermissionDenied`] /
/// [`DomainsLintError::ReadFile`] if a named path cannot be accessed.
pub(crate) fn explicit_path_lines(
    paths: &[PathBuf],
) -> Result<Vec<DiffLine>, Report<DomainsLintError>> {
    let mut out = Vec::new();
    for path in paths {
        if !path_is_scanned(&policy_path(path)) {
            warn(format!(
                "note: {} is not in scanned extensions or is excluded; skipping",
                path.display()
            ))?;
            continue;
        }

        let meta = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) => return Err(io_error_to_report(&e, path)),
        };
        if meta.file_type().is_symlink() {
            warn_skip(path, "symlink not followed")?;
            continue;
        }
        if !meta.file_type().is_file() {
            warn_skip(path, "non-regular file")?;
            continue;
        }

        let content = match fs::read_to_string(path) {
            Ok(c) => c,
            Err(e) if e.kind() == ErrorKind::InvalidData => {
                warn_skip(path, "binary content")?;
                continue;
            }
            Err(e) => return Err(io_error_to_report(&e, path)),
        };

        for (i, line) in content.lines().enumerate() {
            out.push(DiffLine {
                path: path.clone(),
                line_no: i + 1,
                content: line.to_string(),
            });
        }
    }
    Ok(out)
}

/// Map an [`io::Error`] on a user-named path to the matching
/// [`DomainsLintError`] variant.
fn io_error_to_report(err: &io::Error, path: &Path) -> Report<DomainsLintError> {
    match err.kind() {
        ErrorKind::NotFound => Report::new(DomainsLintError::PathNotFound(path.to_path_buf())),
        ErrorKind::PermissionDenied => {
            Report::new(DomainsLintError::PermissionDenied(path.to_path_buf()))
        }
        _ => Report::new(DomainsLintError::ReadFile(path.to_path_buf())).attach(err.to_string()),
    }
}

#[cfg(test)]
mod explicit_path_tests {
    use super::*;

    #[test]
    fn scans_a_valid_file() {
        let temp = tempfile::tempdir().expect("should create tempdir");
        let file = temp.path().join("a.rs");
        fs::write(&file, "one\ntwo\n").expect("should write file");

        let excluded_extension = temp.path().join("image.png");
        fs::write(&excluded_extension, "not really a png")
            .expect("should write excluded extension");
        let dependencies = temp.path().join("node_modules");
        fs::create_dir(&dependencies).expect("should create excluded directory");
        let excluded_path = dependencies.join("pkg.js");
        fs::write(&excluded_path, "let x = 1;\n").expect("should write excluded path");

        let lines = explicit_path_lines(&[file, excluded_extension, excluded_path])
            .expect("should scan named files and skip both exclusions");
        let texts: Vec<_> = lines.iter().map(|l| l.content.clone()).collect();
        assert_eq!(
            texts,
            ["one", "two"],
            "should return only the named Rust lines"
        );
    }

    #[cfg(unix)]
    #[test]
    fn skips_symlink() {
        let temp = tempfile::tempdir().expect("should create tempdir");
        let real = temp.path().join("real.rs");
        fs::write(&real, "real\n").expect("should write real");
        let link = temp.path().join("link.rs");
        std::os::unix::fs::symlink(&real, &link).expect("should create symlink");

        let lines = explicit_path_lines(&[link]).expect("should skip symlink");
        assert!(lines.is_empty(), "symlink yields no lines");
    }

    #[test]
    fn missing_path_is_hard_error() {
        let temp = tempfile::tempdir().expect("should create tempdir");
        let missing = temp.path().join("nope.rs");

        let err = explicit_path_lines(&[missing]).expect_err("missing path should error");
        assert!(
            matches!(err.current_context(), DomainsLintError::PathNotFound(_)),
            "should be PathNotFound: {err:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn permission_denied_is_hard_error() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("should create tempdir");
        let file = temp.path().join("secret.rs");
        fs::write(&file, "secret\n").expect("should write file");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).expect("should chmod 000");

        let result = explicit_path_lines(std::slice::from_ref(&file));
        // Restore perms so the tempdir can be cleaned up.
        let _ = fs::set_permissions(&file, fs::Permissions::from_mode(0o644));

        let err = result.expect_err("permission-denied path should error");
        assert!(
            matches!(err.current_context(), DomainsLintError::PermissionDenied(_)),
            "should be PermissionDenied: {err:?}"
        );
    }
}

// === CLI entry point (Phase 5) ===

/// One reported violation, with full file context for the report.
/// Field names are the JSON keys.
#[derive(Debug, Serialize)]
pub struct FileViolation {
    /// Repo-relative path of the file.
    pub path: PathBuf,
    /// 1-based line number.
    pub line_no: usize,
    /// The disallowed host.
    pub host: String,
    /// The full text of the line the host appeared on (not just the
    /// URL, since there may be surrounding code or punctuation), with any
    /// URL userinfo redacted (see [`redact_userinfo`]).
    pub line: String,
}

/// Regex for a URL `userinfo@` span, in absolute or protocol-relative
/// form; the same span the host regexes skip to find the authority.
///
/// Each solidus may carry a backslash escape, as it does inside JSON
/// (`https:\/\/user:pw@host`). The extraction paths unescape those
/// before matching a host, so the redactor has to recognise them too or
/// it echoes credentials the linter already flagged.
fn userinfo_regex() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"(?i)((?:https?:)?\\?/\\?/)[^/?\s#"'`<>\\]+@"#)
            .expect("should compile userinfo regex")
    })
}

/// Mask any URL `userinfo@` span in a line before it is reported. The
/// linter already recognises that span as a credential position when
/// it looks past it for the real host; the JSON report, which CI logs
/// and archives, must not echo it.
fn redact_userinfo(line: &str) -> Cow<'_, str> {
    userinfo_regex().replace_all(line, "${1}<redacted>@")
}

#[cfg(test)]
mod redact_userinfo_tests {
    use super::*;

    #[test]
    fn redacts_userinfo_without_touching_adjacent_fields() {
        let cases: &[(&str, &str)] = &[
            (
                "AUTH=https://user:pa55word@partner.com/v1",
                "AUTH=https://<redacted>@partner.com/v1",
            ),
            (
                "src=\"//token@cdn.example.evil/x\"",
                "src=\"//<redacted>@cdn.example.evil/x\"",
            ),
            (
                r#"{"url":"https:\/\/user:fake-password@partner.com/v1"}"#,
                r#"{"url":"https:\/\/<redacted>@partner.com/v1"}"#,
            ),
            (
                r#"{"src":"\/\/token@cdn.example.evil/x"}"#,
                r#"{"src":"\/\/<redacted>@cdn.example.evil/x"}"#,
            ),
            (
                r#"{"url":"https:\//user:fake-password@partner.com"}"#,
                r#"{"url":"https:\//<redacted>@partner.com"}"#,
            ),
            (
                r#"{"url":"https://evil.internal/x","email":"someone@example.com"}"#,
                r#"{"url":"https://evil.internal/x","email":"someone@example.com"}"#,
            ),
            (
                "API_URL=https://partner.com/v1 // see docs@example",
                "API_URL=https://partner.com/v1 // see docs@example",
            ),
        ];
        for &(input, expected) in cases {
            assert_eq!(
                redact_userinfo(input),
                expected,
                "{input:?}: should produce the expected result"
            );
        }
    }
}

/// Run `ts dev lint domains`.
///
/// Dispatches on the scan mode (`--staged`, `--changed-vs`, explicit
/// paths, or full-repo), scans each collected line, and emits a
/// human or JSON report.
///
/// # Errors
///
/// Returns [`CliError::EnvironmentError`] if a collector fails (e.g.,
/// the repository cannot be opened), or [`CliError::ViolationsFound`]
/// if any disallowed host is found.
pub fn run(args: &DomainsArgs) -> Result<(), Report<CliError>> {
    let cwd = env::current_dir().change_context(CliError::EnvironmentError)?;
    let lines: Vec<DiffLine> = if args.staged {
        staged_added_lines(&cwd).change_context(CliError::EnvironmentError)?
    } else if let Some(reference) = &args.changed_vs {
        changed_vs_added_lines(&cwd, reference).change_context(CliError::EnvironmentError)?
    } else if args.paths.is_empty() {
        full_repo_lines(&cwd).change_context(CliError::EnvironmentError)?
    } else {
        explicit_path_lines(&args.paths).change_context(CliError::EnvironmentError)?
    };

    let mut violations: Vec<FileViolation> = Vec::new();
    let mut verbose_path: Option<PathBuf> = None;
    let mut verbose_count: usize = 0;
    for line in lines {
        if args.verbose {
            match &verbose_path {
                Some(prev) if prev == &line.path => verbose_count += 1,
                _ => {
                    if let Some(prev) = verbose_path.take() {
                        write_stderr_line(format!(
                            "scanned {verbose_count} lines in {}",
                            prev.display()
                        ))?;
                    }
                    verbose_path = Some(line.path.clone());
                    verbose_count = 1;
                }
            }
        }

        let outcome = scan_line(&line.content);
        for unused in outcome.unused_suppressions {
            write_stderr_line(format!(
                "warning: {}:{}: allow-domain marker listed `{unused}` but it does not appear on the line",
                line.path.display(),
                line.line_no,
            ))?;
        }
        for v in outcome.violations {
            violations.push(FileViolation {
                path: line.path.clone(),
                line_no: line.line_no,
                host: v.host,
                line: redact_userinfo(&line.content).into_owned(),
            });
        }
    }
    if let Some(prev) = verbose_path {
        write_stderr_line(format!(
            "scanned {verbose_count} lines in {}",
            prev.display()
        ))?;
    }

    match args.format {
        OutputFormat::Human => emit_human(&violations)?,
        OutputFormat::Json => emit_json(&violations)?,
    }

    if violations.is_empty() {
        Ok(())
    } else {
        Err(Report::new(CliError::ViolationsFound {
            count: violations.len(),
        }))
    }
}

/// Emit the human-readable violation report on stdout.
fn emit_human(violations: &[FileViolation]) -> Result<(), Report<CliError>> {
    for v in violations {
        write_stdout_line(format!(
            "{}:{}: disallowed host {}",
            v.path.display(),
            v.line_no,
            v.host
        ))?;
    }
    if !violations.is_empty() {
        let files: BTreeSet<&PathBuf> = violations.iter().map(|v| &v.path).collect();
        write_stdout_line("")?;
        write_stdout_line(format!(
            "{} disallowed host(s) found in {} file(s).",
            violations.len(),
            files.len()
        ))?;
        write_stdout_line(
            "To allow a new integration proxy, add it to EXACT_HOSTS in \
             crates/trusted-server-cli/src/commands/dev/lint/domains.rs.",
        )?;
        write_stdout_line(
            "To suppress one line (e.g., security tests), append \
             `// allow-domain: <host>` in a comment.",
        )?;
        write_stdout_line("Run `ts dev lint domains` (no args) for a full-repo audit.")?;
    }
    Ok(())
}

/// Emit the JSON violation report on stdout.
fn emit_json(violations: &[FileViolation]) -> Result<(), Report<CliError>> {
    let files_affected: BTreeSet<&PathBuf> = violations.iter().map(|v| &v.path).collect();
    let report = json!({
        "violations": violations,
        "count": violations.len(),
        "files_affected": files_affected.len(),
    });
    write_json(&report)
}
