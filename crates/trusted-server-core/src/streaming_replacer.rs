//! Generic streaming replacer for processing large content.
//!
//! This module provides functionality for replacing patterns in content
//! in streaming fashion, handling content that may be split across multiple chunks.

// Note: std::io::{Read, Write} were previously used by stream_process function
// which has been removed in favor of StreamingPipeline

use crate::host_rewrite::{
    HOST_LEFT_CONTEXT_LENGTH, is_host_char, replace_at_host_end, rewrite_bare_host_after,
};

/// Longest `host:port`: a 253-byte DNS name, a colon and a five-digit port
const MAX_AUTHORITY_LENGTH: usize = 259;

/// A replacement pattern configuration
#[derive(Debug, Clone)]
pub struct Replacement {
    /// The string to find
    pub find: String,
    /// The string to replace it with
    pub replace_with: String,
}

/// A generic streaming replacer that processes content in chunks
pub struct StreamingReplacer {
    /// List of replacements to apply
    pub replacements: Vec<Replacement>,
    // Buffer to handle partial matches at chunk boundaries
    overlap_buffer: Vec<u8>,
    // Maximum pattern length to determine overlap size
    max_pattern_length: usize,
    // Host to rewrite after the replacements. When set, every pass matches only
    // whole hosts.
    bare_host: Option<Replacement>,
    // Last bytes already released, so a bare host at the start of the next pass
    // is checked against the text before it.
    left_context: Vec<u8>,
}

impl StreamingReplacer {
    /// Creates a new `StreamingReplacer` with the given replacements.
    ///
    /// # Arguments
    ///
    /// * `replacements` - List of string replacements to perform
    #[must_use]
    pub fn new(replacements: Vec<Replacement>) -> Self {
        // Calculate the maximum pattern length we need to buffer
        let max_pattern_length = replacements.iter().map(|r| r.find.len()).max().unwrap_or(0);

        Self {
            replacements,
            overlap_buffer: Vec::with_capacity(max_pattern_length),
            max_pattern_length,
            bare_host: None,
            left_context: Vec::new(),
        }
    }

    /// Process a chunk of data and return the processed output
    pub fn process_chunk(&mut self, chunk: &[u8], is_last_chunk: bool) -> Vec<u8> {
        // Combine overlap buffer with new chunk
        let mut combined = self.overlap_buffer.clone();
        combined.extend_from_slice(chunk);

        if combined.is_empty() {
            return Vec::new();
        }

        // Determine how much content to process
        let process_end_bytes = if is_last_chunk {
            combined.len()
        } else {
            // To avoid splitting patterns, we need to be careful about where we cut.
            // We want to keep at least (max_pattern_length - 1) bytes for overlap.
            if combined.len() <= self.max_pattern_length {
                // Not enough data to process safely
                0
            } else {
                // Start with a safe boundary
                let mut boundary = combined.len().saturating_sub(self.max_pattern_length - 1);

                // Check if we might be splitting a pattern at this boundary
                // by looking for pattern starts near the boundary
                let check_start = boundary.saturating_sub(self.max_pattern_length);
                let check_end = (boundary + self.max_pattern_length).min(combined.len());

                if let Ok(check_str) = std::str::from_utf8(&combined[check_start..check_end]) {
                    // Look for any pattern that would be split by our boundary
                    for replacement in &self.replacements {
                        if let Some(pos) = check_str.find(&replacement.find) {
                            let pattern_start = check_start + pos;
                            let pattern_end = pattern_start + replacement.find.len();

                            // If the pattern crosses our boundary, adjust the boundary
                            if pattern_start < boundary && pattern_end > boundary {
                                boundary = pattern_start;
                                break;
                            }
                        }
                    }
                }

                if self.bare_host.is_some() {
                    self.host_safe_boundary(&combined, boundary)
                } else {
                    boundary
                }
            }
        };

        if process_end_bytes == 0 {
            // Not enough data to process yet
            self.overlap_buffer = combined;
            return Vec::new();
        }

        // Find a valid UTF-8 boundary at or before process_end_bytes
        let mut adjusted_end_bytes = process_end_bytes;
        while adjusted_end_bytes > 0 {
            // Check if this is a valid UTF-8 boundary
            if let Ok(s) = std::str::from_utf8(&combined[..adjusted_end_bytes]) {
                // Valid UTF-8 up to this point, process it
                let mut processed = s.to_owned();

                // Apply all replacements
                for replacement in &self.replacements {
                    processed = if self.bare_host.is_some() {
                        replace_at_host_end(
                            &processed,
                            &replacement.find,
                            &replacement.replace_with,
                        )
                    } else {
                        processed.replace(&replacement.find, &replacement.replace_with)
                    };
                }
                if let Some(bare_host) = &self.bare_host {
                    let rewritten = rewrite_bare_host_after(
                        &self.left_context,
                        &processed,
                        &bare_host.find,
                        &bare_host.replace_with,
                    );

                    let tail = processed.len().saturating_sub(HOST_LEFT_CONTEXT_LENGTH);
                    self.left_context
                        .extend_from_slice(&processed.as_bytes()[tail..]);
                    let excess = self
                        .left_context
                        .len()
                        .saturating_sub(HOST_LEFT_CONTEXT_LENGTH);
                    self.left_context.drain(..excess);

                    processed = rewritten.unwrap_or(processed);
                }

                // Save the overlap for the next chunk
                if is_last_chunk {
                    self.reset();
                } else {
                    self.overlap_buffer = combined[adjusted_end_bytes..].to_vec();
                }

                return processed.into_bytes();
            }
            adjusted_end_bytes -= 1;
        }

        // This should never happen, but handle it gracefully
        self.overlap_buffer = combined;
        Vec::new()
    }

