#![cfg(any(target_os = "linux", target_os = "macos"))]
#![allow(
    dead_code,
    reason = "actual build script is included for isolated process fixtures"
)]

#[path = "../build.rs"]
mod build_script;

use std::env;
use std::fs;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::json;
use sha2::{Digest as _, Sha256};
use tempfile::{TempDir, tempdir};

const SOURCE: &str = "0123456789abcdef0123456789abcdef01234567";
const BYTES: &[u8] = b"console.log('example');";
const TRACE_ASSETS: [(&str, &[u8]); 2] = [("v1.js", b"trace js"), ("v1.css", b"trace css")];
/// Shell lines a fake `npm run build` uses to write the trace viewer into `$output`.
const TRACE_BUILD: &str = "/bin/mkdir -p \"$output/trace\"\nprintf 'trace js' > \"$output/trace/v1.js\"\nprintf 'trace css' > \"$output/trace/v1.css\"\n";

/// Seed self-consistent trace viewer inputs, which `build.rs` embeds on every build.
fn write_trace_inputs(lib: &Path) {
    fs::write(
        lib.join("trace-build-inputs.json"),
        json!({ "files": [], "source_roots": [], "toolchain_roots": [] }).to_string(),
    )
    .expect("should write trace build inputs");
    fs::write(
        lib.join("package-lock.json"),
        json!({ "packages": {} }).to_string(),
    )
    .expect("should write package lock");
    fs::create_dir(lib.join("trace-assets")).expect("should create trace asset directory");
    let mut assets = Vec::new();
    for (file, bytes) in TRACE_ASSETS {
        fs::write(lib.join("trace-assets").join(file), bytes).expect("should write trace asset");
        assets.push(json!({
            "path": format!("/_ts/trace/assets/{file}"), "file": file,
            "sha256": hex::encode(Sha256::digest(bytes)),
        }));
    }
    fs::write(
        lib.join("trace-assets-manifest.json"),
        json!({
            "schema_version": 1,
            "source_sha256": build_script::trace_sources::trace_source_digest(lib),
            "assets": assets,
        })
        .to_string(),
    )
    .expect("should write trace asset manifest");
}

struct Fixture {
    root: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let root = tempdir().expect("should create fixture root");
        for name in ["lib/src/integrations", "bundles", "out", "bin"] {
            fs::create_dir_all(root.path().join(name)).expect("should create fixture directory");
        }
        fs::write(root.path().join("bundles/tsjs-core.js"), BYTES)
            .expect("should write core bundle");
        write_trace_inputs(&root.path().join("lib"));
        let npm = root.path().join("bin/npm");
        fs::write(
            &npm,
            "#!/bin/sh\n: > \"$CARGO_MANIFEST_DIR/npm-called\"\nexit 97\n",
        )
        .expect("should write failing npm");
        fs::set_permissions(npm, fs::Permissions::from_mode(0o755))
            .expect("should make npm executable");
        Self { root }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env::current_exe().expect("should locate test executable"));
        command
            .args(["--exact", "fixture_entry", "--ignored", "--nocapture"])
            .env_clear()
            .env("CARGO_MANIFEST_DIR", self.root.path())
            .env("OUT_DIR", self.path("out"))
            .env("PATH", self.path("bin"))
            .env("TRUSTED_SERVER__TSJS_TEST_SUBPROCESS", "1")
            .env("TRUSTED_SERVER__RELEASE_BUILD", "1")
            .env("TRUSTED_SERVER__GIT_VERSION", SOURCE)
            .env("TSJS_PREBUILT_DIR", self.path("bundles"));
        command
    }

    fn rejected(&self, output: &Output, diagnostic: &str) {
        let output_text = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success(),
            "should reject fixture: {output_text}"
        );
        assert!(
            output_text.contains(diagnostic),
            "should report {diagnostic}: {output_text}"
        );
        assert!(
            !self.path("npm-called").exists(),
            "should reject before invoking npm"
        );
        assert!(
            !self.path("out/tsjs_modules.rs").exists(),
            "should not generate a rejected module table"
        );
    }
}

#[test]
#[ignore = "entry point invoked only by fixture subprocesses"]
fn fixture_entry() {
    if env::var_os("TRUSTED_SERVER__TSJS_TEST_SUBPROCESS").as_deref()
        != Some(std::ffi::OsStr::new("1"))
    {
        return;
    }
    build_script::main();
}

