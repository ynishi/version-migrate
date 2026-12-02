//! Forward compatibility support for loading future/unknown versions.
//!
//! This module provides types and utilities for handling data from versions
//! that don't exist in the current codebase yet.
//!
//! # ⚠️ Requirements
//!
//! Forward compatibility assumes **additive-only schema changes**:
//!
//! - ✅ Field additions (V2 has fields V1 doesn't) → OK
//! - ❌ Field deletions (V1 has fields V2 doesn't) → Deserialization error
//! - ❌ Field type changes → Data corruption
//! - ❌ Field semantic changes (same name, different meaning) → Logic bugs
//!
//! If your schema has breaking changes, define a proper migration path instead.

use crate::VersionStanding;
use serde::{Deserialize, Serialize};
use std::ops::{Deref, DerefMut};

/// Default key name for the version field in serialized data.
pub(crate) const DEFAULT_VERSION_KEY: &str = "version";

/// Default key name for the data field in serialized data.
pub(crate) const DEFAULT_DATA_KEY: &str = "data";

/// Where a `ForwardContext` came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ForwardOrigin {
    /// Made by a `Migrator::load_forward*` call, with the standing of the loaded version.
    Loaded(VersionStanding),
    /// Made by deserializing a `Forwardable` directly with serde, without a `Migrator`.
    Detached,
}

/// Context for forward compatibility operations.
///
/// Stores information about the original data that may be lost during
/// lossy deserialization to an older schema version.
#[derive(Debug, Clone)]
pub struct ForwardContext {
    /// The original version string from the data
    pub(crate) original_version: String,
    /// Fields that were present in the data but not in the target type
    pub(crate) unknown_fields: serde_json::Map<String, serde_json::Value>,
    /// How the context was made, which also tells whether the load was lossy
    origin: ForwardOrigin,
    /// The version key used in serialization
    pub(crate) version_key: String,
    /// The data key used in serialization (for wrapped format)
    pub(crate) data_key: String,
    /// Whether the original format was flat
    pub(crate) was_flat: bool,
}

impl ForwardContext {
    /// Creates the context of a `Migrator::load_forward*` call.
    pub(crate) fn new(
        original_version: String,
        unknown_fields: serde_json::Map<String, serde_json::Value>,
        standing: VersionStanding,
        version_key: String,
        data_key: String,
        was_flat: bool,
    ) -> Self {
        Self {
            original_version,
            unknown_fields,
            origin: ForwardOrigin::Loaded(standing),
            version_key,
            data_key,
            was_flat,
        }
    }

    /// Creates the context of a `Forwardable` that was deserialized directly with serde.
    pub(crate) fn detached() -> Self {
        Self {
            original_version: String::new(),
            unknown_fields: serde_json::Map::new(),
            origin: ForwardOrigin::Detached,
            version_key: DEFAULT_VERSION_KEY.to_string(),
            data_key: DEFAULT_DATA_KEY.to_string(),
            was_flat: false,
        }
    }

    /// Returns the original version of the data.
    pub fn original_version(&self) -> &str {
        &self.original_version
    }

    /// Returns true if the load was lossy (the version is not a registered one).
    pub fn was_lossy(&self) -> bool {
        matches!(
            self.origin,
            ForwardOrigin::Loaded(VersionStanding::Newer | VersionStanding::Unregistered)
        )
    }

    /// Returns how the version of the loaded data related to the registered migration path.
    ///
    /// `None` means the value was not loaded through a `Migrator`: it was deserialized
    /// directly with serde, so no version was ever compared with a path.
    pub fn version_standing(&self) -> Option<VersionStanding> {
        match self.origin {
            ForwardOrigin::Loaded(standing) => Some(standing),
            ForwardOrigin::Detached => None,
        }
    }

    /// Returns the unknown fields that were preserved.
    pub fn unknown_fields(&self) -> &serde_json::Map<String, serde_json::Value> {
        &self.unknown_fields
    }
}

/// A wrapper that holds domain data along with forward compatibility context.
///
/// This type preserves information from unknown versions so that when saved,
/// the data can be written back with minimal information loss.
///
/// # Usage
///
/// ```ignore
/// // Load with forward compatibility
/// let mut task: Forwardable<TaskEntity> = migrator.load_forward("task", json)?;
///
/// // Access inner data (Deref makes this transparent)
/// task.title = "updated".to_string();
///
/// // Check if it was a lossy load
/// if task.was_lossy() {
///     warn!("Loaded from unknown version: {}", task.original_version());
/// }
///
/// // Save preserving unknown fields and original version
/// let json = migrator.save_forward(&task)?;
/// ```
#[derive(Debug, Clone)]
pub struct Forwardable<T> {
    /// The inner domain data.
    pub inner: T,
    /// Context for preserving forward compatibility information.
    ctx: ForwardContext,
}

impl<T> Forwardable<T> {
    /// Creates a new Forwardable wrapper.
    pub(crate) fn new(inner: T, ctx: ForwardContext) -> Self {
        Self { inner, ctx }
    }

    /// Returns the original version of the data.
    pub fn original_version(&self) -> &str {
        self.ctx.original_version()
    }

