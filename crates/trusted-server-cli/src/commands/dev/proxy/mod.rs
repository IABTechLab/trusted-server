pub mod browser;
pub mod ca;
pub mod config;
pub mod metrics;
pub mod prefixed_io;
pub mod rewrite;
pub mod server;
mod trust;
pub mod upstream;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use error_stack::{Report, ResultExt as _};
use tokio::signal::unix::{Signal, SignalKind, signal};

use crate::output;

pub struct ProxyState {
    pub config: Arc<config::ResolvedConfig>,
    pub upstream: upstream::UpstreamClient,
    pub metrics: Arc<metrics::ProxyMetrics>,
    chrome_startup: Option<browser::ChromeStartupPage>,
}

impl ProxyState {
    #[must_use]
    pub fn new(config: Arc<config::ResolvedConfig>) -> Arc<Self> {
        Self::with_upstream_options(config, upstream::UpstreamOptions::default())
    }

    #[must_use]
    pub fn with_upstream_options(
        config: Arc<config::ResolvedConfig>,
        options: upstream::UpstreamOptions,
    ) -> Arc<Self> {
        let metrics = Arc::new(metrics::ProxyMetrics::default());
        Arc::new(Self {
            chrome_startup: browser::ChromeStartupPage::for_options(&config.chrome),
            upstream: upstream::UpstreamClient::with_options(
                Arc::clone(&metrics),
                config.connect_timeout,
                options,
            ),
            config,
            metrics,
        })
    }
}

/// Errors surfaced by `ts dev proxy`.
#[derive(Debug, derive_more::Display)]
pub enum ProxyError {
    /// A rewrite rule could not be parsed or resolved.
    #[display("invalid rule configuration")]
    Config,
    /// The local certificate authority could not be loaded or generated.
    #[display("certificate authority error")]
    CertAuthority,
    /// The proxy server failed to start or run.
    #[display("proxy server error")]
    Server,
    /// A browser could not be launched or configured.
    #[display("browser orchestration error")]
    Browser,
}

impl core::error::Error for ProxyError {}

async fn finish_interrupted_run<Restore, Stop, Drain>(
    restore_system_proxy: Restore,
    stop_accept_loop: Stop,
    drain_manager: Drain,
) where
    Restore: FnOnce(),
    Stop: FnOnce(),
    Drain: std::future::Future<Output = ()>,
{
    restore_system_proxy();
    stop_accept_loop();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), drain_manager).await;
}

fn interrupt_signal() -> Result<Signal, Report<ProxyError>> {
    signal(SignalKind::interrupt()).change_context(ProxyError::Server)
}

/// Default `--listen` address, shared with the `config` tests so they cannot
/// silently drift from the real default.
pub(crate) const DEFAULT_LISTEN: &str = "127.0.0.1:18080";

/// `ts dev proxy [OPTIONS]` — see the design spec §4.
#[derive(Debug, clap::Args)]
#[command(arg_required_else_help = true)]
pub struct ProxyArgs {
    /// Rewrite rule `FROM=TO` (repeatable).
    #[arg(long = "map", value_name = "FROM=TO")]
    pub map: Vec<String>,

    /// Shorthand single-rule FROM (pairs with `--to`).
    #[arg(short = 'f', long = "from", value_name = "HOST")]
    pub from: Option<String>,

    /// Shorthand single-rule TO (`HOST[:PORT]`; pairs with `--from`). Keep this a
    /// hostname so the TLS SNI and certificate stay valid; to reach a specific
    /// server by address, pin it with `--resolve` instead of using a bare IP.
    #[arg(short = 't', long = "to", value_name = "HOST[:PORT]")]
    pub to: Option<String>,

    /// Proxy listen address. Non-loopback requires `--allow-non-loopback`.
    #[arg(long, value_name = "ADDR", default_value = DEFAULT_LISTEN)]
    pub listen: String,

    /// Permit binding a non-loopback `--listen` (disables blind tunnel/forward).
    #[arg(long)]
    pub allow_non_loopback: bool,

    /// Browsers to launch + configure (comma list or `all`).
    #[arg(long, value_name = "LIST")]
    pub launch: Option<String>,

    /// Use DIR as Chrome's user data directory and keep it after Chrome exits.
    /// Requires `--launch` with chrome. Must not be a default Chrome directory.
    #[arg(long, value_name = "DIR")]
    pub chrome_user_data_dir: Option<String>,

    /// Open Chrome's remote debugging port on 127.0.0.1:PORT (0 picks a free
    /// port). Requires `--launch` with chrome. Any local process can then control
    /// the browser; use only with dedicated test profiles.
    #[arg(long, value_name = "PORT")]
    pub chrome_debug_port: Option<u16>,

