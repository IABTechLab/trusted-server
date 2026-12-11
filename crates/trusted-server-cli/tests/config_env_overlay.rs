//! Regression coverage for typed app-config environment overlays.

use std::fs;
use std::process::{Command, Output};

use async_trait::async_trait;
use error_stack::Report;

use tempfile::TempDir;
use toml_edit::{Array, DocumentMut, value};
use trusted_server_core::platform::{PlatformError, PlatformSecretStore, StoreId, StoreName};

const LEGACY_CONFIG: &str = include_str!(
    "../../trusted-server-integration-tests/fixtures/configs/trusted-server.integration.toml"
);
const MANIFEST: &str = r#"
[app]
name = "trusted-server"

[adapters.axum.adapter]
crate = "crates/trusted-server-adapter-axum"

[adapters.axum.commands]
build = "echo"
deploy = "echo"
serve = "echo"

[stores.config]
ids = ["trusted_server_config"]

[stores.secrets]
ids = ["trusted_server_secrets"]
"#;
const REWRITE_ENV: &str = "TRUSTED_SERVER__AUCTION__REWRITE_CREATIVES";
const SANITIZE_ENV: &str = "TRUSTED_SERVER__AUCTION__SANITIZE_CREATIVES";
const CLICKS_ENV: &str = "TRUSTED_SERVER__AUCTION__REWRITE_CLICKS";
const PUBLIC_ORIGIN_ENV: &str = "TRUSTED_SERVER__PUBLISHER__PUBLIC_ORIGIN";
const GAM_ATTRIBUTION_ENV: &str = "TRUSTED_SERVER__INTEGRATIONS__GPT__GAM_ATTRIBUTION_ENABLED";
const AD_TEMPLATES_ENABLED_ENV: &str = "TRUSTED_SERVER__CREATIVE_OPPORTUNITIES__ENABLED";
const PROVIDER_ENDPOINT_ENV: &str = "TRUSTED_SERVER__AUCTION__PROVIDERS__PBS-MAIN__ENDPOINT";
const BIDDER_PROVIDER_ENV: &str = "TRUSTED_SERVER__AUCTION__BIDDERS__EXAMPLE-BIDDER__PROVIDER";

struct MigratedProject {
    directory: TempDir,
    config_path: std::path::PathBuf,
    manifest_path: std::path::PathBuf,
}

fn migrated_project() -> MigratedProject {
    let directory = tempfile::tempdir().expect("should create temporary config directory");
    let config_path = directory.path().join("trusted-server.toml");
    let manifest_path = directory.path().join("edgezero.toml");
    let mut document = LEGACY_CONFIG
        .parse::<DocumentMut>()
        .expect("should parse legacy integration config");
    // EdgeZero environment overlays cannot create missing TOML leaves,
    // so a migrated config must carry every leaf whose environment override is
    // expected to take effect.
    document["auction"]["rewrite_creatives"] = value(true);
    document["auction"]["sanitize_creatives"] = value(false);
    document["creative_opportunities"]["enabled"] = value(true);
    document["creative_opportunities"]["gam_network_id"] = value("123456789");
    document["auction"]["providers"]["pbs-main"] = toml_edit::table();
    document["auction"]["providers"]["pbs-main"]["protocol"] = value("openrtb-2.6");
    document["auction"]["providers"]["pbs-main"]["profile"] = value("standard");
    document["auction"]["providers"]["pbs-main"]["endpoint"] =
        value("https://original.example/openrtb2/auction");
    document["auction"]["bidders"]["example-bidder"] = toml_edit::table();
    document["auction"]["bidders"]["example-bidder"]["provider"] = value("pbs-main");
    fs::write(&config_path, document.to_string()).expect("should write migrated config");
    fs::write(&manifest_path, MANIFEST).expect("should write test manifest");
    MigratedProject {
        directory,
        config_path,
        manifest_path,
    }
}

fn validate_with_overlay(project: &MigratedProject, raw_value: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ts"))
        .args(["config", "validate", "--manifest"])
        .arg(&project.manifest_path)
        .arg("--app-config")
        .arg(&project.config_path)
        .current_dir(project.directory.path())
        .env(REWRITE_ENV, raw_value)
        .output()
        .expect("should run ts config validate")
}

fn pushed_auction_with_env(
    project: &MigratedProject,
    key: &str,
    raw_value: &str,
) -> serde_json::Value {
    pushed_config_with_env(project, key, raw_value)["auction"].clone()
}

fn pushed_config_with_env(
    project: &MigratedProject,
    key: &str,
    raw_value: &str,
) -> serde_json::Value {
    let output = Command::new(env!("CARGO_BIN_EXE_ts"))
        .args(["config", "push", "--adapter", "axum", "--manifest"])
        .arg(&project.manifest_path)
        .arg("--app-config")
        .arg(&project.config_path)
        .args(["--yes", "--no-diff"])
        .current_dir(project.directory.path())
        .env(key, raw_value)
        .output()
        .expect("should run ts config push");
    assert!(
        output.status.success(),
        "config push should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let local_store_path = project
        .directory
        .path()
        .join(".edgezero/local-config-trusted_server_config.json");
    let local_store: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(local_store_path).expect("should read pushed local config"),
    )
    .expect("should parse local config store");
    let envelope_json = local_store
        .as_object()
        .and_then(|entries| entries.values().next())
        .and_then(serde_json::Value::as_str)
        .expect("should contain a blob envelope");
    let envelope: serde_json::Value =
        serde_json::from_str(envelope_json).expect("should parse blob envelope");
    let config = envelope["data"].clone();
    if config["publisher"].get("public_origin").is_none() {
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("publisher.public_origin is unset"),
            "push should warn before publishing the HTTPS/domain fallback"
        );
    }
    config
}

