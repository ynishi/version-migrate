//! Migration manager and builder pattern for defining type-safe migration paths.

use crate::errors::MigrationError;
use crate::forward::{ForwardContext, Forwardable};
use crate::{IntoDomain, MigratesTo, Versioned};
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::collections::HashMap;
use std::marker::PhantomData;

mod path;

use path::{Classified, EntityMigrationPath, PathDraft, PathParts, PlannedRun};

type MigrationFn =
    Box<dyn Fn(serde_json::Value) -> Result<serde_json::Value, MigrationError> + Send + Sync>;

/// Type-erased function for saving domain entities
type DomainSaveFn =
    Box<dyn Fn(serde_json::Value, &str, &str) -> Result<String, MigrationError> + Send + Sync>;
type DomainSaveFlatFn =
    Box<dyn Fn(serde_json::Value, &str) -> Result<String, MigrationError> + Send + Sync>;

/// How a version string found in data relates to a registered migration path.
///
/// Returned by [`Migrator::version_standing`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum VersionStanding {
    /// One of the registered versions.
    Registered,
    /// Parses as semver and has higher precedence than the latest registered version.
    ///
    /// Never produced for a path whose latest registered version is not semver (only possible
    /// for a path with a single version); such a path classifies every other version as
    /// `Unregistered`.
    Newer,
    /// Anything else: older, in between, or not semver.
    Unregistered,
}

/// How `Migrator` treats data whose version it does not accept.
///
/// "Not accepted" means:
/// - in `load`, `load_flat`, `load_with_fallback` and their variants: a version string that is
///   not one of the registered versions (newer ones included);
/// - in `load_forward*`: a version string that is neither registered nor newer than the latest
///   registered version (older, in between, not semver);
/// - in `load_with_fallback`: a version field that is present but is not a string.
///
/// Not covered by this policy (same under every setting, never warns):
/// - `load_forward*` reading a version newer than the latest registered one (read with the
///   latest registered type);
/// - `load_with_fallback` reading data that has no version field (read as the first version).
///
/// "Newer" requires the latest registered version to be semver. A path whose latest registered
/// version is not semver (only possible for a path with a single version) has no newer
/// versions: in `load_forward*` every unregistered version of such a path is covered by this
/// policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum UnregisteredVersionPolicy {
    /// Return `MigrationError::MigrationPathNotDefined`. The only behaviour from 0.23.
    Reject,
    /// Accept the data as 0.21 did and log a warning. How it is read is unchanged from 0.21:
    /// a version string that is not registered is read with the latest registered type;
    /// in `load_with_fallback`, a version field that is not a string is read as the first version.
    ///
    /// The warning is logged at `warn` level once per registered entity per `Migrator` instance
    /// (registering the entity again starts over); later
    /// occurrences for that entity (any version, any entry point) are logged at `debug` level.
    /// A program that builds a new `Migrator` for every load gets the warning on every load.
    #[deprecated(
        since = "0.22.0",
        note = "unregistered versions become an error in 0.23; use `load_forward` for newer versions"
    )]
    Warn,
}

impl Default for UnregisteredVersionPolicy {
    #[allow(deprecated)]
    fn default() -> Self {
        Self::Warn
    }
}

