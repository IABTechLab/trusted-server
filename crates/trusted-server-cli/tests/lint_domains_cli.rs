//! End-to-end tests for `ts dev lint domains`, exercising the `ts`
//! binary as a whole: exit codes, stdout, and stderr.
//!
//! The pure-function and collector logic is covered by inline unit
//! tests in `src/commands/dev/lint/domains.rs`; this file locks the
//! binary-observable contract (exit 0 / 1 / 2, report shape).

mod common;

use assert_cmd::Command;
use predicates::prelude::*;
use tempfile::TempDir;

/// Build the `ts` command rooted at `dir`.
fn ts_in(dir: &TempDir) -> Command {
    let mut cmd = Command::cargo_bin("ts").expect("should locate the ts binary");
    cmd.current_dir(dir.path());
    cmd
}

/// A repo with one committed clean file and HEAD established.
fn repo_with_initial_commit() -> TempDir {
    let temp = tempfile::tempdir().expect("should create tempdir");
    let repo = common::init_repo(temp.path());
    std::fs::write(temp.path().join("ok.rs"), "fn ok() {}\n").expect("should write ok.rs");
    common::stage_all(&repo);
    common::commit_all(&repo, "initial");
    temp
}

// === --staged mode ===

#[test]
fn staged_scan_exits_zero_without_new_violations() {
    let temp = repo_with_initial_commit();
    let repo = gix::open(temp.path()).expect("should reopen repo");
    let assert_clean = |case: &str| {
        common::stage_all(&repo);
        let output = ts_in(&temp)
            .args(["dev", "lint", "domains", "--staged"])
            .output()
            .expect("should run staged lint");
        assert_eq!(
            output.status.code(),
            Some(0),
            "{case}: should report no violations: {output:?}"
        );
    };

    assert_clean("clean index");
    std::fs::write(
        temp.path().join("sec.rs"),
        "let x = \"https://evil.com\"; // allow-domain: evil.com\n",
    )
    .expect("should write suppressed file");
    assert_clean("suppressed addition");

    std::fs::write(
        temp.path().join("old.rs"),
        "let bad = \"https://test.com\";\n",
    )
    .expect("should write pre-existing violation");
    common::stage_all(&repo);
    common::commit_all(&repo, "commit pre-existing violation");
    std::fs::write(temp.path().join("clean.rs"), "let ok = 1;\n")
        .expect("should write clean addition");
    assert_clean("unrelated clean change");
    common::commit_all(&repo, "unrelated clean change");

    std::fs::rename(temp.path().join("old.rs"), temp.path().join("new.rs"))
        .expect("should rename without edits");
    assert_clean("pure rename");
    common::commit_all(&repo, "pure rename");

    std::fs::remove_file(temp.path().join("new.rs")).expect("should delete committed file");
    assert_clean("deletion");
}

/// Spec test case 25: non-UTF-8 staged paths are reported (not
/// skipped) with a lossy-path stderr warning. Linux-only — macOS
/// rejects non-UTF-8 filenames with `EILSEQ`.
#[cfg(target_os = "linux")]
#[test]
fn staged_non_utf8_path_warns_and_reports() {
    use std::os::unix::ffi::OsStrExt;

    let temp = repo_with_initial_commit();
    let repo = gix::open(temp.path()).expect("should reopen repo");
    let name = std::ffi::OsStr::from_bytes(&[0x66, 0x6f, 0xff, 0x6f, 0x2e, 0x72, 0x73]);
    std::fs::write(temp.path().join(name), "let bad = \"https://test.com\";\n")
        .expect("should write non-utf8-named file");
    common::stage_all(&repo);

    ts_in(&temp)
        .args(["dev", "lint", "domains", "--staged"])
        .assert()
        .code(1)
        .stdout(predicate::str::contains("disallowed host test.com"))
        .stderr(predicate::str::contains("not valid UTF-8"));
}