#[test]
fn public_origin_environment_override_applies_and_normalizes_when_leaf_present() {
    let project = migrated_project();
    let mut document = fs::read_to_string(&project.config_path)
        .expect("should read migrated config")
        .parse::<DocumentMut>()
        .expect("should parse migrated config");
    document["publisher"]["public_origin"] = value("https://ads.example.com");
    fs::write(&project.config_path, document.to_string()).expect("should write config");

    let config = pushed_config_with_env(&project, PUBLIC_ORIGIN_ENV, "http:localhost:7676");

    assert_eq!(
        config["publisher"]["public_origin"], "http://localhost:7676",
        "should push the normalized public origin from the existing-leaf override"
    );
}

#[test]
fn public_origin_environment_override_is_ignored_without_leaf() {
    let project = migrated_project();

    let config = pushed_config_with_env(&project, PUBLIC_ORIGIN_ENV, "http://localhost:7676");

    assert!(
        config["publisher"].get("public_origin").is_none(),
        "should retain the omitted public origin when the TOML leaf is absent"
    );
}

#[test]
fn public_origin_omission_warns_during_validate_but_explicit_origin_does_not() {
    let project = migrated_project();
    let output = validate_with_overlay(&project, "true");
    assert!(output.status.success(), "should validate the legacy config");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr.matches("publisher.public_origin is unset").count(),
        1,
        "should warn once for one effective validation load: {stderr}"
    );
    assert!(
        stderr.contains("publisher.public_origin is unset")
            && stderr.contains("https://{publisher.domain}")
            && stderr.contains("not the serving page's scheme, host or port"),
        "should explain the omitted-origin routing change: {stderr}"
    );

    let mut document = fs::read_to_string(&project.config_path)
        .expect("should read migrated config")
        .parse::<DocumentMut>()
        .expect("should parse migrated config");
    document["publisher"]["public_origin"] = value("http://localhost:7676");
    fs::write(&project.config_path, document.to_string()).expect("should write explicit origin");
    let output = validate_with_overlay(&project, "true");
    assert!(
        output.status.success(),
        "should validate the explicit origin"
    );
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("publisher.public_origin is unset"),
        "should not warn about a configured origin"
    );
}

#[test]
fn public_origin_advisories_do_not_reject_validate() {
    let project = migrated_project();
    let mut document = fs::read_to_string(&project.config_path)
        .expect("should read migrated config")
        .parse::<DocumentMut>()
        .expect("should parse migrated config");
    document["publisher"]["domain"] = value("publisher.example");
    document["publisher"]["cookie_domain"] = value(".foreign.example");
    document["publisher"]["public_origin"] = value("HTTP://FOREIGN.EXAMPLE:8080");
    fs::write(&project.config_path, document.to_string()).expect("should write explicit origin");
    let output = validate_with_overlay(&project, "true");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "should retain successful validation: {stderr}"
    );
    assert_eq!(
        stderr.matches("outside the EC cookie scope").count(),
        1,
        "should use publisher.domain, not cookie_domain: {stderr}"
    );
    assert_eq!(
        stderr.matches("HTTP on a non-loopback host").count(),
        1,
        "should warn once about transport: {stderr}"
    );
    assert!(
        !stderr.contains("foreign.example") && !stderr.contains("FOREIGN.EXAMPLE"),
        "should not interpolate settings in diagnostics: {stderr}"
    );
}

fn origin_diagnostic_command(project: &MigratedProject, operation: &str, no_env: bool) -> Output {
    let mut process = Command::new(env!("CARGO_BIN_EXE_ts"));
    process.arg("config");
    if operation == "loader" {
        process.args(["ad-templates", "lint"]);
    } else {
        process.arg(operation);
    }
    process
        .arg("--manifest")
        .arg(&project.manifest_path)
        .arg("--app-config")
        .arg(&project.config_path)
        .current_dir(project.directory.path());
    match operation {
        "push" => {
            process.args(["--adapter", "axum", "--local", "--yes", "--no-diff"]);
        }
        "diff" => {
            process.args(["--adapter", "axum", "--local", "--exit-code"]);
        }
        _ => {}
    }
    if no_env {
        process.arg("--no-env");
    }
    process
        .env(PUBLIC_ORIGIN_ENV, "HTTP://FOREIGN.EXAMPLE:8080")
        .output()
        .expect("should run config diagnostic command")
}

