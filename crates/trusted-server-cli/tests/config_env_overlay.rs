//! Regression coverage for typed app-config environment overlays.

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::process::{Command, Output};

use tempfile::TempDir;
use toml_edit::{Array, DocumentMut, value};

const LEGACY_CONFIG: &str = include_str!(
    "../../trusted-server-integration-tests/fixtures/configs/trusted-server.integration.toml"
);
const MANIFEST: &str = r#"
[app]
name = "trusted-server"

[adapters.axum.adapter]
crate = "crates/trusted-server-adapter-axum"
manifest = "crates/trusted-server-adapter-axum/axum.toml"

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

fn pushed_config_with_env(
    project: &MigratedProject,
    key: &str,
    raw_value: &str,
) -> serde_json::Value {
    pushed_config_with_envs(project, &[(key, raw_value)], key)
}

#[allow(
    clippy::panic,
    reason = "integration test setup reports the case on failure"
)]
fn pushed_config_with_envs(
    project: &MigratedProject,
    overlays: &[(&str, &str)],
    case: &str,
) -> serde_json::Value {
    let output = Command::new(env!("CARGO_BIN_EXE_ts"))
        .args(["config", "push", "--adapter", "axum", "--manifest"])
        .arg(&project.manifest_path)
        .arg("--app-config")
        .arg(&project.config_path)
        .args(["--yes", "--no-diff"])
        .current_dir(project.directory.path())
        .envs(overlays.iter().copied())
        .output()
        .unwrap_or_else(|error| panic!("{case}: should run ts config push: {error}"));
    assert!(
        output.status.success(),
        "{case}: config push should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let local_store_path = project
        .directory
        .path()
        .join(".edgezero/local-config-trusted_server_config.json");
    let local_store: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(local_store_path)
            .unwrap_or_else(|error| panic!("{case}: should read pushed local config: {error}")),
    )
    .unwrap_or_else(|error| panic!("{case}: should parse local config store: {error}"));
    let envelope_json = local_store
        .as_object()
        .and_then(|entries| entries.values().next())
        .and_then(serde_json::Value::as_str)
        .unwrap_or_else(|| panic!("{case}: should contain a blob envelope"));
    let envelope: serde_json::Value = serde_json::from_str(envelope_json)
        .unwrap_or_else(|error| panic!("{case}: should parse blob envelope: {error}"));
    let config = envelope["data"].clone();
    if config["publisher"].get("public_origin").is_none() {
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("publisher.public_origin is unset"),
            "{case}: push should warn before publishing the HTTPS/domain fallback"
        );
    }
    config
}

#[test]
fn fastly_push_rejects_an_overlay_that_aliases_selected_endpoints_before_writing() {
    let project = migrated_project();
    let manifest = MANIFEST.replace("axum", "fastly");
    fs::write(&project.manifest_path, manifest).expect("should select Fastly");
    let adapter_dir = project
        .directory
        .path()
        .join("crates/trusted-server-adapter-fastly");
    fs::create_dir_all(&adapter_dir).expect("should create fixture adapter");
    let adapter_manifest = adapter_dir.join("fastly.toml");
    let initial = "[local_server.config_stores.trusted_server_config.contents]\n";
    fs::write(&adapter_manifest, initial).expect("should write local manifest");
    let mut config = fs::read_to_string(&project.config_path).expect("should read test config");
    config.push_str(
        r#"
[events.destinations.warehouse.fastly]
endpoint = "warehouse"
[events.destinations.archive.fastly]
endpoint = "archive"
[telemetry.auction]
destinations = ["warehouse", "archive"]
"#,
    );
    fs::write(&project.config_path, config).expect("should write event bindings");
    let push = |endpoint: &str| {
        Command::new(env!("CARGO_BIN_EXE_ts"))
            .args([
                "config",
                "push",
                "--adapter",
                "fastly",
                "--local",
                "--yes",
                "--no-diff",
            ])
            .current_dir(project.directory.path())
            .env(
                "TRUSTED_SERVER__EVENTS__DESTINATIONS__ARCHIVE__FASTLY__ENDPOINT",
                endpoint,
            )
            .output()
            .expect("should run local Fastly push")
    };
    let invalid = push("warehouse");
    assert!(!invalid.status.success());
    assert!(
        String::from_utf8_lossy(&invalid.stderr).contains("multiple selected event destinations")
    );
    assert_eq!(
        fs::read_to_string(&adapter_manifest).expect("should read manifest"),
        initial
    );
    let valid = push("new_archive");
    assert!(
        valid.status.success(),
        "{}",
        String::from_utf8_lossy(&valid.stderr)
    );
    assert!(
        fs::read_to_string(&adapter_manifest)
            .expect("should read manifest")
            .contains("new_archive")
    );
}

