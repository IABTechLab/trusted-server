//! Check the documented selector through the actual provisioning command.

use std::fs;
use std::process::Command;

use tempfile::TempDir;

const RUNTIME_SELECTOR: &str = "EDGEZERO__STORES__KV__TRUSTED_SERVER_RUNTIME_KV__NAME";
const WORKER_BINDING: &str = "TRUSTED_SERVER_RUNTIME_KV";

fn project() -> TempDir {
    let project = tempfile::tempdir().expect("should create an isolated project");
    let mut manifest: toml::Value = toml::from_str(include_str!("../../../edgezero.toml"))
        .expect("should parse the actual unified manifest");
    manifest["adapters"]
        .as_table_mut()
        .expect("should declare adapters")
        .retain(|name, _| name == "cloudflare");
    fs::write(
        project.path().join("edgezero.toml"),
        toml::to_string(&manifest).expect("should serialize the isolated manifest"),
    )
    .expect("should write the unified manifest");
    let adapter = project
        .path()
        .join("crates/trusted-server-adapter-cloudflare");
    fs::create_dir_all(&adapter).expect("should create the adapter directory");
    fs::write(
        adapter.join("wrangler.toml"),
        include_str!("../../trusted-server-adapter-cloudflare/wrangler.toml"),
    )
    .expect("should copy the actual Wrangler manifest");
    project
}

fn preview(project: &TempDir, selector: Option<&str>) -> String {
    let wrangler = project
        .path()
        .join("crates/trusted-server-adapter-cloudflare/wrangler.toml");
    let before = fs::read(&wrangler).expect("should snapshot the manifest");
    let mut command = Command::new(env!("CARGO_BIN_EXE_ts"));
    command
        .args(["provision", "--adapter", "cloudflare", "--dry-run"])
        .current_dir(project.path())
        .env_clear()
        .env("RUST_LOG", "info");
    if let Some(selector) = selector {
        command.env(RUNTIME_SELECTOR, selector);
    }
    let output = command.output().expect("should run the actual CLI preview");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.status.success(),
        "should preview provisioning: {text}"
    );
    assert_eq!(
        fs::read(&wrangler).expect("should reread the manifest"),
        before,
        "should not provision or rewrite namespace placeholders during a dry run"
    );
    text
}

#[test]
fn documented_selector_provisions_the_binding_the_worker_opens() {
    let prefix = format!("export {RUNTIME_SELECTOR}=");
    let selector = include_str!("../../../docs/guide/cloudflare.md")
        .lines()
        .find_map(|line| line.strip_prefix(&prefix));
    let output = preview(&project(), selector);

    assert!(
        output.contains(&format!("wrangler kv namespace create {WORKER_BINDING}`")),
        "should target the Worker runtime binding through the documented selector: {output}"
    );
    assert!(
        !output.contains("wrangler kv namespace create trusted_server_runtime_kv`"),
        "should not create an unused lowercase runtime binding: {output}"
    );
    assert!(
        output.contains("wrangler kv namespace create trusted_server_config`"),
        "should keep app-config staging in its separate namespace: {output}"
    );
}

#[test]
fn unselected_unified_manifest_keeps_its_logical_default() {
    let output = preview(&project(), None);

    assert!(
        output.contains("wrangler kv namespace create trusted_server_runtime_kv`"),
        "should expose the unselected logical default as a control: {output}"
    );
    assert!(
        !output.contains(&format!("wrangler kv namespace create {WORKER_BINDING}`")),
        "should require the documented selector rather than the reference manifest: {output}"
    );
}
