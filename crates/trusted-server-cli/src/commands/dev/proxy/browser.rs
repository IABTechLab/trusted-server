//! Browser launch/config and PAC generation (spec §9).

use std::ffi::OsString;
use std::io::{self, BufRead as _, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

#[cfg(target_os = "macos")]
use core_foundation::base::TCFType as _;
#[cfg(target_os = "macos")]
use core_foundation::propertylist::CFPropertyList;
#[cfg(target_os = "macos")]
use core_foundation::string::CFString;
#[cfg(target_os = "macos")]
use core_foundation_sys::preferences::{CFPreferencesAppValueIsForced, CFPreferencesCopyAppValue};
use error_stack::Report;

use super::config::{self, Browser, ChromeDebugPort, ChromeLaunchOptions, ResolvedConfig};
use super::rewrite::RuleTable;
use super::{ProxyError, ProxyState};
use crate::output;

/// Name of the file persisted under `ca_dir` that records the Safari proxy
/// state that was active before this tool set its own PAC URL.
///
/// Format: three lines, `<service>\n<prior_pac_url>\n<prior_enabled>`, where
/// `<prior_pac_url>` is empty when auto-proxy had no URL and `<prior_enabled>`
/// is `on` or `off`. A missing third line is tolerated when reading (treated as
/// `on` if a URL is present, else `off`) for forward-compatibility with the
/// earlier two-line format.
#[cfg(any(target_os = "macos", test))]
pub(super) const SAFARI_RESTORE_FILE: &str = "safari-proxy-restore";

/// Generates a PAC script that proxies only `https://` requests for matched FROM hosts.
///
/// All other requests fall through to `DIRECT`.
#[must_use]
pub fn generate_pac(rules: &RuleTable, listen: SocketAddr) -> String {
    let proxy = proxy_connect_addr(listen);
    let mut checks = String::new();
    for rule in &rules.0 {
        checks.push_str(&format!(
            "  if (url.substring(0,6) == \"https:\" && host == \"{}\") return \"PROXY {proxy}\";\n",
            rule.from
        ));
    }
    format!("function FindProxyForURL(url, host) {{\n{checks}  return \"DIRECT\";\n}}\n")
}

/// The `host:port` a browser on this machine should connect to for the proxy.
///
/// A wildcard bind (`0.0.0.0` / `::`) is normalized to loopback — the proxy is
/// always local — while any explicit bind IP is used verbatim. `SocketAddr`'s
/// `Display` brackets IPv6 (e.g. `[::1]:18080`). Use this everywhere a browser is
/// pointed at the proxy so a non-default `--listen` is honored, not hard-coded.
fn proxy_connect_addr(listen: SocketAddr) -> String {
    SocketAddr::new(proxy_connect_ip(listen), listen.port()).to_string()
}

/// The bare host (no port) a browser should connect to — for configs like
/// Firefox prefs that take host and port separately.
fn proxy_connect_host(listen: SocketAddr) -> String {
    proxy_connect_ip(listen).to_string()
}

/// Normalizes a wildcard bind to loopback; passes any explicit IP through.
fn proxy_connect_ip(listen: SocketAddr) -> IpAddr {
    match listen.ip() {
        IpAddr::V4(v4) if v4.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(v6) if v6.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        other => other,
    }
}

/// A per-launch navigation proves that Chrome got beyond taking its early
/// singleton lock, without enabling a debugging interface. The URL contains
/// no publisher information, even if a competing Chrome receives it.
pub(super) struct ChromeStartupPage {
    target: String,
    loaded: AtomicBool,
}

impl ChromeStartupPage {
    pub(super) fn for_options(options: &ChromeLaunchOptions) -> Option<Self> {
        (options.user_data_dir.is_some() && options.debug_port.is_none()).then(|| Self {
            target: format!("/{}", uuid::Uuid::new_v4()),
            loaded: AtomicBool::new(false),
        })
    }

    pub(super) fn target(&self) -> &str {
        &self.target
    }

    pub(super) fn mark_loaded(&self) {
        self.loaded.store(true, Ordering::Relaxed);
    }
}

/// Launches and configures each requested browser against the proxy (spec §9).
///
/// A browser that cannot be launched or configured logs manual steps and is
/// skipped, except Chrome with `--chrome-user-data-dir` or
/// `--chrome-debug-port`, whose failures are errors. Setting `cancel` stops a
/// Chrome launch that is still waiting for the browser to become ready.
///
/// # Errors
///
/// Returns [`ProxyError::Browser`] when Chrome was requested with explicit
/// options and could not be launched with them, or the launch was cancelled.
pub fn launch(
    state: &ProxyState,
    cancel: &AtomicBool,
) -> core::result::Result<(), error_stack::Report<ProxyError>> {
    let cfg = &state.config;
    for browser in &cfg.launch {
        if cancel.load(Ordering::SeqCst) {
            return Err(browser_error("browser launch cancelled".to_string()));
        }
        match browser {
            Browser::Chrome => launch_chrome(state, cancel)?,
            Browser::Firefox => launch_firefox(cfg),
            #[cfg(target_os = "macos")]
            Browser::Safari => launch_safari(cfg),
        }
    }
    Ok(())
}

/// Restores the macOS Safari system auto-proxy to its state before the last
/// `launch_safari` call, if a pending restore file exists under `ca_dir`.
///
/// Called both at startup (to recover from a previously hard-killed run, with
/// `interactive = false` so it never blocks an unrelated launch on a password
/// prompt) and on clean Ctrl-C exit (with `interactive = true` so the restore
/// can prompt for the password the cached sudo credential may have outlived).
///
/// On non-macOS systems or when no restore file is present, this is a no-op.
/// The restore file is **kept** when the restore commands fail so a later run
/// (or the manual command printed via [`crate::output::warn`]) can still fix the
/// system proxy; it is deleted only after a successful restore or when the file
/// is malformed (so a bad file cannot loop forever). Never panics.
pub fn restore_system_proxy_if_pending(ca_dir: &Path, interactive: bool) {
    #[cfg(target_os = "macos")]
    {
        let restore_path = ca_dir.join(SAFARI_RESTORE_FILE);
        if !restore_path.exists() {
            return;
        }

        let contents = match std::fs::read_to_string(&restore_path) {
            Ok(s) => s,
            Err(err) => {
                output::warn(&format!(
                    "Safari: could not read proxy restore file: {err}; \
                     restore the auto-proxy URL in System Settings → Network manually"
                ));
                // Unreadable file: remove it so we don't retry forever.
                let _ = std::fs::remove_file(&restore_path);
                return;
            }
        };

        let mut lines = contents.lines();
        let service = lines.next().unwrap_or("").trim().to_string();
        let prior_url = lines.next().unwrap_or("").trim().to_string();
        // Tolerate a missing third line (older two-line format): a saved URL
        // implies it was enabled; no URL implies auto-proxy was off.
        let prior_enabled = match lines.next() {
            Some(line) => line.trim().eq_ignore_ascii_case("on"),
            None => !prior_url.is_empty(),
        };

        if service.is_empty() {
            output::warn(
                "Safari: proxy restore file has no service name; \
                 restore the auto-proxy URL in System Settings → Network manually",
            );
            // Malformed file: remove it so a bad file cannot loop forever.
            let _ = std::fs::remove_file(&restore_path);
            return;
        }

        let prior_url = (!prior_url.is_empty()).then_some(prior_url.as_str());
        if restore_auto_proxy(&service, prior_url, prior_enabled, interactive) {
            // Only drop the file once the system proxy is actually restored.
            let _ = std::fs::remove_file(&restore_path);
        } else {
            // Keep the file; print the exact manual recovery steps.
            let manual = manual_restore_command(&service, prior_url, prior_enabled);
            output::warn(&format!(
                "Safari: could not auto-restore the system proxy for '{service}' (needs admin). \
                 Run: {manual} \
                 (or in System Settings → Network → {service} → Details → Proxies → \
                 Automatic Proxy Configuration)"
            ));
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        // Non-macOS: nothing to restore (Safari/networksetup don't exist).
        let _ = (ca_dir, interactive);
    }
}

/// Creates a secure, unique temp directory for a throwaway browser profile.
///
/// Uses `tempfile` (random name, `0700`, created with `O_EXCL`) rather than a
/// predictable, timestamp-named path with `create_dir_all` — which succeeds if
/// the directory already exists and lets a local racer supply an
/// attacker-controlled profile. Returns `None` and prints a warning with `label`
/// on failure. The caller keeps the returned [`tempfile::TempDir`] alive until
/// the browser exits; dropping it removes the profile.
fn make_temp_dir(label: &str) -> Option<tempfile::TempDir> {
    match try_make_temp_dir(label) {
        Ok(dir) => Some(dir),
        Err(err) => {
            output::warn(&format!("{label}: could not create temp dir: {err}"));
            None
        }
    }
}

/// [`make_temp_dir`] without the warning, for callers that report the error.
fn try_make_temp_dir(label: &str) -> std::io::Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .prefix(&format!("ts-dev-proxy-{label}-"))
        .tempdir()
}

/// Launches Chrome configured for HTTPS-only proxying.
///
/// Uses `--proxy-server="https=<addr>"` so only HTTPS traffic goes through the
/// proxy; HTTP and other schemes bypass it (spec §9). The profile is a
/// temporary directory unless `--chrome-user-data-dir` names a kept one.
///
/// Without explicit Chrome options a failure prints manual steps and returns
/// `Ok(())`. With `--chrome-user-data-dir` or `--chrome-debug-port` the caller
/// depends on this exact browser, so every failure is an error, and the launch
/// waits until the spawned Chrome is ready. Setting `cancel` stops that wait and
/// kills the Chrome it was waiting on.
fn launch_chrome(state: &ProxyState, cancel: &AtomicBool) -> Result<(), Report<ProxyError>> {
    let cfg = &state.config;
    let strict = cfg.chrome.is_strict();
    let fail = |fatal: String, warnings: &[String]| {
        if strict {
            return Err(browser_error(fatal));
        }
        for warning in warnings {
            output::warn(warning);
        }
        Ok(())
    };
    let addr = proxy_connect_addr(cfg.listen);
    let proxy_arg = format!("https={addr}");

    // The kept directory, or a temporary one that is removed after Chrome exits.
    let (profile, tmpdir) = match &cfg.chrome.user_data_dir {
        Some(dir) => (dir.clone(), None),
        None => match try_make_temp_dir("chrome") {
            Ok(dir) => (dir.path().to_path_buf(), Some(dir)),
            Err(err) => {
                return fail(
                    format!("could not create a temporary Chrome profile: {err}"),
                    &[
                        format!("chrome: could not create temp dir: {err}"),
                        format!(
                            "Chrome: launch Chrome manually with --proxy-server=\"https={addr}\""
                        ),
                    ],
                );
            }
        },
    };

    let Some(mut cmd) = chrome_command() else {
        let tried = chrome_launchers_tried();
        return fail(
            format!("no native Chrome launcher found; tried {tried}"),
            &[format!(
                "Chrome: no native launcher found; tried {tried}. Snap/Flatpak automation is unsupported."
            )],
        );
    };
    let first_host = cfg.rules.0.first().map(|rule| rule.from.as_str());
    let kept = cfg.chrome.user_data_dir.is_some();
    // A concurrent Chrome can claim a kept directory after the lock check.
    // Do not put the mapped URL in a command line Chrome could forward to it.
    configure_chrome(
        &mut cmd,
        &profile,
        &proxy_arg,
        cfg.chrome.debug_port,
        first_host.filter(|_| !kept),
    );
    if let Some(page) = &state.chrome_startup {
        cmd.arg(format!("http://{addr}{}", page.target()));
    } else if cfg.chrome.debug_port.is_some() {
        cmd.stderr(Stdio::piped());
    }

    if strict {
        check_chrome_profile_policy()?;
    }
    let stale_lock = if kept {
        if profile.canonicalize().ok().as_ref() != Some(&profile) {
            return Err(browser_error(format!(
                "Chrome user data directory changed before launch: {}",
                profile.display()
            )));
        }
        check_profile_lock(&profile, &this_hostname(), may_own_chrome_lock)?
    } else {
        None
    };
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            // `tmpdir` drops on return, removing the profile.
            return fail(
                format!("could not launch Chrome: {err}"),
                &[format!(
                    "Chrome: could not launch: {err}; \
                     start Chrome manually with --proxy-server=\"https={addr}\""
                )],
            );
        }
    };

    if strict {
        match wait_until_chrome_ready(&profile, stale_lock.as_ref(), state, &mut child, cancel) {
            Ok(endpoint) => {
                if kept {
                    output::info(&format!(
                        "Chrome user data dir: {} (kept)",
                        profile.display()
                    ));
                    if let Some(host) = first_host {
                        output::info(&format!(
                            "Open https://{host} in the launched Chrome window"
                        ));
                    }
                }
                if let Some(endpoint) = endpoint {
                    output::info(&format!(
                        "Chrome DevTools listening on {} ({})",
                        endpoint.http_url(),
                        endpoint.ws_url()
                    ));
                }
            }
            Err(message) => {
                // The proxy is about to exit; do not leave a Chrome pointed at it.
                let _ = child.kill();
                let _ = child.wait();
                // `tmpdir` drops on return, removing the profile.
                return Err(browser_error(message));
            }
        }
    }

    // Reap the browser in the background. With a temporary profile, dropping
    // the TempDir after exit removes it; a kept directory is never touched.
    std::thread::spawn(move || {
        let _ = child.wait();
        drop(tmpdir);
    });
    Ok(())
}

