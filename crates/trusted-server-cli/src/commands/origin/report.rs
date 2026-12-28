//! The probe's result model and its two renderings.
//!
//! Every axis and every verdict is **blocking**. That is not a style choice:
//! `origin_is_cookie_independent = true` asserts that cookies do not change the origin's
//! HTML, and no single response shows whether that holds. This probe is the only control,
//! which is why a failure exits non-zero rather than printing a warning.

use serde::{Deserialize, Serialize};

/// How far apart two responses were, when they differed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Difference {
    /// Byte offset of the first divergence.
    pub offset: usize,
    /// Short, escaped context from the first arm.
    pub left: String,
    /// Short, escaped context from the second arm.
    pub right: String,
}

/// One comparison between two fetches that differ in exactly one request signal.
///
/// The two arms are compared as a cache would store them: the response's policy headers
/// followed by its body. A byte offset in [`Difference`] is therefore an offset into that
/// representation, not into the HTML.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AxisResult {
    /// Axis name. Usually the request header this axis varies; the `bot` and `prefetch`
    /// axes are named for the request class they test instead.
    pub name: String,
    /// What the two arms varied.
    pub description: String,
    /// `None` when the arms matched.
    pub difference: Option<Difference>,
    /// Whether every sample declares this signal in `Vary` and that permits variation.
    ///
    /// Always false for self-identity, cookie, and decoded encoding comparisons:
    /// the template cache requires those bodies to match regardless of `Vary`.
    #[serde(default)]
    pub covered_by_vary: bool,
}

impl AxisResult {
    /// Whether the two arms returned different bytes, before asking whether that is safe.
    #[must_use]
    pub fn differs(&self) -> bool {
        self.difference.is_some()
    }

    /// Whether this axis is safe.
    ///
    /// Differences pass only when [`Self::covered_by_vary`] permits them. Cookie,
    /// self-identity, and decoded encoding differences always fail.
    #[must_use]
    pub fn passed(&self) -> bool {
        !self.differs() || self.covered_by_vary
    }
}

/// One check on the origin's response headers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerdictResult {
    /// Verdict name, as printed.
    pub name: String,
    /// Whether the origin satisfied it.
    pub passed: bool,
    /// What was observed, pass or fail.
    pub detail: String,
}

/// Everything the probe learned about one URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UrlReport {
    /// The URL probed.
    pub url: String,
    /// Comparison axes, in the order they ran.
    pub axes: Vec<AxisResult>,
    /// Response-header verdicts.
    pub verdicts: Vec<VerdictResult>,
}

impl UrlReport {
    /// Whether every axis and verdict passed.
    #[must_use]
    pub fn passed(&self) -> bool {
        self.axes.iter().all(AxisResult::passed) && self.verdicts.iter().all(|v| v.passed)
    }
}

/// The whole probe run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeReport {
    /// One entry per `--url`.
    pub urls: Vec<UrlReport>,
}

impl ProbeReport {
    /// Whether the origin may be declared shareable on the evidence gathered.
    ///
    /// A single failing axis or verdict on a single URL is enough to say no.
    #[must_use]
    pub fn passed(&self) -> bool {
        !self.urls.is_empty() && self.urls.iter().all(UrlReport::passed)
    }

    /// Render for a human reader.
    #[must_use]
    pub fn render_text(&self) -> String {
        let mut out = String::new();
        for url in &self.urls {
            out.push_str(&format!("{}\n", url.url));
            for axis in &url.axes {
                match &axis.difference {
                    None => {
                        out.push_str(&format!("  PASS  {:<16} {}\n", axis.name, axis.description))
                    }
                    Some(_) if axis.covered_by_vary => out.push_str(&format!(
                        "  PASS  {:<16} {} — differs, but the origin declares it in \
                         Vary, so the cache keys on it\n",
                        axis.name, axis.description
                    )),
                    Some(difference) => {
                        out.push_str(&format!(
                            "  FAIL  {:<16} {} — differs at byte {}\n",
                            axis.name, axis.description, difference.offset
                        ));
                        out.push_str(&format!("          a: {}\n", difference.left));
                        out.push_str(&format!("          b: {}\n", difference.right));
                    }
                }
            }
            for verdict in &url.verdicts {
                let label = if verdict.passed { "PASS" } else { "FAIL" };
                out.push_str(&format!(
                    "  {label}  {:<16} {}\n",
                    verdict.name, verdict.detail
                ));
            }
            out.push('\n');
        }

        out.push_str(if self.passed() {
            "VERDICT: shareable on the URLs sampled.\n"
        } else {
            "VERDICT: NOT shareable. Do not enable origin_is_cookie_independent.\n"
        });
        out.push_str(LIMITS);
        out
    }
}

/// Printed on every run, pass or fail.
///
/// An operator who reads only a green verdict will over-generalize it, and both of these
/// limits are invisible from the output itself.
pub const LIMITS: &str = "\nLimits of this result:\n  \
     - Runs from one client address, so origin personalization keyed on the forwarded\n    \
       client IP (geo, rate-class) is undetectable here.\n  \
     - Covers the URLs sampled, not the origin as a whole.\n  \
     - Sends synthetic cookies. An origin that personalizes only for a genuine\n    \
       authenticated session shows no difference unless you supply that session's\n    \
       cookies in TRUSTED_SERVER_PROBE_COOKIES.\n  \
     - Compares the body and the policy headers a cache stores with it, not every\n    \
       response header. A difference in a field outside that set is not reported.\n  \
     - Varies only the signals it has axes for. Accept-Language, Referer and client\n    \
       hints are never varied, so locale-based personalization would not be seen.\n  \
     - Compares a handful of back-to-back requests, so variation on a slower cycle\n    \
       (an hourly rotation, a low-frequency experiment bucket) can fall between them.\n";

