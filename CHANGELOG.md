# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

### Changed

### Deprecated

### Removed

### Fixed

### Security

## [0.21.0] - 2026-07-17

`version-migrate` / `version-migrate-macro` 0.21.0, `local-store` 0.2.0.

### Added
- `local-store`: `atomic_io::sync_parent_dir` (+ async variant) — fsyncs the parent directory after rename so renames are durable across power loss (Unix; no-op elsewhere). Called automatically by `FileStorage` / `DirStorage` / `AsyncDirStorage` write paths.
- `local-store`: `atomic_io::cleanup_temp_files_with_min_age` and `TMP_CLEANUP_MIN_AGE` (60s) for age-aware orphan cleanup.
- `local-store`: crate-root architecture documentation and `#![warn(missing_docs)]`.

### Changed
- **BREAKING** (`local-store` 0.1 → 0.2): `IoOperationKind`, `FormatConvertError`, `PathStrategy`, and `FilenameEncoding` are now `#[non_exhaustive]`; exhaustive matches must add a wildcard arm. `FormatStrategy` / `LoadBehavior` intentionally stay exhaustive (dispatch enums).
- **BREAKING** (`local-store`): empty entity IDs are rejected by every `FilenameEncoding` strategy (previously an empty ID silently produced a hidden dot-file invisible to `list_ids`).
- `local-store`: temporary file names now include a per-process sequence (`.<name>.tmp.<pid>-<seq>`), so concurrent writers to the same path within one process no longer collide (previously every same-process parallel write failed with a rename error).
- `local-store`: `cleanup_temp_files` only removes temp files older than `TMP_CLEANUP_MIN_AGE`, protecting in-flight temp files of concurrent threads/processes from deletion.
- `local-store`: `PathStrategy::Xdg` now honors `XDG_CONFIG_HOME` / `XDG_DATA_HOME` when set to absolute paths (per the XDG Base Directory specification).
- Documentation: storage types are described as atomic-write storage (the previous "ACID" / "file locking" wording overstated the guarantees; no locking is implemented).

### Removed
- Unused `fs2` dependency from `version-migrate` and `local-store`.

### Fixed
- `version-migrate`: the `async` feature now enables `local-store/async`; enabling `features = ["async"]` alone no longer fails to compile.
- `local-store` README: documented API now matches the implementation (`write_string` / `read_string`, `save_raw_string` / `load_raw_string`, `FilenameEncoding::Direct`).

## [0.20.0] - 2026-04-28

### Added
- New `local-store` crate extracted from `version-migrate` as a standalone path and storage primitive
  - `AppPaths`: platform-agnostic path resolver (Linux/macOS/Windows) with configurable strategies
  - `PathStrategy`: enum for path resolution mode (`System`, `Xdg`, `CustomBase`)
  - `PrefPath`: preference-path helper built on `AppPaths`
  - `StoreError`: dedicated error type for path/IO operations (variants: `HomeDirNotFound`, `IoError { operation, path, context, error }`)
  - `IoOperationKind`: enum classifying IO operation kinds (8 variants with `Display` impl)
- `version-migrate` re-exports `AppPaths`, `PathStrategy`, `PrefPath`, `StoreError`, and `IoOperationKind` from `local-store` for backward-compatible import paths
- `local-store` crate now also publishes raw storage primitives:
  - `FileStorage` (raw, atomic single-file storage; no migrator)
  - `DirStorage` / `AsyncDirStorage` (raw, multi-file entity storage; `async` feature gates the async variant)
  - `AtomicWriteConfig`, `FormatStrategy`, `FileStorageStrategy`, `LoadBehavior`
  - `DirStorageStrategy`, `FilenameEncoding`
  - `DirStorage` / `AsyncDirStorage` accept `category: impl Into<String>` (raw layer; the version-migrate facade keeps its `&str` signature unchanged)