/// Waits until the Chrome this proxy spawned is ready, and returns its debugging
/// endpoint when a debug port was requested.
///
/// Readiness requires the spawned PID to own the expected profile, even for a
/// temporary directory. Also require either the startup navigation or that
/// child's own debugging announcement, for fixed and automatic ports alike.
fn wait_until_chrome_ready(
    profile: &Path,
    stale_lock: Option<&std::fs::Metadata>,
    state: &ProxyState,
    child: &mut Child,
    cancel: &AtomicBool,
) -> Result<Option<DevToolsEndpoint>, String> {
    let requested_port = state.config.chrome.debug_port;
    let endpoints = child
        .stderr
        .take()
        .map(|stderr| forward_chrome_stderr(stderr, io::stderr()));
    let lock = profile.join(SINGLETON_LOCK);
    let this_host = this_hostname();
    let child_pid =
        i32::try_from(child.id()).map_err(|err| format!("invalid Chrome pid: {err}"))?;
    let waiting_for = if requested_port.is_some() {
        "taking its user data directory and reporting a DevTools endpoint"
    } else {
        "taking its user data directory and loading the startup page"
    };

    let started = std::time::Instant::now();
    let outcome = wait_for_ready(
        || {
            if !lock_names(&lock, &this_host, child_pid, stale_lock) {
                return None;
            }
            match requested_port {
                None => state
                    .chrome_startup
                    .as_ref()?
                    .loaded
                    .load(Ordering::Relaxed)
                    .then_some(None),
                Some(port) => endpoints
                    .as_ref()?
                    .try_iter()
                    .find(|endpoint| match port {
                        ChromeDebugPort::Auto => true,
                        ChromeDebugPort::Fixed(port) => endpoint.port == port.get(),
                    })
                    .map(Some),
            }
        },
        || match child.try_wait() {
            Ok(None) => None,
            Ok(Some(status)) => Some(status.to_string()),
            Err(err) => Some(format!("status unavailable: {err}")),
        },
        || cancel.load(Ordering::SeqCst),
        || started.elapsed(),
        std::thread::sleep,
        CHROME_READY_TIMEOUT,
        CHROME_READY_POLL,
    );
    match outcome {
        ReadyWait::Ready(endpoint) => Ok(endpoint),
        ReadyWait::Exited(status) => Err(format!(
            "Chrome exited ({status}) before {waiting_for}; see Chrome's output above"
        )),
        ReadyWait::TimedOut => Err(format!(
            "Chrome did not finish {waiting_for} within {} s",
            CHROME_READY_TIMEOUT.as_secs()
        )),
        ReadyWait::Cancelled => Err("Chrome launch cancelled".to_string()),
    }
}

/// A stale lock can already name the PID the OS assigns to our child.
/// Require Chrome to replace it, even if the symlink target is identical.
fn lock_names(lock: &Path, host: &str, pid: i32, stale: Option<&std::fs::Metadata>) -> bool {
    let identity = |m: &std::fs::Metadata| (m.dev(), m.ino(), m.ctime(), m.ctime_nsec());
    read_profile_lock(lock)
        .is_ok_and(|owner| owner.is_some_and(|owner| owner.host == host && owner.pid == pid))
        && stale.is_none_or(|old| {
            std::fs::symlink_metadata(lock).is_ok_and(|current| identity(&current) != identity(old))
        })
}

/// Reads Chrome's `DevTools` announcement without waiting for the log sink.
/// Other diagnostics are forwarded in order, dropping lines if the queue fills.
/// Only the validated endpoint is published by the caller.
fn forward_chrome_stderr(
    input: impl Read + Send + 'static,
    mut output: impl Write + Send + 'static,
) -> mpsc::Receiver<DevToolsEndpoint> {
    let (sender, receiver) = mpsc::channel();
    let (logs, diagnostics) = mpsc::sync_channel::<Vec<u8>>(64);
    std::thread::spawn(move || {
        for line in diagnostics {
            if output
                .write_all(&line)
                .and_then(|()| output.flush())
                .is_err()
            {
                break;
            }
        }
    });
    std::thread::spawn(move || {
        let mut reader = BufReader::new(input);
        let mut line = Vec::new();
        loop {
            line.clear();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let text = String::from_utf8_lossy(&line);
            if let Some(endpoint) = parse_devtools_listening_line(&text) {
                let _ = sender.send(endpoint);
            } else if !text.contains(DEVTOOLS_ANNOUNCEMENT) {
                let _ = logs.try_send(line.clone());
            }
        }
    });
    receiver
}

fn configure_chrome(
    cmd: &mut Command,
    profile: &Path,
    proxy: &str,
    debug_port: Option<ChromeDebugPort>,
    first_host: Option<&str>,
) {
    let mut user_data_dir = OsString::from("--user-data-dir=");
    user_data_dir.push(profile);
    cmd.args(["--no-first-run", "--no-default-browser-check"])
        .arg(user_data_dir)
        .arg(format!("--proxy-server={proxy}"));
    // Never add `--remote-debugging-address` or `--remote-allow-origins`:
    // Chrome's defaults keep the port on loopback and refuse WebSocket
    // connections from web pages.
    match debug_port {
        Some(ChromeDebugPort::Auto) => cmd.arg("--remote-debugging-port=0"),
        Some(ChromeDebugPort::Fixed(port)) => cmd.arg(format!("--remote-debugging-port={port}")),
        None => cmd,
    };
    if let Some(host) = first_host {
        cmd.arg(format!("https://{host}"));
    }
}