    /// Send `Host: <TO>` upstream instead of the default `<FROM>`. The TLS SNI is
    /// always the `--to` host; to reach a specific server by address, pin it with
    /// `--resolve` rather than changing the host here.
    #[arg(long)]
    pub rewrite_host: bool,

    /// Pin a host's upstream connection to an address instead of using DNS
    /// (repeatable; like curl's `--resolve`). Keeps `--to` a hostname — so SNI
    /// and the certificate stay valid — while the socket dials the given IP.
    /// Format: `HOST:IP` (e.g. `ts.example.com:192.0.2.10`).
    #[arg(long = "resolve", value_name = "HOST:IP")]
    pub resolve: Vec<String>,

    /// Inject `Authorization: Basic …` (convenience only — visible in `ps`).
    #[arg(long, value_name = "USER:PASS")]
    pub basic_auth: Option<String>,

    /// Read `USER:PASS` from a file (preferred over `--basic-auth`).
    #[arg(long, value_name = "PATH")]
    pub basic_auth_file: Option<String>,

    /// Read the Trusted Server forwarding token from a file (loopback only).
    #[arg(long, value_name = "PATH")]
    pub forwarder_secret_file: Option<String>,

    /// Skip upstream certificate verification.
    #[arg(long)]
    pub insecure: bool,

    /// Connect to upstream over plaintext HTTP.
    #[arg(long)]
    pub upstream_plaintext: bool,

    /// Directory holding the per-machine CA cert/key.
    #[arg(long, value_name = "PATH")]
    pub ca_dir: Option<String>,

    /// Upstream connect timeout, in seconds. A black-holed upstream (easy to hit
    /// with a wrong `--resolve` pin) fails fast into a `502` instead of stalling
    /// the browser tab until the OS TCP timeout.
    #[arg(long, value_name = "SECONDS", default_value_t = 10)]
    pub connect_timeout: u64,

    /// Optional nested subcommand (`ts dev proxy ca …`). When absent, the proxy
    /// runs with the options above.
    #[command(subcommand)]
    pub command: Option<ProxySub>,
}

/// Nested `ts dev proxy <sub>` commands. A single `ca` wrapper gives the
/// **two-level** path `ts dev proxy ca <action>` required by spec §4.2 — a bare
/// `#[command(subcommand)] CaCommand` would have produced `ts dev proxy install`.
#[derive(Debug, clap::Subcommand)]
pub enum ProxySub {
    /// Manage the per-machine dev CA.
    Ca {
        #[command(subcommand)]
        action: CaCommand,
    },
}

/// `ts dev proxy ca …` companion actions (spec §4.2).
#[derive(Debug, clap::Subcommand)]
pub enum CaCommand {
    /// Print the per-machine CA certificate path.
    Path,
    /// Trust the CA in the macOS login keychain or Linux user NSS database.
    Install,
    /// Remove managed browser trust for the CA.
    Uninstall,
    /// Regenerate the per-machine CA (invalidates prior trust).
    Regenerate,
}

