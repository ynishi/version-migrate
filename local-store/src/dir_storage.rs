//! Raw directory-based storage for one-file-per-entity persistence.
//!
//! Provides atomic IO operations (atomic rename, fsync, retry) without any
//! migration or versioning logic.  Schema evolution is the caller's responsibility.
//!
//! # Crux constraint compliance
//!
//! - This module contains **no** reference to `Migrator`, `ConfigMigrator`,
//!   `Queryable`, `MigrationError`, or `version_migrate`.
//! - All public APIs accept `category` / `entity_name` / `id` as
//!   `impl Into<String>` (never a concrete enum type).

use crate::{
    atomic_io::{self, Probed},
    errors::{IoOperationKind, StoreError},
    AppPaths,
};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use std::fs;
use std::path::{Path, PathBuf};

// Re-export shared types from storage module so callers can use them from
// a single import path.
pub use crate::storage::{AtomicWriteConfig, FormatStrategy};

/// The error for a path whose metadata could not be read for a reason other
/// than "it does not exist". `context` says which variant (sync or async) hit
/// it.
fn metadata_error(path: &Path, error: &std::io::Error, context: &str) -> StoreError {
    StoreError::IoError {
        operation: IoOperationKind::Read,
        path: path.display().to_string(),
        context: Some(context.to_string()),
        error: error.to_string(),
    }
}

// ============================================================================
// Configuration types
// ============================================================================

/// File-naming encoding strategy for entity IDs.
///
/// Determines how entity IDs are encoded into filesystem-safe filenames.
///
/// Empty IDs are rejected by every strategy (they would produce a hidden
/// dot-file invisible to `list_ids`).
///
/// # Case-insensitive filesystems
///
/// All strategies produce case-sensitive filenames. On case-insensitive
/// filesystems (macOS / Windows defaults), two IDs that differ only in case
/// (`Direct`), or whose encoded forms differ only in case (`Base64`), map to
/// the same file and silently overwrite each other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum FilenameEncoding {
    /// Use the ID directly as the filename.
    ///
    /// Only IDs consisting entirely of ASCII alphanumeric characters, `-`, and
    /// `_` are accepted; any other character causes a `StoreError::FilenameEncoding`
    /// error.
    #[default]
    Direct,
    /// URL-encode the ID so that special characters become percent-escaped
    /// sequences that are safe to use in a filename.
    UrlEncode,
    /// Base64-encode the ID using the URL-safe alphabet without padding.
    Base64,
}

/// Strategy configuration for directory-based storage operations.
#[derive(Debug, Clone)]
pub struct DirStorageStrategy {
    /// File format to use for serialisation (JSON or TOML).
    pub format: FormatStrategy,
    /// Atomic write configuration (retry count, temp-file cleanup).
    pub atomic_write: AtomicWriteConfig,
    /// Custom file extension.  When `None` the extension is derived from
    /// `format` (`"json"` or `"toml"`).
    pub extension: Option<String>,
    /// Filename encoding strategy for entity IDs.
    pub filename_encoding: FilenameEncoding,
}

impl Default for DirStorageStrategy {
    fn default() -> Self {
        Self {
            format: FormatStrategy::Json,
            atomic_write: AtomicWriteConfig::default(),
            extension: None,
            filename_encoding: FilenameEncoding::default(),
        }
    }
}

impl DirStorageStrategy {
    /// Create a new strategy with default values.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the file format.
    ///
    /// # Arguments
    ///
    /// * `format` - `FormatStrategy::Json` or `FormatStrategy::Toml`.
    ///
    /// # Returns
    ///
    /// `self` with the updated format (builder pattern).
    pub fn with_format(mut self, format: FormatStrategy) -> Self {
        self.format = format;
        self
    }

    /// Set a custom file extension.
    ///
    /// # Arguments
    ///
    /// * `ext` - Extension string without the leading dot (e.g. `"json"`).
    ///
    /// # Returns
    ///
    /// `self` with the updated extension (builder pattern).
    pub fn with_extension(mut self, ext: impl Into<String>) -> Self {
        self.extension = Some(ext.into());
        self
    }

    /// Set the filename encoding strategy.
    ///
    /// # Arguments
    ///
    /// * `encoding` - One of `FilenameEncoding::Direct`, `UrlEncode`, or `Base64`.
    ///
    /// # Returns
    ///
    /// `self` with the updated encoding (builder pattern).
    pub fn with_filename_encoding(mut self, encoding: FilenameEncoding) -> Self {
        self.filename_encoding = encoding;
        self
    }

    /// Set the retry count for atomic writes.
    ///
    /// # Arguments
    ///
    /// * `count` - Number of rename attempts before returning an error.
    ///
    /// # Returns
    ///
    /// `self` with the updated retry count (builder pattern).
    pub fn with_retry_count(mut self, count: usize) -> Self {
        self.atomic_write.retry_count = count;
        self
    }

    /// Set whether to clean up orphaned temporary files.
    ///
    /// # Arguments
    ///
    /// * `cleanup` - When `true`, stale `.tmp.*` files are removed after every
    ///   successful atomic write (best-effort; errors are silently ignored).
    ///
    /// # Returns
    ///
    /// `self` with the updated cleanup flag (builder pattern).
    pub fn with_cleanup(mut self, cleanup: bool) -> Self {
        self.atomic_write.cleanup_tmp_files = cleanup;
        self
    }

    /// Returns the effective file extension for this strategy.
    ///
    /// Uses `self.extension` when set; otherwise derives `"json"` or `"toml"`
    /// from `self.format`.
    pub fn get_extension(&self) -> String {
        self.extension.clone().unwrap_or_else(|| match self.format {
            FormatStrategy::Json => "json".to_string(),
            FormatStrategy::Toml => "toml".to_string(),
        })
    }
}

// ============================================================================
// Sync DirStorage
// ============================================================================

/// Raw directory-based entity storage with atomic-write guarantees.
///
/// Manages one file per entity and provides:
///
/// - **Atomicity**: writes use a temporary file followed by an atomic rename.
/// - **Durability**: `fsync` is called before the rename.
/// - **Idempotent delete**: calling `delete` on a missing ID returns `Ok(())`.
///
/// This type holds no `Migrator` and performs no schema migration.
/// Content is stored and retrieved as opaque UTF-8 strings; callers are
/// responsible for any serialisation/deserialisation.
pub struct DirStorage {
    /// Resolved absolute path to the storage directory.
    base_path: PathBuf,
    /// Storage strategy (format, encoding, atomic-write config).
    strategy: DirStorageStrategy,
}

