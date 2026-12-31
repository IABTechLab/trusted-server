//! Check Cloudflare config and application storage through the actual CLI provision preview.

use std::fs;
use std::process::Command;

use tempfile::TempDir;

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

fn preview(project: &TempDir) -> String {
    let wrangler = project
        .path()
        .join("crates/trusted-server-adapter-cloudflare/wrangler.toml");
    let before = fs::read(&wrangler).expect("should snapshot the manifest");
    let output = Command::new(env!("CARGO_BIN_EXE_ts"))
        .args(["provision", "--adapter", "cloudflare", "--dry-run"])
        .current_dir(project.path())
        .env_clear()
        .env("RUST_LOG", "info")
        .output()
        .expect("should run the actual CLI preview");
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
fn unified_manifest_previews_config_kv_and_a_record_shard() {
    let output = preview(&project());

    assert!(
        output.contains("cloudflare KV `trusted_server_kv`")
            && output.contains(
                "durable object binding `EDGEZERO_RECORD_SHARDS` and SQLite migration for `EdgeZeroRecordShard`",
            ),
        "should preview SQLite Durable Objects for the declared application store: {output}"
    );
    assert!(
        !output.contains("wrangler kv namespace create trusted_server_kv`"),
        "should not plan Workers KV for application records: {output}"
    );
    assert!(
        output.contains("wrangler kv namespace create trusted_server_config`"),
        "should keep app-config staging in its separate namespace: {output}"
    );
}
