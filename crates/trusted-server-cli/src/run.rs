use std::process;
use std::sync::LazyLock;

use clap::{Parser, Subcommand};
use edgezero_cli::args::{
    ActiveVersionArgs, AuthArgs, BuildArgs, ConfigDiffArgs, ConfigGcArgs, ConfigPushArgs,
    ConfigValidateArgs, DeployArgs, HealthcheckArgs, ProvisionArgs, RollbackArgs, ServeArgs,
};
use trusted_server_core::constants::TS_GIT_VERSION;

use crate::checked_app_config::{
    AdapterSupport, CheckedAppConfig, NoMtlsAppConfig, ProviderlessAppConfig, adapter_support,
};
use crate::commands::audit::{AuditArgs, run_audit};
use crate::commands::config::ad_templates::{AdTemplatesCommand, run_ad_templates};
use crate::commands::config::init::{ConfigInitArgs, run_config_init};
use crate::commands::config::proxy::{ProxyCommand, run_proxy};
use crate::commands::pbs::{self, PbsArgs};
use crate::prebid_bundle::{PrebidBundleArgs, run_bundle};

// Labels the fields so the package version is not read as the release tag.
static VERSION_TEXT: LazyLock<String> = LazyLock::new(|| version_text(TS_GIT_VERSION));

fn version_text(source: Option<&str>) -> String {
    format!(
        "package={} source={} target={} variant=default",
        env!("CARGO_PKG_VERSION"),
        source.unwrap_or("unknown"),
        env!("TRUSTED_SERVER__BUILD_TARGET"),
    )
}

#[derive(Debug, Parser)]
#[command(name = "ts", version = VERSION_TEXT.as_str(), about = "Trusted Server CLI")]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Print the currently active deployment version for a target adapter.
    ActiveVersion(ActiveVersionArgs),
    /// Browser-backed page and ad-template audits.
    Audit(Box<AuditArgs>),
    /// Sign in / out / status against an `EdgeZero` adapter.
    Auth(AuthArgs),
    /// Build the project for a target adapter.
    Build(BuildArgs),
    /// Shared template cache commands.
    #[command(subcommand)]
    Cache(crate::commands::cache::CacheCommand),
    /// Trusted Server app-config commands.
    #[command(subcommand)]
    Config(ConfigCommand),
    /// Deploy the project through a target adapter.
    Deploy(DeployArgs),
    /// Edge Cookie identity diagnostics through a deployed service's admin routes.
    #[command(subcommand)]
    Ec(crate::commands::ec::EcCommand),
    /// Probe a deployed version until it reports healthy.
    Healthcheck(HealthcheckArgs),
    /// Rotate, deactivate, list and verify a deployed service's request-signing keys.
    #[command(subcommand)]
    Keys(crate::commands::keys::KeysCommand),
    /// Trusted Server Prebid commands.
    Prebid(PrebidArgs),
    /// Provision platform resources through a target adapter.
    Provision(ProvisionArgs),
    /// Roll a service back to a previously active deployment version.
    Rollback(RollbackArgs),
    /// Serve the project locally through a target adapter.
    ///
    /// For Axum, first run `ts config push --adapter axum --local`, then export
    /// `EDGEZERO__ADAPTER__CONFIG_DIR` pointing at the manifest's `.edgezero`
    /// directory, a writable `EDGEZERO__ADAPTER__DATA_DIR`, and the referenced
    /// `EDGEZERO__SECRETS__*` values in the same shell. This command inherits
    /// those inputs and runs the manifest's serve command; it does not push
    /// config, load .env files, or generate secrets. Pair push's `--manifest` with
    /// `EDGEZERO_MANIFEST` for this command so both select the same manifest.
    /// Restart after a push.
    Serve(ServeArgs),
    /// Local developer tools (e.g. the macOS/Linux production-hostname proxy).
    #[command(subcommand)]
    Dev(crate::commands::dev::DevCommand),
    /// Questions about a publisher origin's behaviour.
    #[command(subcommand)]
    Origin(crate::commands::origin::OriginCommand),
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    /// Diagnose server-side ad-template configuration and path matching.
    #[command(name = "ad-templates", subcommand)]
    AdTemplates(AdTemplatesCommand),
    /// Initialize a Trusted Server config file from the example template.
    Init(ConfigInitArgs),
    /// Explain creative proxy destination and disclosure policy.
    #[command(subcommand)]
    Proxy(ProxyCommand),
    /// Diff `trusted-server.toml` against the live `EdgeZero` config.
    Diff(ConfigDiffArgs),
    /// Reclaim orphaned chunk entries leaked from prior oversized pushes.
    Gc(ConfigGcArgs),
    /// Push `trusted-server.toml` as a blob envelope through `EdgeZero`.
    ///
    /// Axum writes `.edgezero/local-config-<store>.json` next to the manifest.
    /// Start Axum with `EDGEZERO__ADAPTER__CONFIG_DIR` pointing there, a writable
    /// `EDGEZERO__ADAPTER__DATA_DIR`, and referenced `EDGEZERO__SECRETS__*` values.
    /// `ts serve --adapter axum` inherits these inputs from the same shell.
    /// Pair `--manifest` here with `EDGEZERO_MANIFEST` when starting that server.
    /// Restart the server after publishing changed config or secrets.
    Push(ConfigPushArgs),
    /// Validate `edgezero.toml` and the typed Trusted Server config.
    Validate(ConfigValidateArgs),
}

#[derive(Debug, clap::Args)]
struct PrebidArgs {
    #[command(subcommand)]
    command: PrebidCommand,
}

