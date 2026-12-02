//! Registered migration paths.
//!
//! A path goes through three types, each of which can only be built from the previous one, so
//! the invariants that the load side relies on hold by construction:
//!
//! 1. [`PathDraft`]: versions and steps, no final conversion yet. At least one version, and one
//!    step per pair of adjacent versions.
//! 2. [`PathParts`]: a draft plus the final conversion, as assembled by the builder.
//! 3. [`EntityMigrationPath`]: validated at registration. It is the only type the load side
//!    sees, and it answers the one question the load side has: where does a version found in
//!    data sit on this path, and where does a run start ([`EntityMigrationPath::classify`]).

use super::{MigrationFn, VersionStanding};
use crate::errors::MigrationError;
use std::cmp::Ordering;
use std::sync::atomic::{self, AtomicBool};

/// Compares two versions by SemVer 2.0.0 precedence (build metadata is ignored, a pre-release
/// is lower than the release).
///
/// Every "which version is later" decision in this module goes through this function, so the
/// ordering check at registration and the "newer than latest" check at load time cannot
/// disagree.
fn precedence(a: &semver::Version, b: &semver::Version) -> Ordering {
    a.cmp_precedence(b)
}

fn parse_semver(version: &str) -> Result<semver::Version, MigrationError> {
    semver::Version::parse(version).map_err(|e| {
        MigrationError::DeserializationError(format!("Invalid semver '{}': {}", version, e))
    })
}

/// A path under construction: versions and steps, no final conversion yet.
pub(super) struct PathDraft {
    /// At least one version (`start` puts the first one in).
    versions: Vec<String>,
    /// `steps[i]` migrates `versions[i]` to `versions[i + 1]`, so the length is
    /// `versions.len() - 1`.
    steps: Vec<MigrationFn>,
    /// Default version key, taken from the trait constant of the first version type.
    version_key: String,
    /// Default data key, taken from the trait constant of the first version type.
    data_key: String,
}

impl PathDraft {
    /// Starts a draft with its first version.
    pub(super) fn start(version: &str, version_key: &str, data_key: &str) -> Self {
        Self {
            versions: vec![version.to_string()],
            steps: Vec::new(),
            version_key: version_key.to_string(),
            data_key: data_key.to_string(),
        }
    }

    /// Appends the next version together with the step that migrates the previous one to it.
    pub(super) fn push_step(mut self, next_version: &str, step: MigrationFn) -> Self {
        self.steps.push(step);
        self.versions.push(next_version.to_string());
        self
    }

    /// Completes the draft with the conversion from the latest version to the domain model.
    pub(super) fn finish(self, finalize: MigrationFn) -> PathParts {
        PathParts {
            draft: self,
            finalize,
        }
    }
}

/// A complete path as assembled by the builder, before registration.
pub(super) struct PathParts {
    draft: PathDraft,
    finalize: MigrationFn,
}

impl PathParts {
    /// The version key declared by the version types (lowest priority when resolving keys).
    pub(super) fn default_version_key(&self) -> &str {
        &self.draft.version_key
    }

    /// The data key declared by the version types (lowest priority when resolving keys).
    pub(super) fn default_data_key(&self) -> &str {
        &self.draft.data_key
    }
}

/// The latest registered version, as decided at registration.
enum LatestVersion {
    Semver(semver::Version),
    /// A single-version path whose only version is not semver. "Newer" cannot be judged.
    Opaque,
}

/// A registered, validated path. Built only by [`EntityMigrationPath::register`].
pub(super) struct EntityMigrationPath {
    versions: Vec<String>,
    steps: Vec<MigrationFn>,
    finalize: MigrationFn,
    version_key: String,
    data_key: String,
    latest: LatestVersion,
    /// Set once the first unregistered version has been warned about for this path.
    warned_unregistered: AtomicBool,
}

/// Where a planned run starts.
enum RunStart {
    /// Apply `steps[i..]`, then the final conversion.
    Step(usize),
    /// Apply the final conversion only (the data is read with the latest registered type).
    LatestOnly,
}

/// A decision to run a path from a given point. Carries the path it was made for, so a start
/// position can never be applied to a different path.
pub(super) struct PlannedRun<'p> {
    path: &'p EntityMigrationPath,
    start: RunStart,
}

impl PlannedRun<'_> {
    /// Applies the planned steps in order, then the final conversion.
    pub(super) fn execute(
        self,
        data: serde_json::Value,
    ) -> Result<serde_json::Value, MigrationError> {
        let mut current = data;
        if let RunStart::Step(index) = self.start {
            for step in self.path.steps.iter().skip(index) {
                current = step(current)?;
            }
        }
        (self.path.finalize)(current)
    }
}