/// The version information found in data loaded through an exact entry point.
///
/// Only a record of what the data holds; how each case is read is decided in
/// `Migrator::plan_exact`.
enum DataVersion<'a> {
    /// The version field holds a string.
    Declared(&'a str),
    /// The version field is present but is not a string (number, null, object, ...).
    NotAString(&'a serde_json::Value),
    /// There is no version field.
    Absent,
}

/// Which family of entry point is loading a declared version.
#[derive(Clone, Copy)]
enum LoadKind {
    Exact,
    Forward,
}

/// A version the path does not register, as found in data. Input of
/// `Migrator::tolerate_unregistered`.
enum Unaccepted<'a> {
    Newer(&'a str),
    Unregistered(&'a str),
    NotAString(&'a serde_json::Value),
}

impl Unaccepted<'_> {
    /// The version as shown in errors and warnings: the string itself, or the JSON text of a
    /// value that is not a string.
    fn display_version(&self) -> String {
        match self {
            Self::Newer(version) | Self::Unregistered(version) => (*version).to_string(),
            Self::NotAString(value) => value.to_string(),
        }
    }

    fn describe(&self) -> &'static str {
        match self {
            Self::Newer(_) => "newer than the latest registered version",
            Self::Unregistered(_) => "not a registered version",
            Self::NotAString(_) => "version field is not a string",
        }
    }
}

/// Type-erased functions for saving domain entities by entity name
struct DomainSavers {
    save_fn: DomainSaveFn,
    save_flat_fn: DomainSaveFlatFn,
}

/// The migration manager that orchestrates all migrations.
pub struct Migrator {
    paths: HashMap<String, EntityMigrationPath>,
    default_version_key: Option<String>,
    default_data_key: Option<String>,
    domain_savers: HashMap<String, DomainSavers>,
    unregistered_version_policy: UnregisteredVersionPolicy,
}

impl Migrator {
    /// Creates a new, empty migrator.
    pub fn new() -> Self {
        Self {
            paths: HashMap::new(),
            default_version_key: None,
            default_data_key: None,
            domain_savers: HashMap::new(),
            unregistered_version_policy: UnregisteredVersionPolicy::default(),
        }
    }

    /// Sets how data with an unregistered version is treated.
    ///
    /// Meant for migrators created with `Migrator::new()` or the `migrator!` macro, which
    /// have no builder to configure. See [`UnregisteredVersionPolicy`].
    ///
    /// # Example
    ///
    /// ```ignore
    /// let migrator = migrator!("task" => [TaskV1, TaskV2, TaskEntity])?
    ///     .with_unregistered_version_policy(UnregisteredVersionPolicy::Reject);
    /// ```
    pub fn with_unregistered_version_policy(mut self, policy: UnregisteredVersionPolicy) -> Self {
        self.unregistered_version_policy = policy;
        self
    }

    /// Gets the latest version for a given entity.
    ///
    /// # Returns
    ///
    /// The latest version string if the entity is registered, `None` otherwise.
    pub fn get_latest_version(&self, entity: &str) -> Option<&str> {
        self.paths
            .get(entity)
            .and_then(|path| path.latest_version())
    }

    /// Classifies a version string against the migration path registered for an entity.
    ///
    /// This is the way to tell apart the two reasons a load can be refused with
    /// `MigrationError::MigrationPathNotDefined`: pass the entity and version carried by the
    /// error. A version that is [`VersionStanding::Newer`] comes from a newer writer and can
    /// be read with `load_forward`; [`VersionStanding::Unregistered`] is an old, in-between or
    /// malformed version (for example a typo).
    ///
    /// The one error that does not come from a version string is the `load_with_fallback`
    /// refusal of a version field that is not a string: its `version` is the JSON text of the
    /// value, which is not a version string to classify.
    ///
    /// # Errors
    ///
    /// Returns `MigrationError::EntityNotFound` if the entity is not registered.
    pub fn version_standing(
        &self,
        entity: &str,
        version: &str,
    ) -> Result<VersionStanding, MigrationError> {
        let path = self
            .paths
            .get(entity)
            .ok_or_else(|| MigrationError::EntityNotFound(entity.to_string()))?;

        Ok(path.classify(version).standing())
    }

    /// Creates a builder for configuring the migrator.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let migrator = Migrator::builder()
    ///     .default_version_key("schema_version")
    ///     .default_data_key("payload")
    ///     .build();
    /// ```
    pub fn builder() -> MigratorBuilder {
        MigratorBuilder::new()
    }

    /// Starts defining a migration path for an entity.
    pub fn define(entity: &str) -> MigrationPathBuilder<Start> {
        MigrationPathBuilder::new(entity.to_string())
    }

    /// Registers a migration path with validation.
    ///
    /// This method validates the migration path before registering it:
    /// - Checks for circular migration paths
    /// - Validates version ordering follows semver rules
    ///
    /// # Errors
    ///
    /// Returns an error if validation fails.
    pub fn register<D>(&mut self, path: MigrationPath<D>) -> Result<(), MigrationError> {
        // Resolve key priority: Path custom > Migrator default > EntityPath (trait constants)
        let version_key = path
            .custom_version_key
            .or_else(|| self.default_version_key.clone())
            .unwrap_or_else(|| path.inner.default_version_key().to_string());

        let data_key = path
            .custom_data_key
            .or_else(|| self.default_data_key.clone())
            .unwrap_or_else(|| path.inner.default_data_key().to_string());

        let entity_name = path.entity.clone();
        let final_path =
            EntityMigrationPath::register(&path.entity, path.inner, version_key, data_key)?;

        self.paths.insert(path.entity, final_path);

        // Register domain savers if available
        if let (Some(save_fn), Some(save_flat_fn)) = (path.save_fn, path.save_flat_fn) {
            self.domain_savers.insert(
                entity_name,
                DomainSavers {
                    save_fn,
                    save_flat_fn,
                },
            );
        }

        Ok(())
    }

    /// Decides whether a version declared by data is accepted by an entry point of the given
    /// kind, and returns where its run starts.
    ///
    /// A version the entry point does not accept is handed to `tolerate_unregistered`, which is
    /// the only place the policy is applied. A newer version is accepted without question by
    /// the forward entry points, which exist to read it.
    fn admit<'p>(
        &self,
        entity: &str,
        path: &'p EntityMigrationPath,
        version: &str,
        kind: LoadKind,
    ) -> Result<Classified<'p>, MigrationError> {
        let classified = path.classify(version);

        match (classified.standing(), kind) {
            (VersionStanding::Registered, _) | (VersionStanding::Newer, LoadKind::Forward) => {}
            (VersionStanding::Newer, LoadKind::Exact) => {
                self.tolerate_unregistered(entity, path, Unaccepted::Newer(version))?;
            }
            (VersionStanding::Unregistered, _) => {
                self.tolerate_unregistered(entity, path, Unaccepted::Unregistered(version))?;
            }
        }

        Ok(classified)
    }

    /// Applies the unregistered-version policy to something the path does not register.
    ///
    /// This is the only place the policy is read. `Ok` means the caller reads the data as it
    /// did before the policy existed.
    #[allow(deprecated)]
    fn tolerate_unregistered(
        &self,
        entity: &str,
        path: &EntityMigrationPath,
        found: Unaccepted<'_>,
    ) -> Result<(), MigrationError> {
        match self.unregistered_version_policy {
            UnregisteredVersionPolicy::Warn => {
                // One warning per entity; the rest are debug so a bad file in a loop does not
                // flood the log.
                let message = format!(
                    "entity '{}': version '{}' is not accepted ({}). It is read as before, \
                     but this is a MigrationPathNotDefined error from 0.23; set \
                     UnregisteredVersionPolicy::Reject to get the error now. Data written by a \
                     newer version is read with load_forward.",
                    entity,
                    found.display_version(),
                    found.describe()
                );
                if path.first_unregistered_warning() {
                    log::warn!("{}", message);
                } else {
                    log::debug!("{}", message);
                }
                Ok(())
            }
            UnregisteredVersionPolicy::Reject => Err(MigrationError::MigrationPathNotDefined {
                entity: entity.to_string(),
                version: found.display_version(),
            }),
        }
    }

    /// Plans a run for the exact entry points (`load`, `load_flat`, `load_with_fallback`).
    ///
    /// Data without a string version is read from the oldest registered version; this is the
    /// only place that is decided. A version field that is present but not a string is still
    /// read that way, but it is something the path does not register, so the policy applies.
    fn plan_exact<'p>(
        &self,
        entity: &str,
        path: &'p EntityMigrationPath,
        version: DataVersion<'_>,
    ) -> Result<PlannedRun<'p>, MigrationError> {
        match version {
            DataVersion::Declared(version) => Ok(self
                .admit(entity, path, version, LoadKind::Exact)?
                .into_run()),
            DataVersion::NotAString(value) => {
                self.tolerate_unregistered(entity, path, Unaccepted::NotAString(value))?;
                Ok(path.from_oldest())
            }
            DataVersion::Absent => Ok(path.from_oldest()),
        }
    }

    /// Loads and migrates data from any serde-compatible format.
    ///
    /// This is the generic version that accepts any type implementing `Serialize`.
    /// For JSON strings, use the convenience method `load` instead.
    ///
    /// # Arguments
    ///
    /// * `entity` - The entity name used when registering the migration path
    /// * `data` - Versioned data in any serde-compatible format (e.g., `toml::Value`, `serde_json::Value`)
    ///
    /// # Returns
    ///
    /// The migrated data as the domain model type
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The data cannot be converted to the internal format
    /// - The entity is not registered
    /// - A migration step fails
    ///
    /// # Unregistered versions
    ///
    /// A version string that is not one of the registered versions (one newer than the latest
    /// registered version included) is, by default, read with the latest registered type and
    /// logged as a warning. With [`UnregisteredVersionPolicy::Reject`], and always from 0.23,
    /// it returns `MigrationError::MigrationPathNotDefined`. To read data written by a newer
    /// version, use `load_forward`; [`Migrator::version_standing`] tells the two cases apart.
    ///
    /// # Example
    ///
    /// ```ignore
    /// // Load from TOML
    /// let toml_data: toml::Value = toml::from_str(toml_str)?;
    /// let domain: TaskEntity = migrator.load_from("task", toml_data)?;
    ///
    /// // Load from JSON Value
    /// let json_data: serde_json::Value = serde_json::from_str(json_str)?;
    /// let domain: TaskEntity = migrator.load_from("task", json_data)?;
    /// ```
    pub fn load_from<D, T>(&self, entity: &str, data: T) -> Result<D, MigrationError>
    where
        D: DeserializeOwned,
        T: Serialize,
    {
        // Convert the input data to serde_json::Value for internal processing
        let value = serde_json::to_value(data).map_err(|e| {
            MigrationError::DeserializationError(format!(
                "Failed to convert input data to internal format: {}",
                e
            ))
        })?;

        // Get the migration path for this entity
        let path = self
            .paths
            .get(entity)
            .ok_or_else(|| MigrationError::EntityNotFound(entity.to_string()))?;

        let version_key = path.version_key();
        let data_key = path.data_key();

        // Extract version and data using custom keys
        let obj = value.as_object().ok_or_else(|| {
            MigrationError::DeserializationError(
                "Expected object with version and data fields".to_string(),
            )
        })?;

        let declared_version = obj
            .get(version_key)
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                MigrationError::DeserializationError(format!(
                    "Missing or invalid '{}' field",
                    version_key
                ))
            })?;

        let current_data = obj
            .get(data_key)
            .ok_or_else(|| {
                MigrationError::DeserializationError(format!("Missing '{}' field", data_key))
            })?
            .clone();

        let run = self.plan_exact(entity, path, DataVersion::Declared(declared_version))?;
        let domain_value = run.execute(current_data)?;

        serde_json::from_value(domain_value).map_err(|e| {
            MigrationError::DeserializationError(format!("Failed to convert to domain: {}", e))
        })
    }

    /// Loads and migrates data from a JSON string.
    ///
    /// This is a convenience method for the common case of loading from JSON.
    /// For other formats, use `load_from` instead.
    ///
    /// # Arguments
    ///
    /// * `entity` - The entity name used when registering the migration path
    /// * `json` - A JSON string containing versioned data
    ///
    /// # Returns
    ///
    /// The migrated data as the domain model type
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The JSON cannot be parsed
    /// - The entity is not registered
    /// - A migration step fails
    ///
    /// # Unregistered versions
    ///
    /// A version string that is not one of the registered versions (one newer than the latest
    /// registered version included) is, by default, read with the latest registered type and
    /// logged as a warning. With [`UnregisteredVersionPolicy::Reject`], and always from 0.23,
    /// it returns `MigrationError::MigrationPathNotDefined`. To read data written by a newer
    /// version, use `load_forward`; [`Migrator::version_standing`] tells the two cases apart.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let json = r#"{"version":"1.0.0","data":{"id":"task-1","title":"My Task"}}"#;
    /// let domain: TaskEntity = migrator.load("task", json)?;
    /// ```
    pub fn load<D: DeserializeOwned>(&self, entity: &str, json: &str) -> Result<D, MigrationError> {
        let data: serde_json::Value = serde_json::from_str(json).map_err(|e| {
            MigrationError::DeserializationError(format!("Failed to parse JSON: {}", e))
        })?;
        self.load_from(entity, data)
    }

    /// Loads and migrates data from any serde-compatible format with fallback for legacy data.
    ///
    /// This method attempts to load data as versioned first. If version field is missing,
    /// it treats the data as version 0 (the first version in the migration chain).
    ///
    /// # Arguments
    ///
    /// * `entity` - The entity name used when registering the migration path
    /// * `data` - Data that may or may not have version information
    ///
    /// # Returns
    ///
    /// The migrated data as the domain model type
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The data cannot be converted to the internal format
    /// - The entity is not registered
    /// - A migration step fails
    ///
    /// # Unregistered versions
    ///
    /// Data with no version field is read from the first registered version under every
    /// setting; that is not an unregistered version.
    ///
    /// A version string that is not one of the registered versions (one newer than the latest
    /// registered version included) is, by default, read with the latest registered type and
    /// logged as a warning. A version field that is present but is not a string is, by
    /// default, read from the first registered version as before and logged as a warning.
    /// With [`UnregisteredVersionPolicy::Reject`], and always from 0.23, both return
    /// `MigrationError::MigrationPathNotDefined`; for a field that is not a string its
    /// `version` is the JSON text of the value, which [`Migrator::version_standing`] cannot
    /// classify. To read data written by a newer version, use `load_forward`.
    ///
    /// # Example
    ///
    /// ```ignore
    /// // Works with versioned data
    /// let versioned_json = r#"{"version":"1.0.0","data":{"id":"task-1","title":"My Task"}}"#;
    /// let domain: TaskEntity = migrator.load_with_fallback("task", versioned_json)?;
    ///
    /// // Works with legacy data (no version field) - treats as V1
    /// let legacy_json = r#"{"id":"task-1","title":"My Task"}"#;
    /// let domain: TaskEntity = migrator.load_with_fallback("task", legacy_json)?;
    /// ```
    pub fn load_from_with_fallback<D, T>(&self, entity: &str, data: T) -> Result<D, MigrationError>
    where
        D: DeserializeOwned,
        T: Serialize,
    {
        // Convert the input data to serde_json::Value for internal processing
        let value = serde_json::to_value(data).map_err(|e| {
            MigrationError::DeserializationError(format!(
                "Failed to convert input data to internal format: {}",
                e
            ))
        })?;

        // Get the migration path for this entity
        let path = self
            .paths
            .get(entity)
            .ok_or_else(|| MigrationError::EntityNotFound(entity.to_string()))?;

        let version_key = path.version_key();
        let data_key = path.data_key();

        let obj = value.as_object().ok_or_else(|| {
            MigrationError::DeserializationError(
                "Expected object format for versioned data".to_string(),
            )
        })?;

        // Record what the data holds; `plan_exact` decides how each case is read.
        // Only a declared version has a separate data field. Without a string version the
        // whole value is the data.
        let (run, declared_data) = match obj.get(version_key) {
            Some(serde_json::Value::String(declared_version)) => {
                let data = obj
                    .get(data_key)
                    .ok_or_else(|| {
                        MigrationError::DeserializationError(format!(
                            "Missing '{}' field",
                            data_key
                        ))
                    })?
                    .clone();
                let run = self.plan_exact(entity, path, DataVersion::Declared(declared_version))?;
                (run, Some(data))
            }
            Some(other) => {
                let run = self.plan_exact(entity, path, DataVersion::NotAString(other))?;
                (run, None)
            }
            None => (self.plan_exact(entity, path, DataVersion::Absent)?, None),
        };
        let current_data = declared_data.unwrap_or(value);

        let domain_value = run.execute(current_data)?;

        serde_json::from_value(domain_value).map_err(|e| {
            MigrationError::DeserializationError(format!("Failed to convert to domain: {}", e))
        })
    }

    /// Loads and migrates data from a JSON string with fallback for legacy data.
    ///
    /// This is a convenience method for `load_from_with_fallback` that accepts JSON strings.
    ///
    /// # Arguments
    ///
    /// * `entity` - The entity name used when registering the migration path
    /// * `json` - A JSON string that may or may not contain version information
    ///
    /// # Returns
    ///
    /// The migrated data as the domain model type
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The JSON cannot be parsed
    /// - The entity is not registered
    /// - A migration step fails
    ///
    /// # Unregistered versions
    ///
    /// Data with no version field is read from the first registered version under every
    /// setting; that is not an unregistered version.
    ///
    /// A version string that is not one of the registered versions (one newer than the latest
    /// registered version included) is, by default, read with the latest registered type and
    /// logged as a warning. A version field that is present but is not a string is, by
    /// default, read from the first registered version as before and logged as a warning.
    /// With [`UnregisteredVersionPolicy::Reject`], and always from 0.23, both return
    /// `MigrationError::MigrationPathNotDefined`; for a field that is not a string its
    /// `version` is the JSON text of the value, which [`Migrator::version_standing`] cannot
    /// classify. To read data written by a newer version, use `load_forward`.
    ///
    /// # Example
    ///
    /// ```ignore
    /// // Works with versioned data
    /// let versioned_json = r#"{"version":"1.0.0","data":{"id":"task-1","title":"My Task"}}"#;
    /// let domain: TaskEntity = migrator.load_with_fallback("task", versioned_json)?;
    ///
    /// // Works with legacy data (no version field) - treats as V1
    /// let legacy_json = r#"{"id":"task-1","title":"My Task"}"#;
    /// let domain: TaskEntity = migrator.load_with_fallback("task", legacy_json)?;
    /// ```
    pub fn load_with_fallback<D: DeserializeOwned>(
        &self,
        entity: &str,
        json: &str,
    ) -> Result<D, MigrationError> {
        let data: serde_json::Value = serde_json::from_str(json).map_err(|e| {
            MigrationError::DeserializationError(format!("Failed to parse JSON: {}", e))
        })?;
        self.load_from_with_fallback(entity, data)
    }

    /// Loads and migrates data from a flat format JSON string.
    ///
    /// This is a convenience method for loading from flat format JSON where the version
    /// field is at the same level as the data fields.
    ///
    /// # Arguments
    ///
    /// * `entity` - The entity name used when registering the migration path
    /// * `json` - A JSON string containing versioned data in flat format
    ///
    /// # Returns
    ///
    /// The migrated data as the domain model type
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The JSON cannot be parsed
    /// - The entity is not registered
    /// - A migration step fails
    ///
    /// # Unregistered versions
    ///
    /// A version string that is not one of the registered versions (one newer than the latest
    /// registered version included) is, by default, read with the latest registered type and
    /// logged as a warning. With [`UnregisteredVersionPolicy::Reject`], and always from 0.23,
    /// it returns `MigrationError::MigrationPathNotDefined`. To read data written by a newer
    /// version, use `load_forward_flat`; [`Migrator::version_standing`] tells the two cases
    /// apart.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let json = r#"{"version":"1.0.0","id":"task-1","title":"My Task"}"#;
    /// let domain: TaskEntity = migrator.load_flat("task", json)?;
    /// ```
    pub fn load_flat<D: DeserializeOwned>(
        &self,
        entity: &str,
        json: &str,
    ) -> Result<D, MigrationError> {
        let data: serde_json::Value = serde_json::from_str(json).map_err(|e| {
            MigrationError::DeserializationError(format!("Failed to parse JSON: {}", e))
        })?;
        self.load_flat_from(entity, data)
    }

    /// Loads and migrates data from any serde-compatible format in flat format.
    ///
    /// This method expects the version field to be at the same level as the data fields.
    /// It uses the registered migration path's runtime-configured keys (respecting the
    /// Path > Migrator > Trait priority).
    ///
    /// # Arguments
    ///
    /// * `entity` - The entity name used when registering the migration path
    /// * `value` - A serde-compatible value containing versioned data in flat format
    ///
    /// # Returns
    ///
    /// The migrated data as the domain model type
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The entity is not registered
    /// - The data format is invalid
    /// - A migration step fails
    ///
    /// # Unregistered versions
    ///
    /// A version string that is not one of the registered versions (one newer than the latest
    /// registered version included) is, by default, read with the latest registered type and
    /// logged as a warning. With [`UnregisteredVersionPolicy::Reject`], and always from 0.23,
    /// it returns `MigrationError::MigrationPathNotDefined`. To read data written by a newer
    /// version, use `load_forward_flat`; [`Migrator::version_standing`] tells the two cases
    /// apart.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let toml_value: toml::Value = toml::from_str(toml_str)?;
    /// let domain: TaskEntity = migrator.load_flat_from("task", toml_value)?;
    /// ```
    pub fn load_flat_from<D, T>(&self, entity: &str, value: T) -> Result<D, MigrationError>
    where
        D: DeserializeOwned,
        T: Serialize,
    {
        let path = self
            .paths
            .get(entity)
            .ok_or_else(|| MigrationError::EntityNotFound(entity.to_string()))?;

        let version_key = path.version_key();

        // Convert to serde_json::Value for manipulation
        let mut value = serde_json::to_value(value).map_err(|e| {
            MigrationError::SerializationError(format!("Failed to convert input: {}", e))
        })?;

        // Extract version from the flat structure
        let obj = value.as_object_mut().ok_or_else(|| {
            MigrationError::DeserializationError(
                "Expected object with version field at top level".to_string(),
            )
        })?;

        let version_value = obj.remove(version_key).ok_or_else(|| {
            MigrationError::DeserializationError(format!(
                "Missing '{}' field in flat format",
                version_key
            ))
        })?;
        let declared_version = version_value.as_str().ok_or_else(|| {
            MigrationError::DeserializationError(format!("Invalid '{}' field type", version_key))
        })?;

        let run = self.plan_exact(entity, path, DataVersion::Declared(declared_version))?;

        // The version field has been removed, so what is left is the data fields
        let domain_value = run.execute(value)?;

        serde_json::from_value(domain_value).map_err(|e| {
            MigrationError::DeserializationError(format!("Failed to convert to domain: {}", e))
        })
    }

    /// Saves versioned data to a JSON string.
    ///
    /// This method wraps the provided data with its version information and serializes
    /// it to JSON format. The resulting JSON can later be loaded and migrated using
    /// the `load` method.
    ///
    /// # Arguments
    ///
    /// * `data` - The versioned data to save
    ///
    /// # Returns
    ///
    /// A JSON string with the format: `{"version":"x.y.z","data":{...}}`
    ///
    /// # Errors
    ///
    /// Returns `SerializationError` if the data cannot be serialized to JSON.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let task = TaskV1_0_0 {
    ///     id: "task-1".to_string(),
    ///     title: "My Task".to_string(),
    /// };
    ///
    /// let migrator = Migrator::new();
    /// let json = migrator.save(task)?;
    /// // json: {"version":"1.0.0","data":{"id":"task-1","title":"My Task"}}
    /// ```
    pub fn save<T: Versioned + Serialize>(&self, data: T) -> Result<String, MigrationError> {
        // Use custom keys from the type's Versioned trait
        let version_key = T::VERSION_KEY;
        let data_key = T::DATA_KEY;

        // Serialize the data
        let data_value = serde_json::to_value(&data).map_err(|e| {
            MigrationError::SerializationError(format!("Failed to serialize data: {}", e))
        })?;

        // Build the wrapper with custom keys
        let mut map = serde_json::Map::new();
        map.insert(
            version_key.to_string(),
            serde_json::Value::String(T::VERSION.to_string()),
        );
        map.insert(data_key.to_string(), data_value);

        serde_json::to_string(&map).map_err(|e| {
            MigrationError::SerializationError(format!("Failed to serialize wrapper: {}", e))
        })
    }

    /// Saves versioned data to a JSON string in flat format.
    ///
    /// Unlike `save()`, this method produces a flat JSON structure where the version
    /// field is at the same level as the data fields, not wrapped in a separate object.
    ///
    /// # Arguments
    ///
    /// * `data` - The versioned data to save
    ///
    /// # Returns
    ///
    /// A JSON string with the format: `{"version":"x.y.z","field1":"value1",...}`
    ///
    /// # Errors
    ///
    /// Returns `SerializationError` if the data cannot be serialized to JSON.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let task = TaskV1_0_0 {
    ///     id: "task-1".to_string(),
    ///     title: "My Task".to_string(),
    /// };
    ///
    /// let migrator = Migrator::new();
    /// let json = migrator.save_flat(task)?;
    /// // json: {"version":"1.0.0","id":"task-1","title":"My Task"}
    /// ```
    pub fn save_flat<T: Versioned + Serialize>(&self, data: T) -> Result<String, MigrationError> {
        let version_key = T::VERSION_KEY;

        // Serialize the data to a JSON object
        let mut data_value = serde_json::to_value(&data).map_err(|e| {
            MigrationError::SerializationError(format!("Failed to serialize data: {}", e))
        })?;

        // Ensure it's an object so we can add the version field
        let obj = data_value.as_object_mut().ok_or_else(|| {
            MigrationError::SerializationError(
                "Data must serialize to a JSON object for flat format".to_string(),
            )
        })?;

        // Add the version field to the same level as data fields
        obj.insert(
            version_key.to_string(),
            serde_json::Value::String(T::VERSION.to_string()),
        );

        serde_json::to_string(&obj).map_err(|e| {
            MigrationError::SerializationError(format!("Failed to serialize flat format: {}", e))
        })
    }

    /// Loads and migrates multiple entities from any serde-compatible format.
    ///
    /// This is the generic version that accepts any type implementing `Serialize`.
    /// For JSON arrays, use the convenience method `load_vec` instead.
    ///
    /// # Arguments
    ///
    /// * `entity` - The entity name used when registering the migration path
    /// * `data` - Array of versioned data in any serde-compatible format
    ///
    /// # Returns
    ///
    /// A vector of migrated data as domain model types
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The data cannot be converted to the internal format
    /// - The entity is not registered
    /// - Any migration step fails
    ///
    /// # Unregistered versions
    ///
    /// Each element is loaded as by `load_from`: a version string that is not one of the
    /// registered versions (one newer than the latest registered version included) is, by
    /// default, read with the latest registered type and logged as a warning. With
    /// [`UnregisteredVersionPolicy::Reject`], and always from 0.23, loading stops with
    /// `MigrationError::MigrationPathNotDefined`. To read data written by a newer version, use
    /// `load_forward`.
    ///
    /// # Example
    ///
    /// ```ignore
    /// // Load from TOML array
    /// let toml_array: Vec<toml::Value> = /* ... */;
    /// let domains: Vec<TaskEntity> = migrator.load_vec_from("task", toml_array)?;
    ///
    /// // Load from JSON Value array
    /// let json_array: Vec<serde_json::Value> = /* ... */;
    /// let domains: Vec<TaskEntity> = migrator.load_vec_from("task", json_array)?;
    /// ```
    pub fn load_vec_from<D, T>(&self, entity: &str, data: Vec<T>) -> Result<Vec<D>, MigrationError>
    where
        D: DeserializeOwned,
        T: Serialize,
    {
        data.into_iter()
            .map(|item| self.load_from(entity, item))
            .collect()
    }

    /// Loads and migrates multiple entities from a JSON array string.
    ///
    /// This is a convenience method for the common case of loading from a JSON array.
    /// For other formats, use `load_vec_from` instead.
    ///
    /// # Arguments
    ///
    /// * `entity` - The entity name used when registering the migration path
    /// * `json` - A JSON array string containing versioned data
    ///
    /// # Returns
    ///
    /// A vector of migrated data as domain model types
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The JSON cannot be parsed
    /// - The entity is not registered
    /// - Any migration step fails
    ///
    /// # Unregistered versions
    ///
    /// Each element is loaded as by `load`: a version string that is not one of the registered
    /// versions (one newer than the latest registered version included) is, by default, read
    /// with the latest registered type and logged as a warning. With
    /// [`UnregisteredVersionPolicy::Reject`], and always from 0.23, loading stops with
    /// `MigrationError::MigrationPathNotDefined`. To read data written by a newer version, use
    /// `load_forward`.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let json = r#"[
    ///     {"version":"1.0.0","data":{"id":"task-1","title":"Task 1"}},
    ///     {"version":"1.0.0","data":{"id":"task-2","title":"Task 2"}}
    /// ]"#;
    /// let domains: Vec<TaskEntity> = migrator.load_vec("task", json)?;
    /// ```
    pub fn load_vec<D: DeserializeOwned>(
        &self,
        entity: &str,
        json: &str,
    ) -> Result<Vec<D>, MigrationError> {
        let data: Vec<serde_json::Value> = serde_json::from_str(json).map_err(|e| {
            MigrationError::DeserializationError(format!("Failed to parse JSON array: {}", e))
        })?;
        self.load_vec_from(entity, data)
    }

    /// Loads and migrates multiple entities from a flat format JSON array string.
    ///
    /// This is a convenience method for loading from a JSON array where each element
    /// has the version field at the same level as the data fields.
    ///
    /// # Arguments
    ///
    /// * `entity` - The entity name used when registering the migration path
    /// * `json` - A JSON array string containing versioned data in flat format
    ///
    /// # Returns
    ///
    /// A vector of migrated data as domain model types
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The JSON cannot be parsed
    /// - The entity is not registered
    /// - Any migration step fails
    ///
    /// # Unregistered versions
    ///
    /// Each element is loaded as by `load_flat`: a version string that is not one of the
    /// registered versions (one newer than the latest registered version included) is, by
    /// default, read with the latest registered type and logged as a warning. With
    /// [`UnregisteredVersionPolicy::Reject`], and always from 0.23, loading stops with
    /// `MigrationError::MigrationPathNotDefined`. To read data written by a newer version, use
    /// `load_forward_flat`.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let json = r#"[
    ///     {"version":"1.0.0","id":"task-1","title":"Task 1"},
    ///     {"version":"1.0.0","id":"task-2","title":"Task 2"}
    /// ]"#;
    /// let domains: Vec<TaskEntity> = migrator.load_vec_flat("task", json)?;
    /// ```
    pub fn load_vec_flat<D: DeserializeOwned>(
        &self,
        entity: &str,
        json: &str,
    ) -> Result<Vec<D>, MigrationError> {
        let data: Vec<serde_json::Value> = serde_json::from_str(json).map_err(|e| {
            MigrationError::DeserializationError(format!("Failed to parse JSON array: {}", e))
        })?;
        self.load_vec_flat_from(entity, data)
    }

    /// Loads and migrates multiple entities from any serde-compatible format in flat format.
    ///
    /// This method expects each element to have the version field at the same level
    /// as the data fields. It uses the registered migration path's runtime-configured
    /// keys (respecting the Path > Migrator > Trait priority).
    ///
    /// # Arguments
    ///
    /// * `entity` - The entity name used when registering the migration path
    /// * `data` - Vector of serde-compatible values in flat format
    ///
    /// # Returns
    ///
    /// A vector of migrated data as domain model types
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The entity is not registered
    /// - The data format is invalid
    /// - Any migration step fails
    ///
    /// # Unregistered versions
    ///
    /// Each element is loaded as by `load_flat_from`: a version string that is not one of the
    /// registered versions (one newer than the latest registered version included) is, by
    /// default, read with the latest registered type and logged as a warning. With
    /// [`UnregisteredVersionPolicy::Reject`], and always from 0.23, loading stops with
    /// `MigrationError::MigrationPathNotDefined`. To read data written by a newer version, use
    /// `load_forward_flat`.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let toml_array: Vec<toml::Value> = /* ... */;
    /// let domains: Vec<TaskEntity> = migrator.load_vec_flat_from("task", toml_array)?;
    /// ```
    pub fn load_vec_flat_from<D, T>(
        &self,
        entity: &str,
        data: Vec<T>,
    ) -> Result<Vec<D>, MigrationError>
    where
        D: DeserializeOwned,
        T: Serialize,
    {
        data.into_iter()
            .map(|item| self.load_flat_from(entity, item))
            .collect()
    }

    /// Saves multiple versioned entities to a JSON array string.
    ///
    /// This method wraps each item with its version information and serializes
    /// them as a JSON array. The resulting JSON can later be loaded and migrated
    /// using the `load_vec` method.
    ///
    /// # Arguments
    ///
    /// * `data` - Vector of versioned data to save
    ///
    /// # Returns
    ///
    /// A JSON array string where each element has the format: `{"version":"x.y.z","data":{...}}`
    ///
    /// # Errors
    ///
    /// Returns `SerializationError` if the data cannot be serialized to JSON.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let tasks = vec![
    ///     TaskV1_0_0 {
    ///         id: "task-1".to_string(),
    ///         title: "Task 1".to_string(),
    ///     },
    ///     TaskV1_0_0 {
    ///         id: "task-2".to_string(),
    ///         title: "Task 2".to_string(),
    ///     },
    /// ];
    ///
    /// let migrator = Migrator::new();
    /// let json = migrator.save_vec(tasks)?;
    /// // json: [{"version":"1.0.0","data":{"id":"task-1",...}}, ...]
    /// ```
    pub fn save_vec<T: Versioned + Serialize>(
        &self,
        data: Vec<T>,
    ) -> Result<String, MigrationError> {
        let version_key = T::VERSION_KEY;
        let data_key = T::DATA_KEY;

        let wrappers: Result<Vec<serde_json::Value>, MigrationError> = data
            .into_iter()
            .map(|item| {
                let data_value = serde_json::to_value(&item).map_err(|e| {
                    MigrationError::SerializationError(format!("Failed to serialize item: {}", e))
                })?;

                let mut map = serde_json::Map::new();
                map.insert(
                    version_key.to_string(),
                    serde_json::Value::String(T::VERSION.to_string()),
                );
                map.insert(data_key.to_string(), data_value);

                Ok(serde_json::Value::Object(map))
            })
            .collect();

        serde_json::to_string(&wrappers?).map_err(|e| {
            MigrationError::SerializationError(format!("Failed to serialize data array: {}", e))
        })
    }

    /// Saves multiple versioned entities to a JSON array string in flat format.
    ///
    /// This method serializes each item with the version field at the same level
    /// as the data fields, not wrapped in a separate object.
    ///
    /// # Arguments
    ///
    /// * `data` - Vector of versioned data to save
    ///
    /// # Returns
    ///
    /// A JSON array string where each element has the format: `{"version":"x.y.z","field1":"value1",...}`
    ///
    /// # Errors
    ///
    /// Returns `SerializationError` if the data cannot be serialized to JSON.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let tasks = vec![
    ///     TaskV1_0_0 {
    ///         id: "task-1".to_string(),
    ///         title: "Task 1".to_string(),
    ///     },
    ///     TaskV1_0_0 {
    ///         id: "task-2".to_string(),
    ///         title: "Task 2".to_string(),
    ///     },
    /// ];
    ///
    /// let migrator = Migrator::new();
    /// let json = migrator.save_vec_flat(tasks)?;
    /// // json: [{"version":"1.0.0","id":"task-1",...}, ...]
    /// ```
    pub fn save_vec_flat<T: Versioned + Serialize>(
        &self,
        data: Vec<T>,
    ) -> Result<String, MigrationError> {
        let version_key = T::VERSION_KEY;

        let flat_items: Result<Vec<serde_json::Value>, MigrationError> = data
            .into_iter()
            .map(|item| {
                let mut data_value = serde_json::to_value(&item).map_err(|e| {
                    MigrationError::SerializationError(format!("Failed to serialize item: {}", e))
                })?;

                let obj = data_value.as_object_mut().ok_or_else(|| {
                    MigrationError::SerializationError(
                        "Data must serialize to a JSON object for flat format".to_string(),
                    )
                })?;

                // Add version field at the same level
                obj.insert(
                    version_key.to_string(),
                    serde_json::Value::String(T::VERSION.to_string()),
                );

                Ok(serde_json::Value::Object(obj.clone()))
            })
            .collect();

        serde_json::to_string(&flat_items?).map_err(|e| {
            MigrationError::SerializationError(format!(
                "Failed to serialize flat data array: {}",
                e
            ))
        })
    }

    // =========================================================================
    // Forward Compatibility API
    // =========================================================================

    /// Loads data with forward compatibility support.
    ///
    /// This method allows loading data from versions that don't exist in the current
    /// codebase yet. Unknown versions are deserialized using the latest known schema,
    /// and unknown fields are preserved for later saving.
    ///
    /// # ⚠️ Requirements
    ///
    /// Forward compatibility assumes **additive-only schema changes**:
    ///
    /// - ✅ Field additions (future version has new fields) → OK, unknown fields preserved
    /// - ❌ Field deletions → Deserialization will fail
    /// - ❌ Field type changes → Data corruption
    /// - ❌ Field semantic changes → Logic bugs
    ///
    /// # Arguments
    ///
    /// * `entity` - The entity name used when registering the migration path
    /// * `json` - A JSON string containing versioned data
    ///
    /// # Returns
    ///
    /// A `Forwardable<D>` wrapper containing the domain model and context for preserving
    /// unknown fields when saving.
    ///
    /// # Unregistered versions
    ///
    /// A version that parses as semver and has higher precedence than the latest registered
    /// version is read with the latest registered type under every setting, without a warning.
    /// Any other version that is not registered (older, in between, not semver) is, by default,
    /// read with the latest registered type and logged as a warning; with
    /// [`UnregisteredVersionPolicy::Reject`], and always from 0.23, it returns
    /// `MigrationError::MigrationPathNotDefined`.
    ///
    /// "Newer" can only be judged when the latest registered version is semver. A path with a
    /// single version that is not semver has no newer versions, so every unregistered version of
    /// such a path is handled as in the second case.
    ///
    /// [`Forwardable::version_standing`] tells how the version of the loaded data related to
    /// the path.
    ///
    /// # Example
    ///
    /// ```ignore
    /// // Data from a future version (2.0.0) that doesn't exist in code yet
    /// let json = r#"{"version":"2.0.0","data":{"id":"1","title":"Task","new_field":"value"}}"#;
    ///
    /// // Load with forward compatibility (V1 is the latest known version)
    /// let mut task: Forwardable<TaskEntity> = migrator.load_forward("task", json)?;
    ///
    /// // Check if it was a lossy load
    /// if task.was_lossy() {
    ///     eprintln!("Warning: Loaded from unknown version {}", task.original_version());
    /// }
    ///
    /// // Modify the data
    /// task.title = "Updated".to_string();
    ///
    /// // Save preserving unknown fields and original version
    /// let saved = migrator.save_forward(&task)?;
    /// // → {"version":"2.0.0","data":{"id":"1","title":"Updated","new_field":"value"}}
    /// ```
    pub fn load_forward<D: DeserializeOwned>(
        &self,
        entity: &str,
        json: &str,
    ) -> Result<Forwardable<D>, MigrationError> {
        let value: serde_json::Value = serde_json::from_str(json).map_err(|e| {
            MigrationError::DeserializationError(format!("Failed to parse JSON: {}", e))
        })?;
        self.load_forward_from(entity, value, false)
    }

    /// Loads data with forward compatibility support from flat format.
    ///
    /// Same as `load_forward` but expects flat format where version is at the same
    /// level as data fields. Versions that are not registered are handled as described in
    /// `load_forward`.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let json = r#"{"version":"2.0.0","id":"1","title":"Task","new_field":"value"}"#;
    /// let task: Forwardable<TaskEntity> = migrator.load_forward_flat("task", json)?;
    /// ```
    pub fn load_forward_flat<D: DeserializeOwned>(
        &self,
        entity: &str,
        json: &str,
    ) -> Result<Forwardable<D>, MigrationError> {
        let value: serde_json::Value = serde_json::from_str(json).map_err(|e| {
            MigrationError::DeserializationError(format!("Failed to parse JSON: {}", e))
        })?;
        self.load_forward_from(entity, value, true)
    }

    /// Internal implementation for forward-compatible loading.
    fn load_forward_from<D: DeserializeOwned>(
        &self,
        entity: &str,
        value: serde_json::Value,
        is_flat: bool,
    ) -> Result<Forwardable<D>, MigrationError> {
        let path = self
            .paths
            .get(entity)
            .ok_or_else(|| MigrationError::EntityNotFound(entity.to_string()))?;

        let version_key = path.version_key();
        let data_key = path.data_key();

        let obj = value.as_object().ok_or_else(|| {
            MigrationError::DeserializationError("Expected JSON object".to_string())
        })?;

        // Extract version
        let original_version = obj
            .get(version_key)
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                MigrationError::DeserializationError(format!(
                    "Missing or invalid '{}' field",
                    version_key
                ))
            })?
            .to_string();

        // Extract data (handling both wrapped and flat formats)
        let (data_value, all_fields) = if is_flat {
            // Flat format: data fields are at the same level as version
            let mut fields = obj.clone();
            fields.remove(version_key);
            (serde_json::Value::Object(fields.clone()), fields)
        } else {
            // Wrapped format: data is in a separate field
            let data = obj
                .get(data_key)
                .ok_or_else(|| {
                    MigrationError::DeserializationError(format!("Missing '{}' field", data_key))
                })?
                .clone();
            let fields = data
                .as_object()
                .cloned()
                .unwrap_or_else(serde_json::Map::new);
            (data, fields)
        };

        // A registered version is migrated to the latest; a version newer than the latest is
        // read with the latest type as it is. Anything else is an unregistered version.
        let (standing, run) = self
            .admit(entity, path, &original_version, LoadKind::Forward)?
            .into_parts();

        let domain_value = run.execute(data_value)?;

        // Deserialize to domain type
        let domain: D = serde_json::from_value(domain_value.clone()).map_err(|e| {
            MigrationError::DeserializationError(format!("Failed to deserialize domain: {}", e))
        })?;

        // Calculate unknown fields (fields in original data but not in domain)
        let domain_obj = domain_value
            .as_object()
            .cloned()
            .unwrap_or_else(serde_json::Map::new);
        let mut unknown_fields = serde_json::Map::new();
        for (key, value) in all_fields {
            if !domain_obj.contains_key(&key) {
                unknown_fields.insert(key, value);
            }
        }

        let ctx = ForwardContext::new(
            original_version,
            unknown_fields,
            standing,
            version_key.to_string(),
            data_key.to_string(),
            is_flat,
        );

        Ok(Forwardable::new(domain, ctx))
    }

    /// Saves data preserving forward compatibility information.
    ///
    /// This method saves the domain data while preserving unknown fields from the
    /// original data and maintaining the original version number.
    ///
    /// # Arguments
    ///
    /// * `data` - A `Forwardable<D>` wrapper containing domain data and context
    ///
    /// # Returns
    ///
    /// A JSON string with preserved unknown fields and original version.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let mut task: Forwardable<TaskEntity> = migrator.load_forward("task", json)?;
    /// task.title = "Updated".to_string();
    /// let saved = migrator.save_forward(&task)?;
    /// ```
    pub fn save_forward<D: Serialize>(
        &self,
        data: &Forwardable<D>,
    ) -> Result<String, MigrationError> {
        let ctx = data.context();

        // Serialize the domain data
        let mut domain_value = serde_json::to_value(&data.inner).map_err(|e| {
            MigrationError::SerializationError(format!("Failed to serialize domain: {}", e))
        })?;

        // Merge unknown fields back
        if let Some(obj) = domain_value.as_object_mut() {
            for (key, value) in ctx.unknown_fields.iter() {
                if !obj.contains_key(key) {
                    obj.insert(key.clone(), value.clone());
                }
            }
        }

        // Build output based on original format
        if ctx.was_flat {
            // Flat format
            let obj = domain_value.as_object_mut().ok_or_else(|| {
                MigrationError::SerializationError(
                    "Domain must serialize to object for flat format".to_string(),
                )
            })?;
            obj.insert(
                ctx.version_key.clone(),
                serde_json::Value::String(ctx.original_version.clone()),
            );
            serde_json::to_string(&obj).map_err(|e| {
                MigrationError::SerializationError(format!("Failed to serialize: {}", e))
            })
        } else {
            // Wrapped format
            let mut wrapper = serde_json::Map::new();
            wrapper.insert(
                ctx.version_key.clone(),
                serde_json::Value::String(ctx.original_version.clone()),
            );
            wrapper.insert(ctx.data_key.clone(), domain_value);
            serde_json::to_string(&wrapper).map_err(|e| {
                MigrationError::SerializationError(format!("Failed to serialize: {}", e))
            })
        }
    }

    /// Saves a domain entity to a JSON string using its latest versioned format.
    ///
    /// This method automatically converts the domain entity to its latest version
    /// and saves it with version information.
    ///
    /// # Arguments
    ///
    /// * `entity` - The domain entity to save (must implement `LatestVersioned`)
    ///
    /// # Returns
    ///
    /// A JSON string with the format: `{"version":"x.y.z","data":{...}}`
    ///
    /// # Errors
    ///
    /// Returns `SerializationError` if the entity cannot be serialized to JSON.
    ///
    /// # Example
    ///
    /// ```ignore
    /// #[version_migrate(entity = "task", latest = TaskV1_1_0)]
    /// struct TaskEntity {
    ///     id: String,
    ///     title: String,
    ///     description: Option<String>,
    /// }
    ///
    /// let entity = TaskEntity {
    ///     id: "task-1".to_string(),
    ///     title: "My Task".to_string(),
    ///     description: Some("Description".to_string()),
    /// };
    ///
    /// let migrator = Migrator::new();
    /// let json = migrator.save_entity(entity)?;
    /// // Automatically saved with latest version (1.1.0)
    /// ```
    pub fn save_entity<E: crate::LatestVersioned>(
        &self,
        entity: E,
    ) -> Result<String, MigrationError> {
        let latest = entity.to_latest();
        self.save(latest)
    }

    /// Saves a domain entity to a JSON string in flat format using its latest versioned format.
    ///
    /// This method automatically converts the domain entity to its latest version
    /// and saves it with the version field at the same level as data fields.
    ///
    /// # Arguments
    ///
    /// * `entity` - The domain entity to save (must implement `LatestVersioned`)
    ///
    /// # Returns
    ///
    /// A JSON string with the format: `{"version":"x.y.z","field1":"value1",...}`
    ///
    /// # Errors
    ///
    /// Returns `SerializationError` if the entity cannot be serialized to JSON.
    ///
    /// # Example
    ///
    /// ```ignore
    /// #[version_migrate(entity = "task", latest = TaskV1_1_0)]
    /// struct TaskEntity {
    ///     id: String,
    ///     title: String,
    ///     description: Option<String>,
    /// }
    ///
    /// let entity = TaskEntity {
    ///     id: "task-1".to_string(),
    ///     title: "My Task".to_string(),
    ///     description: Some("Description".to_string()),
    /// };
    ///
    /// let migrator = Migrator::new();
    /// let json = migrator.save_entity_flat(entity)?;
    /// // json: {"version":"1.1.0","id":"task-1","title":"My Task",...}
    /// ```
    pub fn save_entity_flat<E: crate::LatestVersioned>(
        &self,
        entity: E,
    ) -> Result<String, MigrationError> {
        let latest = entity.to_latest();
        self.save_flat(latest)
    }

    /// Saves multiple domain entities to a JSON array string using their latest versioned format.
    ///
    /// This method automatically converts each domain entity to its latest version
    /// and saves them as a JSON array.
    ///
    /// # Arguments
    ///
    /// * `entities` - Vector of domain entities to save
    ///
    /// # Returns
    ///
    /// A JSON array string where each element has the format: `{"version":"x.y.z","data":{...}}`
    ///
    /// # Errors
    ///
    /// Returns `SerializationError` if the entities cannot be serialized to JSON.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let entities = vec![
    ///     TaskEntity { id: "1".into(), title: "Task 1".into(), description: None },
    ///     TaskEntity { id: "2".into(), title: "Task 2".into(), description: None },
    /// ];
    ///
    /// let json = migrator.save_entity_vec(entities)?;
    /// ```
    pub fn save_entity_vec<E: crate::LatestVersioned>(
        &self,
        entities: Vec<E>,
    ) -> Result<String, MigrationError> {
        let versioned: Vec<E::Latest> = entities.into_iter().map(|e| e.to_latest()).collect();
        self.save_vec(versioned)
    }

    /// Saves multiple domain entities to a JSON array string in flat format using their latest versioned format.
    ///
    /// This method automatically converts each domain entity to its latest version
    /// and saves them with version fields at the same level as data fields.
    ///
    /// # Arguments
    ///
    /// * `entities` - Vector of domain entities to save
    ///
    /// # Returns
    ///
    /// A JSON array string where each element has the format: `{"version":"x.y.z","field1":"value1",...}`
    ///
    /// # Errors
    ///
    /// Returns `SerializationError` if the entities cannot be serialized to JSON.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let entities = vec![
    ///     TaskEntity { id: "1".into(), title: "Task 1".into(), description: None },
    ///     TaskEntity { id: "2".into(), title: "Task 2".into(), description: None },
    /// ];
    ///
    /// let json = migrator.save_entity_vec_flat(entities)?;
    /// ```
    pub fn save_entity_vec_flat<E: crate::LatestVersioned>(
        &self,
        entities: Vec<E>,
    ) -> Result<String, MigrationError> {
        let versioned: Vec<E::Latest> = entities.into_iter().map(|e| e.to_latest()).collect();
        self.save_vec_flat(versioned)
    }

    /// Saves a domain entity to a JSON string using its latest versioned format, by entity name.
    ///
    /// This method works without requiring the `VersionMigrate` macro on the entity type.
    /// Instead, it uses the save function registered during `register()` via `into_with_save()`.
    ///
    /// # Arguments
    ///
    /// * `entity_name` - The entity name used when registering the migration path
    /// * `entity` - The domain entity to save (must be Serialize)
    ///
    /// # Returns
    ///
    /// A JSON string with the format: `{"version":"x.y.z","data":{...}}`
    ///
    /// # Errors
    ///
    /// Returns `EntityNotFound` if the entity is not registered with save support.
    /// Returns `SerializationError` if the entity cannot be serialized.
    ///
    /// # Example
    ///
    /// ```ignore
    /// impl FromDomain<TaskEntity> for TaskV1_1_0 {
    ///     fn from_domain(entity: TaskEntity) -> Self { ... }
    /// }
    ///
    /// let path = Migrator::define("task")
    ///     .from::<TaskV1_0_0>()
    ///     .step::<TaskV1_1_0>()
    ///     .into_with_save::<TaskEntity>();
    ///
    /// migrator.register(path)?;
    ///
    /// let entity = TaskEntity { ... };
    /// let json = migrator.save_domain("task", entity)?;
    /// // → {"version":"1.1.0","data":{"id":"1","title":"My Task",...}}
    /// ```
    pub fn save_domain<T: Serialize>(
        &self,
        entity_name: &str,
        entity: T,
    ) -> Result<String, MigrationError> {
        let saver = self.domain_savers.get(entity_name).ok_or_else(|| {
            MigrationError::EntityNotFound(format!(
                "Entity '{}' is not registered with domain save support. Use into_with_save() when defining the migration path.",
                entity_name
            ))
        })?;

        // Get version/data keys from registered path
        let path = self.paths.get(entity_name).ok_or_else(|| {
            MigrationError::EntityNotFound(format!("Entity '{}' is not registered", entity_name))
        })?;

        let domain_value = serde_json::to_value(entity).map_err(|e| {
            MigrationError::SerializationError(format!("Failed to serialize entity: {}", e))
        })?;

        (saver.save_fn)(domain_value, path.version_key(), path.data_key())
    }

    /// Saves a domain entity to a JSON string in flat format using its latest versioned format, by entity name.
    ///
    /// This method works without requiring the `VersionMigrate` macro on the entity type.
    /// The version field is placed at the same level as data fields.
    ///
    /// # Arguments
    ///
    /// * `entity_name` - The entity name used when registering the migration path
    /// * `entity` - The domain entity to save (must be Serialize)
    ///
    /// # Returns
    ///
    /// A JSON string with the format: `{"version":"x.y.z","field1":"value1",...}`
    ///
    /// # Errors
    ///
    /// Returns `EntityNotFound` if the entity is not registered with save support.
    /// Returns `SerializationError` if the entity cannot be serialized.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let json = migrator.save_domain_flat("task", entity)?;
    /// // → {"version":"1.1.0","id":"1","title":"My Task",...}
    /// ```
    pub fn save_domain_flat<T: Serialize>(
        &self,
        entity_name: &str,
        entity: T,
    ) -> Result<String, MigrationError> {
        let saver = self.domain_savers.get(entity_name).ok_or_else(|| {
            MigrationError::EntityNotFound(format!(
                "Entity '{}' is not registered with domain save support. Use into_with_save() when defining the migration path.",
                entity_name
            ))
        })?;

        // Get version key from registered path
        let path = self.paths.get(entity_name).ok_or_else(|| {
            MigrationError::EntityNotFound(format!("Entity '{}' is not registered", entity_name))
        })?;

        let domain_value = serde_json::to_value(entity).map_err(|e| {
            MigrationError::SerializationError(format!("Failed to serialize entity: {}", e))
        })?;

        (saver.save_flat_fn)(domain_value, path.version_key())
    }
}

