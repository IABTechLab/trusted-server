//! Operator-owned signing secret with serialized read-modify-write and publication.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Write};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;
use std::process::{Command, Stdio};

use tempfile::NamedTempFile;
use trusted_server_core::request_signing::{MAX_KEYRING_BYTES, SigningKeyring};

use crate::ad_templates::output::escape_terminal_text;
use crate::error::{CliResult, cli_error};

pub(super) enum Change<'a> {
    Initialize(Option<String>),
    Rotate(Option<String>),
    Deactivate { kid: &'a str, delete: bool },
}

pub(super) fn update(
    path: &Path,
    publisher: Option<&Path>,
    change: Change<'_>,
    out: &mut impl Write,
) -> CliResult<()> {
    let parent = path.parent().ok_or("invalid keyring path")?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    #[cfg(unix)]
    if fs::metadata(parent)
        .map_err(|error| io_error(&error))?
        .mode()
        & 0o022
        != 0
    {
        return cli_error("keyring directory must not allow group or other writes");
    }

    // Keep the lock on a stable inode across atomic replacement and publication.
    let lock_path = path.with_added_extension("lock");
    check_file(&lock_path)?;
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    options.mode(0o600);
    let lock = options
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)
        .map_err(|error| io_error(&error))?;
    lock.try_lock()
        .map_err(|_| "cannot lock keyring, check for another writer")?;
    let exists = check_file(path)?;
    let initialize = matches!(change, Change::Initialize(_));
    let ring = match change {
        Change::Initialize(kid) => {
            if exists {
                return cli_error("refusing to initialize an existing keyring");
            }
            SigningKeyring::initialize(kid).map_err(|error| error.current_context().to_string())?
        }
        Change::Rotate(kid) => {
            let mut ring = load(path, exists)?;
            ring.rotate(kid)
                .map_err(|error| error.current_context().to_string())?;
            ring
        }
        Change::Deactivate { kid, delete } => {
            let mut ring = load(path, exists)?;
            ring.deactivate(kid, delete)
                .map_err(|error| error.current_context().to_string())?;
            ring
        }
    };
    let bytes = ring
        .encode()
        .map_err(|error| error.current_context().to_string())?;
    let mut tmp = NamedTempFile::new_in(parent).map_err(|error| io_error(&error))?;
    tmp.write_all(&bytes).map_err(|error| io_error(&error))?;
    tmp.as_file().sync_all().map_err(|error| io_error(&error))?;
    if initialize {
        tmp.persist_noclobber(path)
    } else {
        tmp.persist(path)
    }
    .map_err(|error| io_error(&error.error))?;

    let status = if let Some(program) = publisher {
        if !publish(program, &bytes).unwrap_or(false) {
            return cli_error(
                "keyring saved but publication failed. Resolve the failure and republish the saved file via stdin without repeating the change",
            );
        }
        "saved keyring and publisher succeeded. Reload and verify the deployment"
    } else {
        "staged keyring. Publish the saved secret, reload and verify the deployment"
    };
    writeln!(
        out,
        "{status}\ncurrent kid: {}",
        escape_terminal_text(ring.current())
    )
    .map_err(|error| format!("keyring saved but could not write result: {error}"))
}

fn load(path: &Path, exists: bool) -> CliResult<SigningKeyring> {
    if !exists {
        return cli_error("missing keyring, use --init only for a new deployment");
    }
    let mut bytes = Vec::new();
    File::open(path)
        .map_err(|error| io_error(&error))?
        .take(MAX_KEYRING_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| io_error(&error))?;
    SigningKeyring::parse(&bytes).map_err(|error| error.current_context().to_string())
}

fn io_error(error: &io::Error) -> String {
    format!("keyring file operation failed: {error}")
}

fn check_file(path: &Path) -> CliResult<bool> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(io_error(&error)),
    };
    if !metadata.is_file() {
        return cli_error("keyring and lock must be regular files");
    }
    #[cfg(unix)]
    if metadata.mode() & 0o077 != 0 || metadata.nlink() != 1 {
        return cli_error("keyring and lock must be private files without hard links (chmod 600)");
    }
    Ok(true)
}

fn publish(program: &Path, bytes: &[u8]) -> io::Result<bool> {
    let mut child = Command::new(program)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    // Close stdin before waiting and reap the child even if the pipe broke.
    let written = child
        .stdin
        .take()
        .expect("should have piped stdin")
        .write_all(bytes);
    let status = child.wait()?;
    Ok(written.is_ok() && status.success())
}
