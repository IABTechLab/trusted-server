//! Regression coverage for typed app-config environment overlays.

use std::fs;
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

fn push_with_overlays(project: &MigratedProject, overlays: &[(&str, &str)]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ts"))
        .args(["config", "push", "--adapter", "axum", "--manifest"])
        .arg(&project.manifest_path)
        .arg("--app-config")
        .arg(&project.config_path)
        .args(["--local", "--yes", "--no-diff"])
        .current_dir(project.directory.path())
        .envs(overlays.iter().copied())
        .output()
        .expect("should run ts config push")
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
    let output = push_with_overlays(project, overlays);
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
fn config_push_ignores_indexed_overrides_and_preserves_secret_references() {
    let project = migrated_project();
    let config = pushed_config_with_envs(
        &project,
        &[
            (
                "TRUSTED_SERVER__PUBLISHER__ORIGIN_URL",
                "https://updated.example.com",
            ),
            ("TRUSTED_SERVER__HANDLERS__0__PATH", "("),
            ("TRUSTED_SERVER__HANDLERS__0__USERNAME", "other"),
            ("TRUSTED_SERVER__HANDLERS__0__PASSWORD", "other_password"),
            ("TRUSTED_SERVER__EC__PARTNERS__0__NAME", "Other"),
            ("TRUSTED_SERVER__EC__PARTNERS__1__API_TOKEN", "other_token"),
        ],
        "indexed overrides",
    );

    assert_eq!(
        config["publisher"]["origin_url"], "https://updated.example.com",
        "should apply the scalar override in the same push"
    );
    let handler = &config["handlers"][0];
    assert_eq!(
        handler["path"], "^/_ts/admin",
        "should ignore even an invalid indexed regex"
    );
    assert_eq!(
        handler["username"], "admin",
        "should preserve the configured username"
    );
    assert_eq!(
        handler["password"], "integration_admin_password",
        "should publish the original secret key"
    );
    assert_eq!(
        config["ec"]["partners"][0]["name"], "Integration Test Partner",
        "should preserve the first partner"
    );
    assert_eq!(
        config["ec"]["partners"][1]["api_token"], "integration_partner_token_bravo",
        "should preserve the second partner's token key"
    );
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
fn config_push_requires_an_array_for_handler_secret_validation() {
    let project = migrated_project();
    let source = fs::read_to_string(&project.config_path).expect("should read config");
    fs::write(
        &project.config_path,
        source.replace("[[handlers]]", "[handlers.0]"),
    )
    .expect("should write numbered handler table");

    let output = push_with_overlays(&project, &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && stderr.contains("expected an array at `handlers`"),
        "should reject the numbered table during secret validation: {stderr}"
    );
}

#[test]
fn config_push_checks_handler_patterns_from_toml() {
    for pattern in ["(", "^/other"] {
        let project = migrated_project();
        let source = fs::read_to_string(&project.config_path).expect("should read config");
        fs::write(&project.config_path, source.replace("^/_ts/admin", pattern))
            .expect("should change handler pattern");
        let output = push_with_overlays(&project, &[]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && stderr.contains("app config failed validation"),
            "should reject {pattern} during validation: {stderr}"
        );
    }
}

#[test]
fn config_push_rejects_whole_array_overrides() {
    let project = migrated_project();
    let mut document = fs::read_to_string(&project.config_path)
        .expect("should read config")
        .parse::<DocumentMut>()
        .expect("should parse config");
    document["creative_opportunities"]["slot"] = value(Array::new());
    fs::write(&project.config_path, document.to_string()).expect("should seed slot array");
    for key in [
        "TRUSTED_SERVER__HANDLERS",
        "TRUSTED_SERVER__CREATIVE_OPPORTUNITIES__SLOT",
    ] {
        let output = push_with_overlays(&project, &[(key, "[]")]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success()
                && stderr.contains(key)
                && stderr.contains("scalar leaves only"),
            "should reject replacing {key} before deserialization: {stderr}"
        );
    }
}

#[test]
fn config_push_overlays_existing_scalar_fields_and_normalizes_proxy_domains() {
    let project = migrated_project();
    let mut document = fs::read_to_string(&project.config_path)
        .expect("should read config")
        .parse::<DocumentMut>()
        .expect("should parse config");
    document["publisher"]["origin_host_header_override"] = value("original.example.com");
    let source = document.to_string()
        + r#"
[response_headers]
X-Label = "original"

[proxy]
allowed_domains = [" AD.EXAMPLE.COM ", " ", "*.CDN.Example.Com"]

[[proxy.asset_routes]]
prefix = "/images/"
origin_url = "https://assets.example.com"

[proxy.asset_routes.image_optimizer]
enabled = true
region = "us_east"
profile_set = "images"

[image_optimizer.profile_sets.images]
default_profile = "medium"

[image_optimizer.profile_sets.images.profiles]
medium = "width=100"
"#;
    fs::write(&project.config_path, source).expect("should write overlay targets");
    let config = pushed_config_with_envs(
        &project,
        &[
            (
                "TRUSTED_SERVER__PUBLISHER__ORIGIN_HOST_HEADER_OVERRIDE",
                "new.example.com",
            ),
            // EdgeZero currently ignores unknown keys silently. Expect a diagnostic
            // here once the overlay reports misspelled overrides.
            (
                "TRUSTED_SERVER__PUBLISHER__ORIGIN_HOST_HEADER_OVERIDE",
                "typo.example.com",
            ),
            ("TRUSTED_SERVER__RESPONSE_HEADERS", "ignored"),
            ("TRUSTED_SERVER__RESPONSE_HEADERS__X-LABEL", "updated"),
            (
                "TRUSTED_SERVER__PROXY__ASSET_ROUTES__0__IMAGE_OPTIMIZER__ENABLED",
                "false",
            ),
            (
                "TRUSTED_SERVER__IMAGE_OPTIMIZER__PROFILE_SETS__IMAGES__PROFILES__MEDIUM",
                "width=200",
            ),
            ("TRUSTED_SERVER__GIT_VERSION", "v0.0.0-example"),
            ("TRUSTED_SERVER__RELEASE_BUILD", "1"),
        ],
        "existing scalar fields",
    );
    assert_eq!(
        config["publisher"]["origin_host_header_override"], "new.example.com",
        "should apply only the correctly spelled override"
    );
    assert_eq!(
        config["response_headers"]["X-Label"], "updated",
        "should update an existing header by name"
    );
    assert_eq!(
        config["proxy"]["allowed_domains"],
        serde_json::json!(["ad.example.com", "*.cdn.example.com"]),
        "should publish normalized domains"
    );
    assert_eq!(
        config["proxy"]["asset_routes"][0]["image_optimizer"]["enabled"], true,
        "should ignore indexed route changes"
    );
    assert_eq!(
        config["image_optimizer"]["profile_sets"]["images"]["profiles"]["medium"], "width=200",
        "should update the existing profile"
    );
    for field in ["git_version", "release_build"] {
        assert!(
            config.get(field).is_none(),
            "should omit build input {field}"
        );
    }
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