- `version-migrate` adds new `VersionedFileStorage` / `VersionedDirStorage` / `VersionedAsyncDirStorage` wrappers that hold `ConfigMigrator` / `Migrator` and delegate raw IO to `local_store::*`. They coexist with the existing `FileStorage` / `DirStorage` / `AsyncDirStorage` types — no existing API is removed.
- `local_store::format_convert` module extracted (Rule of Three: 3+ call sites): exposes `json_to_toml` as a free function returning `Result<toml::Value, FormatConvertError>`. `FormatConvertError` is a new `thiserror`-derived error enum.
- `local_store::atomic_io` module extracted (Rule of Three: 3+ call sites per helper): exposes `get_temp_path`, `atomic_rename`, `cleanup_temp_files` as free functions (sync), with async variants gated behind `#[cfg(feature = "async")]`.
- `local_store::StoreError::FormatConvert(FormatConvertError)` variant added (additive; `StoreError` is `#[non_exhaustive]`). No caller breakage.

### Removed
- `pub mod paths` module removed from `version-migrate`; callers using `version_migrate::paths::AppPaths` must migrate to `version_migrate::AppPaths` (pre-1.0 breaking change, SemVer minor bump 0.19 → 0.20)

### Changed
- **BREAKING**: `MigrationError::IoError` and `MigrationError::HomeDirNotFound` variants removed. Replaced by `MigrationError::Store(StoreError)` via `#[from] StoreError` wiring. Pattern matches on these variants must be updated to `MigrationError::Store(StoreError::IoError { .. })` and `MigrationError::Store(StoreError::HomeDirNotFound)` respectively.
- **Internal refactor (no API change)**: `version-migrate` `FileStorage`, `DirStorage`, and `AsyncDirStorage` are now thin delegation wrappers over `local_store::FileStorage`, `local_store::DirStorage`, and `local_store::AsyncDirStorage` respectively. All raw IO logic (atomic write, atomic rename, temp-path helpers, format conversion) now lives exclusively in `local-store`. Caller API is fully source-compatible (BREAKING ZERO). Duplicate type definitions (`FormatStrategy`, `AtomicWriteConfig`, `LoadBehavior`, `FileStorageStrategy`, `DirStorageStrategy`, `FilenameEncoding`) removed from `version-migrate` and re-exported from `local-store` under the same public paths.

## Earlier releases (pre-0.20.0)

### Added
- Initial implementation of `version-migrate` core library
- `Versioned` trait for marking versioned data schemas
- `MigratesTo<T>` trait for explicit migration logic
- `IntoDomain<D>` trait for converting to domain models
- `VersionedWrapper<T>` for serializing data with version information
- `Migrator` with type-safe builder pattern for defining migration paths
  - `load()` method for deserializing and migrating JSON data
  - `load_from()` method for loading from any serde-compatible format (TOML, YAML, etc.)
  - `save()` method for serializing versioned data to JSON
- `#[derive(Versioned)]` procedural macro with semver validation
- Comprehensive error handling with `MigrationError` enum using `thiserror`
  - `DeserializationError` for JSON parsing failures
  - `SerializationError` for JSON serialization failures
  - `EntityNotFound` for unregistered entities
  - `MigrationPathNotDefined` for missing migration paths
  - `MigrationStepFailed` for migration execution failures
  - `CircularMigrationPath` for detecting circular migration paths
  - `InvalidVersionOrder` for semver ordering violations
- Separated error types into dedicated `errors` module
- Serialization format flexibility - support for TOML, YAML, and any serde-compatible format
- Migration path validation
  - Automatic validation when registering migration paths
  - Circular migration path detection
  - Semantic versioning order validation
- Async support for migrations requiring I/O operations
  - `AsyncMigratesTo<T>` trait for async migrations
  - `AsyncIntoDomain<D>` trait for async domain conversions
  - Support for database queries, API calls, and other async operations
- 47 tests (32 unit + 12 integration + 3 async) covering all functionality

### Changed
- `Migrator::register()` now returns `Result<(), MigrationError>` instead of `()` to support validation errors

[Unreleased]: https://github.com/ynishi/version-migrate/compare/version-migrate-v0.21.0...HEAD
[0.21.0]: https://github.com/ynishi/version-migrate/compare/version-migrate-v0.20.0...version-migrate-v0.21.0
[0.20.0]: https://github.com/ynishi/version-migrate/releases/tag/version-migrate-v0.20.0