impl DirStorage {
    /// Create a new `DirStorage` instance.
    ///
    /// # Arguments
    ///
    /// * `paths` - Application path manager used to resolve `data_dir`.
    /// * `category` - Sub-directory name appended to `data_dir` (e.g. `"sessions"`).
    /// * `strategy` - Storage strategy configuration.
    ///
    /// # Returns
    ///
    /// `Ok(DirStorage)` with `base_path = data_dir/category`.
    ///
    /// # Errors
    ///
    /// Returns `StoreError::HomeDirNotFound` if `data_dir` cannot be resolved,
    /// or `StoreError::IoError { operation: CreateDir, … }` if the base
    /// directory cannot be created, cannot be checked, or exists but is not a
    /// directory.
    pub fn new(
        paths: AppPaths,
        category: impl Into<String>,
        strategy: DirStorageStrategy,
    ) -> Result<Self, StoreError> {
        let category: String = category.into();
        let base_path = paths.data_dir()?.join(&category);

        atomic_io::ensure_dir(&base_path, Some("storage base directory"))?;

        Ok(Self {
            base_path,
            strategy,
        })
    }

    /// Write raw string content for an entity, atomically.
    ///
    /// # Arguments
    ///
    /// * `entity_name` - Logical entity type name (informational; not used in
    ///   the file path).
    /// * `id` - Unique identifier for this entity (encoded into the filename).
    /// * `content` - UTF-8 string to persist verbatim.
    ///
    /// # Returns
    ///
    /// `Ok(())` on success.
    ///
    /// # Errors
    ///
    /// - `StoreError::FilenameEncoding` if `id` cannot be encoded with the
    ///   configured strategy.
    /// - `StoreError::IoError` if the file cannot be written.
    pub fn save_raw_string(
        &self,
        _entity_name: impl Into<String>,
        id: impl Into<String>,
        content: &str,
    ) -> Result<(), StoreError> {
        let id: String = id.into();
        let file_path = self.id_to_path(&id)?;
        self.atomic_write(&file_path, content)?;
        Ok(())
    }

    /// Read the raw string content for an entity.
    ///
    /// # Arguments
    ///
    /// * `id` - Unique identifier for the entity.
    ///
    /// # Returns
    ///
    /// The UTF-8 string content stored for `id`.
    ///
    /// # Errors
    ///
    /// - `StoreError::FilenameEncoding` if `id` cannot be encoded.
    /// - `StoreError::IoError { operation: Read, … }` if the file is missing
    ///   (the value of [`StoreError::file_not_found`]) or cannot be read (the
    ///   `error` is then the text of the operating system's error).
    pub fn load_raw_string(&self, id: impl Into<String>) -> Result<String, StoreError> {
        let id: String = id.into();
        let file_path = self.id_to_path(&id)?;

        match atomic_io::probe(fs::read_to_string(&file_path)) {
            Ok(Probed::Found(content)) => Ok(content),
            Ok(Probed::Missing) => Err(StoreError::file_not_found(&file_path)),
            Err(e) => Err(StoreError::IoError {
                operation: IoOperationKind::Read,
                path: file_path.display().to_string(),
                context: None,
                error: e.to_string(),
            }),
        }
    }

    /// List all entity IDs stored in the base directory.
    ///
    /// Only files whose extension matches `strategy.get_extension()` are
    /// included.  Temporary files (`.tmp.*`) are excluded because their
    /// extension is `tmp`, not the configured extension.
    ///
    /// # Returns
    ///
    /// A sorted `Vec<String>` of decoded entity IDs.
    ///
    /// # Errors
    ///
    /// - `StoreError::IoError { operation: ReadDir, … }` if the directory
    ///   cannot be read.
    /// - `StoreError::IoError { operation: Read, … }` if an entry with the
    ///   configured extension cannot be checked (for example a symlink loop).
    ///   An entry that disappeared since the directory was read, and a dangling
    ///   symlink, are skipped.
    /// - `StoreError::FilenameEncoding` if a filename cannot be decoded.
    pub fn list_ids(&self) -> Result<Vec<String>, StoreError> {
        let entries = fs::read_dir(&self.base_path).map_err(|e| StoreError::IoError {
            operation: IoOperationKind::ReadDir,
            path: self.base_path.display().to_string(),
            context: None,
            error: e.to_string(),
        })?;

        let extension = self.strategy.get_extension();
        let mut ids = Vec::new();

        for entry in entries {
            let entry = entry.map_err(|e| StoreError::IoError {
                operation: IoOperationKind::ReadDir,
                path: self.base_path.display().to_string(),
                context: Some("directory entry".to_string()),
                error: e.to_string(),
            })?;

            let path = entry.path();

            // Only entries with the configured extension are checked.
            if !path
                .extension()
                .is_some_and(|ext| ext == extension.as_str())
            {
                continue;
            }

            match atomic_io::probe(fs::metadata(&path)) {
                Ok(Probed::Found(metadata)) if metadata.is_file() => {
                    if let Some(id) = self.path_to_id(&path)? {
                        ids.push(id);
                    }
                }
                // Not a file, or gone since the directory was read (a dangling
                // symlink included): not an entity.
                Ok(Probed::Found(_)) | Ok(Probed::Missing) => {}
                Err(e) => return Err(metadata_error(&path, &e, "metadata")),
            }
        }

        ids.sort();
        Ok(ids)
    }

    /// Check whether an entity file exists.
    ///
    /// # Arguments
    ///
    /// * `id` - Entity identifier.
    ///
    /// # Returns
    ///
    /// `true` if the encoded file exists and is a regular file; `false`
    /// if there is nothing at the path (a dangling symlink included) or it is
    /// not a regular file.
    ///
    /// # Errors
    ///
    /// - `StoreError::FilenameEncoding` if `id` cannot be encoded.
    /// - `StoreError::IoError { operation: Read, context: Some("metadata"), … }`
    ///   if the path cannot be checked (for example a parent directory cannot be
    ///   read, or a path component is not a directory). This is not reported as
    ///   `Ok(false)`.
    pub fn exists(&self, id: impl Into<String>) -> Result<bool, StoreError> {
        let id: String = id.into();
        let file_path = self.id_to_path(&id)?;

        match atomic_io::probe(fs::metadata(&file_path)) {
            Ok(Probed::Found(metadata)) => Ok(metadata.is_file()),
            Ok(Probed::Missing) => Ok(false),
            Err(e) => Err(metadata_error(&file_path, &e, "metadata")),
        }
    }

