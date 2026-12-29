//! Filesystem helpers shared by `ts` subcommands.

use std::fs;
use std::io::Write as _;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

/// Mode for a new published file: readable by a web server running as another user.
#[cfg(unix)]
const PUBLIC_FILE_MODE: u32 = 0o644;

/// Who may read a file that [`write_file_atomically`] creates.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum NewFileAccess {
    /// Owner-only (0600), for files such as configs that may hold secrets.
    OwnerOnly,
    /// World-readable (0644 on Unix), for artifacts an operator publishes.
    Public,
}

/// Writes `contents` to `path` atomically: a same-directory temp file is
/// written and fsynced, then renamed over the target, then the directory entry
/// is fsynced.
///
/// A plain `fs::write` truncates the destination before writing, so a full disk
/// or an interrupted run would leave the target empty or half-written. `rename`
/// within a directory is atomic, so a reader sees either the old file or the
/// complete new one. If any step fails, the temp file is removed on drop.
///
/// The temp file is created 0600. When the target already exists, its mode
/// bits are carried onto the replacement; a new file stays 0600. Because the
/// target is replaced by rename, its owner, group, ACLs and hard links are not
/// preserved, and a symlink at `path` is replaced by a regular file rather than
/// updating the file it points to.
///
/// # Errors
///
/// Returns the underlying I/O error when the temp file cannot be created,
/// written, synced, or renamed over `path`.
pub(crate) fn write_file_atomically(path: &Path, contents: &str) -> std::io::Result<()> {
    write_file_atomically_with_access(path, contents, NewFileAccess::OwnerOnly)
}

/// Writes `contents` to `path` atomically, like [`write_file_atomically`],
/// choosing who may read the file when `path` does not exist yet.
///
/// [`NewFileAccess::Public`] sets the mode on the temp file before the rename,
/// so the published file is never briefly owner-only. An existing target keeps
/// its mode bits either way. The access choice has no effect outside Unix.
///
/// # Errors
///
/// Returns the underlying I/O error when the temp file cannot be created,
/// written, synced, given its mode, or renamed over `path`.
pub(crate) fn write_file_atomically_with_access(
    path: &Path,
    contents: &str,
    access: NewFileAccess,
) -> std::io::Result<()> {
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let mut temp = tempfile::Builder::new()
        .prefix(".ts-write-")
        .tempfile_in(directory)?;
    temp.write_all(contents.as_bytes())?;
    temp.as_file().sync_all()?;
    if let Ok(metadata) = fs::metadata(path) {
        temp.as_file().set_permissions(metadata.permissions())?;
    } else if access == NewFileAccess::Public {
        #[cfg(unix)]
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(PUBLIC_FILE_MODE))?;
    }
    temp.persist(path).map_err(|error| error.error)?;

    // Best-effort durability for the rename itself. Opening a directory handle
    // is not portable (Windows rejects it), and the content is already safely
    // on disk either way, so a failure here is not worth failing the command.
    let _ = fs::File::open(directory).and_then(|handle| handle.sync_all());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn write_file_atomically_with_access_sets_new_file_mode_and_keeps_existing_mode() {
        let temp = tempfile::TempDir::new().expect("should create temp dir");
        for (case, access, existing_mode, expected_mode) in [
            ("new public file", NewFileAccess::Public, None, 0o644),
            ("new owner-only file", NewFileAccess::OwnerOnly, None, 0o600),
            (
                "existing file written as public",
                NewFileAccess::Public,
                Some(0o640),
                0o640,
            ),
        ] {
            let path = temp.path().join(case.replace(' ', "-"));
            if let Some(mode) = existing_mode {
                fs::write(&path, "old").expect("should create existing target");
                fs::set_permissions(&path, fs::Permissions::from_mode(mode))
                    .expect("should set existing target mode");
            }

            write_file_atomically_with_access(&path, "new", access)
                .unwrap_or_else(|error| panic!("{case}: should write file: {error}"));

            let mode = fs::metadata(&path)
                .unwrap_or_else(|error| panic!("{case}: should stat file: {error}"))
                .permissions()
                .mode();
            assert_eq!(
                mode & 0o777,
                expected_mode,
                "{case}: should have the expected mode bits"
            );
        }
    }

    #[test]
    fn write_file_atomically_removes_temp_file_when_rename_fails() {
        let temp = tempfile::TempDir::new().expect("should create temp dir");
        let target = temp.path().join("occupied");
        fs::create_dir(&target).expect("should create directory at target");
        fs::write(target.join("child"), "x").expect("should populate target directory");

        write_file_atomically(&target, "contents")
            .expect_err("should fail to rename over a non-empty directory");

        let entries: Vec<_> = fs::read_dir(temp.path())
            .expect("should list temp dir")
            .map(|entry| entry.expect("should read entry").file_name())
            .collect();
        assert_eq!(
            entries,
            vec![std::ffi::OsString::from("occupied")],
            "should leave no temp file behind after a failed write"
        );
    }
}