fn assert_origin_diagnostics(output: &Output, omitted: usize, scope: usize, transport: usize) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "should preserve successful command exit: {stderr}"
    );
    for (message, expected) in [
        ("publisher.public_origin is unset", omitted),
        ("outside the EC cookie scope", scope),
        ("HTTP on a non-loopback host", transport),
    ] {
        assert_eq!(
            stderr.matches(message).count(),
            expected,
            "should emit each diagnostic once per effective load: {stderr}"
        );
    }
    assert!(
        !stderr.contains("FOREIGN.EXAMPLE") && !stderr.contains("foreign.example"),
        "should not include configured origin values in diagnostics: {stderr}"
    );
}

#[test]
fn public_origin_diagnostics_cover_validate_push_diff_and_shared_audit_loader() {
    for (origin, omitted, scope, transport) in [
        (None, 1, 0, 0),
        (Some("http://localhost:7676"), 0, 0, 0),
        (Some("http://127.0.0.1:7676"), 0, 1, 0),
        (Some("http://foreign.example:8080"), 0, 1, 1),
    ] {
        let project = migrated_project();
        if let Some(origin) = origin {
            let mut document = fs::read_to_string(&project.config_path)
                .expect("should read config")
                .parse::<DocumentMut>()
                .expect("should parse config");
            document["publisher"]["public_origin"] = value(origin);
            fs::write(&project.config_path, document.to_string()).expect("should write config");
        }
        for operation in ["validate", "push", "diff", "loader"] {
            let output = origin_diagnostic_command(&project, operation, true);
            assert_origin_diagnostics(&output, omitted, scope, transport);
            if operation == "diff" {
                assert!(
                    String::from_utf8_lossy(&output.stderr).contains("no changes"),
                    "should preserve matching serialized config hashes"
                );
            }
        }
    }
}

#[test]
fn public_origin_diagnostics_follow_effective_overlay_and_no_env() {
    let project = migrated_project();
    let mut document = fs::read_to_string(&project.config_path)
        .expect("should read config")
        .parse::<DocumentMut>()
        .expect("should parse config");
    document["publisher"]["public_origin"] = value("http://localhost:7676");
    fs::write(&project.config_path, document.to_string()).expect("should write config");
    for no_env in [false, true] {
        let expected = usize::from(!no_env);
        for operation in ["validate", "push", "diff", "loader"] {
            let output = origin_diagnostic_command(&project, operation, no_env);
            assert_origin_diagnostics(&output, 0, expected, expected);
        }
    }
}

#[test]
fn public_origin_template_placeholder_blocks_validate_and_push() {
    let project = migrated_project();
    let mut document = fs::read_to_string(&project.config_path)
        .expect("should read migrated config")
        .parse::<DocumentMut>()
        .expect("should parse migrated config");
    document["publisher"]["public_origin"] = value("https://ADS.EXAMPLE.COM:443");
    fs::write(&project.config_path, document.to_string()).expect("should write placeholder origin");

    for command in ["validate", "push"] {
        let mut process = Command::new(env!("CARGO_BIN_EXE_ts"));
        process
            .args(["config", command, "--manifest"])
            .arg(&project.manifest_path)
            .arg("--app-config")
            .arg(&project.config_path)
            .current_dir(project.directory.path());
        if command == "push" {
            process.args(["--adapter", "axum", "--yes", "--no-diff"]);
        }
        let output = process
            .output()
            .expect("should run the real config command");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success(),
            "should reject the template origin"
        );
        assert!(
            stderr.contains("publisher.public_origin") && stderr.contains("Insecure default"),
            "should identify the placeholder during {command}: {stderr}"
        );
    }
    assert!(
        !project
            .directory
            .path()
            .join(".edgezero/local-config-trusted_server_config.json")
            .exists(),
        "should not publish a config with the template public origin"
    );
}

#[test]
fn rewrite_clicks_environment_override_applies_when_leaf_present() {
    let project = migrated_project();
    let mut document = fs::read_to_string(&project.config_path)
        .expect("should read migrated config")
        .parse::<DocumentMut>()
        .expect("should parse migrated config");
    document["auction"]["rewrite_clicks"] = value(true);
    fs::write(&project.config_path, document.to_string()).expect("should write config");

    let auction = pushed_auction_with_env(&project, CLICKS_ENV, "false");

    assert_eq!(
        auction["rewrite_clicks"],
        serde_json::Value::Bool(false),
        "pushed config should contain the rewrite_clicks environment override"
    );
}

#[test]
fn rewrite_clicks_environment_override_is_ignored_without_leaf() {
    let project = migrated_project();

    let auction = pushed_auction_with_env(&project, CLICKS_ENV, "false");

    assert!(
        auction.get("rewrite_clicks").is_none(),
        "an override for a missing leaf should be ignored and the unset default omitted"
    );
}

