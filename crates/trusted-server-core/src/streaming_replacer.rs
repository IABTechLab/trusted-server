//! Generic streaming replacer for processing large content.
//!
//! This module provides functionality for replacing patterns in content
//! in streaming fashion, handling content that may be split across multiple chunks.

use memchr::memmem;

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
    // Each rule consumes the previous rule's output, including matches split across calls.
    pending: Vec<Vec<u8>>,
}

impl StreamingReplacer {
    /// Creates a new `StreamingReplacer` with the given replacements.
    ///
    /// # Arguments
    ///
    /// * `replacements` - List of string replacements to perform
    #[must_use]
    pub fn new(replacements: Vec<Replacement>) -> Self {
        Self {
            replacements,
            pending: Vec::new(),
        }
    }

    /// Apply literal replacements in order without decoding the surrounding bytes.
    ///
    /// Each nonempty pattern retains at most its length minus one bytes between
    /// chunks. The final call flushes every rule, even when the input is empty.
    pub fn process_chunk(&mut self, chunk: &[u8], is_last_chunk: bool) -> Vec<u8> {
        self.pending.resize_with(self.replacements.len(), Vec::new);
        let mut output = chunk.to_vec();
        for (rule, pending) in self.replacements.iter().zip(&mut self.pending) {
            let pattern = rule.find.as_bytes();
            if pattern.is_empty() {
                continue;
            }

            pending.append(&mut output);
            let mut start = 0;
            for pos in memmem::find_iter(pending.as_slice(), pattern) {
                output.extend_from_slice(&pending[start..pos]);
                output.extend_from_slice(rule.replace_with.as_bytes());
                start = pos + pattern.len();
            }

            // A complete match can consume part or all of the potential overlap.
            let end = if is_last_chunk {
                pending.len()
            } else {
                start.max(pending.len().saturating_sub(pattern.len() - 1))
            };
            output.extend_from_slice(&pending[start..end]);
            pending.drain(..end);
        }
        output
    }

    /// Discard partial matches before processing a new stream.
    pub fn reset(&mut self) {
        self.pending.clear();
    }
}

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

    // Replace host in various contexts
    replacements.push(Replacement {
        find: origin_host.to_owned(),
        replace_with: request_host.to_owned(),
    });

    StreamingReplacer::new(replacements)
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
    fn preserves_non_utf8_bytes_across_url_rewrites() {
        let input = b"@import 'http://origin.example/a';/* \xA9 */a{background:url(//origin.example/b)}\xA9";
        let expected =
            b"@import 'https://cdn.example/a';/* \xA9 */a{background:url(//cdn.example/b)}\xA9";
        let make_replacer = || {
            create_url_replacer(
                "origin.example",
                "https://origin.example",
                "cdn.example",
                "https",
            )
        };

        for split in 0..=input.len() {
            let mut replacer = make_replacer();
            let mut output = replacer.process_chunk(&input[..split], false);
            output.extend(replacer.process_chunk(&input[split..], true));
            assert_eq!(output, expected, "should preserve bytes at split {split}");
        }

        let config = PipelineConfig {
            input_compression: Compression::None,
            output_compression: Compression::None,
            chunk_size: 1,
        };
        let mut output = Vec::new();
        StreamingPipeline::new(config, make_replacer())
            .process(Cursor::new(input), &mut output)
            .expect("should stream CSS one byte at a time");
        assert_eq!(output, expected, "should flush the final non-UTF-8 byte");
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
    fn streams_ordered_replacements_with_bounded_overlap() {
        let mut replacer = build_replacer(&[("aa", "b"), ("bb", "c")]);
        let mut output = replacer.process_chunk(b"\xA9", false);
        for _ in 0..1024 {
            output.extend(replacer.process_chunk(b"a", false));
            assert!(
                replacer.pending.iter().all(|bytes| bytes.len() < 2),
                "each rule should retain at most one byte"
            );
        }
        output.extend(replacer.process_chunk(b"", true));
        let mut expected = vec![0xA9];
        expected.extend([b'c'; 256]);
        assert_eq!(
            output, expected,
            "adjacent matches should feed the next rule"
        );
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