    /// Delete the file associated with an entity ID.
    ///
    /// This operation is **idempotent**: if the file does not exist, `Ok(())`
    /// is returned without error (matches original behaviour at
    /// `dir_storage.rs:760-775`).
    ///
    /// # Arguments
    ///
    /// * `id` - Entity identifier.
    ///
    /// # Returns
    ///
    /// `Ok(())` whether or not the file existed.
    ///
    /// # Errors
    ///
    /// - `StoreError::FilenameEncoding` if `id` cannot be encoded.
    /// - `StoreError::IoError { operation: Delete, … }` if the file cannot be
    ///   removed, including when it cannot be determined whether it exists (for
    ///   example a path component is not a directory). Only "there is no such
    ///   file" is `Ok(())`. A dangling symlink is removed (the link itself).
    pub fn delete(&self, id: impl Into<String>) -> Result<(), StoreError> {
        let id: String = id.into();
        let file_path = self.id_to_path(&id)?;

        match atomic_io::probe(fs::remove_file(&file_path)) {
            Ok(Probed::Found(())) | Ok(Probed::Missing) => Ok(()),
            Err(e) => Err(StoreError::IoError {
                operation: IoOperationKind::Delete,
                path: file_path.display().to_string(),
                context: None,
                error: e.to_string(),
            }),
        }
    }

    /// Returns a reference to the resolved base directory path.
    ///
    /// # Returns
    ///
    /// The absolute `Path` at which entity files are stored.
    pub fn base_path(&self) -> &Path {
        &self.base_path
    }

    // =========================================================================
    // Private helpers
    // =========================================================================

    /// Encode `id` and build the full file path for it.
    ///
    /// # Errors
    ///
    /// `StoreError::FilenameEncoding` if the encoding strategy rejects the ID.
    fn id_to_path(&self, id: &str) -> Result<PathBuf, StoreError> {
        let encoded_id = self.encode_id(id)?;
        let extension = self.strategy.get_extension();
        let filename = format!("{}.{}", encoded_id, extension);
        Ok(self.base_path.join(filename))
    }

    /// Encode an entity ID to a filesystem-safe stem using the configured
    /// encoding strategy.
    ///
    /// # Arguments
    ///
    /// * `id` - Raw entity identifier string.
    ///
    /// # Returns
    ///
    /// The encoded stem (without extension).
    ///
    /// # Errors
    ///
    /// `StoreError::FilenameEncoding { id, reason }` when:
    /// - `id` is empty (any mode).
    /// - `Direct` mode and `id` contains characters outside `[A-Za-z0-9\-_]`.
    fn encode_id(&self, id: &str) -> Result<String, StoreError> {
        if id.is_empty() {
            return Err(StoreError::FilenameEncoding {
                id: String::new(),
                reason: "empty ID is not allowed (it would produce a hidden dot-file \
                     invisible to list_ids)"
                    .to_string(),
            });
        }
        match self.strategy.filename_encoding {
            FilenameEncoding::Direct => {
                if id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                {
                    Ok(id.to_string())
                } else {
                    Err(StoreError::FilenameEncoding {
                        id: id.to_string(),
                        reason: "ID contains invalid characters for Direct encoding. \
                             Only alphanumeric, '-', and '_' are allowed."
                            .to_string(),
                    })
                }
            }
            FilenameEncoding::UrlEncode => Ok(urlencoding::encode(id).into_owned()),
            FilenameEncoding::Base64 => Ok(URL_SAFE_NO_PAD.encode(id.as_bytes())),
        }
    }

    /// Decode a filename stem back to the original entity ID.
    ///
    /// # Arguments
    ///
    /// * `filename_stem` - The file name without extension.
    ///
    /// # Returns
    ///
    /// The decoded entity ID string.
    ///
    /// # Errors
    ///
    /// `StoreError::FilenameEncoding { id, reason }` when decoding fails.
    fn decode_id(&self, filename_stem: &str) -> Result<String, StoreError> {
        match self.strategy.filename_encoding {
            FilenameEncoding::Direct => Ok(filename_stem.to_string()),
            FilenameEncoding::UrlEncode => urlencoding::decode(filename_stem)
                .map(|s| s.into_owned())
                .map_err(|e| StoreError::FilenameEncoding {
                    id: filename_stem.to_string(),
                    reason: format!("Failed to URL-decode filename: {}", e),
                }),
            FilenameEncoding::Base64 => URL_SAFE_NO_PAD
                .decode(filename_stem.as_bytes())
                .map_err(|e| StoreError::FilenameEncoding {
                    id: filename_stem.to_string(),
                    reason: format!("Failed to Base64-decode filename: {}", e),
                })
                .and_then(|bytes| {
                    String::from_utf8(bytes).map_err(|e| StoreError::FilenameEncoding {
                        id: filename_stem.to_string(),
                        reason: format!("Failed to convert Base64-decoded bytes to UTF-8: {}", e),
                    })
                }),
        }
    }

    /// Extract the entity ID from an absolute file path.
    ///
    /// # Returns
    ///
    /// `Some(id)` when a valid stem is found; `None` when the path has no stem.
    ///
    /// # Errors
    ///
    /// `StoreError::FilenameEncoding` if the stem cannot be decoded.
    fn path_to_id(&self, path: &Path) -> Result<Option<String>, StoreError> {
        let file_stem = match path.file_stem() {
            Some(stem) => stem.to_string_lossy(),
            None => return Ok(None),
        };
        let id = self.decode_id(&file_stem)?;
        Ok(Some(id))
    }

    /// Write `content` to `path` atomically (tmp file + fsync + rename).
    ///
    /// On Unix, an existing file keeps its permission bits (`mode & 0o777`).
    /// See [`atomic_io::write_atomic`].
    ///
    /// # Arguments
    ///
    /// * `path` - Final target path.
    /// * `content` - UTF-8 string to write.
    ///
    /// # Errors
    ///
    /// `StoreError::IoError` if any step (create / write / sync / rename) fails.
    fn atomic_write(&self, path: &Path, content: &str) -> Result<(), StoreError> {
        atomic_io::write_atomic(path, content.as_bytes(), &self.strategy.atomic_write)
    }
}

// ============================================================================
// Async implementation
// ============================================================================

#[cfg(feature = "async")]
pub use async_impl::AsyncDirStorage;

#[cfg(feature = "async")]
mod async_impl {
    use super::{metadata_error, DirStorageStrategy, FilenameEncoding};
    use crate::{
        atomic_io::{self, Probed},
        errors::{IoOperationKind, StoreError},
        AppPaths,
    };
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    use std::path::{Path, PathBuf};