/// Chrome's profile lock, a symlink to `<hostname>-<pid>` on Linux and macOS.
const SINGLETON_LOCK: &str = "SingletonLock";

/// How long to wait for a strict Chrome launch to become ready. Matches the
/// audit's Chrome launch timeout, which cold starts on slow machines needed.
const CHROME_READY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Poll interval while waiting for a strict Chrome launch.
const CHROME_READY_POLL: std::time::Duration = std::time::Duration::from_millis(100);

/// The process recorded in a `SingletonLock` target.
#[derive(Debug, PartialEq, Eq)]
struct LockOwner {
    host: String,
    pid: i32,
}

/// Parses a `SingletonLock` target of the form `<hostname>-<pid>`.
///
/// Hostnames may contain `-`, so the pid follows the last one.
fn parse_singleton_lock(target: &str) -> Option<LockOwner> {
    let (host, pid) = target.rsplit_once('-')?;
    if host.is_empty() || pid.is_empty() || !pid.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let pid: i32 = pid.parse().ok().filter(|pid| *pid > 0)?;
    Some(LockOwner {
        host: host.to_string(),
        pid,
    })
}

/// Reads the same lock for both preflight diagnostics and readiness polling.
fn read_profile_lock(lock: &Path) -> io::Result<Option<LockOwner>> {
    let target = match std::fs::read_link(lock) {
        Ok(target) => target,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    target
        .to_str()
        .and_then(parse_singleton_lock)
        .map(Some)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid target {target:?}"),
            )
        })
}

/// Who holds a Chrome user data directory.
#[derive(Debug, PartialEq, Eq)]
enum LockState {
    /// No lock file.
    Free,
    /// The recorded process on this host is gone; Chrome clears the lock.
    Stale,
    /// A live process on this host holds the directory.
    InUseHere { pid: i32 },
    /// Chrome on another host holds the directory.
    InUseElsewhere { host: String },
}

/// Classifies a parsed lock owner using the local hostname and pid liveness.
fn lock_state(
    owner: Option<LockOwner>,
    this_host: &str,
    is_alive: impl Fn(i32) -> bool,
) -> LockState {
    match owner {
        None => LockState::Free,
        Some(owner) if owner.host != this_host => LockState::InUseElsewhere { host: owner.host },
        Some(owner) if is_alive(owner.pid) => LockState::InUseHere { pid: owner.pid },
        Some(_) => LockState::Stale,
    }
}

/// A Chrome remote debugging endpoint on loopback.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DevToolsEndpoint {
    port: u16,
    /// `/devtools/browser/<id>`.
    browser_path: String,
}

impl DevToolsEndpoint {
    fn http_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn ws_url(&self) -> String {
        format!("ws://127.0.0.1:{}{}", self.port, self.browser_path)
    }
}

const DEVTOOLS_ANNOUNCEMENT: &str = "DevTools listening on ";

/// Parses Chrome's `DevTools listening on ws://127.0.0.1:<port>/devtools/browser/<id>`
/// stderr line. Returns `None` for any other line or endpoint.
fn parse_devtools_listening_line(line: &str) -> Option<DevToolsEndpoint> {
    const BROWSER_PREFIX: &str = "/devtools/browser/";
    let (_, rest) = line.split_once(DEVTOOLS_ANNOUNCEMENT)?;
    let rest = rest.strip_prefix("ws://127.0.0.1:")?.trim_end();
    let (port, browser_path) = rest.split_at(rest.find('/')?);
    if port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let port: u16 = port.parse().ok().filter(|port| *port != 0)?;
    let id = browser_path.strip_prefix(BROWSER_PREFIX)?;
    if id.is_empty() || id.contains(char::is_whitespace) {
        return None;
    }
    Some(DevToolsEndpoint {
        port,
        browser_path: browser_path.to_string(),
    })
}

/// Result of waiting for a strict Chrome launch.
#[derive(Debug, PartialEq, Eq)]
enum ReadyWait<T> {
    Ready(T),
    /// Chrome exited first; carries its exit status.
    Exited(String),
    TimedOut,
    /// The proxy was interrupted while waiting.
    Cancelled,
}

/// Polls until `probe` succeeds, the child exits, the wait is cancelled, or
/// `timeout` elapses.
///
/// Cancellation and the child status are checked before the probe on each
/// poll, so a Chrome that handed its URL to another process and exited is
/// reported as exited.
fn wait_for_ready<T>(
    mut probe: impl FnMut() -> Option<T>,
    mut child_exit: impl FnMut() -> Option<String>,
    mut cancelled: impl FnMut() -> bool,
    mut elapsed: impl FnMut() -> std::time::Duration,
    mut sleep: impl FnMut(std::time::Duration),
    timeout: std::time::Duration,
    poll: std::time::Duration,
) -> ReadyWait<T> {
    loop {
        if cancelled() {
            return ReadyWait::Cancelled;
        }
        if let Some(status) = child_exit() {
            return ReadyWait::Exited(status);
        }
        if let Some(ready) = probe() {
            return ReadyWait::Ready(ready);
        }
        if elapsed() >= timeout {
            return ReadyWait::TimedOut;
        }
        sleep(poll);
    }
}

/// A fatal Chrome launch failure with one explanatory message.
fn browser_error(message: String) -> Report<ProxyError> {
    Report::new(ProxyError::Browser).attach(message)
}

/// Checks and prepares the explicit Chrome options before the proxy starts.
///
/// Runs before CA loading, the proxy bind and any browser launch, so a bad
/// profile or port fails without side effects elsewhere. Returns the options to
/// launch with: the user data directory becomes its checked, canonical path.
/// Does nothing unless `--chrome-user-data-dir` or `--chrome-debug-port` was
/// given.
///
/// # Errors
///
/// Returns [`ProxyError::Browser`] when the user data directory cannot be
/// created, resolves to a default Chrome directory, or is held by another
/// Chrome, or when the requested debug port is unavailable.
pub fn chrome_preflight(
    opts: &ChromeLaunchOptions,
) -> Result<ChromeLaunchOptions, Report<ProxyError>> {
    if !opts.is_strict() {
        return Ok(opts.clone());
    }
    check_chrome_profile_policy()?;
    chrome_preflight_with(
        opts,
        &this_hostname(),
        may_own_chrome_lock,
        &config::default_chrome_user_data_dirs_from_env(),
    )
}

fn chrome_preflight_with(
    opts: &ChromeLaunchOptions,
    this_host: &str,
    is_alive: impl Fn(i32) -> bool,
    default_dirs: &[PathBuf],
) -> Result<ChromeLaunchOptions, Report<ProxyError>> {
    let mut checked = opts.clone();
    if let Some(dir) = &opts.user_data_dir {
        prepare_user_data_dir(dir)?;
        // Creating missing components can resolve `..` into a directory the
        // argument check could not see, so check the real path again before
        // touching anything inside it, and launch with that path.
        let real = dir.canonicalize().map_err(|err| {
            browser_error(format!(
                "could not resolve --chrome-user-data-dir {}: {err}",
                dir.display()
            ))
        })?;
        if config::is_default_chrome_user_data_dir(&real, default_dirs) {
            return Err(browser_error(
                config::ConfigError::ChromeDefaultUserDataDir {
                    path: real.display().to_string(),
                }
                .to_string(),
            ));
        }
        check_profile_lock(&real, this_host, is_alive)?;
        checked.user_data_dir = Some(real);
    }
    if let Some(ChromeDebugPort::Fixed(port)) = opts.debug_port {
        // Chrome still opens a window when its debug port is taken and only
        // logs the bind failure, so check here for an immediate, clear error.
        // The port can still be taken between this check and Chrome's bind.
        std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port.get())).map_err(|err| {
            browser_error(format!(
                "--chrome-debug-port {port} is not available on 127.0.0.1 ({err}); \
                 choose another port or pass 0"
            ))
        })?;
    }
    Ok(checked)
}

/// Rejects macOS policy that would override `--user-data-dir` before Chrome can
/// open the managed profile or start its `DevTools` listener.
fn check_chrome_profile_policy() -> Result<(), Report<ProxyError>> {
    #[cfg(target_os = "macos")]
    let managed = chrome_user_data_dir_is_managed();
    #[cfg(target_os = "linux")]
    let managed = false;
    require_unmanaged_profile(managed)
}

