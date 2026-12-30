//! Manage request-signing keys through the admin client or an operator-owned file.

mod keyring;

use std::io::{BufRead, IsTerminal as _, Write};
use std::path::PathBuf;

use clap::Subcommand;
use serde::Deserialize;

use crate::ad_templates::output::escape_terminal_text;
use crate::admin_client::{AdminClient, AdminRequest, AdminResponse, UNAUTHORIZED_HINT};
use crate::error::{CliResult, cli_error};

const ROTATE_PATH: &str = "/_ts/admin/keys/rotate";
const DEACTIVATE_PATH: &str = "/_ts/admin/keys/deactivate";

/// Subcommands under `ts keys`.
#[derive(Debug, Subcommand)]
pub enum KeysCommand {
    /// Generate a new request-signing key and make it the current key.
    Rotate(RotateArgs),
    /// Deactivate a request-signing key, optionally deleting it from storage.
    Deactivate(DeactivateArgs),
}

/// Arguments shared by every `ts keys` subcommand.
#[derive(Debug, clap::Args)]
pub struct TargetArgs {
    /// HTTPS base URL of the service; HTTP is permitted only for loopback development.
    #[arg(long, required_unless_present = "keyring", conflicts_with = "keyring")]
    pub service: Option<String>,

    /// Private signing secret file in an operator-controlled directory.
    #[arg(long, value_name = "PATH")]
    pub keyring: Option<PathBuf>,

    /// After saving, send the keyring on stdin to this executable with output suppressed.
    #[arg(
        long,
        requires = "keyring",
        conflicts_with = "service",
        value_name = "PROGRAM"
    )]
    pub publish_with: Option<PathBuf>,

    /// Admin username for the service's `^/_ts/admin` basic auth.
    #[arg(long, default_value = "admin", conflicts_with = "keyring")]
    pub username: String,
}

/// Arguments for `ts keys rotate`.
#[derive(Debug, clap::Args)]
pub struct RotateArgs {
    /// Service or local keyring to update.
    #[command(flatten)]
    pub target: TargetArgs,

    /// Create a new keyring for the first deployment. Refuses to overwrite an existing file.
    #[arg(long, requires = "keyring", conflicts_with = "service")]
    pub init: bool,

    /// Explicit key identifier for the new key. Generated when omitted.
    #[arg(long)]
    pub kid: Option<String>,
}

/// Arguments for `ts keys deactivate`.
#[derive(Debug, clap::Args)]
pub struct DeactivateArgs {
    /// Service or local keyring to update.
    #[command(flatten)]
    pub target: TargetArgs,

    /// Key identifier to deactivate.
    #[arg(long)]
    pub kid: String,

    /// Delete the key from storage permanently instead of only deactivating it.
    #[arg(long)]
    pub delete: bool,

    /// Skip the `--delete` confirmation prompt; required for a non-interactive delete.
    #[arg(long, requires = "delete")]
    pub yes: bool,
}

/// Source of operator confirmation for destructive operations.
pub trait Confirm {
    /// Whether a person is present to answer a prompt.
    fn is_interactive(&self) -> bool;

    /// Ask `question` and return whether the operator agreed.
    ///
    /// # Errors
    ///
    /// Returns an error when the prompt cannot be written or the answer read.
    fn confirm(&mut self, question: &str) -> CliResult<bool>;
}

/// [`Confirm`] backed by the process's stdin and stderr.
pub struct TerminalConfirm;

impl Confirm for TerminalConfirm {
    fn is_interactive(&self) -> bool {
        // The prompt is written to stderr and answered on stdin, so both must reach a
        // person, as `ts audit ad-templates generate` already requires.
        std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
    }

    fn confirm(&mut self, question: &str) -> CliResult<bool> {
        let mut stderr = std::io::stderr();
        write!(stderr, "{question} [y/N] ")
            .and_then(|()| stderr.flush())
            .map_err(|error| format!("failed to write the confirmation prompt: {error}"))?;
        let mut answer = String::new();
        std::io::stdin()
            .lock()
            .read_line(&mut answer)
            .map_err(|error| format!("failed to read the confirmation answer: {error}"))?;
        Ok(matches!(answer.trim(), "y" | "Y" | "yes" | "YES" | "Yes"))
    }
}

/// Run a `ts keys` subcommand.
///
/// # Errors
///
/// Returns an error when the admin password is absent from the environment, the service
/// URL is unsafe, a `--delete` is not confirmed, the service cannot be reached, or the
/// service refuses the operation. File operations can fail during validation, saving or publication.
pub fn run(
    command: KeysCommand,
    confirm: &mut impl Confirm,
    out: &mut impl Write,
) -> CliResult<()> {
    match command {
        KeysCommand::Rotate(args) => run_rotate(args, out),
        KeysCommand::Deactivate(args) => run_deactivate(&args, confirm, out),
    }
}