    /// Async version of [`DirStorage`](super::DirStorage).
    ///
    /// Provides the same raw IO guarantees (atomic rename, fsync, retry) using
    /// `tokio::fs` for non-blocking operation.
    ///
    /// # Crux constraint compliance
    ///
    /// This struct contains no reference to `Migrator`, `ConfigMigrator`,
    /// `Queryable`, `MigrationError`, or `version_migrate`.
    pub struct AsyncDirStorage {
        /// Resolved absolute path to the storage directory.
        base_path: PathBuf,
        /// Storage strategy (format, encoding, atomic-write config).
        strategy: DirStorageStrategy,
    }

    impl AsyncDirStorage {
        /// Create a new `AsyncDirStorage` instance (async).
        ///
        /// # Arguments
        ///
        /// * `paths` - Application path manager.
        /// * `category` - Sub-directory name appended to `data_dir`.
        /// * `strategy` - Storage strategy configuration.
        ///
        /// # Returns
        ///
        /// `Ok(AsyncDirStorage)` with `base_path = data_dir/category`.
        ///
        /// # Errors
        ///
        /// `StoreError::HomeDirNotFound` or `StoreError::IoError { operation:
        /// CreateDir, … }` (the base directory cannot be created, cannot be
        /// checked, or exists but is not a directory).
        pub async fn new(
            paths: AppPaths,
            category: impl Into<String>,
            strategy: DirStorageStrategy,
        ) -> Result<Self, StoreError> {
            let category: String = category.into();
            let base_path = paths.data_dir()?.join(&category);

            atomic_io::async_io::ensure_dir(&base_path, Some("storage base directory (async)"))
                .await?;

            Ok(Self {
                base_path,
                strategy,
            })
        }

        /// Write raw string content for an entity, atomically (async).
        ///
        /// # Arguments
        ///
        /// * `entity_name` - Logical entity type name (informational).
        /// * `id` - Unique identifier (encoded into the filename).
        /// * `content` - UTF-8 string to persist verbatim.
        ///
        /// # Returns
        ///
        /// `Ok(())` on success.
        ///
        /// # Errors
        ///
        /// `StoreError::FilenameEncoding` or `StoreError::IoError`.
        pub async fn save_raw_string(
            &self,
            _entity_name: impl Into<String>,
            id: impl Into<String>,
            content: &str,
        ) -> Result<(), StoreError> {
            let id: String = id.into();
            let file_path = self.id_to_path(&id)?;
            self.atomic_write(&file_path, content).await?;
            Ok(())
        }

        /// Read the raw string content for an entity (async).
        ///
        /// # Arguments
        ///
        /// * `id` - Unique identifier for the entity.
        ///
        /// # Returns
        ///
        /// The UTF-8 string content stored for `id`.
        ///
        /// # Errors
        ///
        /// `StoreError::FilenameEncoding` or `StoreError::IoError { operation:
        /// Read, … }`. A missing file is the value of
        /// [`StoreError::file_not_found`]; for any other failure the `error`
        /// is the text of the operating system's error.
        pub async fn load_raw_string(&self, id: impl Into<String>) -> Result<String, StoreError> {
            let id: String = id.into();
            let file_path = self.id_to_path(&id)?;

            match atomic_io::probe(tokio::fs::read_to_string(&file_path).await) {
                Ok(Probed::Found(content)) => Ok(content),
                Ok(Probed::Missing) => Err(StoreError::file_not_found(&file_path)),
                Err(e) => Err(StoreError::IoError {
                    operation: IoOperationKind::Read,
                    path: file_path.display().to_string(),
                    context: None,
                    error: e.to_string(),
                }),
            }
        }

        /// List all entity IDs stored in the base directory (async).
        ///
        /// Only files matching `strategy.get_extension()` are included;
        /// `.tmp.*` files are excluded.
        ///
        /// # Returns
        ///
        /// A sorted `Vec<String>` of decoded entity IDs.
        ///
        /// # Errors
        ///
        /// `StoreError::IoError { operation: ReadDir, … }`,
        /// `StoreError::IoError { operation: Read, … }` if an entry with the
        /// configured extension cannot be checked (an entry that disappeared
        /// since the directory was read, and a dangling symlink, are skipped),
        /// or `StoreError::FilenameEncoding`.
        pub async fn list_ids(&self) -> Result<Vec<String>, StoreError> {
            let mut entries =
                tokio::fs::read_dir(&self.base_path)
                    .await
                    .map_err(|e| StoreError::IoError {
                        operation: IoOperationKind::ReadDir,
                        path: self.base_path.display().to_string(),
                        context: None,
                        error: e.to_string(),
                    })?;

            let extension = self.strategy.get_extension();
            let mut ids = Vec::new();

            while let Some(entry) = entries
                .next_entry()
                .await
                .map_err(|e| StoreError::IoError {
                    operation: IoOperationKind::ReadDir,
                    path: self.base_path.display().to_string(),
                    context: Some("directory entry (async)".to_string()),
                    error: e.to_string(),
                })?
            {
                let path = entry.path();

                // Only entries with the configured extension are checked.
                if !path
                    .extension()
                    .is_some_and(|ext| ext == extension.as_str())
                {
                    continue;
                }

                match atomic_io::probe(tokio::fs::metadata(&path).await) {
                    Ok(Probed::Found(metadata)) if metadata.is_file() => {
                        if let Some(id) = self.path_to_id(&path)? {
                            ids.push(id);
                        }
                    }
                    // Not a file, or gone since the directory was read (a
                    // dangling symlink included): not an entity.
                    Ok(Probed::Found(_)) | Ok(Probed::Missing) => {}
                    Err(e) => return Err(metadata_error(&path, &e, "metadata (async)")),
                }
            }

            ids.sort();
            Ok(ids)
        }

        /// Check whether an entity file exists (async).
        ///
        /// # Arguments
        ///
        /// * `id` - Entity identifier.
        ///
        /// # Returns
        ///
        /// `true` if the encoded file exists and is a regular file; `false`
        /// if there is nothing at the path (a dangling symlink included) or it
        /// is not a regular file.
        ///
        /// # Errors
        ///
        /// - `StoreError::FilenameEncoding` if `id` cannot be encoded.
        /// - `StoreError::IoError { operation: Read, context: Some("metadata
        ///   (async)"), … }` if the path cannot be checked (for example a
        ///   parent directory cannot be read, or a path component is not a
        ///   directory). This is not reported as `Ok(false)`.
        pub async fn exists(&self, id: impl Into<String>) -> Result<bool, StoreError> {
            let id: String = id.into();
            let file_path = self.id_to_path(&id)?;

            match atomic_io::probe(tokio::fs::metadata(&file_path).await) {
                Ok(Probed::Found(metadata)) => Ok(metadata.is_file()),
                Ok(Probed::Missing) => Ok(false),
                Err(e) => Err(metadata_error(&file_path, &e, "metadata (async)")),
            }
        }