fn require_unmanaged_profile(managed: bool) -> Result<(), Report<ProxyError>> {
    if managed {
        return Err(browser_error(
            "Chrome's managed UserDataDir policy overrides --user-data-dir; \
             strict Chrome launch needs a dedicated test directory"
                .to_string(),
        ));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn chrome_user_data_dir_is_managed() -> bool {
    let key = CFString::from_static_string("UserDataDir");
    let domain = CFString::from_static_string("com.google.Chrome");
    let key = key.as_concrete_TypeRef();
    let domain = domain.as_concrete_TypeRef();
    // SAFETY: Both CFString refs are valid during the calls. Copy returns an
    // owned property-list reference or null; the wrapper releases it once.
    unsafe {
        let value = CFPreferencesCopyAppValue(key, domain);
        if value.is_null() {
            return false;
        }
        let value = CFPropertyList::wrap_under_create_rule(value);
        CFPreferencesAppValueIsForced(key, domain) != 0 && value.instance_of::<CFString>()
    }
}

/// Creates a missing user data directory with mode `0700`. Leaves the mode of
/// an existing directory alone.
fn prepare_user_data_dir(dir: &Path) -> Result<(), Report<ProxyError>> {
    match std::fs::metadata(dir) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(browser_error(format!(
            "--chrome-user-data-dir {} exists and is not a directory",
            dir.display()
        ))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|err| {
                browser_error(format!(
                    "could not create --chrome-user-data-dir {}: {err}",
                    dir.display()
                ))
            }),
        Err(err) => Err(browser_error(format!(
            "could not create --chrome-user-data-dir {}: {err}",
            dir.display()
        ))),
    }
}

/// Fails when another Chrome holds the profile. A second Chrome on a held
/// profile hands its URL to the running one and ignores every flag, including
/// `--proxy-server`, so the user would get an unproxied window.
fn check_profile_lock(
    dir: &Path,
    this_host: &str,
    may_own_lock: impl Fn(i32) -> bool,
) -> Result<Option<std::fs::Metadata>, Report<ProxyError>> {
    let lock = dir.join(SINGLETON_LOCK);
    let unreadable = |err: io::Error| {
        browser_error(format!(
            "cannot read Chrome profile lock {} ({err}); if no Chrome is using this \
             directory, delete the lock file and retry",
            lock.display()
        ))
    };
    let owner = read_profile_lock(&lock).map_err(unreadable)?;
    match lock_state(owner, this_host, may_own_lock) {
        LockState::Free => Ok(None),
        LockState::Stale => std::fs::symlink_metadata(&lock)
            .map(Some)
            .map_err(unreadable),
        LockState::InUseHere { pid } => Err(browser_error(format!(
            "Chrome is already using {} (pid {pid}); close that Chrome window or choose \
             another --chrome-user-data-dir",
            dir.display()
        ))),
        LockState::InUseElsewhere { host } => Err(browser_error(format!(
            "{} is locked by Chrome on host {host}; close it there or choose another \
             --chrome-user-data-dir",
            dir.display()
        ))),
    }
}

/// This machine's hostname as Chrome records it in `SingletonLock`.
fn this_hostname() -> String {
    rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .into_owned()
}

/// A crash can leave a lock whose PID has been recycled. Like Chromium's
/// `ProcessSingleton`, check the executable, not the command line. If inspection
/// is denied, treat the profile as busy. Chrome itself removes stale locks.
fn may_own_chrome_lock(pid: i32) -> bool {
    if !process_is_alive(pid) {
        return false;
    }
    #[cfg(target_os = "linux")]
    let executable = std::fs::read_link(format!("/proc/{pid}/exe")).ok();
    #[cfg(target_os = "macos")]
    let executable = Command::new("/bin/ps")
        .args(["-ww", "-p", &pid.to_string(), "-o", "comm="])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|name| PathBuf::from(name.trim()));

    executable
        .as_deref()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .is_none_or(|name| name.to_ascii_lowercase().contains("chrom"))
}

/// Whether `pid` names a running process. Errors other than "no such process"
/// count as alive, so an unexpected failure never reuses a live profile.
fn process_is_alive(pid: i32) -> bool {
    let Some(pid) = rustix::process::Pid::from_raw(pid) else {
        return false;
    };
    match rustix::process::test_kill_process(pid) {
        Ok(()) => true,
        Err(err) => err != rustix::io::Errno::SRCH,
    }
}

/// The launchers Chrome discovery tries, for error messages.
fn chrome_launchers_tried() -> String {
    #[cfg(target_os = "linux")]
    {
        CHROME_LAUNCHERS.join(", ")
    }
    #[cfg(target_os = "macos")]
    {
        CHROME_APP.to_string()
    }
}

#[cfg(target_os = "macos")]
const CHROME_APP: &str = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";

#[cfg(target_os = "linux")]
const CHROME_LAUNCHERS: &[&str] = &[
    "google-chrome",
    "google-chrome-stable",
    "chromium",
    "chromium-browser",
];

/// Discovers launchers in stable order, skipping known Snap/Flatpak paths.
/// Shell wrappers are not classified; callers must use native installations.
#[cfg(target_os = "linux")]
fn find_native_browser(
    candidates: &[&str],
    lookup: impl Fn(&str) -> Option<std::path::PathBuf>,
) -> Option<Command> {
    candidates
        .iter()
        .filter_map(|name| lookup(name))
        .find(|path| {
            !path
                .components()
                .any(|part| matches!(part.as_os_str().to_str(), Some("snap" | "flatpak")))
        })
        .map(Command::new)
}

/// Finds a launcher on PATH and resolves symlinks before checking packaging paths.
#[cfg(target_os = "linux")]
fn lookup_on_path(name: &str) -> Option<std::path::PathBuf> {
    which::which(name)
        .ok()
        .and_then(|path| path.canonicalize().ok())
}

/// Returns the platform Chrome or Chromium command.
fn chrome_command() -> Option<Command> {
    #[cfg(target_os = "macos")]
    {
        Some(Command::new(CHROME_APP))
    }
    #[cfg(target_os = "linux")]
    {
        find_native_browser(CHROME_LAUNCHERS, lookup_on_path)
    }
}

/// Launches Firefox in a temporary profile configured for HTTPS-only proxying.
///
/// Writes `user.js` with `network.proxy.type=1` (manual) and `ssl`/`ssl_port`
/// settings only — HTTP traffic is left to go direct (spec §9).  Also imports
/// the CA into the profile's NSS database via `certutil` if available.
fn launch_firefox(cfg: &ResolvedConfig) {
    let port = cfg.listen.port();
    let host = proxy_connect_host(cfg.listen);

    let Some(tmpdir) = make_temp_dir("firefox") else {
        output::warn(&format!(
            "Firefox: configure Firefox manually (proxy SSL/TLS host={host} port={port})"
        ));
        return;
    };

    let user_js = firefox_preferences(cfg.listen);

    if let Err(err) = std::fs::write(tmpdir.path().join("user.js"), &user_js) {
        output::warn(&format!(
            "Firefox: could not write user.js: {err}; \
             configure Firefox manually (proxy SSL/TLS host={host} port={port})"
        ));
        // `tmpdir` drops here, removing the profile.
        return;
    }

    let cert_path = super::ca::CertAuthority::cert_path(&cfg.ca_dir);
    if let Err(err) = super::trust::import_firefox(tmpdir.path(), &cert_path) {
        output::warn(&format!(
            "Firefox: could not configure CA trust: {err:?}; skipping launch"
        ));
        return;
    }

    let Some(mut cmd) = firefox_command() else {
        output::warn(
            "Firefox: native firefox not found on PATH. Snap/Flatpak automation is unsupported.",
        );
        return;
    };
    configure_firefox(
        &mut cmd,
        tmpdir.path(),
        cfg.rules.0.first().map(|rule| rule.from.as_str()),
    );

    match cmd.spawn() {
        Ok(mut child) => {
            // Keep the profile dir alive until the browser exits; dropping the
            // TempDir then removes it.
            std::thread::spawn(move || {
                let _ = child.wait();
                drop(tmpdir);
            });
        }
        Err(err) => {
            output::warn(&format!(
                "Firefox: could not launch: {err}; \
                 start Firefox manually with SSL proxy host={host} port={port}"
            ));
            // `tmpdir` drops here, removing the profile.
        }
    }
}

fn firefox_preferences(listen: SocketAddr) -> String {
    let host = proxy_connect_host(listen);
    let port = listen.port();
    format!(
        "user_pref(\"network.proxy.type\", 1);\n\
         user_pref(\"network.proxy.ssl\", \"{host}\");\n\
         user_pref(\"network.proxy.ssl_port\", {port});\n"
    )
}

fn configure_firefox(cmd: &mut Command, profile: &Path, first_host: Option<&str>) {
    cmd.arg("-profile").arg(profile).arg("--no-remote");
    if let Some(host) = first_host {
        cmd.arg(format!("https://{host}"));
    }
}

/// Returns the platform Firefox command.
fn firefox_command() -> Option<Command> {
    #[cfg(target_os = "macos")]
    {
        Some(Command::new(
            "/Applications/Firefox.app/Contents/MacOS/firefox",
        ))
    }
    #[cfg(target_os = "linux")]
    {
        find_native_browser(&["firefox"], lookup_on_path)
    }
}

