//! Exercise the CLI's manifest resolution against the compiled runtime defaults.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use tempfile::TempDir;
use trusted_server_core::config_payload::{CONFIG_BLOB_KEY, DEFAULT_CONFIG_STORE_ID};

fn project() -> TempDir {
    let directory = tempfile::tempdir().expect("should create a temporary project");
    let mut manifest: toml::Value = toml::from_str(include_str!("../../../edgezero.toml"))
        .expect("should parse the repository manifest");
    // Keep the real store declarations without loading unrelated adapter files.
    manifest["adapters"]
        .as_table_mut()
        .expect("should declare adapters")
        .retain(|name, _| name == "axum");
    fs::write(
        directory.path().join("edgezero.toml"),
        toml::to_string(&manifest).expect("should serialize the Axum test manifest"),
    )
    .expect("should write the test manifest");
    fs::write(
        directory.path().join("trusted-server.toml"),
        include_str!("../../../trusted-server.example.toml"),
    )
    .expect("should copy the example app config");
    directory
}

fn run_push(project: &TempDir, adapter: &str, args: &[&str], overrides: &[(&str, &str)]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ts"))
        .args([
            "config",
            "push",
            "--adapter",
            adapter,
            "--local",
            "--no-diff",
        ])
        .args(args)
        .current_dir(project.path())
        // Do not inherit operator configuration or credentials from the test runner.
        .env_clear()
        .env("RUST_LOG", "info")
        .env("TRUSTED_SERVER__PUBLISHER__DOMAIN", "publisher.example.com")
        .env(
            "TRUSTED_SERVER__PUBLISHER__COOKIE_DOMAIN",
            ".publisher.example.com",
        )
        .env(
            "TRUSTED_SERVER__PUBLISHER__ORIGIN_URL",
            "https://upstream.example.com",
        )
        .env(
            "TRUSTED_SERVER__PUBLISHER__PUBLIC_ORIGIN",
            "https://ads.publisher.example.com",
        )
        .envs(overrides.iter().copied())
        .output()
        .expect("should run a local config push")
}

