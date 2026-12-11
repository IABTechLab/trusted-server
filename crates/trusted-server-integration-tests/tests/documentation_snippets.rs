use std::fs;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const GUIDE: &str = include_str!("../../../docs/guide/integration-guide.md");

#[test]
fn integration_guide_runtime_services_fixture_compiles() {
    check_guide_snippet("runtime-services");
}

#[test]
fn integration_guide_html_eof_fixture_compiles() {
    check_guide_snippet("html-eof");
}

#[test]
fn fixture_manifest_inherits_workspace_patches() {
    let workspace_manifest = include_str!("../../../Cargo.toml");
    let generated: toml::Table = toml::from_str(&fixture_manifest(
        std::path::Path::new("example-core"),
        workspace_manifest,
    ))
    .expect("should parse the standalone fixture manifest");
    let workspace: toml::Table =
        toml::from_str(workspace_manifest).expect("should parse the workspace manifest");

    assert_eq!(
        generated.get("patch"),
        workspace.get("patch"),
        "should preserve every workspace dependency source override in standalone examples"
    );
}

/// Returns the version requirement the workspace manifest gives `dependency`.
fn workspace_requirement(workspace_manifest: &str, dependency: &str) -> String {
    workspace_manifest
        .lines()
        .find_map(|line| {
            let assignment = line.trim().strip_prefix(dependency)?.trim_start();
            let value = assignment.strip_prefix('=')?;
            let start = value.find('"')? + 1;
            let end = start + value[start..].find('"')?;
            Some(value[start..end].to_owned())
        })
        .expect("should find the workspace dependency requirement")
}

/// Build an isolated example with the workspace dependency requirements and sources.
fn fixture_manifest(core_path: &std::path::Path, workspace_manifest: &str) -> String {
    let async_trait_requirement = workspace_requirement(workspace_manifest, "async-trait");
    let error_stack_requirement = workspace_requirement(workspace_manifest, "error-stack");
    let manifest = format!(
        "[package]\nname = \"documentation-snippet\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[workspace]\n\n[dependencies]\nasync-trait = \"{async_trait_requirement}\"\nerror-stack = \"{error_stack_requirement}\"\nfutures = \"0.3\"\ntrusted-server-core = {{ path = {:?} }}\n",
        core_path
    );
    let workspace: toml::Table =
        toml::from_str(workspace_manifest).expect("should parse the workspace manifest");
    let mut manifest: toml::Table =
        toml::from_str(&manifest).expect("should parse the standalone fixture manifest");
    if let Some(patches) = workspace.get("patch") {
        manifest.insert("patch".to_owned(), patches.clone());
    }
    toml::to_string(&manifest).expect("should encode the standalone fixture manifest")
}

fn check_guide_snippet(name: &str) {
    let start = format!("<!-- documentation-snippet:{name}:start -->");
    let end = format!("<!-- documentation-snippet:{name}:end -->");
    let marked = GUIDE
        .split_once(&start)
        .and_then(|(_, tail)| tail.split_once(&end).map(|(body, _)| body))
        .expect("should contain one bounded integration snippet");
    let source = marked
        .trim()
        .strip_prefix("```rust\n")
        .and_then(|body| body.strip_suffix("\n```"))
        .expect("should contain exactly one Rust fence inside the snippet markers");

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("should have a current system clock")
        .as_nanos();
    let fixture_root = std::env::temp_dir().join(format!(
        "trusted-server-documentation-snippet-{}-{nonce}",
        std::process::id()
    ));
    let source_dir = fixture_root.join("src");
    fs::create_dir_all(&source_dir).expect("should create isolated fixture directory");

    let repository_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(std::path::Path::parent)
        .expect("should resolve repository root")
        .canonicalize()
        .expect("should canonicalize repository root");
    let core_path = repository_root.join("crates/trusted-server-core");
    let workspace_manifest = fs::read_to_string(repository_root.join("Cargo.toml"))
        .expect("should read the workspace manifest");
    let manifest = fixture_manifest(&core_path, &workspace_manifest);
    fs::write(fixture_root.join("Cargo.toml"), manifest)
        .expect("should write isolated fixture manifest");
    fs::copy(
        repository_root.join("Cargo.lock"),
        fixture_root.join("Cargo.lock"),
    )
    .expect("should seed the fixture with the repository dependency resolution");
    fs::write(source_dir.join("lib.rs"), source).expect("should write exact documented source");

    let output = Command::new("cargo")
        .args(["check", "--offline", "--quiet"])
        .current_dir(&fixture_root)
        // The target directory is shared across runs for dependency-cache
        // reuse; cargo's own build-directory lock serializes concurrent runs.
        .env(
            "CARGO_TARGET_DIR",
            repository_root.join("target/documentation-snippets"),
        )
        .output()
        .expect("should execute cargo check for documented source");
    fs::remove_dir_all(&fixture_root).expect("should remove isolated fixture directory");

    assert!(
        output.status.success(),
        "documented integration fixture must compile:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
