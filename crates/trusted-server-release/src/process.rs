//! Bounded child-process execution.
//!
//! Every child runs from an absolute program path with a fixed argument
//! vector, an explicit working directory and an explicit environment applied
//! after clearing the inherited one. Each child leads a new process group.
//!
//! # Group kill and reaping
//!
//! The supervisor observes the leader's exit with
//! `waitid(WEXITED | WNOHANG | WNOWAIT)`, which leaves the leader as an
//! unreaped zombie. While that zombie pins the process-group ID, the group is
//! sent `SIGKILL` — after a normal exit as well as on deadline or
//! output cap — so the signal cannot reach a recycled group. Only then is
//! the leader reaped (polling, bounded by the kill grace, never a blocking
//! wait), and read-only `killpg(pgid, 0)` probes confirm disappearance.
//!
//! That pinning needs a waitable leader. An inherited ignored SIGCHLD (or an
//! `SA_NOCLDWAIT` set in this process; `exec` clears that flag) lets the
//! kernel reap the leader at exit, so the binary
//! restores the default SIGCHLD action at startup and every spawn fails with
//! [`ProcessFailure::UnwaitableChildren`] while children would be reaped
//! automatically.
//!
//! A residual pgid-reuse window remains after reaping: if every member is
//! already gone and the ID is recycled before confirmation, a probe can
//! observe the unrelated group and cause a bounded false cleanup failure.
//! Signal zero cannot kill that group. Destructive signalling occurs only
//! before reaping, while the leader's identity remains pinned.
//!
//! Pipes are drained concurrently under byte caps and every wait is bounded,
//! so a descendant that leaves the group (`setsid`, job control) while still
//! holding the output pipes is reported as
//! [`ProcessFailure::DescendantEscaped`] instead of hanging the producer.
//!
//! # Residuals delegated to the Task 7 OS boundary
//!
//! This module does **not** contain a descendant that calls `setsid()` and
//! closes its stdio (a daemon): it leaves no group membership or pipe for the
//! supervisor to observe, and the run reports only the leader's outcome. The
//! Task 7 boundary must provide that containment — on Linux a container
//! private PID namespace with an init process (`docker run --init`), whose
//! teardown kills every namespace member; on macOS the sandbox profile.
//! macOS has no subreaper, and this module deliberately does not change
//! process-wide state such as `PR_SET_CHILD_SUBREAPER`.
//!
//! # Platform notes
//!
//! - On Linux, signalling a zombie succeeds, so `killpg` keeps returning `0`
//!   until init reaps reparented zombie descendants. Containers therefore need
//!   a reaping init (`--init`); without one, runs fail with
//!   [`ProcessFailure::GroupSurvived`] instead of passing silently.
//!   Process-group members cannot be enumerated portably, so the supervisor
//!   does not scan `/proc` to treat a zombie-only group as gone; it relies on
//!   that reaping init. The Linux test fixtures read `/proc/<pid>/stat` only
//!   to treat an already-killed `Z`-state fixture pid as dead.
//! - XNU's `killpg` reports `EPERM` while a group holds only zombies, so
//!   `EPERM` is retried within the kill grace and recorded with its real errno
//!   only if it persists.
//! - A persistent genuine `EPERM` and a group that survives `SIGKILL` need
//!   privileges or kernel states tests cannot arrange; those paths are
//!   unit-tested through their decision functions only.
//! - Process and group IDs `<= 1` are never signalled: `0`, `-1` and `1`
//!   would address the supervisor's own group, every process, or init.
//!
//! # Environment
//!
//! The environment denylist is a backstop, not the policy: the Task 7
//! boundary and preparation callers move to per-tool environment allowlists.
//! Compiler and tool selection (`RUSTFLAGS`, `CARGO_ENCODED_RUSTFLAGS`,
//! `CARGO_BUILD_RUSTC`, `CARGO_BUILD_RUSTDOC`, `CARGO_BUILD_RUSTFLAGS` and
//! the wrappers) is denied here; recipes may set compiler flags only through a
//! future reviewed API.
//!
//! Configuration redirectors need the same pinning. `HOME`, `CARGO_HOME` and
//! `XDG_CONFIG_HOME` are accepted here but choose where tools read
//! configuration; `RUSTFLAGS`, `CARGO_ENCODED_RUSTFLAGS`, `CARGO_BUILD_RUSTC`
//! and `CARGO_BUILD_RUSTDOC` select compiler flags and tools and are denied
//! here until that reviewed API exists. Callers' per-tool allowlists (Task 7
//! boundary and preparation) must pin every such redirector to authenticated
//! private paths.
//!
//! A timeout is the [`ProcessOutcome::TimedOut`] outcome; errnos are recorded
//! only from the operating system and never synthesized.