/// Result of classifying a declared version: the standing and the run that matches it.
pub(super) struct Classified<'p> {
    standing: VersionStanding,
    run: PlannedRun<'p>,
}

impl<'p> Classified<'p> {
    pub(super) fn standing(&self) -> VersionStanding {
        self.standing
    }

    pub(super) fn into_parts(self) -> (VersionStanding, PlannedRun<'p>) {
        (self.standing, self.run)
    }

    pub(super) fn into_run(self) -> PlannedRun<'p> {
        self.run
    }
}

impl EntityMigrationPath {
    /// Validates the path and registers it.
    ///
    /// `version_key` and `data_key` are the already resolved keys (path custom > migrator
    /// default > the defaults carried by `parts`); the defaults in `parts` are not used here.
    ///
    /// # Errors
    ///
    /// - `CircularMigrationPath` if a version appears twice.
    /// - `DeserializationError` if one of two or more versions is not semver.
    /// - `InvalidVersionOrder` if the versions do not increase.
    pub(super) fn register(
        entity: &str,
        parts: PathParts,
        version_key: String,
        data_key: String,
    ) -> Result<Self, MigrationError> {
        let PathParts {
            draft: PathDraft {
                versions, steps, ..
            },
            finalize,
        } = parts;

        check_no_duplicates(entity, &versions)?;
        let latest = check_order_and_latest(entity, &versions)?;

        Ok(Self {
            versions,
            steps,
            finalize,
            version_key,
            data_key,
            latest,
            warned_unregistered: AtomicBool::new(false),
        })
    }

    /// Decides where a version found in data sits on this path and where a run for it starts.
    ///
    /// - A registered version runs the remaining steps from its own position.
    /// - A version that parses as semver and has higher precedence than the latest registered
    ///   one is `Newer`; it is read with the latest registered type.
    /// - Anything else (older, in between, not semver, build metadata only) is `Unregistered`
    ///   and is read with the latest registered type.
    pub(super) fn classify(&self, version: &str) -> Classified<'_> {
        if let Some(index) = self.versions.iter().position(|v| v == version) {
            return Classified {
                standing: VersionStanding::Registered,
                run: PlannedRun {
                    path: self,
                    start: RunStart::Step(index),
                },
            };
        }

        let standing = match (&self.latest, semver::Version::parse(version)) {
            (LatestVersion::Semver(latest), Ok(parsed))
                if precedence(&parsed, latest) == Ordering::Greater =>
            {
                VersionStanding::Newer
            }
            _ => VersionStanding::Unregistered,
        };

        Classified {
            standing,
            run: PlannedRun {
                path: self,
                start: RunStart::LatestOnly,
            },
        }
    }

    /// A run from the oldest registered version, for data that carries no string version.
    // "from" names the start of the run, not a conversion from another type.
    #[allow(clippy::wrong_self_convention)]
    pub(super) fn from_oldest(&self) -> PlannedRun<'_> {
        PlannedRun {
            path: self,
            start: RunStart::Step(0),
        }
    }

    /// Returns true exactly once per registered path: for the first unregistered version
    /// reported on it. The flag lives in the path, so it is bounded by the number of
    /// registered entities no matter what version strings the data carries.
    pub(super) fn first_unregistered_warning(&self) -> bool {
        !self
            .warned_unregistered
            .swap(true, atomic::Ordering::Relaxed)
    }

    pub(super) fn version_key(&self) -> &str {
        &self.version_key
    }

    pub(super) fn data_key(&self) -> &str {
        &self.data_key
    }

    /// The latest registered version, if any.
    pub(super) fn latest_version(&self) -> Option<&str> {
        self.versions.last().map(String::as_str)
    }
}

/// Rejects a path that visits the same version twice.
fn check_no_duplicates(entity: &str, versions: &[String]) -> Result<(), MigrationError> {
    let mut seen = std::collections::HashSet::new();

    for version in versions {
        if !seen.insert(version) {
            return Err(MigrationError::CircularMigrationPath {
                entity: entity.to_string(),
                path: versions.join(" -> "),
            });
        }
    }

    Ok(())
}

