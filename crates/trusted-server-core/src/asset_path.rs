//! Canonical form of the request paths asset routes dispatch, fetch and sign.
//!
//! An asset route is picked by comparing the request path with a prefix, while
//! the upstream request carries the path a URL parser resolves. The two agree
//! only for a canonical path, so asset routes refuse every other one.

use url::Url;

use crate::reserved_path::reaches_reserved_path;

/// Returns `path` as an upstream URL carries it.
///
/// The URL parser resolves dot segments (including `%2e` spellings), turns `\`
/// into `/` and percent-encodes bytes a path cannot hold.
pub(crate) fn resolve_asset_path(path: &str) -> String {
    let mut url = Url::parse("https://example.com/").expect("should parse the static base URL");
    url.set_path(path);
    url.path().to_owned()
}

/// Returns whether an upstream fetch of `path` requests exactly `path`.
///
/// A path is canonical when URL resolution leaves it unchanged and it
/// [holds no dot segment](has_dot_segment). Repeated slashes and other percent
/// escapes are canonical, because they reach the upstream as sent.
pub(crate) fn is_canonical_asset_path(path: &str) -> bool {
    !has_dot_segment(path) && resolve_asset_path(path) == path
}

/// Returns whether `path`, or a percent-decoding of it, holds a `.` or `..`
/// segment.
///
/// An upstream may decode `%2F` or `%5C` before it resolves dot segments, and
/// servlet-style origins read `..;p` as `..`, so `/a/..%2Fb` and `/a/..;/b`
/// also leave `/a/` there.
pub(crate) fn has_dot_segment(path: &str) -> bool {
    reaches_reserved_path(path, |form| {
        form.split(|byte| matches!(byte, b'/' | b'\\'))
            .any(|segment| {
                let name = segment.split(|byte| *byte == b';').next();
                matches!(name, Some(b"." | b".."))
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_asset_paths_are_fetched_exactly_as_sent() {
        for (path, expected) in [
            ("/", true),
            ("/a/b.jpg", true),
            ("/a//b.jpg", true),
            ("/a/..b/c../...", true),
            ("/a/b%20c.jpg", true),
            ("/a/https%3A%2F%2Fexample.com%2Fb.jpg", true),
            ("/a/100%25-organic.jpg", true),
            ("/a;p=1/b.jpg", true),
            ("/a/../b", false),
            ("/a/./b", false),
            ("/a/..", false),
            ("/a/%2e%2E/b", false),
            ("/a/.%2e/b", false),
            ("/a/%252e%252e/b", false),
            ("/a/..%2Fb", false),
            ("/a%2F..%2Fb", false),
            ("/a/..%5Cb", false),
            ("/a/..;/b", false),
            ("/a/..;p=1/b", false),
            (r"/a\b", false),
            (r"/a\..\b", false),
            ("/a/{b}", false),
            ("/a/\"b\"", false),
        ] {
            assert_eq!(
                is_canonical_asset_path(path),
                expected,
                "{path}: should match the expected canonical decision"
            );
        }
    }

    #[test]
    fn resolve_asset_path_returns_the_path_an_upstream_url_carries() {
        for (path, expected) in [
            ("/a/b.jpg", "/a/b.jpg"),
            ("/a/../b", "/b"),
            ("/a/%2e%2e/b", "/b"),
            (r"/a\b", "/a/b"),
            ("/a/{b}", "/a/%7Bb%7D"),
        ] {
            assert_eq!(
                resolve_asset_path(path),
                expected,
                "{path}: should resolve as the outbound URL does"
            );
        }
    }
}