/// First byte at which two representations diverge, with a short escaped window from each.
///
/// Returns `None` when they are identical.
#[must_use]
pub fn first_difference(left: &[u8], right: &[u8]) -> Option<Difference> {
    if left == right {
        return None;
    }
    let offset = left
        .iter()
        .zip(right.iter())
        .position(|(a, b)| a != b)
        .unwrap_or_else(|| left.len().min(right.len()));
    Some(Difference {
        offset,
        left: context_window(left, offset),
        right: context_window(right, offset),
    })
}

/// A bounded, escaped excerpt starting at `offset`.
///
/// Bounded because this is publisher HTML: it can be large, and it can contain bytes that
/// would corrupt a terminal.
fn context_window(bytes: &[u8], offset: usize) -> String {
    const WINDOW: usize = 48;
    let end = bytes.len().min(offset + WINDOW);
    let slice = bytes.get(offset..end).unwrap_or_default();
    let mut rendered = String::with_capacity(slice.len());
    for &byte in slice {
        match byte {
            b'\n' => rendered.push_str("\\n"),
            b'\r' => rendered.push_str("\\r"),
            b'\t' => rendered.push_str("\\t"),
            0x20..=0x7e => rendered.push(byte as char),
            _ => rendered.push_str(&format!("\\x{byte:02x}")),
        }
    }
    if end < bytes.len() {
        rendered.push('…');
    }
    if rendered.is_empty() {
        "<end of body>".to_owned()
    } else {
        rendered
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn axis(name: &str, difference: Option<Difference>) -> AxisResult {
        AxisResult {
            name: name.to_owned(),
            description: "test".to_owned(),
            difference,
            covered_by_vary: false,
        }
    }

    fn verdict(name: &str, passed: bool) -> VerdictResult {
        VerdictResult {
            name: name.to_owned(),
            passed,
            detail: "test".to_owned(),
        }
    }

    #[test]
    fn first_difference_reports_byte_offset_and_safe_context() {
        let long = vec![b'x'; 500];
        let mut other = long.clone();
        other[0] = b'y';
        let bound = format!("{}…", "x".repeat(48));
        let differing = format!("y{}…", "x".repeat(47));
        let cases = [
            (
                "identical",
                b"<html>ok</html>".as_slice(),
                b"<html>ok</html>".as_slice(),
                None,
            ),
            (
                "different suffix",
                b"<html>aaa</html>",
                b"<html>bbb</html>",
                Some((6, "aaa</html>", "bbb</html>")),
            ),
            (
                "shorter left",
                b"<html>",
                b"<html>more",
                Some((6, "<end of body>", "more")),
            ),
            (
                "nonprintable context",
                b"a\x00\x01",
                b"b\x00\x01",
                Some((0, r"a\x00\x01", r"b\x00\x01")),
            ),
            (
                "bounded excerpt",
                long.as_slice(),
                other.as_slice(),
                Some((0, bound.as_str(), differing.as_str())),
            ),
        ];
        for (case, left, right, expected) in cases {
            let difference = first_difference(left, right);
            assert_eq!(
                difference.as_ref().map(|difference| (
                    difference.offset,
                    difference.left.as_str(),
                    difference.right.as_str()
                )),
                expected,
                "{case}: should report exact first difference and readable excerpts"
            );
        }
    }

    #[test]
    fn shareability_requires_observations_and_every_url_axis_and_verdict_to_pass() {
        let good = UrlReport {
            url: "https://example.com/a".to_owned(),
            axes: vec![axis("cookie", None)],
            verdicts: vec![verdict("freshness", true)],
        };
        let mut failed_axis = good.clone();
        failed_axis.axes.push(axis(
            "user-agent",
            Some(Difference {
                offset: 0,
                left: "a".to_owned(),
                right: "b".to_owned(),
            }),
        ));
        let mut failed_verdict = good.clone();
        failed_verdict.verdicts.push(verdict("set-cookie", false));
        let mut failed_url = good.clone();
        failed_url.url = "https://example.com/b".to_owned();
        failed_url.verdicts = vec![verdict("freshness", false)];
        for (case, urls, expected) in [
            ("failed axis", vec![failed_axis], false),
            ("failed verdict", vec![failed_verdict], false),
            ("one failed URL", vec![good.clone(), failed_url], false),
            ("empty run", vec![], false),
            ("all controls pass", vec![good], true),
        ] {
            assert_eq!(
                ProbeReport { urls }.passed(),
                expected,
                "{case}: should classify shareability across observations"
            );
        }
    }

    #[test]
    fn rendered_text_always_states_the_limits() {
        let report = ProbeReport {
            urls: vec![UrlReport {
                url: "https://example.com/a".to_owned(),
                axes: vec![axis("cookie", None)],
                verdicts: vec![verdict("freshness", true)],
            }],
        };
        let rendered = report.render_text();

        assert!(rendered.contains("VERDICT: shareable"));
        assert!(
            rendered.contains("one client address"),
            "a green verdict is the most likely to be over-generalized, so the limits print too"
        );
    }
}