/// Checks that the versions increase by precedence and returns the latest one.
///
/// Versions are parsed one at a time from the front and each parsed version is compared with
/// the one before it, so the first problem found is the one reported.
///
/// A path with a single version is not checked: its version may be anything, and it becomes
/// `LatestVersion::Opaque` when it is not semver.
fn check_order_and_latest(
    entity: &str,
    versions: &[String],
) -> Result<LatestVersion, MigrationError> {
    // `PathDraft` always holds a version; the empty case cannot be reached.
    let Some((first, rest)) = versions.split_first() else {
        return Ok(LatestVersion::Opaque);
    };

    if rest.is_empty() {
        return Ok(match semver::Version::parse(first) {
            Ok(version) => LatestVersion::Semver(version),
            Err(_) => LatestVersion::Opaque,
        });
    }

    let mut current_text = first;
    let mut current = parse_semver(first)?;

    for next_text in rest {
        let next = parse_semver(next_text)?;

        match precedence(&next, &current) {
            Ordering::Greater => {}
            Ordering::Less => return Err(invalid_order(entity, current_text, next_text)),
            Ordering::Equal => {
                // Only build metadata differs here (duplicates were rejected earlier).
                // 0.21 compared with `Ord`, which also orders build metadata, so a sequence
                // whose build metadata increases was accepted. Keep accepting exactly that
                // sequence for now; from 0.23 every equal-precedence pair is an error and
                // this branch goes away.
                if next.build > current.build {
                    log::warn!(
                        "migration path for entity '{}': '{}' -> '{}' have the same SemVer \
                         precedence (they differ only in build metadata); this is an \
                         InvalidVersionOrder error from 0.23",
                        entity,
                        current_text,
                        next_text
                    );
                } else {
                    return Err(invalid_order(entity, current_text, next_text));
                }
            }
        }

        current_text = next_text;
        current = next;
    }

    Ok(LatestVersion::Semver(current))
}