/// The rotate request body, as the endpoint's parser expects it.
fn rotate_body(args: &RotateArgs) -> String {
    match args.kid.as_deref() {
        Some(kid) => serde_json::json!({ "kid": kid }).to_string(),
        None => "{}".to_owned(),
    }
}

/// The deactivate request body, as the endpoint's parser expects it.
fn deactivate_body(args: &DeactivateArgs) -> String {
    serde_json::json!({ "kid": args.kid, "delete": args.delete }).to_string()
}

#[derive(Deserialize)]
struct RotateResponse {
    new_kid: String,
    previous_kid: Option<String>,
    active_kids: Vec<String>,
}

#[derive(Deserialize)]
struct DeactivateResponse {
    deactivated_kid: String,
    deleted: bool,
    remaining_active_kids: Vec<String>,
}

/// The `success` flag every key route returns, read before the full body.
#[derive(Deserialize)]
struct SuccessFlag {
    success: bool,
}

/// The failure fields every key route returns.
#[derive(Deserialize)]
struct FailureResponse {
    error: Option<String>,
    message: Option<String>,
}

fn admin_client(target: &TargetArgs) -> CliResult<AdminClient> {
    AdminClient::new(
        target
            .service
            .as_deref()
            .ok_or("provide --service or --keyring")?,
        &target.username,
    )
}

fn run_rotate(args: RotateArgs, out: &mut impl Write) -> CliResult<()> {
    if let Some(path) = &args.target.keyring {
        let change = if args.init {
            keyring::Change::Initialize(args.kid)
        } else {
            keyring::Change::Rotate(args.kid)
        };
        return keyring::update(
            path,
            args.target.publish_with.as_deref(),
            change,
            || Ok(()),
            out,
        );
    }
    let client = admin_client(&args.target)?;
    let response = client.send(AdminRequest::PostJson {
        path: ROTATE_PATH,
        body: rotate_body(&args),
    })?;
    let parsed: RotateResponse = parse_success(&response, "key rotation")?;
    writeln!(
        out,
        "new kid: {}\nprevious kid: {}\nactive kids: {}",
        escape_terminal_text(&parsed.new_kid),
        escape_terminal_text(parsed.previous_kid.as_deref().unwrap_or("(none)")),
        escape_terminal_text(&join_kids(&parsed.active_kids)),
    )
    .map_err(|error| format!("failed to write the rotation result: {error}"))
}

fn run_deactivate(
    args: &DeactivateArgs,
    confirm: &mut impl Confirm,
    out: &mut impl Write,
) -> CliResult<()> {
    if let Some(path) = &args.target.keyring {
        let change = keyring::Change::Deactivate {
            kid: &args.kid,
            delete: args.delete,
        };
        return keyring::update(
            path,
            args.target.publish_with.as_deref(),
            change,
            || confirm_delete(args, confirm),
            out,
        );
    }
    let client = admin_client(&args.target)?;
    confirm_delete(args, confirm)?;
    let response = client.send(AdminRequest::PostJson {
        path: DEACTIVATE_PATH,
        body: deactivate_body(args),
    })?;
    let operation = if args.delete {
        "key deletion"
    } else {
        "key deactivation"
    };
    let parsed: DeactivateResponse = parse_success(&response, operation)?;
    // A successful deactivation always leaves at least one active key, because the service
    // refuses to remove the last one. An empty list means the service could not read the
    // list back after the change, not that no keys remain.
    let remaining = if parsed.remaining_active_kids.is_empty() {
        "(unknown: the service could not list them)".to_owned()
    } else {
        parsed.remaining_active_kids.join(", ")
    };
    writeln!(
        out,
        "deactivated kid: {}\ndeleted: {}\nremaining active kids: {}",
        escape_terminal_text(&parsed.deactivated_kid),
        if parsed.deleted { "yes" } else { "no" },
        escape_terminal_text(&remaining),
    )
    .map_err(|error| format!("failed to write the deactivation result: {error}"))
}

fn confirm_delete(args: &DeactivateArgs, confirm: &mut impl Confirm) -> CliResult<()> {
    if args.delete && !args.yes {
        if !confirm.is_interactive() {
            return cli_error(
                "--delete removes the key from storage permanently; stdin or stderr is not a \
                 terminal, so pass --yes to confirm the delete",
            );
        }
        let question = format!(
            "Permanently delete signing key `{}`? This cannot be undone.",
            escape_terminal_text(&args.kid)
        );
        if !confirm.confirm(&question)? {
            return cli_error("key deletion cancelled; nothing was changed");
        }
    }

    Ok(())
}

fn join_kids(kids: &[String]) -> String {
    if kids.is_empty() {
        "(none)".to_owned()
    } else {
        kids.join(", ")
    }
}

