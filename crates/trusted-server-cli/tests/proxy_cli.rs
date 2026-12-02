//! Public command availability regression.
#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::ffi::OsStr;
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
#[cfg(target_os = "linux")]
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, mpsc};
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

/// A running `ts dev proxy` whose combined output is collected as it arrives.
///
/// A browser the proxy launches inherits its output pipes and can outlive it,
/// so readers are never joined unconditionally.
struct ProxyProcess {
    child: Child,
    output: Arc<Mutex<String>>,
    readers_done: mpsc::Receiver<()>,
}

impl ProxyProcess {
    /// Starts `ts dev proxy` with `args`, an isolated CA directory, an ephemeral
    /// listen port and an optional `PATH`.
    fn start(args: &[&str], ca_dir: &Path, path_env: Option<&OsStr>) -> Self {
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
        let output = Arc::new(Mutex::new(String::new()));
        let (done, readers_done) = mpsc::channel();
        let streams: [Box<dyn std::io::Read + Send>; 2] = [
            Box::new(child.stdout.take().expect("should pipe stdout")),
            Box::new(child.stderr.take().expect("should pipe stderr")),
        ];
        for mut stream in streams {
            let output = Arc::clone(&output);
            let done = done.clone();
            std::thread::spawn(move || {
                let mut buffer = [0_u8; 4096];
                while let Ok(read) = stream.read(&mut buffer) {
                    if read == 0 {
                        break;
                    }
                    output
                        .lock()
                        .expect("should lock proxy output")
                        .push_str(&String::from_utf8_lossy(&buffer[..read]));
                }
                let _ = done.send(());
            });
        }
        Self {
            child,
            output,
            readers_done,
        }
    }

    fn output(&self) -> String {
        self.output
            .lock()
            .expect("should lock proxy output")
            .clone()
    }