impl Default for Migrator {
    fn default() -> Self {
        Self::new()
    }
}

/// Builder for configuring a `Migrator` with default settings.
pub struct MigratorBuilder {
    default_version_key: Option<String>,
    default_data_key: Option<String>,
    unregistered_version_policy: UnregisteredVersionPolicy,
}

impl MigratorBuilder {
    pub(crate) fn new() -> Self {
        Self {
            default_version_key: None,
            default_data_key: None,
            unregistered_version_policy: UnregisteredVersionPolicy::default(),
        }
    }

    /// Sets the default version key for all entities.
    ///
    /// This key will be used unless overridden by:
    /// - The entity's `MigrationPath` via `with_keys()`
    /// - The type's `Versioned` trait constants
    pub fn default_version_key(mut self, key: impl Into<String>) -> Self {
        self.default_version_key = Some(key.into());
        self
    }

    /// Sets the default data key for all entities.
    ///
    /// This key will be used unless overridden by:
    /// - The entity's `MigrationPath` via `with_keys()`
    /// - The type's `Versioned` trait constants
    pub fn default_data_key(mut self, key: impl Into<String>) -> Self {
        self.default_data_key = Some(key.into());
        self
    }

    /// Sets how data with an unregistered version is treated.
    ///
    /// The default accepts such data and logs a warning (see [`UnregisteredVersionPolicy`]).
    /// Pass [`UnregisteredVersionPolicy::Reject`] to get the 0.23 behaviour now.
    pub fn unregistered_version_policy(mut self, policy: UnregisteredVersionPolicy) -> Self {
        self.unregistered_version_policy = policy;
        self
    }