/// Parse a successful key-route response, or turn a failure into a readable error.
///
/// A failure is a non-2xx status, or a 2xx whose body says `success: false` or does not
/// parse. The server's `error` field is surfaced so its refusals (an invalid kid,
/// deactivating the current kid, inconsistent signing metadata) reach the operator.
fn parse_success<T>(response: &AdminResponse, operation: &str) -> CliResult<T>
where
    T: for<'de> Deserialize<'de>,
{
    let status = response.status;
    // A `success: false` body may omit the success fields, so check the flag first.
    let reported_success =
        serde_json::from_str::<SuccessFlag>(&response.body).is_ok_and(|flag| flag.success);
    if status.is_success() && reported_success {
        return serde_json::from_str::<T>(&response.body).or_else(|error| {
            // `success: true` means the service applied the change, so a retry could rotate
            // twice.
            cli_error(format!(
                "the service reported that the {operation} succeeded, but its response could \
                 not be read ({error}); check its state before retrying"
            ))
        });
    }

    let hint = match status.as_u16() {
        401 => UNAUTHORIZED_HINT,
        404 => " — this service may not expose the key admin routes",
        _ => "",
    };
    let detail = serde_json::from_str::<FailureResponse>(&response.body)
        .ok()
        .and_then(|failure| failure.error.or(failure.message))
        .unwrap_or_else(|| response.body.trim().to_owned());
    // The service, or anything in front of it, chooses these bytes, and JSON can carry a
    // control character as `\u001b`. Escape after decoding so control sequences print as
    // text, line by line so a multi-line body (such as an adapter's 501) keeps its breaks.
    let detail = detail
        .lines()
        .map(|line| escape_terminal_text(line).into_owned())
        .collect::<Vec<_>>()
        .join("\n");
    if detail.is_empty() {
        cli_error(format!("{operation} failed: {status}{hint}"))
    } else {
        cli_error(format!("{operation} failed: {status}{hint}\n{detail}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service() -> TargetArgs {
        TargetArgs {
            service: Some("https://edge.example.com".to_owned()),
            keyring: None,
            publish_with: None,
            username: "admin".to_owned(),
        }
    }

    #[test]
    fn rotate_without_a_kid_sends_an_empty_object() {
        let body = rotate_body(&RotateArgs {
            init: false,
            target: service(),
            kid: None,
        });
        assert_eq!(body, "{}", "should let the service generate the kid");
    }

    #[test]
    fn rotate_with_a_kid_sends_it_escaped() {
        let body = rotate_body(&RotateArgs {
            init: false,
            target: service(),
            kid: Some(r#"kid-"a""#.to_owned()),
        });
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("should stay valid");
        assert_eq!(
            parsed,
            serde_json::json!({"kid": r#"kid-"a""#}),
            "should send the kid verbatim"
        );
    }

    #[test]
    fn deactivate_sends_kid_and_delete_flag() {
        for delete in [false, true] {
            let body = deactivate_body(&DeactivateArgs {
                target: service(),
                kid: "ts-2024-01-01".to_owned(),
                delete,
                yes: true,
            });
            let parsed: serde_json::Value =
                serde_json::from_str(&body).expect("should be valid JSON");
            assert_eq!(
                parsed,
                serde_json::json!({"kid": "ts-2024-01-01", "delete": delete}),
                "should send the delete flag explicitly"
            );
        }
    }

    #[test]
    fn failures_surface_the_servers_error_field() {
        let response = AdminResponse {
            status: reqwest::StatusCode::BAD_REQUEST,
            body: serde_json::json!({
                "success": false,
                "message": "Key deactivation failed",
                "error": "cannot deactivate the current signing key"
            })
            .to_string(),
        };
        let error = parse_success::<DeactivateResponse>(&response, "key deactivation")
            .err()
            .expect("should fail");
        assert!(
            error.contains("cannot deactivate the current signing key"),
            "should show the server's error: {error}"
        );
    }

    /// Parses [`KeysCommand`] the way `ts keys` does.
    #[derive(Debug, clap::Parser)]
    struct KeysCli {
        #[command(subcommand)]
        command: KeysCommand,
    }

    #[test]
    fn yes_without_delete_is_rejected() {
        <KeysCli as clap::Parser>::try_parse_from([
            "keys",
            "deactivate",
            "--service",
            "https://edge.example.com",
            "--kid",
            "ts-2024-01-01",
            "--yes",
        ])
        .expect_err("should reject --yes without --delete; it only pre-approves a deletion");
    }

    #[test]
    fn requires_exactly_one_target_with_matching_flags() {
        let service = "https://edge.example.com";
        for args in [
            &[][..],
            &["--service", service, "--keyring", "ring"],
            &["--service", service, "--publish-with", "program"],
            &["--service", service, "--init"],
            &["--keyring", "ring", "--username", "operator"],
        ] {
            <KeysCli as clap::Parser>::try_parse_from(
                ["keys", "rotate"].into_iter().chain(args.iter().copied()),
            )
            .expect_err("should reject inconsistent target");
        }
        <KeysCli as clap::Parser>::try_parse_from(["keys", "rotate", "--service", service])
            .expect("should accept service mode");
    }
}
