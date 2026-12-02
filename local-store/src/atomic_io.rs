//! Atomic file I/O helpers shared across storage types.
//!
//! Provides [`write_atomic`] (the whole write procedure) and its building
//! blocks `get_temp_path`, `atomic_rename`, and `cleanup_temp_files` as free
//! functions so that `FileStorage`, `DirStorage`, and `AsyncDirStorage` can all
//! delegate to a single implementation instead of duplicating the logic in
//! each `impl` block.

use crate::errors::{IoOperationKind, StoreError};
use crate::storage::AtomicWriteConfig;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Per-process monotonic counter appended to temporary file names so that
/// concurrent writers inside one process never share a temporary path.
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// How many temporary paths [`write_atomic`] tries before giving up when each
/// one it picks is already taken.
const TMP_OPEN_ATTEMPTS: usize = 16;

/// The permission bits carried over from an existing target to its
/// replacement. setuid, setgid and sticky are not carried over.
#[cfg(unix)]
const PRESERVED_MODE_MASK: u32 = 0o777;

/// Minimum age before an orphaned temporary file is removed by
/// [`cleanup_temp_files`].
///
/// Files younger than this are considered potentially in-flight (another
/// thread or process may still be writing them) and are left untouched.
pub const TMP_CLEANUP_MIN_AGE: Duration = Duration::from_secs(60);

/// Outcome of an I/O operation on a path that may not exist.
pub(crate) enum Probed<T> {
    /// The operation succeeded.
    Found(T),
    /// The operation failed with `NotFound`: there is nothing at the path.
    Missing,
}

/// Sort the result of an I/O operation into "found", "missing" or "failed".
///
/// `NotFound` becomes [`Probed::Missing`]; every other error is returned as is.
/// This is the only place in the crate that decides what "missing" means: an
/// error that is not `NotFound` (permission denied, a path component that is not
/// a directory, a symlink loop, ...) says nothing about whether the path exists.
pub(crate) fn probe<T>(result: std::io::Result<T>) -> std::io::Result<Probed<T>> {
    match result {
        Ok(value) => Ok(Probed::Found(value)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Probed::Missing),
        Err(e) => Err(e),
    }
}

/// The `error` text of the `ensure_dir` failure for a path that is not a
/// directory.
const NOT_A_DIRECTORY: &str = "path exists and is not a directory";

/// A `CreateDir` error for `path`, carrying the caller's `context` as is.
fn create_dir_error(path: &Path, context: Option<&'static str>, error: String) -> StoreError {
    StoreError::IoError {
        operation: IoOperationKind::CreateDir,
        path: path.display().to_string(),
        context: context.map(str::to_string),
        error,
    }
}

/// Make sure `path` is a directory, creating it (and its parents) when missing.
///
/// `context` is the caller's label for the directory; it goes into every error
/// as is.
///
/// A directory that exists is left alone (no `mkdir` call). A path that exists
/// but is not a directory, or whose state cannot be determined, is an error
/// instead of being treated as missing.
///
/// # Errors
///
/// `StoreError::IoError { operation: CreateDir, … }`.
pub(crate) fn ensure_dir(path: &Path, context: Option<&'static str>) -> Result<(), StoreError> {
    match probe(std::fs::metadata(path)) {
        Ok(Probed::Found(metadata)) if metadata.is_dir() => Ok(()),
        Ok(Probed::Found(_)) => Err(create_dir_error(path, context, NOT_A_DIRECTORY.to_string())),
        Ok(Probed::Missing) => std::fs::create_dir_all(path)
            .map_err(|e| create_dir_error(path, context, e.to_string())),
        Err(e) => Err(create_dir_error(path, context, e.to_string())),
    }
}

/// Compute the path to a unique temporary file for `target_path`.
///
/// The temporary file is placed in the same directory as `target_path` so
/// that the subsequent rename stays on the same filesystem.
///
/// Format: `<parent>/.<filename>.tmp.<pid>-<seq>`
///
/// `<seq>` is a per-process monotonic counter, so concurrent writers in the
/// same process each get a distinct temporary file.
///
/// # Errors
///
/// `StoreError::IoError` if `target_path` has no parent directory or no
/// file-name component.
pub fn get_temp_path(target_path: &Path) -> Result<PathBuf, StoreError> {
    let parent = target_path.parent().ok_or_else(|| StoreError::IoError {
        operation: IoOperationKind::Create,
        path: target_path.display().to_string(),
        context: Some("path has no parent directory".to_string()),
        error: "cannot determine parent for temporary file".to_string(),
    })?;

    let file_name = target_path.file_name().ok_or_else(|| StoreError::IoError {
        operation: IoOperationKind::Create,
        path: target_path.display().to_string(),
        context: Some("path has no file name".to_string()),
        error: "cannot determine filename for temporary file".to_string(),
    })?;

    let tmp_name = format!(
        ".{}.tmp.{}-{}",
        file_name.to_string_lossy(),
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    );
    Ok(parent.join(tmp_name))
}

/// Fsync the parent directory of `target_path` so that a preceding rename is
/// durable across power loss (POSIX requires a directory fsync to persist
/// directory-entry changes).
///
/// No-op on non-Unix platforms, where directory handles cannot be synced the
/// same way.
///
/// # Errors
///
/// `StoreError::IoError { operation: Sync, … }` if the directory cannot be
/// opened or synced.
pub fn sync_parent_dir(target_path: &Path) -> Result<(), StoreError> {
    #[cfg(unix)]
    if let Some(parent) = target_path.parent() {
        if !parent.as_os_str().is_empty() {
            let map_err = |e: std::io::Error| StoreError::IoError {
                operation: IoOperationKind::Sync,
                path: parent.display().to_string(),
                context: Some("parent directory".to_string()),
                error: e.to_string(),
            };
            let dir = std::fs::File::open(parent).map_err(map_err)?;
            dir.sync_all().map_err(map_err)?;
        }
    }
    #[cfg(not(unix))]
    let _ = target_path;
    Ok(())
}

/// Rename `tmp_path` to `target_path` atomically, retrying up to
/// `retry_count` times with a 10 ms delay between attempts.
///
/// # Errors
///
/// `StoreError::IoError { operation: Rename, … }` after all retries are
/// exhausted.
pub fn atomic_rename(
    tmp_path: &Path,
    target_path: &Path,
    retry_count: usize,
) -> Result<(), StoreError> {
    let mut last_error = None;

    for attempt in 0..retry_count {
        match std::fs::rename(tmp_path, target_path) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_error = Some(e);
                if attempt + 1 < retry_count {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
        }
    }

    Err(StoreError::IoError {
        operation: IoOperationKind::Rename,
        path: target_path.display().to_string(),
        context: Some(format!("after {} retries", retry_count)),
        error: last_error
            .map(|e| e.to_string())
            .unwrap_or_else(|| "unknown error after retries".to_string()),
    })
}