/// Runs `ts dev proxy`.
///
/// # Errors
///
/// Returns [`ProxyError`] if configuration, the CA, the server, or browser
/// orchestration fails.
pub fn run(args: &ProxyArgs) -> core::result::Result<(), error_stack::Report<ProxyError>> {
    // CA subcommands need only the CA directory — handle them before rule resolution.
    if let Some(ProxySub::Ca { action }) = &args.command {
        if let Some(flag) = config::chrome_option_flag(args) {
            return Err(
                Report::new(config::ConfigError::ChromeOptionWithCa { flag })
                    .change_context(ProxyError::Config),
            );
        }
        let ca_dir = config::ca_dir(args);
        let _lock = trust::lock(&ca_dir).change_context(ProxyError::CertAuthority)?;
        let cert_path = ca::CertAuthority::cert_path(&ca_dir);
        match action {
            CaCommand::Path => {
                // Ensure the CA exists so the printed path points at a real file.
                trust::ensure_can_generate(&ca_dir).change_context(ProxyError::CertAuthority)?;
                ca::CertAuthority::load_or_generate(&ca_dir)
                    .change_context(ProxyError::CertAuthority)?;
                output::info(&cert_path.display().to_string());
            }
            CaCommand::Install => {
                // A fresh machine has no CA yet — generate before trusting it.
                trust::ensure_can_generate(&ca_dir).change_context(ProxyError::CertAuthority)?;
                ca::CertAuthority::load_or_generate(&ca_dir)
                    .change_context(ProxyError::CertAuthority)?;
                trust::install(&ca_dir, &cert_path).change_context(ProxyError::CertAuthority)?;
            }
            CaCommand::Uninstall => {
                trust::uninstall(&ca_dir).change_context(ProxyError::CertAuthority)?;
            }
            CaCommand::Regenerate => {
                // Fail closed before touching either file if persistent revocation fails.
                trust::uninstall(&ca_dir).change_context(ProxyError::CertAuthority)?;
                // Delete the old cert/key BEFORE regenerating. `load_or_generate`
                // reloads any existing pair, so a silently-ignored delete failure
                // would leave the old key in use while we print "regenerated" —
                // breaking the invalidates-prior-trust promise. Treat already-absent
                // as success; abort on any other removal error.
                for path in [&cert_path, &ca_dir.join("ca-key.pem")] {
                    match std::fs::remove_file(path) {
                        Ok(()) => {}
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                        Err(err) => {
                            return Err(error_stack::Report::new(ProxyError::CertAuthority)
                                .attach(format!(
                                    "could not remove old CA file {} during regenerate ({err}); \
                                     aborting so the stale key is not silently reused",
                                    path.display()
                                )));
                        }
                    }
                }
                trust::ensure_can_generate(&ca_dir).change_context(ProxyError::CertAuthority)?;
                ca::CertAuthority::load_or_generate(&ca_dir)
                    .change_context(ProxyError::CertAuthority)?;
                output::info("regenerated CA — re-run `ca install` to trust it");
            }
        }
        return Ok(());
    }

    // Resolve rules BEFORE recovering leftover Safari proxy state: an
    // invocation with no usable rule must fail without touching system proxy
    // state or attempting sudo. Tradeoff: a proxy stranded by a previously
    // hard-killed run stays stranded until the next run with a valid config,
    // which restores it here before anything else starts. `resolve` only
    // validates arguments (and reads `--basic-auth-file`); it neither reads
    // nor changes system proxy state, so it is safe to run first.
    let mut cfg = config::resolve(args).change_context(ProxyError::Config)?;

    // Explicit Chrome options fail here, before system proxy recovery, CA
    // loading and the bind, so a bad profile or port has no side effects.
    cfg.chrome = browser::chrome_preflight(&cfg.chrome)?;

    crate::tls::install_crypto_provider();

    // Non-interactive so an unrelated startup never blocks on a sudo password
    // prompt.
    browser::restore_system_proxy_if_pending(&cfg.ca_dir, false);

    let ca = {
        let _lock = trust::lock(&cfg.ca_dir).change_context(ProxyError::CertAuthority)?;
        trust::ensure_can_generate(&cfg.ca_dir).change_context(ProxyError::CertAuthority)?;
        Arc::new(
            ca::CertAuthority::load_or_generate(&cfg.ca_dir)
                .change_context(ProxyError::CertAuthority)?,
        )
    };

    // `--insecure` disables all upstream TLS verification — make it loud.
    if cfg.insecure {
        output::warn("--insecure: upstream TLS verification is DISABLED for all upstreams");
    }

    let runtime = tokio::runtime::Runtime::new().change_context(ProxyError::Server)?;
    runtime.block_on(async move {
        // Bind first: the port is open and connections queue before we launch
        // browsers. Binding also resolves an ephemeral `--listen …:0` to the real
        // OS-assigned port, which the PAC and browser launch below must point at —
        // so update `cfg.listen` to the bound address before generating either.
        let listener = server::bind(cfg.listen)
            .await
            .change_context(ProxyError::Server)?;
        cfg.listen = listener.local_addr().change_context(ProxyError::Server)?;
        let cfg = Arc::new(cfg);
        let state = ProxyState::new(Arc::clone(&cfg));
        for rule in &cfg.rules.0 {
            if ca.is_cached(&rule.from) {
                continue;
            }
            let started = tokio::time::Instant::now();
            ca.server_config(&rule.from)
                .change_context(ProxyError::CertAuthority)?;
            state.metrics.record_ca_miss(started.elapsed(), false);
        }
        let pac: Arc<str> = Arc::from(browser::generate_pac(&cfg.rules, cfg.listen).as_str());
        // Only strict Chrome startup needs early SIGINT handling. Keep the
        // subscription through serving so a queued interrupt cannot be lost.
        let mut interrupts = cfg.chrome.is_strict().then(interrupt_signal).transpose()?;
        output::info(&format!("ts dev proxy listening on {}", cfg.listen));
        let mut server = tokio::spawn(server::serve_on_with_state(
            listener,
            Arc::clone(&state),
            Arc::clone(&ca),
            Arc::clone(&pac),
        ));

        if !cfg.launch.is_empty() {
            // Browser launch spawns processes (blocking) — keep it off the reactor thread.
            let launch_state = Arc::clone(&state);
            let cancel = Arc::new(AtomicBool::new(false));
            let launch_cancel = Arc::clone(&cancel);
            let mut launch =
                tokio::task::spawn_blocking(move || browser::launch(&launch_state, &launch_cancel));
            // A strict Chrome launch can wait up to a minute for the browser, so
            // handle Ctrl-C here too, not only once the launch is done.
            let launched = if let Some(interrupts) = &mut interrupts {
                tokio::select! {
                    biased;
                    _ = interrupts.recv() => {
                        // Let any in-flight browser setup finish (or Chrome's
                        // readiness wait cancel) before restoring the proxy.
                        cancel.store(true, Ordering::SeqCst);
                        let _ = launch.await;
                        finish_interrupted_run(
                            || browser::restore_system_proxy_if_pending(&cfg.ca_dir, true),
                            || server.abort(),
                            state.upstream.shutdown(),
                        )
                        .await;
                        log::debug!("{}", state.metrics.debug_summary());
                        return Ok(());
                    }
                    result = &mut launch => result,
                }
            } else {
                launch.await
            };
            if let Err(report) = launched
                .change_context(ProxyError::Browser)
                .and_then(|result| result)
            {
                // A fatal Chrome failure can follow a Safari launch in the same
                // `--launch` list; restore the system proxy before exiting.
                finish_interrupted_run(
                    || browser::restore_system_proxy_if_pending(&cfg.ca_dir, true),
                    || server.abort(),
                    state.upstream.shutdown(),
                )
                .await;
                return Err(report);
            }
        }

        // Race the server against Ctrl-C.  On clean interrupt, restore any
        // system proxy state that was changed for Safari before exiting.
        let mut interrupts = match interrupts {
            Some(interrupts) => interrupts,
            None => interrupt_signal()?,
        };
        tokio::select! {
            result = &mut server => result.change_context(ProxyError::Server)?,
            _ = interrupts.recv() => {
                // Interactive: the cached sudo credential may have expired during
                // a long run, so allow `sudo networksetup` to prompt for it.
                finish_interrupted_run(
                    || browser::restore_system_proxy_if_pending(&cfg.ca_dir, true),
                    || server.abort(),
                    state.upstream.shutdown(),
                ).await;
                log::debug!("{}", state.metrics.debug_summary());
                Ok(())
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll};

    use super::*;

    struct DrainProbe {
        events: Arc<Mutex<Vec<&'static str>>>,
        recorded: bool,
    }

    impl std::future::Future for DrainProbe {
        type Output = ();

        fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
            if !self.recorded {
                self.events
                    .lock()
                    .expect("should lock shutdown events")
                    .push("drain");
                self.recorded = true;
            }
            Poll::Pending
        }
    }

    #[tokio::test(start_paused = true)]
    async fn interrupt_cleanup_restores_then_stops_then_bounds_drain() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let started = tokio::time::Instant::now();
        finish_interrupted_run(
            {
                let events = Arc::clone(&events);
                move || {
                    events
                        .lock()
                        .expect("should lock shutdown events")
                        .push("restore");
                }
            },
            {
                let events = Arc::clone(&events);
                move || {
                    events
                        .lock()
                        .expect("should lock shutdown events")
                        .push("stop");
                }
            },
            DrainProbe {
                events: Arc::clone(&events),
                recorded: false,
            },
        )
        .await;

        assert_eq!(
            *events.lock().expect("should lock shutdown events"),
            ["restore", "stop", "drain"]
        );
        assert_eq!(started.elapsed(), std::time::Duration::from_secs(2));
    }

    #[test]
    fn no_rule_fails_before_touching_pending_system_proxy_restore() {
        #[derive(clap::Parser)]
        struct W {
            #[command(flatten)]
            a: ProxyArgs,
        }

        // A malformed restore file (no service name) is deleted by
        // `restore_system_proxy_if_pending` without running `networksetup`, so
        // whether it survives shows whether the restore ran, without touching
        // the real system proxy.
        let dir = tempfile::tempdir().expect("should create temp dir");
        let restore_path = dir.path().join(browser::SAFARI_RESTORE_FILE);
        std::fs::write(&restore_path, "\nhttp://127.0.0.1:18080/proxy.pac\noff\n")
            .expect("should write restore file");
        let ca_dir = dir.path().to_string_lossy().into_owned();
        let args = <W as clap::Parser>::try_parse_from(["ts", "--insecure", "--ca-dir", &ca_dir])
            .expect("should parse proxy args")
            .a;

        let err = run(&args).expect_err("should fail without a rewrite rule");

        assert!(
            matches!(err.current_context(), ProxyError::Config),
            "should fail with a config error"
        );
        assert!(
            restore_path.exists(),
            "should fail before attempting to restore the system proxy"
        );
    }
}
