//! Raw file storage with atomic-write guarantees.
//!
//! Provides atomic file operations (temp file + fsync + rename + parent
//! directory sync) and format dispatch.
//! This module is intentionally free of any migration or versioning logic.

use crate::atomic_io::{self, Probed};
use crate::errors::{IoOperationKind, StoreError};
use crate::format_convert::json_to_toml;
use serde_json::Value as JsonValue;
use std::fs;
use std::path::{Path, PathBuf};

/// File format strategy for storage operations.
///
/// Downstream code is expected to match exhaustively on this enum (format
/// dispatch); adding a variant is a breaking change by design.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatStrategy {
    /// TOML format (recommended for human-editable configs)
    Toml,
    /// JSON format
    Json,
}

/// Configuration for atomic write operations.
#[derive(Debug, Clone)]
pub struct AtomicWriteConfig {
    /// Number of times to retry rename operation (default: 3)
    pub retry_count: usize,
    /// Whether to clean up old temporary files (best effort)
    pub cleanup_tmp_files: bool,
}

impl Default for AtomicWriteConfig {
    fn default() -> Self {
        Self {
            retry_count: 3,
            cleanup_tmp_files: true,
        }
    }
}

/// Behavior when loading a file that does not exist.
///
/// Downstream code is expected to match exhaustively on this enum; adding a
/// variant is a breaking change by design.
///
/// The value is applied in two layers, and what gets written differs:
/// [`FileStorage::new`] (this crate) writes `default_value` as is, while the
/// `version-migrate` storages build their inner `FileStorage` with
/// `CreateIfMissing` and apply the caller's value themselves, so that the
/// default goes through migration before it is saved. Only one of the two
/// layers acts on the value in any one construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadBehavior {
    /// Proceed normally with empty content if file is missing.
    CreateIfMissing,
    /// Serialize `default_value` and write to disk if file is missing.
    SaveIfMissing,
    /// Return an error if file is missing.
    ErrorIfMissing,
}

/// Strategy for file storage operations.
#[derive(Debug, Clone)]
pub struct FileStorageStrategy {
    /// File format to use.
    pub format: FormatStrategy,
    /// Atomic write configuration.
    pub atomic_write: AtomicWriteConfig,
    /// Behavior when file does not exist.
    pub load_behavior: LoadBehavior,
    /// Default value used when `SaveIfMissing` is set (as JSON Value).
    pub default_value: Option<JsonValue>,
}

impl Default for FileStorageStrategy {
    fn default() -> Self {
        Self {
            format: FormatStrategy::Toml,
            atomic_write: AtomicWriteConfig::default(),
            load_behavior: LoadBehavior::CreateIfMissing,
            default_value: None,
        }
    }
}

impl FileStorageStrategy {
    /// Create a new strategy with default values.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the file format.
    pub fn with_format(mut self, format: FormatStrategy) -> Self {
        self.format = format;
        self
    }

    /// Set the retry count for atomic writes.
    pub fn with_retry_count(mut self, count: usize) -> Self {
        self.atomic_write.retry_count = count;
        self
    }

    /// Set whether to clean up temporary files.
    pub fn with_cleanup(mut self, cleanup: bool) -> Self {
        self.atomic_write.cleanup_tmp_files = cleanup;
        self
    }

    /// Set the load behavior.
    pub fn with_load_behavior(mut self, behavior: LoadBehavior) -> Self {
        self.load_behavior = behavior;
        self
    }

    /// Set the default value used when `SaveIfMissing` is set.
    pub fn with_default_value(mut self, value: JsonValue) -> Self {
        self.default_value = Some(value);
        self
    }
}

/// What [`FileStorage::load`] found at the storage path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Loaded {
    /// The file exists; its content.
    Existing(String),
    /// There is no file at the path.
    Missing,
}

/// Raw file storage with atomic-write guarantees.
///
/// Holds only `path` and `strategy`; no migration or versioning state.
/// Higher-level wrappers (e.g. `VersionedFileStorage`) own the migration logic
/// and delegate raw IO to this struct.
pub struct FileStorage {
    path: PathBuf,
    strategy: FileStorageStrategy,
}