    /// Builds the `Migrator` with the configured defaults.
    pub fn build(self) -> Migrator {
        Migrator {
            paths: HashMap::new(),
            default_version_key: self.default_version_key,
            default_data_key: self.default_data_key,
            domain_savers: HashMap::new(),
            unregistered_version_policy: self.unregistered_version_policy,
        }
    }
}

/// Marker type for builder state: start
pub struct Start;

/// Marker type for builder state: has a starting version
pub struct HasFrom<V> {
    draft: PathDraft,
    _version: PhantomData<V>,
}

/// Marker type for builder state: has intermediate steps
pub struct HasSteps<V> {
    draft: PathDraft,
    _version: PhantomData<V>,
}

/// Builder for defining migration paths.
pub struct MigrationPathBuilder<State> {
    entity: String,
    custom_version_key: Option<String>,
    custom_data_key: Option<String>,
    state: State,
}

impl MigrationPathBuilder<Start> {
    fn new(entity: String) -> Self {
        Self {
            entity,
            custom_version_key: None,
            custom_data_key: None,
            state: Start,
        }
    }

    /// Overrides the version and data keys for this migration path.
    ///
    /// This takes precedence over both the Migrator's defaults and the type's trait constants.
    ///
    /// # Example
    ///
    /// ```ignore
    /// Migrator::define("task")
    ///     .with_keys("custom_version", "custom_data")
    ///     .from::<TaskV1>()
    ///     .into::<TaskDomain>();
    /// ```
    pub fn with_keys(
        mut self,
        version_key: impl Into<String>,
        data_key: impl Into<String>,
    ) -> Self {
        self.custom_version_key = Some(version_key.into());
        self.custom_data_key = Some(data_key.into());
        self
    }

