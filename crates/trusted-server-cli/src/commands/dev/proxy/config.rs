//! Resolves `ProxyArgs` (+ defaults) into a concrete [`ResolvedConfig`].

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use error_stack::{Report, ResultExt as _};
use hyper::header::HeaderValue;

use super::ProxyArgs;
use super::rewrite::{Authority, Rule, RuleTable};
use super::upstream::key::{AddressPolicy, ReferenceIdentity, Transport, VerifyMode};

/// Errors from configuration resolution.
#[derive(Debug, derive_more::Display)]
pub enum ConfigError {
    /// No usable rule was passed.
    #[display("no rewrite rule: pass --map FROM=TO (or -f/--from with -t/--to)")]
    NoRule,
    /// A `--map`/authority value was malformed.
    #[display("invalid rule value")]
    Rule,
    /// The FROM host contained characters not valid in a hostname.
    #[display("invalid FROM host `{value}` (expected a hostname: letters, digits, '-', '.')")]
    InvalidFrom { value: String },
    /// A `--resolve` value was not `HOST:IP` with a valid hostname and IP.
    #[display("invalid --resolve `{value}` (expected HOST:IP, e.g. ts.example.com:192.0.2.10)")]
    Resolve { value: String },
    /// `--listen` was not a valid socket address.
    #[display("invalid --listen address `{value}`")]
    Listen { value: String },
    /// A non-loopback listen address was given without `--allow-non-loopback`.
    #[display("--listen {value} is non-loopback; pass --allow-non-loopback to allow it")]
    NonLoopback { value: String },
    /// `--basic-auth`/file value was not `USER:PASS`.
    #[display("--basic-auth must be USER:PASS")]
    BasicAuth,
    /// `--basic-auth-file` could not be read.
    #[display("cannot read --basic-auth-file `{path}`")]
    BasicAuthFile { path: String },
    /// `--basic-auth`/`--basic-auth-file` was combined with a non-loopback listen.
    #[display(
        "refusing to inject --basic-auth on non-loopback --listen {value}: a matched CONNECT is \
         MITM'd even off loopback, so the upstream credentials would be exposed to any client that \
         can reach the proxy. Bind a loopback address, or drop --basic-auth."
    )]
    BasicAuthNonLoopback { value: String },
    /// The forwarding token file could not be read.
    #[display("cannot read --forwarder-secret-file `{path}`")]
    ForwarderSecretFile { path: String },
    /// The forwarding token was invalid.
    #[display("--forwarder-secret-file must contain at least 32 ASCII graphic bytes on one line")]
    ForwarderSecret,
    /// Credential injection requires a loopback listener.
    #[display("--forwarder-secret-file requires a loopback --listen address")]
    ForwarderSecretNonLoopback,
    /// An unknown or unsupported browser was passed to `--launch`.
    #[display("unsupported browser `{value}` (use chrome|firefox|all, plus safari on macOS)")]
    Browser { value: String },
    /// A Chrome-only option was given without Chrome in `--launch`.
    #[display("{flag} requires --launch to include chrome")]
    ChromeOptionWithoutChrome { flag: &'static str },
    /// A Chrome launch option was given to a CA subcommand.
    #[display("{flag} cannot be used with a dev proxy ca subcommand")]
    ChromeOptionWithCa { flag: &'static str },
    /// One strict Chrome configuration was requested multiple times.
    #[display("list chrome only once in --launch when using explicit Chrome options")]
    RepeatedStrictChrome,
    /// `--chrome-user-data-dir` could not be made absolute.
    #[display("invalid --chrome-user-data-dir `{path}`")]
    ChromeUserDataDir { path: String },
    /// `--chrome-user-data-dir` named a default Chrome or Chromium directory.
    #[display(
        "--chrome-user-data-dir {path} is a default Chrome or Chromium user data directory; \
         use a dedicated directory for proxied test sessions"
    )]
    ChromeDefaultUserDataDir { path: String },
    /// `--chrome-debug-port` equals the proxy's own listen port.
    #[display("--chrome-debug-port {port} is the proxy --listen port; pick another port or pass 0")]
    ChromeDebugPortConflict { port: u16 },
    /// Chrome refuses a direct HTTP navigation to this proxy port.
    #[display(
        "Chrome blocks the startup page on --listen port {port}; choose another port or use --listen 127.0.0.1:0"
    )]
    ChromeStartupPort { port: u16 },
}

impl core::error::Error for ConfigError {}

/// Basic-auth credentials to inject upstream.
#[derive(Clone)]
pub struct BasicAuth {
    header: HeaderValue,
}

impl BasicAuth {
    /// Precomputes a validated `Authorization` header.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::BasicAuth`] if the generated value is not a valid
    /// HTTP header value.
    pub fn new(user: &str, pass: &str) -> Result<Self, ConfigError> {
        let token = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"));
        let header =
            HeaderValue::from_str(&format!("Basic {token}")).map_err(|_| ConfigError::BasicAuth)?;
        Ok(Self { header })
    }

    /// The prevalidated `Authorization` header value.
    #[must_use]
    pub fn header_value(&self) -> &HeaderValue {
        &self.header
    }

    fn parse(raw: &str) -> Result<Self, ConfigError> {
        let (user, pass) = raw.split_once(':').ok_or(ConfigError::BasicAuth)?;
        Self::new(user, pass)
    }
}

impl core::fmt::Debug for BasicAuth {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str("BasicAuth([REDACTED])")
    }
}

/// Authentication header shared with Trusted Server's trusted-forwarder configuration.
pub use trusted_server_core::forwarder::FORWARDER_AUTH_HEADER;

/// A validated forwarding token whose debug representation is redacted.
#[derive(Clone)]
pub struct ForwarderSecret(HeaderValue);

impl ForwarderSecret {
    fn parse(raw: &[u8]) -> Result<Self, ConfigError> {
        let token = raw
            .strip_suffix(b"\r\n")
            .or_else(|| raw.strip_suffix(b"\n"))
            .unwrap_or(raw);
        if token.len() < 32 || !token.iter().all(u8::is_ascii_graphic) {
            return Err(ConfigError::ForwarderSecret);
        }
        let mut header =
            HeaderValue::from_bytes(token).map_err(|_| ConfigError::ForwarderSecret)?;
        header.set_sensitive(true);
        Ok(Self(header))
    }