mod environment;
mod pipes;
mod supervise;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use error_stack::Report;

use self::pipes::{DrainedOutput, Pipes};
pub(crate) use self::supervise::establish_waitable_children;
use self::supervise::{KILL_GRACE, Watch, observe, reap_within, require_waitable_children, settle};
use crate::error::ReleaseError;

/// Maximum stderr bytes shown in a failure excerpt (display bound only).
const STDERR_EXCERPT_BYTES: usize = 4 * 1024;

/// Required per-child limits; there are deliberately no defaults.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ProcessLimits {
    /// Wall-clock deadline measured from spawn.
    pub(crate) wall: Duration,
    /// Maximum captured stdout bytes; exceeding it kills the group.
    pub(crate) stdout_max: u64,
    /// Maximum captured stderr bytes; exceeding it kills the group.
    pub(crate) stderr_max: u64,
}

/// A captured child output stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, derive_more::Display)]
pub(crate) enum Stream {
    #[display("stdout")]
    Stdout,
    #[display("stderr")]
    Stderr,
}

/// How a supervised child run ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, derive_more::Display)]
pub(crate) enum ProcessOutcome {
    /// The leader exited normally with `code`.
    #[display("exited with status {code}")]
    Exited { code: i32 },
    /// The leader was terminated by `signal`.
    #[display("was terminated by signal {signal}")]
    Signaled { signal: i32 },
    /// The wall-clock deadline expired and the group was killed.
    #[display("exceeded its wall-clock deadline")]
    TimedOut,
    /// A stream exceeded its byte cap and the group was killed.
    #[display("exceeded the {stream} byte cap")]
    OutputLimit { stream: Stream },
}

/// Typed classification attached to every [`ReleaseError::Process`] report.
#[derive(Clone, Copy, Debug, PartialEq, Eq, derive_more::Display)]
pub(crate) enum ProcessFailure {
    /// The command description was rejected before spawning.
    #[display("invalid bounded command")]
    InvalidCommand,
    /// The operating system refused to start the child.
    #[display("spawn failed (errno {errno:?})")]
    Spawn { errno: Option<i32> },
    /// Observing or reaping the leader failed.
    #[display("wait failed (errno {errno:?})")]
    Wait { errno: Option<i32> },
    /// Group signalling or read-only observation failed outside `ESRCH`.
    #[display("process-group signal failed (errno {errno:?})")]
    Signal { errno: Option<i32> },
    /// The leader or group still existed after `SIGKILL` and the kill grace.
    #[display("process group survived SIGKILL past the grace period")]
    GroupSurvived,
    /// A descendant left the group and still holds the child pipes.
    #[display("a descendant escaped the process group while holding its pipes")]
    DescendantEscaped,
    /// Reading or writing a child pipe failed.
    #[display("child pipe failed (errno {errno:?})")]
    Pipe { errno: Option<i32> },
    /// The child ran but did not exit with status zero.
    #[display("child did not succeed")]
    Unsuccessful,
    /// SIGCHLD handling would reap the leader before its group is killed.
    #[display("SIGCHLD disposition reaps children automatically")]
    UnwaitableChildren,
}