#[derive(Debug, Subcommand)]
enum PrebidCommand {
    /// Package a publisher's existing Prebid.js file with the Trusted Server installer.
    Client(PrebidBundleArgs),
    /// Configure and operate a self-hosted Prebid Server deployment.
    Server(PbsArgs),
}

/// Process-level outcome for commands that distinguish drift from tool errors.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum RunOutcome {
    /// Command completed without drift.
    Success,
    /// Command ran successfully and found assertion drift.
    AssertionFailed,
}

impl RunOutcome {
    /// Stable process exit code for this outcome.
    #[must_use]
    pub const fn exit_code(self) -> i32 {
        match self {
            Self::Success => 0,
            Self::AssertionFailed => 1,
        }
    }
}

/// Run the CLI using process arguments.
///
/// # Errors
///
/// Returns an error when command parsing, config validation, `EdgeZero`
/// delegation, audit collection, config initialization, or Prebid bundle generation fails.
pub fn run_from_env() -> Result<RunOutcome, String> {
    dispatch(Args::parse())
}

/// Deploy and rollback read the actual linked envelope, not the CLI's local
/// TOML. Project only the two non-secret sections so older documents and
/// unrelated provider credentials never have to be resolved by this command.
fn event_projection(adapter: &str) -> Option<edgezero_cli::EventConfigProjection> {
    adapter
        .eq_ignore_ascii_case("fastly")
        .then_some(edgezero_cli::EventConfigProjection {
            store_alias: trusted_server_core::config_payload::DEFAULT_CONFIG_STORE_ID,
            project: fastly_event_endpoints,
        })
}

fn fastly_event_endpoints(data: &serde_json::Value) -> Result<Vec<String>, String> {
    #[derive(serde::Deserialize)]
    struct Selection {
        #[serde(default)]
        events: edgezero_core::events::EventBindings,
        #[serde(default)]
        telemetry: trusted_server_core::settings::TelemetrySettings,
    }

    let Selection { events, telemetry } = serde::Deserialize::deserialize(data)
        .map_err(|_| "invalid event bindings or telemetry configuration".to_owned())?;
    events
        .resolve_fastly(&telemetry.auction.destinations)
        .map(|targets| {
            targets
                .into_iter()
                .map(|target| target.as_str().to_owned())
                .collect()
        })
        .map_err(|error| format!("telemetry.auction.destinations: {error}"))
}