    /// Moves `boundary` back until it splits neither a host nor a URL pattern, so
    /// the host boundary checks see the bytes on both sides of every match.
    fn host_safe_boundary(&self, bytes: &[u8], mut boundary: usize) -> usize {
        loop {
            let mut start = host_start(bytes, boundary);
            for replacement in self.replacements.iter().chain(&self.bare_host) {
                let find = replacement.find.as_bytes();
                let first = start.saturating_sub(find.len().saturating_sub(1));
                if let Some(split) = (first..start).find(|&index| bytes[index..].starts_with(find))
                {
                    start = split;
                }
            }

            if start == boundary {
                return boundary;
            }
            boundary = start;
        }
    }

    /// Reset the internal buffers (useful when reusing the replacer)
    pub fn reset(&mut self) {
        self.overlap_buffer.clear();
        self.left_context.clear();
    }
}

/// Returns where the `host:port` text that `boundary` splits starts, or
/// `boundary` when it splits none.
///
/// Text longer than [`MAX_AUTHORITY_LENGTH`] is no host, so it is split where it
/// is instead of being buffered.
fn host_start(bytes: &[u8], boundary: usize) -> usize {
    if !bytes.get(boundary).copied().is_some_and(is_host_char) {
        return boundary;
    }

    let length = bytes[..boundary]
        .iter()
        .rev()
        .take(MAX_AUTHORITY_LENGTH + 1)
        .take_while(|&&byte| is_host_char(byte))
        .count();
    if length > MAX_AUTHORITY_LENGTH {
        boundary
    } else {
        boundary - length
    }
}

// Note: The stream_process function has been removed in favor of using
// `StreamingPipeline` from the `streaming_processor` module, which provides
// a more comprehensive solution with compression support.