#[test]
fn ordinary_release_without_prebuilt_builds_private_bundles() {
    let fixture = Fixture::new();
    fs::write(fixture.path("lib/package.json"), b"{}").expect("should write package manifest");
    fs::write(fixture.path("lib/package-lock.json"), b"{}").expect("should write package lock");
    fs::create_dir(fixture.path("lib/node_modules")).expect("should create installed dependencies");
    fs::write(fixture.path("lib/node_modules/.package-lock.json"), b"{}")
        .expect("should write fresh installation marker");
    fs::write(
        fixture.path("bin/npm"),
        format!(
            r#"#!/bin/sh
[ "$1" = run ] && [ "$2" = build ] && [ "$3" = -- ] && [ "$4" = --out-dir ] || exit 96
/bin/mkdir -p "$5"
printf '%s' 'console.log("ordinary");' > "$5/tsjs-core.js"
output="$5"
{TRACE_BUILD}: > "$CARGO_MANIFEST_DIR/npm-called"
"#
        ),
    )
    .expect("should write the isolated npm build fixture");
    let output = fixture
        .command()
        .env_remove("TSJS_PREBUILT_DIR")
        .output()
        .expect("should execute the ordinary release fixture");
    assert!(
        output.status.success(),
        "should accept a fresh ordinary release build: {output:?}"
    );
    assert!(
        fixture.path("npm-called").exists(),
        "should build instead of copying a prebuilt folder"
    );
    assert_eq!(
        fs::read(fixture.path("out/tsjs-dist/tsjs-core.js")).expect("should read private output"),
        b"console.log(\"ordinary\");",
        "should retain fresh npm bytes in the private output"
    );
    assert!(
        fixture.path("out/tsjs_modules.rs").is_file(),
        "should generate the module table from private output"
    );
}

#[test]
fn development_prebuilt_ignores_unrelated_entries() {
    let fixture = Fixture::new();
    fs::write(fixture.path("bundles/manifest.json"), b"{}").expect("should write legacy manifest");
    fs::write(fixture.path("bundles/.DS_Store"), b"metadata")
        .expect("should write legacy metadata");
    fs::create_dir(fixture.path("bundles/prebid")).expect("should create legacy tree");
    fs::write(fixture.path("bundles/prebid/package.json"), b"{}")
        .expect("should write legacy package output");
    fs::write(fixture.path("bundles/prebid/prebid.js"), BYTES)
        .expect("should write legacy external bundle output");
    symlink(
        fixture.path("bundles/prebid"),
        fixture.path("bundles/legacy-link"),
    )
    .expect("should create legacy directory alias");
    fs::hard_link(
        fixture.path("bundles/tsjs-core.js"),
        fixture.path("alias.js"),
    )
    .expect("should retain legacy bundle hard links");
    let output = fixture
        .command()
        .env_remove("TRUSTED_SERVER__RELEASE_BUILD")
        .env("TSJS_SKIP_BUILD", "1")
        .output()
        .expect("should execute fixture");
    assert!(
        output.status.success(),
        "should support development prebuilt bundles: {output:?}"
    );
}

#[test]
fn development_source_build_uses_fresh_npm_output() {
    let fixture = Fixture::new();
    fs::write(fixture.path("lib/package.json"), json!({}).to_string())
        .expect("should write package fixture");
    fs::create_dir(fixture.path("lib/node_modules"))
        .expect("should create installed dependencies fixture");
    fs::write(fixture.path("lib/node_modules/.package-lock.json"), b"{}")
        .expect("should write fresh installation marker");
    fs::create_dir(fixture.path("dist")).expect("should create stale old dist");
    fs::write(fixture.path("dist/tsjs-core.js"), b"stale bytes")
        .expect("should write stale bundle");
    fs::write(fixture.path("bin/npm"), format!("#!/bin/sh\n: > \"$CARGO_MANIFEST_DIR/npm-called\"\nfor argument in \"$@\"; do output=\"$argument\"; done\n/bin/mkdir -p \"$output\"\nprintf 'fresh source bytes' > \"$output/tsjs-core.js\"\n{TRACE_BUILD}")).expect("should write source builder fixture");
    let output = fixture
        .command()
        .env_remove("TRUSTED_SERVER__RELEASE_BUILD")
        .env("TSJS_SKIP_BUILD", "0")
        .env_remove("TSJS_PREBUILT_DIR")
        .output()
        .expect("should execute fixture");
    assert!(
        output.status.success(),
        "should support ordinary fresh development build: {output:?}"
    );
    assert_eq!(
        fs::read(fixture.path("out/tsjs-dist/tsjs-core.js")).expect("should read fresh bundle"),
        b"fresh source bytes",
        "should embed current npm output"
    );
    assert!(
        fixture.path("npm-called").exists(),
        "should invoke npm for development source build"
    );
}

#[test]
fn ordinary_release_rejects_prebuilt_bundles() {
    let fixture = Fixture::new();

    let output = fixture
        .command()
        .output()
        .expect("should run release build");

    fixture.rejected(&output, "TSJS_PREBUILT_DIR is forbidden");
}

#[test]
fn ordinary_build_rejects_extra_npm_output() {
    let fixture = Fixture::new();
    fs::write(fixture.path("lib/package.json"), b"{}").expect("should write package manifest");
    fs::create_dir(fixture.path("lib/node_modules")).expect("should create installed dependencies");
    fs::write(fixture.path("lib/node_modules/.package-lock.json"), b"{}")
        .expect("should write fresh installation marker");
    fs::write(
        fixture.path("bin/npm"),
        format!(
            "#!/bin/sh\noutput=\"$5\"\n/bin/mkdir -p \"$output\"\nprintf 'x' > \"$output/tsjs-core.js\"\nprintf 'x' > \"$output/notes.txt\"\n{TRACE_BUILD}"
        ),
    )
    .expect("should write the npm build fixture");

    let output = fixture
        .command()
        .env_remove("TSJS_PREBUILT_DIR")
        .output()
        .expect("should execute the ordinary build fixture");

    fixture.rejected(&output, "unexpected file in bundle directory: notes.txt");
}