fn dispatch(args: Args) -> Result<RunOutcome, String> {
    match args.command {
        Command::ActiveVersion(args) => {
            edgezero_cli::run_active_version(&args).map(|()| RunOutcome::Success)
        }
        Command::Auth(args) => edgezero_cli::run_auth(&args).map(|()| RunOutcome::Success),
        Command::Audit(args) => run_audit(&args),
        Command::Build(args) => edgezero_cli::run_build(&args).map(|()| RunOutcome::Success),
        Command::Config(ConfigCommand::AdTemplates(args)) => run_ad_templates(&args),
        Command::Config(ConfigCommand::Proxy(args)) => run_proxy(&args),
        Command::Config(ConfigCommand::Init(args)) => {
            run_config_init(&args).map(|()| RunOutcome::Success)
        }
        Command::Config(ConfigCommand::Diff(args)) => {
            let diff = match adapter_support(&args.adapter) {
                AdapterSupport::ProvidersAndMtls => {
                    edgezero_cli::run_config_diff_typed::<CheckedAppConfig>(&args)
                }
                AdapterSupport::ProvidersOnly => {
                    edgezero_cli::run_config_diff_typed::<NoMtlsAppConfig>(&args)
                }
                AdapterSupport::Neither => {
                    edgezero_cli::run_config_diff_typed::<ProviderlessAppConfig>(&args)
                }
            };
            match diff {
                Ok(edgezero_cli::DiffExit { code: 0 }) => Ok(RunOutcome::Success),
                Ok(edgezero_cli::DiffExit { code: 1 }) => Ok(RunOutcome::AssertionFailed),
                Ok(edgezero_cli::DiffExit { code }) => process::exit(code),
                Err(err) => Err(err),
            }
        }
        Command::Config(ConfigCommand::Gc(args)) => {
            edgezero_cli::run_config_gc(&args).map(|()| RunOutcome::Success)
        }
        Command::Config(ConfigCommand::Push(args)) => match adapter_support(&args.adapter) {
            AdapterSupport::ProvidersAndMtls => {
                let events = event_projection(&args.adapter);
                edgezero_cli::run_config_push_with_events::<CheckedAppConfig>(&args, events)
            }
            AdapterSupport::ProvidersOnly => {
                edgezero_cli::run_config_push_typed::<NoMtlsAppConfig>(&args)
            }
            AdapterSupport::Neither => {
                edgezero_cli::run_config_push_typed::<ProviderlessAppConfig>(&args)
            }
        }
        .map(|()| RunOutcome::Success),
        Command::Config(ConfigCommand::Validate(args)) => {
            edgezero_cli::run_config_validate_typed::<CheckedAppConfig>(&args)
                .map(|()| RunOutcome::Success)
        }
        Command::Deploy(args) => {
            edgezero_cli::run_deploy_with_events(&args, event_projection(&args.adapter))
                .map(|()| RunOutcome::Success)
        }
        Command::Healthcheck(args) => {
            edgezero_cli::run_healthcheck(&args).map(|()| RunOutcome::Success)
        }
        Command::Prebid(prebid) => match prebid.command {
            PrebidCommand::Client(args) => {
                run_bundle(&args, &mut std::io::stdout()).map(|()| RunOutcome::Success)
            }
            PrebidCommand::Server(args) => pbs::run(&args)
                .map(|()| RunOutcome::Success)
                .map_err(|error| error.current_context().to_string()),
        },
        Command::Provision(args) => {
            edgezero_cli::run_provision(&args).map(|()| RunOutcome::Success)
        }
        Command::Rollback(args) => {
            edgezero_cli::run_rollback_with_events(&args, event_projection(&args.adapter))
                .map(|()| RunOutcome::Success)
        }
        Command::Serve(args) => edgezero_cli::run_serve(&args).map(|()| RunOutcome::Success),
        Command::Dev(command) => crate::commands::dev::run(command).map(|()| RunOutcome::Success),
        Command::Cache(command) => {
            let stdout = std::io::stdout();
            let mut out = stdout.lock();
            crate::commands::cache::run(command, &mut out).map(|()| RunOutcome::Success)
        }
        Command::Ec(command) => {
            let stdout = std::io::stdout();
            let mut out = stdout.lock();
            crate::commands::ec::run(command, &mut out).map(|()| RunOutcome::Success)
        }
        Command::Keys(command) => {
            let stdout = std::io::stdout();
            let mut out = stdout.lock();
            crate::commands::keys::run(
                command,
                &mut crate::commands::keys::TerminalConfirm,
                &mut out,
            )
        }
        Command::Origin(command) => {
            let stdout = std::io::stdout();
            let mut out = stdout.lock();
            crate::commands::origin::run(command, &mut out).map(|()| RunOutcome::Success)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use edgezero_cli::args::{ConfigDiffArgs, ConfigPushArgs, ConfigValidateArgs};

    use super::*;

    fn parse(args: &[&str]) -> Args {
        Args::try_parse_from(args).expect("should parse args")
    }

    #[test]
    fn event_projection_checks_only_the_linked_documents_active_destinations() {
        let mut data = serde_json::json!({
            "publisher": {"unrelated_old_field": true},
            "events": {"destinations": {
                "archive": {"fastly": {"endpoint": "Archive"}},
                "warehouse": {"fastly": {"endpoint": "Warehouse"}}
            }}
        });
        let projection = event_projection("fastly").expect("should opt into Fastly checks");
        assert!(event_projection("Fastly").is_some());
        assert!(event_projection("axum").is_none());
        assert!(
            (projection.project)(&data)
                .expect("should ignore unused bindings")
                .is_empty()
        );
        data["telemetry"] = serde_json::json!({"auction":{"destinations":["warehouse"]}});
        assert_eq!(
            (projection.project)(&data).expect("should project only warehouse"),
            ["Warehouse"]
        );
        data["events"]["destinations"]["warehouse"] = serde_json::json!({});
        assert!((projection.project)(&data).is_err());
        data["telemetry"] = serde_json::json!({"auction":{"destinations":[]}});
        assert!(
            (projection.project)(&data)
                .expect("should allow disabling")
                .is_empty()
        );
        data["telemetry"] = serde_json::json!({"auction":{"destinations":"private-value"}});
        let error = (projection.project)(&data).expect_err("malformed is not disabled");
        assert!(!error.contains("private-value"));
    }

    #[test]
    fn version_text_reports_unknown_source() {
        assert!(
            version_text(None).contains(" source=unknown "),
            "should label a missing source as unknown"
        );
    }

    #[test]
    fn prebid_rejects_retired_bundle_command() {
        let error = Args::try_parse_from(["ts", "prebid", "bundle"])
            .expect_err("should reject intentionally retired bundle spelling");
        assert_eq!(error.kind(), clap::error::ErrorKind::InvalidSubcommand);
    }

    #[test]
    fn prebid_server_secret_help_explains_descriptor_relative_paths() {
        let error = Args::try_parse_from(["ts", "prebid", "server", "secrets", "set", "--help"])
            .expect_err("should display secret help");
        assert_eq!(error.kind(), clap::error::ErrorKind::DisplayHelp);
        assert!(
            error
                .to_string()
                .contains("Deployment descriptor; paths inside it are relative to this file")
        );
    }

    #[test]
    fn keys_verify_accepts_values_that_start_with_a_hyphen() {
        // Trusted Server signs with unpadded base64url, whose alphabet includes `-`, so
        // about one signature in 64 starts with one.
        let args = parse(&[
            "ts",
            "keys",
            "verify",
            "--service",
            "https://edge.example.com",
            "--kid",
            "-legacy",
            "--payload",
            "-example-payload",
            "--signature",
            "-LRTQNDx",
        ]);
        let Command::Keys(crate::commands::keys::KeysCommand::Verify(verify)) = args.command else {
            panic!("expected keys verify command");
        };
        assert_eq!(
            verify.payload, "-example-payload",
            "should keep the payload"
        );
        assert_eq!(verify.signature, "-LRTQNDx", "should keep the signature");
        assert_eq!(verify.kid, "-legacy", "should keep a legacy key ID");
    }

    #[test]
    fn parses_prebid_server_inspect() {
        assert!(
            Args::try_parse_from([
                "ts",
                "prebid",
                "server",
                "inspect",
                "--config",
                "trusted-server.toml",
                "--json",
            ])
            .is_ok(),
            "should accept PBS commands under the Prebid namespace"
        );
    }

    #[test]
    fn prebid_server_rejects_ambiguous_secret_inputs_and_unimplemented_commands() {
        for arguments in [
            vec!["ts", "prebid", "server", "deploy"],
            vec!["ts", "prebid", "server", "rollback", "--release", "example"],
            vec!["ts", "prebid", "server", "check"],
            vec![
                "ts",
                "prebid",
                "server",
                "secrets",
                "set",
                "examplebidder",
                "--deployment",
                "deployment.yaml",
                "--region",
                "us-east-1",
                "--yes",
            ],
            vec![
                "ts",
                "prebid",
                "server",
                "secrets",
                "set",
                "examplebidder",
                "--deployment",
                "deployment.yaml",
                "--region",
                "us-east-1",
                "--file",
                "secret.json",
                "--stdin",
            ],
        ] {
            assert!(
                Args::try_parse_from(arguments).is_err(),
                "should reject unsafe or unsupported command shape"
            );
        }
        assert!(
            Args::try_parse_from([
                "ts",
                "prebid",
                "server",
                "check",
                "--deployment",
                "deployment.yaml",
                "--json",
            ])
            .is_ok()
        );
        assert!(
            Args::try_parse_from(["ts", "prebid", "client", "--from-bundle", "publisher.js"])
                .is_ok()
        );
    }

    #[test]
    fn parses_active_version_and_auth_status() {
        let args = parse(&[
            "ts",
            "active-version",
            "--adapter",
            "fastly",
            "--service-id",
            "service-123",
        ]);
        let Command::ActiveVersion(active_version) = args.command else {
            panic!("should parse the active-version command");
        };
        assert_eq!(active_version.adapter, "fastly", "should keep the adapter");
        assert_eq!(
            active_version.service_id, "service-123",
            "should keep the service ID"
        );

        let args = parse(&["ts", "auth", "status", "--adapter", "fastly"]);
        let Command::Auth(auth) = args.command else {
            panic!("should parse the auth command");
        };
        let edgezero_cli::args::AuthSub::Status { adapter, .. } = auth.sub else {
            panic!("should parse the auth status subcommand");
        };
        assert_eq!(adapter, "fastly", "should keep the adapter");
    }

    #[test]
    fn healthcheck_parses_production_defaults_and_staging_overrides() {
        let base = [
            "ts",
            "healthcheck",
            "--adapter",
            "fastly",
            "--service-id",
            "service-123",
            "--version",
            "7",
            "--domain",
            "edge.example",
        ];
        for (case, flags, path, attempts, delay, timeout, staging) in [
            ("defaults", &[][..], "/", 3, 5, 10, false),
            (
                "overrides",
                &[
                    "--path",
                    "/ready",
                    "--staging",
                    "--retry",
                    "9",
                    "--retry-delay",
                    "2",
                    "--timeout",
                    "30",
                ],
                "/ready",
                9,
                2,
                30,
                true,
            ),
        ] {
            let args: Vec<_> = base.into_iter().chain(flags.iter().copied()).collect();
            let Command::Healthcheck(healthcheck) = parse(&args).command else {
                panic!("{case}: should parse a healthcheck command");
            };
            assert_eq!(
                healthcheck.domain, "edge.example",
                "{case}: should retain the domain"
            );
            assert_eq!(
                healthcheck.version, "7",
                "{case}: should retain the version"
            );
            assert_eq!(
                healthcheck.path, path,
                "{case}: should select the probe path"
            );
            assert_eq!(
                healthcheck.retry, attempts,
                "{case}: should report total attempts"
            );
            assert_eq!(
                healthcheck.retry_delay, delay,
                "{case}: should report the retry delay"
            );
            assert_eq!(
                healthcheck.timeout, timeout,
                "{case}: should report the probe timeout"
            );
            assert_eq!(
                healthcheck.staging, staging,
                "{case}: should select the deployment environment"
            );
        }
    }

    #[test]
    fn healthcheck_requires_domain() {
        Args::try_parse_from([
            "ts",
            "healthcheck",
            "--adapter",
            "fastly",
            "--service-id",
            "service-123",
            "--version",
            "7",
        ])
        .expect_err("should reject healthcheck without a domain");
    }

    #[test]
    fn rollback_requires_a_service_and_selects_the_explicit_or_default_target() {
        let base = [
            "ts",
            "rollback",
            "--adapter",
            "fastly",
            "--service-id",
            "service-123",
            "--version",
            "8",
        ];
        for (case, flags, target, staging) in [
            (
                "explicit production target",
                &["--rollback-to", "7"][..],
                Some("7"),
                false,
            ),
            ("staging without target", &["--staging"], None, true),
        ] {
            let args: Vec<_> = base.into_iter().chain(flags.iter().copied()).collect();
            let Command::Rollback(rollback) = parse(&args).command else {
                panic!("{case}: should parse rollback");
            };
            assert_eq!(rollback.version, "8", "{case}: should keep the version");
            assert_eq!(
                rollback.rollback_to.as_deref(),
                target,
                "{case}: should select the expected target"
            );
            assert_eq!(
                rollback.staging, staging,
                "{case}: should select the expected environment"
            );
        }
        let error =
            Args::try_parse_from(["ts", "rollback", "--adapter", "fastly", "--version", "8"])
                .expect_err("should require a service ID");
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument,
            "missing service: should reject before dispatch"
        );
    }

    #[test]
    fn deploy_parses_staging_and_limits_passthrough_to_after_separator() {
        for (case, argv, service, staging) in [
            (
                "production",
                &[
                    "ts",
                    "deploy",
                    "--adapter",
                    "fastly",
                    "--",
                    "--comment",
                    "ci",
                ][..],
                None,
                false,
            ),
            (
                "staging",
                &[
                    "ts",
                    "deploy",
                    "--adapter",
                    "fastly",
                    "--service-id",
                    "service-123",
                    "--staging",
                    "--",
                    "--comment",
                    "ci",
                ],
                Some("service-123"),
                true,
            ),
        ] {
            let Command::Deploy(deploy) = parse(argv).command else {
                panic!("{case}: should parse deploy");
            };
            assert_eq!(
                deploy.service_id.as_deref(),
                service,
                "{case}: should keep the service"
            );
            assert_eq!(
                deploy.staging, staging,
                "{case}: should select the environment"
            );
            assert_eq!(
                deploy.adapter_args,
                ["--comment", "ci"],
                "{case}: should capture passthrough after the separator"
            );
        }
        let error = Args::try_parse_from(["ts", "deploy", "--adapter", "fastly", "--stage"])
            .expect_err("should reject removed staging spelling instead of silently deploying to production");
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::UnknownArgument,
            "old staging flag: should not become passthrough"
        );
    }

    #[test]
    fn run_outcomes_use_documented_exit_codes() {
        assert_eq!(RunOutcome::Success.exit_code(), 0);
        assert_eq!(RunOutcome::AssertionFailed.exit_code(), 1);
    }

    #[test]
    fn parses_build_with_adapter_args() {
        let args = parse(&[
            "ts",
            "build",
            "--adapter",
            "fastly",
            "--",
            "--release",
            "--flag=value",
        ]);
        let Command::Build(build) = args.command else {
            panic!("expected build command");
        };
        assert_eq!(build.adapter, "fastly");
        assert_eq!(build.adapter_args, ["--release", "--flag=value"]);
    }

    #[test]
    fn config_init_accepts_legacy_config_alias() {
        let args = parse(&[
            "ts",
            "config",
            "init",
            "--config",
            "custom/trusted-server.toml",
        ]);
        let Command::Config(ConfigCommand::Init(init)) = args.command else {
            panic!("expected config init command");
        };
        assert_eq!(
            init.app_config,
            PathBuf::from("custom/trusted-server.toml"),
            "legacy --config alias should still work"
        );
    }

    #[test]
    fn config_push_uses_edgezero_defaults() {
        let args = parse(&["ts", "config", "push", "--adapter", "fastly"]);
        let Command::Config(ConfigCommand::Push(push)) = args.command else {
            panic!("expected config push command");
        };
        let default_push = ConfigPushArgs::default();
        assert_eq!(push.adapter, "fastly");
        assert_eq!(push.app_config, default_push.app_config);
        assert_eq!(push.manifest, default_push.manifest);
        assert_eq!(push.store, default_push.store);
        assert!(!push.local);
        assert!(!push.dry_run);
        assert!(!push.no_env);
    }

    #[test]
    fn config_diff_uses_edgezero_defaults() {
        let args = parse(&["ts", "config", "diff", "--adapter", "fastly"]);
        let Command::Config(ConfigCommand::Diff(diff)) = args.command else {
            panic!("expected config diff command");
        };
        let default_diff = ConfigDiffArgs::default();
        assert_eq!(diff.adapter, "fastly");
        assert_eq!(diff.app_config, default_diff.app_config);
        assert_eq!(diff.manifest, default_diff.manifest);
        assert_eq!(diff.store, default_diff.store);
        assert!(!diff.local);
        assert!(!diff.exit_code);
        assert!(!diff.no_env);
    }

    #[test]
    fn config_push_parses_staging_and_rejects_explicit_key() {
        let args = parse(&["ts", "config", "push", "--adapter", "fastly", "--staging"]);
        let Command::Config(ConfigCommand::Push(push)) = args.command else {
            panic!("expected config push command");
        };
        assert!(push.staging, "should target the staging publication flow");

        Args::try_parse_from([
            "ts",
            "config",
            "push",
            "--adapter",
            "fastly",
            "--staging",
            "--key",
            "custom",
        ])
        .expect_err("should reject --key with --staging; the staging key is derived");
    }

    #[test]
    fn config_diff_parses_staging_and_rejects_explicit_key() {
        let args = parse(&["ts", "config", "diff", "--adapter", "fastly", "--staging"]);
        let Command::Config(ConfigCommand::Diff(diff)) = args.command else {
            panic!("expected config diff command");
        };
        assert!(
            diff.staging,
            "should compare against the staging publication flow"
        );

        Args::try_parse_from([
            "ts",
            "config",
            "diff",
            "--adapter",
            "fastly",
            "--staging",
            "--key",
            "custom",
        ])
        .expect_err("should reject --key with --staging; the staging key is derived");
    }

    #[test]
    fn config_gc_previews_unless_explicitly_approved() {
        let base = ["ts", "config", "gc", "--adapter", "fastly"];
        for (case, flags, store, no_env, yes, older_than) in [
            ("preview defaults", &[][..], None, false, false, None),
            (
                "store override",
                &["--store", "other_config_store", "--no-env"],
                Some("other_config_store"),
                true,
                false,
                None,
            ),
            (
                "explicit sweep",
                &["--yes", "--older-than", "7d"],
                None,
                false,
                true,
                Some("7d"),
            ),
        ] {
            let args: Vec<_> = base.into_iter().chain(flags.iter().copied()).collect();
            let Command::Config(ConfigCommand::Gc(gc)) = parse(&args).command else {
                panic!("{case}: should parse config gc");
            };
            assert_eq!(gc.adapter, "fastly", "{case}: should keep the adapter");
            assert_eq!(
                gc.store.as_deref(),
                store,
                "{case}: should use the default or overridden store"
            );
            assert_eq!(
                gc.no_env, no_env,
                "{case}: should respect environment overlay policy"
            );
            assert_eq!(
                gc.yes, yes,
                "{case}: should require explicit approval before deletion"
            );
            assert_eq!(
                gc.older_than.as_deref(),
                older_than,
                "{case}: should set the optional age"
            );
            assert!(!gc.dry_run, "{case}: should not imply --dry-run");
        }
        let error = Args::try_parse_from(base.into_iter().chain(["--dry-run", "--yes"]))
            .expect_err("should reject conflicting flags");
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::ArgumentConflict,
            "approval and dry-run: should conflict before dispatch"
        );
    }

    #[test]
    fn config_validate_uses_edgezero_app_config_flag() {
        let args = parse(&[
            "ts",
            "config",
            "validate",
            "--app-config",
            "publisher-a.toml",
            "--no-env",
            "--strict",
        ]);
        let Command::Config(ConfigCommand::Validate(validate)) = args.command else {
            panic!("expected config validate command");
        };
        assert_eq!(validate.app_config, Some(PathBuf::from("publisher-a.toml")));
        assert!(validate.no_env);
        assert!(validate.strict);

        let default_validate = ConfigValidateArgs::default();
        assert_eq!(validate.manifest, default_validate.manifest);
    }

    #[test]
    fn config_ad_templates_match_parses_app_config_flags() {
        let args = parse(&[
            "ts",
            "config",
            "ad-templates",
            "match",
            "--app-config",
            "publisher-a.toml",
            "--no-env",
            "--details",
            "/news/story",
        ]);
        let Command::Config(ConfigCommand::AdTemplates(AdTemplatesCommand::Match(match_args))) =
            args.command
        else {
            panic!("expected ad-templates match command");
        };
        assert_eq!(
            match_args.config.app_config,
            Some(PathBuf::from("publisher-a.toml"))
        );
        assert!(match_args.config.no_env);
        assert!(match_args.details);
        assert_eq!(match_args.path_or_url, "/news/story");
    }

    #[test]
    fn config_ad_templates_check_parses_slots_and_rejects_bad_expectations() {
        let args = parse(&[
            "ts",
            "config",
            "ad-templates",
            "check",
            "/sports/game",
            "--expected-slot",
            "atf",
            "--expected-slot",
            "sports-sidebar",
            "--allow-extra-slots",
        ]);
        let Command::Config(ConfigCommand::AdTemplates(AdTemplatesCommand::Check(check_args))) =
            args.command
        else {
            panic!("expected ad-templates check command");
        };
        assert_eq!(check_args.path_or_url, "/sports/game");
        assert_eq!(check_args.expected_slots, ["atf", "sports-sidebar"]);
        assert!(check_args.allow_extra_slots);
        assert!(!check_args.expect_no_slots);
        for (case, flags, expected) in [
            (
                "missing expectation",
                &[][..],
                clap::error::ErrorKind::MissingRequiredArgument,
            ),
            (
                "extra slots with no-slots",
                &["--expect-no-slots", "--allow-extra-slots"],
                clap::error::ErrorKind::ArgumentConflict,
            ),
        ] {
            let error = Args::try_parse_from(
                ["ts", "config", "ad-templates", "check", "/news"]
                    .into_iter()
                    .chain(flags.iter().copied()),
            )
            .expect_err("should reject invalid expectation flags");
            assert_eq!(
                error.kind(),
                expected,
                "{case}: should report the expectation error"
            );
        }
    }

    #[test]
    fn config_ad_templates_explain_rejects_removed_edgezero_model() {
        let error = Args::try_parse_from([
            "ts",
            "config",
            "ad-templates",
            "explain",
            "/news",
            "--edgezero-enabled",
        ])
        .expect_err("should reject removed flag");
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::UnknownArgument,
            "should reject the removed EdgeZero model flag"
        );
    }

    #[test]
    fn cli_definition_is_valid() {
        // clap validates `requires` / `conflicts_with` argument-id references
        // only from an explicit `debug_assert`. Without this, renaming or
        // typoing an id compiles and ships.
        <Args as clap::CommandFactory>::command().debug_assert();
    }

    #[test]
    fn bare_audit_namespace_displays_help_as_an_error() {
        let error = Args::try_parse_from(["ts", "audit"]).expect_err("should require audit mode");

        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand,
            "bare audit: should show help"
        );
        assert!(
            Args::try_parse_from(["ts", "audit", "ad-templates"]).is_err(),
            "bare ad-templates: should require an action"
        );
    }

    #[test]
    fn audit_legacy_url_parses_with_artifact_generation_flags() {
        let args = parse(&[
            "ts",
            "audit",
            "https://www.example.com/",
            "--js-assets",
            "audit/assets.toml",
            "--config",
            "audit/config.toml",
            "--force",
            "--cookie",
            "session=example",
            "--chrome",
            "/tmp/test-chrome",
            "--headful",
            "--no-assume-consent",
            "--browser-proxy",
            "127.0.0.1:8080",
            "--settle-quiet-ms",
            "900",
            "--settle-max-ms",
            "13000",
            "--danger-accept-invalid-certs",
        ]);
        let Command::Audit(audit) = args.command else {
            panic!("expected audit command");
        };
        assert_eq!(
            audit.legacy_generate.js_assets,
            Some(PathBuf::from("audit/assets.toml"))
        );
        assert_eq!(
            audit.legacy_generate.config,
            Some(PathBuf::from("audit/config.toml"))
        );
        assert!(audit.legacy_generate.force);
        assert_eq!(
            audit.legacy_generate.cookies,
            [("session".to_string(), "example".to_string())]
        );
        assert_eq!(
            audit.legacy_generate.browser.chrome,
            Some(PathBuf::from("/tmp/test-chrome"))
        );
        assert!(audit.legacy_generate.browser.headful);
        assert!(audit.legacy_generate.browser.no_assume_consent);
        assert_eq!(
            audit.legacy_generate.browser.browser_proxy.as_deref(),
            Some("127.0.0.1:8080")
        );
        assert_eq!(audit.legacy_generate.browser.settle_quiet_ms, 900);
        assert_eq!(audit.legacy_generate.browser.settle_max_ms, 13_000);
        assert!(audit.legacy_generate.browser.danger_accept_invalid_certs);
    }

    #[test]
    fn audit_help_does_not_advertise_hidden_legacy_browser_flags() {
        let error =
            Args::try_parse_from(["ts", "audit", "--help"]).expect_err("should render audit help");
        let help = error.to_string();

        for flag in [
            "--chrome",
            "--headful",
            "--no-assume-consent",
            "--browser-proxy",
            "--settle-quiet-ms",
            "--settle-max-ms",
            "--danger-accept-invalid-certs",
        ] {
            assert!(
                !help.contains(flag),
                "`{flag}` is a legacy-only alias flag and must stay hidden; got {help}"
            );
        }
    }

    #[test]
    fn audit_rejects_parent_browser_flags_before_a_subcommand() {
        // `is_err()` alone would also pass if `--chrome` were deleted from
        // `LegacyBrowserOpts` (an `UnknownArgument`), which is the opposite of
        // the invariant this pins: the flag exists but requires the legacy URL.
        let error = Args::try_parse_from([
            "ts",
            "audit",
            "--chrome",
            "/tmp/test-chrome",
            "generate",
            "https://www.example.com/",
        ])
        .expect_err("a parent-level browser flag must not be silently ignored");

        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument,
            "should reject the flag for lacking the legacy URL it requires"
        );
    }

    #[test]
    fn audit_page_subcommand_parses_with_page_settle_defaults() {
        let args = parse(&["ts", "audit", "page", "https://www.example.com/"]);
        let Command::Audit(audit) = args.command else {
            panic!("expected audit command");
        };
        let Some(crate::commands::audit::AuditSubcommand::Page(page)) = audit.command else {
            panic!("expected audit page command");
        };
        assert_eq!(page.browser.settle_quiet_ms, 750);
        assert_eq!(page.browser.settle_max_ms, 10_000);
    }

    #[test]
    fn audit_generate_subcommands_use_generation_settle_defaults() {
        let args = parse(&["ts", "audit", "generate", "https://www.example.com/"]);
        let Command::Audit(audit) = args.command else {
            panic!("expected audit command");
        };
        let Some(crate::commands::audit::AuditSubcommand::Generate(generate)) = audit.command
        else {
            panic!("expected audit generate command");
        };
        assert_eq!(generate.browser.settle_quiet_ms, 750);
        assert_eq!(generate.browser.settle_max_ms, 12_000);

        let args = parse(&[
            "ts",
            "audit",
            "ad-templates",
            "generate",
            "https://www.example.com/",
        ]);
        let Command::Audit(audit) = args.command else {
            panic!("expected audit command");
        };
        let Some(crate::commands::audit::AuditSubcommand::AdTemplates(
            crate::commands::audit::AuditAdTemplatesCommand::Generate(generate),
        )) = audit.command
        else {
            panic!("expected audit ad-templates generate command");
        };
        assert_eq!(generate.browser.settle_quiet_ms, 750);
        assert_eq!(generate.browser.settle_max_ms, 12_000);
        assert!(!generate.scroll, "generation should not scroll by default");
        assert!(
            !generate.yes,
            "generation should ask before writing unless --yes is passed"
        );
    }

    #[test]
    fn audit_ad_templates_generate_parses_explicit_approval_and_scrolling() {
        let args = parse(&[
            "ts",
            "audit",
            "ad-templates",
            "generate",
            "https://www.example.com/",
            "--yes",
            "--scroll",
        ]);
        let Command::Audit(audit) = args.command else {
            panic!("expected audit command");
        };
        let Some(crate::commands::audit::AuditSubcommand::AdTemplates(
            crate::commands::audit::AuditAdTemplatesCommand::Generate(generate),
        )) = audit.command
        else {
            panic!("expected audit ad-templates generate command");
        };

        assert!(generate.yes, "--yes should pre-approve the config write");
        assert!(!generate.dry_run, "--yes should not imply --dry-run");
        assert!(generate.scroll, "should explicitly enable scrolling");
        let error = Args::try_parse_from([
            "ts",
            "audit",
            "ad-templates",
            "generate",
            "https://www.example.com/",
            "--dry-run",
            "--yes",
        ])
        .expect_err("should reject conflicting dry-run and approval");
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::ArgumentConflict,
            "dry-run and approval should conflict"
        );
    }

    #[test]
    fn audit_browser_options_are_shared_by_generate_and_verify() {
        for mode in ["generate", "verify"] {
            let args = parse(&[
                "ts",
                "audit",
                "ad-templates",
                mode,
                "https://www.example.com/",
                "--chrome",
                "/tmp/test-chrome",
                "--headful",
                "--browser-proxy",
                "127.0.0.1:8080",
                "--no-assume-consent",
                "--settle-quiet-ms",
                "100",
                "--settle-max-ms",
                "200",
            ]);
            let Command::Audit(audit) = args.command else {
                panic!("expected audit command");
            };
            let (chrome, headful, no_assume_consent, browser_proxy, validation) =
                match audit.command.expect("should parse audit subcommand") {
                    crate::commands::audit::AuditSubcommand::AdTemplates(
                        crate::commands::audit::AuditAdTemplatesCommand::Generate(args),
                    ) => {
                        let validation = args.browser.validate();
                        (
                            args.browser.chrome,
                            args.browser.headful,
                            args.browser.no_assume_consent,
                            args.browser.browser_proxy,
                            validation,
                        )
                    }
                    crate::commands::audit::AuditSubcommand::AdTemplates(
                        crate::commands::audit::AuditAdTemplatesCommand::Verify(args),
                    ) => {
                        let validation = args.browser.validate();
                        (
                            args.browser.chrome,
                            args.browser.headful,
                            args.browser.no_assume_consent,
                            args.browser.browser_proxy,
                            validation,
                        )
                    }
                    _ => panic!("expected ad-template mode"),
                };
            assert_eq!(chrome, Some(PathBuf::from("/tmp/test-chrome")));
            assert!(headful);
            assert!(no_assume_consent);
            assert_eq!(browser_proxy.as_deref(), Some("127.0.0.1:8080"));
            validation.expect("should validate settle bounds");
        }
    }

    #[test]
    fn audit_generate_does_not_expose_the_ignored_browser_profile_flag() {
        assert!(
            Args::try_parse_from([
                "ts",
                "audit",
                "ad-templates",
                "generate",
                "https://www.example.com/",
                "--browser-profile",
                "mobile",
            ])
            .is_err(),
            "generation device selection must use --profiles"
        );
    }

    #[test]
    fn browser_settle_quiet_cannot_exceed_maximum() {
        let args = parse(&[
            "ts",
            "audit",
            "page",
            "https://www.example.com/",
            "--settle-quiet-ms",
            "201",
            "--settle-max-ms",
            "200",
        ]);
        let Command::Audit(audit) = args.command else {
            panic!("expected audit command");
        };
        let crate::commands::audit::AuditSubcommand::Page(page) =
            audit.command.expect("should parse page subcommand")
        else {
            panic!("expected page audit");
        };
        assert!(page.browser.validate().is_err());
    }

    #[test]
    fn audit_rejects_non_http_url() {
        assert!(Args::try_parse_from(["ts", "audit", "ftp://www.example.com/"]).is_err());
    }

    #[test]
    fn audit_does_not_accept_adapter_option() {
        let error = Args::try_parse_from([
            "ts",
            "audit",
            "page",
            "https://www.example.com/",
            "--adapter",
            "fastly",
        ])
        .expect_err("should reject audit adapter option");
        assert!(error.to_string().contains("unexpected argument"));
    }

    #[test]
    fn prebid_client_resolves_default_and_explicit_paths() {
        for (case, flags, from_bundle, out) in [
            (
                "defaults",
                &["--from-bundle", "publisher.js"][..],
                "publisher.js",
                "dist/prebid",
            ),
            (
                "explicit",
                &[
                    "--from-bundle",
                    "assets/publisher.js",
                    "--out",
                    "build/prebid",
                ],
                "assets/publisher.js",
                "build/prebid",
            ),
        ] {
            let args: Vec<_> = ["ts", "prebid", "client"]
                .into_iter()
                .chain(flags.iter().copied())
                .collect();
            let Command::Prebid(prebid) = parse(&args).command else {
                panic!("{case}: should parse Prebid");
            };
            let PrebidCommand::Client(client) = prebid.command else {
                panic!("{case}: should parse the client command");
            };
            assert_eq!(
                client.from_bundle,
                PathBuf::from(from_bundle),
                "{case}: should select the publisher bundle"
            );
            assert_eq!(
                client.out,
                PathBuf::from(out),
                "{case}: should select the output directory"
            );
        }
    }

    #[test]
    fn prebid_client_requires_input_and_rejects_config_option() {
        let error = Args::try_parse_from(["ts", "prebid", "client"])
            .expect_err("should require the publisher file");
        assert!(error.to_string().contains("--from-bundle"));
        let error = Args::try_parse_from([
            "ts",
            "prebid",
            "client",
            "--from-bundle",
            "publisher.js",
            "--config",
            "publisher.toml",
        ])
        .expect_err("should reject legacy config option");
        assert!(error.to_string().contains("unexpected argument"));
    }

    #[test]
    fn prebid_client_does_not_accept_adapter_option() {
        let error = Args::try_parse_from(["ts", "prebid", "client", "--adapter", "fastly"])
            .expect_err("should reject prebid adapter option");
        assert!(
            error.to_string().contains("unexpected argument")
                || error.to_string().contains("Found argument"),
            "error should explain unsupported option"
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn dev_proxy_bare_invocation_shows_help_before_running() {
        let error = Args::try_parse_from(["ts", "dev", "proxy"])
            .expect_err("a bare `ts dev proxy` should short-circuit to help, not run");
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand,
            "should print help instead of touching system proxy state or attempting sudo"
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn dev_proxy_ca_subcommands_still_parse_under_arg_required_else_help() {
        for action in ["path", "install", "uninstall", "regenerate"] {
            parse(&["ts", "dev", "proxy", "ca", action]);
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn dev_proxy_partial_rule_parses_instead_of_showing_help() {
        // An explicit but incomplete rule (`--from` with no `--to`) must reach
        // `run` and surface the concise no-rule error there, not clap help.
        parse(&["ts", "dev", "proxy", "--from", "a.example.com"]);
    }
}