    /// Sets the starting version for migrations.
    pub fn from<V: Versioned + DeserializeOwned>(self) -> MigrationPathBuilder<HasFrom<V>> {
        MigrationPathBuilder {
            entity: self.entity,
            custom_version_key: self.custom_version_key,
            custom_data_key: self.custom_data_key,
            state: HasFrom {
                draft: PathDraft::start(V::VERSION, V::VERSION_KEY, V::DATA_KEY),
                _version: PhantomData,
            },
        }
    }
}

impl<V> MigrationPathBuilder<HasFrom<V>>
where
    V: Versioned + DeserializeOwned,
{
    /// Adds a migration step to the next version.
    pub fn step<Next>(self) -> MigrationPathBuilder<HasSteps<Next>>
    where
        V: MigratesTo<Next>,
        Next: Versioned + DeserializeOwned + Serialize,
    {
        let migration_fn: MigrationFn = Box::new(move |value| {
            let from_value: V = serde_json::from_value(value).map_err(|e| {
                MigrationError::DeserializationError(format!(
                    "Failed to deserialize version {}: {}",
                    V::VERSION,
                    e
                ))
            })?;

            let to_value = from_value.migrate();

            // Return the raw migrated value without wrapping
            serde_json::to_value(&to_value).map_err(|e| MigrationError::MigrationStepFailed {
                from: V::VERSION.to_string(),
                to: Next::VERSION.to_string(),
                error: e.to_string(),
            })
        });

        MigrationPathBuilder {
            entity: self.entity,
            custom_version_key: self.custom_version_key,
            custom_data_key: self.custom_data_key,
            state: HasSteps {
                draft: self.state.draft.push_step(Next::VERSION, migration_fn),
                _version: PhantomData,
            },
        }
    }

    /// Finalizes the migration path with conversion to domain model.
    pub fn into<D: DeserializeOwned + Serialize>(self) -> MigrationPath<D>
    where
        V: IntoDomain<D>,
    {
        let finalize: Box<
            dyn Fn(serde_json::Value) -> Result<serde_json::Value, MigrationError> + Send + Sync,
        > = Box::new(move |value| {
            let versioned: V = serde_json::from_value(value).map_err(|e| {
                MigrationError::DeserializationError(format!(
                    "Failed to deserialize final version: {}",
                    e
                ))
            })?;

            let domain = versioned.into_domain();

            serde_json::to_value(domain).map_err(|e| MigrationError::MigrationStepFailed {
                from: V::VERSION.to_string(),
                to: "domain".to_string(),
                error: e.to_string(),
            })
        });

        MigrationPath {
            entity: self.entity,
            inner: self.state.draft.finish(finalize),
            custom_version_key: self.custom_version_key,
            custom_data_key: self.custom_data_key,
            save_fn: None,
            save_flat_fn: None,
            _phantom: PhantomData,
        }
    }

    /// Finalizes the migration path with conversion to domain model and enables domain entity saving.
    ///
    /// This variant registers save functions that allow saving domain entities directly by entity name,
    /// without needing the `VersionMigrate` macro on the entity type.
    ///
    /// # Requirements
    ///
    /// The latest versioned type (V) must implement `FromDomain<D>` to convert domain entities
    /// back to the versioned format for saving.
    ///
    /// # Example
    ///
    /// ```ignore
    /// impl FromDomain<TaskEntity> for TaskV1_1_0 {
    ///     fn from_domain(entity: TaskEntity) -> Self {
    ///         TaskV1_1_0 {
    ///             id: entity.id,
    ///             title: entity.title,
    ///             description: entity.description,
    ///         }
    ///     }
    /// }
    ///
    /// let path = Migrator::define("task")
    ///     .from::<TaskV1_0_0>()
    ///     .step::<TaskV1_1_0>()
    ///     .into_with_save::<TaskEntity>();
    ///
    /// migrator.register(path)?;
    ///
    /// // Now you can save by entity name
    /// let entity = TaskEntity { ... };
    /// let json = migrator.save_domain("task", entity)?;
    /// ```
    pub fn into_with_save<D: DeserializeOwned + Serialize>(self) -> MigrationPath<D>
    where
        V: IntoDomain<D> + crate::FromDomain<D>,
    {
        let finalize: Box<
            dyn Fn(serde_json::Value) -> Result<serde_json::Value, MigrationError> + Send + Sync,
        > = Box::new(move |value| {
            let versioned: V = serde_json::from_value(value).map_err(|e| {
                MigrationError::DeserializationError(format!(
                    "Failed to deserialize final version: {}",
                    e
                ))
            })?;

            let domain = versioned.into_domain();

            serde_json::to_value(domain).map_err(|e| MigrationError::MigrationStepFailed {
                from: V::VERSION.to_string(),
                to: "domain".to_string(),
                error: e.to_string(),
            })
        });

        // Create save function for domain entities
        let version = V::VERSION;

        let save_fn: DomainSaveFn = Box::new(move |domain_value, vkey, dkey| {
            let domain: D = serde_json::from_value(domain_value).map_err(|e| {
                MigrationError::DeserializationError(format!("Failed to deserialize domain: {}", e))
            })?;

            let latest = V::from_domain(domain);
            let data_value = serde_json::to_value(&latest).map_err(|e| {
                MigrationError::SerializationError(format!("Failed to serialize latest: {}", e))
            })?;

            let mut map = serde_json::Map::new();
            map.insert(
                vkey.to_string(),
                serde_json::Value::String(version.to_string()),
            );
            map.insert(dkey.to_string(), data_value);

            serde_json::to_string(&map).map_err(|e| {
                MigrationError::SerializationError(format!("Failed to serialize wrapper: {}", e))
            })
        });

        let save_flat_fn: DomainSaveFlatFn = Box::new(move |domain_value, vkey| {
            let domain: D = serde_json::from_value(domain_value).map_err(|e| {
                MigrationError::DeserializationError(format!("Failed to deserialize domain: {}", e))
            })?;

            let latest = V::from_domain(domain);
            let mut data_value = serde_json::to_value(&latest).map_err(|e| {
                MigrationError::SerializationError(format!("Failed to serialize latest: {}", e))
            })?;

            let obj = data_value.as_object_mut().ok_or_else(|| {
                MigrationError::SerializationError(
                    "Data must serialize to a JSON object for flat format".to_string(),
                )
            })?;

            obj.insert(
                vkey.to_string(),
                serde_json::Value::String(version.to_string()),
            );

            serde_json::to_string(&obj).map_err(|e| {
                MigrationError::SerializationError(format!(
                    "Failed to serialize flat format: {}",
                    e
                ))
            })
        });

        MigrationPath {
            entity: self.entity,
            inner: self.state.draft.finish(finalize),
            custom_version_key: self.custom_version_key,
            custom_data_key: self.custom_data_key,
            save_fn: Some(save_fn),
            save_flat_fn: Some(save_flat_fn),
            _phantom: PhantomData,
        }
    }
}

