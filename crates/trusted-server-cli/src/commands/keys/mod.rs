//! `ts keys` — request-signing key rotation and inspection for a deployed service.
//!
//! `rotate` and `deactivate` wrap `POST /_ts/admin/keys/rotate` and
//! `POST /_ts/admin/keys/deactivate`. Their transport rules (service URL checks, admin
//! username, password from `TRUSTED_SERVER_ADMIN_PASSWORD`, 401 guidance) come from the
//! admin client shared with `ts cache purge`.
//!
//! `list` and `verify` call routes that need no credentials, so they neither ask for nor
//! send the admin password.

pub mod list;
pub mod verify;

use std::io::{BufRead, IsTerminal as _, Write};
use std::time::Duration;

use clap::Subcommand;
use serde::Deserialize;

use crate::ad_templates::output::escape_terminal_text;
use crate::admin_client::{
    AdminClient, AdminRequest, AdminResponse, CONNECT_TIMEOUT, UNAUTHORIZED_HINT,
};
use crate::error::{CliResult, cli_error};
use crate::run::RunOutcome;

const ROTATE_PATH: &str = "/_ts/admin/keys/rotate";
const DEACTIVATE_PATH: &str = "/_ts/admin/keys/deactivate";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Most decoded response bytes `list` or `verify` may read.
///
/// A discovery document or verification answer is a few KiB; the cap keeps a hostile or
/// misconfigured service from exhausting memory, including through a gzip body that
/// expands far beyond its wire size.
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// Subcommands under `ts keys`.
#[derive(Debug, Subcommand)]
pub enum KeysCommand {
    /// Generate a new request-signing key and make it the current key.
    Rotate(RotateArgs),
    /// Deactivate a request-signing key, optionally deleting it from storage.
    Deactivate(DeactivateArgs),
    /// List the active signing keys a service publishes in its discovery document.
    List(ListArgs),
    /// Ask a service whether a signature over a payload verifies under a key.
    Verify(VerifyArgs),
}

/// Target service and admin username for `ts keys rotate` and `ts keys deactivate`.
#[derive(Debug, clap::Args)]
pub struct ServiceArgs {
    /// HTTPS base URL of the service; HTTP is permitted only for loopback development.
    #[arg(long)]
    pub service: String,

    /// Admin username for the service's `^/_ts/admin` basic auth.
    #[arg(long, default_value = "admin")]
    pub username: String,
}

/// Arguments for `ts keys rotate`.
#[derive(Debug, clap::Args)]
pub struct RotateArgs {
    /// Target service and admin credentials.
    #[command(flatten)]
    pub service: ServiceArgs,

    /// Explicit key identifier for the new key; the service generates one when omitted.
    #[arg(long)]
    pub kid: Option<String>,
}

/// Arguments for `ts keys deactivate`.
#[derive(Debug, clap::Args)]
pub struct DeactivateArgs {
    /// Target service and admin credentials.
    #[command(flatten)]
    pub service: ServiceArgs,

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

/// Arguments for `ts keys list`.
#[derive(Debug, clap::Args)]
pub struct ListArgs {
    /// HTTPS base URL of the service; HTTP is permitted only for loopback development.
    #[arg(long)]
    pub service: String,

    /// Print the discovery document exactly as the service returned it.
    ///
    /// Meant for piping into another program: the bytes are not escaped, so control
    /// characters the service sends reach the terminal unchanged.
    #[arg(long)]
    pub json: bool,
}

/// Arguments for `ts keys verify`.
#[derive(Debug, clap::Args)]
pub struct VerifyArgs {
    /// HTTPS base URL of the service; HTTP is permitted only for loopback development.
    #[arg(long)]
    pub service: String,

    /// Key identifier the signature was made with.
    #[arg(long, allow_hyphen_values = true)]
    pub kid: String,

    /// Canonical payload that was signed.
    #[arg(long, allow_hyphen_values = true)]
    pub payload: String,