/// Configures Safari via the system PAC URL (spec §9).
///
/// Detects the active network service via `route`/`networksetup`, persists the
/// prior auto-proxy state to `<ca_dir>/safari-proxy-restore`, then sets the
/// PAC URL pointing at the running proxy's `/proxy.pac` route.
///
/// The restore file is consumed by [`restore_system_proxy_if_pending`] — either
/// at the next startup (crash recovery) or on clean Ctrl-C exit.  If the
/// process is SIGKILL'd the file remains and is recovered on the next run.
#[cfg(target_os = "macos")]
fn launch_safari(cfg: &ResolvedConfig) {
    let pac_url = format!("http://{}/proxy.pac", proxy_connect_addr(cfg.listen));

    // A restore file left by a previous (hard-killed) run records the user's real
    // original proxy state. The startup recovery in `run()` is non-interactive, so
    // it may have failed to restore. If we captured state now we would record the
    // dead dev-proxy PAC as the "original" and lose the user's setting forever.
    // So first try an interactive restore; only proceed once the file is gone
    // (meaning the current system state really is the user's original).
    let restore_path = cfg.ca_dir.join(SAFARI_RESTORE_FILE);
    if restore_path.exists() {
        restore_system_proxy_if_pending(&cfg.ca_dir, true);
        if restore_path.exists() {
            output::warn(
                "Safari: a previous proxy setting is still pending restore; skipping Safari \
                 auto-configuration to avoid losing it. Restore it first (see the printed \
                 networksetup command).",
            );
            return;
        }
    }

    let service = detect_network_service();
    let Some(service) = service else {
        output::warn(&format!(
            "Safari: could not detect active network service; \
             set PAC URL manually in System Settings → Network: {pac_url}"
        ));
        return;
    };

    // Read prior state (URL + enabled flag) before changing anything. The
    // restore file (if any) was cleared above, so this captures the user's real
    // original setting, not a stale dev-proxy PAC.
    let (prior_url, prior_enabled) = get_auto_proxy_state(&service);

    // Persist the prior state so it can be recovered even after a hard kill.
    let restore_contents = format!(
        "{service}\n{url}\n{enabled}\n",
        url = prior_url.as_deref().unwrap_or(""),
        enabled = if prior_enabled { "on" } else { "off" },
    );
    if let Err(err) = std::fs::write(&restore_path, &restore_contents) {
        output::warn(&format!(
            "Safari: could not write the proxy restore file ({err}); skipping Safari \
             auto-configuration so the system proxy is not changed without a way to restore it"
        ));
        return;
    }

    // Changing the system network proxy requires admin, so the `networksetup`
    // call is elevated with `sudo` (only this command — the proxy itself keeps
    // running as the current user). sudo prompts once in this terminal; if the
    // cached credential outlives a long run, the Ctrl-C restore may prompt again
    // (and otherwise prints the manual command).
    output::info(
        "Safari: setting the system auto-proxy needs admin — sudo will prompt for your password \
         (only `networksetup` is elevated; the proxy keeps running as you).",
    );
    let set_result = Command::new("sudo")
        .args(["networksetup", "-setautoproxyurl", &service, &pac_url])
        .status();

    match set_result {
        Ok(s) if s.success() => {
            // Open Safari at the first rule's FROM URL, like Chrome and Firefox do.
            if let Some(rule) = cfg.rules.0.first() {
                let url = format!("https://{}", rule.from);
                let _ = Command::new("open").args(["-a", "Safari", &url]).status();
                output::info(&format!("Safari: PAC set for '{service}'; opened {url}"));
            } else {
                output::info(&format!(
                    "Safari: PAC URL set for '{service}'; open Safari and browse to a proxied host"
                ));
            }
        }
        _ => {
            // The service name is a local config value that can contain shell
            // metacharacters; shell-quote both the service and URL so the
            // copy-pasteable command cannot execute unintended shell code.
            let quoted_service = shell_quote(&service);
            let quoted_url = shell_quote(&pac_url);
            output::warn(&format!(
                "Safari: could not set the system PAC (sudo declined or no terminal). Set it \
                 manually in System Settings → Network → {service} → Details → Proxies → \
                 Automatic Proxy Configuration: {pac_url} \
                 (or run: sudo networksetup -setautoproxyurl {quoted_service} {quoted_url})"
            ));
            // Remove the restore file — nothing was applied, nothing to restore.
            let _ = std::fs::remove_file(&restore_path);
        }
    }
}

/// Returns the active Wi-Fi/Ethernet network service name, or `None`.
#[cfg(target_os = "macos")]
fn detect_network_service() -> Option<String> {
    // Find the default-route interface name.
    let route_out = Command::new("route")
        .args(["-n", "get", "default"])
        .output()
        .ok()?;
    let route_text = String::from_utf8_lossy(&route_out.stdout);
    let interface = route_text
        .lines()
        .find(|l| l.trim_start().starts_with("interface:"))?
        .split(':')
        .nth(1)?
        .trim()
        .to_string();

    // Map interface → service name via networksetup -listnetworkserviceorder.
    let ns_out = Command::new("networksetup")
        .arg("-listnetworkserviceorder")
        .output()
        .ok()?;
    let ns_text = String::from_utf8_lossy(&ns_out.stdout);
    service_for_interface(&ns_text, &interface)
}

/// Maps a default-route interface (e.g. `en0`) to its macOS network-service name
/// (e.g. `Wi-Fi`) given `networksetup -listnetworkserviceorder` output, whose
/// entries look like:
///
/// ```text
/// (7) Wi-Fi
/// (Hardware Port: Wi-Fi, Device: en0)
/// ```
///
/// Both lines start with `(`, so the service line (`(N) Name`) is distinguished
/// from the hardware-port line by the digit after `(`; the device is matched on
/// the exact `Device:` field value (so `en1` does not match `Device: en11`).
#[cfg(target_os = "macos")]
fn service_for_interface(ns_output: &str, interface: &str) -> Option<String> {
    let mut last_service: Option<String> = None;
    for line in ns_output.lines() {
        let trimmed = line.trim();
        // Match the `Device:` field exactly: take the value after `Device: `,
        // strip the trailing `)`, and compare — `en1` must not match `en11`.
        if let Some(after) = trimmed.split_once("Device: ")
            && after.1.trim_end_matches(')').trim() == interface
        {
            return last_service;
        }
        // Service-name line "(N) Name": a '(' immediately followed by a digit
        // (the "(Hardware Port: …)" line starts with '(' + 'H', so it is skipped).
        if let Some(rest) = trimmed.strip_prefix('(')
            && rest.starts_with(|c: char| c.is_ascii_digit())
        {
            last_service = trimmed
                .split_once(')')
                .map(|(_, name)| name.trim().to_string())
                .filter(|s| !s.is_empty());
        }
    }
    None
}

/// Parses `networksetup -getautoproxyurl` output into `(url, enabled)`.
///
/// The command prints two lines, e.g.:
///
/// ```text
/// URL: http://127.0.0.1:18080/proxy.pac
/// Enabled: Yes
/// ```
///
/// A `URL:` of `(null)` (or empty) yields `None`; `Enabled:` is `true` only for
/// a `Yes` (case-insensitive). Pure and unit-testable.
#[cfg(any(target_os = "macos", test))]
fn parse_auto_proxy_state(text: &str) -> (Option<String>, bool) {
    let mut url = None;
    let mut enabled = false;
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("URL:") {
            let value = value.trim();
            if !value.is_empty() && value != "(null)" {
                url = Some(value.to_string());
            }
        } else if let Some(value) = line.strip_prefix("Enabled:") {
            enabled = value.trim().eq_ignore_ascii_case("Yes");
        }
    }
    (url, enabled)
}

/// Returns the current auto-proxy `(url, enabled)` state for a network service.
///
/// A failure to run `networksetup` is reported as `(None, false)`.
#[cfg(target_os = "macos")]
fn get_auto_proxy_state(service: &str) -> (Option<String>, bool) {
    let Ok(out) = Command::new("networksetup")
        .args(["-getautoproxyurl", service])
        .output()
    else {
        return (None, false);
    };
    parse_auto_proxy_state(&String::from_utf8_lossy(&out.stdout))
}

/// Single-quotes a value for safe inclusion in a printed POSIX shell command
/// (handles spaces, `&`, and other metacharacters; embedded `'` are escaped).
#[cfg(any(target_os = "macos", test))]
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Builds the manual `networksetup` command line that recovers `service`'s prior
/// auto-proxy state, for printing when the automatic restore fails.
#[cfg(target_os = "macos")]
fn manual_restore_command(service: &str, prior_url: Option<&str>, prior_enabled: bool) -> String {
    let svc = shell_quote(service);
    match prior_url {
        Some(url) if prior_enabled => {
            format!(
                "sudo networksetup -setautoproxyurl {svc} {}",
                shell_quote(url)
            )
        }
        Some(url) => format!(
            "sudo networksetup -setautoproxyurl {svc} {url} && \
             sudo networksetup -setautoproxystate {svc} off",
            url = shell_quote(url)
        ),
        None => format!("sudo networksetup -setautoproxystate {svc} off"),
    }
}

/// Restores `service`'s prior auto-proxy state, preserving the enabled/disabled
/// flag, and returns whether every invoked command succeeded.
///
/// `-setautoproxyurl` re-enables auto-proxy, so when the prior state had a URL
/// that was **disabled** a follow-up `-setautoproxystate off` is issued; when
/// there was no prior URL the state is simply turned off. When `interactive` is
/// true the `networksetup` calls run under `sudo` (which may prompt for a
/// password — used on clean Ctrl-C exit, where the cached credential may have
/// expired); when false they run under `sudo -n` (never prompts — used during
/// an unrelated startup recovery so it cannot stall on a password prompt).
#[cfg(target_os = "macos")]
fn restore_auto_proxy(
    service: &str,
    prior_url: Option<&str>,
    prior_enabled: bool,
    interactive: bool,
) -> bool {
    // Run `networksetup <args>` under sudo, honoring the interactive flag.
    let run = |args: &[&str]| -> bool {
        let mut cmd = Command::new("sudo");
        if !interactive {
            cmd.arg("-n");
        }
        cmd.arg("networksetup");
        cmd.args(args);
        matches!(cmd.status(), Ok(s) if s.success())
    };

    let ok = match prior_url {
        Some(url) => {
            // Re-apply the URL (this re-enables auto-proxy)...
            let set = run(&["-setautoproxyurl", service, url]);
            // ...then disable it again if it was previously off.
            if prior_enabled {
                set
            } else {
                let off = run(&["-setautoproxystate", service, "off"]);
                set && off
            }
        }
        None => run(&["-setautoproxystate", service, "off"]),
    };

    if ok {
        output::info(&format!(
            "Safari: restored prior auto-proxy setting for '{service}'"
        ));
    }
    ok
}

#[cfg(test)]
mod tests {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;
    use crate::commands::dev::proxy::rewrite::{Authority, Rule, RuleTable};
    use crate::commands::dev::proxy::upstream::key::AddressPolicy;