/// A fully specified child command executed under [`ProcessLimits`].
pub(crate) struct BoundedCommand {
    program: PathBuf,
    arguments: Vec<OsString>,
    working_directory: PathBuf,
    environment: BTreeMap<OsString, OsString>,
    limits: ProcessLimits,
}

fn process_error(failure: ProcessFailure, message: impl fmt::Display) -> Report<ReleaseError> {
    Report::new(ReleaseError::Process)
        .attach(failure)
        .attach(message.to_string())
}

fn invalid(message: impl fmt::Display) -> Report<ReleaseError> {
    process_error(ProcessFailure::InvalidCommand, message)
}

impl BoundedCommand {
    /// Describes a child running `program` in `working_directory`.
    ///
    /// The command starts with no arguments, an empty environment and a null
    /// stdin.
    ///
    /// # Errors
    ///
    /// Returns [`ReleaseError::Process`] with [`ProcessFailure::InvalidCommand`]
    /// when `program` or `working_directory` is not absolute.
    pub(crate) fn new(
        program: &Path,
        working_directory: &Path,
        limits: ProcessLimits,
    ) -> Result<Self, Report<ReleaseError>> {
        if !program.is_absolute() {
            return Err(invalid("program path is not absolute"));
        }
        if !working_directory.is_absolute() {
            return Err(invalid("working directory is not absolute"));
        }
        Ok(Self {
            program: program.to_path_buf(),
            arguments: Vec::new(),
            working_directory: working_directory.to_path_buf(),
            environment: BTreeMap::new(),
            limits,
        })
    }

    /// Appends fixed arguments to the argument vector.
    #[must_use]
    pub(crate) fn arguments<I>(mut self, arguments: I) -> Self
    where
        I: IntoIterator<Item = OsString>,
    {
        self.arguments.extend(arguments);
        self
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command
            .args(&self.arguments)
            .current_dir(&self.working_directory)
            .env_clear()
            .envs(&self.environment)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);

        command
    }

    /// Spawns the child and returns it with its usable process-group ID.
    fn spawn_group(&self) -> Result<(Child, libc::pid_t), Report<ReleaseError>> {
        require_waitable_children()?;
        let mut child = self.command().spawn().map_err(|source| {
            process_error(
                ProcessFailure::Spawn {
                    errno: source.raw_os_error(),
                },
                format!("cannot spawn child: {source}"),
            )
        })?;
        if let Some(process_group) = libc::pid_t::try_from(child.id())
            .ok()
            .filter(|pid| *pid > 1)
        {
            return Ok((child, process_group));
        }
        // The ID is unusable for killpg, so only the leader can be stopped.
        let mut report = process_error(
            ProcessFailure::Spawn { errno: None },
            "child process ID is unusable as a process group",
        );
        if let Err(source) = child.kill() {
            report = report.attach(format!("cannot kill the child: {source}"));
        }
        match reap_within(&mut child, KILL_GRACE) {
            Ok(Some(_)) => {}
            Ok(None) => report = report.attach("child stayed unreaped after the kill grace"),
            Err(source) => report = report.attach(format!("cannot reap the child: {source}")),
        }
        Err(report)
    }

    /// Runs the child to an outcome under the configured limits.
    ///
    /// Deadlines and output caps report a bounded outcome after the
    /// group is killed while the leader pins its ID, the leader is reaped, and
    /// the group is confirmed gone. After a normal leader exit
    /// the group is killed as well so no same-group descendant outlives the
    /// run.
    ///
    /// # Errors
    ///
    /// Returns [`ReleaseError::Process`] carrying a [`ProcessFailure`] when the
    /// child cannot be spawned (with the real errno), the group cannot be
    /// signalled, reaped or does not vanish within the kill grace, a pipe
    /// fails, or a descendant escaped the group while holding the child
    /// pipes.
    pub(crate) fn run(&self) -> Result<ProcessResult, Report<ReleaseError>> {
        let deadline = Instant::now() + self.limits.wall;
        let (mut child, process_group) = self.spawn_group()?;
        let Some((pipes, overflow)) = Pipes::start(&mut child, &self.limits) else {
            settle(&mut child, process_group)?;
            return Err(process_error(
                ProcessFailure::Pipe { errno: None },
                "child pipes are unavailable",
            ));
        };
        let watch = Watch {
            overflow: &overflow,
            deadline,
        };
        let stop = observe(&mut child, process_group, &watch)?;
        let status = settle(&mut child, process_group)?;
        let drained = pipes.join()?;
        let outcome = final_outcome(stop, &overflow, &drained, status)?;
        Ok(ProcessResult {
            program: self.program.clone(),
            outcome,
            stdout: drained.stdout,
            stderr: drained.stderr,
        })
    }
}

