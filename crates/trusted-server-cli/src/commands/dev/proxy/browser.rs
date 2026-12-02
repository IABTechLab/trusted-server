//! Browser launch/config and PAC generation (spec §9).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::Path;
use std::process::Command;

use error_stack::Report;

use super::ProxyError;
use super::config::{Browser, ChromeLaunchOptions, ResolvedConfig};
use super::rewrite::RuleTable;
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

/// Launches and configures each requested browser against the proxy (spec §9).
///
/// A browser that cannot be launched or configured logs manual steps and is
/// skipped, except Chrome with `--chrome-user-data-dir` or
/// `--chrome-debug-port`, whose failures are errors.
///
/// # Errors
///
/// Returns [`ProxyError::Browser`] when Chrome was requested with explicit
/// options and could not be launched with them.
pub fn launch(
    browsers: &[Browser],
    cfg: &ResolvedConfig,
) -> core::result::Result<(), error_stack::Report<ProxyError>> {
    for browser in browsers {
        match browser {
            Browser::Chrome => launch_chrome(cfg)?,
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
/// depends on this exact browser, so every failure is an error.
fn launch_chrome(cfg: &ResolvedConfig) -> Result<(), Report<ProxyError>> {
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
        return fail(
            "no native Chrome launcher found; tried google-chrome, google-chrome-stable, \
             chromium, chromium-browser"
                .to_string(),
            &["Chrome: no native launcher found; tried google-chrome, google-chrome-stable, chromium, chromium-browser. Snap/Flatpak automation is unsupported.".to_string()],
        );
    };
    configure_chrome(
        &mut cmd,
        &profile,
        &proxy_arg,
        cfg.chrome.debug_port,
        cfg.rules.0.first().map(|rule| rule.from.as_str()),
    );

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

    if let Some(dir) = &cfg.chrome.user_data_dir {
        output::info(&format!("Chrome user data dir: {} (kept)", dir.display()));
    }

    if cfg.chrome.debug_port.is_some() {
        let started = std::time::Instant::now();
        let endpoint_file = profile.join(DEVTOOLS_ACTIVE_PORT);
        let outcome = wait_for_endpoint(
            || {
                std::fs::read_to_string(&endpoint_file)
                    .ok()
                    .as_deref()
                    .and_then(parse_devtools_active_port)
            },
            || match child.try_wait() {
                Ok(None) => None,
                Ok(Some(status)) => Some(status.to_string()),
                Err(err) => Some(format!("status unavailable: {err}")),
            },
            || started.elapsed(),
            std::thread::sleep,
            DEVTOOLS_ENDPOINT_TIMEOUT,
            DEVTOOLS_ENDPOINT_POLL,
        );
        let failure = match outcome {
            EndpointWait::Ready(endpoint) => {
                output::info(&format!(
                    "Chrome DevTools listening on {} ({})",
                    endpoint.http_url(),
                    endpoint.ws_url()
                ));
                None
            }
            EndpointWait::Exited(status) => Some(format!(
                "Chrome exited ({status}) before reporting a DevTools endpoint"
            )),
            EndpointWait::TimedOut => Some(format!(
                "Chrome did not report a DevTools endpoint within {} s",
                DEVTOOLS_ENDPOINT_TIMEOUT.as_secs()
            )),
        };
        if let Some(message) = failure {
            // The proxy is about to exit; do not leave a Chrome pointed at it.
            let _ = child.kill();
            let _ = child.wait();
            // `tmpdir` drops on return, removing the profile.
            return Err(browser_error(message));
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

fn configure_chrome(
    cmd: &mut Command,
    profile: &Path,
    proxy: &str,
    debug_port: Option<u16>,
    first_host: Option<&str>,
) {
    cmd.args([
        "--no-first-run",
        "--no-default-browser-check",
        &format!("--user-data-dir={}", profile.display()),
        &format!("--proxy-server={proxy}"),
    ]);
    // Never add `--remote-debugging-address` or `--remote-allow-origins`:
    // Chrome's defaults keep the port on loopback and refuse WebSocket
    // connections from web pages.
    if let Some(port) = debug_port {
        cmd.arg(format!("--remote-debugging-port={port}"));
    }
    if let Some(host) = first_host {
        cmd.arg(format!("https://{host}"));
    }
}

/// Chrome's profile lock, a symlink to `<hostname>-<pid>` on Linux and macOS.
const SINGLETON_LOCK: &str = "SingletonLock";

/// File Chrome writes into the user data directory once its remote debugging
/// server listens: the port on line 1, the browser WebSocket path on line 2.
const DEVTOOLS_ACTIVE_PORT: &str = "DevToolsActivePort";

/// How long to wait for `DevToolsActivePort`. Matches the audit's Chrome
/// launch timeout, which cold starts on slow machines needed.
const DEVTOOLS_ENDPOINT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Poll interval while waiting for `DevToolsActivePort`.
const DEVTOOLS_ENDPOINT_POLL: std::time::Duration = std::time::Duration::from_millis(100);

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
    /// The lock exists but its target could not be understood.
    Unreadable { target: String },
}

/// Decides who holds the profile from the lock target (`None` when there is no
/// lock), this machine's hostname, and a liveness check for local pids.
fn lock_state(target: Option<&str>, this_host: &str, is_alive: impl Fn(i32) -> bool) -> LockState {
    let Some(target) = target else {
        return LockState::Free;
    };
    match parse_singleton_lock(target) {
        None => LockState::Unreadable {
            target: target.to_string(),
        },
        Some(owner) if owner.host != this_host => LockState::InUseElsewhere { host: owner.host },
        Some(owner) if is_alive(owner.pid) => LockState::InUseHere { pid: owner.pid },
        Some(_) => LockState::Stale,
    }
}

/// A Chrome remote debugging endpoint read from `DevToolsActivePort`.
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

/// Parses `DevToolsActivePort`. Returns `None` for an incomplete or invalid file
/// so the caller keeps polling while Chrome writes it.
fn parse_devtools_active_port(contents: &str) -> Option<DevToolsEndpoint> {
    const BROWSER_PREFIX: &str = "/devtools/browser/";
    let mut lines = contents.lines();
    let port: u16 = lines
        .next()?
        .trim()
        .parse()
        .ok()
        .filter(|port| *port != 0)?;
    let browser_path = lines.next()?.trim();
    if !browser_path.starts_with(BROWSER_PREFIX) || browser_path.len() == BROWSER_PREFIX.len() {
        return None;
    }
    Some(DevToolsEndpoint {
        port,
        browser_path: browser_path.to_string(),
    })
}

/// Result of waiting for Chrome's remote debugging endpoint.
#[derive(Debug, PartialEq, Eq)]
enum EndpointWait {
    Ready(DevToolsEndpoint),
    /// Chrome exited first; carries its exit status.
    Exited(String),
    TimedOut,
}

/// Polls until Chrome reports its endpoint, exits, or `timeout` elapses.
///
/// The child status is checked before the file on each poll, so a Chrome that
/// handed its URL to another process and exited is reported as exited.
fn wait_for_endpoint(
    mut read_endpoint: impl FnMut() -> Option<DevToolsEndpoint>,
    mut child_exit: impl FnMut() -> Option<String>,
    mut elapsed: impl FnMut() -> std::time::Duration,
    mut sleep: impl FnMut(std::time::Duration),
    timeout: std::time::Duration,
    poll: std::time::Duration,
) -> EndpointWait {
    loop {
        if let Some(status) = child_exit() {
            return EndpointWait::Exited(status);
        }
        if let Some(endpoint) = read_endpoint() {
            return EndpointWait::Ready(endpoint);
        }
        if elapsed() >= timeout {
            return EndpointWait::TimedOut;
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
/// profile or port fails without side effects elsewhere. Does nothing unless
/// `--chrome-user-data-dir` or `--chrome-debug-port` was given.
///
/// # Errors
///
/// Returns [`ProxyError::Browser`] when the user data directory cannot be
/// created, another Chrome holds it, its stale endpoint file cannot be removed,
/// or the requested debug port is unavailable.
pub fn chrome_preflight(opts: &ChromeLaunchOptions) -> Result<(), Report<ProxyError>> {
    chrome_preflight_with(opts, &this_hostname(), process_is_alive)
}

fn chrome_preflight_with(
    opts: &ChromeLaunchOptions,
    this_host: &str,
    is_alive: impl Fn(i32) -> bool,
) -> Result<(), Report<ProxyError>> {
    if let Some(dir) = &opts.user_data_dir {
        prepare_user_data_dir(dir)?;
        check_profile_lock(dir, this_host, is_alive)?;
        if opts.debug_port.is_some() {
            remove_stale_devtools_file(dir)?;
        }
    }
    if let Some(port) = opts.debug_port.filter(|port| *port != 0) {
        // Chrome still opens a window when its debug port is taken and only
        // logs the bind failure, so check here for an immediate, clear error.
        // The port can still be taken between this check and Chrome's bind.
        std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).map_err(|err| {
            browser_error(format!(
                "--chrome-debug-port {port} is not available on 127.0.0.1 ({err}); \
                 choose another port or pass 0"
            ))
        })?;
    }
    Ok(())
}

/// Creates a missing user data directory with mode `0700`. Leaves the mode of
/// an existing directory alone.
fn prepare_user_data_dir(dir: &Path) -> Result<(), Report<ProxyError>> {
    use std::os::unix::fs::DirBuilderExt as _;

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
    is_alive: impl Fn(i32) -> bool,
) -> Result<(), Report<ProxyError>> {
    let lock = dir.join(SINGLETON_LOCK);
    let unreadable = |detail: &str| {
        browser_error(format!(
            "cannot read Chrome profile lock {} ({detail}); if no Chrome is using this \
             directory, delete the lock file and retry",
            lock.display()
        ))
    };
    let target = match std::fs::read_link(&lock) {
        Ok(target) => Some(
            target
                .into_os_string()
                .into_string()
                .map_err(|raw| unreadable(&format!("non-UTF-8 target {raw:?}")))?,
        ),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(unreadable(&err.to_string())),
    };
    match lock_state(target.as_deref(), this_host, is_alive) {
        LockState::Free | LockState::Stale => Ok(()),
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
        LockState::Unreadable { target } => Err(unreadable(&format!("target `{target}`"))),
    }
}

/// Removes a `DevToolsActivePort` left by an earlier run, so the endpoint wait
/// only ever reads the file this launch writes.
fn remove_stale_devtools_file(dir: &Path) -> Result<(), Report<ProxyError>> {
    let file = dir.join(DEVTOOLS_ACTIVE_PORT);
    match std::fs::remove_file(&file) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(browser_error(format!(
            "could not remove stale {}: {err}",
            file.display()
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
        Some(Command::new(
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        ))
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
            debug_port,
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
            ]
        );
        assert!(
            chrome_args("/tmp/profile", Some(0)).contains(&"--remote-debugging-port=0".to_string()),
            "port 0 should pass through for Chrome to choose"
        );
    }

    #[test]
    fn chrome_arguments_pass_a_kept_user_data_dir_verbatim() {
        let args = chrome_args("/home/tester/ts chrome/example", None);
        assert_eq!(args[2], "--user-data-dir=/home/tester/ts chrome/example");
        assert!(
            !args.iter().any(|arg| arg.starts_with("--remote-debugging")),
            "no debug port without the option"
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
            })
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
        assert_eq!(lock_state(None, "box", alive), LockState::Free);
        assert_eq!(
            lock_state(Some("box-100"), "box", alive),
            LockState::InUseHere { pid: 100 }
        );
        assert_eq!(lock_state(Some("box-200"), "box", alive), LockState::Stale);
        assert_eq!(
            lock_state(Some("other-box-100"), "box", alive),
            LockState::InUseElsewhere {
                host: "other-box".to_string()
            }
        );
        assert_eq!(
            lock_state(Some("garbage"), "box", alive),
            LockState::Unreadable {
                target: "garbage".to_string()
            }
        );
    }

    #[test]
    fn devtools_active_port_parses_port_and_browser_path() {
        let endpoint = parse_devtools_active_port("9222\n/devtools/browser/abc-123\n")
            .expect("should parse a complete file");
        assert_eq!(
            endpoint,
            DevToolsEndpoint {
                port: 9222,
                browser_path: "/devtools/browser/abc-123".to_string()
            }
        );
        assert_eq!(endpoint.http_url(), "http://127.0.0.1:9222");
        assert_eq!(
            endpoint.ws_url(),
            "ws://127.0.0.1:9222/devtools/browser/abc-123"
        );
        assert!(
            parse_devtools_active_port("9222\n/devtools/browser/abc").is_some(),
            "a missing trailing newline is fine"
        );
    }

    #[test]
    fn devtools_active_port_rejects_incomplete_or_invalid_files() {
        for invalid in [
            "",
            "9222",
            "9222\n",
            "port\n/devtools/browser/abc",
            "0\n/devtools/browser/abc",
            "70000\n/devtools/browser/abc",
            "9222\n/devtools/page/abc",
            "9222\n/devtools/browser/",
        ] {
            assert_eq!(
                parse_devtools_active_port(invalid),
                None,
                "should reject {invalid:?}"
            );
        }
    }

    /// Drives `wait_for_endpoint` with a fake clock that advances on sleep.
    fn run_wait(
        mut endpoint_on_poll: impl FnMut(u32) -> Option<DevToolsEndpoint>,
        mut exit_on_poll: impl FnMut(u32) -> Option<String>,
    ) -> (EndpointWait, u32) {
        let clock = std::cell::Cell::new(std::time::Duration::ZERO);
        let polls = std::cell::Cell::new(0_u32);
        let outcome = wait_for_endpoint(
            || endpoint_on_poll(polls.get()),
            || {
                polls.set(polls.get() + 1);
                exit_on_poll(polls.get())
            },
            || clock.get(),
            |step| clock.set(clock.get() + step),
            std::time::Duration::from_secs(60),
            std::time::Duration::from_millis(100),
        );
        (outcome, polls.get())
    }

    fn endpoint() -> DevToolsEndpoint {
        DevToolsEndpoint {
            port: 41234,
            browser_path: "/devtools/browser/abc".to_string(),
        }
    }

    #[test]
    fn endpoint_wait_returns_once_the_file_appears() {
        let (outcome, polls) = run_wait(|poll| (poll == 3).then(endpoint), |_| None);
        assert_eq!(outcome, EndpointWait::Ready(endpoint()));
        assert_eq!(polls, 3, "should stop polling once ready");
    }

    #[test]
    fn endpoint_wait_reports_an_early_exit_before_reading_the_file() {
        let (outcome, polls) = run_wait(
            |_| Some(endpoint()),
            |poll| (poll == 1).then(|| "exit status: 0".to_string()),
        );
        assert_eq!(outcome, EndpointWait::Exited("exit status: 0".to_string()));
        assert_eq!(polls, 1);
    }

    #[test]
    fn endpoint_wait_times_out_after_the_deadline() {
        let (outcome, polls) = run_wait(|_| None, |_| None);
        assert_eq!(outcome, EndpointWait::TimedOut);
        assert_eq!(polls, 601, "60 s at 100 ms polls, plus the final check");
    }

    fn strict(dir: Option<&Path>, debug_port: Option<u16>) -> ChromeLaunchOptions {
        ChromeLaunchOptions {
            user_data_dir: dir.map(Path::to_path_buf),
            debug_port,
        }
    }

    fn preflight_message(
        opts: &ChromeLaunchOptions,
        this_host: &str,
        is_alive: impl Fn(i32) -> bool,
    ) -> String {
        let report =
            chrome_preflight_with(opts, this_host, is_alive).expect_err("preflight should fail");
        assert!(matches!(report.current_context(), ProxyError::Browser));
        format!("{report:?}")
    }

    /// The pid of a child that has already been reaped, so it names no process.
    fn reaped_pid() -> i32 {
        let mut child = Command::new("true").spawn().expect("should spawn `true`");
        let pid = i32::try_from(child.id()).expect("pid should fit in i32");
        child.wait().expect("should reap `true`");
        pid
    }

    #[test]
    fn preflight_without_chrome_options_does_nothing() {
        chrome_preflight_with(&ChromeLaunchOptions::default(), "box", |_| true)
            .expect("no options should be a no-op");
    }

    #[test]
    fn preflight_creates_a_missing_user_data_dir_privately() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().expect("should create temp dir");
        let dir = root.path().join("profiles/example");
        chrome_preflight_with(&strict(Some(&dir), None), "box", |_| false)
            .expect("should create the directory");
        let mode = std::fs::metadata(&dir)
            .expect("directory should exist")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700, "should be private to the user");
    }

    #[test]
    fn preflight_keeps_an_existing_user_data_dir_mode() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().expect("should create temp dir");
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o750))
            .expect("should set mode");
        chrome_preflight_with(&strict(Some(root.path()), None), "box", |_| false)
            .expect("should accept an existing directory");
        let mode = std::fs::metadata(root.path())
            .expect("should stat")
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
            "got {message}"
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
            "got {message}"
        );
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
        chrome_preflight_with(&strict(Some(root.path()), None), &host, process_is_alive)
            .expect("a stale lock should not block launch");
    }

    #[test]
    fn preflight_rejects_a_profile_locked_by_another_host() {
        let root = tempfile::tempdir().expect("should create temp dir");
        std::os::unix::fs::symlink("other-host-1", root.path().join(SINGLETON_LOCK))
            .expect("should create lock");
        let message = preflight_message(&strict(Some(root.path()), None), "box", |_| false);
        assert!(
            message.contains("is locked by Chrome on host other-host"),
            "got {message}"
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
            "got {message}"
        );
    }

    #[test]
    fn preflight_removes_a_stale_endpoint_file_only_with_a_debug_port() {
        let root = tempfile::tempdir().expect("should create temp dir");
        let file = root.path().join(DEVTOOLS_ACTIVE_PORT);
        std::fs::write(&file, "9222\n/devtools/browser/old").expect("should write file");

        chrome_preflight_with(&strict(Some(root.path()), None), "box", |_| false)
            .expect("should pass");
        assert!(file.exists(), "should keep the file without a debug port");

        chrome_preflight_with(&strict(Some(root.path()), Some(0)), "box", |_| false)
            .expect("should pass");
        assert!(!file.exists(), "should remove the stale file");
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
            "got {message}"
        );
        chrome_preflight_with(&strict(None, Some(0)), "box", |_| false)
            .expect("port 0 should skip the check");
    }

    #[test]
    fn process_liveness_matches_running_and_reaped_processes() {
        let own = i32::try_from(std::process::id()).expect("pid should fit in i32");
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