#[test]
fn config_validate_explains_legacy_provider_list_migration() {
    let project = migrated_project();
    let mut document = fs::read_to_string(&project.config_path)
        .expect("should read migrated config")
        .parse::<DocumentMut>()
        .expect("should parse migrated config");
    let mut providers = Array::new();
    providers.push("prebid");
    document["auction"]["providers"] = value(providers);
    fs::write(&project.config_path, document.to_string())
        .expect("should write legacy provider-list config");

    let output = Command::new(env!("CARGO_BIN_EXE_ts"))
        .args(["config", "validate", "--manifest"])
        .arg(&project.manifest_path)
        .arg("--app-config")
        .arg(&project.config_path)
        .current_dir(project.directory.path())
        .output()
        .expect("should run ts config validate");
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        !output.status.success(),
        "legacy provider list should fail validation"
    );
    assert!(
        stderr.contains("auction.providers"),
        "error should identify the removed field: {stderr}"
    );
    assert!(
        stderr.contains("CHANGELOG.md"),
        "error should direct operators to migration guidance: {stderr}"
    );
}

#[test]
fn map_config_applies_rewrite_creatives_environment_override() {
    let project = migrated_project();

    let auction = pushed_auction_with_env(&project, REWRITE_ENV, "false");

    assert_eq!(
        auction["rewrite_creatives"],
        serde_json::Value::Bool(false),
        "pushed config should contain the environment override"
    );
}

#[test]
fn migrated_config_applies_boolean_environment_overrides() {
    let project = migrated_project();
    let output = Command::new(env!("CARGO_BIN_EXE_ts"))
        .args(["config", "push", "--adapter", "axum", "--manifest"])
        .arg(&project.manifest_path)
        .arg("--app-config")
        .arg(&project.config_path)
        .args(["--yes", "--no-diff"])
        .current_dir(project.directory.path())
        .env(GAM_ATTRIBUTION_ENV, "true")
        .env(AD_TEMPLATES_ENABLED_ENV, "false")
        .output()
        .expect("should run ts config push");

    assert!(
        output.status.success(),
        "valid boolean overlay should push successfully: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let local_store_path = project
        .directory
        .path()
        .join(".edgezero/local-config-trusted_server_config.json");
    let local_store: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(local_store_path).expect("should read pushed local config"),
    )
    .expect("should parse local config store");
    let envelope_json = local_store
        .as_object()
        .and_then(|entries| entries.values().next())
        .and_then(serde_json::Value::as_str)
        .expect("should contain a blob envelope");
    let envelope: serde_json::Value =
        serde_json::from_str(envelope_json).expect("should parse blob envelope");

    assert_eq!(
        envelope["data"]["integrations"]["gpt"]["gam_attribution_enabled"],
        serde_json::Value::Bool(true),
        "pushed config should contain the GAM attribution environment override"
    );
    assert_eq!(
        envelope["data"]["creative_opportunities"]["enabled"],
        serde_json::Value::Bool(false),
        "pushed config should contain the creative opportunities environment override"
    );
}

#[test]
fn migrated_config_applies_sanitize_creatives_environment_override() {
    let project = migrated_project();

    let auction = pushed_auction_with_env(&project, SANITIZE_ENV, "true");

    assert_eq!(
        auction["sanitize_creatives"],
        serde_json::Value::Bool(true),
        "pushed config should contain the sanitize environment override"
    );
}

#[test]
fn map_config_default_rewrite_creatives_has_no_local_diff() {
    let project = migrated_project();
    let push = Command::new(env!("CARGO_BIN_EXE_ts"))
        .args(["config", "push", "--adapter", "axum", "--manifest"])
        .arg(&project.manifest_path)
        .arg("--app-config")
        .arg(&project.config_path)
        .args(["--yes", "--no-diff"])
        .current_dir(project.directory.path())
        .output()
        .expect("should run ts config push");

    assert!(
        push.status.success(),
        "default rewrite setting should push successfully: {}",
        String::from_utf8_lossy(&push.stderr)
    );

    let local_store_path = project
        .directory
        .path()
        .join(".edgezero/local-config-trusted_server_config.json");
    let local_store: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(local_store_path).expect("should read pushed local config"),
    )
    .expect("should parse local config store");
    let envelope_json = local_store
        .as_object()
        .and_then(|entries| entries.values().next())
        .and_then(serde_json::Value::as_str)
        .expect("should contain a blob envelope");
    let envelope: serde_json::Value =
        serde_json::from_str(envelope_json).expect("should parse blob envelope");

    assert!(
        envelope["data"]["auction"]
            .get("rewrite_creatives")
            .is_none(),
        "should omit the default rewrite setting from the pushed blob"
    );

    let diff = Command::new(env!("CARGO_BIN_EXE_ts"))
        .args([
            "config",
            "diff",
            "--adapter",
            "axum",
            "--local",
            "--manifest",
        ])
        .arg(&project.manifest_path)
        .arg("--app-config")
        .arg(&project.config_path)
        .current_dir(project.directory.path())
        .output()
        .expect("should run ts config diff");

    assert!(
        diff.status.success(),
        "default rewrite setting should have no local diff: {}",
        String::from_utf8_lossy(&diff.stderr)
    );
    assert!(
        String::from_utf8_lossy(&diff.stderr).contains("# no changes"),
        "diff should report no changes: {}",
        String::from_utf8_lossy(&diff.stderr)
    );
}

#[test]
fn map_config_rejects_invalid_rewrite_creatives_environment_override() {
    let project = migrated_project();
    let output = validate_with_overlay(&project, "not-a-boolean");
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        !output.status.success(),
        "invalid boolean overlay should fail validation"
    );
    assert!(
        stderr.contains(REWRITE_ENV) && stderr.contains("boolean"),
        "error should identify the invalid boolean overlay: {stderr}"
    );
}