impl<V> MigrationPathBuilder<HasSteps<V>>
where
    V: Versioned + DeserializeOwned,
{
    /// Adds another migration step.
    pub fn step<Next>(self) -> MigrationPathBuilder<HasSteps<Next>>
    where
        V: MigratesTo<Next>,
        Next: Versioned + DeserializeOwned + Serialize,
    {
        let migration_fn: MigrationFn = Box::new(move |value| {
            let from_value: V = serde_json::from_value(value).map_err(|e| {
                MigrationError::DeserializationError(format!(
                    "Failed to deserialize version {}: {}",
                    V::VERSION,
                    e
                ))
            })?;

            let to_value = from_value.migrate();

            // Return the raw migrated value without wrapping
            serde_json::to_value(&to_value).map_err(|e| MigrationError::MigrationStepFailed {
                from: V::VERSION.to_string(),
                to: Next::VERSION.to_string(),
                error: e.to_string(),
            })
        });

        MigrationPathBuilder {
            entity: self.entity,
            custom_version_key: self.custom_version_key,
            custom_data_key: self.custom_data_key,
            state: HasSteps {
                draft: self.state.draft.push_step(Next::VERSION, migration_fn),
                _version: PhantomData,
            },
        }
    }

    /// Finalizes the migration path with conversion to domain model.
    pub fn into<D: DeserializeOwned + Serialize>(self) -> MigrationPath<D>
    where
        V: IntoDomain<D>,
    {
        let finalize: Box<
            dyn Fn(serde_json::Value) -> Result<serde_json::Value, MigrationError> + Send + Sync,
        > = Box::new(move |value| {
            let versioned: V = serde_json::from_value(value).map_err(|e| {
                MigrationError::DeserializationError(format!(
                    "Failed to deserialize final version: {}",
                    e
                ))
            })?;

            let domain = versioned.into_domain();

            serde_json::to_value(domain).map_err(|e| MigrationError::MigrationStepFailed {
                from: V::VERSION.to_string(),
                to: "domain".to_string(),
                error: e.to_string(),
            })
        });

        MigrationPath {
            entity: self.entity,
            inner: self.state.draft.finish(finalize),
            custom_version_key: self.custom_version_key,
            custom_data_key: self.custom_data_key,
            save_fn: None,
            save_flat_fn: None,
            _phantom: PhantomData,
        }
    }

    /// Finalizes the migration path with conversion to domain model and enables domain entity saving.
    ///
    /// See `MigrationPathBuilder<HasFrom<V>>::into_with_save` for details.
    pub fn into_with_save<D: DeserializeOwned + Serialize>(self) -> MigrationPath<D>
    where
        V: IntoDomain<D> + crate::FromDomain<D>,
    {
        let finalize: Box<
            dyn Fn(serde_json::Value) -> Result<serde_json::Value, MigrationError> + Send + Sync,
        > = Box::new(move |value| {
            let versioned: V = serde_json::from_value(value).map_err(|e| {
                MigrationError::DeserializationError(format!(
                    "Failed to deserialize final version: {}",
                    e
                ))
            })?;

            let domain = versioned.into_domain();

            serde_json::to_value(domain).map_err(|e| MigrationError::MigrationStepFailed {
                from: V::VERSION.to_string(),
                to: "domain".to_string(),
                error: e.to_string(),
            })
        });

        // Create save function for domain entities
        let version = V::VERSION;

        let save_fn: DomainSaveFn = Box::new(move |domain_value, vkey, dkey| {
            let domain: D = serde_json::from_value(domain_value).map_err(|e| {
                MigrationError::DeserializationError(format!("Failed to deserialize domain: {}", e))
            })?;

            let latest = V::from_domain(domain);
            let data_value = serde_json::to_value(&latest).map_err(|e| {
                MigrationError::SerializationError(format!("Failed to serialize latest: {}", e))
            })?;

            let mut map = serde_json::Map::new();
            map.insert(
                vkey.to_string(),
                serde_json::Value::String(version.to_string()),
            );
            map.insert(dkey.to_string(), data_value);

            serde_json::to_string(&map).map_err(|e| {
                MigrationError::SerializationError(format!("Failed to serialize wrapper: {}", e))
            })
        });

        let save_flat_fn: DomainSaveFlatFn = Box::new(move |domain_value, vkey| {
            let domain: D = serde_json::from_value(domain_value).map_err(|e| {
                MigrationError::DeserializationError(format!("Failed to deserialize domain: {}", e))
            })?;

            let latest = V::from_domain(domain);
            let mut data_value = serde_json::to_value(&latest).map_err(|e| {
                MigrationError::SerializationError(format!("Failed to serialize latest: {}", e))
            })?;

            let obj = data_value.as_object_mut().ok_or_else(|| {
                MigrationError::SerializationError(
                    "Data must serialize to a JSON object for flat format".to_string(),
                )
            })?;

            obj.insert(
                vkey.to_string(),
                serde_json::Value::String(version.to_string()),
            );

            serde_json::to_string(&obj).map_err(|e| {
                MigrationError::SerializationError(format!(
                    "Failed to serialize flat format: {}",
                    e
                ))
            })
        });

        MigrationPath {
            entity: self.entity,
            inner: self.state.draft.finish(finalize),
            custom_version_key: self.custom_version_key,
            custom_data_key: self.custom_data_key,
            save_fn: Some(save_fn),
            save_flat_fn: Some(save_flat_fn),
            _phantom: PhantomData,
        }
    }
}

/// A complete migration path from versioned DTOs to a domain model.
pub struct MigrationPath<D> {
    entity: String,
    inner: PathParts,
    /// Custom version key override (takes precedence over Migrator defaults)
    custom_version_key: Option<String>,
    /// Custom data key override (takes precedence over Migrator defaults)
    custom_data_key: Option<String>,
    /// Function to save domain entities (if FromDomain is implemented)
    save_fn: Option<DomainSaveFn>,
    /// Function to save domain entities in flat format (if FromDomain is implemented)
    save_flat_fn: Option<DomainSaveFlatFn>,
    _phantom: PhantomData<D>,
}

/// A wrapper around JSON data that provides convenient query and update methods
/// for partial updates with automatic migration.
///
/// `ConfigMigrator` holds a JSON object and allows you to query specific keys,
/// automatically migrating versioned data to domain entities, and update them
/// with the latest version.
///
/// # Example
///
/// ```ignore
/// // config.json:
/// // {
/// //   "app_name": "MyApp",
/// //   "tasks": [
/// //     {"version": "1.0.0", "id": "1", "title": "Task 1"},
/// //     {"version": "2.0.0", "id": "2", "title": "Task 2", "description": "New"}
/// //   ]
/// // }
///
/// let config_json = fs::read_to_string("config.json")?;
/// let mut config = ConfigMigrator::from(&config_json, migrator)?;
///
/// // Query tasks (automatically migrates all versions to TaskEntity)
/// let mut tasks: Vec<TaskEntity> = config.query("tasks")?;
///
/// // Update tasks
/// tasks[0].title = "Updated Task".to_string();
///
/// // Save back with latest version
/// config.update("tasks", tasks)?;
///
/// // Write to file
/// fs::write("config.json", config.to_string()?)?;
/// ```
pub struct ConfigMigrator {
    root: serde_json::Value,
    migrator: Migrator,
}

impl ConfigMigrator {
    /// Creates a new `ConfigMigrator` from a JSON string and a `Migrator`.
    ///
    /// # Errors
    ///
    /// Returns `MigrationError::DeserializationError` if the JSON is invalid.
    pub fn from(json: &str, migrator: Migrator) -> Result<Self, MigrationError> {
        let root = serde_json::from_str(json)
            .map_err(|e| MigrationError::DeserializationError(e.to_string()))?;
        Ok(Self { root, migrator })
    }

    /// Queries a specific key from the JSON object and returns the data as domain entities.
    ///
    /// This method automatically migrates all versioned data to the latest version
    /// and converts them to domain entities.
    ///
    /// # Type Parameters
    ///
    /// - `T`: Must implement `Queryable` to provide the entity name, and `Deserialize` for deserialization.
    ///
    /// # Errors
    ///
    /// - Returns `MigrationError::DeserializationError` if the key doesn't contain a valid array.
    /// - Returns migration errors if the data cannot be migrated.
    ///
    /// # Unregistered versions
    ///
    /// Each element is loaded as by `Migrator::load_flat_from`: a version string that is not
    /// one of the registered versions (one newer than the latest registered version included)
    /// is, by default, read with the latest registered type and logged as a warning. With
    /// [`UnregisteredVersionPolicy::Reject`] on the `Migrator`, and always from 0.23, the query
    /// returns `MigrationError::MigrationPathNotDefined`.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let tasks: Vec<TaskEntity> = config.query("tasks")?;
    /// ```
    pub fn query<T>(&self, key: &str) -> Result<Vec<T>, MigrationError>
    where
        T: crate::Queryable + for<'de> serde::Deserialize<'de>,
    {
        let value = &self.root[key];
        if value.is_null() {
            return Ok(Vec::new());
        }

        if !value.is_array() {
            return Err(MigrationError::DeserializationError(format!(
                "Key '{}' does not contain an array",
                key
            )));
        }

        match value.as_array() {
            Some(array) => self
                .migrator
                .load_vec_flat_from(T::ENTITY_NAME, array.to_vec()),
            None => Err(MigrationError::DeserializationError(format!(
                "Key '{}' is not an array",
                key
            ))),
        }
    }

    /// Updates a specific key in the JSON object with new domain entities.
    ///
    /// This method serializes the entities with the latest version (automatically
    /// determined from the `Queryable` trait) and updates the JSON object in place.
    ///
    /// # Type Parameters
    ///
    /// - `T`: Must implement `Serialize` and `Queryable`.
    ///
    /// # Errors
    ///
    /// - Returns `MigrationError::EntityNotFound` if the entity is not registered.
    /// - Returns serialization errors if the data cannot be serialized.
    ///
    /// # Example
    ///
    /// ```ignore
    /// // Version is automatically determined from the entity's migration path
    /// config.update("tasks", updated_tasks)?;
    /// ```
    pub fn update<T>(&mut self, key: &str, data: Vec<T>) -> Result<(), MigrationError>
    where
        T: serde::Serialize + crate::Queryable,
    {
        let entity_name = T::ENTITY_NAME;
        let latest_version = self
            .migrator
            .get_latest_version(entity_name)
            .ok_or_else(|| MigrationError::EntityNotFound(entity_name.to_string()))?;

        // Serialize each item with version field
        let items: Vec<serde_json::Value> = data
            .into_iter()
            .map(|item| {
                let mut obj = serde_json::to_value(&item)
                    .map_err(|e| MigrationError::SerializationError(e.to_string()))?;

                if let Some(obj_map) = obj.as_object_mut() {
                    obj_map.insert(
                        "version".to_string(),
                        serde_json::Value::String(latest_version.to_string()),
                    );
                }

                Ok(obj)
            })
            .collect::<Result<Vec<_>, MigrationError>>()?;

        self.root[key] = serde_json::Value::Array(items);
        Ok(())
    }

    /// Converts the entire JSON object back to a pretty-printed string.
    ///
    /// # Errors
    ///
    /// Returns `MigrationError::SerializationError` if serialization fails.
    pub fn to_string(&self) -> Result<String, MigrationError> {
        serde_json::to_string_pretty(&self.root)
            .map_err(|e| MigrationError::SerializationError(e.to_string()))
    }

    /// Converts the entire JSON object to a compact string.
    ///
    /// # Errors
    ///
    /// Returns `MigrationError::SerializationError` if serialization fails.
    pub fn to_string_compact(&self) -> Result<String, MigrationError> {
        serde_json::to_string(&self.root)
            .map_err(|e| MigrationError::SerializationError(e.to_string()))
    }