/// Multi-hunk same-file edit: both added regions are scanned and
/// both violations reported with their correct new-side line numbers.
#[test]
fn staged_multi_hunk_reports_both_added_violations() {
    let temp = tempfile::tempdir().expect("should create tempdir");
    let repo = common::init_repo(temp.path());
    std::fs::write(
        temp.path().join("a.rs"),
        "alpha\nbeta\ngamma\ndelta\nepsilon\n",
    )
    .expect("should write initial");
    common::stage_all(&repo);
    common::commit_all(&repo, "initial");

    std::fs::write(
        temp.path().join("a.rs"),
        "alpha\nlet bad1 = \"https://test.com\";\nbeta\ngamma\ndelta\nlet bad2 = \"https://partner.com\";\nepsilon\n",
    )
    .expect("should write multi-hunk");
    common::stage_all(&repo);

    ts_in(&temp)
        .args(["dev", "lint", "domains", "--staged"])
        .assert()
        .code(1)
        .stdout(predicate::str::contains("a.rs:2: disallowed host test.com"))
        .stdout(predicate::str::contains(
            "a.rs:6: disallowed host partner.com",
        ));
}

/// One staged violation in every output format: the human report, the
/// `--verbose` run (the same stdout, with progress on stderr), and the JSON
/// shape: `count`, `files_affected`, and each violation's `path`, `line_no`,
/// `host`, `line` fields.
#[test]
fn staged_violation_preserves_human_json_and_verbose_output() {
    let temp = repo_with_initial_commit();
    let repo = gix::open(temp.path()).expect("should reopen repo");
    std::fs::write(
        temp.path().join("bad.rs"),
        "let bad = \"https://test.com\";\n",
    )
    .expect("should write bad.rs");
    common::stage_all(&repo);

    let human = ts_in(&temp)
        .args(["dev", "lint", "domains", "--staged"])
        .assert()
        .code(1)
        .stdout(predicate::str::contains(
            "bad.rs:1: disallowed host test.com",
        ))
        .stdout(predicate::str::contains("1 disallowed host(s) found"));
    let verbose = ts_in(&temp)
        .args(["dev", "lint", "domains", "--staged", "--verbose"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("scanned"))
        .stderr(predicate::str::contains("bad.rs"));
    assert_eq!(
        human.get_output().stdout,
        verbose.get_output().stdout,
        "verbose: should preserve the human report and put progress on stderr"
    );

    let assert = ts_in(&temp)
        .args(["dev", "lint", "domains", "--staged", "--format", "json"])
        .assert()
        .code(1);
    let stdout =
        String::from_utf8(assert.get_output().stdout.clone()).expect("stdout should be UTF-8");
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).expect("stdout should be valid JSON");

    assert_eq!(parsed["count"], 1, "JSON: should count one violation");
    assert_eq!(parsed["files_affected"], 1);
    let v = &parsed["violations"][0];
    assert_eq!(v["path"], "bad.rs");
    assert_eq!(v["line_no"], 1);
    assert_eq!(v["host"], "test.com");
    assert_eq!(v["line"], "let bad = \"https://test.com\";");
}

// === --changed-vs mode ===

#[test]
fn changed_vs_reports_feature_branch_lines() {
    let temp = tempfile::tempdir().expect("should create tempdir");
    let repo = common::init_repo(temp.path());
    std::fs::write(temp.path().join("a.rs"), "let ok = 1;\n").expect("should write base");
    common::stage_all(&repo);
    common::commit_all(&repo, "base");

    common::create_and_checkout_branch(&repo, "feature");
    std::fs::write(
        temp.path().join("a.rs"),
        "let ok = 1;\nlet bad = \"https://test.com\";\n",
    )
    .expect("should write feature change");
    common::stage_all(&repo);
    common::commit_all(&repo, "feature change");

    ts_in(&temp)
        .args(["dev", "lint", "domains", "--changed-vs", "main"])
        .assert()
        .code(1)
        .stdout(predicate::str::contains("disallowed host test.com"));
}