fn invalid_order(entity: &str, from: &str, to: &str) -> MigrationError {
    MigrationError::InvalidVersionOrder {
        entity: entity.to_string(),
        from: from.to_string(),
        to: to.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn identity() -> MigrationFn {
        Box::new(Ok)
    }

    /// A path with the given versions, every step and the final conversion being identity.
    fn parts(versions: &[&str]) -> PathParts {
        // The first version is mandatory by construction of the draft.
        let (first, rest) = versions.split_first().expect("at least one version");
        let mut draft = PathDraft::start(first, "version", "data");
        for next in rest {
            draft = draft.push_step(next, identity());
        }
        draft.finish(identity())
    }

    fn register(versions: &[&str]) -> Result<EntityMigrationPath, MigrationError> {
        EntityMigrationPath::register(
            "test",
            parts(versions),
            "version".to_string(),
            "data".to_string(),
        )
    }

    fn registered(versions: &[&str]) -> EntityMigrationPath {
        register(versions).expect("valid path")
    }

    fn standing(path: &EntityMigrationPath, version: &str) -> VersionStanding {
        path.classify(version).standing()
    }

    // ---- registration ----

    #[test]
    fn test_register_invalid_version_order() {
        let result = register(&["2.0.0", "1.0.0"]);

        match result {
            Err(MigrationError::InvalidVersionOrder { entity, from, to }) => {
                assert_eq!(entity, "test");
                assert_eq!(from, "2.0.0");
                assert_eq!(to, "1.0.0");
            }
            other => panic!("expected InvalidVersionOrder, got {:?}", other.err()),
        }
    }

    #[test]
    fn test_register_circular_path() {
        let result = register(&["1.0.0", "2.0.0", "1.0.0"]);

        match result {
            Err(MigrationError::CircularMigrationPath { entity, path }) => {
                assert_eq!(entity, "test");
                assert!(path.contains("1.0.0"));
                assert!(path.contains("2.0.0"));
            }
            other => panic!("expected CircularMigrationPath, got {:?}", other.err()),
        }
    }

    #[test]
    fn test_register_non_semver_in_multi_version_path() {
        let result = register(&["1.0.0", "not-a-version"]);

        match result {
            Err(MigrationError::DeserializationError(msg)) => {
                assert!(msg.contains("not-a-version"), "got: {}", msg);
            }
            other => panic!("expected DeserializationError, got {:?}", other.err()),
        }
    }

    #[test]
    fn test_register_valid_path() {
        assert!(register(&["1.0.0", "1.1.0", "2.0.0"]).is_ok());
    }

    #[test]
    fn test_register_single_version() {
        assert!(register(&["1.0.0"]).is_ok());
    }

    #[test]
    fn test_register_single_version_not_semver_is_accepted() {
        assert!(register(&["alpha"]).is_ok());
    }

    #[test]
    fn test_register_error_order_follows_pairs() {
        // The first pair is out of order, so that is reported even though "abc" is not semver.
        let result = register(&["2.0.0", "1.0.0", "abc"]);

        assert!(matches!(
            result,
            Err(MigrationError::InvalidVersionOrder { .. })
        ));
    }

    #[test]
    fn test_register_build_metadata_increasing_is_accepted() {
        // 0.21 ordered build metadata with `Ord`; numeric identifiers compare as numbers.
        assert!(register(&["1.0.0+9", "1.0.0+10"]).is_ok());
        assert!(register(&["1.0.0+a", "1.0.0+b"]).is_ok());
    }

    #[test]
    fn test_register_build_metadata_decreasing_is_rejected() {
        for versions in [["1.0.0+b", "1.0.0+a"], ["1.0.0+10", "1.0.0+9"]] {
            let result = register(&versions);
            match result {
                Err(MigrationError::InvalidVersionOrder { from, to, .. }) => {
                    assert_eq!(from, versions[0]);
                    assert_eq!(to, versions[1]);
                }
                other => panic!("expected InvalidVersionOrder, got {:?}", other.err()),
            }
        }
    }

    #[test]
    fn test_register_keeps_resolved_keys() {
        let path = EntityMigrationPath::register(
            "test",
            parts(&["1.0.0"]),
            "v".to_string(),
            "d".to_string(),
        )
        .expect("valid path");

        assert_eq!(path.version_key(), "v");
        assert_eq!(path.data_key(), "d");
        assert_eq!(path.latest_version(), Some("1.0.0"));
    }

    #[test]
    fn test_parts_expose_default_keys() {
        let parts = PathDraft::start("1.0.0", "ver", "payload").finish(identity());

        assert_eq!(parts.default_version_key(), "ver");
        assert_eq!(parts.default_data_key(), "payload");
    }

    // ---- classification ----

    #[test]
    fn test_classify_registered() {
        let path = registered(&["1.0.0", "2.0.0", "3.0.0"]);

        for version in ["1.0.0", "2.0.0", "3.0.0"] {
            assert_eq!(standing(&path, version), VersionStanding::Registered);
        }
    }

    #[test]
    fn test_classify_newer() {
        let path = registered(&["1.0.0", "2.0.0", "3.0.0"]);

        assert_eq!(standing(&path, "3.0.1"), VersionStanding::Newer);
        assert_eq!(standing(&path, "9.9.9"), VersionStanding::Newer);
    }

    #[test]
    fn test_classify_older_is_unregistered() {
        let path = registered(&["1.0.0", "2.0.0", "3.0.0"]);

        assert_eq!(standing(&path, "0.9.0"), VersionStanding::Unregistered);
    }

    #[test]
    fn test_classify_gap_is_unregistered() {
        let path = registered(&["1.0.0", "2.0.0", "3.0.0"]);

        assert_eq!(standing(&path, "2.5.0"), VersionStanding::Unregistered);
    }

    #[test]
    fn test_classify_not_semver_is_unregistered() {
        let path = registered(&["1.0.0", "2.0.0", "3.0.0"]);

        assert_eq!(standing(&path, "abc"), VersionStanding::Unregistered);
        assert_eq!(standing(&path, ""), VersionStanding::Unregistered);
    }

    #[test]
    fn test_classify_build_metadata_only_is_unregistered() {
        let path = registered(&["1.0.0", "2.0.0", "3.0.0"]);

        // Same precedence as the latest registered version, so not newer.
        assert_eq!(
            standing(&path, "3.0.0+build"),
            VersionStanding::Unregistered
        );
        // Not the registered string either.
        assert_eq!(
            standing(&path, "1.0.0+build"),
            VersionStanding::Unregistered
        );
    }

    #[test]
    fn test_classify_pre_release() {
        let path = registered(&["1.0.0", "2.0.0", "3.0.0"]);

        // A pre-release of the latest version is lower than the latest.
        assert_eq!(
            standing(&path, "3.0.0-alpha"),
            VersionStanding::Unregistered
        );
        // A pre-release of a later version is higher than the latest.
        assert_eq!(standing(&path, "3.1.0-alpha"), VersionStanding::Newer);
        assert_eq!(standing(&path, "4.0.0-rc.1"), VersionStanding::Newer);
    }

    #[test]
    fn test_classify_single_non_semver_path_never_newer() {
        let path = registered(&["alpha"]);

        assert_eq!(standing(&path, "alpha"), VersionStanding::Registered);
        assert_eq!(standing(&path, "9.9.9"), VersionStanding::Unregistered);
        assert_eq!(standing(&path, "beta"), VersionStanding::Unregistered);
    }

    #[test]
    fn test_classify_single_semver_path_can_have_newer() {
        let path = registered(&["1.0.0"]);

        assert_eq!(standing(&path, "1.0.0"), VersionStanding::Registered);
        assert_eq!(standing(&path, "1.0.1"), VersionStanding::Newer);
        assert_eq!(standing(&path, "0.1.0"), VersionStanding::Unregistered);
    }

    // ---- runs ----

    /// A path whose step `i` appends the number `i` to a JSON array and whose final conversion
    /// appends `"done"`, so the executed sequence can be read from the result.
    fn tracing_path(versions: &[&str]) -> EntityMigrationPath {
        fn append(value: Value, item: Value) -> Value {
            let mut items = match value {
                Value::Array(items) => items,
                _ => Vec::new(),
            };
            items.push(item);
            Value::Array(items)
        }

        let (first, rest) = versions.split_first().expect("at least one version");
        let mut draft = PathDraft::start(first, "version", "data");
        for (index, next) in rest.iter().enumerate() {
            draft = draft.push_step(next, Box::new(move |value| Ok(append(value, json!(index)))));
        }
        let parts = draft.finish(Box::new(|value| Ok(append(value, json!("done")))));

        EntityMigrationPath::register("test", parts, "version".to_string(), "data".to_string())
            .expect("valid path")
    }

    #[test]
    fn test_run_from_each_registered_version() {
        let path = tracing_path(&["1.0.0", "2.0.0", "3.0.0"]);

        let run = |version: &str| {
            path.classify(version)
                .into_run()
                .execute(json!([]))
                .expect("run")
        };

        assert_eq!(run("1.0.0"), json!([0, 1, "done"]));
        assert_eq!(run("2.0.0"), json!([1, "done"]));
        assert_eq!(run("3.0.0"), json!(["done"]));
    }

    #[test]
    fn test_run_for_unregistered_and_newer_is_final_conversion_only() {
        let path = tracing_path(&["1.0.0", "2.0.0", "3.0.0"]);

        for version in ["0.9.0", "2.5.0", "abc", "9.9.9"] {
            let result = path
                .classify(version)
                .into_run()
                .execute(json!([]))
                .expect("run");
            assert_eq!(result, json!(["done"]), "version {}", version);
        }
    }

    #[test]
    fn test_from_oldest_runs_every_step() {
        let path = tracing_path(&["1.0.0", "2.0.0", "3.0.0"]);

        let result = path.from_oldest().execute(json!([])).expect("run");

        assert_eq!(result, json!([0, 1, "done"]));
    }

    #[test]
    fn test_run_propagates_step_error() {
        let draft = PathDraft::start("1.0.0", "version", "data").push_step(
            "2.0.0",
            Box::new(|_| {
                Err(MigrationError::MigrationStepFailed {
                    from: "1.0.0".to_string(),
                    to: "2.0.0".to_string(),
                    error: "boom".to_string(),
                })
            }),
        );
        let path = EntityMigrationPath::register(
            "test",
            draft.finish(identity()),
            "version".to_string(),
            "data".to_string(),
        )
        .expect("valid path");

        let result = path.classify("1.0.0").into_run().execute(json!({}));

        assert!(matches!(
            result,
            Err(MigrationError::MigrationStepFailed { .. })
        ));
    }

    #[test]
    fn test_classified_into_parts() {
        let path = registered(&["1.0.0", "2.0.0"]);

        let (standing, run) = path.classify("2.5.0").into_parts();

        assert_eq!(standing, VersionStanding::Newer);
        assert!(run.execute(json!({})).is_ok());
    }

    // ---- warning flag ----

    #[test]
    fn test_first_unregistered_warning_is_true_once() {
        let path = registered(&["1.0.0"]);

        assert!(path.first_unregistered_warning());
        assert!(!path.first_unregistered_warning());
        assert!(!path.first_unregistered_warning());
    }

    #[test]
    fn test_first_unregistered_warning_is_per_path() {
        let a = registered(&["1.0.0"]);
        let b = registered(&["1.0.0"]);

        assert!(a.first_unregistered_warning());
        assert!(b.first_unregistered_warning());
    }
}
