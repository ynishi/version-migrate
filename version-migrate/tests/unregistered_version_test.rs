//! Integration tests for versions in data that are not part of the registered path.
//!
//! The matrix covers every kind of version (registered, newer, older, in between, not semver)
//! on every entry point (wrapped, flat, fallback, forward, forward flat) under both settings.
//! The warning tests install one capturing logger for the whole test binary; they run in
//! parallel, so every test uses its own entity names and counts only the records that name
//! them.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::{Mutex, OnceLock};
use version_migrate::{
    migrator, Forwardable, IntoDomain, MigratesTo, MigrationError, Migrator,
    UnregisteredVersionPolicy, VersionStanding, Versioned,
};

// ---------------------------------------------------------------------------
// Path 1.0.0 -> 2.0.0 -> 3.0.0
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
struct V1 {
    value: String,
}

impl Versioned for V1 {
    const VERSION: &'static str = "1.0.0";
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct V2 {
    value: String,
    count: u32,
}

impl Versioned for V2 {
    const VERSION: &'static str = "2.0.0";
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct V3 {
    value: String,
    count: u32,
    enabled: bool,
}

impl Versioned for V3 {
    const VERSION: &'static str = "3.0.0";
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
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

fn domain(value: &str, count: u32, enabled: bool) -> Domain {
    Domain {
        value: value.to_string(),
        count,
        enabled,
    }
}

// ---------------------------------------------------------------------------
// Single-version path whose only version is not semver
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Opaque {
    value: String,
}

impl Versioned for Opaque {
    const VERSION: &'static str = "alpha";
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct OpaqueDomain {
    value: String,
}

impl IntoDomain<OpaqueDomain> for Opaque {
    fn into_domain(self) -> OpaqueDomain {
        OpaqueDomain { value: self.value }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// The only place a test names the deprecated variant.
#[allow(deprecated)]
fn warn_policy() -> UnregisteredVersionPolicy {
    UnregisteredVersionPolicy::Warn
}

fn register_task(migrator: &mut Migrator, entity: &str) {
    let path = Migrator::define(entity)
        .from::<V1>()
        .step::<V2>()
        .step::<V3>()
        .into::<Domain>();
    migrator.register(path).unwrap();
}

/// A migrator with the default setting.
fn default_migrator(entity: &str) -> Migrator {
    let mut migrator = Migrator::new();
    register_task(&mut migrator, entity);
    migrator
}

/// A migrator with the strict setting.
fn strict_migrator(entity: &str) -> Migrator {
    let mut migrator =
        Migrator::new().with_unregistered_version_policy(UnregisteredVersionPolicy::Reject);
    register_task(&mut migrator, entity);
    migrator
}

#[derive(Debug, Clone, Copy)]
enum Setting {
    Default,
    Reject,
}

fn migrator_for(setting: Setting, entity: &str) -> Migrator {
    match setting {
        Setting::Default => default_migrator(entity),
        Setting::Reject => strict_migrator(entity),
    }
}

const SETTINGS: [Setting; 2] = [Setting::Default, Setting::Reject];

/// Versions that are not on the path, with how they classify.
const UNREGISTERED: [(&str, VersionStanding); 4] = [
    ("0.9.0", VersionStanding::Unregistered), // older
    ("2.5.0", VersionStanding::Unregistered), // in between
    ("abc", VersionStanding::Unregistered),   // not semver
    ("9.9.9", VersionStanding::Newer),        // newer
];

/// Registered versions with a payload in their own shape and what it migrates to.
fn registered_cases() -> Vec<(&'static str, Value, Domain)> {
    vec![
        ("1.0.0", json!({"value": "x"}), domain("x", 0, true)),
        (
            "2.0.0",
            json!({"value": "x", "count": 7}),
            domain("x", 7, true),
        ),
        (
            "3.0.0",
            json!({"value": "x", "count": 7, "enabled": false}),
            domain("x", 7, false),
        ),
    ]
}

/// A payload in the shape of the latest version, which is how every unregistered version is
/// read.
fn latest_payload() -> Value {
    json!({"value": "x", "count": 7, "enabled": false})
}

fn latest_read() -> Domain {
    domain("x", 7, false)
}

#[derive(Debug, Clone, Copy)]
enum Exact {
    Wrapped,
    Flat,
    Fallback,
}

const EXACT: [Exact; 3] = [Exact::Wrapped, Exact::Flat, Exact::Fallback];

fn load_exact(
    migrator: &Migrator,
    entity: &str,
    entry: Exact,
    version: &str,
    payload: &Value,
) -> Result<Domain, MigrationError> {
    match entry {
        Exact::Wrapped => {
            let json = json!({"version": version, "data": payload}).to_string();
            migrator.load(entity, &json)
        }
        Exact::Fallback => {
            let json = json!({"version": version, "data": payload}).to_string();
            migrator.load_with_fallback(entity, &json)
        }
        Exact::Flat => {
            let mut flat = payload.clone();
            flat["version"] = json!(version);
            migrator.load_flat(entity, &flat.to_string())
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Forward {
    Wrapped,
    Flat,
}

const FORWARD: [Forward; 2] = [Forward::Wrapped, Forward::Flat];

fn load_forward(
    migrator: &Migrator,
    entity: &str,
    entry: Forward,
    version: &str,
    payload: &Value,
) -> Result<Forwardable<Domain>, MigrationError> {
    match entry {
        Forward::Wrapped => {
            let json = json!({"version": version, "data": payload}).to_string();
            migrator.load_forward(entity, &json)
        }
        Forward::Flat => {
            let mut flat = payload.clone();
            flat["version"] = json!(version);
            migrator.load_forward_flat(entity, &flat.to_string())
        }
    }
}

#[track_caller]
fn assert_not_defined<T: std::fmt::Debug>(
    result: Result<T, MigrationError>,
    entity: &str,
    version: &str,
) {
    match result {
        Err(MigrationError::MigrationPathNotDefined {
            entity: e,
            version: v,
        }) => {
            assert_eq!(e, entity);
            assert_eq!(v, version);
        }
        other => panic!(
            "expected MigrationPathNotDefined for '{}' '{}', got {:?}",
            entity, version, other
        ),
    }
}

// ---------------------------------------------------------------------------
// Logger that keeps what the tests need to look at
// ---------------------------------------------------------------------------

struct CaptureLogger {
    records: Mutex<Vec<(log::Level, String)>>,
}

static LOGGER: CaptureLogger = CaptureLogger {
    records: Mutex::new(Vec::new()),
};

impl log::Log for CaptureLogger {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }

    fn log(&self, record: &log::Record) {
        if let Ok(mut records) = self.records.lock() {
            records.push((record.level(), record.args().to_string()));
        }
    }

    fn flush(&self) {}
}

fn init_logger() {
    static INIT: OnceLock<()> = OnceLock::new();
    INIT.get_or_init(|| {
        log::set_logger(&LOGGER).expect("no other logger in this test binary");
        // The default maximum level is Off, which records nothing.
        log::set_max_level(log::LevelFilter::Debug);
    });
}

/// The records that name the entity, oldest first.
fn records_for(entity: &str) -> Vec<(log::Level, String)> {
    let needle = format!("entity '{}'", entity);
    LOGGER
        .records
        .lock()
        .expect("logger lock")
        .iter()
        .filter(|(_, message)| message.contains(&needle))
        .cloned()
        .collect()
}

fn levels_for(entity: &str) -> Vec<log::Level> {
    records_for(entity)
        .into_iter()
        .map(|(level, _)| level)
        .collect()
}

// ---------------------------------------------------------------------------
// Exact entry points (wrapped, flat, fallback)
// ---------------------------------------------------------------------------

#[test]
fn test_exact_registered_versions_load_under_both_settings() {
    for setting in SETTINGS {
        let migrator = migrator_for(setting, "exact_registered");
        for entry in EXACT {
            for (version, payload, expected) in registered_cases() {
                let result = load_exact(&migrator, "exact_registered", entry, version, &payload);
                assert_eq!(
                    result.unwrap(),
                    expected,
                    "{:?} {:?} {}",
                    setting,
                    entry,
                    version
                );
            }
        }
    }
}

#[test]
fn test_exact_unregistered_versions_are_read_with_latest_type_by_default() {
    let migrator = default_migrator("exact_default");

    for entry in EXACT {
        for (version, _) in UNREGISTERED {
            let result = load_exact(
                &migrator,
                "exact_default",
                entry,
                version,
                &latest_payload(),
            );
            assert_eq!(result.unwrap(), latest_read(), "{:?} {}", entry, version);
        }
    }
}

#[test]
fn test_exact_unregistered_versions_are_rejected_with_reject() {
    let migrator = strict_migrator("exact_reject");

    for entry in EXACT {
        for (version, _) in UNREGISTERED {
            let result = load_exact(&migrator, "exact_reject", entry, version, &latest_payload());
            assert_not_defined(result, "exact_reject", version);
        }
    }
}

#[test]
fn test_exact_unregistered_version_with_wrong_shape_still_fails_as_before() {
    // Read with the latest type, so a payload that does not fit it is the same
    // DeserializationError as in 0.21.
    let migrator = default_migrator("exact_wrong_shape");

    let result = load_exact(
        &migrator,
        "exact_wrong_shape",
        Exact::Wrapped,
        "0.9.0",
        &json!({"value": "x"}),
    );

    assert!(matches!(
        result,
        Err(MigrationError::DeserializationError(_))
    ));
}

#[test]
fn test_vec_entry_points_follow_the_setting() {
    let default = default_migrator("vec_default");
    let strict = strict_migrator("vec_reject");
    let json = json!([
        {"version": "1.0.0", "data": {"value": "a"}},
        {"version": "9.9.9", "data": latest_payload()},
    ])
    .to_string();

    let loaded: Vec<Domain> = default.load_vec("vec_default", &json).unwrap();
    assert_eq!(loaded, vec![domain("a", 0, true), latest_read()]);

    let result: Result<Vec<Domain>, _> = strict.load_vec("vec_reject", &json);
    assert_not_defined(result, "vec_reject", "9.9.9");
}

#[test]
fn test_error_order_missing_data_comes_before_unregistered_version() {
    // The data field is read before the version is looked at, as in 0.21.
    let migrator = strict_migrator("order_missing_data");

    let result: Result<Domain, _> = migrator.load("order_missing_data", r#"{"version":"9.9.9"}"#);

    match result {
        Err(MigrationError::DeserializationError(message)) => {
            assert!(message.contains("data"), "got: {}", message)
        }
        other => panic!("expected DeserializationError, got {:?}", other),
    }
}

// ---------------------------------------------------------------------------
// Fallback: data without a version, or with a version that is not a string
// ---------------------------------------------------------------------------

#[test]
fn test_fallback_without_version_field_reads_from_oldest_under_both_settings() {
    for setting in SETTINGS {
        let migrator = migrator_for(setting, "fallback_absent");

        let result: Domain = migrator
            .load_with_fallback("fallback_absent", r#"{"value":"x"}"#)
            .unwrap();

        assert_eq!(result, domain("x", 0, true), "{:?}", setting);
    }
}

#[test]
fn test_fallback_version_not_a_string_is_read_from_oldest_by_default() {
    let migrator = default_migrator("fallback_nan_default");

    for version in [json!(2), json!(null), json!(["1.0.0"])] {
        let data = json!({"version": version, "value": "x"});

        let result: Domain = migrator
            .load_from_with_fallback("fallback_nan_default", data)
            .unwrap();

        assert_eq!(result, domain("x", 0, true), "version {}", version);
    }
}

#[test]
fn test_fallback_version_not_a_string_is_rejected_with_reject() {
    let migrator = strict_migrator("fallback_nan_reject");

    for (version, shown) in [(json!(2), "2"), (json!(null), "null")] {
        let data = json!({"version": version, "value": "x"});

        let result: Result<Domain, _> =
            migrator.load_from_with_fallback("fallback_nan_reject", data);

        assert_not_defined(result, "fallback_nan_reject", shown);
    }
}

#[test]
fn test_fallback_version_not_a_string_warns_once_with_the_value() {
    init_logger();
    let migrator = default_migrator("fallback_nan_warn");

    let _: Domain = migrator
        .load_from_with_fallback("fallback_nan_warn", json!({"version": 2, "value": "x"}))
        .unwrap();

    let records = records_for("fallback_nan_warn");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].0, log::Level::Warn);
    assert!(
        records[0].1.contains("version '2'"),
        "got: {}",
        records[0].1
    );
    assert!(
        records[0].1.contains("version field is not a string"),
        "got: {}",
        records[0].1
    );
}

#[test]
fn test_fallback_without_version_never_warns() {
    init_logger();
    let migrator = default_migrator("fallback_absent_quiet");
    // The same logger must be able to see a warning, otherwise "no record" proves nothing.
    let control = default_migrator("fallback_absent_control");
    let _: Domain = control
        .load("fallback_absent_control", &unregistered_json("0.9.0"))
        .unwrap();
    assert_eq!(
        levels_for("fallback_absent_control"),
        vec![log::Level::Warn]
    );

    let _: Domain = migrator
        .load_with_fallback("fallback_absent_quiet", r#"{"value":"x"}"#)
        .unwrap();

    assert!(records_for("fallback_absent_quiet").is_empty());
}

// ---------------------------------------------------------------------------
// Forward entry points
// ---------------------------------------------------------------------------

#[test]
fn test_forward_registered_versions_are_not_lossy_under_both_settings() {
    for setting in SETTINGS {
        let migrator = migrator_for(setting, "forward_registered");
        for entry in FORWARD {
            for (version, payload, expected) in registered_cases() {
                let loaded =
                    load_forward(&migrator, "forward_registered", entry, version, &payload)
                        .unwrap();

                assert_eq!(
                    loaded.inner, expected,
                    "{:?} {:?} {}",
                    setting, entry, version
                );
                assert!(!loaded.was_lossy());
                assert_eq!(loaded.version_standing(), Some(VersionStanding::Registered));
                assert_eq!(loaded.original_version(), version);
            }
        }
    }
}

#[test]
fn test_forward_newer_version_is_read_under_both_settings() {
    for setting in SETTINGS {
        let migrator = migrator_for(setting, "forward_newer");
        for entry in FORWARD {
            let loaded = load_forward(
                &migrator,
                "forward_newer",
                entry,
                "9.9.9",
                &latest_payload(),
            )
            .unwrap();

            assert_eq!(loaded.inner, latest_read(), "{:?} {:?}", setting, entry);
            assert!(loaded.was_lossy());
            assert_eq!(loaded.version_standing(), Some(VersionStanding::Newer));
            assert_eq!(loaded.original_version(), "9.9.9");
        }
    }
}

#[test]
fn test_forward_other_unregistered_versions_are_read_by_default() {
    let migrator = default_migrator("forward_other_default");

    for entry in FORWARD {
        for version in ["0.9.0", "2.5.0", "abc"] {
            let loaded = load_forward(
                &migrator,
                "forward_other_default",
                entry,
                version,
                &latest_payload(),
            )
            .unwrap();

            assert_eq!(loaded.inner, latest_read(), "{:?} {}", entry, version);
            // Lossy, as in 0.21, where every version that was not registered was lossy.
            assert!(loaded.was_lossy());
            assert_eq!(
                loaded.version_standing(),
                Some(VersionStanding::Unregistered)
            );
        }
    }
}

#[test]
fn test_forward_other_unregistered_versions_are_rejected_with_reject() {
    let migrator = strict_migrator("forward_other_reject");

    for entry in FORWARD {
        for version in ["0.9.0", "2.5.0", "abc"] {
            let result = load_forward(
                &migrator,
                "forward_other_reject",
                entry,
                version,
                &latest_payload(),
            );

            assert_not_defined(result, "forward_other_reject", version);
        }
    }
}

#[test]
fn test_forward_keeps_unknown_fields_and_original_version() {
    // Behaviour that must not change: the newer version is saved back unchanged.
    let migrator = default_migrator("forward_roundtrip");
    let json = json!({
        "version": "9.9.9",
        "data": {"value": "x", "count": 7, "enabled": false, "added_later": 1}
    })
    .to_string();

    let loaded: Forwardable<Domain> = migrator.load_forward("forward_roundtrip", &json).unwrap();
    let saved: Value = serde_json::from_str(&migrator.save_forward(&loaded).unwrap()).unwrap();

    assert_eq!(saved["version"], "9.9.9");
    assert_eq!(saved["data"]["added_later"], 1);
}

// ---------------------------------------------------------------------------
// version_standing
// ---------------------------------------------------------------------------

#[test]
fn test_migrator_version_standing_classifies_each_kind() {
    let migrator = default_migrator("standing");

    for version in ["1.0.0", "2.0.0", "3.0.0"] {
        assert_eq!(
            migrator.version_standing("standing", version).unwrap(),
            VersionStanding::Registered,
            "{}",
            version
        );
    }
    for (version, expected) in UNREGISTERED {
        assert_eq!(
            migrator.version_standing("standing", version).unwrap(),
            expected,
            "{}",
            version
        );
    }
    // Pre-release and build metadata follow SemVer precedence.
    assert_eq!(
        migrator
            .version_standing("standing", "3.1.0-alpha")
            .unwrap(),
        VersionStanding::Newer
    );
    assert_eq!(
        migrator
            .version_standing("standing", "3.0.0-alpha")
            .unwrap(),
        VersionStanding::Unregistered
    );
    assert_eq!(
        migrator
            .version_standing("standing", "3.0.0+build")
            .unwrap(),
        VersionStanding::Unregistered
    );
}

#[test]
fn test_migrator_version_standing_unknown_entity() {
    let migrator = default_migrator("standing_known");

    assert!(matches!(
        migrator.version_standing("standing_unknown", "1.0.0"),
        Err(MigrationError::EntityNotFound(_))
    ));
}

#[test]
fn test_version_standing_does_not_depend_on_the_setting() {
    for setting in SETTINGS {
        let migrator = migrator_for(setting, "standing_setting");

        assert_eq!(
            migrator
                .version_standing("standing_setting", "9.9.9")
                .unwrap(),
            VersionStanding::Newer
        );
    }
}

#[test]
fn test_error_version_can_be_classified_to_tell_newer_from_typo() {
    let migrator = strict_migrator("standing_error");

    let newer = load_exact(
        &migrator,
        "standing_error",
        Exact::Wrapped,
        "9.9.9",
        &latest_payload(),
    );
    let typo = load_exact(
        &migrator,
        "standing_error",
        Exact::Wrapped,
        "1.o.0",
        &latest_payload(),
    );

    let classify = |result: Result<Domain, MigrationError>| match result {
        Err(MigrationError::MigrationPathNotDefined { entity, version }) => migrator
            .version_standing(&entity, &version)
            .expect("registered entity"),
        other => panic!("expected MigrationPathNotDefined, got {:?}", other),
    };
    assert_eq!(classify(newer), VersionStanding::Newer);
    assert_eq!(classify(typo), VersionStanding::Unregistered);
}

// ---------------------------------------------------------------------------
// A path whose only version is not semver
// ---------------------------------------------------------------------------

fn opaque_migrator(entity: &str, setting: Setting) -> Migrator {
    let mut migrator = Migrator::new();
    if let Setting::Reject = setting {
        migrator = migrator.with_unregistered_version_policy(UnregisteredVersionPolicy::Reject);
    }
    let path = Migrator::define(entity)
        .from::<Opaque>()
        .into::<OpaqueDomain>();
    migrator.register(path).unwrap();
    migrator
}

#[test]
fn test_opaque_path_has_no_newer_versions() {
    let migrator = opaque_migrator("opaque_standing", Setting::Default);

    assert_eq!(
        migrator
            .version_standing("opaque_standing", "alpha")
            .unwrap(),
        VersionStanding::Registered
    );
    assert_eq!(
        migrator
            .version_standing("opaque_standing", "9.9.9")
            .unwrap(),
        VersionStanding::Unregistered
    );
}

#[test]
fn test_opaque_path_forward_reads_unregistered_by_default_and_rejects_with_reject() {
    let json = r#"{"version":"9.9.9","data":{"value":"x"}}"#;

    let loaded: Forwardable<OpaqueDomain> = opaque_migrator("opaque_fwd_default", Setting::Default)
        .load_forward("opaque_fwd_default", json)
        .unwrap();
    assert_eq!(
        loaded.version_standing(),
        Some(VersionStanding::Unregistered)
    );
    assert!(loaded.was_lossy());

    let result: Result<Forwardable<OpaqueDomain>, _> =
        opaque_migrator("opaque_fwd_reject", Setting::Reject)
            .load_forward("opaque_fwd_reject", json);
    assert_not_defined(result, "opaque_fwd_reject", "9.9.9");
}

#[test]
fn test_opaque_path_forward_warns_for_a_version_that_would_be_newer() {
    init_logger();
    let migrator = opaque_migrator("opaque_fwd_warn", Setting::Default);

    let _: Forwardable<OpaqueDomain> = migrator
        .load_forward(
            "opaque_fwd_warn",
            r#"{"version":"9.9.9","data":{"value":"x"}}"#,
        )
        .unwrap();

    assert_eq!(levels_for("opaque_fwd_warn"), vec![log::Level::Warn]);
}

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

#[test]
fn test_default_policy_is_the_lenient_one() {
    assert_eq!(UnregisteredVersionPolicy::default(), warn_policy());
}

#[test]
fn test_builder_sets_the_policy() {
    let mut migrator = Migrator::builder()
        .unregistered_version_policy(UnregisteredVersionPolicy::Reject)
        .build();
    register_task(&mut migrator, "builder_reject");

    let result = load_exact(
        &migrator,
        "builder_reject",
        Exact::Wrapped,
        "9.9.9",
        &latest_payload(),
    );

    assert_not_defined(result, "builder_reject", "9.9.9");
}

#[test]
fn test_builder_can_set_the_lenient_policy_explicitly() {
    let mut migrator = Migrator::builder()
        .unregistered_version_policy(warn_policy())
        .build();
    register_task(&mut migrator, "builder_warn");

    let result = load_exact(
        &migrator,
        "builder_warn",
        Exact::Wrapped,
        "9.9.9",
        &latest_payload(),
    );

    assert_eq!(result.unwrap(), latest_read());
}

#[test]
fn test_migrator_macro_result_can_opt_in() {
    let migrator = migrator!("macro_entity" => [V1, V2, V3, Domain])
        .unwrap()
        .with_unregistered_version_policy(UnregisteredVersionPolicy::Reject);

    let result = load_exact(
        &migrator,
        "macro_entity",
        Exact::Wrapped,
        "9.9.9",
        &latest_payload(),
    );

    assert_not_defined(result, "macro_entity", "9.9.9");
}

#[test]
fn test_policy_set_before_or_after_registration_applies_to_all_entities() {
    let mut migrator = Migrator::new();
    register_task(&mut migrator, "policy_before");
    let mut migrator = migrator.with_unregistered_version_policy(UnregisteredVersionPolicy::Reject);
    register_task(&mut migrator, "policy_after");

    for entity in ["policy_before", "policy_after"] {
        let result = load_exact(
            &migrator,
            entity,
            Exact::Wrapped,
            "9.9.9",
            &latest_payload(),
        );
        assert_not_defined(result, entity, "9.9.9");
    }
}

// ---------------------------------------------------------------------------
// Warnings
// ---------------------------------------------------------------------------

fn unregistered_json(version: &str) -> String {
    json!({"version": version, "data": latest_payload()}).to_string()
}

#[test]
fn test_warning_is_warn_once_then_debug() {
    init_logger();
    let migrator = default_migrator("warn_once");

    for version in ["0.9.0", "2.5.0", "abc", "9.9.9"] {
        let _: Domain = migrator
            .load("warn_once", &unregistered_json(version))
            .unwrap();
    }

    // Any later version of the same entity is logged at debug, so a bad file in a loop does
    // not flood the log.
    assert_eq!(
        levels_for("warn_once"),
        vec![
            log::Level::Warn,
            log::Level::Debug,
            log::Level::Debug,
            log::Level::Debug
        ]
    );
}

#[test]
fn test_warning_text_names_entity_version_and_the_way_out() {
    init_logger();
    let migrator = default_migrator("warn_text");

    let _: Domain = migrator
        .load("warn_text", &unregistered_json("0.9.0"))
        .unwrap();

    let records = records_for("warn_text");
    assert_eq!(records.len(), 1);
    let message = &records[0].1;
    assert!(message.contains("entity 'warn_text'"), "got: {}", message);
    assert!(message.contains("version '0.9.0'"), "got: {}", message);
    assert!(
        message.contains("not a registered version"),
        "got: {}",
        message
    );
    assert!(message.contains("0.23"), "got: {}", message);
    assert!(message.contains("load_forward"), "got: {}", message);
    assert!(
        message.contains("UnregisteredVersionPolicy::Reject"),
        "got: {}",
        message
    );
}

#[test]
fn test_warning_says_newer_for_a_newer_version_on_an_exact_entry_point() {
    init_logger();
    let migrator = default_migrator("warn_newer_exact");

    let _: Domain = migrator
        .load("warn_newer_exact", &unregistered_json("9.9.9"))
        .unwrap();

    let records = records_for("warn_newer_exact");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].0, log::Level::Warn);
    assert!(
        records[0]
            .1
            .contains("newer than the latest registered version"),
        "got: {}",
        records[0].1
    );
}

#[test]
fn test_warning_is_shared_between_entry_points_of_one_entity() {
    init_logger();
    let migrator = default_migrator("warn_shared");

    // The first report goes through a forward entry point, so a later exact one is debug.
    let _: Forwardable<Domain> = migrator
        .load_forward("warn_shared", &unregistered_json("0.9.0"))
        .unwrap();
    let _: Domain = migrator
        .load("warn_shared", &unregistered_json("0.9.0"))
        .unwrap();

    assert_eq!(
        levels_for("warn_shared"),
        vec![log::Level::Warn, log::Level::Debug]
    );
}

#[test]
fn test_warning_is_per_entity() {
    init_logger();
    let mut migrator = default_migrator("warn_entity_a");
    register_task(&mut migrator, "warn_entity_b");

    for entity in ["warn_entity_a", "warn_entity_b"] {
        let _: Domain = migrator.load(entity, &unregistered_json("0.9.0")).unwrap();
    }

    assert_eq!(levels_for("warn_entity_a"), vec![log::Level::Warn]);
    assert_eq!(levels_for("warn_entity_b"), vec![log::Level::Warn]);
}

#[test]
fn test_warning_starts_over_when_a_new_migrator_is_built() {
    init_logger();

    for _ in 0..2 {
        let migrator = default_migrator("warn_new_migrator");
        let _: Domain = migrator
            .load("warn_new_migrator", &unregistered_json("0.9.0"))
            .unwrap();
    }

    assert_eq!(
        levels_for("warn_new_migrator"),
        vec![log::Level::Warn, log::Level::Warn]
    );
}

#[test]
fn test_warning_starts_over_when_the_entity_is_registered_again() {
    init_logger();
    let mut migrator = default_migrator("warn_reregister");
    let _: Domain = migrator
        .load("warn_reregister", &unregistered_json("0.9.0"))
        .unwrap();

    register_task(&mut migrator, "warn_reregister");
    let _: Domain = migrator
        .load("warn_reregister", &unregistered_json("0.9.0"))
        .unwrap();

    assert_eq!(
        levels_for("warn_reregister"),
        vec![log::Level::Warn, log::Level::Warn]
    );
}

#[test]
fn test_forward_newer_version_does_not_warn() {
    init_logger();
    // The same logger must be able to see a warning, otherwise "no record" proves nothing.
    let control = default_migrator("warn_fwd_control");
    let _: Domain = control
        .load("warn_fwd_control", &unregistered_json("0.9.0"))
        .unwrap();
    assert_eq!(levels_for("warn_fwd_control"), vec![log::Level::Warn]);

    let migrator = default_migrator("warn_fwd_newer");
    for entry in FORWARD {
        let loaded = load_forward(
            &migrator,
            "warn_fwd_newer",
            entry,
            "9.9.9",
            &latest_payload(),
        )
        .unwrap();
        assert!(loaded.was_lossy());
    }

    assert!(records_for("warn_fwd_newer").is_empty());
}

#[test]
fn test_forward_other_unregistered_version_warns() {
    init_logger();
    let migrator = default_migrator("warn_fwd_other");

    let _: Forwardable<Domain> = migrator
        .load_forward("warn_fwd_other", &unregistered_json("2.5.0"))
        .unwrap();

    assert_eq!(levels_for("warn_fwd_other"), vec![log::Level::Warn]);
}

#[test]
fn test_registered_versions_do_not_warn() {
    init_logger();
    let control = default_migrator("warn_reg_control");
    let _: Domain = control
        .load("warn_reg_control", &unregistered_json("0.9.0"))
        .unwrap();
    assert_eq!(levels_for("warn_reg_control"), vec![log::Level::Warn]);

    let migrator = default_migrator("warn_reg_quiet");
    for entry in EXACT {
        for (version, payload, _) in registered_cases() {
            load_exact(&migrator, "warn_reg_quiet", entry, version, &payload).unwrap();
        }
    }
    for entry in FORWARD {
        for (version, payload, _) in registered_cases() {
            load_forward(&migrator, "warn_reg_quiet", entry, version, &payload).unwrap();
        }
    }

    assert!(records_for("warn_reg_quiet").is_empty());
}

#[test]
fn test_reject_does_not_warn() {
    init_logger();
    let control = default_migrator("warn_rej_control");
    let _: Domain = control
        .load("warn_rej_control", &unregistered_json("0.9.0"))
        .unwrap();
    assert_eq!(levels_for("warn_rej_control"), vec![log::Level::Warn]);

    let migrator = strict_migrator("warn_rej_quiet");
    for entry in EXACT {
        let result = load_exact(
            &migrator,
            "warn_rej_quiet",
            entry,
            "0.9.0",
            &latest_payload(),
        );
        assert_not_defined(result, "warn_rej_quiet", "0.9.0");
    }

    assert!(records_for("warn_rej_quiet").is_empty());
}

// ---------------------------------------------------------------------------
// Registration warning for versions that differ only in build metadata
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BuildA {
    value: String,
}

impl Versioned for BuildA {
    const VERSION: &'static str = "1.0.0+1";
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BuildB {
    value: String,
}

impl Versioned for BuildB {
    const VERSION: &'static str = "1.0.0+2";
}

impl MigratesTo<BuildB> for BuildA {
    fn migrate(self) -> BuildB {
        BuildB { value: self.value }
    }
}

impl IntoDomain<OpaqueDomain> for BuildB {
    fn into_domain(self) -> OpaqueDomain {
        OpaqueDomain { value: self.value }
    }
}

#[test]
fn test_register_build_metadata_only_sequence_is_accepted_with_a_warning() {
    init_logger();
    let mut migrator = Migrator::new();
    let path = Migrator::define("register_build_meta")
        .from::<BuildA>()
        .step::<BuildB>()
        .into::<OpaqueDomain>();

    migrator.register(path).unwrap();

    let records = records_for("register_build_meta");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].0, log::Level::Warn);
    assert!(records[0].1.contains("0.23"), "got: {}", records[0].1);
}