    /// Returns true if the load was lossy (the version is not a registered one).
    pub fn was_lossy(&self) -> bool {
        self.ctx.was_lossy()
    }

    /// Returns how the version of the loaded data related to the registered migration path.
    ///
    /// `None` means the value was not loaded through a `Migrator`: it was deserialized
    /// directly with serde, so no version was ever compared with a path.
    pub fn version_standing(&self) -> Option<VersionStanding> {
        self.ctx.version_standing()
    }

    /// Returns the unknown fields that were preserved.
    pub fn unknown_fields(&self) -> &serde_json::Map<String, serde_json::Value> {
        self.ctx.unknown_fields()
    }

    /// Returns a reference to the forward context.
    pub fn context(&self) -> &ForwardContext {
        &self.ctx
    }

    /// Consumes the wrapper and returns the inner value.
    pub fn into_inner(self) -> T {
        self.inner
    }
}

impl<T> Deref for Forwardable<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl<T> DerefMut for Forwardable<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

impl<T: Serialize> Serialize for Forwardable<T> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        // Delegate to inner for normal serialization
        // save_forward handles the special logic
        self.inner.serialize(serializer)
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Forwardable<T> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        // For normal deserialization, create with empty context
        // load_forward handles the special logic
        let inner = T::deserialize(deserializer)?;
        Ok(Self {
            inner,
            ctx: ForwardContext::detached(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    struct TestEntity {
        id: String,
        name: String,
    }

    #[test]
    fn test_forwardable_deref() {
        let entity = TestEntity {
            id: "1".to_string(),
            name: "test".to_string(),
        };
        let ctx = ForwardContext::new(
            "2.0.0".to_string(),
            serde_json::Map::new(),
            VersionStanding::Newer,
            "version".to_string(),
            "data".to_string(),
            false,
        );
        let forwardable = Forwardable::new(entity, ctx);

        // Deref access
        assert_eq!(forwardable.id, "1");
        assert_eq!(forwardable.name, "test");
    }

    #[test]
    fn test_forwardable_deref_mut() {
        let entity = TestEntity {
            id: "1".to_string(),
            name: "test".to_string(),
        };
        let ctx = ForwardContext::new(
            "2.0.0".to_string(),
            serde_json::Map::new(),
            VersionStanding::Newer,
            "version".to_string(),
            "data".to_string(),
            false,
        );
        let mut forwardable = Forwardable::new(entity, ctx);

        // DerefMut access
        forwardable.name = "updated".to_string();
        assert_eq!(forwardable.name, "updated");
    }

    #[test]
    fn test_forwardable_context_access() {
        let mut unknown = serde_json::Map::new();
        unknown.insert(
            "new_field".to_string(),
            serde_json::Value::String("value".to_string()),
        );

        let entity = TestEntity {
            id: "1".to_string(),
            name: "test".to_string(),
        };
        let ctx = ForwardContext::new(
            "2.0.0".to_string(),
            unknown,
            VersionStanding::Newer,
            "version".to_string(),
            "data".to_string(),
            false,
        );
        let forwardable = Forwardable::new(entity, ctx);

        assert_eq!(forwardable.original_version(), "2.0.0");
        assert!(forwardable.was_lossy());
        assert_eq!(forwardable.version_standing(), Some(VersionStanding::Newer));
        assert_eq!(forwardable.unknown_fields().len(), 1);
        assert!(forwardable.unknown_fields().contains_key("new_field"));
    }

    #[test]
    fn test_forwardable_into_inner() {
        let entity = TestEntity {
            id: "1".to_string(),
            name: "test".to_string(),
        };
        let ctx = ForwardContext::new(
            "1.0.0".to_string(),
            serde_json::Map::new(),
            VersionStanding::Registered,
            "version".to_string(),
            "data".to_string(),
            false,
        );
        let forwardable = Forwardable::new(entity.clone(), ctx);

        let inner = forwardable.into_inner();
        assert_eq!(inner, entity);
    }

    #[test]
    fn test_forwardable_serialize() {
        let entity = TestEntity {
            id: "1".to_string(),
            name: "test".to_string(),
        };
        let ctx = ForwardContext::new(
            "2.0.0".to_string(),
            serde_json::Map::new(),
            VersionStanding::Newer,
            "version".to_string(),
            "data".to_string(),
            false,
        );
        let forwardable = Forwardable::new(entity, ctx);

        // Test direct serde serialization
        let json = serde_json::to_string(&forwardable).unwrap();
        assert!(json.contains("\"id\":\"1\""));
        assert!(json.contains("\"name\":\"test\""));
    }

    #[test]
    fn test_forwardable_deserialize() {
        // Test direct serde deserialization
        let json = r#"{"id":"1","name":"test"}"#;
        let forwardable: Forwardable<TestEntity> = serde_json::from_str(json).unwrap();

        assert_eq!(forwardable.id, "1");
        assert_eq!(forwardable.name, "test");
        // Deserialized without load_forward has empty context
        assert_eq!(forwardable.original_version(), "");
        assert!(!forwardable.was_lossy());
        // Not loaded through a Migrator, so no version was compared with a path
        assert_eq!(forwardable.version_standing(), None);
    }
}