#[test]
fn execution_selection_environment_overlay_normalizes_remote_and_refuses_internal() {
    const EXECUTION_ENV: &str = "TRUSTED_SERVER__AUCTION__PROVIDERS__PBS-MAIN__EXECUTION";
    let project = migrated_project();
    let mut document = fs::read_to_string(&project.config_path)
        .expect("should read config")
        .parse::<DocumentMut>()
        .expect("should parse config");
    // The actual EdgeZero overlay requires an existing leaf.
    document["auction"]["providers"]["pbs-main"]["execution"] = value("remote");
    fs::write(&project.config_path, document.to_string())
        .expect("should write explicit remote config");
    let auction = pushed_auction_with_env(&project, EXECUTION_ENV, "remote");
    assert!(
        auction["providers"]["pbs-main"].get("execution").is_none(),
        "should push the unchanged remote schema after environment overlay"
    );
    let store = project
        .directory
        .path()
        .join(".edgezero/local-config-trusted_server_config.json");
    let previous = fs::read(&store).expect("should read the remote configuration store");
    for operation in ["validate", "push"] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ts"));
        command
            .args(["config", operation, "--manifest"])
            .arg(&project.manifest_path)
            .arg("--app-config")
            .arg(&project.config_path)
            .current_dir(project.directory.path())
            .env(EXECUTION_ENV, "auctioneer");
        if operation == "push" {
            command.args(["--adapter", "axum", "--yes", "--no-diff"]);
        }
        let output = command
            .output()
            .expect("should run the real CLI with an execution overlay");
        assert!(
            !output.status.success(),
            "should refuse internal execution during {operation}"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("AuctioneerUnavailable"),
            "should retain an actionable execution diagnostic during {operation}: {stderr}"
        );
        assert_eq!(
            fs::read(&store).expect("should retain the existing config store"),
            previous,
            "should preserve the remote configuration after a refused {operation}"
        );
    }
}

#[test]
fn map_shaped_provider_and_bidder_environment_overlays_apply() {
    let project = migrated_project();
    let output = Command::new(env!("CARGO_BIN_EXE_ts"))
        .args(["config", "push", "--adapter", "axum", "--manifest"])
        .arg(&project.manifest_path)
        .arg("--app-config")
        .arg(&project.config_path)
        .args(["--yes", "--no-diff"])
        .current_dir(project.directory.path())
        .env(
            PROVIDER_ENDPOINT_ENV,
            "https://overlay.example/openrtb2/auction",
        )
        .env(BIDDER_PROVIDER_ENV, "pbs-main")
        .output()
        .expect("should run ts config push with map overlays");

    assert!(
        output.status.success(),
        "map-shaped overlays should push successfully: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let local_store_path = project
        .directory
        .path()
        .join(".edgezero/local-config-trusted_server_config.json");
    let local_store: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(local_store_path).expect("should read pushed local config"),
    )
    .expect("should parse local config store");
    let envelope_json = local_store
        .as_object()
        .and_then(|entries| entries.values().next())
        .and_then(serde_json::Value::as_str)
        .expect("should contain a blob envelope");
    let envelope: serde_json::Value =
        serde_json::from_str(envelope_json).expect("should parse blob envelope");

    assert_eq!(
        envelope["data"]["auction"]["providers"]["pbs-main"]["endpoint"],
        "https://overlay.example/openrtb2/auction"
    );
    assert_eq!(
        envelope["data"]["auction"]["bidders"]["example-bidder"]["provider"],
        "pbs-main"
    );
}

#[test]
fn pushed_envelope_sha_is_stable_for_one_context_key_allowlist() {
    let project = migrated_project();
    let mut document = fs::read_to_string(&project.config_path)
        .expect("should read config")
        .parse::<DocumentMut>()
        .expect("should parse config");
    document["auction"]["allowed_context_keys"] = value(
        ["zeta", "alpha", "gamma", "beta", "epsilon", "delta"]
            .into_iter()
            .collect::<Array>(),
    );
    fs::write(&project.config_path, document.to_string()).expect("should write allowlist config");

    let run = |operation: &str, flags: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_ts"))
            .args(["config", operation, "--adapter", "axum", "--manifest"])
            .arg(&project.manifest_path)
            .arg("--app-config")
            .arg(&project.config_path)
            .args(flags)
            .current_dir(project.directory.path())
            .output()
            .expect("should run config command")
    };
    let push = run("push", &["--yes", "--no-diff"]);
    assert!(
        push.status.success(),
        "should push config: {}",
        String::from_utf8_lossy(&push.stderr)
    );
    let store = project
        .directory
        .path()
        .join(".edgezero/local-config-trusted_server_config.json");
    let original = fs::read(&store).expect("should read pushed envelope");

    for _ in 0..16 {
        let diff = run("diff", &["--local", "--exit-code"]);
        assert!(
            diff.status.success(),
            "should report no config diff:\n{}{}",
            String::from_utf8_lossy(&diff.stdout),
            String::from_utf8_lossy(&diff.stderr)
        );
        assert!(
            String::from_utf8_lossy(&diff.stderr).contains("no changes"),
            "should report matching envelope hashes: {}",
            String::from_utf8_lossy(&diff.stderr)
        );
        let push = run("push", &["--yes", "--no-diff"]);
        assert!(
            push.status.success(),
            "should repeat config push successfully: {}",
            String::from_utf8_lossy(&push.stderr)
        );
        assert!(
            String::from_utf8_lossy(&push.stderr).contains("no changes"),
            "should skip an unchanged push: {}",
            String::from_utf8_lossy(&push.stderr)
        );
        assert_eq!(
            fs::read(&store).expect("should read local store"),
            original,
            "should leave stored envelope unchanged"
        );
    }
}