    /// Returns a reference to the underlying JSON value.
    pub fn as_value(&self) -> &serde_json::Value {
        &self.root
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{IntoDomain, MigratesTo, Versioned, VersionedWrapper};
    use serde::{Deserialize, Serialize};

    // Test data structures
    #[derive(Serialize, Deserialize, Debug, PartialEq)]
    struct V1 {
        value: String,
    }

    impl Versioned for V1 {
        const VERSION: &'static str = "1.0.0";
    }

    #[derive(Serialize, Deserialize, Debug, PartialEq)]
    struct V2 {
        value: String,
        count: u32,
    }

    impl Versioned for V2 {
        const VERSION: &'static str = "2.0.0";
    }

    #[derive(Serialize, Deserialize, Debug, PartialEq)]
    struct V3 {
        value: String,
        count: u32,
        enabled: bool,
    }

    impl Versioned for V3 {
        const VERSION: &'static str = "3.0.0";
    }

    #[derive(Serialize, Deserialize, Debug, PartialEq)]
    struct Domain {
        value: String,
        count: u32,
        enabled: bool,
    }

    impl MigratesTo<V2> for V1 {
        fn migrate(self) -> V2 {
            V2 {
                value: self.value,
                count: 0,
            }
        }
    }

    impl MigratesTo<V3> for V2 {
        fn migrate(self) -> V3 {
            V3 {
                value: self.value,
                count: self.count,
                enabled: true,
            }
        }
    }

    impl IntoDomain<Domain> for V3 {
        fn into_domain(self) -> Domain {
            Domain {
                value: self.value,
                count: self.count,
                enabled: self.enabled,
            }
        }
    }

    #[test]
    fn test_migrator_new() {
        let migrator = Migrator::new();
        assert_eq!(migrator.paths.len(), 0);
    }

    #[test]
    fn test_migrator_default() {
        let migrator = Migrator::default();
        assert_eq!(migrator.paths.len(), 0);
    }

    #[test]
    fn test_single_step_migration() {
        let path = Migrator::define("test")
            .from::<V2>()
            .step::<V3>()
            .into::<Domain>();

        let mut migrator = Migrator::new();
        migrator.register(path).unwrap();

        let v2 = V2 {
            value: "test".to_string(),
            count: 42,
        };
        let wrapper = VersionedWrapper::from_versioned(v2);
        let json = serde_json::to_string(&wrapper).unwrap();

        let result: Domain = migrator.load("test", &json).unwrap();
        assert_eq!(result.value, "test");
        assert_eq!(result.count, 42);
        assert!(result.enabled);
    }

    #[test]
    fn test_multi_step_migration() {
        let path = Migrator::define("test")
            .from::<V1>()
            .step::<V2>()
            .step::<V3>()
            .into::<Domain>();

        let mut migrator = Migrator::new();
        migrator.register(path).unwrap();

        let v1 = V1 {
            value: "multi_step".to_string(),
        };
        let wrapper = VersionedWrapper::from_versioned(v1);
        let json = serde_json::to_string(&wrapper).unwrap();

        let result: Domain = migrator.load("test", &json).unwrap();
        assert_eq!(result.value, "multi_step");
        assert_eq!(result.count, 0);
        assert!(result.enabled);
    }

    #[test]
    fn test_no_migration_needed() {
        let path = Migrator::define("test").from::<V3>().into::<Domain>();

        let mut migrator = Migrator::new();
        migrator.register(path).unwrap();

        let v3 = V3 {
            value: "latest".to_string(),
            count: 100,
            enabled: false,
        };
        let wrapper = VersionedWrapper::from_versioned(v3);
        let json = serde_json::to_string(&wrapper).unwrap();

        let result: Domain = migrator.load("test", &json).unwrap();
        assert_eq!(result.value, "latest");
        assert_eq!(result.count, 100);
        assert!(!result.enabled);
    }

    #[test]
    fn test_entity_not_found() {
        let migrator = Migrator::new();

        let v1 = V1 {
            value: "test".to_string(),
        };
        let wrapper = VersionedWrapper::from_versioned(v1);
        let json = serde_json::to_string(&wrapper).unwrap();

        let result: Result<Domain, MigrationError> = migrator.load("unknown", &json);
        assert!(matches!(result, Err(MigrationError::EntityNotFound(_))));

        if let Err(MigrationError::EntityNotFound(entity)) = result {
            assert_eq!(entity, "unknown");
        }
    }

    #[test]
    fn test_invalid_json() {
        let path = Migrator::define("test").from::<V3>().into::<Domain>();

        let mut migrator = Migrator::new();
        migrator.register(path).unwrap();

        let invalid_json = "{ invalid json }";
        let result: Result<Domain, MigrationError> = migrator.load("test", invalid_json);

        assert!(matches!(
            result,
            Err(MigrationError::DeserializationError(_))
        ));
    }

    #[test]
    fn test_multiple_entities() {
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        struct OtherDomain {
            value: String,
        }

        impl IntoDomain<OtherDomain> for V1 {
            fn into_domain(self) -> OtherDomain {
                OtherDomain { value: self.value }
            }
        }

        let path1 = Migrator::define("entity1")
            .from::<V1>()
            .step::<V2>()
            .step::<V3>()
            .into::<Domain>();

        let path2 = Migrator::define("entity2")
            .from::<V1>()
            .into::<OtherDomain>();

        let mut migrator = Migrator::new();
        migrator.register(path1).unwrap();
        migrator.register(path2).unwrap();

        // Test entity1
        let v1 = V1 {
            value: "entity1".to_string(),
        };
        let wrapper = VersionedWrapper::from_versioned(v1);
        let json = serde_json::to_string(&wrapper).unwrap();
        let result: Domain = migrator.load("entity1", &json).unwrap();
        assert_eq!(result.value, "entity1");

        // Test entity2
        let v1 = V1 {
            value: "entity2".to_string(),
        };
        let wrapper = VersionedWrapper::from_versioned(v1);
        let json = serde_json::to_string(&wrapper).unwrap();
        let result: OtherDomain = migrator.load("entity2", &json).unwrap();
        assert_eq!(result.value, "entity2");
    }

    #[test]
    fn test_save() {
        let migrator = Migrator::new();

        let v1 = V1 {
            value: "test_save".to_string(),
        };

        let json = migrator.save(v1).unwrap();

        // Verify JSON contains version and data
        assert!(json.contains("\"version\""));
        assert!(json.contains("\"1.0.0\""));
        assert!(json.contains("\"data\""));
        assert!(json.contains("\"test_save\""));

        // Verify it can be parsed back
        let parsed: VersionedWrapper<serde_json::Value> = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.version, "1.0.0");
    }

    #[test]
    fn test_save_and_load_roundtrip() {
        let path = Migrator::define("test")
            .from::<V1>()
            .step::<V2>()
            .step::<V3>()
            .into::<Domain>();

        let mut migrator = Migrator::new();
        migrator.register(path).unwrap();

        // Save V1 data
        let v1 = V1 {
            value: "roundtrip".to_string(),
        };
        let json = migrator.save(v1).unwrap();

        // Load and migrate to Domain
        let domain: Domain = migrator.load("test", &json).unwrap();

        assert_eq!(domain.value, "roundtrip");
        assert_eq!(domain.count, 0); // Default from V1->V2 migration
        assert!(domain.enabled); // Default from V2->V3 migration
    }

    #[test]
    fn test_save_latest_version() {
        let migrator = Migrator::new();

        let v3 = V3 {
            value: "latest".to_string(),
            count: 42,
            enabled: false,
        };

        let json = migrator.save(v3).unwrap();

        // Verify the JSON structure
        assert!(json.contains("\"version\":\"3.0.0\""));
        assert!(json.contains("\"value\":\"latest\""));
        assert!(json.contains("\"count\":42"));
        assert!(json.contains("\"enabled\":false"));
    }

    #[test]
    fn test_save_pretty() {
        let migrator = Migrator::new();

        let v2 = V2 {
            value: "pretty".to_string(),
            count: 10,
        };

        let json = migrator.save(v2).unwrap();

        // Should be compact JSON (not pretty-printed)
        assert!(!json.contains('\n'));
        assert!(json.contains("\"version\":\"2.0.0\""));
    }

    // Tests for Vec operations
    #[test]
    fn test_save_vec_and_load_vec() {
        let migrator = Migrator::new();

        // Save multiple V1 items
        let items = vec![
            V1 {
                value: "item1".to_string(),
            },
            V1 {
                value: "item2".to_string(),
            },
            V1 {
                value: "item3".to_string(),
            },
        ];

        let json = migrator.save_vec(items).unwrap();

        // Verify JSON array format
        assert!(json.starts_with('['));
        assert!(json.ends_with(']'));
        assert!(json.contains("\"version\":\"1.0.0\""));
        assert!(json.contains("item1"));
        assert!(json.contains("item2"));
        assert!(json.contains("item3"));

        // Setup migration path
        let path = Migrator::define("test")
            .from::<V1>()
            .step::<V2>()
            .step::<V3>()
            .into::<Domain>();

        let mut migrator = Migrator::new();
        migrator.register(path).unwrap();

        // Load and migrate the array
        let domains: Vec<Domain> = migrator.load_vec("test", &json).unwrap();

        assert_eq!(domains.len(), 3);
        assert_eq!(domains[0].value, "item1");
        assert_eq!(domains[1].value, "item2");
        assert_eq!(domains[2].value, "item3");

        // All should have default values from migration
        for domain in &domains {
            assert_eq!(domain.count, 0);
            assert!(domain.enabled);
        }
    }

    #[test]
    fn test_load_vec_empty_array() {
        let path = Migrator::define("test")
            .from::<V1>()
            .step::<V2>()
            .step::<V3>()
            .into::<Domain>();

        let mut migrator = Migrator::new();
        migrator.register(path).unwrap();

        let json = "[]";
        let domains: Vec<Domain> = migrator.load_vec("test", json).unwrap();

        assert_eq!(domains.len(), 0);
    }

    #[test]
    fn test_load_vec_mixed_versions() {
        // Setup migration path
        let path = Migrator::define("test")
            .from::<V1>()
            .step::<V2>()
            .step::<V3>()
            .into::<Domain>();

        let mut migrator = Migrator::new();
        migrator.register(path).unwrap();

        // JSON with mixed versions
        let json = r#"[
            {"version":"1.0.0","data":{"value":"v1-item"}},
            {"version":"2.0.0","data":{"value":"v2-item","count":42}},
            {"version":"3.0.0","data":{"value":"v3-item","count":99,"enabled":false}}
        ]"#;

        let domains: Vec<Domain> = migrator.load_vec("test", json).unwrap();

        assert_eq!(domains.len(), 3);

        // V1 item migrated to domain
        assert_eq!(domains[0].value, "v1-item");
        assert_eq!(domains[0].count, 0);
        assert!(domains[0].enabled);

        // V2 item migrated to domain
        assert_eq!(domains[1].value, "v2-item");
        assert_eq!(domains[1].count, 42);
        assert!(domains[1].enabled);