        /// Delete the file associated with an entity ID (async).
        ///
        /// This operation is **idempotent**: missing files return `Ok(())`.
        ///
        /// # Arguments
        ///
        /// * `id` - Entity identifier.
        ///
        /// # Returns
        ///
        /// `Ok(())` whether or not the file existed.
        ///
        /// # Errors
        ///
        /// `StoreError::FilenameEncoding` or `StoreError::IoError { operation:
        /// Delete, … }`. Only "there is no such file" is `Ok(())`; a failure
        /// to determine whether the file exists is an error. A dangling
        /// symlink is removed (the link itself).
        pub async fn delete(&self, id: impl Into<String>) -> Result<(), StoreError> {
            let id: String = id.into();
            let file_path = self.id_to_path(&id)?;

            match atomic_io::probe(tokio::fs::remove_file(&file_path).await) {
                Ok(Probed::Found(())) | Ok(Probed::Missing) => Ok(()),
                Err(e) => Err(StoreError::IoError {
                    operation: IoOperationKind::Delete,
                    path: file_path.display().to_string(),
                    context: None,
                    error: e.to_string(),
                }),
            }
        }

        /// Returns a reference to the resolved base directory path.
        ///
        /// # Returns
        ///
        /// The absolute `Path` at which entity files are stored.
        pub fn base_path(&self) -> &Path {
            &self.base_path
        }

        // =================================================================
        // Private helpers (async)
        // =================================================================

        fn id_to_path(&self, id: &str) -> Result<PathBuf, StoreError> {
            let encoded_id = self.encode_id(id)?;
            let extension = self.strategy.get_extension();
            let filename = format!("{}.{}", encoded_id, extension);
            Ok(self.base_path.join(filename))
        }

        fn encode_id(&self, id: &str) -> Result<String, StoreError> {
            match self.strategy.filename_encoding {
                FilenameEncoding::Direct => {
                    if id
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                    {
                        Ok(id.to_string())
                    } else {
                        Err(StoreError::FilenameEncoding {
                            id: id.to_string(),
                            reason: "ID contains invalid characters for Direct encoding. \
                                 Only alphanumeric, '-', and '_' are allowed."
                                .to_string(),
                        })
                    }
                }
                FilenameEncoding::UrlEncode => Ok(urlencoding::encode(id).into_owned()),
                FilenameEncoding::Base64 => Ok(URL_SAFE_NO_PAD.encode(id.as_bytes())),
            }
        }

        fn decode_id(&self, filename_stem: &str) -> Result<String, StoreError> {
            match self.strategy.filename_encoding {
                FilenameEncoding::Direct => Ok(filename_stem.to_string()),
                FilenameEncoding::UrlEncode => urlencoding::decode(filename_stem)
                    .map(|s| s.into_owned())
                    .map_err(|e| StoreError::FilenameEncoding {
                        id: filename_stem.to_string(),
                        reason: format!("Failed to URL-decode filename: {}", e),
                    }),
                FilenameEncoding::Base64 => URL_SAFE_NO_PAD
                    .decode(filename_stem.as_bytes())
                    .map_err(|e| StoreError::FilenameEncoding {
                        id: filename_stem.to_string(),
                        reason: format!("Failed to Base64-decode filename: {}", e),
                    })
                    .and_then(|bytes| {
                        String::from_utf8(bytes).map_err(|e| StoreError::FilenameEncoding {
                            id: filename_stem.to_string(),
                            reason: format!(
                                "Failed to convert Base64-decoded bytes to UTF-8: {}",
                                e
                            ),
                        })
                    }),
            }
        }

        fn path_to_id(&self, path: &Path) -> Result<Option<String>, StoreError> {
            let file_stem = match path.file_stem() {
                Some(stem) => stem.to_string_lossy(),
                None => return Ok(None),
            };
            let id = self.decode_id(&file_stem)?;
            Ok(Some(id))
        }

        /// Write `content` to `path` atomically (async).
        ///
        /// On Unix, an existing file keeps its permission bits (`mode & 0o777`).
        /// See [`atomic_io::async_io::write_atomic`].
        async fn atomic_write(&self, path: &Path, content: &str) -> Result<(), StoreError> {
            atomic_io::async_io::write_atomic(path, content.as_bytes(), &self.strategy.atomic_write)
                .await
        }
    }

    // =========================================================================
    // Async tests
    // =========================================================================

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::{AppPaths, PathStrategy};
        use tempfile::TempDir;

        fn make_paths(dir: &TempDir) -> AppPaths {
            AppPaths::new("test-app")
                .data_strategy(PathStrategy::CustomBase(dir.path().to_path_buf()))
        }

        /// T1: new creates the storage directory.
        #[tokio::test]
        async fn test_async_new_creates_directory() {
            let tmp = TempDir::new().unwrap();
            let paths = make_paths(&tmp);
            let storage = AsyncDirStorage::new(paths, "sessions", DirStorageStrategy::default())
                .await
                .expect("AsyncDirStorage::new should succeed");
            assert!(
                storage.base_path().exists(),
                "base_path should be created by new"
            );
        }

