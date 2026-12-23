// Build inputs are outside the serving runtime environment policy.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]
#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "build script failures should stop Cargo with a clear diagnostic"
)]

#[path = "build/bundle_set.rs"]
mod bundle_set;
#[path = "build/node_version.rs"]
mod node_version;
#[path = "build/trace_sources.rs"]
mod trace_sources;

use std::env;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

use build_print::{info, warn};
use sha2::{Digest as _, Sha256};

use crate::bundle_set::{bundle_file_name, check_bundle_set, expected_module_ids, scan_bundle_dir};
use crate::node_version::{normalize_node_version, pinned_node_version};
use crate::trace_sources::trace_source_digest;

const PREBUILT_DIR_VAR: &str = "TSJS_PREBUILT_DIR";
const SKIP_BUILD_VAR: &str = "TSJS_SKIP_BUILD";
const TEST_VAR: &str = "TSJS_TEST";
const CHECKED_NODE_VERSION_VAR: &str = "TSJS_CHECKED_NODE_VERSION";
const ALLOW_NODE_MISMATCH_VAR: &str = "TSJS_ALLOW_NODE_VERSION_MISMATCH";

fn main() {
    // Cargo scans directories recursively, so these cover every TS source.
    // Every path must exist: a missing entry makes Cargo rerun this script on
    // every build, the opposite of the intent.
    for path in [
        "lib/src",
        "lib/build-all.mjs",
        "lib/assert-node-version.mjs",
        "lib/trace-asset-sources.mjs",
        "lib/build-trace.mjs",
        "lib/trace-build-inputs.json",
        "../../.tool-versions",
        "lib/trace-assets-manifest.json",
        "lib/trace-assets",
        "lib/build-prebid-external.mjs",
        "lib/package.json",
        "lib/package-lock.json",
        "lib/tsconfig.json",
        "lib/vite.config.ts",
    ] {
        println!("cargo:rerun-if-changed={path}");
    }
    for var in [
        PREBUILT_DIR_VAR,
        SKIP_BUILD_VAR,
        TEST_VAR,
        ALLOW_NODE_MISMATCH_VAR,
    ] {
        println!("cargo:rerun-if-env-changed={var}");
    }

    let crate_dir = PathBuf::from(
        env::var("CARGO_MANIFEST_DIR").expect("should set CARGO_MANIFEST_DIR for build script"),
    );
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("should set OUT_DIR for build script"));
    let ts_dir = crate_dir.join("lib");
    // Private to this build script run: concurrent builds never share it.
    let bundle_dir = out_dir.join("tsjs-dist");

    let expected = expected_module_ids(&ts_dir.join("src"))
        .unwrap_or_else(|err| panic!("tsjs: failed to discover modules: {err}"));

    if let Some(prebuilt_dir) = env::var_os(PREBUILT_DIR_VAR).map(PathBuf::from) {
        assert!(
            prebuilt_dir.is_absolute(),
            "tsjs: {PREBUILT_DIR_VAR} must be an absolute path because Cargo runs build \
             scripts from {}; got {prebuilt_dir:?}",
            crate_dir.display()
        );
        println!("cargo:rerun-if-changed={}", prebuilt_dir.display());
        info!(
            "tsjs: Using prebuilt bundles from {}",
            prebuilt_dir.display()
        );
        validate_bundle_dir(&expected, &prebuilt_dir);
        copy_prebuilt_bundles(&expected, &prebuilt_dir, &bundle_dir);
    } else {
        build_bundles(&ts_dir, &bundle_dir);
    }

    validate_bundle_dir(&expected, &bundle_dir);
    info!(
        "tsjs: Embedding {} module files: {:?}",
        expected.len(),
        expected
    );

    write_module_table(&expected, &bundle_dir, &out_dir);
    embed_trace_assets(
        &ts_dir,
        &bundle_dir,
        &out_dir,
        env::var_os(PREBUILT_DIR_VAR).is_none(),
    );
}

