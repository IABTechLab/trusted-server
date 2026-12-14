//! Matching of request paths against the namespaces Trusted Server reserves.
//!
//! A reserved namespace must never reach the publisher origin, so a path is
//! judged by every form a later hop may act on: the path as sent, each of its
//! bounded percent-decodings, and each of those with `;` segment parameters
//! removed, dot segments resolved and empty segments dropped. The `/_ts/` fallback guard and the admin fallback
//! guard share this matcher so their spellings cannot drift apart. The trace
//! routes keep their own classifier because they reject alias spellings with
//! `400` rather than reserve them.

use std::borrow::Cow;

/// Maximum percent-decoding rounds [`reaches_reserved_path`] applies.
///
/// Bounds the work a `%25`-chained path can force while still reaching the
/// fixed point of any separator encoding a proxy chain would plausibly decode.
const MAX_DECODE_ROUNDS: usize = 4;

/// Returns whether `path`, or any form of it a later hop may act on, satisfies
/// `is_reserved`.
///
/// The forms are the path as sent and up to [`MAX_DECODE_ROUNDS`]
/// percent-decodings of it, each also judged with its `;` segment parameters
/// removed, its `.` and `..` segments resolved and its empty segments dropped.
/// The outbound request builder resolves dot segments (including `%2e`
/// spellings) before a request leaves for the origin, many origins merge
/// repeated slashes and servlet-style origins drop segment parameters, so
/// `/x/../_ts/y`, `/x/%2e%2e/_ts/y`, `//_ts/y`, `/_ts;p/y` and `/x/..;/_ts/y`
/// all reach `/_ts/y` there. Decoding works on
/// bytes, so an escape elsewhere in the path that is not valid UTF-8 does not
/// hide a reserved prefix.
pub(crate) fn reaches_reserved_path(path: &str, is_reserved: impl Fn(&[u8]) -> bool) -> bool {
    let matches = |form: &[u8]| {
        is_reserved(form)
            || normalize_segments(form).is_some_and(|normalized| is_reserved(&normalized))
    };
    let mut current = Cow::Borrowed(path.as_bytes());
    for _ in 0..MAX_DECODE_ROUNDS {
        if matches(&current) {
            return true;
        }
        if !current.contains(&b'%') {
            return false;
        }
        let decoded = urlencoding::decode_binary(&current).into_owned();
        // Remaining `%` sequences that are not escapes make this a fixed point.
        if decoded == *current {
            return false;
        }
        current = Cow::Owned(decoded);
    }
    matches(&current)
}

/// Returns `path` with its segment parameters removed, its `.` and `..`
/// segments resolved and its empty segments dropped, or `None` when it has
/// none of them.
///
/// Mirrors the dot-segment removal a URL parser applies to a path, the slash
/// merging many origins apply and the `;` path-parameter removal of
/// servlet-style origins, which serve `/_ts;p/x` as `/_ts/x` and treat `..;`
/// as `..`. A reserved-namespace check then sees the path the origin will
/// serve.
fn normalize_segments(path: &[u8]) -> Option<Vec<u8>> {
    let is_dot_segment = |segment: &[u8]| {
        let segment = without_parameters(segment);
        segment == b"." || segment == b".."
    };
    let has_repeated_slash = path.windows(2).any(|pair| pair == b"//");
    let has_parameters = path.contains(&b';');
    if !has_repeated_slash
        && !has_parameters
        && !path.split(|byte| *byte == b'/').any(is_dot_segment)
    {
        return None;
    }
    let mut segments: Vec<&[u8]> = Vec::new();
    for segment in path.split(|byte| *byte == b'/').skip(1) {
        match without_parameters(segment) {
            b"" | b"." => {}
            b".." => {
                segments.pop();
            }
            segment => segments.push(segment),
        }
    }
    let mut normalized = Vec::with_capacity(path.len());
    for segment in segments {
        normalized.push(b'/');
        normalized.extend_from_slice(segment);
    }
    Some(normalized)
}

/// Returns `segment` without its `;` path parameters.
fn without_parameters(segment: &[u8]) -> &[u8] {
    segment
        .iter()
        .position(|byte| *byte == b';')
        .map_or(segment, |end| &segment[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn under_ts(path: &[u8]) -> bool {
        path.strip_prefix(b"/_ts")
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(b"/"))
    }

    #[test]
    fn reaches_reserved_path_judges_every_downstream_form() {
        for path in [
            "/_ts/x",
            "/%5Fts/x",
            "/_ts%252Fx",
            "/x/../_ts/x",
            "/x/%2e%2e/_ts/x",
            "//_ts/x",
            "/./_ts",
            "/%5Fts/x%FF",
            "/_ts;p/x",
            "/_ts;p",
            "/x/..;/_ts/x",
            "/_ts%3Bp/x",
        ] {
            assert!(
                reaches_reserved_path(path, under_ts),
                "should reserve {path}"
            );
        }
    }

    #[test]
    fn reaches_reserved_path_leaves_look_alikes_alone() {
        for path in [
            "/",
            "/_tsx",
            "/_ts-foo",
            "/articles/_ts/x",
            "/_tsx;p/x",
            "/articles;p/_ts/x",
            "//articles/_ts/x",
            "/articles/",
            "/100%25-organic",
        ] {
            assert!(
                !reaches_reserved_path(path, under_ts),
                "should not reserve {path}"
            );
        }
    }

    #[test]
    fn normalize_segments_skips_paths_that_need_no_work() {
        for path in [&b"/"[..], b"/articles/example", b"/articles/"] {
            assert_eq!(
                normalize_segments(path),
                None,
                "should not allocate for an already normal path"
            );
        }
        assert_eq!(
            normalize_segments(b"/a//b/./c/../d"),
            Some(b"/a/b/d".to_vec()),
            "should drop empty and dot segments and resolve parents"
        );
    }
}