/// Write `content` to `target` atomically.
///
/// Steps: create the parent directory if it is missing, write a temporary file
/// next to `target`, sync it, rename it over `target` (with the retries from
/// `config`), sync the parent directory, and, if `config.cleanup_tmp_files` is
/// set, remove old orphaned temporary files. If a step before the rename
/// fails, the temporary file is removed and the original error is returned.
///
/// On Unix, when `target` already exists the replacement gets the same
/// permission bits (`mode & 0o777`; setuid, setgid and sticky are not carried
/// over). The mode is set on the temporary file before any content is written,
/// so the content is never visible with a wider mode. A new file gets the
/// default mode (the process umask applies), as before.
///
/// The temporary file is created exclusively (`O_EXCL`): a path that already
/// exists is never opened, and the next temporary path is tried instead.
///
/// # Known limitations
///
/// - Owner and group are not carried over (that needs privileges). ACLs and
///   extended attributes are not carried over either.
/// - If `target` is a symlink, the link itself is replaced by a regular file
///   (as before); the mode is taken from the file the link points to.
/// - On a file system that refuses to set the mode of the temporary file, an
///   overwrite fails with `IoOperationKind::SetPermissions`. Failing is
///   preferred over writing the content with a wider mode.
/// - If another writer changes the mode of `target` between the moment its
///   metadata is read and the rename, that change is overwritten. This crate
///   takes no lock.
///
/// # Errors
///
/// `StoreError::IoError` with the operation that failed: `CreateDir` (the parent
/// directory cannot be created, cannot be checked, or exists but is not a
/// directory), `Read` (metadata of an existing target), `Create` (temporary file),
/// `SetPermissions`, `Write`, `Sync`, or `Rename`. When the temporary file
/// cannot be removed after a failure, that is added to the `context` of the
/// returned error.
pub fn write_atomic(
    target: &Path,
    content: &[u8],
    config: &AtomicWriteConfig,
) -> Result<(), StoreError> {
    if let Some(parent) = target.parent() {
        if !parent.as_os_str().is_empty() {
            ensure_dir(parent, Some("parent directory"))?;
        }
    }

    let existing_mode = existing_mode(target)?;
    let (file, tmp_path) = create_temp_file(existing_mode, || get_temp_path(target))?;

    // Past this point the temporary file exists; every failure up to the rename
    // removes it explicitly (not in a destructor, so a failure to remove it can
    // be reported).
    if let Err(err) = write_and_rename(
        file,
        &tmp_path,
        target,
        content,
        existing_mode,
        config.retry_count,
    ) {
        return Err(match std::fs::remove_file(&tmp_path) {
            Ok(()) => err,
            Err(cleanup) => with_cleanup_failure(err, &tmp_path, cleanup),
        });
    }

    // The rename has happened, so a failure from here on must not remove the
    // temporary path (it no longer exists).
    sync_parent_dir(target)?;

    if config.cleanup_tmp_files {
        let _ = cleanup_temp_files(target);
    }

    Ok(())
}

/// The permission bits of the file currently at `target`, or `None` when there
/// is no such file.
#[cfg(unix)]
fn existing_mode(target: &Path) -> Result<Option<u32>, StoreError> {
    use std::os::unix::fs::MetadataExt;

    match probe(std::fs::metadata(target)) {
        Ok(Probed::Found(metadata)) => Ok(Some(metadata.mode() & PRESERVED_MODE_MASK)),
        Ok(Probed::Missing) => Ok(None),
        // A symlink whose target cannot be resolved (for example a loop) is
        // replaced by the rename like any other link, so there is no mode to
        // carry over.
        Err(_) if std::fs::symlink_metadata(target).is_ok_and(|m| m.file_type().is_symlink()) => {
            Ok(None)
        }
        Err(e) => Err(StoreError::IoError {
            operation: IoOperationKind::Read,
            path: target.display().to_string(),
            context: Some("existing file metadata".to_string()),
            error: e.to_string(),
        }),
    }
}

/// Modes are only carried over on Unix.
#[cfg(not(unix))]
fn existing_mode(_target: &Path) -> Result<Option<u32>, StoreError> {
    Ok(None)
}

/// Open options for a new temporary file: exclusive creation, with the mode of
/// the file it replaces when there is one.
fn temp_open_options(existing_mode: Option<u32>) -> std::fs::OpenOptions {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);

    #[cfg(unix)]
    if let Some(mode) = existing_mode {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode);
    }
    #[cfg(not(unix))]
    let _ = existing_mode;

    options
}

/// Create the temporary file exclusively, trying the next path from `next_path`
/// whenever the one it returned is already taken.
///
/// Gives up after [`TMP_OPEN_ATTEMPTS`] taken paths. An error from `next_path`
/// is returned as it is.
fn create_temp_file(
    existing_mode: Option<u32>,
    mut next_path: impl FnMut() -> Result<PathBuf, StoreError>,
) -> Result<(std::fs::File, PathBuf), StoreError> {
    let mut last_tried = String::new();

    for _ in 0..TMP_OPEN_ATTEMPTS {
        let tmp_path = next_path()?;

        match temp_open_options(existing_mode).open(&tmp_path) {
            Ok(file) => return Ok((file, tmp_path)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                last_tried = tmp_path.display().to_string();
            }
            Err(e) => {
                return Err(StoreError::IoError {
                    operation: IoOperationKind::Create,
                    path: tmp_path.display().to_string(),
                    context: Some("temporary file".to_string()),
                    error: e.to_string(),
                });
            }
        }
    }

    Err(taken_temp_paths_error(last_tried))
}

fn taken_temp_paths_error(last_tried: String) -> StoreError {
    StoreError::IoError {
        operation: IoOperationKind::Create,
        path: last_tried,
        context: Some("temporary file".to_string()),
        error: format!(
            "no unused temporary path after {} attempts",
            TMP_OPEN_ATTEMPTS
        ),
    }
}

/// Everything between creating the temporary file and the rename.
///
/// The mode is set before the first write so that the content is never visible
/// with a wider mode.
fn write_and_rename(
    mut file: std::fs::File,
    tmp_path: &Path,
    target: &Path,
    content: &[u8],
    existing_mode: Option<u32>,
    retry_count: usize,
) -> Result<(), StoreError> {
    #[cfg(unix)]
    if let Some(mode) = existing_mode {
        use std::os::unix::fs::PermissionsExt;
        // The open call applied the umask; this sets the mode exactly.
        file.set_permissions(std::fs::Permissions::from_mode(mode))
            .map_err(|e| StoreError::IoError {
                operation: IoOperationKind::SetPermissions,
                path: tmp_path.display().to_string(),
                context: Some("temporary file".to_string()),
                error: e.to_string(),
            })?;
    }
    #[cfg(not(unix))]
    let _ = existing_mode;

    file.write_all(content).map_err(|e| StoreError::IoError {
        operation: IoOperationKind::Write,
        path: tmp_path.display().to_string(),
        context: Some("temporary file".to_string()),
        error: e.to_string(),
    })?;

    file.sync_all().map_err(|e| StoreError::IoError {
        operation: IoOperationKind::Sync,
        path: tmp_path.display().to_string(),
        context: Some("temporary file".to_string()),
        error: e.to_string(),
    })?;

    drop(file);

    atomic_rename(tmp_path, target, retry_count)
}