/// Chooses the reported outcome once the group is gone and pipes are drained.
///
/// A stop condition wins; otherwise a leader that died of `SIGPIPE` after a
/// capped drain closed its pipe still reports the cap, not its own exit.
fn final_outcome(
    stop: Option<ProcessOutcome>,
    overflow: &Receiver<Stream>,
    drained: &DrainedOutput,
    status: ExitStatus,
) -> Result<ProcessOutcome, Report<ReleaseError>> {
    if let Some(outcome) = stop {
        return Ok(outcome);
    }
    match overflow.try_recv().ok().or(drained.overflowed) {
        Some(stream) => Ok(ProcessOutcome::OutputLimit { stream }),
        None => status_outcome(status),
    }
}

impl fmt::Debug for BoundedCommand {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BoundedCommand")
            .field("program", &self.program)
            .field("arguments", &self.arguments)
            .field("working_directory", &self.working_directory)
            .field(
                "environment_names",
                &self.environment.keys().collect::<Vec<_>>(),
            )
            .field("limits", &self.limits)
            .finish()
    }
}

/// The bounded result of one supervised child run.
pub(crate) struct ProcessResult {
    program: PathBuf,
    outcome: ProcessOutcome,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl ProcessResult {
    /// Returns stdout only when the child exited with status zero.
    ///
    /// # Errors
    ///
    /// Returns [`ReleaseError::Process`] with [`ProcessFailure::Unsuccessful`]
    /// for any other outcome, carrying a bounded, lossy stderr tail.
    pub(crate) fn require_success(self) -> Result<Vec<u8>, Report<ReleaseError>> {
        if self.outcome == (ProcessOutcome::Exited { code: 0 }) {
            return Ok(self.stdout);
        }
        let start = self.stderr.len().saturating_sub(STDERR_EXCERPT_BYTES);
        let excerpt = String::from_utf8_lossy(self.stderr.get(start..).unwrap_or_default());
        Err(process_error(
            ProcessFailure::Unsuccessful,
            format!(
                "{} {}; stderr tail ({} of {} bytes): {excerpt}",
                self.program.display(),
                self.outcome,
                self.stderr.len() - start,
                self.stderr.len()
            ),
        ))
    }
}

impl fmt::Debug for ProcessResult {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProcessResult")
            .field("program", &self.program)
            .field("outcome", &self.outcome)
            .field("stdout_bytes", &self.stdout.len())
            .field("stderr_bytes", &self.stderr.len())
            .finish_non_exhaustive()
    }
}

fn status_outcome(status: ExitStatus) -> Result<ProcessOutcome, Report<ReleaseError>> {
    match (status.code(), status.signal()) {
        (Some(code), _) => Ok(ProcessOutcome::Exited { code }),
        (None, Some(signal)) => Ok(ProcessOutcome::Signaled { signal }),
        (None, None) => Err(process_error(
            ProcessFailure::Wait { errno: None },
            format!("unrecognized child status {status:?}"),
        )),
    }
}

#[cfg(test)]
mod tests;
