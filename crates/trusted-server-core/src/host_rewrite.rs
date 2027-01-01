use core::ops::Range;

/// Number of bytes before a host that decide whether the host can start there: the length of the
/// longest encoded slash, `\u002F`.
pub(crate) const HOST_LEFT_CONTEXT_LENGTH: usize = 6;

/// Most digits read after `host:` to find where the port ends.
///
/// A run that reaches this length counts as a port without looking further, so a streamed check
/// never buffers the rest of it.
const MAX_PORT_DIGITS: usize = 64;

/// Whether `byte` continues a host name, so a host that ends right before it is only the start
/// of a longer one.
///
/// URL parsers accept `_` in a host, so it counts too.
fn is_host_name_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_')
}

/// Whether `byte` can be part of a `host:port` authority.
fn is_host_char(byte: u8) -> bool {
    is_host_name_char(byte) || byte == b':'
}

/// Whether a host can start after `before`, whose bytes come last to first.
///
/// An encoded slash (`%2F`, `\u002F` or `\x2F`) ends in a letter, but is a boundary like `/`.
fn host_can_start_after(mut before: impl Iterator<Item = u8>) -> bool {
    match before.next() {
        Some(b'F' | b'f') => {}
        byte => return byte.is_none_or(|byte| !is_host_char(byte)),
    }

    before.next() == Some(b'2')
        && match before.next() {
            Some(b'%') => true,
            Some(b'x') => before.next() == Some(b'\\'),
            Some(b'0') => before.take(3).eq(*b"0u\\"),
            _ => false,
        }
}

/// Whether the host name that ends at `end` is complete, not the start of a longer one.
///
/// Returns `None` when `bytes` ends before that is clear and `is_last` is `false`, so the bytes
/// still to come decide.
pub(crate) fn host_ends_at(bytes: &[u8], end: usize, is_last: bool) -> Option<bool> {
    match bytes.get(end) {
        Some(&byte) => Some(!is_host_name_char(byte)),
        None => is_last.then_some(true),
    }
}

/// Whether the host at `host` is a full hostname token, optionally followed by a numeric `:port`.
///
/// Only the [`HOST_LEFT_CONTEXT_LENGTH`] bytes before the host matter. Returns `None` when `bytes`
/// ends before the answer is clear and `is_last` is `false`, so the bytes still to come decide.
pub(crate) fn is_whole_host(bytes: &[u8], host: Range<usize>, is_last: bool) -> Option<bool> {
    if !host_can_start_after(bytes[..host.start].iter().rev().copied()) {
        return Some(false);
    }
    if bytes.get(host.end) != Some(&b':') {
        return host_ends_at(bytes, host.end, is_last);
    }

    let port = &bytes[host.end + 1..];
    let digits = port
        .iter()
        .take(MAX_PORT_DIGITS)
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    if digits == MAX_PORT_DIGITS {
        return Some(true);
    }
    match port.get(digits) {
        Some(&byte) => Some(digits > 0 && !is_host_char(byte)),
        None => is_last.then_some(digits > 0),
    }
}

/// Replace every `find`, a pattern that ends with a host such as `https://origin.example.com`,
/// except where the host continues, as in `https://origin.example.com.test`.
///
/// A `:port` after the host is preserved.
pub(crate) fn replace_at_host_end(text: &str, find: &str, replace_with: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;

    for (start, matched) in text.match_indices(find) {
        let end = start + matched.len();
        if host_ends_at(bytes, end, true) != Some(true) {
            continue;
        }
        out.push_str(&text[copied..start]);
        out.push_str(replace_with);
        copied = end;
    }

    out.push_str(&text[copied..]);
    out
}