/// Add the failure to remove the temporary file to the error that made the
/// write fail, so that neither reason is lost.
fn with_cleanup_failure(err: StoreError, tmp_path: &Path, cleanup: std::io::Error) -> StoreError {
    match err {
        StoreError::IoError {
            operation,
            path,
            context,
            error,
        } => {
            let note = format!(
                "cleanup of '{}' also failed: {}",
                tmp_path.display(),
                cleanup
            );
            let context = match context {
                Some(context) => format!("{}; {}", context, note),
                None => note,
            };
            StoreError::IoError {
                operation,
                path,
                context: Some(context),
                error,
            }
        }
        // The write steps only produce `IoError`, but the type does not say so.
        other => StoreError::IoError {
            operation: IoOperationKind::Delete,
            path: tmp_path.display().to_string(),
            context: Some(format!("temporary file, after: {}", other)),
            error: cleanup.to_string(),
        },
    }
}

/// Remove orphaned `.<filename>.tmp.*` files in the same directory as
/// `target_path`.
///
/// Only files older than [`TMP_CLEANUP_MIN_AGE`] are removed: a younger file
/// may belong to a concurrent writer (another thread or process) that has not
/// yet renamed it into place.
///
/// Errors are silently ignored (best-effort cleanup).
pub fn cleanup_temp_files(target_path: &Path) -> std::io::Result<()> {
    cleanup_temp_files_with_min_age(target_path, TMP_CLEANUP_MIN_AGE)
}

