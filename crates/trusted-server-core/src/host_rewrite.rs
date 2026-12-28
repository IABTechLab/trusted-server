/// Rewrite bare host occurrences (e.g. `origin.example.com/news`) only when the match is a full
/// hostname token, not part of a larger hostname like `cdn.origin.example.com`.
///
/// A numeric `:port` immediately after the host is treated as part of a standalone authority and
/// is preserved when rewriting the host.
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

    fn is_host_char(byte: u8) -> bool {
        byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b':')
    }

    fn has_valid_port_boundary(bytes: &[u8], port_start: usize) -> bool {
        let mut index = port_start;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }

        index > port_start && (index == bytes.len() || !is_host_char(bytes[index]))
    }

    let origin_len = origin_host.len();
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut search = 0;
    let mut replaced_any = false;

    while let Some(rel) = text[search..].find(origin_host) {
        let pos = search + rel;
        let end = pos + origin_len;

        let before_ok = pos == 0 || !is_host_char(bytes[pos - 1]);
        let after_ok = end == bytes.len()
            || if bytes[end] == b':' {
                has_valid_port_boundary(bytes, end + 1)
            } else {
                !is_host_char(bytes[end])
            };

        if before_ok && after_ok {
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
            ("domain suffix", "origin.example.com.evil"),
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
}