fn build_bundles(ts_dir: &Path, bundle_dir: &Path) {
    let how_to_prebuild = format!(
        "To embed prebuilt bundles instead, run `npm run build` in {} and set \
         {PREBUILT_DIR_VAR} to the directory holding the tsjs-*.js files (by default {}).",
        ts_dir.display(),
        ts_dir.with_file_name("dist").display()
    );

    assert!(
        !env::var(SKIP_BUILD_VAR).is_ok_and(|value| value == "1"),
        "tsjs: {SKIP_BUILD_VAR} is no longer supported because it embedded whatever \
         dist/ held. {how_to_prebuild}"
    );
    assert!(
        ts_dir.join("package.json").is_file(),
        "tsjs: {} not found. {how_to_prebuild}",
        ts_dir.join("package.json").display()
    );
    let npm = which::which("npm").unwrap_or_else(|_| {
        panic!("tsjs: npm not found on PATH; Node.js is required to build the tsjs bundles. {how_to_prebuild}")
    });

    let checked_node = check_node_version(ts_dir, &how_to_prebuild);
    install_dependencies_if_missing(&npm, ts_dir);
    ensure_dependencies_fresh(ts_dir);
    // Watched only once it exists: Cargo reruns a build script on every
    // invocation while a watched path is missing.
    println!(
        "cargo:rerun-if-changed={}",
        ts_dir.join("node_modules/.package-lock.json").display()
    );

    if env::var(TEST_VAR).is_ok_and(|value| value == "1") {
        for path in ["test", "vitest.config.ts", "build-prebid-external.mjs"] {
            println!("cargo:rerun-if-changed={}", ts_dir.join(path).display());
        }
        let status = Command::new(&npm)
            .args(["run", "test", "--", "--run"])
            .current_dir(ts_dir)
            .status();
        assert!(
            status.as_ref().is_ok_and(ExitStatus::success),
            "tsjs: {TEST_VAR}=1 requested the tsjs tests and they failed"
        );
    }

    info!(
        "tsjs: Building per-module bundles into {}",
        bundle_dir.display()
    );
    let status = Command::new(&npm)
        .args(["run", "build", "--", "--out-dir"])
        .arg(bundle_dir)
        // Makes the bundler fail if npm resolves a different `node` than the one checked.
        .env(CHECKED_NODE_VERSION_VAR, &checked_node)
        .current_dir(ts_dir)
        .status();
    assert!(
        status.as_ref().is_ok_and(ExitStatus::success),
        "tsjs: npm run build failed - refusing to embed incomplete bundles"
    );
}

