//! Public command availability regression.
#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[test]
#[cfg(target_os = "linux")]
fn linux_dev_proxy_help_is_available() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_ts"))
        .args(["dev", "proxy", "--help"])
        .output()
        .expect("should run ts");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let help = String::from_utf8_lossy(&output.stdout);
    for option in ["--map", "--chrome-user-data-dir", "--chrome-debug-port"] {
        assert!(help.contains(option), "help should list {option}");
    }
}

/// Runs `ts dev proxy` with `args` and an isolated CA directory, waiting up to
/// `timeout` for it to exit. Returns the exit status (`None` if it was still
/// running and got killed) and the combined output.
fn run_proxy(
    args: &[&str],
    ca_dir: &std::path::Path,
    path_env: Option<&std::path::Path>,
    timeout: Duration,
) -> (Option<std::process::ExitStatus>, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ts"));
    command
        .args(["dev", "proxy", "--listen", "127.0.0.1:0", "--ca-dir"])
        .arg(ca_dir)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(path) = path_env {
        command.env("PATH", path);
    }
    let mut child = command.spawn().expect("should run the proxy command");
    let deadline = Instant::now() + timeout;
    let mut status = None;
    while Instant::now() < deadline {
        if let Some(exited) = child.try_wait().expect("should inspect the proxy") {
            status = Some(exited);
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if status.is_none() {
        let _ = child.kill();
    }
    let output = child
        .wait_with_output()
        .expect("should reap the proxy process");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (status, text)
}

#[test]
#[cfg(target_os = "linux")]
fn explicit_chrome_options_make_a_missing_launcher_fatal() {
    let ca_dir = tempfile::tempdir().expect("should create an isolated CA directory");
    let empty_path = tempfile::tempdir().expect("should create an empty PATH");
    let (status, output) = run_proxy(
        &[
            "--map",
            "www.example.com=127.0.0.1:9",
            "--launch",
            "chrome",
            "--chrome-debug-port",
            "0",
        ],
        ca_dir.path(),
        Some(empty_path.path()),
        Duration::from_secs(20),
    );
    let status = status.unwrap_or_else(|| panic!("proxy should exit, got: {output}"));
    assert!(!status.success(), "should exit non-zero: {output}");
    assert!(
        output.contains("no native Chrome launcher found"),
        "should explain the failure: {output}"
    );
}

#[test]
#[cfg(target_os = "linux")]
fn plain_chrome_launch_keeps_warning_and_running_without_a_launcher() {
    let ca_dir = tempfile::tempdir().expect("should create an isolated CA directory");
    let empty_path = tempfile::tempdir().expect("should create an empty PATH");
    let (status, output) = run_proxy(
        &["--map", "www.example.com=127.0.0.1:9", "--launch", "chrome"],
        ca_dir.path(),
        Some(empty_path.path()),
        Duration::from_secs(3),
    );
    assert!(
        status.is_none(),
        "proxy should keep running after the warning: {output}"
    );
    assert!(
        output.contains("Chrome: no native launcher found"),
        "should print the existing warning: {output}"
    );
}

#[test]
fn chrome_preflight_fails_before_the_ca_is_created() {
    let ca_dir = tempfile::tempdir().expect("should create an isolated CA directory");
    let profile = tempfile::NamedTempFile::new().expect("should create a file");
    let (status, output) = run_proxy(
        &[
            "--map",
            "www.example.com=127.0.0.1:9",
            "--launch",
            "chrome",
            "--chrome-user-data-dir",
            profile.path().to_str().expect("should encode path"),
        ],
        ca_dir.path(),
        None,
        Duration::from_secs(20),
    );
    let status = status.unwrap_or_else(|| panic!("proxy should exit, got: {output}"));
    assert!(!status.success(), "should exit non-zero: {output}");
    assert!(
        output.contains("exists and is not a directory"),
        "should explain the failure: {output}"
    );
    assert_eq!(
        std::fs::read_dir(ca_dir.path())
            .expect("should list the CA directory")
            .count(),
        0,
        "preflight should run before the CA is generated"
    );
}

#[test]
fn dev_proxy_binary_starts_with_unified_tls_features() {
    // Run a fresh process: a provider installed by another test must not hide
    // missing initialization in the operator command.
    let directory = tempfile::tempdir().expect("should create an isolated CA directory");
    let reserved = TcpListener::bind("127.0.0.1:0").expect("should reserve a proxy address");
    let address = reserved
        .local_addr()
        .expect("should read the proxy address");
    drop(reserved);
    let mut child = Command::new(env!("CARGO_BIN_EXE_ts"))
        .args([
            "dev",
            "proxy",
            "--map",
            "www.example.com=127.0.0.1:9",
            "--listen",
            &address.to_string(),
            "--ca-dir",
        ])
        .arg(directory.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("should run the standalone proxy command");
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut listening = false;
    while Instant::now() < deadline {
        if child
            .try_wait()
            .expect("should inspect proxy startup")
            .is_some()
        {
            break;
        }
        if let Ok(mut stream) = TcpStream::connect_timeout(&address, Duration::from_millis(100)) {
            stream
                .set_read_timeout(Some(Duration::from_secs(1)))
                .expect("should bound the readiness response");
            if stream
                .write_all(
                    b"GET /proxy.pac HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                )
                .is_ok()
            {
                let mut response = String::new();
                if stream.read_to_string(&mut response).is_ok()
                    && response.starts_with("HTTP/1.1 200 ")
                    && response.contains("FindProxyForURL")
                {
                    listening = true;
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let output = child
        .wait_with_output()
        .expect("should reap the proxy process");
    assert!(
        listening,
        "should initialize TLS and listen with unified dependencies: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