/// Helper function to create a `StreamingReplacer` for URL replacements
#[must_use]
pub fn create_url_replacer(
    origin_host: &str,
    origin_url: &str,
    request_host: &str,
    request_scheme: &str,
) -> StreamingReplacer {
    let request_url = format!("{request_scheme}://{request_host}");

    let mut replacements = vec![
        // Replace full URLs first (more specific)
        Replacement {
            find: origin_url.to_owned(),
            replace_with: request_url.clone(),
        },
    ];

    // Also handle HTTP variant if origin is HTTPS
    if origin_url.starts_with("https://") {
        let http_origin_url = origin_url.replace("https://", "http://");
        replacements.push(Replacement {
            find: http_origin_url,
            replace_with: request_url.clone(),
        });
    }

    // Replace protocol-relative URLs
    replacements.push(Replacement {
        find: format!("//{origin_host}"),
        replace_with: format!("//{request_host}"),
    });

    let mut replacer = StreamingReplacer::new(replacements);
    // Replace host in various contexts
    replacer.bare_host = Some(Replacement {
        find: origin_host.to_owned(),
        replace_with: request_host.to_owned(),
    });
    replacer
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use crate::streaming_processor::{Compression, PipelineConfig, StreamingPipeline};

    use super::*;

    type LiteralReplacements<'a> = &'a [(&'a str, &'a str)];

    fn build_replacer(pairs: LiteralReplacements<'_>) -> StreamingReplacer {
        StreamingReplacer::new(
            pairs
                .iter()
                .map(|&(find, replace_with)| Replacement {
                    find: find.to_owned(),
                    replace_with: replace_with.to_owned(),
                })
                .collect(),
        )
    }

    fn process_with_fixed_chunk_size(
        mut replacer: StreamingReplacer,
        content: &[u8],
        chunk_size: usize,
    ) -> String {
        let chunks: Vec<_> = content.chunks(chunk_size).collect();
        let mut result = Vec::new();

        for (index, chunk) in chunks.iter().enumerate() {
            let is_last_chunk = index == chunks.len() - 1;
            result.extend(replacer.process_chunk(chunk, is_last_chunk));
        }

        String::from_utf8(result).expect("output should be valid UTF-8")
    }

    fn process_with_explicit_splits(
        mut replacer: StreamingReplacer,
        content: &[u8],
        split_points: &[usize],
    ) -> String {
        let mut result = Vec::new();
        let mut start = 0_usize;

        for (index, end) in split_points.iter().copied().enumerate() {
            let is_last_chunk = index == split_points.len() - 1;
            result.extend(replacer.process_chunk(&content[start..end], is_last_chunk));
            start = end;
        }

        String::from_utf8(result).expect("output should be valid UTF-8")
    }

    #[test]
    fn replaces_across_chunk_and_utf8_boundaries() {
        let make_literal_replacer =
            || build_replacer(&[("https://origin.example.com", "https://test.example.com")]);
        let cases: [(_, _, &str, &[usize], _); 7] = [
            (
                "single chunk",
                make_literal_replacer(),
                "Visit https://origin.example.com for more info",
                &[],
                "Visit https://test.example.com for more info",
            ),
            (
                "middle of pattern",
                make_literal_replacer(),
                "Visit https://origin.example.com for more info",
                &[25],
                "Visit https://test.example.com for more info",
            ),
            ("empty final chunk", make_literal_replacer(), "", &[], ""),
            (
                "one-byte chunks",
                make_literal_replacer(),
                "https://origin.example.com",
                &[1, 2, 3, 4, 5, 6, 7, 8],
                "https://test.example.com",
            ),
            (
                "inside two-byte scalar",
                create_url_replacer("example.com", "https://example.com", "new.example", "https"),
                "https://example.com/før/bår/test",
                &[22],
                "https://new.example/før/bår/test",
            ),
            (
                "inside emoji",
                create_url_replacer(
                    "emoji.example",
                    "https://emoji.example",
                    "test.example",
                    "https",
                ),
                "🎉🎊🎋 https://emoji.example/more",
                &[2],
                "🎉🎊🎋 https://test.example/more",
            ),
            (
                "large chunks",
                create_url_replacer(
                    "example.com",
                    "https://example.com",
                    "test.example",
                    "https",
                ),
                "Visit https://example.com/page1 and then https://example.com/page2 for more info",
                &[50],
                "Visit https://test.example/page1 and then https://test.example/page2 for more info",
            ),
        ];
        for (case, replacer, input, interior_splits, expected) in cases {
            let splits = interior_splits
                .iter()
                .copied()
                .chain([input.len()])
                .collect::<Vec<_>>();
            let output = process_with_explicit_splits(replacer, input.as_bytes(), &splits);
            assert_eq!(
                output, expected,
                "{case}: should preserve every byte outside replaced matches"
            );
        }
    }

    #[test]
    fn test_url_replacer_comprehensive() {
        let mut replacer = create_url_replacer(
            "origin.example.com",
            "https://origin.example.com",
            "test.example.com",
            "https",
        );

        // Test comprehensive URL replacement scenarios
        let content = r#"
            <!-- Full HTTPS URLs -->
            <a href="https://origin.example.com/page">Link</a>
            
            <!-- HTTP URLs (should be upgraded to request scheme) -->
            <img src="http://origin.example.com/image.jpg">
            
            <!-- Protocol-relative URLs -->
            <script src="//origin.example.com/script.js"></script>
            
            <!-- JSON API responses -->
            {"api": "https://origin.example.com/api", "host": "origin.example.com"}
        "#;

        let processed = replacer.process_chunk(content.as_bytes(), true);
        let result = String::from_utf8(processed).expect("output should be valid UTF-8");

        // Verify all patterns were replaced
        assert!(result.contains("https://test.example.com/page"));
        assert!(result.contains("https://test.example.com/image.jpg"));
        assert!(result.contains("//test.example.com/script.js"));
        assert!(result.contains(r#""api": "https://test.example.com/api""#));
        assert!(result.contains(r#""host": "test.example.com""#));

        // Ensure no origin URLs remain
        assert!(!result.contains("origin.example.com"));
    }

    #[test]
    fn test_url_replacer_with_port() {
        let mut replacer = create_url_replacer(
            "origin.example.com:8080",
            "https://origin.example.com:8080",
            "test.example.com:9090",
            "https",
        );

        let content =
            b"Visit https://origin.example.com:8080/api or //origin.example.com:8080/resource";
        let processed = replacer.process_chunk(content, true);
        let result = String::from_utf8(processed).expect("output should be valid UTF-8");

        assert_eq!(
            result,
            "Visit https://test.example.com:9090/api or //test.example.com:9090/resource"
        );
    }

    #[test]
    fn test_url_replacer_mixed_protocols() {
        let mut replacer = create_url_replacer(
            "origin.example.com",
            "https://origin.example.com",
            "test.example.com",
            "http",
        );

        let content = r#"
            <a href="https://origin.example.com">HTTPS Link</a>
            <a href="http://origin.example.com">HTTP Link</a>
            <script src="//origin.example.com/script.js"></script>
        "#;

        let processed = replacer.process_chunk(content.as_bytes(), true);
        let result = String::from_utf8(processed).expect("output should be valid UTF-8");

        // When request is HTTP, all URLs should be replaced with HTTP
        assert!(result.contains("http://test.example.com"));
        assert!(!result.contains("https://test.example.com"));
        assert!(result.contains("//test.example.com/script.js"));
    }

    #[test]
    fn url_replacer_rewrites_only_whole_origin_hosts_at_every_chunk_size() {
        let cases = [
            (
                "origin URL",
                "https://example.com/x",
                "https://www.example.com/x",
            ),
            (
                "HTTP origin URL",
                "http://example.com/x",
                "https://www.example.com/x",
            ),
            (
                "protocol-relative origin URL",
                "//example.com/x",
                "//www.example.com/x",
            ),
            (
                "origin URL with port",
                "http://example.com:8443/x",
                "https://www.example.com:8443/x",
            ),
            (
                "bare origin host",
                r#"{"host":"example.com"}"#,
                r#"{"host":"www.example.com"}"#,
            ),
            (
                "repeated origin hosts",
                "example.com example.com example.com",
                "www.example.com www.example.com www.example.com",
            ),
            (
                "origin URLs after multibyte text",
                "\u{1f389}\u{601d}\u{6019} https://example.com/f\u{f8}r http://example.com",
                "\u{1f389}\u{601d}\u{6019} https://www.example.com/f\u{f8}r https://www.example.com",
            ),
            (
                "request host URL",
                "https://www.example.com/x",
                "https://www.example.com/x",
            ),
            ("sibling host", "cdn.example.com", "cdn.example.com"),
            (
                "sibling host URL",
                "https://cdn.example.com/x",
                "https://cdn.example.com/x",
            ),
            (
                "longer host URL",
                "https://example.com.test/x",
                "https://example.com.test/x",
            ),
            (
                "longer HTTP host URL",
                "http://example.com.test/x",
                "http://example.com.test/x",
            ),
            (
                "longer protocol-relative host",
                "//example.com.test/x",
                "//example.com.test/x",
            ),
            (
                "hyphenated longer host URL",
                "https://example.com-test.example/x",
                "https://example.com-test.example/x",
            ),
            (
                "underscored longer host URL",
                "https://example.com_assets.example/x",
                "https://example.com_assets.example/x",
            ),
            (
                "percent-encoded origin URL",
                "https%3A%2F%2Fexample.com%2Fa.jpg",
                "https%3A%2F%2Fwww.example.com%2Fa.jpg",
            ),
            (
                "unicode-escaped origin URL",
                r"https:\u002F\u002Fexample.com\u002Fa.jpg",
                r"https:\u002F\u002Fwww.example.com\u002Fa.jpg",
            ),
            (
                "hex-escaped origin URL",
                r"https:\x2f\x2fexample.com\x2fa.jpg",
                r"https:\x2f\x2fwww.example.com\x2fa.jpg",
            ),
            (
                "percent-encoded sibling host URL",
                "https%3A%2F%2Fcdn.example.com%2Fa.jpg",
                "https%3A%2F%2Fcdn.example.com%2Fa.jpg",
            ),
            (
                "letter after the origin host",
                "https://example.community.test/x",
                "https://example.community.test/x",
            ),
        ];

        for (case, input, expected) in cases {
            for chunk_size in 1..=input.len() {
                let replacer = create_url_replacer(
                    "example.com",
                    "https://example.com",
                    "www.example.com",
                    "https",
                );
                let output = process_with_fixed_chunk_size(replacer, input.as_bytes(), chunk_size);
                assert_eq!(
                    output, expected,
                    "{case}: should rewrite only whole origin hosts in {chunk_size}-byte chunks"
                );
            }
        }
    }

    #[test]
    fn url_replacer_rewrites_split_bare_hosts_with_underscores() {
        let input = "one my_site.example.com two my_site.example.com three";
        for chunk_size in 1..=input.len() {
            let replacer = create_url_replacer(
                "my_site.example.com",
                "https://my_site.example.com",
                "www.example.com",
                "https",
            );
            assert_eq!(
                process_with_fixed_chunk_size(replacer, input.as_bytes(), chunk_size),
                "one www.example.com two www.example.com three",
                "should rewrite bare hosts split into {chunk_size}-byte chunks"
            );
        }
    }

    #[test]
    fn url_replacer_releases_long_runs_of_host_characters() {
        let mut replacer = create_url_replacer(
            "example.com",
            "https://example.com",
            "www.example.com",
            "https",
        );
        let run = "a".repeat(10_000);

        let mut output = replacer.process_chunk(run.as_bytes(), false);
        assert!(
            output.len() > 9_000,
            "should not buffer a run that is too long to be a host name"
        );

        output.extend(replacer.process_chunk(b" https://example.com/x", true));
        let output = String::from_utf8(output).expect("output should be valid UTF-8");
        assert_eq!(
            output.strip_prefix(&run),
            Some(" https://www.example.com/x"),
            "should keep the run and rewrite the origin URL after it"
        );
    }

    #[test]
    fn url_replacer_keeps_left_context_when_it_splits_a_long_run() {
        let input = format!("{}.example.com/image.png", "a".repeat(260));
        for split in 1..input.len() {
            let replacer = create_url_replacer(
                "example.com",
                "https://example.com",
                "www.example.com",
                "https",
            );
            assert_eq!(
                process_with_explicit_splits(replacer, input.as_bytes(), &[split, input.len()]),
                input,
                "should leave the longer host unchanged when split at byte {split}"
            );
        }
    }

    #[test]
    fn url_replacer_drops_left_context_between_bodies() {
        let mut replacer = create_url_replacer(
            "example.com",
            "https://example.com",
            "www.example.com",
            "https",
        );
        let run = "a".repeat(400);

        replacer.process_chunk(run.as_bytes(), false);
        replacer.reset();
        assert_eq!(
            replacer.process_chunk(b"example.com", true),
            b"www.example.com",
            "should start a new body without context after a reset"
        );

        replacer.process_chunk(run.as_bytes(), true);
        assert_eq!(
            replacer.process_chunk(b"example.com", true),
            b"www.example.com",
            "should start a new body without context after the last chunk"
        );
    }

    #[test]
    fn test_process_chunk_utf8_boundary_cases() {
        struct Utf8BoundaryCase<'a> {
            name: &'a str,
            replacer: StreamingReplacer,
            content: &'a str,
            chunk_size: usize,
            expected_fragments: &'a [&'a str],
        }

        let cases = [
            Utf8BoundaryCase {
                name: "multibyte text with chunked url replacements",
                replacer: create_url_replacer(
                    "origin.com",
                    "https://origin.com",
                    "test.com",
                    "https",
                ),
                content: "https://origin.com/test \u{601d}\u{6019}\u{154f}\u{6d4b}\u{8bd5} https://origin.com/more",
                chunk_size: 20,
                expected_fragments: &[
                    "https://test.com/test",
                    "https://test.com/more",
                    "\u{601d}\u{6019}\u{154f}\u{6d4b}\u{8bd5}",
                ],
            },
            Utf8BoundaryCase {
                name: "small chunks preserve utf8 without replacements",
                replacer: create_url_replacer("test.com", "https://test.com", "new.com", "https"),
                content: "Some text \u{601d}\u{6019}\u{154f}\u{6d4b}\u{8bd5} more text with \u{1f389} emoji",
                chunk_size: 8,
                expected_fragments: &[
                    "Some text",
                    "\u{601d}\u{6019}\u{154f}\u{6d4b}\u{8bd5}",
                    "\u{1f389} emoji",
                ],
            },
        ];

        for case in cases {
            let result = process_with_fixed_chunk_size(
                case.replacer,
                case.content.as_bytes(),
                case.chunk_size,
            );

            for expected_fragment in case.expected_fragments {
                assert!(
                    result.contains(expected_fragment),
                    "case `{}` should contain `{}` but was `{}`",
                    case.name,
                    expected_fragment,
                    result
                );
            }
        }
    }

    #[test]
    fn applies_literal_replacements_in_order() {
        let cases: [(_, LiteralReplacements<'_>, _, _); 7] = [
            (
                "independent literals",
                &[("color", "colour"), ("gray", "grey")],
                "The color is gray, not light gray.",
                "The colour is grey, not light grey.",
            ),
            (
                "absolute and protocol-relative URLs",
                &[
                    ("https://origin.example.com", "https://test.example.com"),
                    ("//origin.example.com", "//test.example.com"),
                ],
                "<a href='https://origin.example.com'>Link</a> and //origin.example.com/resource",
                "<a href='https://test.example.com'>Link</a> and //test.example.com/resource",
            ),
            (
                "longer pattern first",
                &[("hello world", "greetings universe"), ("hello", "hi")],
                "Say hello world and hello there!",
                "Say greetings universe and hi there!",
            ),
            (
                "overlapping matches",
                &[("abc", "xyz"), ("bcd", "123")],
                "abcdef",
                "xyzdef",
            ),
            (
                "empty replacement",
                &[("REMOVE_ME", "")],
                "Keep this REMOVE_ME but not this",
                "Keep this  but not this",
            ),
            (
                "case sensitivity",
                &[("Hello", "Hi")],
                "Hello world, hello there, HELLO!",
                "Hi world, hello there, HELLO!",
            ),
            (
                "literal metacharacters",
                &[("cost: $10.99", "price: €9.99"), ("[TAG]", "<LABEL>")],
                "The cost: $10.99 [TAG] is final",
                "The price: €9.99 <LABEL> is final",
            ),
        ];
        for (case, replacements, input, expected) in cases {
            let output = build_replacer(replacements).process_chunk(input.as_bytes(), true);
            assert_eq!(
                output,
                expected.as_bytes(),
                "{case}: should replace exact literal matches"
            );
        }
    }

    #[test]
    fn stream_pipeline_preserves_content_when_flushing_replacements() {
        let foo = [("foo", "bar")];
        let hello = [("hello", "hi")];
        let repeated_input = "OLD content ".repeat(1000);
        let repeated_expected = "NEW content ".repeat(1000);
        let cases: [(_, LiteralReplacements<'_>, &str, _, &str); 4] = [
            (
                "one read",
                &[("foo", "bar"), ("hello", "hi")],
                "hello world, foo is foo",
                50,
                "hi world, bar is bar",
            ),
            (
                "large input",
                &[("OLD", "NEW")],
                &repeated_input,
                1024,
                &repeated_expected,
            ),
            ("empty input", &foo, "", 8192, ""),
            (
                "pattern crosses reads",
                &hello,
                "hello world",
                3,
                "hi world",
            ),
        ];
        for (case, replacements, input, chunk_size, expected) in cases {
            let config = PipelineConfig {
                input_compression: Compression::None,
                output_compression: Compression::None,
                chunk_size,
            };
            let mut pipeline = StreamingPipeline::new(config, build_replacer(replacements));
            let mut output = Vec::new();
            pipeline
                .process(Cursor::new(input.as_bytes()), &mut output)
                .unwrap_or_else(|error| panic!("{case}: should process input: {error:?}"));
            assert_eq!(
                output,
                expected.as_bytes(),
                "{case}: should flush exact rewritten output"
            );
        }
    }
}