    /// Base64-encoded signature to check.
    #[arg(long, allow_hyphen_values = true)]
    pub signature: String,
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
/// `ts keys verify` returns [`RunOutcome::AssertionFailed`] when the signature does not
/// verify, so the process exits non-zero and a script can rely on the exit code.
///
/// # Errors
///
/// Returns an error when the admin password is absent from the environment (`rotate` and
/// `deactivate`), the service URL is unsafe, a `--delete` is not confirmed, the service
/// cannot be reached, or the service refuses the operation or answers with an unexpected
/// body.
pub fn run(
    command: KeysCommand,
    confirm: &mut impl Confirm,
    out: &mut impl Write,
) -> CliResult<RunOutcome> {
    match command {
        KeysCommand::Rotate(args) => run_rotate(&args, out).map(|()| RunOutcome::Success),
        KeysCommand::Deactivate(args) => {
            run_deactivate(&args, confirm, out).map(|()| RunOutcome::Success)
        }
        KeysCommand::List(args) => list::run_list(&args, out).map(|()| RunOutcome::Success),
        KeysCommand::Verify(args) => verify::run_verify(&args, out),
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

fn run_rotate(args: &RotateArgs, out: &mut impl Write) -> CliResult<()> {
    let client = AdminClient::new(&args.service.service, &args.service.username)?;
    let response = client.send(AdminRequest::PostJson {
        path: ROTATE_PATH,
        body: rotate_body(args),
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
    // Settle every local refusal (unsafe URL, missing password) before asking, so an
    // operator never confirms a permanent deletion that the CLI then rejects unsent.
    let client = AdminClient::new(&args.service.service, &args.service.username)?;
    if args.delete && !args.yes {
        if !confirm.is_interactive() {
            return cli_error(
                "--delete removes the key from storage permanently; stdin or stderr is not a \
                 terminal, so pass --yes to confirm the delete",
            );
        }
        let question = format!(
            "Permanently delete signing key `{}`? This cannot be undone.",
            args.kid
        );
        if !confirm.confirm(&question)? {
            return cli_error("key deletion cancelled; nothing was sent");
        }
    }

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

/// An unauthenticated request to send to the service.
enum KeysRequest<'body> {
    Get,
    PostJson(&'body str),
}

/// Send one request without credentials and return the status and body text.
///
/// Redirects are not followed: a service that redirects these routes is misconfigured,
/// and following one would quietly report on a different host than the operator named.
fn send(endpoint: &str, request: &KeysRequest<'_>) -> CliResult<(reqwest::StatusCode, String)> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("failed to start the HTTP runtime: {error}"))?;

    // Without this the first HTTPS request panics with "No provider set".
    crate::tls::install_crypto_provider();

    runtime.block_on(async {
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| format!("failed to build the HTTP client: {error}"))?;
        let builder = match request {
            KeysRequest::Get => client.get(endpoint),
            KeysRequest::PostJson(body) => client
                .post(endpoint)
                .header("content-type", "application/json")
                .body((*body).to_owned()),
        };
        let response = builder
            .header("accept", "application/json")
            .send()
            .await
            .map_err(|error| format!("could not reach {endpoint}: {error}"))?;
        let status = response.status();
        let body = read_bounded(response, endpoint, status).await?;
        // Successful bodies must be valid UTF-8 so `--json` prints them byte for byte
        // and parsing never sees replacement characters. Error bodies are
        // service-controlled and reach stderr, so decode them leniently and escape them.
        let text = if status.is_success() {
            String::from_utf8(body).map_err(|error| {
                format!("the response from {endpoint} is not valid UTF-8: {error}")
            })?
        } else {
            escape_terminal_text(String::from_utf8_lossy(&body).trim()).into_owned()
        };
        Ok((status, text))
    })
}

/// Read the decoded response body, failing once it passes [`MAX_RESPONSE_BYTES`].
///
/// Counts decoded chunks rather than trusting `content-length`, so neither a chunked nor
/// a compressed body can bypass the limit. Nothing partial is returned on failure.
async fn read_bounded(
    mut response: reqwest::Response,
    endpoint: &str,
    status: reqwest::StatusCode,
) -> CliResult<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| format!("could not read the response from {endpoint}: {error}"))?
    {
        if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(format!(
                "the response from {endpoint} (status {status}) exceeded the \
                 {MAX_RESPONSE_BYTES}-byte limit"
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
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
/// deactivating the current kid, deactivating the last active key) reach the operator.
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

    fn service() -> ServiceArgs {
        ServiceArgs {
            service: "https://edge.example.com".to_owned(),
            username: "admin".to_owned(),
        }
    }

    #[test]
    fn rotate_without_a_kid_sends_an_empty_object() {
        let body = rotate_body(&RotateArgs {
            service: service(),
            kid: None,
        });
        assert_eq!(body, "{}", "should let the service generate the kid");
    }

    #[test]
    fn rotate_with_a_kid_sends_it_escaped() {
        let body = rotate_body(&RotateArgs {
            service: service(),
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
                service: service(),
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
}