#[test]
fn config_validate_and_push_reject_unknown_integration_ids_and_fields() {
    let cases = [
        ("prebdi", "enabled", true, "Unknown integration IDs: prebdi"),
        (
            "gpt",
            "rewrite_scripts",
            false,
            "unknown field `rewrite_scripts`",
        ),
        ("gpt", "enable", false, "unknown field `enable`"),
        ("osano", "made_up_key", false, "unknown field `made_up_key`"),
    ];
    for (id, field, field_value, expected) in cases {
        for command in ["validate", "push"] {
            let project = migrated_project();
            let mut document = fs::read_to_string(&project.config_path)
                .expect("should read valid config")
                .parse::<DocumentMut>()
                .expect("should parse valid config");
            document["integrations"][id] = toml_edit::table();
            document["integrations"][id][field] = value(field_value);
            fs::write(&project.config_path, document.to_string())
                .expect("should write invalid integration config");
            let mut process = Command::new(env!("CARGO_BIN_EXE_ts"));
            process
                .args(["config", command, "--manifest"])
                .arg(&project.manifest_path)
                .arg("--app-config")
                .arg(&project.config_path)
                .current_dir(project.directory.path());
            if command == "push" {
                process.args(["--adapter", "axum", "--yes", "--no-diff"]);
            }

            let output = process.output().expect("should run config command");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                !output.status.success(),
                "should reject {id}.{field} during {command}: {stderr}"
            );
            assert!(
                stderr.contains(expected),
                "should name {expected} during {command}: {stderr}"
            );
            assert!(
                !project
                    .directory
                    .path()
                    .join(".edgezero/local-config-trusted_server_config.json")
                    .exists(),
                "should reject invalid configuration before writing a local blob"
            );
        }
    }
}

#[test]
fn axum_publishes_enabled_identity_provider() {
    let project = migrated_project();
    let mut config = fs::read_to_string(&project.config_path).expect("should read config");
    config.push_str(
        r#"
[[ec.partners]]
name = "liveramp"
source_domain = "liveramp.example.com"
bidstream_enabled = true

[[ec.identity_providers]]
id = "liveramp"
kind = "liveramp"
endpoint = "https://envelope.example.com/api/identity/v2/envelope"
allowed_domains = ["envelope.example.com"]
sources = ["liveramp.example.com"]
[ec.identity_providers.settings]
placement_id = 14
hashed_email = { enabled = true, path = ".liveramp" }

[ec.hashed_email]
endpoint = "https://localhost/api/user/status"
"#,
    );
    fs::write(&project.config_path, config).expect("should write enabled provider config");

    let published = pushed_config_with_env(&project, REWRITE_ENV, "true");

    assert_eq!(
        published["ec"]["identity_providers"][0]["id"], "liveramp",
        "should publish a provider supported by the Axum runtime"
    );
}

#[test]
fn identity_endpoint_typed_validation_and_push_share_effective_overlay() {
    let project = migrated_project();
    let mut document = fs::read_to_string(&project.config_path)
        .expect("should read migrated config")
        .parse::<DocumentMut>()
        .expect("should parse migrated config");
    document["proxy"]["identity_endpoints"]["0"] = toml_edit::table();
    for (key, raw) in [
        ("id", "measurement"),
        ("origin", "https://measurement.example.com"),
        ("path_exact", "/event"),
    ] {
        document["proxy"]["identity_endpoints"]["0"][key] = value(raw);
    }
    fs::write(&project.config_path, document.to_string()).expect("should seed endpoint leaves");
    let overlay = "TRUSTED_SERVER__PROXY__IDENTITY_ENDPOINTS__0__PATH_EXACT";
    let pushed = pushed_config_with_env(&project, overlay, "/overlay");
    assert_eq!(
        pushed["proxy"]["identity_endpoints"][0]["path_exact"], "/overlay",
        "should publish validated effective endpoint overlay"
    );
    for operation in ["validate", "push"] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ts"));
        command
            .args(["config", operation, "--manifest"])
            .arg(&project.manifest_path)
            .arg("--app-config")
            .arg(&project.config_path)
            .current_dir(project.directory.path())
            .env(overlay, "invalid-path");
        if operation == "push" {
            command.args(["--adapter", "axum", "--yes", "--no-diff"]);
        }
        let output = command.output().expect("should run typed config command");
        assert!(
            !output.status.success(),
            "should reject invalid endpoint during {operation}"
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("identity_endpoints"),
            "should identify endpoint validation failure"
        );
    }
}

