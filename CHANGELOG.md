# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.22.0] - 2026-12-02

`version-migrate` / `version-migrate-macro` 0.22.0, `local-store` 0.3.0.

`local-store` moves from 0.2 to 0.3 because rewriting an existing file can now fail with `IoOperationKind::SetPermissions` (it succeeded in 0.2.0) and `dirs` is now 6. The new `IoOperationKind` variant is not breaking by itself (the enum is `#[non_exhaustive]`).

### Added
- CI (`.github/workflows/ci.yml`, GitHub Actions) with four jobs, each calling only `make <target>`: `test` (`make lint ci-test`), `msrv`, `minimal-versions` and `audit`.
- `Makefile` targets `lint` (formatting and clippy, no files modified), `ci-test`, `msrv`, `minimal-versions-check` (resolve and build with the declared lower bounds), `minimal-versions` (the same, plus tests) and `audit`. `msrv` and the two `minimal-versions` targets run `scripts/dep_check.py`, which works in a temporary copy of the repository (the developer's lock file is not touched), installs only the toolchains that are missing, and prints a last line such as `PASS: resolve,check; NOT RUN: test-all-features,test-default`.
- `deny.toml`: the reference for `make audit` (`cargo deny check advisories`). Unmaintained crates (direct and transitive) and yanked crates are errors, in addition to vulnerabilities. Licenses, bans and sources are not checked.
- `version-migrate`: `UnregisteredVersionPolicy` and the setting methods `MigratorBuilder::unregistered_version_policy` and `Migrator::with_unregistered_version_policy` (the latter for migrators made with `Migrator::new()` or `migrator!`). `UnregisteredVersionPolicy::Reject` returns `MigrationError::MigrationPathNotDefined { entity, version }` for data whose version the migration path does not accept, which is the behaviour of 0.23 (issue #2).
- `version-migrate`: `VersionStanding` (`Registered` / `Newer` / `Unregistered`), `Migrator::version_standing(entity, version)` to tell a version written by a newer program from an old, in-between or mistyped one, and `Forwardable::version_standing()` / `ForwardContext::version_standing()` (`None` for a value that was deserialized with serde directly instead of loaded through a `Migrator`).
- `version-migrate`: a dependency on `log`. The warning below is emitted with `log::warn!`; nothing is printed unless the application installs a logger.
- `local-store`: `atomic_io::write_atomic` and `atomic_io::async_io::write_atomic`, the whole atomic write procedure in one place, and `IoOperationKind::SetPermissions`.
- `local-store`: `StoreError::file_not_found(path)` (the one place that builds the "File not found" error value), and `FileStorage::load` with the `Loaded` enum (`Existing(String)` / `Missing`). `FileStorage::read_string` returns `Err` for a missing file and for a failed read alike; `load` tells them apart by type. `StoreError` still carries the reason as text, so other callers can only tell "missing" by comparing `error` with `"File not found"`.

### Changed
- All crates: the minimum supported Rust version is now 1.71, declared as `rust-version` in the workspace. `make msrv` checks that the libraries build with it (`cargo check` without dev dependencies; tests and dev dependencies are not covered, some of them need a newer Rust).
- Lower bounds of dependencies, found with `cargo update -Z direct-minimal-versions` (`make minimal-versions`) and raised only as far as needed. Before this, the declared lower bounds could not be resolved or built.
  - `tokio` 1.0 → 1.26 (`version-migrate`, `local-store`, also for dev dependencies). When the bound was raised, the async storage called `tokio::fs::try_exists`, which was added in 1.26; with 1.25 that build failed (`cannot find function try_exists in module tokio::fs`). The existence-check change in this release removes that call; a bound lower than 1.26 has not been tested since.
  - `serde` 1.0 → 1.0.145: `toml` 0.8.0 requires `^1.0.145`.
  - `serde_json` 1.0 → 1.0.25: with 1.0.24 and earlier `json!` fails to compile (`cannot find macro json_internal`).
  - `log` 0.4 → 0.4.4: with 0.4.3 and earlier the `warn!` macro fails to compile (`cannot find macro log`).
  - `async-trait` 0.1 → 0.1.7: with 0.1.6 and earlier, using `self` inside `format!` in an `async fn` fails to compile (`can't capture dynamic environment in a fn item`).
  - `syn` 2.0 → 2.0.87 and `quote` 1.0 → 1.0.35 (`version-migrate-macro`): `thiserror-impl` 2.0.0 requires `syn ^2.0.87` and `quote ^1.0.35`.
  - `proc-macro2` 1.0 → 1.0.83 (`version-migrate-macro`): `syn` 2.0.87 requires `^1.0.83`.
- `local-store`: `dirs` 5 → 6. The three functions used (`home_dir`, `config_dir`, `data_dir`) are not expected to behave differently; paths on Windows and macOS were not tested.
- `version-migrate`: the requirement on `version-migrate-macro` is now an exact one (`=0.22.0`); the two crates must be used with the same version.
- The dependencies shared by `version-migrate` and `local-store` (`tokio`, `toml`, `base64`, `urlencoding`, `tempfile`) and the requirements on the workspace's own crates are declared once in the workspace `[workspace.dependencies]`.
- The release procedure is manual and written in `make help`: edit the versions in the manifests and the CHANGELOG heading, `make preflight`, commit, tag each crate as `<crate>-v<version>`, `make publish`. `make publish` now also publishes `local-store`, skipping it when its version is already in the crates.io index (order: `version-migrate-macro`, `local-store`, `version-migrate`). `make preflight` runs `make lint` and `make ci-test` after formatting and `clippy --fix`.
- `version-migrate`: by default, loading data whose version is not accepted now logs a warning and reads the data exactly as before (with the latest registered type; in `load_with_fallback`, a version field that is not a string is read from the first version). The warning is logged at `warn` level once per registered entity per `Migrator` instance (registering the entity again starts over); every later occurrence for that entity, with any version through any entry point, is logged at `debug` level. This is once per entity, not once per entity and version. A program that builds a new `Migrator` for every load gets the warning on every load, and a first report from a `load_forward*` call uses up the `warn` for a later `load*` call on the same entity.
- `version-migrate`: what is "not accepted" depends on the entry point.
  - `load`, `load_from`, `load_flat`, `load_flat_from`, `load_with_fallback`, `load_from_with_fallback`, `load_vec*`, `ConfigMigrator::query` and the storage types built on them: a version string that is not registered, including one newer than the latest registered version.
  - `load_forward`, `load_forward_flat`: a version that is neither registered nor newer than the latest registered version (older, in between, not semver). A newer version (parses as semver, higher SemVer precedence) is read with the latest registered type without a warning, as before.
  - `load_with_fallback`, `load_from_with_fallback`: also a version field that is present but is not a string. Data with no version field is still read from the first version and never warns.
- `version-migrate`: the path registration now compares versions by SemVer precedence in one place (shared with the "newer" check above); the `semver` requirement is raised to 1.0.27. A path whose adjacent versions differ only in build metadata (`1.0.0+1` then `1.0.0+2`) is still accepted when the build metadata increases, as in 0.21, and now logs a warning at registration; it becomes `InvalidVersionOrder` in 0.23.
- `version-migrate`: `MigrationPathNotDefined` now has a documented meaning and is returned by the cases above; its documentation explains how to use `Migrator::version_standing` on it.
- `local-store`: `FileStorage::write_string`, `DirStorage` and `AsyncDirStorage` writes delegate to `atomic_io::write_atomic`. The temporary file is created exclusively (an existing path is never opened; the next temporary name is tried, up to 16 times), and is removed when a step before the rename fails (it was left behind before).
- `local-store`: on Unix, overwriting a file whose permission bits cannot be set on the temporary file (a file system that refuses chmod) now fails with `IoOperationKind::SetPermissions`; it succeeded before, with the default mode.
- `local-store`: a path is now "missing" only when the operating system reports that it does not exist (`io::ErrorKind::NotFound`). Before, the checks made first (`Path::exists`, `Path::is_file`, `tokio::fs::try_exists(..).unwrap_or(false)`) turned every failure to check (a parent directory that cannot be read, a path component that is not a directory, a symlink loop, ...) into "does not exist". The operation is now done first and its own error decides. For a path that cannot be checked:
  - `DirStorage::exists` / `AsyncDirStorage::exists` return `Err(StoreError::IoError)` instead of `Ok(false)`.
  - `DirStorage::delete` / `AsyncDirStorage::delete` return `Err` instead of `Ok(())`. A file that is not there is still `Ok(())`.
  - `DirStorage::load_raw_string` / `AsyncDirStorage::load_raw_string` return the text of the operating system's error instead of "File not found". The error for a file that is not there is the same value as before.
  - `local-store`'s `FileStorage::new` with `ErrorIfMissing` or `SaveIfMissing` returns `IoError { operation: Read, context: Some("metadata"), .. }` instead of treating the file as missing ("File not found", or an attempt to write the default value). With `CreateIfMissing` it still checks nothing and succeeds.
  - `version-migrate`'s `FileStorage::new` and `VersionedFileStorage::new` return `Err(MigrationError::Store(..))` with every `LoadBehavior`, `CreateIfMissing` included (they read the file when they are created). So for the same path, `local_store::FileStorage::new` with `CreateIfMissing` succeeds and `version-migrate`'s `new` fails.
  - `DirStorage::list_ids` returns an error when an entry with the configured extension cannot be checked (it was skipped silently before).
- `local-store`: `AsyncDirStorage::list_ids` skips an entry that disappeared between listing and checking, and a dangling symlink (the whole list was an `Err` before), and does not check entries without the configured extension (one unrelated entry that could not be checked made the whole list an `Err`). Sync and async now give the same result; `list_ids` returns `Err` only when an entry with the configured extension cannot be checked for a reason other than NotFound.
- `local-store`: creating a directory (`DirStorage::new`, `AsyncDirStorage::new`, `AppPaths::config_dir` / `data_dir`, `PrefPath::pref_dir` / `pref_file`) returns `Err(StoreError::IoError { operation: CreateDir, .. })` when the path exists but is not a directory (a regular file, or a symlink to one). It succeeded before, and a storage or path that is not a directory was returned. A directory that exists is left alone, as before (nothing is called on it). When the directory is missing and cannot be created, the error is the same as before. When it cannot be determined whether the directory exists (a path component is not a directory, a parent cannot be read), `operation` and `context` are the same as before and only the `error` text changes, from the text of `create_dir_all` to the text of the metadata call.
- `local-store`: `write_atomic` (sync and async) fails with `operation: CreateDir` when the parent of the target is a regular file (on Unix it was `operation: Read`, context "existing file metadata"; elsewhere it was the failure to create the temporary file).
- `local-store`: `DirStorage::delete` / `AsyncDirStorage::delete` on a dangling symlink remove the link itself and return `Ok(())` (the link was left in place before). `exists` is still `Ok(false)` and `load_raw_string` still "File not found" for it.
- `version-migrate`: the `DirStorage`, `AsyncDirStorage`, `VersionedDirStorage` and `VersionedAsyncDirStorage` call the `local-store` operations above (`new`, `list_ids`, `exists`, `delete`, load) and wrap the `IoError` in `MigrationError::Store`, so the same changes show in those four types. The re-exported `AppPaths` and `PrefPath` get the directory creation change.
- `version-migrate`: `FileStorage::new` and `VersionedFileStorage::new` now share the code that decides the JSON `ConfigMigrator` starts from, and read the file once (no check followed by a read, with a possible change in between).
- These changes were tried on Unix (the tests that need a path component that is not a directory are `#[cfg(unix)]`). On Windows such a path may be reported as NotFound, and then it is still treated as missing there.

### Deprecated
- `UnregisteredVersionPolicy::Warn` (the default). In 0.23, data whose version is not accepted (see Changed for the entry points) fails with `MigrationError::MigrationPathNotDefined`, `UnregisteredVersionPolicy::Warn` is removed, and the equal-precedence registration above becomes an error. To read data written by a newer version, use `load_forward`; to try the 0.23 behaviour now, set `UnregisteredVersionPolicy::Reject`.
- In 0.23, `load_with_fallback` returns `MigrationPathNotDefined` (with the JSON text of the value as `version`) for a version field that is not a string. Data without a version field is still read from the first version. This also applies to unversioned legacy data that has its own field with the same name as the version key holding a non-string value (for example `{"version": 3, "name": "x"}`): 0.21 read it as the first version; from 0.23 it is an error, so use a different version key (`with_keys`) for such data.
- A path whose latest registered version is not semver (only possible for a path with a single version) has no newer versions, so `load_forward` also treats every unregistered version of such a path as not accepted: it warns in 0.22 and fails in 0.23.

### Removed
- `version-migrate`: the `serde_yaml` dev dependency, and the two tests that only tested YAML (`test_load_from_yaml`, `test_load_from_yaml_latest_version`). `test_load_from_multi_format_consistency` now compares JSON and TOML. The README and `docs/design/architecture.md` no longer show a YAML example; `load_from` still accepts any value that implements serde's `Serialize`.
- The `make release-check`, `make release`, `make release-patch` and `make release-minor` targets (they called `cargo release`) and `release.toml`. Versions are changed by hand (see Changed).

### Fixed
- `version-migrate`: the documentation of `save_domain` / `save_domain_flat` said `MigrationPathNotDefined` is returned for an entity without save support; it is `EntityNotFound`.
- `local-store`: a temporary file left behind by a write that failed between creating it and renaming it is now removed. If it cannot be removed, that is added to the `context` of the returned error.
- `local-store`, `version-migrate`: a failure to check whether a path exists is no longer reported as "the path does not exist" (`exists` returned `Ok(false)`, `delete` returned `Ok(())` without deleting, `load_raw_string` said "File not found" for a file that could not be read, `FileStorage::new` / `VersionedFileStorage::new` treated the file as missing, `DirStorage::list_ids` skipped the entry, and creating a directory over a regular file succeeded). See Changed for each case.

### Security
- `local-store`: atomic writes did not carry over the permission bits of the file they replaced. `FileStorage::write_string`, `DirStorage` and `AsyncDirStorage` rewrote a file by creating a new temporary file with the default mode of the process umask and renaming it into place, so a file with restricted permissions could end up with wider ones after a rewrite. For example, a `0600` configuration file could become `0644`, readable by other users. From 0.22, an existing file's permission bits (`mode & 0o777`) are set on the temporary file before any content is written (Unix; new files still get the default mode). setuid, setgid and sticky bits, owner, group, ACLs and extended attributes are not carried over. Files that were already rewritten by an earlier release keep the mode they were given then; check the permissions of files that should be private and tighten them if needed.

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
