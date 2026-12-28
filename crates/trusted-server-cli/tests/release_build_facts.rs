//! Host checks of the CLI build script and the compiled CLI binary.

#![cfg(not(target_arch = "wasm32"))]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;
use trusted_server_core::constants::TS_GIT_VERSION;

const SOURCE: &str = "abcdef0123456789abcdef0123456789abcdef01";

fn workspace() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("should resolve crates")
        .parent()
        .expect("should resolve workspace")
}

fn compile_build_script(owner: &str, directory: &TempDir) -> PathBuf {
    let output = directory.path().join(format!("{owner}-build"));
    let compiled = Command::new("rustc")
        .args(["--edition=2024"])
        .arg(workspace().join("crates").join(owner).join("build.rs"))
        .arg("-o")
        .arg(&output)
        .output()
        .expect("should run rustc");
    assert!(
        compiled.status.success(),
        "should compile actual owner script: {}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    output
}

fn owner_command(script: &Path) -> Command {
    let mut command = Command::new(script);
    command
        .env("TARGET", "example-target")
        .env_remove("TRUSTED_SERVER__RELEASE_BUILD")
        .env_remove("TRUSTED_SERVER__GIT_VERSION");
    command
}

// Release control and source validation belongs to core's build script, which
// every product build runs; `git_version_resolve.rs` covers that rule.
#[test]
fn cli_build_script_emits_only_its_target() {
    let directory = tempfile::tempdir().expect("should create fixture");
    let script = compile_build_script("trusted-server-cli", &directory);
    let mut outputs = Vec::new();
    for tag in ["v1.2.3", "v1.2.4"] {
        let output = owner_command(&script)
            .env("TRUSTED_SERVER__RELEASE_BUILD", "1")
            .env("TRUSTED_SERVER__GIT_VERSION", SOURCE)
            .env("GITHUB_REF_NAME", tag)
            .env("GITHUB_RUN_ID", tag)
            .output()
            .expect("should run release build script");
        assert!(output.status.success(), "should run the CLI build script");
        outputs.push(String::from_utf8(output.stdout).expect("should emit UTF-8 directives"));
    }
    outputs.push(
        String::from_utf8(
            owner_command(&script)
                .output()
                .expect("should run development script")
                .stdout,
        )
        .expect("should emit UTF-8 directives"),
    );
    for directives in &outputs {
        assert_eq!(
            directives,
            "cargo:rerun-if-changed=build.rs\n\
             cargo:rustc-env=TRUSTED_SERVER__BUILD_TARGET=example-target\n",
            "should emit only the target owned by Cargo TARGET"
        );
    }
}

#[test]
fn actual_cli_version_reads_all_owning_facts_and_ignores_external_tags() {
    // CI compiles this test once in release mode; the supplied commit must
    // reach the actual CLI unchanged.
    if option_env!("TRUSTED_SERVER__RELEASE_BUILD").is_some() {
        assert_eq!(
            TS_GIT_VERSION,
            option_env!("TRUSTED_SERVER__GIT_VERSION"),
            "should compile the exact supplied release source into the actual CLI"
        );
    }
    let expected = format!(
        "ts package={} source={} target={} variant=default\n",
        env!("CARGO_PKG_VERSION"),
        TS_GIT_VERSION.unwrap_or("unknown"),
        env!("TRUSTED_SERVER__BUILD_TARGET"),
    );
    let directory = tempfile::tempdir().expect("should create outside-checkout fixture");
    for tag in ["v1.2.3", "v1.2.4"] {
        let output = Command::new(env!("CARGO_BIN_EXE_ts"))
            .current_dir(directory.path())
            .arg("--version")
            .env("GITHUB_REF_NAME", tag)
            .env("GITHUB_RUN_ID", tag)
            .output()
            .expect("should run actual CLI binary");
        assert!(
            output.status.success(),
            "should print version outside checkout"
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            expected,
            "should label all four actual immutable facts"
        );
    }
}

#[test]
fn help_and_config_init_work_outside_the_checkout() {
    let directory = tempfile::tempdir().expect("should create outside-checkout fixture");
    let binary = env!("CARGO_BIN_EXE_ts");
    let output = Command::new(binary)
        .current_dir(directory.path())
        .arg("--help")
        .output()
        .expect("should run portable CLI");
    assert!(
        output.status.success(),
        "should print help outside checkout"
    );
    let output = Command::new(binary)
        .current_dir(directory.path())
        .args(["config", "init"])
        .output()
        .expect("should initialize scaffold outside checkout");
    assert!(
        output.status.success(),
        "should initialize embedded example config"
    );
    assert_eq!(
        fs::read_to_string(directory.path().join("trusted-server.toml"))
            .expect("should read config scaffold"),
        include_str!("../../../trusted-server.example.toml"),
        "should use tracked fictional scaffold"
    );
}

#[test]
fn prebid_client_uses_the_build_checkout_only_in_development() {
    let directory = tempfile::tempdir().expect("should create outside-checkout fixture");
    let config = directory.path().join("trusted-server.toml");
    fs::write(
        &config,
        "[integrations.prebid.bundle.modules]\nbidder = [\"exampleModule\"]\n",
    )
    .expect("should write a valid bundle configuration");

    let release = option_env!("TRUSTED_SERVER__RELEASE_BUILD").is_some();
    let nested = workspace().join("crates");
    for cwd in [directory.path(), nested.as_path()] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ts"));
        // Launch-time environment changes must not switch the compiled policy.
        if release {
            command.env_remove("TRUSTED_SERVER__RELEASE_BUILD");
        } else {
            command.env("TRUSTED_SERVER__RELEASE_BUILD", "1");
        }
        // Stop at the first generator prerequisite after project discovery.
        let output = command
            .current_dir(cwd)
            .env("PATH", directory.path())
            .args(["prebid", "client", "--config"])
            .arg(&config)
            .arg("--out")
            .arg(directory.path().join("output"))
            .output()
            .expect("should run the compiled CLI");
        let expected = if release && cwd == directory.path() {
            "failed to locate crates/trusted-server-js/lib"
        } else {
            "npm is required to build the Prebid bundle"
        };
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "should stop before running npm");
        assert!(
            stderr.contains(expected),
            "should report {expected} from {}: {stderr}",
            cwd.display()
        );
    }
}