/// [`cleanup_temp_files`] with an explicit minimum age threshold.
///
/// Files whose modification time is younger than `min_age` (or cannot be
/// determined) are left untouched.
///
/// Errors are silently ignored (best-effort cleanup).
pub fn cleanup_temp_files_with_min_age(
    target_path: &Path,
    min_age: Duration,
) -> std::io::Result<()> {
    let parent = match target_path.parent() {
        Some(p) => p,
        None => return Ok(()),
    };

    let file_name = match target_path.file_name() {
        Some(f) => f.to_string_lossy().into_owned(),
        None => return Ok(()),
    };

    let prefix = format!(".{}.tmp.", file_name);

    if let Ok(entries) = std::fs::read_dir(parent) {
        for entry in entries.flatten() {
            if let Ok(name) = entry.file_name().into_string() {
                if name.starts_with(&prefix) && is_older_than(&entry.path(), min_age) {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
    }

    Ok(())
}

/// Best-effort check that a file's mtime is at least `min_age` in the past.
///
/// Returns `false` when metadata or mtime is unavailable, or when the mtime
/// lies in the future — deleting is skipped in all uncertain cases.
fn is_older_than(path: &Path, min_age: Duration) -> bool {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|mtime| mtime.elapsed().ok())
        .map(|age| age >= min_age)
        .unwrap_or(false)
}

// ============================================================================
// Async variants
// ============================================================================

#[cfg(feature = "async")]
pub mod async_io {
    //! Async variants of the atomic I/O helpers.
    //!
    //! `get_temp_path` is synchronous and shared with the sync module;
    //! call `super::get_temp_path(target_path)` from async callers.

    use super::Probed;
    use crate::errors::{IoOperationKind, StoreError};
    use crate::storage::AtomicWriteConfig;
    use std::path::{Path, PathBuf};
    use tokio::io::AsyncWriteExt;

    /// Write `content` to `target` atomically (async).
    ///
    /// Same procedure, guarantees and limitations as [`super::write_atomic`],
    /// using `tokio::fs`: the temporary file is created exclusively, an
    /// existing target's permission bits (`mode & 0o777`, Unix only) are set on
    /// the temporary file before any content is written, and the temporary file
    /// is removed explicitly when a step before the rename fails.
    ///
    /// # Errors
    ///
    /// See [`super::write_atomic`].
    pub async fn write_atomic(
        target: &Path,
        content: &[u8],
        config: &AtomicWriteConfig,
    ) -> Result<(), StoreError> {
        if let Some(parent) = target.parent() {
            if !parent.as_os_str().is_empty() {
                ensure_dir(parent, Some("parent directory (async)")).await?;
            }
        }

        let existing_mode = existing_mode(target).await?;
        let (file, tmp_path) =
            create_temp_file(existing_mode, || super::get_temp_path(target)).await?;

        // Past this point the temporary file exists; every failure up to the
        // rename removes it explicitly (not in a destructor, so a failure to
        // remove it can be reported).
        if let Err(err) = write_and_rename(
            file,
            &tmp_path,
            target,
            content,
            existing_mode,
            config.retry_count,
        )
        .await
        {
            return Err(match tokio::fs::remove_file(&tmp_path).await {
                Ok(()) => err,
                Err(cleanup) => super::with_cleanup_failure(err, &tmp_path, cleanup),
            });
        }

        // The rename has happened, so a failure from here on must not remove
        // the temporary path (it no longer exists).
        sync_parent_dir(target).await?;

        if config.cleanup_tmp_files {
            let _ = cleanup_temp_files(target).await;
        }

        Ok(())
    }

    /// Async counterpart of the sync `ensure_dir`: make sure `path` is a
    /// directory, creating it (and its parents) when missing.
    ///
    /// Same decisions and errors as the sync one; `context` goes into every
    /// error as is.
    ///
    /// # Errors
    ///
    /// `StoreError::IoError { operation: CreateDir, … }`.
    pub(crate) async fn ensure_dir(
        path: &Path,
        context: Option<&'static str>,
    ) -> Result<(), StoreError> {
        match super::probe(tokio::fs::metadata(path).await) {
            Ok(Probed::Found(metadata)) if metadata.is_dir() => Ok(()),
            Ok(Probed::Found(_)) => Err(super::create_dir_error(
                path,
                context,
                super::NOT_A_DIRECTORY.to_string(),
            )),
            Ok(Probed::Missing) => tokio::fs::create_dir_all(path)
                .await
                .map_err(|e| super::create_dir_error(path, context, e.to_string())),
            Err(e) => Err(super::create_dir_error(path, context, e.to_string())),
        }
    }

    /// The permission bits of the file currently at `target`, or `None` when
    /// there is no such file.
    #[cfg(unix)]
    async fn existing_mode(target: &Path) -> Result<Option<u32>, StoreError> {
        use std::os::unix::fs::MetadataExt;

        match super::probe(tokio::fs::metadata(target).await) {
            Ok(Probed::Found(metadata)) => Ok(Some(metadata.mode() & super::PRESERVED_MODE_MASK)),
            Ok(Probed::Missing) => Ok(None),
            // A symlink whose target cannot be resolved (for example a loop)
            // is replaced by the rename like any other link, so there is no
            // mode to carry over.
            Err(e) => match tokio::fs::symlink_metadata(target).await {
                Ok(link) if link.file_type().is_symlink() => Ok(None),
                _ => Err(StoreError::IoError {
                    operation: IoOperationKind::Read,
                    path: target.display().to_string(),
                    context: Some("existing file metadata (async)".to_string()),
                    error: e.to_string(),
                }),
            },
        }
    }

    /// Modes are only carried over on Unix.
    #[cfg(not(unix))]
    async fn existing_mode(_target: &Path) -> Result<Option<u32>, StoreError> {
        Ok(None)
    }

    /// Create the temporary file exclusively, trying the next path from
    /// `next_path` whenever the one it returned is already taken.
    ///
    /// Same contract as the sync `create_temp_file`: gives up after
    /// `TMP_OPEN_ATTEMPTS` taken paths and returns an error from `next_path`
    /// as it is. `next_path` only builds a path and does no I/O.
    async fn create_temp_file(
        existing_mode: Option<u32>,
        mut next_path: impl FnMut() -> Result<PathBuf, StoreError>,
    ) -> Result<(tokio::fs::File, PathBuf), StoreError> {
        let mut last_tried = String::new();

        for _ in 0..super::TMP_OPEN_ATTEMPTS {
            let tmp_path = next_path()?;

            // The options are built with std and converted, so this does not
            // depend on tokio exposing `mode` itself.
            let options = tokio::fs::OpenOptions::from(super::temp_open_options(existing_mode));
            match options.open(&tmp_path).await {
                Ok(file) => return Ok((file, tmp_path)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    last_tried = tmp_path.display().to_string();
                }
                Err(e) => {
                    return Err(StoreError::IoError {
                        operation: IoOperationKind::Create,
                        path: tmp_path.display().to_string(),
                        context: Some("temporary file (async)".to_string()),
                        error: e.to_string(),
                    });
                }
            }
        }

        Err(super::taken_temp_paths_error(last_tried))
    }

    /// Everything between creating the temporary file and the rename.
    ///
    /// The mode is set before the first write so that the content is never
    /// visible with a wider mode.
    async fn write_and_rename(
        mut file: tokio::fs::File,
        tmp_path: &Path,
        target: &Path,
        content: &[u8],
        existing_mode: Option<u32>,
        retry_count: usize,
    ) -> Result<(), StoreError> {
        #[cfg(unix)]
        if let Some(mode) = existing_mode {
            use std::os::unix::fs::PermissionsExt;
            // The open call applied the umask; this sets the mode exactly.
            file.set_permissions(std::fs::Permissions::from_mode(mode))
                .await
                .map_err(|e| StoreError::IoError {
                    operation: IoOperationKind::SetPermissions,
                    path: tmp_path.display().to_string(),
                    context: Some("temporary file (async)".to_string()),
                    error: e.to_string(),
                })?;
        }
        #[cfg(not(unix))]
        let _ = existing_mode;

        file.write_all(content)
            .await
            .map_err(|e| StoreError::IoError {
                operation: IoOperationKind::Write,
                path: tmp_path.display().to_string(),
                context: Some("temporary file (async)".to_string()),
                error: e.to_string(),
            })?;

        file.sync_all().await.map_err(|e| StoreError::IoError {
            operation: IoOperationKind::Sync,
            path: tmp_path.display().to_string(),
            context: Some("temporary file (async)".to_string()),
            error: e.to_string(),
        })?;

        drop(file);

        atomic_rename(tmp_path, target, retry_count).await
    }

    /// Rename `tmp_path` to `target_path` atomically (async), retrying up to
    /// `retry_count` times with a 10 ms `tokio::time::sleep` between attempts.
    ///
    /// # Errors
    ///
    /// `StoreError::IoError { operation: Rename, … }` after all retries are
    /// exhausted.
    pub async fn atomic_rename(
        tmp_path: &Path,
        target_path: &Path,
        retry_count: usize,
    ) -> Result<(), StoreError> {
        let mut last_error = None;

        for attempt in 0..retry_count {
            match tokio::fs::rename(tmp_path, target_path).await {
                Ok(()) => return Ok(()),
                Err(e) => {
                    last_error = Some(e);
                    if attempt + 1 < retry_count {
                        tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
                    }
                }
            }
        }

        Err(StoreError::IoError {
            operation: IoOperationKind::Rename,
            path: target_path.display().to_string(),
            context: Some(format!("after {} retries (async)", retry_count)),
            error: last_error
                .map(|e| e.to_string())
                .unwrap_or_else(|| "unknown error after retries".to_string()),
        })
    }

    /// Remove orphaned `.<filename>.tmp.*` files in the same directory as
    /// `target_path` (async).
    ///
    /// Only files older than [`super::TMP_CLEANUP_MIN_AGE`] are removed: a
    /// younger file may belong to a concurrent writer (another thread or
    /// process) that has not yet renamed it into place.
    ///
    /// Errors are silently ignored (best-effort cleanup).
    pub async fn cleanup_temp_files(target_path: &Path) -> std::io::Result<()> {
        cleanup_temp_files_with_min_age(target_path, super::TMP_CLEANUP_MIN_AGE).await
    }

    /// [`cleanup_temp_files`] with an explicit minimum age threshold (async).
    ///
    /// Files whose modification time is younger than `min_age` (or cannot be
    /// determined) are left untouched.
    ///
    /// Errors are silently ignored (best-effort cleanup).
    pub async fn cleanup_temp_files_with_min_age(
        target_path: &Path,
        min_age: std::time::Duration,
    ) -> std::io::Result<()> {
        let parent = match target_path.parent() {
            Some(p) => p,
            None => return Ok(()),
        };

        let file_name = match target_path.file_name() {
            Some(f) => f.to_string_lossy().into_owned(),
            None => return Ok(()),
        };

        let prefix = format!(".{}.tmp.", file_name);

        let mut entries = match tokio::fs::read_dir(parent).await {
            Ok(e) => e,
            Err(_) => return Ok(()),
        };

        while let Ok(Some(entry)) = entries.next_entry().await {
            if let Ok(name) = entry.file_name().into_string() {
                if name.starts_with(&prefix) && is_older_than(&entry.path(), min_age).await {
                    let _ = tokio::fs::remove_file(entry.path()).await;
                }
            }
        }

        Ok(())
    }

    /// Async counterpart of the sync `is_older_than`: best-effort check that a
    /// file's mtime is at least `min_age` in the past, using `tokio::fs` so the
    /// async runtime thread is never blocked on a metadata call.
    ///
    /// Returns `false` when metadata or mtime is unavailable, or when the mtime
    /// lies in the future — deleting is skipped in all uncertain cases.
    async fn is_older_than(path: &Path, min_age: std::time::Duration) -> bool {
        tokio::fs::metadata(path)
            .await
            .and_then(|m| m.modified())
            .ok()
            .and_then(|mtime| mtime.elapsed().ok())
            .map(|age| age >= min_age)
            .unwrap_or(false)
    }

    /// Fsync the parent directory of `target_path` (async) so that a
    /// preceding rename is durable across power loss.
    ///
    /// No-op on non-Unix platforms, where directory handles cannot be synced
    /// the same way.
    ///
    /// # Errors
    ///
    /// `StoreError::IoError { operation: Sync, … }` if the directory cannot
    /// be opened or synced.
    pub async fn sync_parent_dir(target_path: &Path) -> Result<(), StoreError> {
        #[cfg(unix)]
        if let Some(parent) = target_path.parent() {
            if !parent.as_os_str().is_empty() {
                let map_err = |e: std::io::Error| StoreError::IoError {
                    operation: IoOperationKind::Sync,
                    path: parent.display().to_string(),
                    context: Some("parent directory (async)".to_string()),
                    error: e.to_string(),
                };
                let dir = tokio::fs::File::open(parent).await.map_err(map_err)?;
                dir.sync_all().await.map_err(map_err)?;
            }
        }
        #[cfg(not(unix))]
        let _ = target_path;
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::atomic_io::TMP_OPEN_ATTEMPTS;
        use std::fs;
        use std::time::Duration;
        use tempfile::TempDir;

        fn leftover_tmp_files(dir: &Path) -> Vec<String> {
            fs::read_dir(dir)
                .unwrap()
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|name| name.contains(".tmp."))
                .collect()
        }

        /// `StoreError::IoError` fields, or a panic that prints `err`.
        fn create_dir_parts(err: StoreError) -> (IoOperationKind, Option<String>, String) {
            match err {
                StoreError::IoError {
                    operation,
                    context,
                    error,
                    ..
                } => (operation, context, error),
                other => panic!("expected IoError, got {:?}", other),
            }
        }

        #[tokio::test]
        async fn test_async_ensure_dir_leaves_an_existing_directory_alone() {
            let dir = TempDir::new().unwrap();
            fs::write(dir.path().join("keep"), "x").unwrap();

            ensure_dir(dir.path(), Some("test dir")).await.unwrap();

            assert!(dir.path().join("keep").exists());
        }

        #[tokio::test]
        async fn test_async_ensure_dir_creates_a_missing_directory_with_its_parents() {
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("a").join("b");

            ensure_dir(&path, Some("test dir")).await.unwrap();

            assert!(path.is_dir());
        }

        #[tokio::test]
        async fn test_async_ensure_dir_rejects_a_regular_file() {
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("plain-file");
            fs::write(&path, "x").unwrap();

            let err = ensure_dir(&path, Some("test dir")).await.unwrap_err();

            let (operation, context, error) = create_dir_parts(err);
            assert_eq!(operation, IoOperationKind::CreateDir);
            assert_eq!(context.as_deref(), Some("test dir"));
            assert_eq!(error, "path exists and is not a directory");
            assert!(path.is_file(), "the file must be left alone");
        }

        #[tokio::test]
        async fn test_async_ensure_dir_fails_when_a_parent_is_a_regular_file() {
            let dir = TempDir::new().unwrap();
            let file = dir.path().join("plain-file");
            fs::write(&file, "x").unwrap();

            let err = ensure_dir(&file.join("child"), None).await.unwrap_err();

            let (operation, context, _) = create_dir_parts(err);
            assert_eq!(operation, IoOperationKind::CreateDir);
            assert_eq!(context, None);
        }

        #[tokio::test]
        async fn test_async_write_atomic_creates_and_replaces() {
            let dir = TempDir::new().unwrap();
            let target = dir.path().join("sub").join("config.toml");

            write_atomic(&target, b"one", &AtomicWriteConfig::default())
                .await
                .unwrap();
            write_atomic(&target, b"two", &AtomicWriteConfig::default())
                .await
                .unwrap();

            assert_eq!(fs::read_to_string(&target).unwrap(), "two");
            assert!(leftover_tmp_files(target.parent().unwrap()).is_empty());
        }

        #[tokio::test]
        async fn test_async_write_atomic_failed_rename_removes_temp_file() {
            let dir = TempDir::new().unwrap();
            // A non-empty directory cannot be replaced by a file, so the rename
            // fails after the temporary file has been written.
            let target = dir.path().join("occupied");
            fs::create_dir(&target).unwrap();
            fs::write(target.join("child"), "x").unwrap();
            let config = AtomicWriteConfig {
                retry_count: 1,
                cleanup_tmp_files: true,
            };

            let result = write_atomic(&target, b"data", &config).await;

            match result {
                Err(StoreError::IoError { operation, .. }) => {
                    assert_eq!(operation, IoOperationKind::Rename)
                }
                other => panic!("expected IoError(Rename), got {:?}", other),
            }
            assert!(leftover_tmp_files(dir.path()).is_empty());
        }

        #[tokio::test]
        async fn test_async_create_temp_file_takes_the_next_path_when_one_is_taken() {
            let dir = TempDir::new().unwrap();
            let taken = dir.path().join(".config.toml.tmp.taken");
            let free = dir.path().join(".config.toml.tmp.free");
            fs::write(&taken, "someone else's file").unwrap();
            let mut paths = vec![free.clone(), taken.clone()];

            let (file, path) = create_temp_file(None, || Ok(paths.pop().unwrap()))
                .await
                .unwrap();
            drop(file);

            assert_eq!(path, free);
            assert_eq!(
                fs::read_to_string(&taken).unwrap(),
                "someone else's file",
                "an existing path must never be opened"
            );
        }

        #[tokio::test]
        async fn test_async_create_temp_file_gives_up_after_the_attempt_limit() {
            let dir = TempDir::new().unwrap();
            let taken = dir.path().join(".config.toml.tmp.taken");
            fs::write(&taken, "x").unwrap();
            let mut calls = 0;

            let result = create_temp_file(None, || {
                calls += 1;
                Ok(taken.clone())
            })
            .await;

            assert_eq!(calls, TMP_OPEN_ATTEMPTS);
            match result {
                Err(StoreError::IoError {
                    operation, context, ..
                }) => {
                    assert_eq!(operation, IoOperationKind::Create);
                    assert_eq!(context.as_deref(), Some("temporary file"));
                }
                other => panic!("expected IoError(Create), got {:?}", other.map(|_| ())),
            }
        }

        #[tokio::test]
        async fn test_async_create_temp_file_returns_the_error_of_next_path() {
            let result = create_temp_file(None, || Err(StoreError::HomeDirNotFound)).await;

            assert!(matches!(result, Err(StoreError::HomeDirNotFound)));
        }

        #[tokio::test]
        async fn test_async_is_older_than() {
            let dir = TempDir::new().unwrap();
            let file = dir.path().join("f");
            fs::write(&file, "x").unwrap();

            assert!(is_older_than(&file, Duration::ZERO).await);
            assert!(!is_older_than(&file, Duration::from_secs(3600)).await);
            assert!(!is_older_than(&dir.path().join("missing"), Duration::ZERO).await);
        }

        #[cfg(unix)]
        mod unix_mode {
            use super::*;
            use std::os::unix::fs::{MetadataExt, PermissionsExt};

            fn mode_of(path: &Path) -> u32 {
                fs::metadata(path).unwrap().mode() & 0o7777
            }

            fn file_with_mode(path: &Path, content: &str, mode: u32) {
                fs::write(path, content).unwrap();
                fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
            }

            #[tokio::test]
            async fn test_async_write_atomic_keeps_mode_0600_and_0644() {
                for mode in [0o600, 0o644] {
                    let dir = TempDir::new().unwrap();
                    let target = dir.path().join("config.toml");
                    file_with_mode(&target, "old", mode);

                    write_atomic(&target, b"new", &AtomicWriteConfig::default())
                        .await
                        .unwrap();

                    assert_eq!(fs::read_to_string(&target).unwrap(), "new");
                    assert_eq!(mode_of(&target), mode);
                }
            }

            #[tokio::test]
            async fn test_async_write_atomic_does_not_carry_over_special_bits() {
                let dir = TempDir::new().unwrap();
                let target = dir.path().join("special.toml");
                file_with_mode(&target, "old", 0o4644);

                write_atomic(&target, b"new", &AtomicWriteConfig::default())
                    .await
                    .unwrap();

                assert_eq!(mode_of(&target), 0o644);
            }

            #[tokio::test]
            async fn test_async_write_atomic_new_file_gets_the_default_mode() {
                let dir = TempDir::new().unwrap();
                // A file created the ordinary way shows what the default mode is here.
                let reference = dir.path().join("reference");
                fs::File::create(&reference).unwrap();
                let target = dir.path().join("fresh.toml");

                write_atomic(&target, b"new", &AtomicWriteConfig::default())
                    .await
                    .unwrap();

                assert_eq!(mode_of(&target), mode_of(&reference));
            }

            #[tokio::test]
            async fn test_async_write_atomic_replaces_a_symlink_loop() {
                let dir = TempDir::new().unwrap();
                let a = dir.path().join("a.toml");
                let b = dir.path().join("b.toml");
                std::os::unix::fs::symlink(&b, &a).unwrap();
                std::os::unix::fs::symlink(&a, &b).unwrap();

                write_atomic(&a, b"new", &AtomicWriteConfig::default())
                    .await
                    .unwrap();

                let metadata = fs::symlink_metadata(&a).unwrap();
                assert!(!metadata.file_type().is_symlink(), "link is replaced");
                assert_eq!(fs::read_to_string(&a).unwrap(), "new");
            }

            #[tokio::test]
            async fn test_async_write_atomic_reports_a_parent_that_is_a_regular_file() {
                let dir = TempDir::new().unwrap();
                let file = dir.path().join("plain-file");
                fs::write(&file, "x").unwrap();
                // A file used as a directory.
                let target = file.join("child.toml");

                let result = write_atomic(&target, b"new", &AtomicWriteConfig::default()).await;

                match result {
                    Err(StoreError::IoError {
                        operation, context, ..
                    }) => {
                        assert_eq!(operation, IoOperationKind::CreateDir);
                        assert_eq!(context.as_deref(), Some("parent directory (async)"));
                    }
                    other => panic!("expected IoError(CreateDir), got {:?}", other),
                }
            }

            #[tokio::test]
            async fn test_async_existing_mode_reports_metadata_errors_other_than_not_found() {
                let dir = TempDir::new().unwrap();
                let file = dir.path().join("plain-file");
                fs::write(&file, "x").unwrap();
                // A file used as a directory: metadata fails with something other than NotFound.
                let target = file.join("child.toml");

                let result = existing_mode(&target).await;

                match result {
                    Err(StoreError::IoError {
                        operation, context, ..
                    }) => {
                        assert_eq!(operation, IoOperationKind::Read);
                        assert_eq!(context.as_deref(), Some("existing file metadata (async)"));
                    }
                    other => panic!("expected IoError(Read), got {:?}", other),
                }
            }

            #[tokio::test]
            async fn test_async_existing_mode_is_none_for_a_missing_file() {
                let dir = TempDir::new().unwrap();

                assert_eq!(
                    existing_mode(&dir.path().join("missing.toml"))
                        .await
                        .unwrap(),
                    None
                );
            }
        }
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    // ------------------------------------------------------------------
    // probe / ensure_dir
    // ------------------------------------------------------------------

    #[test]
    fn test_probe_sorts_a_result_into_found_missing_or_failed() {
        use std::io::{Error, ErrorKind};

        assert!(matches!(probe(Ok(7)), Ok(Probed::Found(7))));
        assert!(matches!(
            probe::<()>(Err(Error::from(ErrorKind::NotFound))),
            Ok(Probed::Missing)
        ));
        assert!(matches!(
            probe::<()>(Err(Error::from(ErrorKind::PermissionDenied))),
            Err(e) if e.kind() == ErrorKind::PermissionDenied
        ));
    }

    /// `StoreError::IoError` fields, or a panic that prints `err`.
    fn create_dir_parts(err: StoreError) -> (IoOperationKind, Option<String>, String) {
        match err {
            StoreError::IoError {
                operation,
                context,
                error,
                ..
            } => (operation, context, error),
            other => panic!("expected IoError, got {:?}", other),
        }
    }

    #[test]
    fn test_ensure_dir_leaves_an_existing_directory_alone() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("keep"), "x").unwrap();

        ensure_dir(dir.path(), Some("test dir")).unwrap();

        assert!(dir.path().join("keep").exists());
    }

    #[test]
    fn test_ensure_dir_creates_a_missing_directory_with_its_parents() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("a").join("b");

        ensure_dir(&path, Some("test dir")).unwrap();

        assert!(path.is_dir());
    }

    #[test]
    fn test_ensure_dir_rejects_a_regular_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("plain-file");
        fs::write(&path, "x").unwrap();

        let err = ensure_dir(&path, Some("test dir")).unwrap_err();

        let (operation, context, error) = create_dir_parts(err);
        assert_eq!(operation, IoOperationKind::CreateDir);
        assert_eq!(context.as_deref(), Some("test dir"));
        assert_eq!(error, "path exists and is not a directory");
        assert!(path.is_file(), "the file must be left alone");
    }

    #[test]
    fn test_ensure_dir_fails_when_a_parent_is_a_regular_file() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("plain-file");
        fs::write(&file, "x").unwrap();

        let err = ensure_dir(&file.join("child"), None).unwrap_err();

        let (operation, context, _) = create_dir_parts(err);
        assert_eq!(operation, IoOperationKind::CreateDir);
        assert_eq!(context, None);
    }

    #[test]
    fn test_get_temp_path_format() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("config.toml");
        let tmp = get_temp_path(&target).unwrap();
        let name = tmp.file_name().unwrap().to_string_lossy();
        assert!(
            name.starts_with(".config.toml.tmp."),
            "tmp name should start with .<filename>.tmp., got: {}",
            name
        );
        assert_eq!(tmp.parent().unwrap(), dir.path());
    }

    #[test]
    fn test_get_temp_path_no_parent_errors() {
        // A path with no parent (root-relative bare name has parent "").
        // Use a path that genuinely has no parent component.
        let bare = std::path::PathBuf::from("/");
        // "/" has no file_name, so this should error.
        let result = get_temp_path(&bare);
        assert!(result.is_err(), "root path should produce an error");
    }

    #[test]
    fn test_atomic_rename_success() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("src.tmp");
        let dst = dir.path().join("dst.toml");
        fs::write(&src, "data").unwrap();
        atomic_rename(&src, &dst, 3).unwrap();
        assert!(dst.exists());
        assert!(!src.exists());
        assert_eq!(fs::read_to_string(&dst).unwrap(), "data");
    }

    #[test]
    fn test_atomic_rename_fails_when_src_missing() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("nonexistent.tmp");
        let dst = dir.path().join("dst.toml");
        let result = atomic_rename(&src, &dst, 1);
        assert!(result.is_err(), "should fail when src does not exist");
        if let Err(StoreError::IoError { operation, .. }) = result {
            assert_eq!(operation, IoOperationKind::Rename);
        } else {
            panic!("expected StoreError::IoError(Rename)");
        }
    }

    #[test]
    fn test_get_temp_path_unique_per_call() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("config.toml");
        let tmp1 = get_temp_path(&target).unwrap();
        let tmp2 = get_temp_path(&target).unwrap();
        assert_ne!(
            tmp1, tmp2,
            "concurrent writers must never share a temp path"
        );
    }

    #[test]
    fn test_cleanup_temp_files_removes_matching() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("data.toml");

        let stale1 = dir.path().join(".data.toml.tmp.11111-0");
        let stale2 = dir.path().join(".data.toml.tmp.22222-0");
        let other = dir.path().join("other.toml");
        fs::write(&stale1, "s1").unwrap();
        fs::write(&stale2, "s2").unwrap();
        fs::write(&other, "keep").unwrap();

        // min_age = 0 so the freshly created files qualify as orphans.
        cleanup_temp_files_with_min_age(&target, Duration::ZERO).unwrap();

        assert!(!stale1.exists(), "stale1 should be removed");
        assert!(!stale2.exists(), "stale2 should be removed");
        assert!(other.exists(), "other.toml should be kept");
    }

    #[test]
    fn test_cleanup_temp_files_keeps_fresh_files() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("data.toml");

        // Simulates another writer's in-flight temp file.
        let in_flight = dir.path().join(".data.toml.tmp.33333-0");
        fs::write(&in_flight, "in-flight").unwrap();

        cleanup_temp_files(&target).unwrap();

        assert!(
            in_flight.exists(),
            "files younger than TMP_CLEANUP_MIN_AGE must be kept"
        );
    }

    #[test]
    fn test_cleanup_temp_files_no_matches_is_ok() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("config.toml");
        // No .tmp files — should not error.
        cleanup_temp_files(&target).unwrap();
    }

    // ------------------------------------------------------------------
    // write_atomic
    // ------------------------------------------------------------------

    /// Names of the leftover temporary files next to `target`.
    fn leftover_tmp_files(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| name.contains(".tmp."))
            .collect()
    }

    #[test]
    fn test_write_atomic_creates_new_file() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("new.toml");

        write_atomic(&target, b"hello", &AtomicWriteConfig::default()).unwrap();

        assert_eq!(fs::read_to_string(&target).unwrap(), "hello");
        assert!(leftover_tmp_files(dir.path()).is_empty());
    }

    #[test]
    fn test_write_atomic_replaces_existing_content() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("config.toml");
        fs::write(&target, "old content that is longer").unwrap();

        write_atomic(&target, b"new", &AtomicWriteConfig::default()).unwrap();

        assert_eq!(fs::read_to_string(&target).unwrap(), "new");
        assert!(leftover_tmp_files(dir.path()).is_empty());
    }

    #[test]
    fn test_write_atomic_creates_parent_directory() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("a").join("b").join("config.toml");

        write_atomic(&target, b"x", &AtomicWriteConfig::default()).unwrap();

        assert_eq!(fs::read_to_string(&target).unwrap(), "x");
    }

    #[test]
    fn test_write_atomic_failed_rename_removes_temp_file() {
        let dir = TempDir::new().unwrap();
        // A non-empty directory cannot be replaced by a file, so the rename fails
        // after the temporary file has been written.
        let target = dir.path().join("occupied");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("child"), "x").unwrap();
        let config = AtomicWriteConfig {
            retry_count: 1,
            cleanup_tmp_files: true,
        };

        let result = write_atomic(&target, b"data", &config);

        match result {
            Err(StoreError::IoError { operation, .. }) => {
                assert_eq!(operation, IoOperationKind::Rename)
            }
            other => panic!("expected IoError(Rename), got {:?}", other),
        }
        assert!(
            leftover_tmp_files(dir.path()).is_empty(),
            "the temporary file must not be left behind"
        );
    }

    #[test]
    fn test_create_temp_file_takes_the_next_path_when_one_is_taken() {
        let dir = TempDir::new().unwrap();
        let taken = dir.path().join(".config.toml.tmp.taken");
        let free = dir.path().join(".config.toml.tmp.free");
        fs::write(&taken, "someone else's file").unwrap();
        let mut paths = vec![free.clone(), taken.clone()];

        let (file, path) = create_temp_file(None, || Ok(paths.pop().unwrap())).unwrap();
        drop(file);

        assert_eq!(path, free);
        assert!(free.exists());
        assert_eq!(
            fs::read_to_string(&taken).unwrap(),
            "someone else's file",
            "an existing path must never be opened"
        );
    }

    #[test]
    fn test_create_temp_file_gives_up_after_the_attempt_limit() {
        let dir = TempDir::new().unwrap();
        let taken = dir.path().join(".config.toml.tmp.taken");
        fs::write(&taken, "x").unwrap();
        let mut calls = 0;

        let result = create_temp_file(None, || {
            calls += 1;
            Ok(taken.clone())
        });

        assert_eq!(calls, TMP_OPEN_ATTEMPTS);
        match result {
            Err(StoreError::IoError {
                operation, context, ..
            }) => {
                assert_eq!(operation, IoOperationKind::Create);
                assert_eq!(context.as_deref(), Some("temporary file"));
            }
            other => panic!("expected IoError(Create), got {:?}", other.map(|_| ())),
        }
    }

    #[test]
    fn test_create_temp_file_returns_the_error_of_next_path() {
        let result = create_temp_file(None, || Err(StoreError::HomeDirNotFound));

        assert!(matches!(result, Err(StoreError::HomeDirNotFound)));
    }

    #[test]
    fn test_with_cleanup_failure_adds_to_the_context_of_an_io_error() {
        let err = StoreError::IoError {
            operation: IoOperationKind::Write,
            path: "/dir/.f.tmp.1-0".to_string(),
            context: Some("temporary file".to_string()),
            error: "disk full".to_string(),
        };
        let cleanup = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");

        let result = with_cleanup_failure(err, Path::new("/dir/.f.tmp.1-0"), cleanup);

        match result {
            StoreError::IoError {
                operation,
                path,
                context,
                error,
            } => {
                assert_eq!(operation, IoOperationKind::Write);
                assert_eq!(path, "/dir/.f.tmp.1-0");
                assert_eq!(error, "disk full");
                assert_eq!(
                    context.as_deref(),
                    Some("temporary file; cleanup of '/dir/.f.tmp.1-0' also failed: denied")
                );
            }
            other => panic!("expected IoError, got {:?}", other),
        }
    }

    #[test]
    fn test_with_cleanup_failure_without_context() {
        let err = StoreError::IoError {
            operation: IoOperationKind::Sync,
            path: "/dir/.f.tmp.1-0".to_string(),
            context: None,
            error: "io".to_string(),
        };
        let cleanup = std::io::Error::other("denied");

        let result = with_cleanup_failure(err, Path::new("/dir/.f.tmp.1-0"), cleanup);

        match result {
            StoreError::IoError { context, .. } => {
                assert_eq!(
                    context.as_deref(),
                    Some("cleanup of '/dir/.f.tmp.1-0' also failed: denied")
                );
            }
            other => panic!("expected IoError, got {:?}", other),
        }
    }

    #[test]
    fn test_with_cleanup_failure_keeps_both_reasons_for_other_variants() {
        let cleanup = std::io::Error::other("denied");

        let result = with_cleanup_failure(
            StoreError::HomeDirNotFound,
            Path::new("/dir/.f.tmp.1-0"),
            cleanup,
        );

        match result {
            StoreError::IoError {
                operation,
                path,
                context,
                error,
            } => {
                assert_eq!(operation, IoOperationKind::Delete);
                assert_eq!(path, "/dir/.f.tmp.1-0");
                assert_eq!(error, "denied");
                let context = context.expect("context");
                assert!(context.contains("temporary file, after:"), "{}", context);
                assert!(
                    context.contains("Cannot determine home directory"),
                    "{}",
                    context
                );
            }
            other => panic!("expected IoError, got {:?}", other),
        }
    }

    #[cfg(unix)]
    mod unix_mode {
        use super::*;
        use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};

        fn mode_of(path: &Path) -> u32 {
            fs::metadata(path).unwrap().mode() & 0o7777
        }

        /// Create a file whose mode is exactly `mode`, whatever the umask is.
        fn file_with_mode(path: &Path, content: &str, mode: u32) {
            fs::write(path, content).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        }

        #[test]
        fn test_write_atomic_keeps_mode_0600() {
            let dir = TempDir::new().unwrap();
            let target = dir.path().join("secret.toml");
            file_with_mode(&target, "old", 0o600);

            write_atomic(&target, b"new", &AtomicWriteConfig::default()).unwrap();

            assert_eq!(fs::read_to_string(&target).unwrap(), "new");
            assert_eq!(mode_of(&target), 0o600);
        }

        #[test]
        fn test_write_atomic_keeps_mode_0644() {
            let dir = TempDir::new().unwrap();
            let target = dir.path().join("public.toml");
            file_with_mode(&target, "old", 0o644);

            write_atomic(&target, b"new", &AtomicWriteConfig::default()).unwrap();

            assert_eq!(mode_of(&target), 0o644);
        }

        #[test]
        fn test_write_atomic_keeps_read_only_mode() {
            let dir = TempDir::new().unwrap();
            let target = dir.path().join("readonly.toml");
            file_with_mode(&target, "old", 0o400);

            write_atomic(&target, b"new", &AtomicWriteConfig::default()).unwrap();

            assert_eq!(fs::read_to_string(&target).unwrap(), "new");
            assert_eq!(mode_of(&target), 0o400);
        }

        #[test]
        fn test_write_atomic_does_not_carry_over_special_bits() {
            let dir = TempDir::new().unwrap();
            let target = dir.path().join("special.toml");
            file_with_mode(&target, "old", 0o4644);

            write_atomic(&target, b"new", &AtomicWriteConfig::default()).unwrap();

            assert_eq!(mode_of(&target), 0o644);
        }

        #[test]
        fn test_write_atomic_new_file_gets_the_default_mode() {
            let dir = TempDir::new().unwrap();
            // A file created the ordinary way shows what the default mode is here.
            let reference = dir.path().join("reference");
            fs::File::create(&reference).unwrap();
            let target = dir.path().join("fresh.toml");

            write_atomic(&target, b"new", &AtomicWriteConfig::default()).unwrap();

            assert_eq!(mode_of(&target), mode_of(&reference));
        }

        #[test]
        fn test_write_atomic_through_symlink_replaces_the_link_with_a_file_of_the_target_mode() {
            let dir = TempDir::new().unwrap();
            let real = dir.path().join("real.toml");
            file_with_mode(&real, "old", 0o600);
            let link = dir.path().join("link.toml");
            symlink(&real, &link).unwrap();

            write_atomic(&link, b"new", &AtomicWriteConfig::default()).unwrap();

            let metadata = fs::symlink_metadata(&link).unwrap();
            assert!(!metadata.file_type().is_symlink(), "link is replaced");
            assert_eq!(fs::read_to_string(&link).unwrap(), "new");
            assert_eq!(mode_of(&link), 0o600);
            assert_eq!(fs::read_to_string(&real).unwrap(), "old");
        }

        #[test]
        fn test_write_atomic_replaces_a_symlink_loop() {
            let dir = TempDir::new().unwrap();
            let a = dir.path().join("a.toml");
            let b = dir.path().join("b.toml");
            symlink(&b, &a).unwrap();
            symlink(&a, &b).unwrap();

            write_atomic(&a, b"new", &AtomicWriteConfig::default()).unwrap();

            let metadata = fs::symlink_metadata(&a).unwrap();
            assert!(!metadata.file_type().is_symlink(), "link is replaced");
            assert_eq!(fs::read_to_string(&a).unwrap(), "new");
        }

        #[test]
        fn test_write_atomic_reports_a_parent_that_is_a_regular_file() {
            let dir = TempDir::new().unwrap();
            let file = dir.path().join("plain-file");
            fs::write(&file, "x").unwrap();
            // A file used as a directory.
            let target = file.join("child.toml");

            let result = write_atomic(&target, b"new", &AtomicWriteConfig::default());

            match result {
                Err(StoreError::IoError {
                    operation, context, ..
                }) => {
                    assert_eq!(operation, IoOperationKind::CreateDir);
                    assert_eq!(context.as_deref(), Some("parent directory"));
                }
                other => panic!("expected IoError(CreateDir), got {:?}", other),
            }
        }

        #[test]
        fn test_existing_mode_reports_metadata_errors_other_than_not_found() {
            let dir = TempDir::new().unwrap();
            let file = dir.path().join("plain-file");
            fs::write(&file, "x").unwrap();
            // A file used as a directory: metadata fails with something other than NotFound.
            let target = file.join("child.toml");

            let result = existing_mode(&target);

            match result {
                Err(StoreError::IoError {
                    operation, context, ..
                }) => {
                    assert_eq!(operation, IoOperationKind::Read);
                    assert_eq!(context.as_deref(), Some("existing file metadata"));
                }
                other => panic!("expected IoError(Read), got {:?}", other),
            }
        }

        #[test]
        fn test_existing_mode_is_none_for_a_missing_file() {
            let dir = TempDir::new().unwrap();

            assert_eq!(
                existing_mode(&dir.path().join("missing.toml")).unwrap(),
                None
            );
        }

        #[test]
        fn test_create_temp_file_applies_the_mode() {
            let dir = TempDir::new().unwrap();
            let path = dir.path().join(".config.toml.tmp.mode");

            let (file, _) = create_temp_file(Some(0o640), || Ok(path.clone())).unwrap();
            drop(file);

            // The umask can only remove bits at creation, never add any.
            assert_eq!(mode_of(&path) & !0o640, 0);
        }
    }
}