/// Synthetic read-only host snapshot for published app-config reconstruction.
struct PublishedSecretSnapshot;

#[async_trait(?Send)]
impl PlatformSecretStore for PublishedSecretSnapshot {
    fn get_bytes(&self, store: &StoreName, key: &str) -> Result<Vec<u8>, Report<PlatformError>> {
        if store.as_ref() != "trusted_server_secrets" {
            return Err(Report::new(PlatformError::SecretStore));
        }
        let value = match key {
            "integration_proxy_secret"
            | "integration_ec_passphrase"
            | "integration_admin_password" => "example-resolved-secret-at-least-thirty-two-bytes",
            "integration_partner_token_alpha" => {
                "example-partner-alpha-resolved-secret-at-least-32-bytes"
            }
            "integration_partner_token_bravo" => {
                "example-partner-bravo-resolved-secret-at-least-32-bytes"
            }
            _ => return Err(Report::new(PlatformError::SecretStore)),
        };
        Ok(value.as_bytes().to_vec())
    }

    async fn create(
        &self,
        _store: &StoreId,
        _name: &str,
        _value: &str,
    ) -> Result<(), Report<PlatformError>> {
        Err(Report::new(PlatformError::SecretStore))
    }

    async fn delete(&self, _store: &StoreId, _name: &str) -> Result<(), Report<PlatformError>> {
        Err(Report::new(PlatformError::SecretStore))
    }
}

#[test]
fn auctioneer_config_pushed_envelope_loads_without_a_policy() {
    let project = migrated_project();
    pushed_config_with_env(&project, REWRITE_ENV, "true");

    let settings = load_pushed_auctioneer_settings(&project);

    assert_eq!(
        settings.publisher.proxy_secret.expose(),
        "example-resolved-secret-at-least-thirty-two-bytes",
        "should resolve the published proxy reference from the finite snapshot"
    );
    assert_eq!(
        settings.ec.passphrase.expose(),
        "example-resolved-secret-at-least-thirty-two-bytes",
        "should resolve the published identity reference from the finite snapshot"
    );
    assert!(
        settings.auctioneer.is_none(),
        "should keep the policy absent"
    );
}

fn load_pushed_auctioneer_settings(
    project: &MigratedProject,
) -> trusted_server_core::settings::Settings {
    let path = project
        .directory
        .path()
        .join(".edgezero/local-config-trusted_server_config.json");
    let store: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(path).expect("should read pushed config store"))
            .expect("should decode config store");
    let encoded = store
        .as_object()
        .and_then(|entries| entries.values().next())
        .and_then(serde_json::Value::as_str)
        .expect("should retain the actual blob envelope");
    trusted_server_core::config_payload::settings_from_config_blob(
        encoded,
        &PublishedSecretSnapshot,
        &StoreName::from("trusted_server_secrets"),
    )
    .expect("should verify the pushed envelope and resolve its finite secret snapshot")
}

#[cfg(feature = "auctioneer")]
mod auctioneer_configuration_tests {
    use super::*;
    const AUCTIONEER_DEBUG_ENV: &str = "TRUSTED_SERVER__AUCTIONEER__ACCOUNT_DEFAULTS__DEBUG_ALLOW";

    fn auctioneer_config_project(debug_leaf: bool) -> MigratedProject {
        let project = migrated_project();
        let mut document = fs::read_to_string(&project.config_path)
            .expect("should read config")
            .parse::<DocumentMut>()
            .expect("should parse config");
        document["auctioneer"] = toml_edit::table();
        document["auctioneer"]["schema_version"] = value(1);
        if debug_leaf {
            document["auctioneer"]["account_defaults"] = toml_edit::table();
            document["auctioneer"]["account_defaults"]["debug_allow"] = value(false);
            document["auctioneer"]["account_defaults"]["bid_rounding"] = value("down");
        }
        fs::write(&project.config_path, document.to_string()).expect("should write shared policy");
        project
    }