    /// The prevalidated sensitive authentication header value.
    #[must_use]
    pub fn header_value(&self) -> &HeaderValue {
        &self.0
    }
}

impl core::fmt::Debug for ForwarderSecret {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str("ForwarderSecret([REDACTED])")
    }
}

/// A browser the proxy can launch and configure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Browser {
    /// Chrome or Chromium using a temporary profile.
    Chrome,
    /// Firefox using a temporary profile.
    Firefox,
    /// Safari using the macOS system proxy settings.
    #[cfg(target_os = "macos")]
    Safari,
}

impl Browser {
    /// Parses a comma list (or `all`) of browser names.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Browser`] on an unknown name.
    pub fn parse_list(raw: &str) -> Result<Vec<Self>, ConfigError> {
        if raw.trim() == "all" {
            return Ok(vec![
                Self::Chrome,
                Self::Firefox,
                #[cfg(target_os = "macos")]
                Self::Safari,
            ]);
        }
        raw.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|name| match name {
                "chrome" => Ok(Self::Chrome),
                "firefox" => Ok(Self::Firefox),
                #[cfg(target_os = "macos")]
                "safari" => Ok(Self::Safari),
                other => Err(ConfigError::Browser {
                    value: other.to_string(),
                }),
            })
            .collect()
    }
}

/// How Chrome chooses the loopback `DevTools` port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChromeDebugPort {
    /// Let Chrome choose a port.
    Auto,
    /// Require a specific port.
    Fixed(NonZeroU16),
}

impl From<u16> for ChromeDebugPort {
    fn from(port: u16) -> Self {
        NonZeroU16::new(port).map_or(Self::Auto, Self::Fixed)
    }
}

/// Chrome-only launch options from `--chrome-user-data-dir` and
/// `--chrome-debug-port`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChromeLaunchOptions {
    /// Absolute, kept user data directory. `None` uses a temporary profile.
    pub user_data_dir: Option<PathBuf>,
    /// Remote debugging port on loopback, if requested.
    pub debug_port: Option<ChromeDebugPort>,
}

impl ChromeLaunchOptions {
    /// True when either option is set. Chrome launch failures are then fatal
    /// instead of warnings, because the caller depends on that exact browser.
    #[must_use]
    pub fn is_strict(&self) -> bool {
        self.user_data_dir.is_some() || self.debug_port.is_some()
    }
}

/// Fully-resolved proxy configuration.
#[derive(Debug)]
pub struct ResolvedConfig {
    pub rules: RuleTable,
    pub listen: SocketAddr,
    pub allow_non_loopback: bool,
    pub launch: Vec<Browser>,
    /// Chrome-only launch options; all `None` unless requested.
    pub chrome: ChromeLaunchOptions,
    pub insecure: bool,
    pub basic_auth: Option<BasicAuth>,
    /// Optional credential for authenticating browser-facing forwarding metadata.
    pub forwarder_secret: Option<ForwarderSecret>,
    pub ca_dir: PathBuf,
    /// DNS pins from `--resolve`: lowercase hostname → connection address. When
    /// an upstream host is present here, the proxy dials this IP instead of
    /// resolving the name, leaving the SNI/`Host` untouched.
    pub resolve: HashMap<String, IpAddr>,
    /// Upstream connect timeout (`--connect-timeout`), bounding each dial so a
    /// black-holed upstream fails fast into a `502`.
    pub connect_timeout: std::time::Duration,
}

/// Default CA directory (spec §7.1/§12): `$XDG_DATA_HOME/trusted-server/dev-proxy`,
/// or the platform data dir on macOS (`~/Library/Application Support/...`).
///
/// `ProjectDirs::from(...)` is **not** used — it yields a reverse-DNS leaf
/// (`com.trusted-server.dev-proxy`), not the spec's `trusted-server/dev-proxy`.
fn default_ca_dir() -> PathBuf {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| directories::BaseDirs::new().map(|d| d.data_dir().to_path_buf()));
    match base {
        Some(dir) => dir.join("trusted-server").join("dev-proxy"),
        None => PathBuf::from(".trusted-server-dev-proxy"),
    }
}

/// Resolves the CA directory **independently of rule resolution**, so the `ca`
/// subcommands work without a `--map`/`--to` (spec §4.2).
#[must_use]
pub fn ca_dir(args: &ProxyArgs) -> PathBuf {
    args.ca_dir
        .as_ref()
        .map_or_else(default_ca_dir, PathBuf::from)
}

fn build_rules(args: &ProxyArgs) -> Result<RuleTable, ConfigError> {
    let mut rules = Vec::new();
    // `--rewrite-host` only chooses the `Host` header; the SNI always follows TO.
    for entry in &args.map {
        let (from, to) = entry.split_once('=').ok_or(ConfigError::Rule)?;
        rules.push(make_rule(
            from,
            to,
            args.rewrite_host,
            args.upstream_plaintext,
            args.insecure,
        )?);
    }
    if let (Some(from), Some(to)) = (&args.from, &args.to) {
        rules.push(make_rule(
            from,
            to,
            args.rewrite_host,
            args.upstream_plaintext,
            args.insecure,
        )?);
    }
    Ok(RuleTable(rules))
}

/// Parses `--resolve HOST:IP` entries into a lowercase-host → address map.
///
/// Splits on the first `:` so the IP (including IPv6, which contains `:`) is the
/// remainder. The host is validated as a hostname and the address as an
/// [`IpAddr`].
fn build_resolve(args: &ProxyArgs) -> Result<HashMap<String, IpAddr>, ConfigError> {
    let mut map = HashMap::new();
    for entry in &args.resolve {
        let (host, ip) = entry.split_once(':').ok_or_else(|| ConfigError::Resolve {
            value: entry.clone(),
        })?;
        let host = host.to_ascii_lowercase();
        let ip: IpAddr = ip.parse().map_err(|_| ConfigError::Resolve {
            value: entry.clone(),
        })?;
        if !is_valid_host(&host) {
            return Err(ConfigError::Resolve {
                value: entry.clone(),
            });
        }
        map.insert(host, ip);
    }
    Ok(map)
}

/// Whether `host` is a syntactically valid hostname — ASCII letters, digits,
/// `-`, and `.` only — so it is safe to embed verbatim in the generated PAC
/// JavaScript, the browser URL, and the upstream `Host` header.
///
/// Underscores are intentionally rejected: they are not valid in DNS hostnames
/// and excluding them keeps the allowed set strictly safe for the contexts
/// above. A publisher host that needs `_` is out of scope for this dev tool.
fn is_valid_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
}