/// Spec case 28: when HEAD is behind the base ref, the merge-base
/// is HEAD itself and the diff is empty — so no violations are
/// reported even if the base ref has introduced one. This exercises
/// the merge-base path with an "anti-symmetric" topology.
#[test]
fn changed_vs_branch_behind_base_reports_nothing() {
    let temp = tempfile::tempdir().expect("should create tempdir");
    let repo = common::init_repo(temp.path());

    // Base: a single clean commit on `main`.
    std::fs::write(temp.path().join("a.rs"), "let ok = 1;\n").expect("should write base");
    common::stage_all(&repo);
    common::commit_all(&repo, "base");

    // Branch from `main` at the base commit (no further commits on
    // the feature branch — HEAD is at the merge-base).
    common::create_and_checkout_branch(&repo, "feature");

    // Advance `main` past the merge-base with a commit that, if
    // wrongly attributed to the feature branch, would be a
    // violation. Then move HEAD back to `feature`.
    use gix::refs::transaction::{Change, LogChange, PreviousValue, RefEdit, RefLog};
    use gix::refs::{FullName, Target};
    let main_ref: FullName = "refs/heads/main".try_into().expect("valid ref name");
    let head_edit = RefEdit {
        change: Change::Update {
            log: LogChange {
                mode: RefLog::AndReference,
                force_create_reflog: false,
                message: gix::bstr::BString::from("switch to main"),
            },
            expected: PreviousValue::Any,
            new: Target::Symbolic(main_ref),
        },
        name: "HEAD".try_into().expect("HEAD"),
        deref: false,
    };
    repo.edit_reference(head_edit)
        .expect("should switch HEAD to main");
    std::fs::write(
        temp.path().join("a.rs"),
        "let ok = 1;\nlet ahead = \"https://test.com\";\n",
    )
    .expect("should write main-ahead change");
    common::stage_all(&repo);
    common::commit_all(&repo, "main: ahead of feature");

    // Move HEAD back to feature.
    let feature_ref: FullName = "refs/heads/feature".try_into().expect("valid ref name");
    let head_edit = RefEdit {
        change: Change::Update {
            log: LogChange {
                mode: RefLog::AndReference,
                force_create_reflog: false,
                message: gix::bstr::BString::from("switch to feature"),
            },
            expected: PreviousValue::Any,
            new: Target::Symbolic(feature_ref),
        },
        name: "HEAD".try_into().expect("HEAD"),
        deref: false,
    };
    repo.edit_reference(head_edit)
        .expect("should switch HEAD back to feature");

    // `--changed-vs main`: merge-base(main, feature) == feature, so
    // diff is empty. The `main`-introduced violation must NOT appear.
    ts_in(&temp)
        .args(["dev", "lint", "domains", "--changed-vs", "main"])
        .assert()
        .code(0);
}

/// A `--changed-vs` ref that doesn't resolve in any of the four
/// fallback locations is an environment error (exit 2), not a
/// violation (exit 1).
#[test]
fn changed_vs_unknown_ref_exits_two() {
    let temp = tempfile::tempdir().expect("should create tempdir");
    let repo = common::init_repo(temp.path());
    std::fs::write(temp.path().join("a.rs"), "let ok = 1;\n").expect("should write base");
    common::stage_all(&repo);
    common::commit_all(&repo, "base");

    ts_in(&temp)
        .args(["dev", "lint", "domains", "--changed-vs", "no-such-ref"])
        .assert()
        .code(2);
}

// === full-repo mode ===

#[test]
fn full_repo_reports_committed_violation() {
    let temp = tempfile::tempdir().expect("should create tempdir");
    let repo = common::init_repo(temp.path());
    std::fs::write(
        temp.path().join("bad.rs"),
        "let bad = \"https://partner.com\";\n",
    )
    .expect("should write bad.rs");
    for (path, content) in [
        (
            "crates/trusted-server-core/src/html_processor.test.html",
            "<a href=\"https://test.com\">x</a>\n",
        ),
        (
            "crates/integration-tests/fixtures/frameworks/nextjs/app/page.tsx",
            "fetch(\"https://test.com\");\n",
        ),
    ] {
        let file = temp.path().join(path);
        std::fs::create_dir_all(file.parent().expect("should have parent"))
            .expect("should create fixture directory");
        std::fs::write(file, content).expect("should write in-scope fixture");
    }
    common::stage_all(&repo);
    common::commit_all(&repo, "commit with a violation");

    ts_in(&temp)
        .args(["dev", "lint", "domains"])
        .assert()
        .code(1)
        .stdout(predicate::str::contains(
            "bad.rs:1: disallowed host partner.com",
        ))
        .stdout(predicate::str::contains(
            "html_processor.test.html:1: disallowed host test.com",
        ))
        .stdout(predicate::str::contains(
            "page.tsx:1: disallowed host test.com",
        ));
}