impl FileStorage {
    /// Create a new `FileStorage` and handle missing-file behavior.
    ///
    /// - `CreateIfMissing`: succeeds without writing when file is absent. The
    ///   path is not checked.
    /// - `SaveIfMissing`: serializes `strategy.default_value` (or `{}`) and writes it.
    /// - `ErrorIfMissing`: returns `StoreError` when file is absent.
    ///
    /// For `SaveIfMissing` and `ErrorIfMissing` the file counts as absent only
    /// when the operating system reports that it does not exist. If that cannot
    /// be determined (for example a parent directory cannot be read, or a path
    /// component is not a directory), the call fails with
    /// `StoreError::IoError { operation: Read, context: Some("metadata"), … }`
    /// instead of treating the file as absent.
    ///
    /// # Errors
    ///
    /// `StoreError::IoError`; for an absent file with `ErrorIfMissing` it is the
    /// value of [`StoreError::file_not_found`].
    pub fn new(path: PathBuf, strategy: FileStorageStrategy) -> Result<Self, StoreError> {
        match strategy.load_behavior {
            LoadBehavior::CreateIfMissing => {
                // Nothing to do; caller reads via read_string() on demand.
                Ok(Self { path, strategy })
            }
            LoadBehavior::ErrorIfMissing => match Self::probe_file(&path)? {
                Probed::Found(()) => Ok(Self { path, strategy }),
                Probed::Missing => Err(StoreError::file_not_found(&path)),
            },
            LoadBehavior::SaveIfMissing => {
                let probed = Self::probe_file(&path)?;
                let storage = Self { path, strategy };
                match probed {
                    Probed::Found(()) => {}
                    Probed::Missing => {
                        // Serialize default_value (or "{}") and persist immediately.
                        let content = storage.default_value_as_string()?;
                        storage.write_string(&content)?;
                    }
                }
                Ok(storage)
            }
        }
    }

    /// Read raw file contents as a string.
    ///
    /// Returns the content exactly as stored on disk. A missing file is an
    /// error here, like any other failed read; use [`FileStorage::load`] to
    /// tell a missing file apart from a read that failed.
    pub fn read_string(&self) -> Result<String, StoreError> {
        fs::read_to_string(&self.path).map_err(|e| self.read_error(&e))
    }

    /// Read the file, telling a missing file apart from a failed read.
    ///
    /// Unlike [`FileStorage::read_string`], which returns `Err` for a missing
    /// file too, this returns `Ok(Loaded::Missing)` when the operating system
    /// reports that the file does not exist. Every other failure (permission
    /// denied, a path component that is not a directory, ...) is an `Err`.
    ///
    /// # Errors
    ///
    /// `StoreError::IoError { operation: Read, … }`.
    pub fn load(&self) -> Result<Loaded, StoreError> {
        match atomic_io::probe(fs::read_to_string(&self.path)) {
            Ok(Probed::Found(content)) => Ok(Loaded::Existing(content)),
            Ok(Probed::Missing) => Ok(Loaded::Missing),
            Err(e) => Err(self.read_error(&e)),
        }
    }

    /// Write `content` to the file atomically.
    ///
    /// Creates parent directories as needed, writes to a temp file, syncs,
    /// then renames atomically (with retry according to `strategy.atomic_write`).
    ///
    /// On Unix, an existing file keeps its permission bits (`mode & 0o777`)
    /// across the rewrite. See [`atomic_io::write_atomic`] for the details and
    /// limitations.
    pub fn write_string(&self, content: &str) -> Result<(), StoreError> {
        atomic_io::write_atomic(&self.path, content.as_bytes(), &self.strategy.atomic_write)
    }

    /// Returns a reference to the storage file path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns a reference to the storage strategy.
    pub fn strategy(&self) -> &FileStorageStrategy {
        &self.strategy
    }

    // -------------------------------------------------------------------------
    // Private helpers
    // -------------------------------------------------------------------------

    /// Whether something exists at `path`, as reported by the operating system.
    ///
    /// # Errors
    ///
    /// `StoreError::IoError { operation: Read, context: Some("metadata"), … }`
    /// when that cannot be determined.
    fn probe_file(path: &Path) -> Result<Probed<()>, StoreError> {
        match atomic_io::probe(fs::metadata(path)) {
            Ok(Probed::Found(_)) => Ok(Probed::Found(())),
            Ok(Probed::Missing) => Ok(Probed::Missing),
            Err(e) => Err(StoreError::IoError {
                operation: IoOperationKind::Read,
                path: path.display().to_string(),
                context: Some("metadata".to_string()),
                error: e.to_string(),
            }),
        }
    }