/// Fail when the `node` on `PATH` differs from the `.tool-versions` pin.
///
/// Deployed bundles are built on the operator's machine, so this keeps them
/// on the Node version CI tests. Setting [`ALLOW_NODE_MISMATCH_VAR`] to `1`
/// downgrades the mismatch to a warning.
///
/// Returns the checked version so the bundler can confirm it runs on it too.
fn check_node_version(ts_dir: &Path, how_to_prebuild: &str) -> String {
    let tool_versions_path = ts_dir.join("../../../.tool-versions");
    let tool_versions = fs::read_to_string(&tool_versions_path).unwrap_or_else(|err| {
        panic!(
            "tsjs: failed to read {}: {err}",
            tool_versions_path.display()
        )
    });
    let pinned = pinned_node_version(&tool_versions)
        .unwrap_or_else(|err| panic!("tsjs: {}: {err}", tool_versions_path.display()));

    let output = Command::new("node")
        .arg("--version")
        .output()
        .unwrap_or_else(|err| {
            panic!(
                "tsjs: failed to run `node --version`: {err}. Node.js {pinned} is required to \
                 build the tsjs bundles. {how_to_prebuild}"
            )
        });
    assert!(
        output.status.success(),
        "tsjs: `node --version` failed with {}",
        output.status
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let found = normalize_node_version(&stdout);
    if found == pinned {
        return found.to_owned();
    }

    let message = format!(
        "tsjs: Node.js {found} is on PATH but .tool-versions pins nodejs {pinned}. \
         Install and select the pinned version (for example `mise install` or \
         `asdf install` at the repository root), or set {ALLOW_NODE_MISMATCH_VAR}=1 to \
         build with Node.js {found} anyway. {how_to_prebuild}"
    );
    assert!(
        env::var(ALLOW_NODE_MISMATCH_VAR).is_ok_and(|value| value == "1"),
        "{message}"
    );
    warn!(
        "tsjs: Node.js {found} differs from the pinned {pinned}; building anyway because \
         {ALLOW_NODE_MISMATCH_VAR}=1"
    );
    found.to_owned()
}

/// Run `npm ci` when `node_modules` is absent, serialized across build scripts.
///
/// Removes a partial `node_modules` left by a failed install so the next build
/// retries it.
fn install_dependencies_if_missing(npm: &Path, ts_dir: &Path) {
    let node_modules = ts_dir.join("node_modules");

    // Two build scripts must not run `npm ci` in the same directory at once.
    // Check only while holding the lock: `npm ci` creates node_modules seconds
    // before it finishes, so an unlocked check can see a partial install. The
    // lock is released when `lock_file` drops.
    let lock_path = ts_dir.join(".tsjs-npm-ci.lock");
    let lock_file = File::create(&lock_path)
        .unwrap_or_else(|err| panic!("tsjs: failed to create {}: {err}", lock_path.display()));
    lock_file
        .lock()
        .unwrap_or_else(|err| panic!("tsjs: failed to lock {}: {err}", lock_path.display()));

    if node_modules.exists() {
        return;
    }

    info!("tsjs: node_modules missing; running npm ci");
    let status = Command::new(npm).arg("ci").current_dir(ts_dir).status();
    if status.as_ref().is_ok_and(ExitStatus::success) {
        return;
    }

    // A failed `npm ci` can leave a partial node_modules behind. Remove it
    // while still holding the lock so the next build retries the install
    // instead of skipping it and failing the freshness check.
    if node_modules.exists()
        && let Err(err) = fs::remove_dir_all(&node_modules)
    {
        panic!(
            "tsjs: npm ci failed in {} and removing the partial {} also failed: {err}",
            ts_dir.display(),
            node_modules.display()
        );
    }
    panic!("tsjs: npm ci failed in {}", ts_dir.display());
}

/// Fail when `node_modules` is older than `package-lock.json`.
///
/// Uses npm's own freshness signal, the hidden lockfile it writes on install.
/// Reinstalling automatically would delete `node_modules` under any other
/// build script that is running, so this only reports the problem.
fn ensure_dependencies_fresh(ts_dir: &Path) {
    let lockfile = ts_dir.join("package-lock.json");
    let hidden_lockfile = ts_dir.join("node_modules").join(".package-lock.json");
    let stale_message = format!(
        "tsjs: node_modules is out of date with package-lock.json; run `npm ci` in {}",
        ts_dir.display()
    );

    let Ok(lockfile_modified) = fs::metadata(&lockfile).and_then(|meta| meta.modified()) else {
        return;
    };
    let hidden_modified = fs::metadata(&hidden_lockfile)
        .and_then(|meta| meta.modified())
        .unwrap_or_else(|_| panic!("{stale_message} ({} missing)", hidden_lockfile.display()));
    assert!(hidden_modified >= lockfile_modified, "{stale_message}");
}

fn validate_bundle_dir(expected: &[String], dir: &Path) {
    let found = scan_bundle_dir(dir).unwrap_or_else(|err| panic!("tsjs: {err}"));
    if let Err(err) = check_bundle_set(expected, &found) {
        panic!("tsjs: invalid bundle set in {}: {err}", dir.display());
    }
}

fn copy_prebuilt_bundles(expected: &[String], prebuilt_dir: &Path, bundle_dir: &Path) {
    if bundle_dir.exists() {
        fs::remove_dir_all(bundle_dir)
            .unwrap_or_else(|err| panic!("tsjs: failed to clean {}: {err}", bundle_dir.display()));
    }
    fs::create_dir_all(bundle_dir)
        .unwrap_or_else(|err| panic!("tsjs: failed to create {}: {err}", bundle_dir.display()));
    for id in expected {
        let file_name = bundle_file_name(id);
        let source = prebuilt_dir.join(&file_name);
        let target = bundle_dir.join(&file_name);
        fs::copy(&source, &target).unwrap_or_else(|err| {
            panic!(
                "tsjs: failed to copy {} to {}: {err}",
                source.display(),
                target.display()
            )
        });
    }
}

fn write_module_table(expected: &[String], bundle_dir: &Path, out_dir: &Path) {
    let mut codegen = String::new();
    codegen.push_str("// Auto-generated by build.rs - DO NOT EDIT\n\n");

    writeln!(
        codegen,
        "pub(crate) const TSJS_MODULES: [TsjsModuleMeta; {}] = [",
        expected.len()
    )
    .expect("should write generated module header");
    for id in expected {
        let filename = bundle_file_name(id);
        let sha256 = bundle_sha256(&bundle_dir.join(&filename));
        writeln!(
            codegen,
            "    TsjsModuleMeta {{\n        bundle: include_str!(concat!(env!(\"OUT_DIR\"), \"/tsjs-dist/{filename}\")),\n        id: \"{id}\",\n        sha256: \"{sha256}\",\n    }},\n"
        )
        .expect("should write generated module entry");
    }
    codegen.push_str("];\n");
    writeln!(
        codegen,
        "pub(crate) const ALL_MODULE_IDS: [&str; {0}] = {{\n    let mut ids = [\"\"; {0}];\n    let mut index = 0;\n    while index < {0} {{\n        ids[index] = TSJS_MODULES[index].id;\n        index += 1;\n    }}\n    ids\n}};",
        expected.len()
    )
    .expect("should write generated module IDs");
    codegen.push_str("\npub(crate) struct TsjsModuleMeta {\n");
    codegen.push_str("    pub bundle: &'static str,\n");
    codegen.push_str("    pub id: &'static str,\n");
    codegen.push_str("    pub sha256: &'static str,\n");
    codegen.push_str("}\n");

    let generated_path = out_dir.join("tsjs_modules.rs");
    fs::write(&generated_path, &codegen).unwrap_or_else(|err| {
        panic!(
            "tsjs: failed to write generated code to {}: {err}",
            generated_path.display()
        );
    });
}

fn bundle_sha256(path: &Path) -> String {
    let content = fs::read(path).unwrap_or_else(|err| {
        panic!(
            "tsjs: failed to read bundle {} for hashing: {err}",
            path.display()
        );
    });
    hex::encode(Sha256::digest(&content))
}

fn embed_trace_assets(ts_dir: &Path, dist_dir: &Path, out_dir: &Path, rebuilt: bool) {
    let manifest: serde_json::Value = serde_json::from_slice(
        &fs::read(ts_dir.join("trace-assets-manifest.json"))
            .expect("should read the committed trace asset manifest"),
    )
    .expect("should parse the trace asset manifest");
    let object = manifest
        .as_object()
        .expect("should use a trace manifest object");
    assert!(
        object.len() == 3
            && object.contains_key("schema_version")
            && object.contains_key("assets")
            && object.contains_key("source_sha256"),
        "tsjs: trace manifest must contain exactly the documented fields"
    );
    assert_eq!(
        manifest["schema_version"].as_u64(),
        Some(1),
        "tsjs: trace manifest schema version must be one"
    );
    if !rebuilt {
        assert_eq!(
            manifest["source_sha256"].as_str(),
            Some(trace_source_digest(ts_dir).as_str()),
            "tsjs: trace build inputs changed; run `npm run build:trace-assets` in crates/trusted-server-js/lib and review unpublished assets, or add a version after publication"
        );
    }
    let assets = manifest["assets"]
        .as_array()
        .expect("should list the versioned trace assets");
    assert_eq!(
        assets.len(),
        2,
        "tsjs: version one requires its JS and CSS assets"
    );
    let mut generated = String::from("const TRACE_ASSETS: [TraceAsset; 2] = [\n");
    for (asset, file) in assets.iter().zip(["v1.js", "v1.css"]) {
        let fields = asset
            .as_object()
            .expect("should represent trace asset metadata as an object");
        assert!(
            fields.len() == 3
                && fields.contains_key("path")
                && fields.contains_key("file")
                && fields.contains_key("sha256"),
            "tsjs: trace asset metadata must contain exactly path, file and sha256"
        );
        let path = format!("/_ts/trace/assets/{file}");
        assert_eq!(
            asset["path"].as_str(),
            Some(path.as_str()),
            "tsjs: trace asset path must be exact"
        );
        assert_eq!(
            asset["file"].as_str(),
            Some(file),
            "tsjs: trace asset filename must be exact"
        );
        let content = fs::read(ts_dir.join("trace-assets").join(file))
            .expect("should read the committed versioned trace asset bytes");
        let digest = hex::encode(Sha256::digest(&content));
        assert_eq!(
            asset["sha256"].as_str(),
            Some(digest.as_str()),
            "tsjs: committed trace asset bytes do not match their manifest digest"
        );
        if rebuilt {
            assert_eq!(
                fs::read(dist_dir.join("trace").join(file))
                    .expect("should rebuild both versioned trace assets"),
                content,
                "tsjs: rebuilt trace bytes differ from committed assets; run `npm run build:trace-assets` in crates/trusted-server-js/lib and review the unpublished draft or add a version"
            );
        }
        fs::write(out_dir.join(format!("trace-{file}")), &content)
            .expect("should copy verified trace bytes into the build output");
        writeln!(generated,
            "TraceAsset {{ path: \"{path}\", bytes: include_bytes!(concat!(env!(\"OUT_DIR\"), \"/trace-{file}\")), sha256: \"{digest}\" }},")
            .expect("should generate the verified trace asset entry");
    }
    generated.push_str("];\n");
    fs::write(out_dir.join("trace_assets.rs"), generated)
        .expect("should generate the trace asset lookup table");
}
