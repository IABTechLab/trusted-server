//! Node.js version pin: parsing `.tool-versions` and comparing `node --version`.
//!
//! Shared by `build.rs` and the crate's unit tests through `#[path]`, so it
//! depends only on `std`.

/// Return the `nodejs` version pinned in `.tool-versions` content.
///
/// Ignores blank lines and `#` comments. When the entry lists several
/// versions, the first one is the pin.
///
/// # Errors
///
/// Returns a message when no `nodejs` entry with a version is present.
pub(crate) fn pinned_node_version(tool_versions: &str) -> Result<String, String> {
    tool_versions
        .lines()
        .map(|line| line.split('#').next().unwrap_or_default())
        .find_map(|line| {
            let mut fields = line.split_whitespace();
            (fields.next() == Some("nodejs"))
                .then(|| fields.next())
                .flatten()
        })
        .map(str::to_owned)
        .ok_or_else(|| "no `nodejs <version>` entry".to_owned())
}

/// Return the version reported by `node --version`, without its `v` prefix.
pub(crate) fn normalize_node_version(output: &str) -> &str {
    let trimmed = output.trim();
    trimmed.strip_prefix('v').unwrap_or(trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_nodejs_entry() {
        let content = "fastly    16.0.0\nnodejs    24.20.0\nviceroy   0.22.0\n";

        let version = pinned_node_version(content).expect("should find the nodejs entry");

        assert_eq!(version, "24.20.0", "should return the pinned version");
    }

    #[test]
    fn takes_the_first_of_several_versions_and_skips_comments() {
        let content = "# nodejs 1.0.0\nnodejs 24.20.0 22.0.0 # fallback\n";

        let version = pinned_node_version(content).expect("should find the nodejs entry");

        assert_eq!(version, "24.20.0", "should return the first listed version");
    }

    #[test]
    fn rejects_a_missing_or_empty_entry() {
        for content in ["rust 1.98.1\n", "nodejs\n", "nodejsx 24.20.0\n"] {
            pinned_node_version(content).expect_err("should reject content without a nodejs pin");
        }
    }

    #[test]
    fn strips_the_v_prefix_and_whitespace() {
        assert_eq!(
            normalize_node_version("v24.20.0\n"),
            "24.20.0",
            "should strip the prefix and newline"
        );
        assert_eq!(
            normalize_node_version("24.20.0"),
            "24.20.0",
            "should accept output without a prefix"
        );
    }
}