    /// The error for a failed read of the storage file.
    fn read_error(&self, e: &std::io::Error) -> StoreError {
        StoreError::IoError {
            operation: IoOperationKind::Read,
            path: self.path.display().to_string(),
            context: None,
            error: e.to_string(),
        }
    }

    /// Serialize `strategy.default_value` (or `"{}"`) into the on-disk format.
    fn default_value_as_string(&self) -> Result<String, StoreError> {
        let json_value = self
            .strategy
            .default_value
            .clone()
            .unwrap_or(JsonValue::Object(Default::default()));

        match self.strategy.format {
            FormatStrategy::Json => {
                serde_json::to_string_pretty(&json_value).map_err(|e| StoreError::IoError {
                    operation: IoOperationKind::Write,
                    path: self.path.display().to_string(),
                    context: Some("serialize default value".to_string()),
                    error: e.to_string(),
                })
            }
            FormatStrategy::Toml => {
                let toml_value = json_to_toml(&json_value)?;
                toml::to_string_pretty(&toml_value).map_err(|e| StoreError::IoError {
                    operation: IoOperationKind::Write,
                    path: self.path.display().to_string(),
                    context: Some("serialize default value as toml".to_string()),
                    error: e.to_string(),
                })
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    // -----------------------------------------------------------------------
    // R-S1-1: new() + SaveIfMissing writes default_value
    // -----------------------------------------------------------------------

    #[test]
    fn test_new_creates_file_with_save_if_missing() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");

        let strategy = FileStorageStrategy::new()
            .with_load_behavior(LoadBehavior::SaveIfMissing)
            .with_default_value(serde_json::json!({"key": "value"}));

        assert!(!path.exists());
        let storage = FileStorage::new(path.clone(), strategy).unwrap();
        assert!(path.exists(), "file must be created for SaveIfMissing");
        assert_eq!(storage.path(), path.as_path());
    }

    #[test]
    fn test_new_no_file_create_if_missing() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("missing.toml");

        let strategy = FileStorageStrategy::new().with_load_behavior(LoadBehavior::CreateIfMissing);

        let storage = FileStorage::new(path.clone(), strategy).unwrap();
        // File is NOT written for CreateIfMissing.
        assert!(!path.exists());
        assert_eq!(storage.path(), path.as_path());
    }

    #[test]
    fn test_new_error_if_missing() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("absent.toml");

        let strategy = FileStorageStrategy::new().with_load_behavior(LoadBehavior::ErrorIfMissing);

        let result = FileStorage::new(path, strategy);
        assert!(result.is_err());
        assert!(matches!(
            result,
            Err(StoreError::IoError {
                operation: IoOperationKind::Read,
                ..
            })
        ));
    }

    // -----------------------------------------------------------------------
    // A check that failed is not "the file does not exist"
    // -----------------------------------------------------------------------

    /// A path under a regular file: the OS answers "not a directory", not NotFound.
    #[cfg(unix)]
    fn path_under_a_regular_file(dir: &TempDir) -> PathBuf {
        let file = dir.path().join("plain-file");
        fs::write(&file, "x").unwrap();
        file.join("config.toml")
    }