fn push(project: &TempDir, args: &[&str], overrides: &[(&str, &str)]) -> Output {
    let output = run_push(project, "axum", args, overrides);
    assert!(
        output.status.success(),
        "local push should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

#[cfg(unix)]
fn push_with_shell(project: &TempDir, script: &str, args: &[&str]) -> serde_json::Value {
    let output = Command::new("bash")
        .args(["-euc", script, "local-config-workflow"])
        .args(args)
        .current_dir(project.path())
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("RUST_LOG", "info")
        .env("TS_BIN", env!("CARGO_BIN_EXE_ts"))
        .output()
        .expect("should run the local config workflow");
    assert!(
        output.status.success(),
        "local config workflow should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let entries = stored_entries(project);
    let envelope: serde_json::Value = serde_json::from_str(
        entries
            .get(CONFIG_BLOB_KEY)
            .expect("should store the app-config blob"),
    )
    .expect("should parse the stored blob");
    envelope["data"].clone()
}

#[cfg(unix)]
#[test]
fn development_overlay_replaces_the_template_public_origin() {
    let project = project();
    let config = push_with_shell(
        &project,
        concat!(
            "set -a\n",
            include_str!("../../../.env.dev"),
            "\nset +a\n",
            "\"$TS_BIN\" config push --adapter axum --local --yes --no-diff\n",
        ),
        &[],
    );
    assert_eq!(
        config["publisher"]["public_origin"], "http://localhost:7676",
        "should use the Viceroy quickstart listener rather than the template placeholder"
    );
    assert_eq!(
        config["publisher"]["origin_url"], "http://localhost:9090",
        "should keep the upstream separate from the public listener"
    );
}

#[cfg(unix)]
#[test]
fn smoke_setup_replaces_the_template_with_the_selected_listener() {
    let smoke_common = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/smoke-common.sh");
    for (listener_port, adapter) in [
        ("18894", "axum"),
        ("43123", "axum"),
        ("43123", "cloudflare"),
        ("43123", "spin"),
        ("43123", "fastly"),
    ] {
        let project = project();
        fs::remove_file(project.path().join("trusted-server.toml"))
            .expect("should let smoke setup initialize the template");
        let config = push_with_shell(
            &project,
            concat!(
                "source \"$3\"\n",
                "SMOKE_TS_BIN=\"$TS_BIN\"\n",
                "smoke_initialize_config \"$PWD\" \"$PWD\" 19999 \"$1\" \"$2\"\n",
                "\"$TS_BIN\" config push --adapter axum --local --yes --no-diff\n",
            ),
            &[listener_port, adapter, smoke_common],
        );
        assert_eq!(
            config["publisher"]["public_origin"],
            format!("http://127.0.0.1:{listener_port}"),
            "should use the selected smoke listener"
        );
        assert_eq!(
            config["publisher"]["origin_url"], "http://127.0.0.1:19999",
            "should keep the smoke upstream independent of the listener"
        );
        assert!(
            config["ec"].get("storage").is_some(),
            "should keep the starter storage template, which every runtime now loads"
        );
    }
}

// Axum's local file is keyed by logical ID even with a physical-name override.
fn stored_config_path(project: &TempDir) -> PathBuf {
    project.path().join(format!(
        ".edgezero/local-config-{DEFAULT_CONFIG_STORE_ID}.json"
    ))
}

fn stored_entries(project: &TempDir) -> BTreeMap<String, String> {
    let raw = fs::read_to_string(stored_config_path(project))
        .expect("should write the manifest-default local store");
    serde_json::from_str(&raw).expect("should parse the stored config entries")
}

#[test]
fn config_push_default_store_and_key_match_the_compiled_runtime() {
    let project = project();
    push(&project, &["--yes"], &[]);

    let entries = stored_entries(&project);
    assert_eq!(entries.len(), 1, "should write only the default blob key");
    let envelope: serde_json::Value = serde_json::from_str(
        entries
            .get(CONFIG_BLOB_KEY)
            .expect("should write at the compiled runtime's default key"),
    )
    .expect("should write a JSON blob envelope");
    assert_eq!(
        envelope["data"]["publisher"]["domain"],
        "publisher.example.com"
    );
}

#[test]
fn config_push_resolves_the_physical_name_and_explicit_key() {
    let project = project();
    let name_var = format!(
        "EDGEZERO__STORES__CONFIG__{}__NAME",
        DEFAULT_CONFIG_STORE_ID.to_uppercase()
    );
    let key_var = format!(
        "EDGEZERO__STORES__CONFIG__{}__KEY",
        DEFAULT_CONFIG_STORE_ID.to_uppercase()
    );
    let overrides = [
        (name_var.as_str(), "example_config"),
        (key_var.as_str(), "active_config"),
    ];
    let preview = push(
        &project,
        &["--dry-run", "--key", "active_config"],
        &overrides,
    );
    let stdout = String::from_utf8_lossy(&preview.stdout);
    assert!(
        stdout.contains(&format!(
            "store `{DEFAULT_CONFIG_STORE_ID}` (platform name `example_config`)"
        )),
        "preview should resolve the logical and physical store names: {stdout}"
    );
    assert!(
        !project.path().join(".edgezero").exists(),
        "preview should not write local config"
    );

    push(&project, &["--yes", "--key", "active_config"], &overrides);
    let entries = stored_entries(&project);
    assert_eq!(entries.len(), 1);
    assert!(
        entries.contains_key("active_config"),
        "explicit push key should match the runtime override"
    );
}

// The canonical `__KEY` selector is the push destination when `--key` is absent.
// Under EdgeZero v0.0.8 the CLI ignored it and always wrote the logical id;
// v0.0.9 returns the selector verbatim so the pushed entry and the runtime
// that reads it cannot diverge. This test runs the Axum adapter: the Fastly
// runtime reads the logical id for every target, and the Fastly CLI rejects
// any other `__KEY` value, so the override only applies off Fastly.
#[test]
fn config_push_writes_the_runtime_key_override_without_the_key_flag() {
    let project = project();
    let key_var = format!(
        "EDGEZERO__STORES__CONFIG__{}__KEY",
        DEFAULT_CONFIG_STORE_ID.to_uppercase()
    );
    push(&project, &["--yes"], &[(&key_var, "active_config")]);

    let entries = stored_entries(&project);
    assert_eq!(entries.len(), 1);
    assert!(
        entries.contains_key("active_config"),
        "the canonical key selector should be the push destination"
    );
    assert!(
        !entries.contains_key(CONFIG_BLOB_KEY),
        "the logical id should not also be written"
    );
}

// EdgeZero selects adapters case-insensitively, so both spellings must reach
// the checks that Axum startup applies.
#[test]
fn config_push_applies_the_axum_startup_rules_for_either_adapter_spelling() {
    for adapter in ["axum", "Axum"] {
        for (storage, accepted) in [
            (
                "provider = \"records\"\nstore = \"trusted_server_kv\"",
                true,
            ),
            ("store = \"trusted_server_kv\"", true),
            (
                "provider = \"records\"\nstore = \"undeclared-identity\"",
                false,
            ),
            (
                "provider = \"fastly\"\nstore = \"trusted_server_kv\"",
                false,
            ),
        ] {
            let project = project();
            let path = project.path().join("trusted-server.toml");
            let template = fs::read_to_string(&path).expect("should read the app config");
            let configured = template.replace(
                "[ec.storage]\nstore = \"trusted_server_kv\"",
                &format!("[ec.storage]\n{storage}"),
            );
            assert!(
                configured.contains(storage),
                "should select the storage under test"
            );
            fs::write(&path, configured).expect("should write the app config");

            let output = run_push(&project, adapter, &["--yes"], &[]);

            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                output.status.success(),
                accepted,
                "{adapter}: should decide `{storage}` as Axum startup does: {stderr}"
            );
            if !accepted {
                assert!(
                    stderr.contains("ec.storage"),
                    "{adapter}: should tell the operator what to fix: {stderr}"
                );
                assert!(
                    !stored_config_path(&project).exists(),
                    "{adapter}: should not write a rejected config"
                );
            }
        }
    }
}