fn make_rule(
    from: &str,
    to: &str,
    rewrite_host: bool,
    plaintext: bool,
    insecure: bool,
) -> Result<Rule, ConfigError> {
    let from = from.to_ascii_lowercase();
    if !is_valid_host(&from) {
        return Err(ConfigError::InvalidFrom { value: from });
    }
    let to = Authority::parse(to, plaintext).map_err(|_| ConfigError::Rule)?;
    Rule::new(
        from,
        to,
        rewrite_host,
        plaintext,
        insecure,
        AddressPolicy::Dns,
    )
    .map_err(|_| ConfigError::Rule)
}

/// Resolves arguments into a [`ResolvedConfig`].
///
/// # Errors
///
/// Returns [`ConfigError`] on malformed rules, a malformed `--resolve` entry, an
/// invalid/forbidden listen address, malformed credentials, or an unknown
/// browser.
pub fn resolve(args: &ProxyArgs) -> Result<ResolvedConfig, Report<ConfigError>> {
    let mut rules = build_rules(args).map_err(Report::from)?;
    if rules.0.is_empty() {
        return Err(Report::new(ConfigError::NoRule));
    }

    let listen: SocketAddr = args
        .listen
        .parse()
        .change_context_lazy(|| ConfigError::Listen {
            value: args.listen.clone(),
        })?;
    let is_loopback = match listen.ip() {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => v6.is_loopback(),
    };
    if !is_loopback && !args.allow_non_loopback {
        return Err(Report::new(ConfigError::NonLoopback {
            value: args.listen.clone(),
        }));
    }

    let launch = match &args.launch {
        Some(raw) => Browser::parse_list(raw).map_err(Report::from)?,
        None => Vec::new(),
    };
    let chrome = resolve_chrome(args, &launch, listen).map_err(Report::from)?;

    let basic_auth = resolve_basic_auth(args).map_err(Report::from)?;
    // Injected Basic auth on a non-loopback bind would hand the developer's
    // upstream credentials to any client that can reach the proxy (a matched
    // CONNECT is MITM'd even off loopback). Refuse the combination.
    if !is_loopback && basic_auth.is_some() {
        return Err(Report::new(ConfigError::BasicAuthNonLoopback {
            value: args.listen.clone(),
        }));
    }
    if !is_loopback && args.forwarder_secret_file.is_some() {
        return Err(Report::new(ConfigError::ForwarderSecretNonLoopback));
    }
    let forwarder_secret = args
        .forwarder_secret_file
        .as_ref()
        .map(|path| {
            let raw = std::fs::read(path)
                .map_err(|_| ConfigError::ForwarderSecretFile { path: path.clone() })?;
            ForwarderSecret::parse(&raw)
        })
        .transpose()
        .map_err(Report::from)?;
    let ca_dir = ca_dir(args);
    let resolve = build_resolve(args).map_err(Report::from)?;

    for rule in &mut rules.0 {
        if let Some(address) = resolve.get(rule.to.host()) {
            rule.set_address_policy(AddressPolicy::Resolve(*address));
        }
    }

    if forwarder_upstream_warning_needed(&rules, forwarder_secret.as_ref()) {
        log::warn!(
            "--forwarder-secret-file token crosses a cleartext or unverified upstream connection \
             outside loopback; use verified TLS or a loopback destination"
        );
    }

    // A `--resolve HOST:IP` whose HOST matches no rule's TO host is almost
    // certainly a typo: the pin would silently never apply. Warn rather than
    // error, so a deliberate pin for a host reached indirectly still works.
    for host in resolve.keys() {
        if !rules.0.iter().any(|rule| rule.to.host() == host) {
            log::warn!(
                "--resolve {host}:… does not match any rule's TO host; the pin will not be used"
            );
        }
    }

    Ok(ResolvedConfig {
        rules,
        listen,
        allow_non_loopback: args.allow_non_loopback,
        launch,
        chrome,
        insecure: args.insecure,
        basic_auth,
        forwarder_secret,
        ca_dir,
        resolve,
        connect_timeout: std::time::Duration::from_secs(args.connect_timeout),
    })
}

/// Names an explicit Chrome option, preferring the directory flag when both are set.
pub(super) fn chrome_option_flag(args: &ProxyArgs) -> Option<&'static str> {
    if args.chrome_user_data_dir.is_some() {
        Some("--chrome-user-data-dir")
    } else if args.chrome_debug_port.is_some() {
        Some("--chrome-debug-port")
    } else {
        None
    }
}

/// Validates the Chrome-only options against `--launch` and `--listen`.
///
/// Side-effect free apart from read-only canonicalization: creating the
/// directory, checking its profile lock and probing the port happen in the
/// browser preflight, after every argument is known to be valid.
fn resolve_chrome(
    args: &ProxyArgs,
    launch: &[Browser],
    listen: SocketAddr,
) -> Result<ChromeLaunchOptions, ConfigError> {
    // Kept profiles without debugging navigate directly to the proxy over HTTP.
    // Chromium net/base/port_util.cc (kRestrictedPorts); 0 requests an OS port.
    const BLOCKED_HTTP_PORTS: &[u16] = &[
        1, 7, 9, 11, 13, 15, 17, 19, 20, 21, 22, 23, 25, 37, 42, 43, 53, 69, 77, 79, 87, 95, 101,
        102, 103, 104, 109, 110, 111, 113, 115, 117, 119, 123, 135, 137, 139, 143, 161, 179, 389,
        427, 465, 512, 513, 514, 515, 526, 530, 531, 532, 540, 548, 554, 556, 563, 587, 601, 636,
        989, 990, 993, 995, 1719, 1720, 1723, 2049, 3659, 4045, 5060, 5061, 6000, 6566, 6665, 6666,
        6667, 6668, 6669, 6697, 10080,
    ];

    if let Some(flag) = chrome_option_flag(args) {
        match launch
            .iter()
            .filter(|browser| **browser == Browser::Chrome)
            .count()
        {
            0 => return Err(ConfigError::ChromeOptionWithoutChrome { flag }),
            1 => {}
            _ => return Err(ConfigError::RepeatedStrictChrome),
        }
    }

    let user_data_dir = args
        .chrome_user_data_dir
        .as_deref()
        .map(|raw| {
            let path = std::path::absolute(raw).map_err(|_| ConfigError::ChromeUserDataDir {
                path: raw.to_string(),
            })?;
            if is_default_chrome_user_data_dir(&path, &default_chrome_user_data_dirs_from_env()) {
                return Err(ConfigError::ChromeDefaultUserDataDir {
                    path: path.display().to_string(),
                });
            }
            Ok(path)
        })
        .transpose()?;

    let debug_port = args.chrome_debug_port.map(ChromeDebugPort::from);
    if let Some(ChromeDebugPort::Fixed(port)) = debug_port
        && port.get() == listen.port()
    {
        return Err(ConfigError::ChromeDebugPortConflict { port: port.get() });
    }

    if user_data_dir.is_some()
        && debug_port.is_none()
        && BLOCKED_HTTP_PORTS.contains(&listen.port())
    {
        return Err(ConfigError::ChromeStartupPort {
            port: listen.port(),
        });
    }

    Ok(ChromeLaunchOptions {
        user_data_dir,
        debug_port,
    })
}