    #[cfg(unix)]
    #[test]
    fn test_new_error_if_missing_reports_a_check_that_failed() {
        let dir = TempDir::new().unwrap();
        let path = path_under_a_regular_file(&dir);
        let strategy = FileStorageStrategy::new().with_load_behavior(LoadBehavior::ErrorIfMissing);

        match FileStorage::new(path, strategy) {
            Err(StoreError::IoError { error, .. }) => {
                assert_ne!(error, "File not found", "the OS error must be kept")
            }
            Err(other) => panic!("expected IoError, got {:?}", other),
            Ok(_) => panic!("expected an error"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_new_save_if_missing_reports_a_check_that_failed() {
        let dir = TempDir::new().unwrap();
        let path = path_under_a_regular_file(&dir);
        let strategy = FileStorageStrategy::new().with_load_behavior(LoadBehavior::SaveIfMissing);

        match FileStorage::new(path, strategy) {
            Err(StoreError::IoError {
                operation, context, ..
            }) => {
                assert_eq!(operation, IoOperationKind::Read);
                assert_eq!(context.as_deref(), Some("metadata"));
            }
            Err(other) => panic!("expected IoError, got {:?}", other),
            Ok(_) => panic!("expected an error"),
        }
    }

    #[test]
    fn test_load_tells_an_existing_file_from_a_missing_one() {
        let dir = TempDir::new().unwrap();
        let present = dir.path().join("present.toml");
        fs::write(&present, "a = 1\n").unwrap();
        let missing = dir.path().join("missing.toml");

        let present = FileStorage::new(present, FileStorageStrategy::default()).unwrap();
        let missing = FileStorage::new(missing, FileStorageStrategy::default()).unwrap();

        assert_eq!(
            present.load().unwrap(),
            Loaded::Existing("a = 1\n".to_string())
        );
        assert_eq!(missing.load().unwrap(), Loaded::Missing);
    }

    #[cfg(unix)]
    #[test]
    fn test_load_reports_a_read_that_failed() {
        let dir = TempDir::new().unwrap();
        let path = path_under_a_regular_file(&dir);
        let storage = FileStorage::new(path, FileStorageStrategy::default()).unwrap();

        match storage.load() {
            Err(StoreError::IoError {
                operation, error, ..
            }) => {
                assert_eq!(operation, IoOperationKind::Read);
                assert_ne!(error, "File not found");
            }
            other => panic!("expected IoError(Read), got {:?}", other),
        }
    }

    #[test]
    fn test_new_error_if_missing_uses_the_file_not_found_value() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("absent.toml");
        let strategy = FileStorageStrategy::new().with_load_behavior(LoadBehavior::ErrorIfMissing);

        match FileStorage::new(path.clone(), strategy) {
            Err(err) => assert_eq!(
                format!("{}", err),
                format!("{}", StoreError::file_not_found(&path))
            ),
            Ok(_) => panic!("expected an error"),
        }
    }

    // -----------------------------------------------------------------------
    // read_string / write_string (core API)
    // -----------------------------------------------------------------------

    #[test]
    fn test_read_string_returns_file_content() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("data.json");
        fs::write(&path, r#"{"hello":"world"}"#).unwrap();

        let strategy = FileStorageStrategy::new()
            .with_format(FormatStrategy::Json)
            .with_load_behavior(LoadBehavior::ErrorIfMissing);

        let storage = FileStorage::new(path, strategy).unwrap();
        let content = storage.read_string().unwrap();
        assert_eq!(content, r#"{"hello":"world"}"#);
    }

    #[test]
    fn test_write_string_creates_and_reads_back() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("out.json");

        let strategy = FileStorageStrategy::new()
            .with_format(FormatStrategy::Json)
            .with_load_behavior(LoadBehavior::CreateIfMissing);

        let storage = FileStorage::new(path.clone(), strategy).unwrap();
        storage.write_string(r#"{"x":1}"#).unwrap();

        let back = storage.read_string().unwrap();
        assert_eq!(back, r#"{"x":1}"#);
    }

    #[test]
    fn test_write_string_creates_parent_dirs() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("a").join("b").join("c.toml");

        let strategy = FileStorageStrategy::new().with_load_behavior(LoadBehavior::CreateIfMissing);

        let storage = FileStorage::new(path.clone(), strategy).unwrap();
        storage.write_string("").unwrap();
        assert!(path.exists());
    }

    // -----------------------------------------------------------------------
    // R-S1-2: atomic_rename retry_count behaviour
    // -----------------------------------------------------------------------

    #[test]
    fn test_atomic_write_no_tmp_left() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("atomic.toml");
        let strategy = FileStorageStrategy::default();

        let storage = FileStorage::new(path.clone(), strategy).unwrap();
        storage.write_string("hello = true\n").unwrap();

        let tmp_files: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".atomic.toml.tmp")
            })
            .collect();
        assert_eq!(tmp_files.len(), 0, "no temp files should remain");
    }

    #[cfg(unix)]
    #[test]
    fn test_write_string_keeps_the_mode_of_an_existing_file() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("secret.toml");
        fs::write(&path, "token = \"old\"\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

        let storage = FileStorage::new(path.clone(), FileStorageStrategy::default()).unwrap();
        storage.write_string("token = \"new\"\n").unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "token = \"new\"\n");
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    }

    // -----------------------------------------------------------------------
    // R-S1-3: cleanup_temp_files removes stale .tmp files
    // -----------------------------------------------------------------------

    #[test]
    fn test_cleanup_keeps_fresh_tmp_files() {
        // Freshly created tmp files may belong to in-flight concurrent
        // writers; the post-write cleanup only removes files older than
        // TMP_CLEANUP_MIN_AGE (see atomic_io::cleanup_temp_files).
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("cfg.toml");

        let fake1 = dir.path().join(".cfg.toml.tmp.11111-0");
        let fake2 = dir.path().join(".cfg.toml.tmp.22222-0");
        fs::write(&fake1, "in-flight1").unwrap();
        fs::write(&fake2, "in-flight2").unwrap();

        let strategy = FileStorageStrategy::default();
        let storage = FileStorage::new(path.clone(), strategy).unwrap();
        storage.write_string("cfg = true\n").unwrap();

        assert!(fake1.exists(), "fresh tmp 1 must be kept");
        assert!(fake2.exists(), "fresh tmp 2 must be kept");
    }

    #[test]
    fn test_no_cleanup_keeps_stale_tmp_files() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("no_clean.toml");
        let fake = dir.path().join(".no_clean.toml.tmp.99999-0");
        fs::write(&fake, "stale").unwrap();

        let strategy = FileStorageStrategy::new().with_cleanup(false);
        let storage = FileStorage::new(path.clone(), strategy).unwrap();
        storage.write_string("x = 1\n").unwrap();

        assert!(fake.exists(), "stale tmp must remain when cleanup=false");
    }

    // -----------------------------------------------------------------------
    // R-S1-4: FormatStrategy::Toml / Json dispatch via default_value_as_string
    // -----------------------------------------------------------------------

    #[test]
    fn test_save_if_missing_json_format() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("data.json");

        let strategy = FileStorageStrategy::new()
            .with_format(FormatStrategy::Json)
            .with_load_behavior(LoadBehavior::SaveIfMissing)
            .with_default_value(serde_json::json!({"items": []}));

        FileStorage::new(path.clone(), strategy).unwrap();
        let content = fs::read_to_string(&path).unwrap();
        // Must parse as valid JSON.
        let parsed: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert!(parsed.get("items").is_some());
    }

    #[test]
    fn test_save_if_missing_toml_format() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("data.toml");

        let strategy = FileStorageStrategy::new()
            .with_format(FormatStrategy::Toml)
            .with_load_behavior(LoadBehavior::SaveIfMissing)
            .with_default_value(serde_json::json!({"name": "alice"}));

        FileStorage::new(path.clone(), strategy).unwrap();
        let content = fs::read_to_string(&path).unwrap();
        // Must parse as valid TOML.
        let parsed: toml::Value = toml::from_str(&content).unwrap();
        assert!(parsed.get("name").is_some());
    }

    // -----------------------------------------------------------------------
    // Strategy builder
    // -----------------------------------------------------------------------

    #[test]
    fn test_strategy_builder() {
        let s = FileStorageStrategy::new()
            .with_format(FormatStrategy::Json)
            .with_retry_count(5)
            .with_cleanup(false)
            .with_load_behavior(LoadBehavior::ErrorIfMissing);

        assert_eq!(s.format, FormatStrategy::Json);
        assert_eq!(s.atomic_write.retry_count, 5);
        assert!(!s.atomic_write.cleanup_tmp_files);
        assert_eq!(s.load_behavior, LoadBehavior::ErrorIfMissing);
    }

    #[test]
    fn test_atomic_write_config_default() {
        let cfg = AtomicWriteConfig::default();
        assert_eq!(cfg.retry_count, 3);
        assert!(cfg.cleanup_tmp_files);
    }

    #[test]
    fn test_format_strategy_equality() {
        assert_eq!(FormatStrategy::Toml, FormatStrategy::Toml);
        assert_ne!(FormatStrategy::Toml, FormatStrategy::Json);
    }

    #[test]
    fn test_load_behavior_equality() {
        assert_eq!(LoadBehavior::CreateIfMissing, LoadBehavior::CreateIfMissing);
        assert_ne!(LoadBehavior::CreateIfMissing, LoadBehavior::ErrorIfMissing);
    }
}