/// Rewrite bare host occurrences (e.g. `origin.example.com/news`) only when the match is a full
/// hostname token, not part of a larger hostname like `cdn.origin.example.com`.
///
/// A numeric `:port` immediately after the host is treated as part of a standalone authority and
/// is preserved when rewriting the host. An encoded slash (`%2F`, `\u002F` or `\x2F`) before the
/// host is a boundary like `/`.
///
/// This is used by both HTML (`__next_f` payloads) and Flight (`text/x-component`) rewriting to
/// avoid corrupting unrelated hostnames.
pub(crate) fn rewrite_bare_host_at_boundaries(
    text: &str,
    origin_host: &str,
    request_host: &str,
) -> Option<String> {
    if origin_host.is_empty() || request_host.is_empty() || !text.contains(origin_host) {
        return None;
    }

    let origin_len = origin_host.len();
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut search = 0;
    let mut replaced_any = false;

    while let Some(rel) = text[search..].find(origin_host) {
        let pos = search + rel;
        let end = pos + origin_len;

        if is_whole_host(bytes, pos..end, true) == Some(true) {
            out.push_str(&text[search..pos]);
            out.push_str(request_host);
            replaced_any = true;
            search = end;
        } else {
            out.push_str(&text[search..=pos]);
            search = pos + 1;
        }
    }

    if !replaced_any {
        return None;
    }

    out.push_str(&text[search..]);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ORIGIN_HOST: &str = "origin.example.com";
    const REQUEST_HOST: &str = "proxy.example.com";

    #[test]
    fn replaces_url_patterns_only_where_the_host_ends() {
        for (case, input, expected) in [
            ("end of text", "//origin.example.com", "//proxy.example.com"),
            (
                "path, query and fragment",
                "//origin.example.com/a //origin.example.com?b //origin.example.com#c",
                "//proxy.example.com/a //proxy.example.com?b //proxy.example.com#c",
            ),
            (
                "port",
                "//origin.example.com:8443/a",
                "//proxy.example.com:8443/a",
            ),
            (
                "longer hosts",
                "//origin.example.com.test //origin.example.com-b.test //origin.example.com_b.test //origin.example.community.test //origin.example.com2",
                "//origin.example.com.test //origin.example.com-b.test //origin.example.com_b.test //origin.example.community.test //origin.example.com2",
            ),
            (
                "longer host before a whole host",
                "//origin.example.com.test //origin.example.com",
                "//origin.example.com.test //proxy.example.com",
            ),
        ] {
            assert_eq!(
                replace_at_host_end(input, "//origin.example.com", "//proxy.example.com"),
                expected,
                "{case}: should replace only patterns that end a host"
            );
        }
    }

    #[test]
    fn unmatched_hosts_return_none() {
        for (case, input, origin, request) in [
            ("empty origin host", ORIGIN_HOST, "", REQUEST_HOST),
            ("empty request host", ORIGIN_HOST, ORIGIN_HOST, ""),
            ("empty input", "", ORIGIN_HOST, REQUEST_HOST),
            (
                "absent origin",
                "https://other.example.com/news",
                ORIGIN_HOST,
                REQUEST_HOST,
            ),
            (
                "different case",
                "ORIGIN.EXAMPLE.COM/news",
                ORIGIN_HOST,
                REQUEST_HOST,
            ),
        ] {
            assert_eq!(
                rewrite_bare_host_at_boundaries(input, origin, request),
                None,
                "{case}: should not rewrite"
            );
        }
    }

    #[test]
    fn rewrites_bare_hosts_at_valid_boundaries() {
        for (case, input, expected) in [
            ("bare host", ORIGIN_HOST, REQUEST_HOST),
            (
                "path with query and fragment",
                "origin.example.com/news?x=1#top",
                "proxy.example.com/news?x=1#top",
            ),
            (
                "each URL separator",
                "origin.example.com/path origin.example.com?x=1 origin.example.com#frag",
                "proxy.example.com/path proxy.example.com?x=1 proxy.example.com#frag",
            ),
            (
                "path segment",
                "https://cdn.example.com/assets/origin.example.com/image.png",
                "https://cdn.example.com/assets/proxy.example.com/image.png",
            ),
            (
                "multiple occurrences",
                "origin.example.com/a and origin.example.com/b",
                "proxy.example.com/a and proxy.example.com/b",
            ),
            (
                "punctuation and whitespace",
                r#"{"host":"origin.example.com", "next": (origin.example.com) }"#,
                r#"{"host":"proxy.example.com", "next": (proxy.example.com) }"#,
            ),
            (
                "percent-encoded slashes",
                "https%3A%2F%2Forigin.example.com%2Fa %2forigin.example.com%2fb",
                "https%3A%2F%2Fproxy.example.com%2Fa %2fproxy.example.com%2fb",
            ),
            (
                "unicode-escaped slashes",
                r"https:\u002F\u002Forigin.example.com\u002Fa \u002forigin.example.com",
                r"https:\u002F\u002Fproxy.example.com\u002Fa \u002fproxy.example.com",
            ),
            (
                "hex-escaped slashes",
                r"https:\x2F\x2Forigin.example.com\x2Fa \x2forigin.example.com",
                r"https:\x2F\x2Fproxy.example.com\x2Fa \x2fproxy.example.com",
            ),
        ] {
            assert_eq!(
                rewrite_bare_host_at_boundaries(input, ORIGIN_HOST, REQUEST_HOST).as_deref(),
                Some(expected),
                "{case}: should rewrite bare host"
            );
        }
    }

    #[test]
    fn rejects_invalid_host_boundaries() {
        for (case, input) in [
            ("subdomain", "cdn.origin.example.com"),
            ("word prefix", "notorigin.example.com"),
            ("hyphenated prefix", "foo-origin.example.com"),
            ("underscored prefix", "foo_origin.example.com"),
            ("subdomain after encoded slash", "%2Fcdn.origin.example.com"),
            (
                "longer host after encoded slash",
                "%2Forigin.example.com.test",
            ),
            (
                "encoded character other than a slash",
                "%3Forigin.example.com",
            ),
            ("slash code without an escape", "2Forigin.example.com"),
            (
                "unicode slash code without an escape",
                "u002Forigin.example.com",
            ),
            ("domain suffix", "origin.example.com.evil"),
            ("underscored suffix", "origin.example.com_assets.test"),
            ("hyphenated suffix", "origin.example.com-prod"),
            ("word suffix", "origin.example.comextra"),
            ("nonnumeric port", "origin.example.com:not-a-port"),
            ("word after port", "origin.example.com:8443evil"),
            ("dot after port", "origin.example.com:8443.evil"),
            ("empty port", "origin.example.com:"),
        ] {
            assert_eq!(
                rewrite_bare_host_at_boundaries(input, ORIGIN_HOST, REQUEST_HOST),
                None,
                "{case}: should not rewrite"
            );
        }
    }

    #[test]
    fn rewrites_hosts_with_numeric_ports() {
        for (case, origin, input, expected) in [
            (
                "origin includes port",
                "origin.example.com:8443",
                "origin.example.com:8443/path",
                "proxy.example.com/path",
            ),
            (
                "origin omits port",
                ORIGIN_HOST,
                "origin.example.com:8443/path origin.example.com:9443?x=1 origin.example.com:443#frag origin.example.com:8080 (origin.example.com:5000)",
                "proxy.example.com:8443/path proxy.example.com:9443?x=1 proxy.example.com:443#frag proxy.example.com:8080 (proxy.example.com:5000)",
            ),
        ] {
            assert_eq!(
                rewrite_bare_host_at_boundaries(input, origin, REQUEST_HOST).as_deref(),
                Some(expected),
                "{case}: should rewrite the authority"
            );
        }
    }

    #[test]
    fn reads_a_bounded_number_of_port_digits() {
        let below_cap = format!("{ORIGIN_HOST}:{}x", "1".repeat(MAX_PORT_DIGITS - 1));
        let at_cap = format!("{ORIGIN_HOST}:{}x", "1".repeat(MAX_PORT_DIGITS));

        assert_eq!(
            rewrite_bare_host_at_boundaries(&below_cap, ORIGIN_HOST, REQUEST_HOST),
            None,
            "should reject a shorter run because of the letter after it"
        );
        assert_eq!(
            rewrite_bare_host_at_boundaries(&at_cap, ORIGIN_HOST, REQUEST_HOST),
            Some(at_cap.replace(ORIGIN_HOST, REQUEST_HOST)),
            "should count a run at the cap as a port without reading past it"
        );
    }
}