/// Default Chrome and Chromium user data directories on Linux.
///
/// Chrome reads `CHROME_CONFIG_HOME`, then `XDG_CONFIG_HOME`, then
/// `~/.config`. Check every candidate so a launch with a different environment
/// still cannot target a regular profile. Chrome also reads relative overrides.
#[cfg(target_os = "linux")]
fn default_chrome_user_data_dirs(
    env: impl Fn(&str) -> Option<std::ffi::OsString>,
    home: &Path,
) -> Vec<PathBuf> {
    let mut roots = vec![home.join(".config")];
    // base::Environment falls back to lowercase. Only CHROME_CONFIG_HOME
    // treats an empty value as a relative root (the working directory).
    let lookup = |key: &str| env(key).or_else(|| env(&key.to_ascii_lowercase()));
    if let Some(path) = lookup("CHROME_CONFIG_HOME") {
        roots.push(if path.is_empty() {
            PathBuf::from(".")
        } else {
            path.into()
        });
    }
    if let Some(path) = lookup("XDG_CONFIG_HOME").filter(|path| !path.is_empty()) {
        roots.push(path.into());
    }
    roots
        .iter()
        .filter_map(|root| std::path::absolute(root).ok())
        .flat_map(|root| {
            [
                "google-chrome",
                "google-chrome-beta",
                "google-chrome-unstable",
                "google-chrome-canary",
                "google-chrome-for-testing",
                "chromium",
            ]
            .map(|name| root.join(name))
        })
        .collect()
}

/// Default Chrome and Chromium user data directories on macOS.
#[cfg(target_os = "macos")]
fn default_chrome_user_data_dirs(
    _env: impl Fn(&str) -> Option<std::ffi::OsString>,
    home: &Path,
) -> Vec<PathBuf> {
    let support = home.join("Library").join("Application Support");
    [
        "Google/Chrome",
        "Google/Chrome Beta",
        "Google/Chrome Dev",
        "Google/Chrome Canary",
        "Google/Chrome for Testing",
        "Chromium",
    ]
    .map(|name| support.join(name))
    .into()
}

/// The default directories for the current user and environment.
pub(super) fn default_chrome_user_data_dirs_from_env() -> Vec<PathBuf> {
    directories::BaseDirs::new()
        .map(|dirs| default_chrome_user_data_dirs(|name| std::env::var_os(name), dirs.home_dir()))
        .unwrap_or_default()
}

/// Whether `path` names one of `defaults` after normalization.
pub(super) fn is_default_chrome_user_data_dir(path: &Path, defaults: &[PathBuf]) -> bool {
    let target = normalize_for_compare(path);
    defaults
        .iter()
        .any(|default| normalize_for_compare(default) == target)
}