        // V3 item converted to domain
        assert_eq!(domains[2].value, "v3-item");
        assert_eq!(domains[2].count, 99);
        assert!(!domains[2].enabled);
    }

    #[test]
    fn test_load_vec_from_json_values() {
        let path = Migrator::define("test")
            .from::<V1>()
            .step::<V2>()
            .step::<V3>()
            .into::<Domain>();

        let mut migrator = Migrator::new();
        migrator.register(path).unwrap();

        // Create Vec<serde_json::Value> directly
        let values: Vec<serde_json::Value> = vec![
            serde_json::json!({"version":"1.0.0","data":{"value":"direct1"}}),
            serde_json::json!({"version":"1.0.0","data":{"value":"direct2"}}),
        ];

        let domains: Vec<Domain> = migrator.load_vec_from("test", values).unwrap();

        assert_eq!(domains.len(), 2);
        assert_eq!(domains[0].value, "direct1");
        assert_eq!(domains[1].value, "direct2");
    }

    #[test]
    fn test_save_vec_empty() {
        let migrator = Migrator::new();
        let empty: Vec<V1> = vec![];

        let json = migrator.save_vec(empty).unwrap();

        assert_eq!(json, "[]");
    }

    #[test]
    fn test_load_vec_invalid_json() {
        let path = Migrator::define("test")
            .from::<V1>()
            .step::<V2>()
            .step::<V3>()
            .into::<Domain>();

        let mut migrator = Migrator::new();
        migrator.register(path).unwrap();

        let invalid_json = "{ not an array }";
        let result: Result<Vec<Domain>, MigrationError> = migrator.load_vec("test", invalid_json);

        assert!(matches!(
            result,
            Err(MigrationError::DeserializationError(_))
        ));
    }

    #[test]
    fn test_load_vec_entity_not_found() {
        let migrator = Migrator::new();

        let json = r#"[{"version":"1.0.0","data":{"value":"test"}}]"#;
        let result: Result<Vec<Domain>, MigrationError> = migrator.load_vec("unknown", json);

        assert!(matches!(result, Err(MigrationError::EntityNotFound(_))));
    }

    #[test]
    fn test_save_vec_latest_version() {
        let migrator = Migrator::new();

        let items = vec![
            V3 {
                value: "latest1".to_string(),
                count: 10,
                enabled: true,
            },
            V3 {
                value: "latest2".to_string(),
                count: 20,
                enabled: false,
            },
        ];

        let json = migrator.save_vec(items).unwrap();

        // Verify structure
        assert!(json.contains("\"version\":\"3.0.0\""));
        assert!(json.contains("latest1"));
        assert!(json.contains("latest2"));
        assert!(json.contains("\"count\":10"));
        assert!(json.contains("\"count\":20"));
    }

    #[test]
    fn test_load_with_fallback_versioned_data() {
        let path = Migrator::define("test")
            .from::<V1>()
            .step::<V2>()
            .step::<V3>()
            .into::<Domain>();

        let mut migrator = Migrator::new();
        migrator.register(path).unwrap();

        // Test with properly versioned data
        let versioned_json = r#"{"version":"1.0.0","data":{"value":"versioned_test"}}"#;
        let result: Domain = migrator.load_with_fallback("test", versioned_json).unwrap();

        assert_eq!(result.value, "versioned_test");
        assert_eq!(result.count, 0); // Default from V1->V2 migration
        assert!(result.enabled); // Default from V2->V3 migration
    }

    #[test]
    fn test_load_with_fallback_legacy_data() {
        let path = Migrator::define("test")
            .from::<V1>()
            .step::<V2>()
            .step::<V3>()
            .into::<Domain>();

        let mut migrator = Migrator::new();
        migrator.register(path).unwrap();

        // Test with legacy data (no version field) - should treat as V1
        let legacy_json = r#"{"value":"legacy_test"}"#;
        let result: Domain = migrator.load_with_fallback("test", legacy_json).unwrap();

        assert_eq!(result.value, "legacy_test");
        assert_eq!(result.count, 0); // Default from V1->V2 migration
        assert!(result.enabled); // Default from V2->V3 migration
    }

    #[test]
    fn test_load_with_fallback_mixed_formats() {
        let path = Migrator::define("test")
            .from::<V2>()
            .step::<V3>()
            .into::<Domain>();

        let mut migrator = Migrator::new();
        migrator.register(path).unwrap();

        // Test with legacy data that matches V2 format
        let legacy_v2_json = r#"{"value":"legacy_v2","count":42}"#;
        let result: Domain = migrator.load_with_fallback("test", legacy_v2_json).unwrap();

        assert_eq!(result.value, "legacy_v2");
        assert_eq!(result.count, 42);
        assert!(result.enabled); // Default from V2->V3 migration

        // Test with versioned data
        let versioned_json = r#"{"version":"2.0.0","data":{"value":"versioned_v2","count":99}}"#;
        let result2: Domain = migrator.load_with_fallback("test", versioned_json).unwrap();

        assert_eq!(result2.value, "versioned_v2");
        assert_eq!(result2.count, 99);
        assert!(result2.enabled);
    }

    #[test]
    fn test_load_from_with_fallback_toml_value() {
        let path = Migrator::define("test")
            .from::<V1>()
            .step::<V2>()
            .step::<V3>()
            .into::<Domain>();

        let mut migrator = Migrator::new();
        migrator.register(path).unwrap();

        // Simulate loading from TOML or other format
        let data = serde_json::json!({"value": "from_toml"});
        let result: Domain = migrator.load_from_with_fallback("test", data).unwrap();

        assert_eq!(result.value, "from_toml");
        assert_eq!(result.count, 0);
        assert!(result.enabled);
    }

    #[test]
    fn test_load_with_fallback_no_migration_path() {
        let migrator = Migrator::new();

        let legacy_json = r#"{"value":"test"}"#;
        let result: Result<Domain, MigrationError> =
            migrator.load_with_fallback("unknown", legacy_json);

        assert!(matches!(result, Err(MigrationError::EntityNotFound(_))));
    }

    #[test]
    fn test_load_with_fallback_empty_migration_path() {
        // Register entity with no migration steps (direct conversion)
        let path = Migrator::define("test").from::<V3>().into::<Domain>();

        let mut migrator = Migrator::new();
        migrator.register(path).unwrap();

        // Legacy data should still work with direct conversion
        let legacy_json = r#"{"value":"direct","count":10,"enabled":false}"#;
        let result: Domain = migrator.load_with_fallback("test", legacy_json).unwrap();

        assert_eq!(result.value, "direct");
        assert_eq!(result.count, 10);
        assert!(!result.enabled);
    }

    #[test]
    fn test_load_with_fallback_invalid_json() {
        let path = Migrator::define("test")
            .from::<V1>()
            .step::<V2>()
            .step::<V3>()
            .into::<Domain>();

        let mut migrator = Migrator::new();
        migrator.register(path).unwrap();

        let invalid_json = "{ invalid json }";
        let result: Result<Domain, MigrationError> =
            migrator.load_with_fallback("test", invalid_json);

        assert!(matches!(
            result,
            Err(MigrationError::DeserializationError(_))
        ));
    }

    #[test]
    fn test_load_with_fallback_non_object_data() {
        let path = Migrator::define("test")
            .from::<V1>()
            .step::<V2>()
            .step::<V3>()
            .into::<Domain>();

        let mut migrator = Migrator::new();
        migrator.register(path).unwrap();

        // Array instead of object
        let array_json = r#"["not", "an", "object"]"#;
        let result: Result<Domain, MigrationError> =
            migrator.load_with_fallback("test", array_json);

        assert!(matches!(
            result,
            Err(MigrationError::DeserializationError(_))
        ));
    }

    #[test]
    fn test_invalid_semver_version() {
        // Test with invalid semver format in a migration chain
        // Note: Validation only runs when there are 2+ versions to compare
        #[derive(Serialize, Deserialize, Debug)]
        struct BadV1 {
            value: String,
        }

        impl Versioned for BadV1 {
            const VERSION: &'static str = "not-a-semver";
        }

        impl MigratesTo<V2> for BadV1 {
            fn migrate(self) -> V2 {
                V2 {
                    value: self.value,
                    count: 0,
                }
            }
        }

        // Two versions triggers version ordering check
        let path = Migrator::define("bad")
            .from::<BadV1>()
            .step::<V2>()
            .step::<V3>()
            .into::<Domain>();

        let mut migrator = Migrator::new();
        let result = migrator.register(path);

        // Should fail due to invalid semver in version ordering check
        assert!(matches!(
            result,
            Err(MigrationError::DeserializationError(_))
        ));
    }

    #[test]
    fn test_load_from_with_toml_value() {
        let path = Migrator::define("test")
            .from::<V1>()
            .step::<V2>()
            .step::<V3>()
            .into::<Domain>();

        let mut migrator = Migrator::new();
        migrator.register(path).unwrap();

        // Create a toml::Value directly
        let toml_str = r#"
            version = "1.0.0"
            [data]
            value = "from_toml"
        "#;
        let toml_value: toml::Value = toml::from_str(toml_str).unwrap();

        let result: Domain = migrator.load_from("test", toml_value).unwrap();
        assert_eq!(result.value, "from_toml");
        assert_eq!(result.count, 0);
        assert!(result.enabled);
    }

    #[test]
    fn test_load_from_missing_version_field() {
        let path = Migrator::define("test").from::<V3>().into::<Domain>();

        let mut migrator = Migrator::new();
        migrator.register(path).unwrap();

        // JSON object without version field
        let json_value: serde_json::Value = serde_json::json!({
            "data": {"value": "test", "count": 1, "enabled": true}
        });

        let result: Result<Domain, MigrationError> = migrator.load_from("test", json_value);
        assert!(matches!(
            result,
            Err(MigrationError::DeserializationError(_))
        ));
    }

    #[test]
    fn test_load_from_missing_data_field() {
        let path = Migrator::define("test").from::<V3>().into::<Domain>();

        let mut migrator = Migrator::new();
        migrator.register(path).unwrap();

        // JSON object without data field
        let json_value: serde_json::Value = serde_json::json!({
            "version": "3.0.0"
        });

        let result: Result<Domain, MigrationError> = migrator.load_from("test", json_value);
        assert!(matches!(
            result,
            Err(MigrationError::DeserializationError(_))
        ));
    }

    #[test]
    fn test_load_from_non_object() {
        let path = Migrator::define("test").from::<V3>().into::<Domain>();

        let mut migrator = Migrator::new();
        migrator.register(path).unwrap();

        // Not an object
        let json_value: serde_json::Value = serde_json::json!("just a string");

        let result: Result<Domain, MigrationError> = migrator.load_from("test", json_value);
        assert!(matches!(
            result,
            Err(MigrationError::DeserializationError(_))
        ));
    }

    #[test]
    fn test_load_from_invalid_domain_conversion() {
        #[derive(Serialize, Deserialize, Debug)]
        struct StrictDomain {
            required_field: String,
        }

        impl IntoDomain<StrictDomain> for V3 {
            fn into_domain(self) -> StrictDomain {
                StrictDomain {
                    required_field: self.value,
                }
            }
        }

        let path = Migrator::define("strict")
            .from::<V3>()
            .into::<StrictDomain>();

        let mut migrator = Migrator::new();
        migrator.register(path).unwrap();

        // V3 data that will fail to convert to StrictDomain due to field name mismatch
        // The finalize function creates StrictDomain but serde expects different field
        let json = r#"{"version":"3.0.0","data":{"value":"test","count":1,"enabled":true}}"#;

        // This should work because IntoDomain converts correctly
        let result: Result<StrictDomain, MigrationError> = migrator.load("strict", json);
        assert!(result.is_ok());
        assert_eq!(result.unwrap().required_field, "test");
    }

    #[test]
    fn test_save_flat_and_load_flat() {
        let path = Migrator::define("test").from::<V3>().into::<Domain>();

        let mut migrator = Migrator::new();
        migrator.register(path).unwrap();

        let v3 = V3 {
            value: "flat_test".to_string(),
            count: 99,
            enabled: true,
        };

        let json = migrator.save_flat(v3).unwrap();

        // Verify flat format (version at same level as data)
        assert!(json.contains("\"version\":\"3.0.0\""));
        assert!(json.contains("\"value\":\"flat_test\""));
        assert!(!json.contains("\"data\":"));

        // Load back
        let result: Domain = migrator.load_flat("test", &json).unwrap();
        assert_eq!(result.value, "flat_test");
        assert_eq!(result.count, 99);
        assert!(result.enabled);
    }

    #[test]
    fn test_load_from_with_fallback_version_not_string() {
        let path = Migrator::define("test")
            .from::<V1>()
            .step::<V2>()
            .step::<V3>()
            .into::<Domain>();

        let mut migrator = Migrator::new();
        migrator.register(path).unwrap();

        // Version field is a number, not a string - should fallback to V1
        let json_value: serde_json::Value = serde_json::json!({
            "version": 100,
            "value": "fallback_test"
        });

        let result: Domain = migrator
            .load_from_with_fallback("test", json_value)
            .unwrap();
        assert_eq!(result.value, "fallback_test");
        assert_eq!(result.count, 0); // Default from V1->V2 migration
        assert!(result.enabled); // Default from V2->V3 migration
    }

    #[test]
    fn test_load_from_with_fallback_missing_data_field() {
        let path = Migrator::define("test")
            .from::<V1>()
            .step::<V2>()
            .step::<V3>()
            .into::<Domain>();

        let mut migrator = Migrator::new();
        migrator.register(path).unwrap();

        // Has version string but missing data field
        let json_value: serde_json::Value = serde_json::json!({
            "version": "1.0.0"
        });

        let result: Result<Domain, MigrationError> =
            migrator.load_from_with_fallback("test", json_value);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            matches!(err, MigrationError::DeserializationError(ref msg) if msg.contains("data")),
            "Expected DeserializationError about missing data field, got: {:?}",
            err
        );
    }

    #[test]
    fn test_register_second_version_invalid_semver() {
        // BadV2 has invalid semver format
        #[derive(Serialize, Deserialize, Debug)]
        struct BadV2 {
            value: String,
            count: u32,
        }

        impl Versioned for BadV2 {
            const VERSION: &'static str = "not-a-version"; // Invalid semver
        }

        impl MigratesTo<BadV2> for V1 {
            fn migrate(self) -> BadV2 {
                BadV2 {
                    value: self.value,
                    count: 0,
                }
            }
        }

        impl IntoDomain<Domain> for BadV2 {
            fn into_domain(self) -> Domain {
                Domain {
                    value: self.value,
                    count: self.count,
                    enabled: false,
                }
            }
        }

        let path = Migrator::define("test")
            .from::<V1>()
            .step::<BadV2>()
            .into::<Domain>();

        let mut migrator = Migrator::new();
        let result = migrator.register(path);

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            matches!(err, MigrationError::DeserializationError(ref msg) if msg.contains("not-a-version")),
            "Expected error about invalid semver 'not-a-version', got: {:?}",
            err
        );
    }

    #[test]
    fn test_load_from_with_fallback_non_object() {
        let path = Migrator::define("test").from::<V3>().into::<Domain>();

        let mut migrator = Migrator::new();
        migrator.register(path).unwrap();

        // Array instead of object
        let json_value: serde_json::Value = serde_json::json!([1, 2, 3]);

        let result: Result<Domain, MigrationError> =
            migrator.load_from_with_fallback("test", json_value);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            matches!(err, MigrationError::DeserializationError(ref msg) if msg.contains("object")),
            "Expected DeserializationError about object format, got: {:?}",
            err
        );
    }
}