    fn rule(from: &str, to: &str) -> Rule {
        Rule::new(
            from.to_string(),
            Authority::parse(to, false).expect("should parse authority"),
            false,
            false,
            false,
            AddressPolicy::Dns,
        )
        .expect("should build rule")
    }

    #[test]
    fn chrome_arguments_preserve_https_only_proxy_and_first_navigation() {
        let mut command = Command::new("test-browser");
        configure_chrome(
            &mut command,
            Path::new("/tmp/profile"),
            "https=[::1]:19000",
            None,
            Some("www.example.com"),
        );
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "--no-first-run",
                "--no-default-browser-check",
                "--user-data-dir=/tmp/profile",
                "--proxy-server=https=[::1]:19000",
                "https://www.example.com"
            ]
        );
    }

    fn chrome_args(profile: &str, debug_port: Option<u16>) -> Vec<String> {
        let mut command = Command::new("test-browser");
        configure_chrome(
            &mut command,
            Path::new(profile),
            "https=127.0.0.1:18080",
            debug_port.map(ChromeDebugPort::from),
            Some("www.example.com"),
        );
        command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn chrome_arguments_add_the_debug_port_before_navigation() {
        assert_eq!(
            chrome_args("/tmp/profile", Some(9222)),
            [
                "--no-first-run",
                "--no-default-browser-check",
                "--user-data-dir=/tmp/profile",
                "--proxy-server=https=127.0.0.1:18080",
                "--remote-debugging-port=9222",
                "https://www.example.com"
            ],
            "should add the debug port after the proxy and before navigation"
        );
        assert!(
            chrome_args("/tmp/profile", Some(0)).contains(&"--remote-debugging-port=0".to_string()),
            "should pass port 0 through for Chrome to choose"
        );
    }

    #[test]
    fn chrome_arguments_pass_a_kept_user_data_dir_verbatim() {
        let args = chrome_args("/home/tester/ts chrome/example", None);
        assert_eq!(
            args[2], "--user-data-dir=/home/tester/ts chrome/example",
            "should pass the directory as one argument"
        );
        assert!(
            !args.iter().any(|arg| arg.starts_with("--remote-debugging")),
            "should add no debug port without the option"
        );
    }

    #[test]
    fn chrome_arguments_preserve_non_utf8_path_bytes() {
        let mut command = Command::new("test-browser");
        let profile = Path::new(std::ffi::OsStr::from_bytes(b"/tmp/chrome-\xff"));
        configure_chrome(&mut command, profile, "https=127.0.0.1:18080", None, None);
        assert!(
            command
                .get_args()
                .any(|arg| arg.as_bytes() == b"--user-data-dir=/tmp/chrome-\xff"),
            "should pass the checked path bytes without replacement"
        );
    }

    #[test]
    fn chrome_arguments_never_widen_debugging_access() {
        let args = chrome_args("/tmp/profile", Some(9222));
        assert!(
            !args
                .iter()
                .any(|arg| arg.starts_with("--remote-debugging-address")
                    || arg.starts_with("--remote-allow-origins")),
            "should keep Chrome's loopback and origin defaults, got {args:?}"
        );
    }

    #[test]
    fn singleton_lock_parses_host_and_pid_after_the_last_dash() {
        assert_eq!(
            parse_singleton_lock("my-host-name-4242"),
            Some(LockOwner {
                host: "my-host-name".to_string(),
                pid: 4242
            }),
            "should split at the last dash"
        );
        for invalid in ["", "host", "host-", "-42", "host-0", "host-abc", "host-+42"] {
            assert_eq!(
                parse_singleton_lock(invalid),
                None,
                "should reject `{invalid}`"
            );
        }
    }

    #[test]
    fn lock_state_distinguishes_free_stale_and_in_use() {
        let alive = |pid: i32| pid == 100;
        assert_eq!(
            lock_state(None, "box", alive),
            LockState::Free,
            "no lock means a free profile"
        );
        assert_eq!(
            lock_state(parse_singleton_lock("box-100"), "box", alive),
            LockState::InUseHere { pid: 100 },
            "a live local pid holds the profile"
        );
        assert_eq!(
            lock_state(parse_singleton_lock("box-200"), "box", alive),
            LockState::Stale,
            "a dead local pid leaves a stale lock"
        );
        assert_eq!(
            lock_state(parse_singleton_lock("other-box-100"), "box", alive),
            LockState::InUseElsewhere {
                host: "other-box".to_string()
            },
            "another host holds the profile"
        );
    }

    #[test]
    fn devtools_listening_line_parses_port_and_browser_path() {
        let endpoint = parse_devtools_listening_line(
            "DevTools listening on ws://127.0.0.1:9222/devtools/browser/abc-123\n",
        )
        .expect("should parse Chrome's announcement");
        assert_eq!(
            endpoint,
            DevToolsEndpoint {
                port: 9222,
                browser_path: "/devtools/browser/abc-123".to_string()
            },
            "should keep the port and browser path"
        );
        assert_eq!(
            endpoint.http_url(),
            "http://127.0.0.1:9222",
            "should build the http endpoint"
        );
        assert_eq!(
            endpoint.ws_url(),
            "ws://127.0.0.1:9222/devtools/browser/abc-123",
            "should build the WebSocket endpoint"
        );
        assert!(
            parse_devtools_listening_line(
                "[1:2:1202/133825:INFO] DevTools listening on ws://127.0.0.1:41234/devtools/browser/x"
            )
            .is_some(),
            "should find the announcement after a log prefix"
        );
    }

    #[test]
    fn devtools_listening_line_rejects_other_lines_and_hosts() {
        for invalid in [
            "",
            "DevTools listening on",
            "DevTools listening on ws://0.0.0.0:9222/devtools/browser/abc",
            "DevTools listening on ws://127.0.0.1:port/devtools/browser/abc",
            "DevTools listening on ws://127.0.0.1:0/devtools/browser/abc",
            "DevTools listening on ws://127.0.0.1:+9222/devtools/browser/abc",
            "DevTools listening on ws://127.0.0.1:70000/devtools/browser/abc",
            "DevTools listening on ws://127.0.0.1:9222/devtools/page/abc",
            "DevTools listening on ws://127.0.0.1:9222/devtools/browser/",
            "ERROR: Cannot start http server for devtools.",
        ] {
            assert_eq!(
                parse_devtools_listening_line(invalid),
                None,
                "should reject {invalid:?}"
            );
        }
    }

    struct CaptureOutput {
        bytes: Vec<u8>,
        closed: mpsc::Sender<Vec<u8>>,
    }

    impl Write for CaptureOutput {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.bytes.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Drop for CaptureOutput {
        fn drop(&mut self) {
            let _ = self.closed.send(std::mem::take(&mut self.bytes));
        }
    }

    #[test]
    fn chrome_stderr_forwards_diagnostics_but_does_not_publish_unverified_endpoints() {
        let stderr = b"[warn] noise\n\
                       DevTools listening on ws://[::1]:41234/devtools/browser/abc\n\
                       DevTools listening on ws://127.0.0.1:41234/devtools/browser/abc\n\xff tail";
        let (closed, output) = mpsc::channel();
        let endpoints = forward_chrome_stderr(
            &stderr[..],
            CaptureOutput {
                bytes: Vec::new(),
                closed,
            },
        );
        let endpoint = endpoints
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("should report the endpoint to the readiness check");
        assert_eq!(endpoint.port, 41234, "should parse the announced port");
        assert_eq!(
            output
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("should drain diagnostics"),
            b"[warn] noise\n\xff tail",
            "should forward diagnostic bytes but withhold the unverified endpoint"
        );
    }

    struct BlockedOutput {
        entered: mpsc::Sender<()>,
        release: mpsc::Receiver<()>,
    }

    impl Write for BlockedOutput {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let _ = self.entered.send(());
            let _ = self.release.recv();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn chrome_readiness_does_not_wait_for_a_blocked_diagnostic_sink() {
        let mut stderr = b"[warn] noise\n".repeat(100);
        stderr.extend_from_slice(
            b"DevTools listening on ws://127.0.0.1:41234/devtools/browser/abc\n",
        );
        let (entered, blocked) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let endpoints = forward_chrome_stderr(
            io::Cursor::new(stderr),
            BlockedOutput {
                entered,
                release: wait,
            },
        );
        let timeout = std::time::Duration::from_secs(5);
        blocked
            .recv_timeout(timeout)
            .expect("should block a diagnostic write");
        let endpoint = endpoints
            .recv_timeout(timeout)
            .expect("should report the endpoint despite a full diagnostic queue");
        drop(release);
        assert_eq!(endpoint.port, 41234, "should parse the announced port");
    }

    /// Drives `wait_for_ready` with a fake clock that advances on sleep.
    fn run_wait(
        mut ready_on_poll: impl FnMut(u32) -> Option<&'static str>,
        mut exit_on_poll: impl FnMut(u32) -> Option<String>,
        mut cancel_on_poll: impl FnMut(u32) -> bool,
    ) -> (ReadyWait<&'static str>, u32) {
        let clock = std::cell::Cell::new(std::time::Duration::ZERO);
        let polls = std::cell::Cell::new(0_u32);
        let outcome = wait_for_ready(
            || ready_on_poll(polls.get()),
            || exit_on_poll(polls.get()),
            || {
                polls.set(polls.get() + 1);
                cancel_on_poll(polls.get())
            },
            || clock.get(),
            |step| clock.set(clock.get() + step),
            std::time::Duration::from_secs(60),
            std::time::Duration::from_millis(100),
        );
        (outcome, polls.get())
    }

    #[test]
    fn ready_wait_returns_once_the_probe_succeeds() {
        let (outcome, polls) = run_wait(|poll| (poll == 3).then_some("ready"), |_| None, |_| false);
        assert_eq!(
            outcome,
            ReadyWait::Ready("ready"),
            "should report readiness"
        );
        assert_eq!(polls, 3, "should stop polling once ready");
    }

    #[test]
    fn ready_wait_reports_an_early_exit_before_probing() {
        let (outcome, polls) = run_wait(
            |_| Some("ready"),
            |poll| (poll == 1).then(|| "exit status: 0".to_string()),
            |_| false,
        );
        assert_eq!(
            outcome,
            ReadyWait::Exited("exit status: 0".to_string()),
            "a Chrome that exits is never ready"
        );
        assert_eq!(polls, 1, "should stop at the first poll");
    }

    #[test]
    fn ready_wait_stops_when_cancelled() {
        let (outcome, polls) = run_wait(|_| None, |_| None, |poll| poll == 4);
        assert_eq!(outcome, ReadyWait::Cancelled, "should report cancellation");
        assert_eq!(polls, 4, "should stop at the cancelling poll");
    }

    #[test]
    fn ready_wait_times_out_after_the_deadline() {
        let (outcome, polls) = run_wait(|_| None, |_| None, |_| false);
        assert_eq!(outcome, ReadyWait::TimedOut, "should give up");
        assert_eq!(polls, 601, "60 s at 100 ms polls, plus the final check");
    }

    #[test]
    fn lock_names_matches_only_the_given_host_and_pid() {
        let root = tempfile::tempdir().expect("should create temp dir");
        let lock = root.path().join(SINGLETON_LOCK);
        assert!(
            !lock_names(&lock, "box", 42, None),
            "a missing lock names nobody"
        );
        std::os::unix::fs::symlink("box-42", &lock).expect("should create lock");
        let old = std::fs::symlink_metadata(&lock).expect("should snapshot stale lock");
        assert!(
            !lock_names(&lock, "box", 42, Some(&old)),
            "should not reuse stale PID evidence"
        );
        let replacement = root.path().join("new");
        std::os::unix::fs::symlink("box-42", &replacement).expect("should create fresh lock");
        std::fs::rename(replacement, &lock).expect("should replace stale lock");
        assert!(
            lock_names(&lock, "box", 42, Some(&old)),
            "should accept a fresh lock for a recycled PID"
        );
        assert!(
            lock_names(&lock, "box", 42, None),
            "should match host and pid"
        );
        assert!(
            !lock_names(&lock, "box", 43, None),
            "should reject another pid"
        );
        assert!(
            !lock_names(&lock, "other", 42, None),
            "should reject another host"
        );
    }

    fn strict(dir: Option<&Path>, debug_port: Option<u16>) -> ChromeLaunchOptions {
        ChromeLaunchOptions {
            user_data_dir: dir.map(Path::to_path_buf),
            debug_port: debug_port.map(ChromeDebugPort::from),
        }
    }

    fn preflight(
        opts: &ChromeLaunchOptions,
        this_host: &str,
        is_alive: impl Fn(i32) -> bool,
    ) -> Result<ChromeLaunchOptions, Report<ProxyError>> {
        chrome_preflight_with(opts, this_host, is_alive, &[])
    }

    fn preflight_message(
        opts: &ChromeLaunchOptions,
        this_host: &str,
        is_alive: impl Fn(i32) -> bool,
    ) -> String {
        let report = preflight(opts, this_host, is_alive).expect_err("should fail preflight");
        assert!(
            matches!(report.current_context(), ProxyError::Browser),
            "should be a browser error"
        );
        format!("{report:?}")
    }

    /// The pid of a child that has already been reaped, so it names no process.
    fn reaped_pid() -> i32 {
        let mut child = Command::new("true").spawn().expect("should spawn `true`");
        let pid = i32::try_from(child.id()).expect("should fit the pid in i32");
        child.wait().expect("should reap `true`");
        pid
    }

    #[test]
    fn managed_user_data_dir_prevents_strict_launch() {
        require_unmanaged_profile(false).expect("should allow unmanaged profiles");
        let error = require_unmanaged_profile(true).expect_err("should reject an override");
        assert!(
            format!("{error:?}").contains("managed UserDataDir"),
            "should name the policy"
        );
    }

    #[test]
    fn preflight_without_chrome_options_does_nothing() {
        let checked = preflight(&ChromeLaunchOptions::default(), "box", |_| true)
            .expect("should accept no options");
        assert_eq!(
            checked,
            ChromeLaunchOptions::default(),
            "should leave empty options unchanged"
        );
    }

    #[test]
    fn preflight_creates_a_missing_user_data_dir_privately() {
        let root = tempfile::tempdir().expect("should create temp dir");
        let dir = root.path().join("profiles/example");
        let checked = preflight(&strict(Some(&dir), None), "box", |_| false)
            .expect("should create the directory");
        let mode = std::fs::metadata(&dir)
            .expect("should create the directory")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700, "should be private to the user");
        assert_eq!(
            checked.user_data_dir,
            Some(dir.canonicalize().expect("should resolve the directory")),
            "should launch with the canonical path"
        );
    }

    #[test]
    fn preflight_keeps_an_existing_user_data_dir_mode() {
        let root = tempfile::tempdir().expect("should create temp dir");
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o750))
            .expect("should set mode");
        preflight(&strict(Some(root.path()), None), "box", |_| false)
            .expect("should accept an existing directory");
        let mode = std::fs::metadata(root.path())
            .expect("should stat the directory")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o750, "should leave the mode alone");
    }

    #[test]
    fn preflight_rejects_a_user_data_dir_that_is_a_file() {
        let root = tempfile::tempdir().expect("should create temp dir");
        let file = root.path().join("profile");
        std::fs::write(&file, "").expect("should write file");
        let message = preflight_message(&strict(Some(&file), None), "box", |_| false);
        assert!(
            message.contains("exists and is not a directory"),
            "should explain the file, got {message}"
        );
    }

    #[test]
    fn preflight_rejects_a_default_dir_reached_through_a_created_component() {
        let root = tempfile::tempdir().expect("should create temp dir");
        let default = root.path().join("config/google-chrome");
        std::fs::create_dir_all(&default).expect("should create default dir");
        let sentinel = default.join("Local State");
        std::fs::write(&sentinel, "real profile").expect("should write sentinel");
        let escape = root.path().join("not-yet/../config/google-chrome");

        let report = chrome_preflight_with(
            &strict(Some(&escape), Some(0)),
            "box",
            |_| false,
            std::slice::from_ref(&default),
        )
        .expect_err("should reject the default directory");
        assert!(
            format!("{report:?}").contains("is a default Chrome or Chromium user data directory"),
            "should name the default directory, got {report:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&sentinel).expect("should keep the sentinel"),
            "real profile",
            "should not touch the default profile"
        );
    }

    #[test]
    fn preflight_rejects_a_profile_held_by_a_live_local_chrome() {
        let root = tempfile::tempdir().expect("should create temp dir");
        let host = this_hostname();
        let pid = std::process::id();
        std::os::unix::fs::symlink(format!("{host}-{pid}"), root.path().join(SINGLETON_LOCK))
            .expect("should create lock");
        let message = preflight_message(&strict(Some(root.path()), None), &host, process_is_alive);
        assert!(
            message.contains("Chrome is already using")
                && message.contains(&format!("(pid {pid})")),
            "should name the holder, got {message}"
        );
    }

    #[test]
    fn preflight_leaves_a_recycled_non_browser_pid_and_lock_alone() {
        let root = tempfile::tempdir().expect("should create temp dir");
        let host = this_hostname();
        let mut other = Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("should run sleep");
        let lock = root.path().join(SINGLETON_LOCK);
        std::os::unix::fs::symlink(format!("{host}-{}", other.id()), &lock)
            .expect("should simulate a stale lock");
        let result = preflight(&strict(Some(root.path()), None), &host, may_own_chrome_lock);
        let status = other.try_wait().expect("should inspect unrelated child");
        let _ = other.kill();
        let _ = other.wait();
        result.expect("should leave the stale lock to Chrome");
        assert!(status.is_none(), "should not signal the unrelated process");
        assert!(lock.is_symlink(), "should not remove Chrome's lock");
    }

    #[test]
    fn preflight_accepts_a_stale_lock_from_a_dead_local_chrome() {
        let root = tempfile::tempdir().expect("should create temp dir");
        let host = this_hostname();
        std::os::unix::fs::symlink(
            format!("{host}-{}", reaped_pid()),
            root.path().join(SINGLETON_LOCK),
        )
        .expect("should create lock");
        preflight(&strict(Some(root.path()), None), &host, process_is_alive)
            .expect("should accept a stale lock");
    }

    #[test]
    fn preflight_rejects_a_profile_locked_by_another_host() {
        let root = tempfile::tempdir().expect("should create temp dir");
        std::os::unix::fs::symlink("other-host-1", root.path().join(SINGLETON_LOCK))
            .expect("should create lock");
        let message = preflight_message(&strict(Some(root.path()), None), "box", |_| false);
        assert!(
            message.contains("is locked by Chrome on host other-host"),
            "should name the other host, got {message}"
        );
    }

    #[test]
    fn preflight_rejects_an_unreadable_lock() {
        let root = tempfile::tempdir().expect("should create temp dir");
        std::fs::write(root.path().join(SINGLETON_LOCK), "").expect("should write lock file");
        let message = preflight_message(&strict(Some(root.path()), None), "box", |_| false);
        assert!(
            message.contains("cannot read Chrome profile lock")
                && message.contains("delete the lock file"),
            "should explain the unreadable lock, got {message}"
        );
    }

    #[test]
    fn preflight_rejects_a_debug_port_that_is_in_use() {
        let held = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("should bind");
        let port = held.local_addr().expect("should read port").port();
        let message = preflight_message(&strict(None, Some(port)), "box", |_| false);
        assert!(
            message.contains(&format!(
                "--chrome-debug-port {port} is not available on 127.0.0.1"
            )),
            "should name the port, got {message}"
        );
        preflight(&strict(None, Some(0)), "box", |_| false)
            .expect("should skip the check for port 0");
    }

    #[test]
    fn process_liveness_matches_running_and_reaped_processes() {
        let own = i32::try_from(std::process::id()).expect("should fit the pid in i32");
        assert!(process_is_alive(own), "this process is alive");
        assert!(!process_is_alive(reaped_pid()), "a reaped child is gone");
        assert!(!process_is_alive(0), "pid 0 is never a Chrome");
    }

    #[test]
    fn firefox_arguments_and_preferences_keep_http_direct() {
        let prefs = firefox_preferences("127.0.0.2:19000".parse().expect("should parse address"));
        assert_eq!(
            prefs,
            "user_pref(\"network.proxy.type\", 1);\nuser_pref(\"network.proxy.ssl\", \"127.0.0.2\");\nuser_pref(\"network.proxy.ssl_port\", 19000);\n"
        );
        let mut command = Command::new("test-firefox");
        configure_firefox(
            &mut command,
            Path::new("/tmp/profile"),
            Some("www.example.com"),
        );
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "-profile",
                "/tmp/profile",
                "--no-remote",
                "https://www.example.com"
            ]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_discovery_order_variants_missing_and_packaged_paths() {
        for candidate in CHROME_LAUNCHERS {
            let found = find_native_browser(CHROME_LAUNCHERS, |name| {
                (name == *candidate).then(|| std::path::PathBuf::from(format!("/usr/bin/{name}")))
            });
            assert!(found.is_some(), "should discover {candidate}");
        }
        let found = find_native_browser(CHROME_LAUNCHERS, |name| {
            Some(std::path::PathBuf::from(format!("/usr/bin/{name}")))
        })
        .expect("should discover first launcher");
        assert_eq!(found.get_program(), "/usr/bin/google-chrome");
        assert!(find_native_browser(CHROME_LAUNCHERS, |_| None).is_none());
        assert!(
            find_native_browser(CHROME_LAUNCHERS, |_| Some("/snap/bin/chromium".into())).is_none()
        );
    }

    #[test]
    fn shell_quote_wraps_and_escapes() {
        // Metacharacters (`&`, space, `?`) are neutralized by single-quoting.
        assert_eq!(
            shell_quote("http://h/proxy.pac?a=1&b=2"),
            "'http://h/proxy.pac?a=1&b=2'",
            "ampersand/query must be quoted, not left bare"
        );
        assert_eq!(shell_quote("a b"), "'a b'", "spaces are quoted");
        // An embedded single quote is closed, escaped, and reopened.
        assert_eq!(
            shell_quote("it's"),
            r"'it'\''s'",
            "embedded quote is escaped"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn service_for_interface_maps_device_to_service() {
        // Real shape of `networksetup -listnetworkserviceorder` output. `en1` and
        // `en11` both appear so the test proves the `Device:` match is exact (a
        // substring match would let `en1` match `Device: en11`).
        let ns = "An asterisk (*) denotes that a network service is disabled.\n\
                  (1) Display Ethernet\n\
                  (Hardware Port: Display Ethernet, Device: en11)\n\
                  \n\
                  (4) Thunderbolt Bridge\n\
                  (Hardware Port: Thunderbolt Bridge, Device: en1)\n\
                  \n\
                  (7) Wi-Fi\n\
                  (Hardware Port: Wi-Fi, Device: en0)\n";
        assert_eq!(
            service_for_interface(ns, "en0").as_deref(),
            Some("Wi-Fi"),
            "en0 should map to its preceding service name, not the hardware-port line"
        );
        assert_eq!(
            service_for_interface(ns, "en11").as_deref(),
            Some("Display Ethernet"),
            "en11 should map to Display Ethernet"
        );
        assert_eq!(
            service_for_interface(ns, "en1").as_deref(),
            Some("Thunderbolt Bridge"),
            "en1 should map to Thunderbolt Bridge, not cross-match Device: en11"
        );
        assert_eq!(
            service_for_interface(ns, "en99"),
            None,
            "an unknown interface yields no service"
        );
    }

    #[test]
    fn proxy_connect_addr_normalizes_wildcard_and_passes_through_explicit() {
        // Wildcard binds normalize to loopback; explicit IPs pass through; IPv6
        // is bracketed.
        assert_eq!(
            proxy_connect_addr("0.0.0.0:18080".parse().expect("addr")),
            "127.0.0.1:18080",
            "IPv4 wildcard maps to loopback"
        );
        assert_eq!(
            proxy_connect_addr("[::]:18080".parse().expect("addr")),
            "[::1]:18080",
            "IPv6 wildcard maps to loopback, bracketed"
        );
        assert_eq!(
            proxy_connect_addr("127.0.0.2:9000".parse().expect("addr")),
            "127.0.0.2:9000",
            "explicit loopback IP passes through"
        );
        assert_eq!(
            proxy_connect_addr("192.0.2.10:443".parse().expect("addr")),
            "192.0.2.10:443",
            "explicit non-loopback IP passes through verbatim"
        );
        assert_eq!(
            proxy_connect_host("0.0.0.0:18080".parse().expect("addr")),
            "127.0.0.1",
            "host-only form drops the port and normalizes the wildcard"
        );
    }

    #[test]
    fn pac_uses_normalized_connect_address_for_wildcard_bind() {
        let rules = RuleTable(vec![rule(
            "www.example-publisher.com",
            "to.edgecompute.app",
        )]);
        let pac = generate_pac(&rules, "0.0.0.0:18080".parse().expect("addr"));
        assert!(
            pac.contains("PROXY 127.0.0.1:18080"),
            "PAC points the browser at loopback, not the 0.0.0.0 wildcard. Got: {pac}"
        );
        assert!(
            !pac.contains("0.0.0.0"),
            "PAC must not hand the browser an unconnectable wildcard address"
        );
    }

    #[test]
    fn pac_proxies_only_https_for_from_hosts() {
        let rules = RuleTable(vec![rule(
            "www.example-publisher.com",
            "to.edgecompute.app",
        )]);
        let pac = generate_pac(
            &rules,
            "127.0.0.1:18080".parse().expect("should parse addr"),
        );
        assert!(pac.contains("https:"), "PAC guards on https scheme");
        assert!(
            pac.contains("www.example-publisher.com"),
            "PAC lists the FROM host"
        );
        assert!(
            pac.contains("PROXY 127.0.0.1:18080"),
            "PAC points at the listen addr"
        );
        assert!(
            pac.contains("return \"DIRECT\""),
            "everything else is direct"
        );
    }

    #[test]
    fn restore_system_proxy_if_pending_is_noop_when_no_file() {
        let dir = tempfile::tempdir().expect("should create temp dir");
        // No file present — should not panic or error.
        restore_system_proxy_if_pending(dir.path(), false);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn restore_system_proxy_if_pending_removes_file_with_empty_service() {
        let dir = tempfile::tempdir().expect("should create temp dir");
        let restore_path = dir.path().join(SAFARI_RESTORE_FILE);
        // Write a malformed restore file (no service name).
        std::fs::write(&restore_path, "\nhttp://127.0.0.1:18080/proxy.pac\noff\n")
            .expect("should write restore file");
        restore_system_proxy_if_pending(dir.path(), false);
        // File should be removed even when service name is missing.
        assert!(
            !restore_path.exists(),
            "restore file should be removed after failed parse"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_restore_leaves_files_untouched() {
        let dir = tempfile::tempdir().expect("should create temp dir");
        let path = dir.path().join(SAFARI_RESTORE_FILE);
        std::fs::write(&path, "unchanged").expect("should write state");
        restore_system_proxy_if_pending(dir.path(), false);
        assert_eq!(
            std::fs::read_to_string(path).expect("should read state"),
            "unchanged"
        );
    }

    #[test]
    fn parse_auto_proxy_state_reads_url_and_enabled() {
        let (url, enabled) =
            parse_auto_proxy_state("URL: http://127.0.0.1:18080/proxy.pac\nEnabled: Yes\n");
        assert_eq!(
            url.as_deref(),
            Some("http://127.0.0.1:18080/proxy.pac"),
            "should read the URL line"
        );
        assert!(enabled, "Enabled: Yes parses as enabled");
    }

    #[test]
    fn parse_auto_proxy_state_handles_disabled_with_url() {
        // A saved-but-disabled PAC URL: URL present, Enabled No.
        let (url, enabled) =
            parse_auto_proxy_state("URL: http://example.com/old.pac\nEnabled: No\n");
        assert_eq!(
            url.as_deref(),
            Some("http://example.com/old.pac"),
            "URL is read even when disabled"
        );
        assert!(!enabled, "Enabled: No parses as disabled");
    }

    #[test]
    fn parse_auto_proxy_state_treats_null_url_as_none() {
        let (url, enabled) = parse_auto_proxy_state("URL: (null)\nEnabled: No\n");
        assert_eq!(url, None, "(null) URL parses as no URL");
        assert!(!enabled, "disabled with no URL");
    }
}
