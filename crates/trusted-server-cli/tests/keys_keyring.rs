//! Real CLI checks for operator-managed signing secrets.

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::Path;
use std::process::Command;

use serde_json::Value;

fn private_dir() -> tempfile::TempDir {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    builder.permissions(fs::Permissions::from_mode(0o700));
    builder.tempdir().expect("should create directory")
}

fn keys(path: &Path, action: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ts"));
    command
        .env_remove("TRUSTED_SERVER_ADMIN_PASSWORD")
        .args(["keys", action, "--keyring"])
        .arg(path);
    command
}

fn load(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).expect("should read keyring")).expect("should save JSON")
}

#[test]
fn rotation_retains_keys_until_confirmed_removal() {
    let dir = private_dir();
    let path = dir.path().join("ring");
    let rotate = |args: &[&str]| {
        keys(&path, "rotate")
            .args(args)
            .output()
            .expect("should run ts")
    };
    let deactivate = |args: &[&str]| {
        keys(&path, "deactivate")
            .args(args)
            .output()
            .expect("should run ts")
    };
    assert!(
        !rotate(&[]).status.success(),
        "should require explicit init"
    );
    let missing = deactivate(&["--kid", "key-a", "--delete"]);
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("missing keyring"),
        "should reject missing file before confirmation"
    );
    let result = rotate(&["--init", "--kid", "key-a"]);
    assert!(
        result.status.success(),
        "should initialize: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(
        String::from_utf8_lossy(&result.stdout).contains("staged"),
        "should describe staged state"
    );
    let initial = load(&path);
    assert!(
        !rotate(&["--init"]).status.success(),
        "should protect existing state"
    );
    assert!(
        rotate(&["--kid", "key-b"]).status.success(),
        "should rotate"
    );
    for (kid, reason) in [
        ("key-b", "current signing key"),
        ("absent", "unknown signing key"),
        ("key-a", "--yes"),
    ] {
        let result = deactivate(&["--kid", kid, "--delete"]);
        assert!(
            !result.status.success() && String::from_utf8_lossy(&result.stderr).contains(reason),
            "should settle local refusals before prompting for {kid}"
        );
    }
    let overlap = load(&path);
    assert_eq!(overlap["current"], "key-b", "should switch current key");
    assert!(
        initial["keys"][0] == overlap["keys"][0],
        "should retain first entry"
    );
    assert!(
        !deactivate(&["--kid", "key-b"]).status.success(),
        "should protect current"
    );
    assert!(
        !deactivate(&["--kid", "key-a", "--delete"]).status.success(),
        "should require confirmation"
    );
    assert!(load(&path) == overlap, "should preserve state on refusal");
    assert!(
        deactivate(&["--kid", "key-a"]).status.success(),
        "should retire"
    );
    assert_eq!(
        load(&path)["keys"][0]["active"],
        false,
        "should retain inactive key"
    );
    assert!(
        deactivate(&["--kid", "key-a", "--delete", "--yes"])
            .status
            .success(),
        "should delete"
    );
    assert_eq!(
        load(&path)["keys"]
            .as_array()
            .expect("should contain entries")
            .len(),
        1,
        "should remove old key"
    );
}

#[test]
fn missing_publisher_reports_launch_error_after_saving() {
    let dir = private_dir();
    let path = dir.path().join("ring");
    let result = keys(&path, "rotate")
        .args(["--init", "--kid", "key-a", "--publish-with"])
        .arg(dir.path().join("absent"))
        .output()
        .expect("should run ts");
    let error = String::from_utf8_lossy(&result.stderr);
    assert!(
        !result.status.success()
            && error.contains("cannot start publisher")
            && error.contains("republish"),
        "should explain launch failure and recovery"
    );
    assert_eq!(
        load(&path)["current"],
        "key-a",
        "should retain the staged key"
    );
}

#[cfg(unix)]
#[test]
fn publisher_receives_saved_bytes_and_cannot_echo_secrets() {
    let dir = private_dir();
    let path = dir.path().join("ring");
    let program = dir.path().join("publish with spaces");
    fs::write(
        &program,
        "#!/bin/sh\numask 077\ntee received | tee /dev/stderr\nexit 1\n",
    )
    .expect("should write publisher");
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700))
        .expect("should permit execution");
    let result = keys(&path, "rotate")
        .current_dir(dir.path())
        .args(["--init", "--publish-with"])
        .arg(&program)
        .output()
        .expect("should run ts");
    assert!(!result.status.success(), "should report publisher failure");
    assert!(
        String::from_utf8_lossy(&result.stderr).contains("republish")
            && String::from_utf8_lossy(&result.stderr).contains("publisher exited"),
        "should explain recovery"
    );
    assert!(
        fs::read(&path).expect("should save first")
            == fs::read(dir.path().join("received")).expect("should receive bytes"),
        "should publish saved secret"
    );
    let secret = load(&path);
    let seed = secret["keys"][0]["seed"]
        .as_str()
        .expect("should have seed");
    for stream in [result.stdout, result.stderr] {
        assert!(
            !String::from_utf8_lossy(&stream).contains(seed),
            "should suppress publisher output"
        );
    }
    let success = keys(&path, "rotate")
        .args(["--publish-with", "cat"])
        .output()
        .expect("should run ts");
    assert!(
        success.status.success(),
        "should accept successful publisher"
    );
    assert!(
        !String::from_utf8_lossy(&success.stdout).contains(seed),
        "should suppress successful publisher output"
    );
}

#[cfg(unix)]
#[test]
fn refuses_insecure_invalid_and_locked_state() {
    let dir = private_dir();
    let path = dir.path().join("ring");
    let rotate = || keys(&path, "rotate").output().expect("should run ts");
    assert!(
        keys(&path, "rotate")
            .arg("--init")
            .output()
            .expect("should run ts")
            .status
            .success(),
        "should initialize"
    );
    let saved = fs::read(&path).expect("should read keyring");
    assert_eq!(
        fs::metadata(&path)
            .expect("should stat")
            .permissions()
            .mode()
            & 0o077,
        0,
        "should be private"
    );
    let link = dir.path().join("link");
    symlink(&path, &link).expect("should link");
    assert!(
        !keys(&link, "rotate")
            .output()
            .expect("should run ts")
            .status
            .success(),
        "should reject symlinks"
    );
    let lock = fs::File::open(dir.path().join("ring.lock")).expect("should keep lock");
    lock.try_lock().expect("should acquire lock");
    assert!(
        !rotate().status.success(),
        "should refuse concurrent writer"
    );
    drop(lock);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("should change mode");
    assert!(!rotate().status.success(), "should reject exposed keyring");
    assert!(
        saved == fs::read(&path).expect("should read"),
        "should preserve saved keyring"
    );
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("should restore mode");
    fs::write(&path, "sensitive-input").expect("should corrupt");
    let result = rotate();
    assert!(!result.status.success(), "should reject malformed input");
    assert!(
        !String::from_utf8_lossy(&result.stderr).contains("sensitive-input"),
        "should redact parser errors"
    );
    assert_eq!(
        fs::read(&path).expect("should read"),
        b"sensitive-input",
        "should preserve invalid file"
    );
}
