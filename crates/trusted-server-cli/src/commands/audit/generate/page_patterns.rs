//! Derives `page_patterns` globs from the paths a slot was actually observed on.
//!
//! A slot seen on `/news/story-abc` should serve every article in that section,
//! not just that one URL — but nothing here extrapolates beyond a *witnessed*
//! section. Each observed path contributes the section prefix it belongs to and
//! nothing else, so a crawl that never visited `/reviews` never claims it.
//!
//! Each section yields a pair, because one glob cannot cover both halves:
//! `*` crosses `/` in this glob dialect, so `/news/*` matches `/news/a/b` but
//! **not** the bare `/news` landing page. Emitting only the star form silently
//! drops the landing page from the slot.

use std::collections::BTreeSet;

/// The root pattern, matching only the site root.
const ROOT_PATTERN: &str = "/";

/// Expands observed page paths into the glob set a slot should carry.
///
/// `section_segment` is the index the section is taken from, matching the
/// config key of the same name: a path is reduced to its first
/// `section_segment + 1` segments, which is the prefix every page of that
/// section shares. A shorter observed landing path is emitted literally; only
/// the actual site root contributes `/`.
///
/// Results are deduplicated and ordered with `/` first, then alphabetically, so
/// re-running against unchanged evidence produces an unchanged file.
pub(super) fn patterns_for_paths<'a>(
    paths: impl IntoIterator<Item = &'a str>,
    section_segment: usize,
) -> Vec<String> {
    let mut patterns: BTreeSet<String> = BTreeSet::new();
    let mut has_root = false;

    for path in paths {
        let segments: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
        if segments.len() <= section_segment {
            if segments.is_empty() {
                has_root = true;
            } else {
                patterns.insert(glob::Pattern::escape(path));
            }
            continue;
        }
        let prefix = glob::Pattern::escape(&format!("/{}", segments[..=section_segment].join("/")));
        // The landing page and everything beneath it.
        patterns.insert(prefix.clone());
        patterns.insert(format!("{prefix}/*"));
    }

    let mut out = Vec::with_capacity(patterns.len() + usize::from(has_root));
    if has_root {
        out.push(ROOT_PATTERN.to_string());
    }
    out.extend(patterns);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_page_patterns_match_witnessed_sections_and_compile() {
        struct Case {
            label: &'static str,
            paths: &'static [&'static str],
            segment: usize,
            expected: &'static [&'static str],
            matches_source: bool,
        }
        const ROOT_AND_SECTIONS: &[&str] = &["/", "/deals", "/deals/*", "/news", "/news/*"];
        for case in [
            Case {
                label: "article only",
                paths: &["/news/story-abc"],
                segment: 0,
                expected: &["/news", "/news/*"],
                matches_source: false,
            },
            Case {
                label: "root before sorted sections",
                paths: &["/deals/x", "/", "/news/y"],
                segment: 0,
                expected: ROOT_AND_SECTIONS,
                matches_source: false,
            },
            Case {
                label: "landing and article deduplicated",
                paths: &["/news", "/news/story-abc"],
                segment: 0,
                expected: &["/news", "/news/*"],
                matches_source: false,
            },
            Case {
                label: "locale prefix",
                paths: &["/en/news/story", "/en/deals/x", "/en"],
                segment: 1,
                expected: &["/en", "/en/deals", "/en/deals/*", "/en/news", "/en/news/*"],
                matches_source: false,
            },
            Case {
                label: "literal glob metacharacters",
                paths: &["/news[local]/story"],
                segment: 0,
                expected: &["/news[[]local[]]", "/news[[]local[]]/*"],
                matches_source: true,
            },
            Case {
                label: "original crawl order",
                paths: &["/news/a", "/deals/b", "/"],
                segment: 0,
                expected: ROOT_AND_SECTIONS,
                matches_source: false,
            },
            Case {
                label: "reversed crawl order",
                paths: &["/", "/deals/b", "/news/a"],
                segment: 0,
                expected: ROOT_AND_SECTIONS,
                matches_source: false,
            },
            Case {
                label: "hyphenated section",
                paths: &["/", "/news/story", "/site-news/x"],
                segment: 0,
                expected: &["/", "/news", "/news/*", "/site-news", "/site-news/*"],
                matches_source: false,
            },
            Case {
                label: "no paths",
                paths: &[],
                segment: 0,
                expected: &[],
                matches_source: false,
            },
        ] {
            let patterns = patterns_for_paths(case.paths.iter().copied(), case.segment);
            assert_eq!(
                patterns, case.expected,
                "{}: should generate the exact pattern set",
                case.label
            );
            for pattern in &patterns {
                trusted_server_core::creative_opportunities::validate_page_pattern(pattern)
                    .unwrap_or_else(|error| {
                        panic!("{}: should compile {pattern}: {error}", case.label)
                    });
            }
            if case.matches_source {
                assert!(
                    patterns.iter().any(|pattern| glob::Pattern::new(pattern)
                        .expect("should compile escaped glob")
                        .matches(case.paths[0])),
                    "{}: should match the original path",
                    case.label
                );
            }
        }
    }
}