    fn read_pushed_config(project: &MigratedProject) -> serde_json::Value {
        let path = project
            .directory
            .path()
            .join(".edgezero/local-config-trusted_server_config.json");
        let store: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(path).expect("should read local config store"),
        )
        .expect("should decode local store");
        let encoded = store
            .as_object()
            .and_then(|entries| entries.values().next())
            .and_then(serde_json::Value::as_str)
            .expect("should retain an encoded config blob");
        let envelope: serde_json::Value =
            serde_json::from_str(encoded).expect("should decode config envelope");
        envelope["data"].clone()
    }

    #[test]
    fn auctioneer_config_scalar_overlay_survives_push_and_runtime_shape_loading() {
        let project = auctioneer_config_project(true);
        let data = pushed_config_with_env(&project, AUCTIONEER_DEBUG_ENV, "true");
        assert_eq!(
            data["auctioneer"]["account_defaults"]["debug_allow"], true,
            "should apply the generic nested environment override"
        );
        let settings = load_pushed_auctioneer_settings(&project);
        assert_eq!(
            serde_json::to_value(settings).expect("should serialize runtime settings")["auctioneer"]
                ["account_defaults"]["debug_allow"],
            true,
            "should preserve the override through runtime shape loading"
        );
    }

    #[test]
    fn auctioneer_config_no_env_retains_authored_shared_value() {
        let project = auctioneer_config_project(true);
        let output = Command::new(env!("CARGO_BIN_EXE_ts"))
            .args(["config", "push", "--adapter", "axum", "--manifest"])
            .arg(&project.manifest_path)
            .arg("--app-config")
            .arg(&project.config_path)
            .args(["--yes", "--no-diff", "--no-env"])
            .current_dir(project.directory.path())
            .env(AUCTIONEER_DEBUG_ENV, "true")
            .output()
            .expect("should run push with overlays disabled");
        assert!(
            output.status.success(),
            "should accept the shared policy without the override: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            read_pushed_config(&project)["auctioneer"]["account_defaults"]["debug_allow"],
            false,
            "should retain the authored value under --no-env"
        );
    }

    #[test]
    fn auctioneer_config_overlays_do_not_create_absent_sections_or_leaves() {
        let missing_section = migrated_project();
        let data = pushed_config_with_env(&missing_section, AUCTIONEER_DEBUG_ENV, "true");
        assert!(
            data.get("auctioneer").is_none(),
            "should preserve remote-only output when the section is absent"
        );
        let missing_leaf = auctioneer_config_project(false);
        let data = pushed_config_with_env(&missing_leaf, AUCTIONEER_DEBUG_ENV, "true");
        assert!(
            data["auctioneer"]["account_defaults"]
                .get("debug_allow")
                .is_none(),
            "should preserve the existing-leaf overlay contract"
        );
    }

    #[test]
    fn auctioneer_config_invalid_overlays_preserve_published_configuration() {
        let project = auctioneer_config_project(true);
        pushed_config_with_env(&project, AUCTIONEER_DEBUG_ENV, "false");
        let store = project
            .directory
            .path()
            .join(".edgezero/local-config-trusted_server_config.json");
        let previous = fs::read(&store).expect("should read accepted config bytes");
        for (key, raw) in [
            (AUCTIONEER_DEBUG_ENV, "not-a-boolean"),
            (
                "TRUSTED_SERVER__AUCTIONEER__ACCOUNT_DEFAULTS__BID_ROUNDING",
                "",
            ),
            ("TRUSTED_SERVER__AUCTIONEER__SCHEMA_VERSION", "2"),
        ] {
            for operation in ["validate", "push"] {
                let mut command = Command::new(env!("CARGO_BIN_EXE_ts"));
                command
                    .args(["config", operation, "--manifest"])
                    .arg(&project.manifest_path)
                    .arg("--app-config")
                    .arg(&project.config_path)
                    .current_dir(project.directory.path())
                    .env(key, raw);
                if operation == "push" {
                    command.args(["--adapter", "axum", "--yes", "--no-diff"]);
                }
                let output = command
                    .output()
                    .expect("should run shared config validation");
                assert!(
                    !output.status.success(),
                    "should reject invalid shared policy during {operation}"
                );
                assert_eq!(
                    fs::read(&store).expect("should read the retained config store"),
                    previous,
                    "should preserve accepted bytes after a rejected {operation}"
                );
            }
        }
    }
}

#[test]
fn auctioneer_config_effective_feature_controls_authored_section() {
    let project = migrated_project();
    pushed_config_with_env(&project, REWRITE_ENV, "true");
    let store = project
        .directory
        .path()
        .join(".edgezero/local-config-trusted_server_config.json");
    let previous = fs::read(&store).expect("should read baseline config bytes");
    let mut document = fs::read_to_string(&project.config_path)
        .expect("should read config")
        .parse::<DocumentMut>()
        .expect("should parse config");
    document["auctioneer"] = toml_edit::table();
    document["auctioneer"]["schema_version"] = value(1);
    fs::write(&project.config_path, document.to_string()).expect("should author shared policy");
    for operation in ["validate", "push"] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ts"));
        command
            .args(["config", operation, "--manifest"])
            .arg(&project.manifest_path)
            .arg("--app-config")
            .arg(&project.config_path)
            .current_dir(project.directory.path());
        if operation == "push" {
            command.args(["--adapter", "axum", "--yes", "--no-diff"]);
        }
        let output = command
            .output()
            .expect("should validate authored policy without compiled support");
        let available = trusted_server_core::auctioneer_policy::CONFIG_AVAILABLE;
        assert_eq!(
            output.status.success(),
            available,
            "should follow the effective core feature during {operation}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        if !available {
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("AuctioneerUnavailable"),
                "should identify the feature boundary during {operation}"
            );
        }
        if !available || operation == "validate" {
            assert_eq!(
                fs::read(&store).expect("should read baseline config"),
                previous,
                "should preserve accepted bytes when no new policy was published"
            );
        }
    }
    if trusted_server_core::auctioneer_policy::CONFIG_AVAILABLE {
        let data = pushed_config_with_env(&project, REWRITE_ENV, "true");
        assert_eq!(
            data["auctioneer"]["schema_version"], 1,
            "should publish the shared policy under the effective core feature"
        );
        load_pushed_auctioneer_settings(&project);
    }
}