    /// Waits until the output contains `text`, or the proxy exits, or `timeout`.
    fn wait_for_output(&mut self, text: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.output().contains(text) {
                return true;
            }
            if self.has_exited() {
                // Let the readers drain what the proxy wrote before exiting.
                std::thread::sleep(Duration::from_millis(200));
                return self.output().contains(text);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    fn has_exited(&mut self) -> bool {
        self.child
            .try_wait()
            .expect("should inspect the proxy")
            .is_some()
    }

    /// Waits up to `timeout` for the proxy to exit on its own.
    fn wait_for_exit(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().expect("should inspect the proxy") {
                return Some(status);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    }

    /// Sends SIGINT, as Ctrl-C would.
    fn interrupt(&self) {
        let status = Command::new("kill")
            .args(["-INT", &self.child.id().to_string()])
            .status()
            .expect("should run kill");
        assert!(status.success(), "should deliver SIGINT to the proxy");
    }

    /// Stops the proxy if it is still running and returns everything it printed.
    fn finish(mut self) -> String {
        let _ = self.child.kill();
        let _ = self.child.wait();
        for _ in 0..2 {
            let _ = self.readers_done.recv_timeout(Duration::from_secs(2));
        }
        self.output()
    }
}

/// Runs `ts dev proxy` with `args` and an isolated CA directory, waiting up to
/// `timeout` for it to exit. Returns the exit status (`None` if it was still
/// running and got killed) and the combined output.
fn run_proxy(
    args: &[&str],
    ca_dir: &Path,
    path_env: Option<&OsStr>,
    timeout: Duration,
) -> (Option<ExitStatus>, String) {
    let mut proxy = ProxyProcess::start(args, ca_dir, path_env);
    let status = proxy.wait_for_exit(timeout);
    (status, proxy.finish())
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
        Some(empty_path.path().as_os_str()),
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
        Some(empty_path.path().as_os_str()),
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

/// A fake `google-chrome` shell script, first on `PATH`, that records its pid.
#[cfg(target_os = "linux")]
struct FakeChrome {
    dir: tempfile::TempDir,
}

#[cfg(target_os = "linux")]
impl FakeChrome {
    /// Writes a launcher that stores its pid in `pid` and then runs `body`.
    /// `$user_data_dir` and `$debug_port` hold the values from its arguments.
    fn new(body: &str) -> Self {
        let dir = tempfile::tempdir().expect("should create a launcher directory");
        let script = dir.path().join("google-chrome");
        let pid_file = dir.path().join("pid");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n\
                 echo $$ > '{}'\n\
                 for arg in \"$@\"; do\n\
                   case \"$arg\" in\n\
                     --user-data-dir=*) user_data_dir=\"${{arg#*=}}\" ;;\n\
                     --remote-debugging-port=*) debug_port=\"${{arg#*=}}\" ;;\n\
                   esac\n\
                 done\n\
                 {body}\n",
                pid_file.display()
            ),
        )
        .expect("should write the fake launcher");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("should make the fake launcher executable");
        Self { dir }
    }

    fn path_env(&self) -> std::ffi::OsString {
        format!("{}:/usr/bin:/bin", self.dir.path().display()).into()
    }

    fn pid(&self) -> Option<u32> {
        std::fs::read_to_string(self.dir.path().join("pid"))
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    fn is_running(&self) -> bool {
        self.pid()
            .is_some_and(|pid| Path::new(&format!("/proc/{pid}")).exists())
    }
}

#[cfg(target_os = "linux")]
impl Drop for FakeChrome {
    fn drop(&mut self) {
        if let Some(pid) = self.pid() {
            let _ = Command::new("kill")
                .args(["-KILL", &pid.to_string()])
                .stderr(Stdio::null())
                .status();
        }
    }
}

/// A loopback port that was free a moment ago.
#[cfg(target_os = "linux")]
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("should bind a free port")
        .local_addr()
        .expect("should read the port")
        .port()
}

#[test]
#[cfg(target_os = "linux")]
fn fixed_debug_port_reports_the_endpoint_chrome_announces() {
    // Chrome announces fixed ports on stderr but writes no DevToolsActivePort.
    let chrome = FakeChrome::new(
        "echo \"DevTools listening on ws://127.0.0.1:${debug_port}/devtools/browser/fake\" >&2\n\
         exec sleep 30",
    );
    let ca_dir = tempfile::tempdir().expect("should create an isolated CA directory");
    // A kept directory owned by the test: killing the proxy would leak a
    // temporary profile (#1725).
    let profile = tempfile::tempdir().expect("should create a profile directory");
    let port = free_port().to_string();
    let path_env = chrome.path_env();
    let mut proxy = ProxyProcess::start(
        &[
            "--map",
            "www.example.com=127.0.0.1:9",
            "--launch",
            "chrome",
            "--chrome-user-data-dir",
            profile.path().to_str().expect("should encode path"),
            "--chrome-debug-port",
            &port,
        ],
        ca_dir.path(),
        Some(&path_env),
    );
    let expected = format!(
        "Chrome DevTools listening on http://127.0.0.1:{port} \
         (ws://127.0.0.1:{port}/devtools/browser/fake)"
    );
    let ready = proxy.wait_for_output(&expected, Duration::from_secs(20));
    let still_running = !proxy.has_exited();
    let output = proxy.finish();
    assert!(ready, "should report the fixed-port endpoint: {output}");
    assert!(still_running, "should keep running once ready: {output}");
    assert!(
        output.contains(&format!(
            "DevTools listening on ws://127.0.0.1:{port}/devtools/browser/fake"
        )),
        "should still show Chrome's own stderr: {output}"
    );
}

#[test]
#[cfg(target_os = "linux")]
fn profile_only_launch_fails_when_chrome_exits_before_taking_the_profile() {
    let chrome = FakeChrome::new("exit 3");
    let ca_dir = tempfile::tempdir().expect("should create an isolated CA directory");
    let profile = tempfile::tempdir().expect("should create a profile directory");
    let path_env = chrome.path_env();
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
        Some(&path_env),
        Duration::from_secs(20),
    );
    let status = status.unwrap_or_else(|| panic!("proxy should exit, got: {output}"));
    assert!(!status.success(), "should exit non-zero: {output}");
    assert!(
        output.contains("Chrome exited (exit status: 3) before taking its user data directory"),
        "should report the early exit: {output}"
    );
}

#[test]
#[cfg(target_os = "linux")]
fn profile_only_launch_is_ready_once_chrome_holds_the_profile_lock() {
    let chrome = FakeChrome::new(
        "ln -s \"$(uname -n)-$$\" \"$user_data_dir/SingletonLock\"\n\
         exec sleep 30",
    );
    let ca_dir = tempfile::tempdir().expect("should create an isolated CA directory");
    let profile = tempfile::tempdir().expect("should create a profile directory");
    let path_env = chrome.path_env();
    let mut proxy = ProxyProcess::start(
        &[
            "--map",
            "www.example.com=127.0.0.1:9",
            "--launch",
            "chrome",
            "--chrome-user-data-dir",
            profile.path().to_str().expect("should encode path"),
        ],
        ca_dir.path(),
        Some(&path_env),
    );
    let expected = format!(
        "Chrome user data dir: {} (kept)",
        profile
            .path()
            .canonicalize()
            .expect("should resolve the profile")
            .display()
    );
    let ready = proxy.wait_for_output(&expected, Duration::from_secs(20));
    let still_running = !proxy.has_exited();
    let output = proxy.finish();
    assert!(
        ready,
        "should report the kept profile once locked: {output}"
    );
    assert!(still_running, "should keep running once ready: {output}");
}

#[test]
#[cfg(target_os = "linux")]
fn interrupt_during_the_chrome_wait_exits_cleanly_and_stops_that_chrome() {
    // Never announces an endpoint, so the proxy is still waiting when interrupted.
    let chrome = FakeChrome::new("exec sleep 30");
    let ca_dir = tempfile::tempdir().expect("should create an isolated CA directory");
    let path_env = chrome.path_env();
    let mut proxy = ProxyProcess::start(
        &[
            "--map",
            "www.example.com=127.0.0.1:9",
            "--launch",
            "chrome",
            "--chrome-debug-port",
            "0",
        ],
        ca_dir.path(),
        Some(&path_env),
    );
    assert!(
        proxy.wait_for_output("ts dev proxy listening on", Duration::from_secs(20)),
        "should start listening: {}",
        proxy.output()
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !chrome.is_running() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(chrome.is_running(), "should have launched the fake Chrome");
    proxy.interrupt();
    let status = proxy.wait_for_exit(Duration::from_secs(10));
    let output = proxy.finish();
    let status = status.unwrap_or_else(|| panic!("proxy should exit on Ctrl-C, got: {output}"));
    assert!(
        status.success(),
        "should exit cleanly on Ctrl-C: {status:?} {output}"
    );
    assert!(
        !chrome.is_running(),
        "should stop the Chrome it was still waiting on"
    );
}