#[test]
fn event_bindings_use_the_effective_config_and_omit_disabled_selections() {
    let project = migrated_project();
    let mut config = fs::read_to_string(&project.config_path).expect("should read test config");
    config.push_str(
        r#"
[events.destinations.warehouse.fastly]
endpoint = "original"
[telemetry.auction]
destinations = ["warehouse"]
"#,
    );
    fs::write(&project.config_path, &config).expect("should add event binding");
    let key = "TRUSTED_SERVER__EVENTS__DESTINATIONS__WAREHOUSE__FASTLY__ENDPOINT";
    let data = pushed_config_with_env(&project, key, "selected");
    assert_eq!(
        data["events"]["destinations"]["warehouse"]["fastly"]["endpoint"],
        "selected"
    );
    assert_eq!(
        data["telemetry"]["auction"]["destinations"],
        serde_json::json!(["warehouse"])
    );

    fs::write(
        &project.config_path,
        config.replace("[\"warehouse\"]", "[]"),
    )
    .expect("should disable selection");
    let disabled = pushed_config_with_env(&project, key, "selected");
    assert!(disabled.get("telemetry").is_none());
    assert_eq!(disabled["events"], data["events"]);
}

#[test]
fn config_push_applies_overrides_only_to_existing_leaves() {
    for (case, has_leaves, origin_override) in [
        ("optional leaves present", true, "http:localhost:7676"),
        ("optional leaves absent", false, "http://localhost:7676"),
    ] {
        let project = migrated_project();
        if has_leaves {
            let mut document = fs::read_to_string(&project.config_path)
                .unwrap_or_else(|error| panic!("{case}: should read migrated config: {error}"))
                .parse::<DocumentMut>()
                .unwrap_or_else(|error| panic!("{case}: should parse migrated config: {error}"));
            document["publisher"]["public_origin"] = value("https://ads.example.com");
            document["auction"]["rewrite_clicks"] = value(true);
            fs::write(&project.config_path, document.to_string())
                .unwrap_or_else(|error| panic!("{case}: should write config: {error}"));
        }

        let config = pushed_config_with_envs(
            &project,
            &[(PUBLIC_ORIGIN_ENV, origin_override), (CLICKS_ENV, "false")],
            case,
        );

        if has_leaves {
            assert_eq!(
                config["publisher"]["public_origin"], "http://localhost:7676",
                "{case}: should push the normalized public origin"
            );
            assert_eq!(
                config["auction"]["rewrite_clicks"],
                serde_json::Value::Bool(false),
                "{case}: should push the rewrite_clicks override"
            );
        } else {
            assert!(
                config["publisher"].get("public_origin").is_none(),
                "{case}: should retain the omitted public origin"
            );
            assert!(
                config["auction"].get("rewrite_clicks").is_none(),
                "{case}: should omit the unset rewrite_clicks default"
            );
        }
    }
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
fn migrated_config_applies_boolean_environment_overrides() {
    let project = migrated_project();
    let config = pushed_config_with_envs(
        &project,
        &[
            (REWRITE_ENV, "false"),
            (SANITIZE_ENV, "true"),
            (GAM_ATTRIBUTION_ENV, "true"),
            (AD_TEMPLATES_ENABLED_ENV, "false"),
        ],
        "boolean overrides",
    );

    for (case, actual, expected) in [
        (REWRITE_ENV, &config["auction"]["rewrite_creatives"], false),
        (SANITIZE_ENV, &config["auction"]["sanitize_creatives"], true),
        (
            GAM_ATTRIBUTION_ENV,
            &config["integrations"]["gpt"]["gam_attribution_enabled"],
            true,
        ),
        (
            AD_TEMPLATES_ENABLED_ENV,
            &config["creative_opportunities"]["enabled"],
            false,
        ),
    ] {
        assert_eq!(
            actual,
            &serde_json::Value::Bool(expected),
            "{case}: should contain the boolean environment override"
        );
    }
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
        ("prebdi", "enabled", true, "Unknown integration ID"),
        (
            "gpt",
            "rewrite_scripts",
            false,
            "Invalid integration configuration",
        ),
        ("gpt", "enable", false, "Invalid integration configuration"),
        (
            "osano",
            "made_up_key",
            false,
            "Invalid integration configuration",
        ),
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
            let rejected_key = if field_value { id } else { field };
            assert!(
                !stderr.contains(rejected_key),
                "should not echo untrusted integration keys during {command}: {stderr}"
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

#[cfg(unix)]
#[test]
fn cloudflare_config_commands_validate_providers_without_requiring_storage() {
    let project = migrated_project();
    let root = project.directory.path();
    let adapter_dir = root.join("crates/trusted-server-adapter-cloudflare");
    fs::create_dir_all(&adapter_dir).expect("should create Cloudflare adapter directory");
    fs::write(
        &project.manifest_path,
        MANIFEST
            .replace("axum", "cloudflare")
            .replace("/cloudflare.toml", "/wrangler.toml"),
    )
    .expect("should target Cloudflare");
    fs::write(
        adapter_dir.join("wrangler.toml"),
        "[[kv_namespaces]]\nbinding = 'trusted_server_config'\nid = 'fixture'\n",
    )
    .expect("should declare the configuration KV binding");
    // Keep push and diff local without a Wrangler installation or account. The
    // adapter runs Wrangler from the directory containing its manifest.
    let wrangler = root.join("wrangler");
    fs::write(
        &wrangler,
        r#"#!/bin/sh
case "$1 $2 $3" in
    'kv key get') printf '%s\n' 'Value not found' ;;
    'kv bulk put') /bin/cp "$4" published.json ;;
    *) exit 1 ;;
esac
"#,
    )
    .expect("should write a local Wrangler stand-in");
    fs::set_permissions(&wrangler, fs::Permissions::from_mode(0o700))
        .expect("should make the Wrangler stand-in executable");

    let baseline = fs::read_to_string(&project.config_path).expect("should read test config");
    let valid = format!("{baseline}\n[[ec.identity_providers]]\nkind = 'sharedid'\n");
    let explicit = valid.replace("[ec.storage]\n", "[ec.storage]\nprovider = 'records'\n");
    let invalid = format!("{explicit}\n[ec.identity_providers.settings]\ncookie_names = []\n");
    let mtls = explicit.replace(
        "[auction.providers.pbs-main]\n",
        "[auction.providers.pbs-main]\nmtls = true\n",
    );
    let published = adapter_dir.join("published.json");
    for (case, config, storage_provider, rejected_operations) in [
        ("explicit records", &explicit, Some("records"), &[][..]),
        ("providerless storage shorthand", &valid, None, &[][..]),
        (
            "invalid identity provider",
            &invalid,
            None,
            &["validate", "push", "diff"][..],
        ),
        (
            "unsupported auction mTLS",
            &mtls,
            None,
            &["push", "diff"][..],
        ),
    ] {
        fs::write(&project.config_path, config).expect("should write the case config");
        for operation in ["validate", "push", "diff"] {
            let mut command = Command::new(env!("CARGO_BIN_EXE_ts"));
            command
                .args(["config", operation, "--no-env"])
                .current_dir(root)
                .env_clear()
                .env("PATH", root);
            if operation != "validate" {
                command.args(["--adapter", "cloudflare", "--local"]);
            }
            if operation == "push" {
                command.args(["--yes", "--no-diff"]);
            }
            let output = command
                .output()
                .expect("should run the typed config command");
            let stderr = String::from_utf8_lossy(&output.stderr);
            let rejected = rejected_operations.contains(&operation);
            assert_eq!(
                output.status.success(),
                !rejected,
                "{case}: unexpected {operation} result: {stderr}"
            );
            if rejected {
                let validation_error = if operation == "diff" {
                    "local validation failed"
                } else {
                    "typed app-config failed validation"
                };
                assert!(
                    stderr.contains(validation_error),
                    "{case}: should fail {operation} during validation: {stderr}"
                );
            }
            if operation == "push" && !rejected {
                let bulk: serde_json::Value = serde_json::from_slice(
                    &fs::read(&published).expect("should read the pushed envelope"),
                )
                .expect("should decode Wrangler bulk input");
                let envelope: serde_json::Value = serde_json::from_str(
                    bulk[0]["value"]
                        .as_str()
                        .expect("should contain the envelope"),
                )
                .expect("should decode the pushed envelope");
                let ec = &envelope["data"]["ec"];
                assert_eq!(ec["identity_providers"][0]["kind"], "sharedid");
                assert_eq!(ec["storage"]["store"], "trusted_server_kv");
                assert_eq!(ec["storage"]["provider"].as_str(), storage_provider);
                fs::remove_file(&published).expect("should clear the captured envelope");
            } else {
                assert!(!published.exists(), "{case}: {operation} should not write");
            }
        }
    }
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