/// Binary-level coverage for spec cases 30, 31, 32, 34: paths under
/// `node_modules/`, `.worktrees/`, integrations fixtures, and known
/// lockfiles must be skipped even when they contain a disallowed
/// URL; one violation in a non-excluded file is still reported.
#[test]
fn full_repo_path_exclusions_are_skipped() {
    let temp = tempfile::tempdir().expect("should create tempdir");
    let repo = common::init_repo(temp.path());

    let bad = "let bad = \"https://test.com\";\n";

    // Excluded.
    let nm = temp.path().join("node_modules");
    std::fs::create_dir_all(&nm).expect("node_modules");
    std::fs::write(nm.join("pkg.js"), bad).expect("write node_modules pkg.js");

    let wt = temp.path().join(".worktrees/branch");
    std::fs::create_dir_all(&wt).expect(".worktrees/branch");
    std::fs::write(wt.join("a.rs"), bad).expect("write .worktrees a.rs");

    let fixtures = temp
        .path()
        .join("crates/trusted-server-core/src/integrations/x/fixtures");
    std::fs::create_dir_all(&fixtures).expect("fixtures dir");
    std::fs::write(fixtures.join("captured.html"), bad).expect("write fixtures captured.html");

    std::fs::write(temp.path().join("package-lock.json"), bad).expect("write lockfile");

    // Reported (sole non-excluded file).
    std::fs::write(temp.path().join("ok.rs"), bad).expect("write ok.rs");

    common::stage_all(&repo);
    common::commit_all(&repo, "seed mixed paths");

    let assert = ts_in(&temp)
        .args(["dev", "lint", "domains"])
        .assert()
        .code(1);
    let stdout = String::from_utf8(assert.get_output().stdout.clone()).expect("utf8 stdout");
    assert!(
        stdout.contains("ok.rs:1: disallowed host test.com"),
        "ok.rs should be reported: {stdout}"
    );
    assert!(
        !stdout.contains("pkg.js")
            && !stdout.contains(".worktrees")
            && !stdout.contains("fixtures")
            && !stdout.contains("package-lock.json"),
        "excluded paths must not appear in the report: {stdout}"
    );
    assert!(
        stdout.contains("1 disallowed host(s) found"),
        "summary should reflect exactly one violation: {stdout}"
    );
}

/// Explicit absolute path pointing at the linter's own source file
/// must still self-exclude — regression for the absolute-path
/// bypass of `SELF_PATH`.
#[test]
fn explicit_absolute_path_to_self_skips() {
    let temp = tempfile::tempdir().expect("should create tempdir");
    let nested = temp
        .path()
        .join("crates/trusted-server-cli/src/commands/dev/lint");
    std::fs::create_dir_all(&nested).expect("nested dir");
    let self_clone = nested.join("domains.rs");
    std::fs::write(&self_clone, "let bad = \"https://test.com\";\n")
        .expect("write fake linter source");

    let abs = self_clone
        .canonicalize()
        .expect("should canonicalize self-clone");
    ts_in(&temp)
        .args(["dev", "lint", "domains", abs.to_str().expect("utf-8 path")])
        .assert()
        .code(0);
}

// === Markdown coverage (spec cases 36, 37, 39, 40, 42, 43) ===