/// Resolves symlinks so aliases of the same directory compare equal.
///
/// A missing directory canonicalizes its parent instead, because Chrome would
/// create a missing default directory and still treat it as the default.
fn normalize_for_compare(path: &Path) -> PathBuf {
    if let Ok(canonical) = path.canonicalize() {
        return canonical;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(parent) = parent.canonicalize()
    {
        return parent.join(name);
    }
    path.to_path_buf()
}

fn forwarder_upstream_warning_needed(
    rules: &RuleTable,
    forwarder_secret: Option<&ForwarderSecret>,
) -> bool {
    forwarder_secret.is_some() && rules.0.iter().any(|rule| {
        let key = rule.origin_key();
        let unprotected =
            key.transport() == Transport::Plaintext || key.verify_mode() == VerifyMode::Insecure;
        let loopback = match key.address_policy() {
            AddressPolicy::Resolve(address) => address.is_loopback(),
            AddressPolicy::Dns => {
                matches!(key.reference(), ReferenceIdentity::Ip(address) if address.is_loopback())
            }
        };
        unprotected && !loopback
    })
}

/// Credential precedence: `--basic-auth-file` > `--basic-auth`.
fn resolve_basic_auth(args: &ProxyArgs) -> Result<Option<BasicAuth>, ConfigError> {
    if let Some(path) = &args.basic_auth_file {
        let raw = std::fs::read_to_string(path)
            .map_err(|_| ConfigError::BasicAuthFile { path: path.clone() })?;
        // Strip only a trailing newline (the file's line terminator), not all
        // whitespace — a password may legitimately begin or end with a space.
        return Ok(Some(BasicAuth::parse(raw.trim_end_matches(['\r', '\n']))?));
    }
    match &args.basic_auth {
        Some(raw) => Ok(Some(BasicAuth::parse(raw)?)),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;
    use hyper::header::HeaderValue;
    use rustls::pki_types::ServerName;

    use super::*;
    use crate::commands::dev::proxy::rewrite::rewrite_for;
    use crate::commands::dev::proxy::upstream::key::{
        AddressPolicy, OriginKey, ReferenceIdentity, Transport, VerifyMode,
    };

    fn parse_args(argv: &[&str]) -> crate::commands::dev::proxy::ProxyArgs {
        try_parse_args(argv).expect("should parse proxy args")
    }

    fn try_parse_args(
        argv: &[&str],
    ) -> Result<crate::commands::dev::proxy::ProxyArgs, clap::Error> {
        #[derive(clap::Parser)]
        struct W {
            #[command(flatten)]
            a: crate::commands::dev::proxy::ProxyArgs,
        }
        W::try_parse_from(argv).map(|w| w.a)
    }

    #[test]
    fn forwarder_secret_configuration_validates_content_and_listener() {
        let dir = tempfile::tempdir().expect("should create temporary directory");
        let token = dir.path().join("token");
        let token_path = token.to_str().expect("should encode token path");
        let base = [
            "ts",
            "--map",
            "a.example.com=b.example.com",
            "--forwarder-secret-file",
            token_path,
        ];

        std::fs::write(&token, "example-forwarder-token-0123456789\n")
            .expect("should write valid token");
        assert!(
            resolve(&parse_args(&base)).is_ok(),
            "valid token file: should resolve"
        );
        let args = parse_args(&[
            "ts",
            "--map",
            "a.example.com=b.example.com",
            "--forwarder-secret-file",
            token_path,
            "--listen",
            "0.0.0.0:18080",
            "--allow-non-loopback",
        ]);
        let error = resolve(&args).expect_err("should reject credential injection off loopback");
        assert!(
            matches!(
                error.current_context(),
                ConfigError::ForwarderSecretNonLoopback
            ),
            "non-loopback: should reject credential injection before reading the file"
        );
        let args = parse_args(&["ts", "--map", "a.example.com=b.example.com"]);
        assert!(
            resolve(&args)
                .expect("should resolve default config")
                .forwarder_secret
                .is_none(),
            "should leave forwarding authentication disabled by default"
        );
        assert!(
            ForwarderSecret::parse(b"12345678901234567890123456789012").is_ok(),
            "should accept the minimum token length"
        );

        for (case, raw) in [
            ("empty", ""),
            ("short token", "example-short-token-0123456789"),
            ("31 bytes", "1234567890123456789012345678901"),
            ("trailing space", "example-forwarder-token-0123456789 "),
            ("leading space", " example-forwarder-token-0123456789"),
            ("two newlines", "example-forwarder-token-0123456789\n\n"),
            ("bare CR", "example-forwarder-token-0123456789\r"),
            ("second line", "example-forwarder-token-0123456789\nsecond"),
            ("non-ASCII", "example-forwarder-token-0123456789é"),
        ] {
            std::fs::write(&token, raw).expect("should write invalid token");
            let error = resolve(&parse_args(&base)).expect_err("should reject invalid token");
            if !raw.is_empty() {
                assert!(
                    !format!("{error:?}").contains(raw),
                    "{case}: should redact invalid token"
                );
            }
        }

        let path = dir.path().join("missing");
        let args = parse_args(&[
            "ts",
            "--map",
            "a.example.com=b.example.com",
            "--forwarder-secret-file",
            path.to_str().expect("should encode path"),
        ]);
        let error = resolve(&args).expect_err("should reject missing token file");
        assert!(
            matches!(
                error.current_context(),
                ConfigError::ForwarderSecretFile { .. }
            ),
            "should report file error"
        );
        assert!(
            error
                .to_string()
                .contains(path.to_str().expect("should encode missing token path")),
            "should identify the unreadable token file without disclosing token contents"
        );
    }

    #[test]
    fn forwarding_token_is_sensitive_and_debug_redacted() {
        for ending in ["", "\n", "\r\n"] {
            let raw = format!("example-forwarder-token-0123456789{ending}");
            let secret = ForwarderSecret::parse(raw.as_bytes()).expect("should accept token");
            assert!(
                secret.header_value().is_sensitive(),
                "should mark credential sensitive"
            );
            assert_eq!(
                secret.header_value(),
                "example-forwarder-token-0123456789",
                "should remove only line terminator"
            );
            assert!(
                !format!("{secret:?}").contains("example-forwarder"),
                "should redact wrapper Debug"
            );
            assert!(
                !format!("{:?}", secret.header_value()).contains("example-forwarder"),
                "should redact header Debug"
            );
        }
    }

    #[test]
    fn clap_applies_the_real_listen_default() {
        let args = parse_args(&["ts", "--rewrite-host"]);
        assert_eq!(
            args.listen,
            crate::commands::dev::proxy::DEFAULT_LISTEN,
            "should apply the real clap --listen default"
        );
    }

    #[test]
    fn resolved_rule_uses_from_unless_host_rewrite_is_requested() {
        let from = "www.example-publisher.com";
        for (case, argv, expected) in [
            (
                "single rule",
                &["ts", "--from", from, "--to", "to.edgecompute.app"][..],
                from,
            ),
            (
                "mapped rewrite",
                &[
                    "ts",
                    "--map",
                    "www.example-publisher.com=to.edgecompute.app",
                    "--rewrite-host",
                ],
                "to.edgecompute.app",
            ),
        ] {
            let config = resolve(&parse_args(argv)).expect("should resolve");
            let rule = config
                .rules
                .first_match(from)
                .expect("should build the configured rule");
            assert_eq!(
                rewrite_for(rule).host_header,
                expected,
                "{case}: should select the appropriate Host"
            );
            assert_eq!(
                rule.to.host(),
                "to.edgecompute.app",
                "{case}: should preserve the TO authority"
            );
        }
    }

    #[test]
    fn resolve_pins_host_to_ip() {
        for (case, mapping, pin, host, ip) in [
            (
                "mixed case IPv4",
                "www.example-publisher.com=ts.edgecompute.app",
                "TS.EdgeCompute.app:192.0.2.10",
                "ts.edgecompute.app",
                "192.0.2.10",
            ),
            (
                "IPv6",
                "a.example.com=b.edgecompute.app",
                "b.edgecompute.app:::1",
                "b.edgecompute.app",
                "::1",
            ),
        ] {
            let args = parse_args(&["ts", "--map", mapping, "--resolve", pin]);
            let config = resolve(&args).expect("should resolve");
            let expected = ip.parse().expect("should parse fixture IP");
            assert_eq!(
                config.resolve.get(host),
                Some(&expected),
                "{case}: should pin the complete IP to the normalized host"
            );
        }
        let args = parse_args(&[
            "ts",
            "--map",
            "a.example.com=b.edgecompute.app",
            "--resolve",
            "b.edgecompute.app:not-an-ip",
        ]);
        let error = resolve(&args).expect_err("should reject non-IP pin");
        assert!(
            matches!(error.current_context(), ConfigError::Resolve { .. }),
            "non-IP: should report a Resolve error"
        );
    }

    #[test]
    fn resolve_host_not_matching_any_rule_warns_but_succeeds() {
        let args = parse_args(&[
            "ts",
            "--map",
            "a.example.com=b.edgecompute.app",
            // A pin for a host that is no rule's TO is a likely typo: it should warn
            // (not error) and still be recorded.
            "--resolve",
            "typo.edgecompute.app:192.0.2.10",
        ]);
        let cfg = resolve(&args).expect("an unmatched --resolve host should warn, not error");
        assert!(
            cfg.resolve.contains_key("typo.edgecompute.app"),
            "the pin is recorded even when it matches no rule's TO host"
        );
    }

    #[test]
    fn map_value_must_be_from_equals_to() {
        let args = parse_args(&["ts", "--map", "not-a-map"]);
        assert!(resolve(&args).is_err(), "malformed --map errors");
        let args = parse_args(&["ts", "--map", "bad\"host=to.edgecompute.app"]);
        let error = resolve(&args).expect_err("should reject malformed FROM");
        assert!(
            matches!(error.current_context(), ConfigError::InvalidFrom { .. }),
            "invalid FROM: should report host validation error"
        );
    }

    #[test]
    fn basic_auth_on_non_loopback_listen_is_rejected() {
        // Injected Basic auth on a non-loopback bind would expose the upstream
        // credentials to any reachable network client.
        let args = parse_args(&[
            "ts",
            "--map",
            "a.example.com=b.edgecompute.app",
            "--listen",
            "0.0.0.0:18080",
            "--allow-non-loopback",
            "--basic-auth",
            "dev:secret",
        ]);
        let err =
            resolve(&args).expect_err("non-loopback listen with --basic-auth should be rejected");
        assert!(
            matches!(
                err.current_context(),
                ConfigError::BasicAuthNonLoopback { .. }
            ),
            "should be a BasicAuthNonLoopback error"
        );

        // The same non-loopback bind without credentials is allowed.
        let args = parse_args(&[
            "ts",
            "--map",
            "a.example.com=b.edgecompute.app",
            "--listen",
            "0.0.0.0:18080",
            "--allow-non-loopback",
        ]);
        assert!(
            resolve(&args).is_ok(),
            "non-loopback without --basic-auth is allowed"
        );
    }

    #[test]
    fn non_loopback_listen_requires_flag() {
        let args = parse_args(&[
            "ts",
            "--map",
            "a.example.com=b.edgecompute.app",
            "--listen",
            "0.0.0.0:18080",
        ]);
        assert!(
            resolve(&args).is_err(),
            "non-loopback without flag is rejected"
        );
        let args = parse_args(&[
            "ts",
            "--map",
            "a.example.com=b.edgecompute.app",
            "--listen",
            "0.0.0.0:18080",
            "--allow-non-loopback",
        ]);
        assert!(resolve(&args).is_ok(), "non-loopback allowed with flag");
    }

    #[test]
    fn basic_auth_header_is_base64() {
        let auth = BasicAuth::new("dev", "secret").expect("should build auth");
        assert_eq!(
            auth.header_value(),
            &HeaderValue::from_static("Basic ZGV2OnNlY3JldA=="),
            "Basic base64(user:pass)"
        );
        let debug = format!("{auth:?}");
        assert_eq!(debug, "BasicAuth([REDACTED])", "Debug should be redacted");
        assert!(!debug.contains("dev"), "Debug should not contain the user");
        assert!(
            !debug.contains("secret") && !debug.contains("ZGV2OnNlY3JldA=="),
            "Debug should not contain raw or encoded credentials"
        );
    }

    #[test]
    fn resolve_precomputes_typed_rule_identity_and_headers() {
        let args = parse_args(&[
            "ts",
            "--map",
            "www.example.com=TO.Example.com:8443",
            "--rewrite-host",
            "--insecure",
            "--resolve",
            "to.example.com:192.0.2.10",
        ]);

        let cfg = resolve(&args).expect("should resolve");
        let rule = cfg
            .rules
            .first_match("www.example.com")
            .expect("should find rule");
        let outcome = rewrite_for(rule);

        assert_eq!(
            outcome.host_header,
            HeaderValue::from_static("to.example.com:8443"),
            "should prevalidate upstream Host"
        );
        assert_eq!(
            outcome.orig_host,
            HeaderValue::from_static("www.example.com"),
            "should prevalidate forwarding host"
        );
        assert_eq!(
            outcome.sni,
            Some(ServerName::try_from("to.example.com").expect("should parse server name")),
            "should prevalidate normalized SNI"
        );
        assert_eq!(
            rule.origin_key(),
            &OriginKey::new(
                Transport::Tls,
                ReferenceIdentity::dns("to.example.com"),
                8443,
                VerifyMode::Insecure,
                AddressPolicy::Resolve("192.0.2.10".parse().expect("should parse pin")),
            ),
            "should precompute the complete transport identity"
        );
    }

    #[test]
    fn resolve_keeps_ip_reference_identities_http1_only() {
        let args = parse_args(&["ts", "--map", "www.example.com=127.0.0.1", "--rewrite-host"]);
        let cfg = resolve(&args).expect("should resolve");
        let rule = cfg
            .rules
            .first_match("www.example.com")
            .expect("should find rule");

        assert_eq!(
            rule.origin_key(),
            &OriginKey::new(
                Transport::Tls,
                ReferenceIdentity::ip("127.0.0.1".parse().expect("should parse IP")),
                443,
                VerifyMode::Secure,
                AddressPolicy::Dns,
            ),
            "IP identities should validate as IP and remain HTTP/1-only"
        );
        assert_eq!(
            rewrite_for(rule).sni,
            Some(ServerName::from(
                "127.0.0.1"
                    .parse::<IpAddr>()
                    .expect("should parse IP server name"),
            )),
            "TLS should use an IP server name rather than DNS SNI"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_rejects_safari_explicitly() {
        assert!(Browser::parse_list("safari").is_err());
        assert!(Browser::parse_list("chrome,safari").is_err());
    }

    #[test]
    fn browser_list_parses_all() {
        assert_eq!(
            Browser::parse_list("all").expect("parses"),
            vec![
                Browser::Chrome,
                Browser::Firefox,
                #[cfg(target_os = "macos")]
                Browser::Safari
            ]
        );
        assert_eq!(
            Browser::parse_list("firefox,chrome").expect("parses"),
            vec![Browser::Firefox, Browser::Chrome]
        );
        assert!(
            Browser::parse_list("netscape").is_err(),
            "unknown browser errors"
        );
    }

    #[test]
    fn basic_auth_file_missing_is_a_file_error() {
        let dir = tempfile::tempdir().expect("should create temp dir");
        let missing = dir.path().join("no-such-file.txt");

        let args = parse_args(&[
            "ts",
            "--map",
            "a.example.com=b.edgecompute.app",
            "--basic-auth-file",
            &missing.to_string_lossy(),
        ]);

        let err = resolve(&args).expect_err("should fail when file is missing");
        assert!(
            matches!(err.current_context(), ConfigError::BasicAuthFile { .. }),
            "should be a BasicAuthFile error, not BasicAuth"
        );
    }

    #[test]
    fn bare_invocation_is_rejected_at_parse_time() {
        // `arg_required_else_help` makes a fully-bare `ts` fail to parse at all,
        // before `resolve` (and its `NoRule` check) ever runs.
        let error = try_parse_args(&["ts"])
            .expect_err("a fully-bare invocation should short-circuit to help");
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand,
            "should short-circuit to help rather than reaching resolve"
        );
    }

    #[test]
    fn no_rule_passed_is_a_no_rule_error() {
        // An invocation with some other flag but no rule still reaches
        // `resolve`: `arg_required_else_help` only rejects a fully-bare `ts`.
        let args = parse_args(&["ts", "--insecure"]);
        let err = resolve(&args).expect_err("should error when no rule is passed");
        assert!(
            matches!(err.current_context(), ConfigError::NoRule),
            "should be a NoRule error when no --map/-f/-t is given"
        );
    }

    fn resolve_chrome_argv(extra: &[&str]) -> Result<ResolvedConfig, Report<ConfigError>> {
        let mut argv = vec!["ts", "--map", "a.example.com=b.example.com"];
        argv.extend_from_slice(extra);
        resolve(&parse_args(&argv))
    }

    #[test]
    fn chrome_options_require_chrome_in_launch() {
        for launch in [&[][..], &["--launch", "firefox"][..]] {
            for (option, flag) in [
                (
                    ["--chrome-user-data-dir", "/tmp/ts-chrome"],
                    "--chrome-user-data-dir",
                ),
                (["--chrome-debug-port", "9222"], "--chrome-debug-port"),
            ] {
                let mut extra = launch.to_vec();
                extra.extend_from_slice(&option);
                let err = resolve_chrome_argv(&extra)
                    .expect_err("should reject a Chrome option without --launch chrome");
                assert!(
                    matches!(
                        err.current_context(),
                        ConfigError::ChromeOptionWithoutChrome { flag: named } if *named == flag
                    ),
                    "should name {flag} for launch {launch:?}, got {:?}",
                    err.current_context()
                );
            }
        }
    }

    #[test]
    fn both_chrome_options_without_chrome_name_the_user_data_dir_first() {
        let err = resolve_chrome_argv(&[
            "--chrome-debug-port",
            "9222",
            "--chrome-user-data-dir",
            "/tmp/ts-chrome",
        ])
        .expect_err("should reject Chrome options without --launch chrome");
        assert!(
            matches!(
                err.current_context(),
                ConfigError::ChromeOptionWithoutChrome {
                    flag: "--chrome-user-data-dir"
                }
            ),
            "should name --chrome-user-data-dir, got {:?}",
            err.current_context()
        );
    }

    #[test]
    fn chrome_options_are_accepted_with_any_launch_list_that_includes_chrome() {
        for launch in ["chrome", "all", "firefox,chrome"] {
            let cfg = resolve_chrome_argv(&[
                "--launch",
                launch,
                "--chrome-user-data-dir",
                "/tmp/ts-chrome-profile",
                "--chrome-debug-port",
                "9222",
            ])
            .expect("should accept Chrome options");
            assert_eq!(
                cfg.chrome,
                ChromeLaunchOptions {
                    user_data_dir: Some(PathBuf::from("/tmp/ts-chrome-profile")),
                    debug_port: Some(ChromeDebugPort::from(9222)),
                },
                "should resolve both options for --launch {launch}"
            );
            assert!(cfg.chrome.is_strict(), "explicit options should be strict");
        }
    }

    #[test]
    fn repeated_chrome_is_rejected_only_for_strict_launch() {
        let cfg = resolve_chrome_argv(&["--launch", "chrome,chrome"])
            .expect("should preserve the legacy launch list");
        assert_eq!(
            cfg.launch,
            [Browser::Chrome, Browser::Chrome],
            "should keep the legacy entries"
        );

        let error = resolve_chrome_argv(&[
            "--launch",
            "chrome,firefox,chrome",
            "--chrome-debug-port",
            "0",
        ])
        .expect_err("should reject a repeated strict Chrome launch");
        assert!(
            matches!(error.current_context(), ConfigError::RepeatedStrictChrome),
            "should explain why Chrome cannot be repeated"
        );
    }

    #[test]
    fn chrome_options_default_to_temporary_warn_only_launch() {
        let cfg = resolve_chrome_argv(&["--launch", "chrome"]).expect("should resolve");
        assert_eq!(
            cfg.chrome,
            ChromeLaunchOptions::default(),
            "should leave Chrome options empty"
        );
        assert!(
            !cfg.chrome.is_strict(),
            "no Chrome options should keep warn-only launch"
        );
    }

    #[test]
    fn relative_chrome_user_data_dir_resolves_against_the_working_directory() {
        let cfg = resolve_chrome_argv(&[
            "--launch",
            "chrome",
            "--chrome-user-data-dir",
            "ts-chrome-profiles/example",
        ])
        .expect("should accept a relative directory");
        let expected = std::env::current_dir()
            .expect("should read working directory")
            .join("ts-chrome-profiles/example");
        assert_eq!(
            cfg.chrome.user_data_dir,
            Some(expected),
            "should resolve against the working directory"
        );
    }

    #[test]
    fn empty_chrome_user_data_dir_is_rejected() {
        let err = resolve_chrome_argv(&["--launch", "chrome", "--chrome-user-data-dir", ""])
            .expect_err("should reject an empty directory");
        assert!(
            matches!(err.current_context(), ConfigError::ChromeUserDataDir { .. }),
            "got {:?}",
            err.current_context()
        );
    }

    #[test]
    fn chrome_debug_port_must_differ_from_the_listen_port() {
        let err = resolve_chrome_argv(&["--launch", "chrome", "--chrome-debug-port", "18080"])
            .expect_err("should reject the default listen port");
        assert!(
            matches!(
                err.current_context(),
                ConfigError::ChromeDebugPortConflict { port: 18080 }
            ),
            "got {:?}",
            err.current_context()
        );

        let cfg = resolve_chrome_argv(&[
            "--launch",
            "chrome",
            "--listen",
            "127.0.0.1:0",
            "--chrome-debug-port",
            "0",
        ])
        .expect("should accept port 0 for both");
        assert_eq!(
            cfg.chrome.debug_port,
            Some(ChromeDebugPort::Auto),
            "should select an automatic port"
        );
    }

    #[test]
    fn chrome_restricted_ports_only_block_profile_startup_navigation() {
        let args = [
            "--launch",
            "chrome",
            "--listen",
            "127.0.0.1:6000",
            "--chrome-user-data-dir",
            "test-profile",
        ];
        let err = resolve_chrome_argv(&args).expect_err("Chrome should refuse HTTP on port 6000");
        assert!(
            err.current_context().to_string().contains("6000"),
            "should name the port"
        );
        resolve_chrome_argv(&args[..4]).expect("plain launch needs no startup page");
        let mut debug = args.to_vec();
        debug.extend(["--chrome-debug-port", "0"]);
        resolve_chrome_argv(&debug).expect("debugging uses the DevTools announcement");
    }

    #[test]
    fn chrome_debug_port_rejects_values_above_u16_at_parse_time() {
        assert!(
            try_parse_args(&[
                "ts",
                "--map",
                "a.example.com=b.example.com",
                "--chrome-debug-port",
                "65536",
            ])
            .is_err(),
            "should reject an out-of-range port"
        );
    }

    #[test]
    fn resolve_rejects_the_platform_default_chrome_user_data_dir() {
        let defaults = default_chrome_user_data_dirs_from_env();
        let default = defaults
            .first()
            .expect("should list platform default directories");
        let err = resolve_chrome_argv(&[
            "--launch",
            "chrome",
            "--chrome-user-data-dir",
            default.to_str().expect("should encode default directory"),
        ])
        .expect_err("should reject the default user data directory");
        assert!(
            matches!(
                err.current_context(),
                ConfigError::ChromeDefaultUserDataDir { .. }
            ),
            "got {:?}",
            err.current_context()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_default_chrome_dirs_cover_home_and_absolute_config_overrides() {
        let env = |name: &str| match name {
            "CHROME_CONFIG_HOME" => Some("/chrome-config".into()),
            "XDG_CONFIG_HOME" => Some("/xdg-config".into()),
            _ => None,
        };
        let dirs = default_chrome_user_data_dirs(env, Path::new("/home/tester"));
        for expected in [
            "/home/tester/.config/google-chrome",
            "/home/tester/.config/google-chrome-beta",
            "/home/tester/.config/google-chrome-unstable",
            "/home/tester/.config/google-chrome-canary",
            "/home/tester/.config/google-chrome-for-testing",
            "/home/tester/.config/chromium",
            "/chrome-config/google-chrome",
            "/chrome-config/chromium",
            "/xdg-config/google-chrome",
            "/xdg-config/chromium",
        ] {
            assert!(
                dirs.contains(&PathBuf::from(expected)),
                "should list {expected}, got {dirs:?}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_default_chrome_dirs_include_lowercase_and_empty_config_roots() {
        let cwd = std::env::current_dir().expect("should read working directory");
        for (name, value, root) in [
            ("chrome_config_home", "/other", Path::new("/other")),
            ("xdg_config_home", "/lower", Path::new("/lower")),
            ("CHROME_CONFIG_HOME", "", cwd.as_path()),
        ] {
            let dirs = default_chrome_user_data_dirs(
                |key| (key == name).then(|| value.into()),
                Path::new("/home/tester"),
            );
            assert!(
                dirs.contains(&root.join("google-chrome")),
                "should protect Chrome's default for {name}={value:?}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_default_chrome_dirs_resolve_relative_config_overrides() {
        let env = |name: &str| match name {
            "CHROME_CONFIG_HOME" => Some("relative-config".into()),
            "XDG_CONFIG_HOME" => Some("".into()),
            _ => None,
        };
        let dirs = default_chrome_user_data_dirs(env, Path::new("/home/tester"));
        let relative = std::env::current_dir()
            .expect("should read the working directory")
            .join("relative-config/google-chrome-canary");
        assert!(
            dirs.contains(&relative),
            "should include defaults under the relative root"
        );
        assert_eq!(dirs.len(), 12, "should skip the empty override");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_default_chrome_dirs_live_under_application_support() {
        let dirs = default_chrome_user_data_dirs(|_| None, Path::new("/Users/tester"));
        for expected in [
            "/Users/tester/Library/Application Support/Google/Chrome",
            "/Users/tester/Library/Application Support/Google/Chrome Beta",
            "/Users/tester/Library/Application Support/Google/Chrome Dev",
            "/Users/tester/Library/Application Support/Google/Chrome Canary",
            "/Users/tester/Library/Application Support/Google/Chrome for Testing",
            "/Users/tester/Library/Application Support/Chromium",
        ] {
            assert!(
                dirs.contains(&PathBuf::from(expected)),
                "should list {expected}, got {dirs:?}"
            );
        }
    }

    #[test]
    fn default_chrome_dir_matching_follows_symlinks_and_missing_leaves() {
        let root = tempfile::tempdir().expect("should create temp dir");
        let config = root.path().join("config");
        let existing = config.join("google-chrome");
        std::fs::create_dir_all(&existing).expect("should create default dir");
        let missing = config.join("chromium");
        let defaults = vec![existing.clone(), missing.clone()];

        let link = root.path().join("link-to-default");
        std::os::unix::fs::symlink(&existing, &link).expect("should create symlink");
        assert!(
            is_default_chrome_user_data_dir(&link, &defaults),
            "a symlink to a default directory should match"
        );

        let config_link = root.path().join("config-link");
        std::os::unix::fs::symlink(&config, &config_link).expect("should create symlink");
        assert!(
            is_default_chrome_user_data_dir(&config_link.join("chromium"), &defaults),
            "a missing default reached through a symlinked parent should match"
        );
        assert!(
            is_default_chrome_user_data_dir(&missing, &defaults),
            "a default directory that does not exist yet should match"
        );
        assert!(
            !is_default_chrome_user_data_dir(&config.join("ts-test-profile"), &defaults),
            "a dedicated directory should not match"
        );
    }
}