        /// T1: save_raw_string + load_raw_string round-trip.
        #[tokio::test]
        async fn test_async_save_and_load_raw_string() {
            let tmp = TempDir::new().unwrap();
            let paths = make_paths(&tmp);
            let storage = AsyncDirStorage::new(paths, "items", DirStorageStrategy::default())
                .await
                .unwrap();

            storage
                .save_raw_string("item", "item-1", r#"{"value":42}"#)
                .await
                .expect("save_raw_string should succeed");

            let content = storage
                .load_raw_string("item-1")
                .await
                .expect("load_raw_string should succeed");
            assert_eq!(content, r#"{"value":42}"#);
        }

        /// Overwriting an entry keeps the permission bits of the existing file.
        #[cfg(unix)]
        #[tokio::test]
        async fn test_async_save_raw_string_keeps_the_mode_of_an_existing_file() {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};

            let tmp = TempDir::new().unwrap();
            let paths = make_paths(&tmp);
            let storage = AsyncDirStorage::new(paths, "items", DirStorageStrategy::default())
                .await
                .unwrap();
            storage
                .save_raw_string("item", "item-1", "old")
                .await
                .expect("save ok");
            let file = storage
                .base_path()
                .read_dir()
                .unwrap()
                .flatten()
                .map(|e| e.path())
                .next()
                .expect("one stored file");
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();

            storage
                .save_raw_string("item", "item-1", "new")
                .await
                .expect("save ok");

            assert_eq!(storage.load_raw_string("item-1").await.unwrap(), "new");
            assert_eq!(std::fs::metadata(&file).unwrap().mode() & 0o777, 0o600);
        }

        /// T2: load_raw_string on missing id returns IoError.
        #[tokio::test]
        async fn test_async_load_missing_id_returns_error() {
            let tmp = TempDir::new().unwrap();
            let paths = make_paths(&tmp);
            let storage = AsyncDirStorage::new(paths, "items", DirStorageStrategy::default())
                .await
                .unwrap();

            let result = storage.load_raw_string("nonexistent").await;
            assert!(result.is_err(), "loading missing id should return Err");
        }

        /// T3: delete is idempotent — deleting missing id returns Ok(()).
        #[tokio::test]
        async fn test_async_delete_idempotent() {
            let tmp = TempDir::new().unwrap();
            let paths = make_paths(&tmp);
            let storage = AsyncDirStorage::new(paths, "items", DirStorageStrategy::default())
                .await
                .unwrap();

            // Should not fail even though the file does not exist.
            storage
                .delete("no-such-id")
                .await
                .expect("delete of missing id should be Ok(())");
        }

        // ---- a failed check is not "does not exist" ------------------------

        /// Replace the base directory of `storage` with a regular file, so that
        /// `<base>/<id>.json` fails with "not a directory" instead of NotFound.
        #[cfg(unix)]
        fn replace_base_with_file(storage: &AsyncDirStorage) {
            std::fs::remove_dir_all(storage.base_path()).unwrap();
            std::fs::write(storage.base_path(), "not a directory").unwrap();
        }

        /// `StoreError::IoError` fields, or a panic that prints `err`.
        fn io_parts(err: StoreError) -> (IoOperationKind, Option<String>, String) {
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

        async fn new_storage(tmp: &TempDir) -> AsyncDirStorage {
            AsyncDirStorage::new(make_paths(tmp), "items", DirStorageStrategy::default())
                .await
                .unwrap()
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn test_async_exists_reports_a_check_that_failed() {
            let tmp = TempDir::new().unwrap();
            let storage = new_storage(&tmp).await;
            replace_base_with_file(&storage);

            let result = storage.exists("any").await;

            assert!(
                matches!(result, Err(StoreError::IoError { .. })),
                "expected Err(IoError), got {:?}",
                result
            );
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn test_async_delete_reports_a_check_that_failed() {
            let tmp = TempDir::new().unwrap();
            let storage = new_storage(&tmp).await;
            replace_base_with_file(&storage);

            let err = storage
                .delete("any")
                .await
                .expect_err("delete must not succeed");

            assert_eq!(io_parts(err).0, IoOperationKind::Delete);
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn test_async_load_raw_string_reports_a_check_that_failed() {
            let tmp = TempDir::new().unwrap();
            let storage = new_storage(&tmp).await;
            replace_base_with_file(&storage);

            let err = storage
                .load_raw_string("any")
                .await
                .expect_err("load must fail");

            let (operation, _, error) = io_parts(err);
            assert_eq!(operation, IoOperationKind::Read);
            assert_ne!(error, "File not found", "the OS error must be kept");
        }

        #[tokio::test]
        async fn test_async_new_fails_when_the_base_path_is_a_regular_file() {
            let tmp = TempDir::new().unwrap();
            let paths = make_paths(&tmp);
            std::fs::write(paths.data_dir().unwrap().join("items"), "x").unwrap();

            let result = AsyncDirStorage::new(paths, "items", DirStorageStrategy::default()).await;

            match result {
                Err(StoreError::IoError {
                    operation, context, ..
                }) => {
                    assert_eq!(operation, IoOperationKind::CreateDir);
                    assert_eq!(context.as_deref(), Some("storage base directory (async)"));
                }
                Err(other) => panic!("expected IoError(CreateDir), got {:?}", other),
                Ok(_) => panic!("expected an error"),
            }
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn test_async_list_ids_reports_a_matching_entry_that_cannot_be_checked() {
            let tmp = TempDir::new().unwrap();
            let storage = new_storage(&tmp).await;
            let loop_link = storage.base_path().join("a.json");
            std::os::unix::fs::symlink(&loop_link, &loop_link).unwrap();

            let err = storage.list_ids().await.expect_err("list_ids must fail");

            assert_eq!(io_parts(err).0, IoOperationKind::Read);
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn test_async_list_ids_does_not_check_entries_with_another_extension() {
            let tmp = TempDir::new().unwrap();
            let storage = new_storage(&tmp).await;
            let loop_link = storage.base_path().join("a.txt");
            std::os::unix::fs::symlink(&loop_link, &loop_link).unwrap();
            storage.save_raw_string("x", "real", "r").await.unwrap();

            assert_eq!(storage.list_ids().await.unwrap(), vec!["real".to_string()]);
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn test_async_list_ids_skips_a_dangling_symlink() {
            let tmp = TempDir::new().unwrap();
            let storage = new_storage(&tmp).await;
            std::os::unix::fs::symlink(
                storage.base_path().join("no-such-target"),
                storage.base_path().join("gone.json"),
            )
            .unwrap();
            storage.save_raw_string("x", "real", "r").await.unwrap();

            assert_eq!(storage.list_ids().await.unwrap(), vec!["real".to_string()]);
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn test_async_delete_removes_a_dangling_symlink() {
            let tmp = TempDir::new().unwrap();
            let storage = new_storage(&tmp).await;
            let link = storage.base_path().join("gone.json");
            std::os::unix::fs::symlink(storage.base_path().join("no-such-target"), &link).unwrap();
            assert!(!storage.exists("gone").await.unwrap(), "exists stays false");
            let (_, _, error) = io_parts(storage.load_raw_string("gone").await.unwrap_err());
            assert_eq!(error, "File not found", "load stays File not found");

            storage.delete("gone").await.expect("delete is Ok(())");

            assert!(
                std::fs::symlink_metadata(&link).is_err(),
                "the link itself must be removed"
            );
        }
    }
}

// ============================================================================
// Sync tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AppPaths, PathStrategy};
    use tempfile::TempDir;

    fn make_paths(dir: &TempDir) -> AppPaths {
        AppPaths::new("test-app").data_strategy(PathStrategy::CustomBase(dir.path().to_path_buf()))
    }

    // ---- T1: happy path --------------------------------------------------

    /// T1-a: DirStorage::new resolves base_path and creates the directory.
    #[test]
    fn test_new_creates_directory() {
        let tmp = TempDir::new().unwrap();
        let paths = make_paths(&tmp);
        let storage =
            DirStorage::new(paths, "sessions", DirStorageStrategy::default()).expect("new ok");
        assert!(storage.base_path().exists(), "base_path should be created");
        assert!(storage.base_path().is_dir());
    }

    /// T1-b: save_raw_string followed by load_raw_string yields the same string.
    #[test]
    fn test_save_and_load_raw_string_roundtrip() {
        let tmp = TempDir::new().unwrap();
        let paths = make_paths(&tmp);
        let storage =
            DirStorage::new(paths, "items", DirStorageStrategy::default()).expect("new ok");

        storage
            .save_raw_string("item", "item-1", r#"{"value":99}"#)
            .expect("save ok");
        let content = storage.load_raw_string("item-1").expect("load ok");
        assert_eq!(content, r#"{"value":99}"#);
    }

    /// Overwriting an entry keeps the permission bits of the existing file.
    #[cfg(unix)]
    #[test]
    fn test_save_raw_string_keeps_the_mode_of_an_existing_file() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let tmp = TempDir::new().unwrap();
        let paths = make_paths(&tmp);
        let storage =
            DirStorage::new(paths, "items", DirStorageStrategy::default()).expect("new ok");
        storage
            .save_raw_string("item", "item-1", "old")
            .expect("save ok");
        let file = storage
            .base_path()
            .read_dir()
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .next()
            .expect("one stored file");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();

        storage
            .save_raw_string("item", "item-1", "new")
            .expect("save ok");

        assert_eq!(storage.load_raw_string("item-1").unwrap(), "new");
        assert_eq!(std::fs::metadata(&file).unwrap().mode() & 0o777, 0o600);
    }

    /// T1-c: list_ids returns all stored IDs and excludes tmp files.
    #[test]
    fn test_list_ids_excludes_tmp_files() {
        let tmp = TempDir::new().unwrap();
        let paths = make_paths(&tmp);
        let storage =
            DirStorage::new(paths, "items", DirStorageStrategy::default()).expect("new ok");

        storage.save_raw_string("x", "alpha", "a").expect("save ok");
        storage.save_raw_string("x", "beta", "b").expect("save ok");

        // Manually drop a spurious .tmp file in the directory — should not appear.
        let tmp_file = storage.base_path().join(".alpha.json.tmp.99999");
        std::fs::write(&tmp_file, "garbage").unwrap();

        let ids = storage.list_ids().expect("list ok");
        assert_eq!(ids, vec!["alpha".to_string(), "beta".to_string()]);
    }

    /// T1-d: exists returns true for a stored id and false for an unknown id.
    #[test]
    fn test_exists_reflects_storage_state() {
        let tmp = TempDir::new().unwrap();
        let paths = make_paths(&tmp);
        let storage =
            DirStorage::new(paths, "items", DirStorageStrategy::default()).expect("new ok");

        storage
            .save_raw_string("x", "present", "hi")
            .expect("save ok");
        assert!(storage.exists("present").expect("exists ok"));
        assert!(!storage.exists("absent").expect("exists ok"));
    }

    // ---- T2: boundary / edge cases ---------------------------------------

    /// T2-a: empty string id is rejected by every encoding strategy.
    #[test]
    fn test_empty_id_rejected() {
        let tmp = TempDir::new().unwrap();
        for encoding in [
            FilenameEncoding::Direct,
            FilenameEncoding::UrlEncode,
            FilenameEncoding::Base64,
        ] {
            let paths = make_paths(&tmp);
            let strategy = DirStorageStrategy::default().with_filename_encoding(encoding);
            let storage = DirStorage::new(paths, "items", strategy).expect("new ok");
            let err = storage
                .save_raw_string("x", "", "content")
                .expect_err("empty id must be rejected");
            assert!(
                matches!(err, StoreError::FilenameEncoding { .. }),
                "expected FilenameEncoding error for {:?}, got: {:?}",
                encoding,
                err
            );
        }
    }

    /// T2-b: Direct encoding rejects an id with a slash.
    #[test]
    fn test_direct_encoding_rejects_slash() {
        let tmp = TempDir::new().unwrap();
        let paths = make_paths(&tmp);
        let storage =
            DirStorage::new(paths, "items", DirStorageStrategy::default()).expect("new ok");

        let err = storage
            .save_raw_string("x", "bad/id", "x")
            .expect_err("slash in id should fail");
        assert!(
            matches!(err, StoreError::FilenameEncoding { .. }),
            "expected FilenameEncoding error, got: {:?}",
            err
        );
    }

    /// T2-c: UrlEncode encoding round-trips an id with special characters.
    #[test]
    fn test_url_encode_roundtrip() {
        let tmp = TempDir::new().unwrap();
        let paths = make_paths(&tmp);
        let strategy =
            DirStorageStrategy::default().with_filename_encoding(FilenameEncoding::UrlEncode);
        let storage = DirStorage::new(paths, "items", strategy).expect("new ok");

        let special_id = "user@example.com/session 1";
        storage
            .save_raw_string("x", special_id, "data")
            .expect("save ok");
        let ids = storage.list_ids().expect("list ok");
        assert_eq!(ids, vec![special_id.to_string()]);
    }

    /// T2-d: Base64 encoding round-trips an id with special characters.
    #[test]
    fn test_base64_encode_roundtrip() {
        let tmp = TempDir::new().unwrap();
        let paths = make_paths(&tmp);
        let strategy =
            DirStorageStrategy::default().with_filename_encoding(FilenameEncoding::Base64);
        let storage = DirStorage::new(paths, "items", strategy).expect("new ok");

        let id = "hello world!";
        storage
            .save_raw_string("x", id, "base64-content")
            .expect("save ok");
        let loaded = storage.load_raw_string(id).expect("load ok");
        assert_eq!(loaded, "base64-content");
    }

    // ---- T3: error paths -------------------------------------------------

    /// T3-a: load_raw_string on a missing id returns StoreError::IoError.
    #[test]
    fn test_load_missing_id_returns_error() {
        let tmp = TempDir::new().unwrap();
        let paths = make_paths(&tmp);
        let storage =
            DirStorage::new(paths, "items", DirStorageStrategy::default()).expect("new ok");

        let result = storage.load_raw_string("nonexistent");
        assert!(result.is_err(), "should return Err for missing id");
        if let Err(StoreError::IoError {
            operation,
            context,
            error,
            ..
        }) = result
        {
            assert_eq!(operation, IoOperationKind::Read);
            assert!(context.is_none());
            assert!(error.contains("not found") || error.contains("File not found"));
        } else {
            panic!("expected IoError(Read)");
        }
    }

    /// T3-b: delete is idempotent — deleting a missing id returns Ok(()).
    #[test]
    fn test_delete_idempotent_missing_id() {
        let tmp = TempDir::new().unwrap();
        let paths = make_paths(&tmp);
        let storage =
            DirStorage::new(paths, "items", DirStorageStrategy::default()).expect("new ok");

        // Must return Ok(()) without error (R-S2-3 compliance).
        storage
            .delete("does-not-exist")
            .expect("delete of missing id should be Ok(())");
    }

    /// T3-c: Direct encoding of id with space returns FilenameEncoding error.
    #[test]
    fn test_direct_encoding_error_on_space() {
        let tmp = TempDir::new().unwrap();
        let paths = make_paths(&tmp);
        let storage =
            DirStorage::new(paths, "items", DirStorageStrategy::default()).expect("new ok");

        let err = storage
            .save_raw_string("x", "has space", "x")
            .expect_err("space in id should fail Direct encoding");
        assert!(
            matches!(err, StoreError::FilenameEncoding { .. }),
            "expected FilenameEncoding, got {:?}",
            err
        );
    }

    // ---- T4: a failed check is not "does not exist" ----------------------

    /// Replace the base directory of `storage` with a regular file, so that
    /// `<base>/<id>.json` fails with "not a directory" instead of NotFound.
    #[cfg(unix)]
    fn replace_base_with_file(storage: &DirStorage) {
        std::fs::remove_dir_all(storage.base_path()).unwrap();
        std::fs::write(storage.base_path(), "not a directory").unwrap();
    }

    /// `StoreError::IoError` fields, or a panic that prints `err`.
    fn io_parts(err: StoreError) -> (IoOperationKind, Option<String>, String) {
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

    #[cfg(unix)]
    #[test]
    fn test_exists_reports_a_check_that_failed() {
        let tmp = TempDir::new().unwrap();
        let storage =
            DirStorage::new(make_paths(&tmp), "items", DirStorageStrategy::default()).unwrap();
        replace_base_with_file(&storage);

        let result = storage.exists("any");

        assert!(
            matches!(result, Err(StoreError::IoError { .. })),
            "expected Err(IoError), got {:?}",
            result
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_delete_reports_a_check_that_failed() {
        let tmp = TempDir::new().unwrap();
        let storage =
            DirStorage::new(make_paths(&tmp), "items", DirStorageStrategy::default()).unwrap();
        replace_base_with_file(&storage);

        let err = storage.delete("any").expect_err("delete must not succeed");

        assert_eq!(io_parts(err).0, IoOperationKind::Delete);
    }

    #[cfg(unix)]
    #[test]
    fn test_load_raw_string_reports_a_check_that_failed() {
        let tmp = TempDir::new().unwrap();
        let storage =
            DirStorage::new(make_paths(&tmp), "items", DirStorageStrategy::default()).unwrap();
        replace_base_with_file(&storage);

        let err = storage.load_raw_string("any").expect_err("load must fail");

        let (operation, _, error) = io_parts(err);
        assert_eq!(operation, IoOperationKind::Read);
        assert_ne!(error, "File not found", "the OS error must be kept");
    }

    #[test]
    fn test_new_fails_when_the_base_path_is_a_regular_file() {
        let tmp = TempDir::new().unwrap();
        let paths = make_paths(&tmp);
        std::fs::write(paths.data_dir().unwrap().join("items"), "x").unwrap();

        let result = DirStorage::new(paths, "items", DirStorageStrategy::default());

        match result {
            Err(StoreError::IoError {
                operation, context, ..
            }) => {
                assert_eq!(operation, IoOperationKind::CreateDir);
                assert_eq!(context.as_deref(), Some("storage base directory"));
            }
            Err(other) => panic!("expected IoError(CreateDir), got {:?}", other),
            Ok(_) => panic!("expected an error"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_list_ids_reports_a_matching_entry_that_cannot_be_checked() {
        let tmp = TempDir::new().unwrap();
        let storage =
            DirStorage::new(make_paths(&tmp), "items", DirStorageStrategy::default()).unwrap();
        let loop_link = storage.base_path().join("a.json");
        std::os::unix::fs::symlink(&loop_link, &loop_link).unwrap();

        let err = storage.list_ids().expect_err("list_ids must fail");

        assert_eq!(io_parts(err).0, IoOperationKind::Read);
    }

    #[cfg(unix)]
    #[test]
    fn test_list_ids_does_not_check_entries_with_another_extension() {
        let tmp = TempDir::new().unwrap();
        let storage =
            DirStorage::new(make_paths(&tmp), "items", DirStorageStrategy::default()).unwrap();
        let loop_link = storage.base_path().join("a.txt");
        std::os::unix::fs::symlink(&loop_link, &loop_link).unwrap();
        storage.save_raw_string("x", "real", "r").unwrap();

        assert_eq!(storage.list_ids().unwrap(), vec!["real".to_string()]);
    }

    #[cfg(unix)]
    #[test]
    fn test_list_ids_skips_a_dangling_symlink() {
        let tmp = TempDir::new().unwrap();
        let storage =
            DirStorage::new(make_paths(&tmp), "items", DirStorageStrategy::default()).unwrap();
        std::os::unix::fs::symlink(
            storage.base_path().join("no-such-target"),
            storage.base_path().join("gone.json"),
        )
        .unwrap();
        storage.save_raw_string("x", "real", "r").unwrap();

        assert_eq!(storage.list_ids().unwrap(), vec!["real".to_string()]);
    }

    #[cfg(unix)]
    #[test]
    fn test_delete_removes_a_dangling_symlink() {
        let tmp = TempDir::new().unwrap();
        let storage =
            DirStorage::new(make_paths(&tmp), "items", DirStorageStrategy::default()).unwrap();
        let link = storage.base_path().join("gone.json");
        std::os::unix::fs::symlink(storage.base_path().join("no-such-target"), &link).unwrap();
        assert!(!storage.exists("gone").unwrap(), "exists stays false");
        let (_, _, error) = io_parts(storage.load_raw_string("gone").unwrap_err());
        assert_eq!(error, "File not found", "load stays File not found");

        storage.delete("gone").expect("delete is Ok(())");

        assert!(
            std::fs::symlink_metadata(&link).is_err(),
            "the link itself must be removed"
        );
    }
}