/// Spec case 37 (autolink), 42 (reference-link target), 43 (image
/// link), 39 (multiple links on one line), 40 (fenced code block).
/// One Markdown file exercises all five forms in one binary
/// invocation.
#[test]
fn markdown_link_variants_all_reported() {
    let temp = repo_with_initial_commit();
    let repo = gix::open(temp.path()).expect("reopen repo");
    let body = "\
# Doc

Autolink: <https://test.com>
Inline: [bad](https://partner.com)
Image: ![alt](https://test.com/img.png)
Multi: see [a](https://github.com/x) and [b](https://test.com)

```
curl https://test.com/foo
```

[1]: https://test.com
ok: see [docs](https://test.com) <!-- allow-domain: test.com -->
bad: see [docs](https://test.com) <!-- allow-domain: other.com -->
See [the Fastly docs](https://developer.fastly.com/learning).
```
cargo add clap  # see https://docs.rs/clap
```
";
    std::fs::write(temp.path().join("doc.md"), body).expect("write doc.md");
    common::stage_all(&repo);

    let assert = ts_in(&temp)
        .args(["dev", "lint", "domains", "--staged"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains(
            "marker listed `other.com` but it does not appear",
        ));
    let stdout = String::from_utf8(assert.get_output().stdout.clone()).expect("utf8 stdout");

    assert_eq!(
        stdout
            .lines()
            .filter(|line| line.contains("disallowed host "))
            .count(),
        7,
        "should exclude the suppressed line and both allowlisted URLs: {stdout}"
    );

    // Every line that carries a disallowed host is reported. We
    // assert the *line numbers* match the file body exactly.
    for needle in [
        "doc.md:3: disallowed host test.com",    // autolink
        "doc.md:4: disallowed host partner.com", // inline link
        "doc.md:5: disallowed host test.com",    // image
        "doc.md:6: disallowed host test.com",    // multi (github.com allowed, test.com flagged)
        "doc.md:9: disallowed host test.com",    // fenced code block
        "doc.md:12: disallowed host test.com",   // reference list
        // wrong-host marker
        "doc.md:14: disallowed host test.com",
    ] {
        assert!(
            stdout.contains(needle),
            "expected line `{needle}` in:\n{stdout}"
        );
    }
}

/// Spec case 45: a bare repo (no working tree) yields exit 2 in
/// full-repo mode — there is no working tree to scan.
#[test]
fn full_repo_in_bare_repo_exits_two() {
    let temp = tempfile::tempdir().expect("should create tempdir");
    gix::init_bare(temp.path()).expect("should init bare repo");

    ts_in(&temp)
        .args(["dev", "lint", "domains"])
        .assert()
        .code(2);
}

// === explicit-path mode ===
#[test]
fn explicit_path_scope_is_independent_of_spelling_and_working_directory() {
    let temp = tempfile::tempdir().expect("should create tempdir");
    for (directory, filename, violation) in
        [("src", "named.rs", true), ("node_modules", "pkg.js", false)]
    {
        let nested = temp.path().join(directory);
        let path = nested.join(filename);
        std::fs::create_dir(&nested).expect("should create fixture directory");
        std::fs::write(&path, "let bad = \"https://test.com\";\n")
            .expect("should write violating file");

        for (case, cwd, spelling) in [
            (
                "root-relative",
                temp.path(),
                format!("{directory}/{filename}"),
            ),
            (
                "absolute",
                temp.path(),
                path.to_str().expect("should have UTF-8 path").to_owned(),
            ),
            ("basename", nested.as_path(), filename.to_owned()),
            (
                "parent traversal",
                nested.as_path(),
                format!("../{directory}/{filename}"),
            ),
        ] {
            let mut cmd = Command::cargo_bin("ts").expect("should locate the ts binary");
            let output = cmd
                .current_dir(cwd)
                .args(["dev", "lint", "domains", &spelling])
                .output()
                .expect("should run CLI");
            assert_eq!(
                output.status.code(),
                Some(i32::from(violation)),
                "{directory} {case}: should apply scope equally"
            );
            if violation {
                let stdout = String::from_utf8(output.stdout).expect("should write UTF-8 stdout");
                assert!(
                    stdout.contains("disallowed host test.com"),
                    "{directory} {case}: should name violating host"
                );
            } else {
                let stderr = String::from_utf8(output.stderr).expect("should write UTF-8 stderr");
                assert!(
                    stderr.contains("skipping"),
                    "{directory} {case}: should report skipping excluded file"
                );
            }
        }
    }
}

/// Address literals and URL-valid hostname punctuation reach the
/// binary-observable report, not just the extractors.
#[test]
fn explicit_path_reports_address_literals_and_punctuation_hosts() {
    let temp = tempfile::tempdir().expect("should create tempdir");
    std::fs::write(
        temp.path().join("hosts.js"),
        concat!(
            "const a = \"https://[::ffff:192.0.2.1]/\";\n",
            "const b = \"https://github.com!unapproved.internal/path\";\n",
            "const c = \"//192.0.2.1/path\";\n",
            "const d = \"//[2001:db8::1]/path\";\n",
            "const e = {\"url\":\"https://192.0.2.2\",\"email\":\"a@example.com\"};\n",
        ),
    )
    .expect("should write hosts.js");

    ts_in(&temp)
        .args(["dev", "lint", "domains", "hosts.js"])
        .assert()
        .code(1)
        .stdout(predicate::str::contains("::ffff:c000:201"))
        .stdout(predicate::str::contains("github.com!unapproved.internal"))
        .stdout(predicate::str::contains("192.0.2.1"))
        .stdout(predicate::str::contains("2001:db8::1"))
        .stdout(predicate::str::contains("192.0.2.2"));
}

/// Both round-3 findings were reported against staged mode as well as
/// explicit-path mode, so lock the binary-observable behaviour there:
/// the pre-commit hook runs this path.
#[test]
fn staged_reports_punctuation_and_idna_hosts() {
    let temp = repo_with_initial_commit();
    let repo = gix::open(temp.path()).expect("should reopen repo");
    std::fs::write(
        temp.path().join("bad.js"),
        concat!(
            "const a = \"https://example.com;unapproved.internal/\";\n",
            "const b = \"//service.xn--0zwm56d/path\";\n",
            // A match that ran past its own closing quote used to consume the next
            // URL's scheme, and `captures_iter` cannot revisit consumed input, so the
            // disallowed host in a list of single-quoted URLs was never examined.
            "const urls = ['https://github.com','https://unapproved.internal'];\n",
        ),
    )
    .expect("should write bad.js");
    // The mirror: trailing source punctuation must not be reported as part of a
    // host, so an allowlisted URL in ordinary source stays clean.
    std::fs::write(
        temp.path().join("ok.js"),
        concat!(
            "// see [docs](https://github.com) for details\n",
            "const u = new URL('https://github.com').href;\n",
        ),
    )
    .expect("should write allowed hosts with source punctuation");
    common::stage_all(&repo);

    ts_in(&temp)
        .args(["dev", "lint", "domains", "--staged"])
        .assert()
        .code(1)
        .stdout(predicate::str::contains(
            "disallowed host example.com;unapproved.internal",
        ))
        .stdout(predicate::str::contains(
            "bad.js:2: disallowed host service.xn--0zwm56d",
        ))
        .stdout(predicate::str::contains(
            "bad.js:3: disallowed host unapproved.internal",
        ))
        .stdout(predicate::str::contains("3 disallowed host(s) found"))
        .stdout(predicate::str::contains("ok.js:").not());
}

#[test]
fn explicit_missing_path_exits_two() {
    let temp = tempfile::tempdir().expect("should create tempdir");
    ts_in(&temp)
        .args(["dev", "lint", "domains", "does-not-exist.rs"])
        .assert()
        .code(2);
}

// === Environment cases ===

#[test]
fn outside_git_repo_exits_two() {
    let temp = tempfile::tempdir().expect("should create tempdir");
    // No repo initialised — gix::open fails → EnvironmentError → exit 2.
    ts_in(&temp)
        .args(["dev", "lint", "domains", "--staged"])
        .assert()
        .code(2);
}

/// The linter must not require a `git` binary on `PATH` — all git
/// work goes through gitoxide. Run with an emptied `PATH` and confirm
/// it still functions. Unix-only (Windows PATH semantics differ).
#[cfg(unix)]
#[test]
fn works_without_git_on_path() {
    let temp = repo_with_initial_commit();
    let repo = gix::open(temp.path()).expect("should reopen repo");
    std::fs::write(
        temp.path().join("bad.rs"),
        "let bad = \"https://test.com\";\n",
    )
    .expect("should write bad.rs");
    common::stage_all(&repo);

    ts_in(&temp)
        .env_clear()
        .env("PATH", "")
        .args(["dev", "lint", "domains", "--staged"])
        .assert()
        .code(1)
        .stdout(predicate::str::contains("disallowed host test.com"));
}
