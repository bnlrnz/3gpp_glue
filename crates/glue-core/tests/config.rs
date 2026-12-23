use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, FixedOffset, Utc};
use glue_core::config::{
    Config, ConfigError, HubAction, HubActionType, HubApp, HubConfig, HubJob, HubJobOperation,
    HubJobType, HubNotifyConfig, HubScasOperation, HubSchedule, HubSpecsOperation, HubWatchlist,
    ListenerSpec, MeetingWindow, MeetingsConfig, MeetingsPaths, Role, SecretRef, WindowTime,
    DEFAULT_GATEWAY_MAX_REQUEST_BYTES, DEFAULT_HEALTH_CHECK_INTERVAL_SECS,
    DEFAULT_HUB_JOB_TIMEOUT_SECS, DEFAULT_MAIL_SCAN_INTERVAL_SECS, DEFAULT_MAX_RESTART_ATTEMPTS,
    DEFAULT_MAX_SESSIONS, DEFAULT_RESTART_BACKOFF_BASE_SECS, DEFAULT_RESTART_BACKOFF_MAX_SECS,
    MAX_CREDENTIAL_HASH_BYTES, MAX_HUB_ICON_BYTES, MAX_HUB_NAME_BYTES, MAX_SESSION_ID_BYTES,
    MAX_SESSION_SLUG_BYTES,
};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "glue-core-test-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct EnvGuard {
    name: String,
}

impl EnvGuard {
    fn set(name: String, value: &str) -> Self {
        std::env::set_var(&name, value);
        Self { name }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        std::env::remove_var(&self.name);
    }
}

fn minimal_hub_toml(root: &Path) -> String {
    let state = root.join("state");
    let public = root.join("run/public.sock");
    let internal = root.join("run/internal.sock");
    format!(
        r#"
role = "hub"
state_dir = "{}"
public_listener = "{}"
internal_listener = "{}"

[auth]
operator_credential = {{ env = "GLUE_TEST_OPERATOR" }}
"#,
        state.display(),
        public.display(),
        internal.display()
    )
}

fn assert_validation_issue(result: Result<Config, ConfigError>, field: &str, needle: &str) {
    let error = result.expect_err("expected validation failure");
    let ConfigError::Validation(errors) = &error else {
        panic!("expected validation error, got: {error:?}");
    };
    let issues = errors.issues();
    assert!(
        issues
            .iter()
            .any(|issue| issue.field == field && issue.message.contains(needle)),
        "expected issue on {field:?} containing {needle:?}, got {issues:?}"
    );
}

fn assert_parse_error(result: Result<Config, ConfigError>, needles: &[&str]) {
    let error = result.expect_err("expected parse failure");
    assert!(
        matches!(error, ConfigError::Parse { .. }),
        "expected parse error, got: {error:?}"
    );
    let message = error.to_string();
    for needle in needles {
        assert!(
            message.contains(needle),
            "expected parse error to contain {needle:?}, got: {message}"
        );
    }
}

#[test]
fn minimal_hub_config_parses_validates_and_loads_from_file() {
    let dir = TempDir::new("hub-minimal");
    let contents = minimal_hub_toml(dir.path());

    let config = Config::from_toml_str(&contents).expect("valid hub config");
    assert_eq!(config.role, Role::Hub);
    assert_eq!(config.state_dir, dir.path().join("state"));
    assert_eq!(
        config.public_listener,
        Some(ListenerSpec::Unix(dir.path().join("run/public.sock")))
    );
    assert_eq!(
        config.internal_listener,
        dir.path().join("run/internal.sock")
    );
    let auth = config.auth.as_ref().expect("auth present");
    assert!(auth.secure_cookie, "secure_cookie defaults to true");
    assert_eq!(auth.cookie_name, "glue_session");
    assert_eq!(
        auth.operator_credential,
        SecretRef::Env {
            env: "GLUE_TEST_OPERATOR".to_owned()
        }
    );

    let path = dir.path().join("hub.toml");
    fs::write(&path, &contents).expect("write config");
    let loaded = Config::load(&path).expect("load config file");
    assert_eq!(loaded, config);
}

#[test]
fn missing_required_fields_and_invalid_role_are_rejected() {
    let dir = TempDir::new("missing-fields");
    let state = dir.path().join("state");
    let public = dir.path().join("run/public.sock");
    let internal = dir.path().join("run/internal.sock");

    let missing_role = format!(
        r#"
state_dir = "{}"
public_listener = "{}"
internal_listener = "{}"
[auth]
operator_credential = {{ env = "GLUE_TEST_OPERATOR" }}
"#,
        state.display(),
        public.display(),
        internal.display()
    );
    assert_parse_error(
        Config::from_toml_str(&missing_role),
        &["missing field", "role"],
    );

    let missing_state_dir = format!(
        r#"
role = "hub"
public_listener = "{}"
internal_listener = "{}"
[auth]
operator_credential = {{ env = "GLUE_TEST_OPERATOR" }}
"#,
        public.display(),
        internal.display()
    );
    assert_parse_error(
        Config::from_toml_str(&missing_state_dir),
        &["missing field", "state_dir"],
    );

    let invalid_role = minimal_hub_toml(dir.path()).replace("role = \"hub\"", "role = \"bogus\"");
    assert_parse_error(
        Config::from_toml_str(&invalid_role),
        &["unknown variant", "bogus"],
    );

    assert!(matches!(
        Role::from_str("bogus"),
        Err(ConfigError::UnknownRole(role)) if role == "bogus"
    ));
    for role in Role::ALL {
        assert_eq!(Role::from_str(role.as_str()).unwrap(), role);
        assert_eq!(role.to_string(), role.as_str());
    }
    assert_eq!(Role::MeetingsSupervisor.as_str(), "meetings-supervisor");
    assert_eq!(Role::Session.as_str(), "session");
}

#[test]
fn relative_and_empty_paths_are_rejected() {
    let dir = TempDir::new("relative-paths");
    let state = dir.path().join("state");
    let internal = dir.path().join("run/internal.sock");

    let relative_internal = format!(
        r#"
role = "specs"
state_dir = "{}"
public_listener = "{}"
internal_listener = "run/glue/internal.sock"
[auth]
operator_credential = {{ env = "GLUE_TEST_OPERATOR" }}
"#,
        state.display(),
        dir.path().join("run/public.sock").display()
    );
    assert_validation_issue(
        Config::from_toml_str(&relative_internal),
        "internal_listener",
        "absolute",
    );

    let relative_state = format!(
        r#"
role = "specs"
state_dir = "relative/state"
public_listener = "{}"
internal_listener = "{}"
[auth]
operator_credential = {{ env = "GLUE_TEST_OPERATOR" }}
"#,
        dir.path().join("run/public.sock").display(),
        internal.display()
    );
    assert_validation_issue(
        Config::from_toml_str(&relative_state),
        "state_dir",
        "absolute",
    );

    let empty_state = format!(
        r#"
role = "specs"
state_dir = ""
public_listener = "{}"
internal_listener = "{}"
[auth]
operator_credential = {{ env = "GLUE_TEST_OPERATOR" }}
"#,
        dir.path().join("run/public.sock").display(),
        internal.display()
    );
    assert_validation_issue(Config::from_toml_str(&empty_state), "state_dir", "empty");

    let relative_unix_public = format!(
        r#"
role = "specs"
state_dir = "{}"
public_listener = "unix:run/public.sock"
internal_listener = "{}"
[auth]
operator_credential = {{ env = "GLUE_TEST_OPERATOR" }}
"#,
        state.display(),
        internal.display()
    );
    assert_validation_issue(
        Config::from_toml_str(&relative_unix_public),
        "public_listener",
        "absolute",
    );

    let combined = r#"
role = "specs"
state_dir = "relative/state"
public_listener = "unix:run/public.sock"
internal_listener = "run/internal.sock"
"#;
    let error = Config::from_toml_str(combined).expect_err("invalid config");
    let issues = error.issues().expect("validation issues");
    assert!(
        issues.len() >= 4,
        "expected all field issues to be listed, got {issues:?}"
    );
}

#[test]
fn public_listener_must_not_equal_internal_and_must_be_loopback() {
    let dir = TempDir::new("listener-rules");
    let state = dir.path().join("state");
    let socket = dir.path().join("run/shared.sock");

    let same_socket = format!(
        r#"
role = "sa3"
state_dir = "{}"
public_listener = "{}"
internal_listener = "{}"
[auth]
operator_credential = {{ env = "GLUE_TEST_OPERATOR" }}
"#,
        state.display(),
        socket.display(),
        socket.display()
    );
    assert_validation_issue(
        Config::from_toml_str(&same_socket),
        "public_listener",
        "same Unix socket",
    );

    let non_loopback = format!(
        r#"
role = "sa3"
state_dir = "{}"
public_listener = "0.0.0.0:8080"
internal_listener = "{}"
[auth]
operator_credential = {{ env = "GLUE_TEST_OPERATOR" }}
"#,
        state.display(),
        socket.display()
    );
    assert_validation_issue(
        Config::from_toml_str(&non_loopback),
        "public_listener",
        "loopback",
    );

    let loopback = format!(
        r#"
role = "sa3"
state_dir = "{}"
public_listener = "127.0.0.1:8080"
internal_listener = "{}"
[auth]
operator_credential = {{ env = "GLUE_TEST_OPERATOR" }}
"#,
        state.display(),
        socket.display()
    );
    let config = Config::from_toml_str(&loopback).expect("loopback TCP listener is valid");
    assert_eq!(
        config.public_listener,
        Some(ListenerSpec::Tcp {
            host: "127.0.0.1".to_owned(),
            port: 8080,
        })
    );

    let ipv6_loopback = ListenerSpec::parse("[::1]:8443").expect("bracketed IPv6");
    assert_eq!(
        ipv6_loopback,
        ListenerSpec::Tcp {
            host: "::1".to_owned(),
            port: 8443,
        }
    );
    assert_eq!(ipv6_loopback.to_string(), "[::1]:8443");

    // Malformed listener specs are rejected during deserialization.
    for bad in [
        "",
        "unix:",
        "localhost",
        "::1:8080",
        "127.0.0.1:0",
        "0.0.0.0:",
    ] {
        assert!(
            ListenerSpec::parse(bad).is_err(),
            "{bad:?} must be rejected"
        );
    }
}

#[test]
fn secrets_resolve_from_env_and_file_without_leaking_in_debug_or_display() {
    let dir = TempDir::new("secrets");
    let env_name = format!("GLUE_CORE_TEST_SECRET_ENV_{}", std::process::id());
    let env_secret_value = "super-secret-env-value";
    let _guard = EnvGuard::set(env_name.clone(), &format!("{env_secret_value}\n"));

    let env_ref = SecretRef::Env {
        env: env_name.clone(),
    };
    assert_eq!(env_ref.resolve().unwrap(), env_secret_value);
    assert!(!format!("{env_ref:?}").contains(env_secret_value));
    assert!(!format!("{env_ref}").contains(env_secret_value));
    assert!(format!("{env_ref:?}").contains(&env_name));

    let file_path = dir.path().join("operator-token");
    let file_secret_value = "super-secret-file-value";
    fs::write(&file_path, format!("{file_secret_value}\r\n")).expect("write secret file");
    let file_ref = SecretRef::File {
        file: file_path.clone(),
    };
    assert_eq!(file_ref.resolve().unwrap(), file_secret_value);
    assert!(!format!("{file_ref:?}").contains(file_secret_value));
    assert!(!format!("{file_ref}").contains(file_secret_value));

    let config_toml = format!(
        r#"
role = "hub"
state_dir = "{}"
public_listener = "{}"
internal_listener = "{}"
[auth]
operator_credential = {{ file = "{}" }}
"#,
        dir.path().join("state").display(),
        dir.path().join("run/public.sock").display(),
        dir.path().join("run/internal.sock").display(),
        file_path.display()
    );
    let config = Config::from_toml_str(&config_toml).expect("config with file secret");
    let debug = format!("{config:?}");
    assert!(!debug.contains(file_secret_value));
    assert!(!debug.contains(env_secret_value));
    assert_eq!(
        config
            .auth
            .as_ref()
            .unwrap()
            .operator_credential
            .resolve()
            .unwrap(),
        file_secret_value
    );

    // Missing and empty secrets fail without including secret contents.
    let missing = SecretRef::Env {
        env: "GLUE_CORE_TEST_DEFINITELY_MISSING".to_owned(),
    };
    assert!(matches!(missing.resolve(), Err(ConfigError::Secret { .. })));

    let empty_file = dir.path().join("empty-secret");
    fs::write(&empty_file, "\n").expect("write empty secret file");
    let empty = SecretRef::File { file: empty_file };
    let error = empty.resolve().expect_err("empty secret is rejected");
    assert!(matches!(error, ConfigError::Secret { .. }));

    // Secrets are references only: inline plaintext is rejected.
    let inline = format!(
        r#"
role = "hub"
state_dir = "{}"
public_listener = "{}"
internal_listener = "{}"
[auth]
operator_credential = "plaintext-token"
"#,
        dir.path().join("state").display(),
        dir.path().join("run/public.sock").display(),
        dir.path().join("run/internal.sock").display()
    );
    assert_parse_error(Config::from_toml_str(&inline), &[]);

    let unknown_secret_key = format!(
        r#"
role = "hub"
state_dir = "{}"
public_listener = "{}"
internal_listener = "{}"
[auth]
operator_credential = {{ token = "plaintext-token" }}
"#,
        dir.path().join("state").display(),
        dir.path().join("run/public.sock").display(),
        dir.path().join("run/internal.sock").display()
    );
    assert_parse_error(Config::from_toml_str(&unknown_secret_key), &["token"]);

    let both_env_and_file = format!(
        r#"
role = "hub"
state_dir = "{}"
public_listener = "{}"
internal_listener = "{}"
[auth]
operator_credential = {{ env = "TOKEN", file = "{}" }}
"#,
        dir.path().join("state").display(),
        dir.path().join("run/public.sock").display(),
        dir.path().join("run/internal.sock").display(),
        file_path.display()
    );
    assert_parse_error(Config::from_toml_str(&both_env_and_file), &["exactly one"]);

    // Relative secret file paths fail validation.
    let relative_secret_file = format!(
        r#"
role = "hub"
state_dir = "{}"
public_listener = "{}"
internal_listener = "{}"
[auth]
operator_credential = {{ file = "relative/secret" }}
"#,
        dir.path().join("state").display(),
        dir.path().join("run/public.sock").display(),
        dir.path().join("run/internal.sock").display()
    );
    assert_validation_issue(
        Config::from_toml_str(&relative_secret_file),
        "auth.operator_credential",
        "absolute",
    );
}

#[test]
fn unknown_toml_fields_are_rejected() {
    let dir = TempDir::new("unknown-fields");
    let base = minimal_hub_toml(dir.path());

    let top_level = base.replace("role = \"hub\"", "role = \"hub\"\nextra = 1");
    assert_parse_error(
        Config::from_toml_str(&top_level),
        &["unknown field", "extra"],
    );

    let nested_auth = format!("{base}bogus_cookie = true\n");
    assert_parse_error(
        Config::from_toml_str(&nested_auth),
        &["unknown field", "bogus_cookie"],
    );

    let nested_hub = format!("{base}\n[hub]\nunknown_path = \"/tmp/x\"\n");
    assert_parse_error(
        Config::from_toml_str(&nested_hub),
        &["unknown field", "unknown_path"],
    );
}

#[test]
fn stats_config_without_public_listener_is_accepted() {
    let dir = TempDir::new("stats");
    let stats_toml = format!(
        r#"
role = "stats"
state_dir = "{}"
internal_listener = "{}"

[stats]
snapshots_dir = "{}"
database_path = "{}"
"#,
        dir.path().join("state").display(),
        dir.path().join("run/internal.sock").display(),
        dir.path().join("state/snapshots").display(),
        dir.path().join("state/3gpp.sqlite").display()
    );
    let config = Config::from_toml_str(&stats_toml).expect("stats config needs no public listener");
    assert_eq!(config.role, Role::Stats);
    assert!(config.public_listener.is_none());
    assert!(config.auth.is_none());

    let stats_with_public = format!(
        r#"
role = "stats"
state_dir = "{}"
public_listener = "{}"
internal_listener = "{}"
"#,
        dir.path().join("state").display(),
        dir.path().join("run/public.sock").display(),
        dir.path().join("run/internal.sock").display()
    );
    assert_validation_issue(
        Config::from_toml_str(&stats_with_public),
        "public_listener",
        "must not configure",
    );

    // Supervisor is allowed to omit its public listener in the Phase 0 base.
    let supervisor_toml = format!(
        r#"
role = "meetings-supervisor"
state_dir = "{}"
internal_listener = "{}"
"#,
        dir.path().join("state").display(),
        dir.path().join("run/internal.sock").display()
    );
    assert!(Config::from_toml_str(&supervisor_toml).is_ok());

    // Session is internal-only like Stats.
    let session_with_public = format!(
        r#"
role = "session"
state_dir = "{}"
public_listener = "{}"
internal_listener = "{}"
"#,
        dir.path().join("state").display(),
        dir.path().join("run/public.sock").display(),
        dir.path().join("run/internal.sock").display()
    );
    assert_validation_issue(
        Config::from_toml_str(&session_with_public),
        "public_listener",
        "must not configure",
    );
}

#[test]
fn role_specific_sections_are_validated_against_role() {
    let dir = TempDir::new("role-sections");
    let state = dir.path().join("state");
    let internal = dir.path().join("run/internal.sock");

    let hub_with_wrong_section = format!(
        r#"
role = "hub"
state_dir = "{}"
public_listener = "{}"
internal_listener = "{}"
[auth]
operator_credential = {{ env = "GLUE_TEST_OPERATOR" }}
[scas]
database_path = "relative/scas.db"
"#,
        state.display(),
        dir.path().join("run/public.sock").display(),
        internal.display()
    );
    let error = Config::from_toml_str(&hub_with_wrong_section).expect_err("wrong section");
    let issues = error.issues().expect("validation issues");
    assert!(issues
        .iter()
        .any(|issue| issue.field == "scas" && issue.message.contains("not valid for role")));
    assert!(issues
        .iter()
        .any(|issue| issue.field == "scas.database_path" && issue.message.contains("absolute")));
}

#[test]
fn meeting_windows_parse_with_inclusive_end_day_and_validate_dates() {
    let dir = TempDir::new("windows");
    let base = minimal_hub_toml(dir.path());

    let valid = format!(
        r#"{base}
[[hub.meeting_windows]]
label = "Plenary week"
start = "2026-01-01"
end = "2026-01-03"

[[hub.meeting_windows]]
label = "Single day"
start = "2026-02-01"
end = "2026-02-01"

[[hub.meeting_windows]]
label = "Afternoon"
start = "2026-03-01T12:00:00"
end = "2026-03-01"

[[hub.meeting_windows]]
label = "Offset"
start = "2026-04-01T09:00:00+02:00"
end = "2026-04-01T10:00:00+02:00"
"#
    );
    let config = Config::from_toml_str(&valid).expect("valid meeting windows");
    let windows = &config.hub.expect("hub section").meeting_windows;
    assert_eq!(windows.len(), 4);
    assert!(windows.iter().all(|window| window.end_day_inclusive));
    assert_eq!(windows[0].label, "Plenary week");
    assert!(matches!(windows[0].start, WindowTime::Date(_)));
    assert!(matches!(windows[1].start, WindowTime::Date(_)));
    assert!(matches!(windows[2].start, WindowTime::LocalDateTime(_)));
    assert!(matches!(windows[3].start, WindowTime::OffsetDateTime(_)));

    // Inclusive end-day semantics: an afternoon start is inside an end date
    // only when the end day is inclusive.
    let mut exclusive = valid.clone();
    exclusive.push_str(
        r#"
[[hub.meeting_windows]]
label = "Exclusive end day"
start = "2026-05-01T12:00:00"
end = "2026-05-01"
end_day_inclusive = false
"#,
    );
    assert_validation_issue(
        Config::from_toml_str(&exclusive),
        "hub.meeting_windows[4]",
        "inclusive end date",
    );

    let start_after_end = format!(
        r#"{base}
[[hub.meeting_windows]]
label = "Backwards"
start = "2026-01-05"
end = "2026-01-03"
"#
    );
    assert_validation_issue(
        Config::from_toml_str(&start_after_end),
        "hub.meeting_windows[0]",
        "must not be after",
    );

    let offset_backwards = format!(
        r#"{base}
[[hub.meeting_windows]]
label = "Backwards offsets"
start = "2026-01-01T10:00:00+01:00"
end = "2026-01-01T08:00:00Z"
"#
    );
    assert_validation_issue(
        Config::from_toml_str(&offset_backwards),
        "hub.meeting_windows[0]",
        "must not be after",
    );

    let mixed_offsets = format!(
        r#"{base}
[[hub.meeting_windows]]
label = "Mixed"
start = "2026-01-01T10:00:00+01:00"
end = "2026-01-01T12:00:00"
"#
    );
    assert_validation_issue(
        Config::from_toml_str(&mixed_offsets),
        "hub.meeting_windows[0]",
        "cannot mix",
    );

    let empty_label = format!(
        r#"{base}
[[hub.meeting_windows]]
label = "   "
start = "2026-01-01"
end = "2026-01-02"
"#
    );
    assert_validation_issue(
        Config::from_toml_str(&empty_label),
        "hub.meeting_windows[0]",
        "label",
    );

    let bad_date = format!(
        r#"{base}
[[hub.meeting_windows]]
label = "Bad date"
start = "2026-13-40"
end = "2026-01-02"
"#
    );
    assert_parse_error(
        Config::from_toml_str(&bad_date),
        &["invalid meeting window time"],
    );

    let parsed = WindowTime::parse("2026-01-01T10:30:00.123+01:00").unwrap();
    assert_eq!(parsed.to_string(), "2026-01-01T10:30:00.123+01:00");
    assert!(WindowTime::parse("2026-01-01T10:30").is_ok());
    assert!(WindowTime::parse("not-a-date").is_err());
}

#[test]
fn meeting_windows_active_boundaries_offsets_and_inclusive_end_day() {
    fn at(raw: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(raw)
            .expect("valid test timestamp")
            .with_timezone(&Utc)
    }

    fn offset(raw: &str) -> FixedOffset {
        *DateTime::parse_from_rfc3339(raw)
            .expect("valid offset")
            .offset()
    }

    fn window(label: &str, start: &str, end: &str, inclusive: bool) -> MeetingWindow {
        MeetingWindow {
            label: label.to_owned(),
            start: WindowTime::parse(start).expect("start"),
            end: WindowTime::parse(end).expect("end"),
            end_day_inclusive: inclusive,
        }
    }

    let utc = offset("2026-01-01T00:00:00Z");
    let plus2 = offset("2026-01-01T00:00:00+02:00");
    let minus5 = offset("2026-01-01T00:00:00-05:00");
    let minus7 = offset("2026-01-01T00:00:00-07:00");

    // Date/date inclusive window covers both entire boundary days.
    let dates = window("Plenary", "2026-01-01", "2026-01-03", true);
    assert!(dates.is_active_at(at("2026-01-01T00:00:00Z"), utc));
    assert!(!dates.is_active_at(at("2025-12-31T23:59:59.999999999Z"), utc));
    assert!(dates.is_active_at(at("2026-01-03T23:59:59.999999999Z"), utc));
    assert!(!dates.is_active_at(at("2026-01-04T00:00:00Z"), utc));

    // One-day date window covers the whole day.
    let one_day = window("Single day", "2026-09-10", "2026-09-10", true);
    assert!(one_day.is_active_at(at("2026-09-10T00:00:00Z"), utc));
    assert!(one_day.is_active_at(at("2026-09-10T12:00:00Z"), utc));
    assert!(one_day.is_active_at(at("2026-09-10T23:59:59.999999999Z"), utc));
    assert!(!one_day.is_active_at(at("2026-09-11T00:00:00Z"), utc));

    // A local offset shifts UTC bounds for date-only windows.
    let shifted = window("Local date", "2026-01-01", "2026-01-01", true);
    assert!(shifted.is_active_at(at("2026-01-01T21:59:59.999999999Z"), plus2));
    assert!(!shifted.is_active_at(at("2025-12-31T21:59:59.999999999Z"), plus2));
    assert!(shifted.is_active_at(at("2026-01-01T22:00:00Z"), minus5));
    assert!(shifted.is_active_at(at("2026-01-02T04:59:59.999999999Z"), minus5));
    assert!(!shifted.is_active_at(at("2026-01-02T05:00:00Z"), minus5));
    // The same instant is evaluated with the supplied offset, not UTC.
    assert!(shifted.is_active_at(at("2026-01-01T22:00:00Z"), utc));
    assert!(!shifted.is_active_at(at("2026-01-01T22:00:00Z"), plus2));

    // end_day_inclusive=false stops at local 00:00 of the end date.
    let exclusive = window("Exclusive end", "2026-05-01", "2026-05-02", false);
    assert!(!exclusive.is_active_at(at("2026-04-30T23:59:59.999999999Z"), utc));
    assert!(exclusive.is_active_at(at("2026-05-01T00:00:00Z"), utc));
    assert!(exclusive.is_active_at(at("2026-05-01T23:59:59.999999999Z"), utc));
    assert!(exclusive.is_active_at(at("2026-05-02T00:00:00Z"), utc));
    assert!(!exclusive.is_active_at(at("2026-05-02T00:00:00.000000001Z"), utc));

    // Local/local datetimes attach the supplied local offset.
    let local_local = window(
        "Afternoon",
        "2026-06-01T08:00:00",
        "2026-06-01T10:00:00",
        true,
    );
    assert!(!local_local.is_active_at(at("2026-06-01T05:59:59.999999999Z"), plus2));
    assert!(local_local.is_active_at(at("2026-06-01T06:00:00Z"), plus2));
    assert!(local_local.is_active_at(at("2026-06-01T08:00:00Z"), plus2));
    assert!(!local_local.is_active_at(at("2026-06-01T08:00:00.000000001Z"), plus2));

    // Date/local and local/date mixed windows resolve each bound in local time.
    let date_local = window("Date to local", "2026-07-01", "2026-07-01T12:00:00", true);
    let plus1 = offset("2026-01-01T00:00:00+01:00");
    assert!(!date_local.is_active_at(at("2026-06-30T22:59:59.999999999Z"), plus1));
    assert!(date_local.is_active_at(at("2026-06-30T23:00:00Z"), plus1));
    assert!(date_local.is_active_at(at("2026-07-01T11:00:00Z"), plus1));
    assert!(!date_local.is_active_at(at("2026-07-01T11:00:00.000000001Z"), plus1));

    let local_date = window("Local to date", "2026-08-01T10:00:00", "2026-08-02", true);
    let minus3 = offset("2026-01-01T00:00:00-03:00");
    assert!(!local_date.is_active_at(at("2026-08-01T12:59:59.999999999Z"), minus3));
    assert!(local_date.is_active_at(at("2026-08-01T13:00:00Z"), minus3));
    assert!(local_date.is_active_at(at("2026-08-03T02:59:59.999999999Z"), minus3));
    assert!(!local_date.is_active_at(at("2026-08-03T03:00:00Z"), minus3));

    // Offset-aware bounds compare as exact instants using their own offsets.
    let offset_window = window(
        "Offset aware",
        "2026-04-01T09:00:00+02:00",
        "2026-04-01T01:00:00-07:00",
        true,
    );
    assert!(!offset_window.is_active_at(at("2026-04-01T06:59:59.999999999Z"), utc));
    assert!(offset_window.is_active_at(at("2026-04-01T07:00:00Z"), utc));
    assert!(offset_window.is_active_at(at("2026-04-01T08:00:00Z"), minus7));
    assert!(!offset_window.is_active_at(at("2026-04-01T08:00:00.000000001Z"), plus2));

    // `is_active` uses UTC in this workspace (clock feature unavailable).
    let wide = window("Wide", "2000-01-01", "2999-12-31", true);
    assert!(wide.is_active(at("2026-12-23T12:00:00Z")));
    assert!(!dates.is_active(at("2026-12-23T12:00:00Z")));
}

#[test]
fn hub_scas_public_url_is_optional_and_validated() {
    let base = |extra: &str| {
        format!(
            r#"role = "hub"
state_dir = "/tmp/glue-hub-state"
public_listener = "/tmp/glue-hub-public.sock"
internal_listener = "/tmp/glue-hub-internal.sock"

[auth]
operator_credential = {{ env = "GLUE_OPERATOR_TOKEN" }}
{extra}
"#
        )
    };

    let without = Config::from_toml_str(&base("")).expect("valid without URL");
    assert!(without
        .hub
        .as_ref()
        .is_none_or(|hub| hub.scas_public_url.is_none()));

    for valid in [
        "https://scas.example/",
        "http://127.0.0.1:8080/scas",
        "/scas",
        "/",
    ] {
        let config = Config::from_toml_str(&base(&format!("[hub]\nscas_public_url = {valid:?}\n")))
            .unwrap_or_else(|error| panic!("expected valid scas_public_url {valid:?}: {error}"));
        assert_eq!(
            config.hub.expect("hub section").scas_public_url.as_deref(),
            Some(valid)
        );
    }

    for invalid in [
        "",
        "relative/path",
        "//evil.example",
        "/scas/../evil",
        "ftp://scas.example",
        "https://",
        "https://exa mple",
    ] {
        let error =
            Config::from_toml_str(&base(&format!("[hub]\nscas_public_url = {invalid:?}\n")))
                .expect_err("expected invalid scas_public_url");
        let issues = error.issues().expect("validation issues");
        assert!(
            issues
                .iter()
                .any(|issue| issue.field == "hub.scas_public_url"),
            "missing hub.scas_public_url issue for {invalid:?}: {issues:?}"
        );
    }
}

fn minimal_sa3_toml(root: &Path, sa3_section: &str) -> String {
    format!(
        r#"
role = "sa3"
state_dir = "{}"
public_listener = "{}"
internal_listener = "{}"

[auth]
operator_credential = {{ env = "GLUE_TEST_OPERATOR" }}

{sa3_section}
"#,
        root.join("state").display(),
        root.join("run/public.sock").display(),
        root.join("run/internal.sock").display()
    )
}

#[test]
fn sa3_config_is_optional_and_existing_paths_still_work() {
    let dir = TempDir::new("sa3-defaults");

    let without_section = minimal_sa3_toml(dir.path(), "");
    let config = Config::from_toml_str(&without_section).expect("sa3 config without section");
    assert_eq!(config.role, Role::Sa3);
    assert!(config.sa3.is_none());

    let workbooks = dir.path().join("custom-workbooks");
    let downloads = dir.path().join("custom-downloads");
    let paths_only = format!(
        "[sa3]\nworkbooks_dir = \"{}\"\ndownloads_dir = \"{}\"\n",
        workbooks.display(),
        downloads.display()
    );
    let config = Config::from_toml_str(&minimal_sa3_toml(dir.path(), &paths_only))
        .expect("sa3 config with only path overrides");
    let sa3 = config.sa3.expect("sa3 section");
    assert_eq!(sa3.workbooks_dir, Some(workbooks));
    assert_eq!(sa3.downloads_dir, Some(downloads));
    assert_eq!(sa3.ftp_server, None);
    assert_eq!(sa3.ftp_port, None);
    assert_eq!(sa3.base_path, None);
    assert_eq!(sa3.sync_path, None);
    assert_eq!(sa3.my_company, None);
    assert_eq!(sa3.timeout_secs, None);
}

#[test]
fn sa3_config_parses_all_optional_archive_and_client_settings() {
    let dir = TempDir::new("sa3-settings");
    let section = r#"
[sa3]
ftp_server = "ftp.example.org"
ftp_port = 2121
base_path = "/tsg_sa/WG3_Security/"
sync_path = "/Meetings_3GPP_SYNC/SA3"
my_company = "Example Corp"
timeout_secs = 45
"#;
    let config = Config::from_toml_str(&minimal_sa3_toml(dir.path(), section))
        .expect("valid sa3 archive settings");
    let sa3 = config.sa3.expect("sa3 section");
    assert_eq!(sa3.ftp_server.as_deref(), Some("ftp.example.org"));
    assert_eq!(sa3.ftp_port, Some(2121));
    assert_eq!(sa3.base_path.as_deref(), Some("/tsg_sa/WG3_Security/"));
    assert_eq!(sa3.sync_path.as_deref(), Some("/Meetings_3GPP_SYNC/SA3"));
    assert_eq!(sa3.my_company.as_deref(), Some("Example Corp"));
    assert_eq!(sa3.timeout_secs, Some(45));
}

#[test]
fn sa3_config_rejects_invalid_archive_and_client_settings() {
    let dir = TempDir::new("sa3-invalid");

    for (section, field, needle) in [
        ("[sa3]\nftp_server = \"\"\n", "sa3.ftp_server", "empty"),
        (
            "[sa3]\nftp_server = \"ftp example.org\"\n",
            "sa3.ftp_server",
            "whitespace",
        ),
        (
            "[sa3]\nftp_server = \"ftp.example.org/path\"\n",
            "sa3.ftp_server",
            "path separators",
        ),
        ("[sa3]\nftp_port = 0\n", "sa3.ftp_port", "zero"),
        ("[sa3]\nbase_path = \"\"\n", "sa3.base_path", "empty"),
        (
            "[sa3]\nbase_path = \"tsg_sa/WG3_Security\"\n",
            "sa3.base_path",
            "start with `/`",
        ),
        (
            "[sa3]\nbase_path = \"/tsg_sa/../secret\"\n",
            "sa3.base_path",
            "`..`",
        ),
        (
            "[sa3]\nbase_path = \"/tsg_sa/WG3 Security\"\n",
            "sa3.base_path",
            "whitespace",
        ),
        ("[sa3]\nsync_path = \"\"\n", "sa3.sync_path", "empty"),
        (
            "[sa3]\nsync_path = \"Meetings_3GPP_SYNC/SA3\"\n",
            "sa3.sync_path",
            "start with `/`",
        ),
        (
            "[sa3]\nsync_path = \"/Meetings/../SA3\"\n",
            "sa3.sync_path",
            "`..`",
        ),
        (
            "[sa3]\nsync_path = \"/Meetings SA3\"\n",
            "sa3.sync_path",
            "whitespace",
        ),
        ("[sa3]\nmy_company = \"   \"\n", "sa3.my_company", "empty"),
        (
            "[sa3]\ntimeout_secs = 0\n",
            "sa3.timeout_secs",
            "greater than zero",
        ),
        (
            "[sa3]\nworkbooks_dir = \"relative/workbooks\"\n",
            "sa3.workbooks_dir",
            "absolute",
        ),
    ] {
        assert_validation_issue(
            Config::from_toml_str(&minimal_sa3_toml(dir.path(), section)),
            field,
            needle,
        );
    }

    let unknown = minimal_sa3_toml(dir.path(), "[sa3]\nunknown_setting = 1\n");
    assert_parse_error(
        Config::from_toml_str(&unknown),
        &["unknown field", "unknown_setting"],
    );
}

fn meetings_role_toml(root: &Path, role: Role, meetings_section: &str) -> String {
    format!(
        r#"
role = "{}"
state_dir = "{}"
internal_listener = "{}"

{meetings_section}
"#,
        role.as_str(),
        root.join("state").display(),
        root.join("run/internal.sock").display()
    )
}

#[test]
fn meetings_config_defaults_and_canonical_paths() {
    let dir = TempDir::new("meetings-defaults");
    let state = dir.path().join("state");

    let without_section = Config::from_toml_str(&meetings_role_toml(
        dir.path(),
        Role::MeetingsSupervisor,
        "",
    ))
    .expect("supervisor config without [meetings]");
    assert!(without_section.meetings.is_none());
    let expected = MeetingsPaths {
        state_dir: state.clone(),
        sessions_dir: state.join("sessions"),
        mail_store_dir: state.join("mail"),
        registry_path: state.join("registry.sqlite"),
        trash_dir: state.join("trash"),
        logs_dir: state.join("logs"),
        locks_dir: state.join("locks"),
    };
    assert_eq!(MeetingsPaths::from_config(&without_section), expected);
    assert_eq!(MeetingsPaths::from_state_dir(&state), expected);
    assert_eq!(MeetingsConfig::default().resolve_paths(&state), expected);

    let empty_section = Config::from_toml_str(&meetings_role_toml(
        dir.path(),
        Role::MeetingsSupervisor,
        "[meetings]\n",
    ))
    .expect("supervisor config with empty [meetings]");
    let meetings = empty_section.meetings.as_ref().expect("meetings section");
    assert_eq!(meetings, &MeetingsConfig::default());
    assert_eq!(MeetingsPaths::from_config(&empty_section), expected);

    let session_without_section =
        Config::from_toml_str(&meetings_role_toml(dir.path(), Role::Session, ""))
            .expect("session config without [meetings]");
    assert_eq!(
        MeetingsPaths::from_config(&session_without_section),
        expected
    );

    assert_eq!(DEFAULT_MAX_SESSIONS, 32);
    assert_eq!(DEFAULT_RESTART_BACKOFF_BASE_SECS, 2);
    assert_eq!(DEFAULT_RESTART_BACKOFF_MAX_SECS, 300);
    assert_eq!(DEFAULT_MAX_RESTART_ATTEMPTS, 8);
    assert_eq!(DEFAULT_HEALTH_CHECK_INTERVAL_SECS, 10);
    assert_eq!(DEFAULT_MAIL_SCAN_INTERVAL_SECS, 300);
    assert_eq!(DEFAULT_GATEWAY_MAX_REQUEST_BYTES, 1024 * 1024);
}

#[test]
fn meetings_config_parses_all_optional_fields_and_redacts_credential_hash() {
    let dir = TempDir::new("meetings-full");
    let state = dir.path().join("state");
    let sessions_dir = dir.path().join("custom/sessions");
    let mail_store_dir = dir.path().join("custom/mail");
    let registry_path = dir.path().join("custom/registry.sqlite");
    let trash_dir = dir.path().join("custom/trash");
    let logs_dir = dir.path().join("custom/logs");
    let locks_dir = dir.path().join("custom/locks");
    let supervisor_socket = dir.path().join("run/supervisor.sock");
    let supervisor_mail_socket = dir.path().join("run/supervisor-mail.sock");
    let credential_hash = "argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHQ$c29tZWhhc2g";

    let section = format!(
        r#"
[meetings]
sessions_dir = "{}"
mail_store_dir = "{}"
registry_path = "{}"
trash_dir = "{}"
logs_dir = "{}"
locks_dir = "{}"
max_sessions = 12
restart_backoff_base_secs = 3
restart_backoff_max_secs = 60
max_restart_attempts = 5
health_check_interval_secs = 15
mail_scan_interval_secs = 120
gateway_max_request_bytes = 2097152
session_id = "SA3#901"
session_slug = "sa3-901"
session_prefix = "/sa3-901"
credential_hash = "{}"
supervisor_socket = "{}"
supervisor_mail_socket = "{}"
"#,
        sessions_dir.display(),
        mail_store_dir.display(),
        registry_path.display(),
        trash_dir.display(),
        logs_dir.display(),
        locks_dir.display(),
        credential_hash,
        supervisor_socket.display(),
        supervisor_mail_socket.display()
    );

    let config = Config::from_toml_str(&meetings_role_toml(dir.path(), Role::Session, &section))
        .expect("valid full session [meetings] config");
    assert_eq!(config.role, Role::Session);
    let meetings = config.meetings.as_ref().expect("meetings section");
    assert_eq!(meetings.sessions_dir.as_ref(), Some(&sessions_dir));
    assert_eq!(meetings.mail_store_dir.as_ref(), Some(&mail_store_dir));
    assert_eq!(meetings.registry_path.as_ref(), Some(&registry_path));
    assert_eq!(meetings.trash_dir.as_ref(), Some(&trash_dir));
    assert_eq!(meetings.logs_dir.as_ref(), Some(&logs_dir));
    assert_eq!(meetings.locks_dir.as_ref(), Some(&locks_dir));
    assert_eq!(meetings.max_sessions, Some(12));
    assert_eq!(meetings.restart_backoff_base_secs, Some(3));
    assert_eq!(meetings.restart_backoff_max_secs, Some(60));
    assert_eq!(meetings.max_restart_attempts, Some(5));
    assert_eq!(meetings.health_check_interval_secs, Some(15));
    assert_eq!(meetings.mail_scan_interval_secs, Some(120));
    assert_eq!(meetings.gateway_max_request_bytes, Some(2_097_152));
    assert_eq!(meetings.session_id.as_deref(), Some("SA3#901"));
    assert_eq!(meetings.session_slug.as_deref(), Some("sa3-901"));
    assert_eq!(meetings.session_prefix.as_deref(), Some("/sa3-901"));
    assert_eq!(meetings.credential_hash.as_deref(), Some(credential_hash));
    assert_eq!(
        meetings.supervisor_socket.as_ref(),
        Some(&supervisor_socket)
    );
    assert_eq!(
        meetings.supervisor_mail_socket.as_ref(),
        Some(&supervisor_mail_socket)
    );

    let paths = MeetingsPaths::from_config(&config);
    assert_eq!(paths.state_dir, state);
    assert_eq!(paths.sessions_dir, sessions_dir);
    assert_eq!(paths.mail_store_dir, mail_store_dir);
    assert_eq!(paths.registry_path, registry_path);
    assert_eq!(paths.trash_dir, trash_dir);
    assert_eq!(paths.logs_dir, logs_dir);
    assert_eq!(paths.locks_dir, locks_dir);

    // The credential hash is never rendered in Debug output.
    let config_debug = format!("{config:?}");
    assert!(!config_debug.contains(credential_hash));
    assert!(config_debug.contains("<redacted>"));
    let meetings_debug = format!("{meetings:?}");
    assert!(!meetings_debug.contains(credential_hash));
    assert!(meetings_debug.contains("<redacted>"));

    // The same full [meetings] section is valid for the supervisor role.
    let supervisor = Config::from_toml_str(&meetings_role_toml(
        dir.path(),
        Role::MeetingsSupervisor,
        &section,
    ))
    .expect("valid full supervisor [meetings] config");
    assert_eq!(supervisor.meetings, config.meetings);
}

#[test]
fn meetings_paths_apply_individual_overrides() {
    let dir = TempDir::new("meetings-overrides");
    let state = dir.path().join("state");
    let trash_dir = dir.path().join("custom-trash");
    let locks_dir = dir.path().join("custom-locks");
    let section = format!(
        "[meetings]\ntrash_dir = \"{}\"\nlocks_dir = \"{}\"\n",
        trash_dir.display(),
        locks_dir.display()
    );
    let config = Config::from_toml_str(&meetings_role_toml(
        dir.path(),
        Role::MeetingsSupervisor,
        &section,
    ))
    .expect("valid partial path overrides");
    let paths = MeetingsPaths::from_config(&config);
    assert_eq!(paths.state_dir, state);
    assert_eq!(paths.sessions_dir, state.join("sessions"));
    assert_eq!(paths.mail_store_dir, state.join("mail"));
    assert_eq!(paths.registry_path, state.join("registry.sqlite"));
    assert_eq!(paths.trash_dir, trash_dir);
    assert_eq!(paths.logs_dir, state.join("logs"));
    assert_eq!(paths.locks_dir, locks_dir);
}

#[test]
fn meetings_config_rejects_invalid_values() {
    let dir = TempDir::new("meetings-invalid");
    let long_id = "a".repeat(MAX_SESSION_ID_BYTES + 1);
    let long_slug = "a".repeat(MAX_SESSION_SLUG_BYTES + 1);
    let long_hash = "a".repeat(MAX_CREDENTIAL_HASH_BYTES + 1);

    let cases: Vec<(String, &str, &str)> = vec![
        (
            "[meetings]\nmax_sessions = 0\n".to_owned(),
            "meetings.max_sessions",
            "greater than zero",
        ),
        (
            "[meetings]\nrestart_backoff_base_secs = 0\n".to_owned(),
            "meetings.restart_backoff_base_secs",
            "greater than zero",
        ),
        (
            "[meetings]\nrestart_backoff_max_secs = 0\n".to_owned(),
            "meetings.restart_backoff_max_secs",
            "greater than zero",
        ),
        (
            "[meetings]\nrestart_backoff_base_secs = 10\nrestart_backoff_max_secs = 5\n".to_owned(),
            "meetings.restart_backoff_max_secs",
            "greater than or equal",
        ),
        (
            "[meetings]\nrestart_backoff_base_secs = 500\n".to_owned(),
            "meetings.restart_backoff_max_secs",
            "greater than or equal",
        ),
        (
            "[meetings]\nmax_restart_attempts = 0\n".to_owned(),
            "meetings.max_restart_attempts",
            "greater than zero",
        ),
        (
            "[meetings]\nhealth_check_interval_secs = 0\n".to_owned(),
            "meetings.health_check_interval_secs",
            "greater than zero",
        ),
        (
            "[meetings]\nmail_scan_interval_secs = 0\n".to_owned(),
            "meetings.mail_scan_interval_secs",
            "greater than zero",
        ),
        (
            "[meetings]\ngateway_max_request_bytes = 0\n".to_owned(),
            "meetings.gateway_max_request_bytes",
            "greater than zero",
        ),
        (
            "[meetings]\nsession_id = \"\"\n".to_owned(),
            "meetings.session_id",
            "empty",
        ),
        (
            "[meetings]\nsession_id = \"SA3/901\"\n".to_owned(),
            "meetings.session_id",
            "only ASCII",
        ),
        (
            "[meetings]\nsession_id = \"SA3 901\"\n".to_owned(),
            "meetings.session_id",
            "only ASCII",
        ),
        (
            "[meetings]\nsession_id = \"SA3.901\"\n".to_owned(),
            "meetings.session_id",
            "only ASCII",
        ),
        (
            "[meetings]\nsession_id = \"bad\\u0007id\"\n".to_owned(),
            "meetings.session_id",
            "only ASCII",
        ),
        (
            format!("[meetings]\nsession_id = \"{long_id}\"\n"),
            "meetings.session_id",
            "at most",
        ),
        (
            "[meetings]\nsession_slug = \"\"\n".to_owned(),
            "meetings.session_slug",
            "empty",
        ),
        (
            "[meetings]\nsession_slug = \"sa3/901\"\n".to_owned(),
            "meetings.session_slug",
            "only ASCII",
        ),
        (
            "[meetings]\nsession_slug = \"sa3 901\"\n".to_owned(),
            "meetings.session_slug",
            "only ASCII",
        ),
        (
            "[meetings]\nsession_slug = \"sa3#901\"\n".to_owned(),
            "meetings.session_slug",
            "only ASCII",
        ),
        (
            "[meetings]\nsession_slug = \"sa3.901\"\n".to_owned(),
            "meetings.session_slug",
            "only ASCII",
        ),
        (
            format!("[meetings]\nsession_slug = \"{long_slug}\"\n"),
            "meetings.session_slug",
            "at most",
        ),
        (
            "[meetings]\nsession_prefix = \"\"\n".to_owned(),
            "meetings.session_prefix",
            "empty",
        ),
        (
            "[meetings]\nsession_prefix = \"sa3-901\"\n".to_owned(),
            "meetings.session_prefix",
            "start with `/`",
        ),
        (
            "[meetings]\nsession_prefix = \"/\"\n".to_owned(),
            "meetings.session_prefix",
            "single path segment",
        ),
        (
            "[meetings]\nsession_prefix = \"//sa3-901\"\n".to_owned(),
            "meetings.session_prefix",
            "single path segment",
        ),
        (
            "[meetings]\nsession_prefix = \"/sa3/901\"\n".to_owned(),
            "meetings.session_prefix",
            "single path segment",
        ),
        (
            "[meetings]\nsession_prefix = \"/../sa3\"\n".to_owned(),
            "meetings.session_prefix",
            "single path segment",
        ),
        (
            "[meetings]\nsession_prefix = \"/..\"\n".to_owned(),
            "meetings.session_prefix",
            "only ASCII",
        ),
        (
            "[meetings]\nsession_prefix = \"/sa3.901\"\n".to_owned(),
            "meetings.session_prefix",
            "only ASCII",
        ),
        (
            "[meetings]\nsession_prefix = \"/sa3 901\"\n".to_owned(),
            "meetings.session_prefix",
            "only ASCII",
        ),
        (
            "[meetings]\nsession_prefix = \"/sa3\\u0007\"\n".to_owned(),
            "meetings.session_prefix",
            "only ASCII",
        ),
        (
            format!("[meetings]\nsession_prefix = \"/{long_slug}\"\n"),
            "meetings.session_prefix",
            "at most",
        ),
        (
            "[meetings]\ncredential_hash = \"\"\n".to_owned(),
            "meetings.credential_hash",
            "empty",
        ),
        (
            "[meetings]\ncredential_hash = \"hash with space\"\n".to_owned(),
            "meetings.credential_hash",
            "whitespace or control",
        ),
        (
            "[meetings]\ncredential_hash = \"hash\\u0007value\"\n".to_owned(),
            "meetings.credential_hash",
            "whitespace or control",
        ),
        (
            format!("[meetings]\ncredential_hash = \"{long_hash}\"\n"),
            "meetings.credential_hash",
            "at most",
        ),
        (
            "[meetings]\nsupervisor_socket = \"\"\n".to_owned(),
            "meetings.supervisor_socket",
            "empty",
        ),
        (
            "[meetings]\nsupervisor_socket = \"run/supervisor.sock\"\n".to_owned(),
            "meetings.supervisor_socket",
            "absolute",
        ),
        (
            "[meetings]\nsupervisor_socket = \"127.0.0.1:7000\"\n".to_owned(),
            "meetings.supervisor_socket",
            "absolute",
        ),
        (
            "[meetings]\nsupervisor_socket = \"/tmp/../supervisor.sock\"\n".to_owned(),
            "meetings.supervisor_socket",
            "`..`",
        ),
        (
            "[meetings]\nsupervisor_mail_socket = \"\"\n".to_owned(),
            "meetings.supervisor_mail_socket",
            "empty",
        ),
        (
            "[meetings]\nsupervisor_mail_socket = \"run/mail.sock\"\n".to_owned(),
            "meetings.supervisor_mail_socket",
            "absolute",
        ),
        (
            "[meetings]\nsupervisor_mail_socket = \"127.0.0.1:7001\"\n".to_owned(),
            "meetings.supervisor_mail_socket",
            "absolute",
        ),
        (
            "[meetings]\nsupervisor_mail_socket = \"/tmp/../mail.sock\"\n".to_owned(),
            "meetings.supervisor_mail_socket",
            "`..`",
        ),
        (
            "[meetings]\ntrash_dir = \"relative/trash\"\n".to_owned(),
            "meetings.trash_dir",
            "absolute",
        ),
        (
            "[meetings]\nlogs_dir = \"relative/logs\"\n".to_owned(),
            "meetings.logs_dir",
            "absolute",
        ),
        (
            "[meetings]\nlocks_dir = \"relative/locks\"\n".to_owned(),
            "meetings.locks_dir",
            "absolute",
        ),
        (
            "[meetings]\ntrash_dir = \"/tmp/../trash\"\n".to_owned(),
            "meetings.trash_dir",
            "`..`",
        ),
    ];

    for (section, field, needle) in cases {
        let toml = meetings_role_toml(dir.path(), Role::MeetingsSupervisor, &section);
        let result = Config::from_toml_str(&toml);
        assert_validation_issue(result, field, needle);
    }

    for section in [
        "[meetings]\nmax_sessions = -1\n",
        "[meetings]\nrestart_backoff_base_secs = -1\n",
        "[meetings]\nrestart_backoff_max_secs = -1\n",
        "[meetings]\nmax_restart_attempts = -1\n",
        "[meetings]\nhealth_check_interval_secs = -1\n",
        "[meetings]\nmail_scan_interval_secs = -1\n",
        "[meetings]\ngateway_max_request_bytes = -1\n",
    ] {
        let toml = meetings_role_toml(dir.path(), Role::MeetingsSupervisor, section);
        assert_parse_error(Config::from_toml_str(&toml), &[]);
    }

    let unknown = "[meetings]\nunknown_setting = 1\n";
    assert_parse_error(
        Config::from_toml_str(&meetings_role_toml(
            dir.path(),
            Role::MeetingsSupervisor,
            unknown,
        )),
        &["unknown field", "unknown_setting"],
    );
}

#[test]
fn hub_mirko_public_url_and_supervisor_peer_are_optional_and_validated() {
    let dir = TempDir::new("hub-mirko");
    let base = minimal_hub_toml(dir.path());

    let without = Config::from_toml_str(&base).expect("valid hub config without mirko URL");
    assert!(without
        .hub
        .as_ref()
        .is_none_or(|hub| hub.mirko_public_url.is_none()));
    assert!(HubConfig::default().supervisor_socket().is_none());

    for valid in [
        "https://mirko.example/",
        "http://127.0.0.1:8080/mirko",
        "/mirko",
        "/",
    ] {
        let config =
            Config::from_toml_str(&format!("{base}\n[hub]\nmirko_public_url = {valid:?}\n"))
                .unwrap_or_else(|error| {
                    panic!("expected valid mirko_public_url {valid:?}: {error}")
                });
        let hub = config.hub.expect("hub section");
        assert_eq!(hub.mirko_public_url.as_deref(), Some(valid));
        assert_eq!(hub.supervisor_socket(), None);
    }

    for invalid in [
        "",
        "relative/path",
        "//evil.example",
        "/mirko/../evil",
        "ftp://mirko.example",
        "https://",
        "https://mir ko.example",
    ] {
        let error =
            Config::from_toml_str(&format!("{base}\n[hub]\nmirko_public_url = {invalid:?}\n"))
                .expect_err("expected invalid mirko_public_url");
        let issues = error.issues().expect("validation issues");
        assert!(
            issues
                .iter()
                .any(|issue| issue.field == "hub.mirko_public_url"),
            "missing hub.mirko_public_url issue for {invalid:?}: {issues:?}"
        );
    }

    let supervisor_socket = dir.path().join("run/supervisor.sock");
    let with_peer = format!(
        "{base}\n[hub]\nmirko_public_url = \"/mirko\"\n[hub.peers]\nsupervisor = \"{}\"\n",
        supervisor_socket.display()
    );
    let config = Config::from_toml_str(&with_peer).expect("valid hub supervisor peer");
    let hub = config.hub.expect("hub section");
    assert_eq!(hub.supervisor_socket(), Some(&supervisor_socket));

    let with_other_peer = format!(
        "{base}\n[hub.peers]\nspecs = \"{}\"\n",
        dir.path().join("run/specs.sock").display()
    );
    let config = Config::from_toml_str(&with_other_peer).expect("valid hub other peer");
    assert_eq!(config.hub.expect("hub section").supervisor_socket(), None);
}

fn hub_extra_toml(root: &Path, extra: &str) -> String {
    format!("{}\n{extra}", minimal_hub_toml(root))
}

#[test]
fn hub_extended_sections_parse_full_config() {
    let dir = TempDir::new("hub-extended-full");
    let contents = hub_extra_toml(
        dir.path(),
        r#"
[[hub.apps]]
name = "Spec Butler"
url = "https://butler.example"
description = "Search the 3GPP specification PDF archive"
category = "Specifications"
icon = "logos/spec-butler.svg"
health_url = "https://butler.example/healthz"
status_url = "/butler/api/status"

[[hub.apps]]
name = "Mirko"
url = "http://127.0.0.1:8000"

[hub.watchlist]
specs = ["33.128", "33128"]
scas = ["33.511"]
kinds = ["spec_added", "scas-update.v1"]

[hub.notify]
enabled = true
host = "mail.example"
port = 465
starttls = false
ssl = true
username = "hub@example"
password_file = "/run/secrets/hub_mail_password"
password_env = "HUB_SMTP_PASSWORD"
sender = "3GPP Hub <hub@example>"
recipients = ["ops@example", "ben@example"]
subject_prefix = "[3GPP Hub]"

[hub.jobs.scas_update]
description = "Rebuild SCAS"
type = "scas"
schedule = "daily"
operation = "ais_report_update"
run_etsi = true
latest_only = true
refresh_verzeichnisse = true
timeout = 1800

[hub.jobs.spec_metadata]
description = "Refresh catalog"
type = "command"
schedule = "daily"
command = ["/usr/bin/python3", "/opt/script.py", "--all"]
cwd = "/opt/butler"
timeout = 900

[hub.jobs.spec_metadata.env]
PYTHONPATH = "/opt/lib"
LANG = "C.UTF-8"

[hub.actions.rebuild_scas]
label = "Rebuild SCAS"
description = "Run the SCAS update job"
type = "job"
job = "scas_update"
confirm = true
timeout = 1200

[hub.actions.run_script]
label = "Run script"
description = "Run a fixed argv"
type = "command"
command = ["/usr/bin/python3", "/opt/script.py"]
cwd = "/opt/butler"
timeout = 300

[hub.actions.run_script.env]
MODE = "full"

[hub.actions.fetch_text]
label = "Fetch text"
type = "http"
url = "https://butler.example/api/fetch"
method = "post"
body = "raw"
timeout = 60
headers = { "Content-Type" = "text/plain" }

[hub.actions.fetch_json]
type = "http"
url = "http://127.0.0.1:9000/api"
json = { documents = ["33.128"], limit = 2 }
"#,
    );

    let config = Config::from_toml_str(&contents).expect("valid full extended hub config");
    let hub = config.hub.expect("hub section");

    assert_eq!(
        hub.apps,
        vec![
            HubApp {
                name: "Spec Butler".to_owned(),
                url: "https://butler.example".to_owned(),
                description: "Search the 3GPP specification PDF archive".to_owned(),
                category: "Specifications".to_owned(),
                icon: "logos/spec-butler.svg".to_owned(),
                health_url: Some("https://butler.example/healthz".to_owned()),
                status_url: Some("/butler/api/status".to_owned()),
            },
            HubApp {
                name: "Mirko".to_owned(),
                url: "http://127.0.0.1:8000".to_owned(),
                description: String::new(),
                category: String::new(),
                icon: String::new(),
                health_url: None,
                status_url: None,
            },
        ]
    );
    assert_eq!(
        hub.watchlist,
        HubWatchlist {
            specs: vec!["33.128".to_owned(), "33128".to_owned()],
            scas: vec!["33.511".to_owned()],
            kinds: vec!["spec_added".to_owned(), "scas-update.v1".to_owned()],
        }
    );
    assert_eq!(
        hub.notify,
        HubNotifyConfig {
            enabled: true,
            host: "mail.example".to_owned(),
            port: 465,
            starttls: false,
            ssl: true,
            username: "hub@example".to_owned(),
            password_file: Some(PathBuf::from("/run/secrets/hub_mail_password")),
            password_env: Some("HUB_SMTP_PASSWORD".to_owned()),
            sender: "3GPP Hub <hub@example>".to_owned(),
            recipients: vec!["ops@example".to_owned(), "ben@example".to_owned()],
            subject_prefix: "[3GPP Hub]".to_owned(),
        }
    );

    assert_eq!(hub.jobs.len(), 2);
    let scas = hub.jobs.get("scas_update").expect("scas job");
    assert_eq!(
        scas,
        &HubJob {
            description: "Rebuild SCAS".to_owned(),
            kind: HubJobType::Scas,
            schedule: HubSchedule::Daily,
            command: Vec::new(),
            cwd: None,
            env: BTreeMap::new(),
            timeout: 1800,
            operation: Some(HubJobOperation::AisReportUpdate),
            run_etsi: true,
            latest_only: Some(true),
            refresh_verzeichnisse: true,
            documents: Vec::new(),
            purge: None,
            prefer_pdf: None,
            force: None,
            dry_run: None,
        }
    );
    let command_job = hub.jobs.get("spec_metadata").expect("command job");
    assert_eq!(command_job.description, "Refresh catalog");
    assert_eq!(command_job.kind, HubJobType::Command);
    assert_eq!(command_job.schedule, HubSchedule::Daily);
    assert_eq!(
        command_job.command,
        vec![
            "/usr/bin/python3".to_owned(),
            "/opt/script.py".to_owned(),
            "--all".to_owned()
        ]
    );
    assert_eq!(command_job.cwd, Some(PathBuf::from("/opt/butler")));
    assert_eq!(command_job.env.len(), 2);
    assert_eq!(
        command_job.env.get("PYTHONPATH").map(String::as_str),
        Some("/opt/lib")
    );
    assert_eq!(
        command_job.env.get("LANG").map(String::as_str),
        Some("C.UTF-8")
    );
    assert_eq!(command_job.timeout, 900);
    assert_eq!(command_job.operation, None);
    assert_eq!(command_job.scas_operation(), HubScasOperation::Update);
    assert_eq!(command_job.specs_operation(), HubSpecsOperation::Sync);
    assert!(!command_job.run_etsi);
    assert_eq!(command_job.latest_only, None);
    assert!(!command_job.refresh_verzeichnisse);
    assert!(command_job.documents.is_empty());
    assert_eq!(command_job.purge, None);
    assert_eq!(command_job.prefer_pdf, None);
    assert_eq!(command_job.force, None);
    assert_eq!(command_job.dry_run, None);

    assert_eq!(hub.actions.len(), 4);
    let job_action = hub.actions.get("rebuild_scas").expect("job action");
    assert_eq!(job_action.label, "Rebuild SCAS");
    assert_eq!(job_action.description, "Run the SCAS update job");
    assert_eq!(job_action.kind, HubActionType::Job);
    assert!(job_action.confirm);
    assert_eq!(job_action.timeout, 1200);
    assert_eq!(job_action.job.as_deref(), Some("scas_update"));
    assert!(job_action.command.is_empty());
    assert_eq!(job_action.cwd, None);
    assert!(job_action.env.is_empty());
    assert_eq!(job_action.url, "");
    assert_eq!(job_action.method, "POST");
    assert_eq!(job_action.body, "");
    assert_eq!(job_action.json, None);
    assert!(job_action.headers.is_empty());

    let command_action = hub.actions.get("run_script").expect("command action");
    assert_eq!(command_action.label, "Run script");
    assert_eq!(command_action.description, "Run a fixed argv");
    assert_eq!(command_action.kind, HubActionType::Command);
    assert!(!command_action.confirm);
    assert_eq!(command_action.timeout, 300);
    assert_eq!(command_action.job, None);
    assert_eq!(
        command_action.command,
        vec!["/usr/bin/python3".to_owned(), "/opt/script.py".to_owned()]
    );
    assert_eq!(command_action.cwd, Some(PathBuf::from("/opt/butler")));
    assert_eq!(
        command_action.env.get("MODE").map(String::as_str),
        Some("full")
    );
    assert_eq!(command_action.url, "");
    assert_eq!(command_action.method, "POST");
    assert_eq!(command_action.body, "");
    assert_eq!(command_action.json, None);
    assert!(command_action.headers.is_empty());

    let text_action = hub.actions.get("fetch_text").expect("http text action");
    assert_eq!(text_action.label, "Fetch text");
    assert_eq!(text_action.description, "");
    assert_eq!(text_action.kind, HubActionType::Http);
    assert!(!text_action.confirm);
    assert_eq!(text_action.timeout, 60);
    assert_eq!(text_action.job, None);
    assert!(text_action.command.is_empty());
    assert_eq!(text_action.cwd, None);
    assert!(text_action.env.is_empty());
    assert_eq!(text_action.url, "https://butler.example/api/fetch");
    assert_eq!(text_action.method, "post");
    assert_eq!(text_action.body, "raw");
    assert_eq!(text_action.json, None);
    assert_eq!(
        text_action.headers.get("Content-Type").map(String::as_str),
        Some("text/plain")
    );
    assert_eq!(text_action.headers.len(), 1);

    let json_action = hub.actions.get("fetch_json").expect("http json action");
    assert_eq!(json_action.label, "");
    assert_eq!(json_action.description, "");
    assert_eq!(json_action.kind, HubActionType::Http);
    assert!(!json_action.confirm);
    assert_eq!(json_action.timeout, DEFAULT_HUB_JOB_TIMEOUT_SECS);
    assert_eq!(json_action.job, None);
    assert!(json_action.command.is_empty());
    assert_eq!(json_action.cwd, None);
    assert!(json_action.env.is_empty());
    assert_eq!(json_action.url, "http://127.0.0.1:9000/api");
    assert_eq!(json_action.method, "POST");
    assert_eq!(json_action.body, "");
    assert_eq!(
        json_action.json,
        Some(serde_json::json!({ "documents": ["33.128"], "limit": 2 }))
    );
    assert!(json_action.headers.is_empty());
}

#[test]
fn hub_extended_sections_default_when_empty() {
    let dir = TempDir::new("hub-extended-defaults");
    let contents = hub_extra_toml(dir.path(), "[hub]\n");
    let config = Config::from_toml_str(&contents).expect("valid empty hub section");
    let hub = config.hub.expect("hub section");

    assert!(hub.meeting_windows.is_empty());
    assert!(hub.peers.is_empty());
    assert_eq!(hub.scas_public_url, None);
    assert_eq!(hub.mirko_public_url, None);
    assert!(hub.apps.is_empty());
    assert_eq!(hub.watchlist, HubWatchlist::default());
    assert_eq!(hub.notify, HubNotifyConfig::default());
    assert!(hub.jobs.is_empty());
    assert!(hub.actions.is_empty());
    assert_eq!(hub, HubConfig::default());

    let notify = &hub.notify;
    assert!(!notify.enabled);
    assert_eq!(notify.host, "localhost");
    assert_eq!(notify.port, 25);
    assert!(!notify.starttls);
    assert!(!notify.ssl);
    assert_eq!(notify.username, "");
    assert_eq!(notify.password_file, None);
    assert_eq!(notify.password_env, None);
    assert_eq!(notify.sender, "3gpp-hub@localhost");
    assert!(notify.recipients.is_empty());
    assert_eq!(notify.subject_prefix, "[3GPP Hub]");

    let job = HubJob::default();
    assert_eq!(job.kind, HubJobType::Command);
    assert_eq!(job.schedule, HubSchedule::Manual);
    assert_eq!(job.timeout, 3600);
    assert_eq!(job.operation, None);
    assert_eq!(job.scas_operation(), HubScasOperation::Update);
    assert_eq!(job.specs_operation(), HubSpecsOperation::Sync);
    assert!(!job.run_etsi);
    assert_eq!(job.latest_only, None);
    assert!(!job.refresh_verzeichnisse);
    assert!(job.documents.is_empty());
    assert_eq!(job.purge, None);
    assert_eq!(job.prefer_pdf, None);
    assert_eq!(job.force, None);
    assert_eq!(job.dry_run, None);

    let action = HubAction::default();
    assert_eq!(action.kind, HubActionType::Command);
    assert_eq!(action.timeout, 3600);
    assert_eq!(action.method, "POST");
    assert!(!action.confirm);
}

#[test]
fn hub_apps_reject_invalid_fields_and_duplicates() {
    let dir = TempDir::new("hub-apps-invalid");
    let cases: Vec<(String, &str, &str)> = vec![
        (
            "[[hub.apps]]\nname = \"   \"\nurl = \"https://ok.example\"\n".to_owned(),
            "hub.apps[0].name",
            "empty",
        ),
        (
            "[[hub.apps]]\nname = \"A\"\nurl = \"relative/path\"\n".to_owned(),
            "hub.apps[0].url",
            "absolute",
        ),
        (
            "[[hub.apps]]\nname = \"A\"\nurl = \"https://ok.example\"\nhealth_url = \"ftp://bad.example\"\n"
                .to_owned(),
            "hub.apps[0].health_url",
            "scheme",
        ),
        (
            "[[hub.apps]]\nname = \"A\"\nurl = \"https://ok.example\"\nstatus_url = \"/ok/../bad\"\n"
                .to_owned(),
            "hub.apps[0].status_url",
            "`..`",
        ),
        (
            "[[hub.apps]]\nname = \"A\"\nurl = \"https://ok.example\"\nicon = \"/logos/a.svg\"\n"
                .to_owned(),
            "hub.apps[0].icon",
            "relative",
        ),
        (
            "[[hub.apps]]\nname = \"A\"\nurl = \"https://ok.example\"\nicon = \"logos/../a.svg\"\n"
                .to_owned(),
            "hub.apps[0].icon",
            "`..`",
        ),
        (
            "[[hub.apps]]\nname = \"A\"\nurl = \"https://ok.example\"\nicon = \"logos/a b.svg\"\n"
                .to_owned(),
            "hub.apps[0].icon",
            "whitespace",
        ),
        (
            format!(
                "[[hub.apps]]\nname = \"A\"\nurl = \"https://ok.example\"\nicon = \"{}\"\n",
                "a".repeat(MAX_HUB_ICON_BYTES + 1)
            ),
            "hub.apps[0].icon",
            "at most",
        ),
    ];

    for (extra, field, needle) in cases {
        assert_validation_issue(
            Config::from_toml_str(&hub_extra_toml(dir.path(), &extra)),
            field,
            needle,
        );
    }

    let duplicate = r#"[[hub.apps]]
name = "Spec Butler"
url = "https://a.example"

[[hub.apps]]
name = " spec butler "
url = "https://b.example"
"#;
    assert_validation_issue(
        Config::from_toml_str(&hub_extra_toml(dir.path(), duplicate)),
        "hub.apps[1].name",
        "duplicate",
    );
}

#[test]
fn hub_watchlist_rejects_invalid_entries() {
    let dir = TempDir::new("hub-watchlist-invalid");
    let cases = [
        (
            "[hub.watchlist]\nspecs = [\"\"]\n",
            "hub.watchlist.specs[0]",
            "empty",
        ),
        (
            "[hub.watchlist]\nspecs = [\"33.128 \"]\n",
            "hub.watchlist.specs[0]",
            "whitespace",
        ),
        (
            "[hub.watchlist]\nspecs = [\"33_128\"]\n",
            "hub.watchlist.specs[0]",
            "only ASCII",
        ),
        (
            "[hub.watchlist]\nspecs = [\"33.128\\u0007\"]\n",
            "hub.watchlist.specs[0]",
            "control",
        ),
        (
            "[hub.watchlist]\nscas = [\"33/511\"]\n",
            "hub.watchlist.scas[0]",
            "only ASCII",
        ),
        (
            "[hub.watchlist]\nkinds = [\"spec added\"]\n",
            "hub.watchlist.kinds[0]",
            "whitespace",
        ),
        (
            "[hub.watchlist]\nkinds = [\"bad!\"]\n",
            "hub.watchlist.kinds[0]",
            "only ASCII",
        ),
    ];

    for (extra, field, needle) in cases {
        assert_validation_issue(
            Config::from_toml_str(&hub_extra_toml(dir.path(), extra)),
            field,
            needle,
        );
    }
}

#[test]
fn hub_notify_rejects_invalid_settings() {
    let dir = TempDir::new("hub-notify-invalid");
    let cases = [
        ("[hub.notify]\nport = 0\n", "hub.notify.port", "zero"),
        (
            "[hub.notify]\nstarttls = true\nssl = true\n",
            "hub.notify.ssl",
            "starttls",
        ),
        (
            "[hub.notify]\npassword_file = \"relative/secret\"\n",
            "hub.notify.password_file",
            "absolute",
        ),
        (
            "[hub.notify]\npassword_file = \"/run/../secret\"\n",
            "hub.notify.password_file",
            "`..`",
        ),
        (
            "[hub.notify]\npassword_env = \"1BAD\"\n",
            "hub.notify.password_env",
            "[A-Za-z_]",
        ),
        (
            "[hub.notify]\npassword_env = \"BAD-NAME\"\n",
            "hub.notify.password_env",
            "[A-Za-z_]",
        ),
        (
            "[hub.notify]\npassword_env = \"\"\n",
            "hub.notify.password_env",
            "[A-Za-z_]",
        ),
        (
            "[hub.notify]\nhost = \"mail example\"\n",
            "hub.notify.host",
            "whitespace",
        ),
        (
            "[hub.notify]\nhost = \"mail/example\"\n",
            "hub.notify.host",
            "path separators",
        ),
        ("[hub.notify]\nhost = \"\"\n", "hub.notify.host", "empty"),
        (
            "[hub.notify]\nsender = \"   \"\n",
            "hub.notify.sender",
            "empty",
        ),
        (
            "[hub.notify]\nsender = \"a\\nb@example\"\n",
            "hub.notify.sender",
            "control",
        ),
        (
            "[hub.notify]\nrecipients = [\"\"]\n",
            "hub.notify.recipients[0]",
            "empty",
        ),
        (
            "[hub.notify]\nrecipients = [\"not-an-email\"]\n",
            "hub.notify.recipients[0]",
            "`@`",
        ),
        (
            "[hub.notify]\nrecipients = [\"a@example\\r\\nBcc: x@example\"]\n",
            "hub.notify.recipients[0]",
            "control",
        ),
        (
            "[hub.notify]\nsubject_prefix = \"bad\\nsubject\"\n",
            "hub.notify.subject_prefix",
            "control",
        ),
        (
            "[hub.notify]\nenabled = true\n",
            "hub.notify.recipients",
            "at least one",
        ),
        (
            "[hub.notify]\nenabled = false\nhost = \"bad host\"\n",
            "hub.notify.host",
            "whitespace",
        ),
    ];

    for (extra, field, needle) in cases {
        assert_validation_issue(
            Config::from_toml_str(&hub_extra_toml(dir.path(), extra)),
            field,
            needle,
        );
    }
}

#[test]
fn hub_jobs_reject_invalid_definitions() {
    let dir = TempDir::new("hub-jobs-invalid");
    let cases: Vec<(String, &str, &str)> = vec![
        (
            "[hub.jobs.x]\ntype = \"command\"\ntimeout = 0\ncommand = [\"/bin/true\"]\n"
                .to_owned(),
            "hub.jobs.x.timeout",
            "greater than zero",
        ),
        (
            "[hub.jobs.x]\ntype = \"command\"\n".to_owned(),
            "hub.jobs.x.command",
            "non-empty",
        ),
        (
            "[hub.jobs.x]\ntype = \"command\"\ncommand = [\"   \"]\n".to_owned(),
            "hub.jobs.x.command",
            "argv[0]",
        ),
        (
            "[hub.jobs.x]\ntype = \"command\"\ncommand = [\"/bin/echo\", \"a\\u0000b\"]\n"
                .to_owned(),
            "hub.jobs.x.command",
            "NUL",
        ),
        (
            "[hub.jobs.x]\ntype = \"scas\"\ncommand = [\"/bin/true\"]\n".to_owned(),
            "hub.jobs.x.command",
            "must not configure a command",
        ),
        (
            "[hub.jobs.x]\ntype = \"command\"\ncommand = [\"/bin/true\"]\noperation = \"ais_report_update\"\n"
                .to_owned(),
            "hub.jobs.x.operation",
            "SCAS",
        ),
        (
            "[hub.jobs.x]\ntype = \"command\"\ncommand = [\"/bin/true\"]\nrun_etsi = true\nlatest_only = false\nrefresh_verzeichnisse = true\n"
                .to_owned(),
            "hub.jobs.x.run_etsi",
            "SCAS",
        ),
        (
            "[hub.jobs.x]\ntype = \"command\"\ncommand = [\"/bin/true\"]\ncwd = \"relative/work\"\n"
                .to_owned(),
            "hub.jobs.x.cwd",
            "absolute",
        ),
        (
            "[hub.jobs.x]\ntype = \"command\"\ncommand = [\"/bin/true\"]\ncwd = \"/tmp/../work\"\n"
                .to_owned(),
            "hub.jobs.x.cwd",
            "`..`",
        ),
        (
            "[hub.jobs.x]\ntype = \"command\"\ncommand = [\"/bin/true\"]\n[hub.jobs.x.env]\n\"A=B\" = \"value\"\n"
                .to_owned(),
            "hub.jobs.x.env.A=B",
            "`=`",
        ),
        (
            "[hub.jobs.x]\ntype = \"command\"\ncommand = [\"/bin/true\"]\n[hub.jobs.x.env]\n\"\" = \"value\"\n"
                .to_owned(),
            "hub.jobs.x.env",
            "empty",
        ),
        (
            "[hub.jobs.x]\ntype = \"command\"\ncommand = [\"/bin/true\"]\n[hub.jobs.x.env]\nOK = \"bad\\u0000value\"\n"
                .to_owned(),
            "hub.jobs.x.env.OK",
            "NUL",
        ),
    ];

    for (extra, field, needle) in cases {
        assert_validation_issue(
            Config::from_toml_str(&hub_extra_toml(dir.path(), &extra)),
            field,
            needle,
        );
    }

    for (extra, needle) in [
        (
            "[hub.jobs.\"bad job\"]\ntype = \"command\"\ncommand = [\"/bin/true\"]\n",
            "only ASCII",
        ),
        (
            "[hub.jobs.\"bad!name\"]\ntype = \"command\"\ncommand = [\"/bin/true\"]\n",
            "only ASCII",
        ),
    ] {
        let result = Config::from_toml_str(&hub_extra_toml(dir.path(), extra));
        let error = result.expect_err("expected invalid job name");
        let issues = error.issues().expect("validation issues");
        assert!(
            issues
                .iter()
                .any(|issue| issue.field.starts_with("hub.jobs.") && issue.message.contains(needle)),
            "expected job name issue containing {needle:?}, got {issues:?}"
        );
    }

    let long_name = "a".repeat(MAX_HUB_NAME_BYTES + 1);
    let extra = format!("[hub.jobs.{long_name}]\ntype = \"command\"\ncommand = [\"/bin/true\"]\n");
    assert_validation_issue(
        Config::from_toml_str(&hub_extra_toml(dir.path(), &extra)),
        &format!("hub.jobs.{long_name}"),
        "at most",
    );

    let scas_only =
        "[hub.jobs.x]\ntype = \"command\"\ncommand = [\"/bin/true\"]\nlatest_only = false\n";
    assert_validation_issue(
        Config::from_toml_str(&hub_extra_toml(dir.path(), scas_only)),
        "hub.jobs.x.latest_only",
        "SCAS",
    );
    let scas_only = "[hub.jobs.x]\ntype = \"command\"\ncommand = [\"/bin/true\"]\nrefresh_verzeichnisse = true\n";
    assert_validation_issue(
        Config::from_toml_str(&hub_extra_toml(dir.path(), scas_only)),
        "hub.jobs.x.refresh_verzeichnisse",
        "SCAS",
    );
}

#[test]
fn hub_specs_jobs_parse_operations_documents_and_flag_overrides() {
    let dir = TempDir::new("hub-specs-jobs-valid");
    let extra = r#"
[hub.jobs.sync_default]
type = "specs"
schedule = "daily"
documents = ["33.128", "33.328"]
purge = true
prefer_pdf = false
force = true
dry_run = false

[hub.jobs.sync_explicit]
type = "specs"
operation = "sync"
timeout = 600

[hub.jobs.fetch_docs]
type = "specs"
operation = "fetch"
documents = ["33.511"]
timeout = 900
"#;
    let config =
        Config::from_toml_str(&hub_extra_toml(dir.path(), extra)).expect("valid specs jobs config");
    let hub = config.hub.expect("hub section");
    assert_eq!(hub.jobs.len(), 3);

    let sync_default = hub.jobs.get("sync_default").expect("sync default job");
    assert_eq!(sync_default.kind, HubJobType::Specs);
    assert_eq!(sync_default.schedule, HubSchedule::Daily);
    assert_eq!(sync_default.operation, None);
    assert_eq!(sync_default.specs_operation(), HubSpecsOperation::Sync);
    assert_eq!(
        sync_default.documents,
        vec!["33.128".to_owned(), "33.328".to_owned()]
    );
    assert_eq!(sync_default.purge, Some(true));
    assert_eq!(sync_default.prefer_pdf, Some(false));
    assert_eq!(sync_default.force, Some(true));
    assert_eq!(sync_default.dry_run, Some(false));
    assert!(sync_default.command.is_empty());
    assert_eq!(sync_default.scas_operation(), HubScasOperation::Update);

    let sync_explicit = hub.jobs.get("sync_explicit").expect("sync explicit job");
    assert_eq!(sync_explicit.operation, Some(HubJobOperation::Sync));
    assert_eq!(sync_explicit.specs_operation(), HubSpecsOperation::Sync);
    assert!(sync_explicit.documents.is_empty());
    assert_eq!(sync_explicit.timeout, 600);

    let fetch_docs = hub.jobs.get("fetch_docs").expect("fetch docs job");
    assert_eq!(fetch_docs.operation, Some(HubJobOperation::Fetch));
    assert_eq!(fetch_docs.specs_operation(), HubSpecsOperation::Fetch);
    assert_eq!(fetch_docs.documents, vec!["33.511".to_owned()]);
    assert_eq!(fetch_docs.purge, None);
    assert_eq!(fetch_docs.prefer_pdf, None);
    assert_eq!(fetch_docs.force, None);
    assert_eq!(fetch_docs.dry_run, None);
}

#[test]
fn hub_specs_job_validation_rejects_misconfigured_fields() {
    let dir = TempDir::new("hub-specs-jobs-invalid");
    let cases: Vec<(String, &str, &str)> = vec![
        (
            "[hub.jobs.x]\ntype = \"specs\"\ncommand = [\"/bin/true\"]\n".to_owned(),
            "hub.jobs.x.command",
            "must not configure a command",
        ),
        (
            "[hub.jobs.x]\ntype = \"specs\"\noperation = \"update\"\n".to_owned(),
            "hub.jobs.x.operation",
            "SCAS operations",
        ),
        (
            "[hub.jobs.x]\ntype = \"specs\"\noperation = \"ais_report_update\"\n"
                .to_owned(),
            "hub.jobs.x.operation",
            "SCAS operations",
        ),
        (
            "[hub.jobs.x]\ntype = \"specs\"\nrun_etsi = true\n".to_owned(),
            "hub.jobs.x.run_etsi",
            "SCAS-only",
        ),
        (
            "[hub.jobs.x]\ntype = \"specs\"\nlatest_only = false\n".to_owned(),
            "hub.jobs.x.latest_only",
            "SCAS-only",
        ),
        (
            "[hub.jobs.x]\ntype = \"specs\"\nrefresh_verzeichnisse = true\n".to_owned(),
            "hub.jobs.x.refresh_verzeichnisse",
            "SCAS-only",
        ),
        (
            "[hub.jobs.x]\ntype = \"specs\"\noperation = \"fetch\"\n".to_owned(),
            "hub.jobs.x.documents",
            "at least one document",
        ),
        (
            "[hub.jobs.x]\ntype = \"specs\"\ndocuments = [\"\"]\n".to_owned(),
            "hub.jobs.x.documents[0]",
            "must not be empty",
        ),
        (
            "[hub.jobs.x]\ntype = \"specs\"\ndocuments = [\"33.128 bad\"]\n".to_owned(),
            "hub.jobs.x.documents[0]",
            "whitespace",
        ),
        (
            "[hub.jobs.x]\ntype = \"specs\"\ndocuments = [\"../33.128\"]\n".to_owned(),
            "hub.jobs.x.documents[0]",
            "only ASCII",
        ),
        (
            "[hub.jobs.x]\ntype = \"specs\"\ndocuments = [\"33.128\\u0000\"]\n"
                .to_owned(),
            "hub.jobs.x.documents[0]",
            "whitespace or control",
        ),
        (
            "[hub.jobs.x]\ntype = \"command\"\ncommand = [\"/bin/true\"]\noperation = \"sync\"\n"
                .to_owned(),
            "hub.jobs.x.operation",
            "specs operations",
        ),
        (
            "[hub.jobs.x]\ntype = \"command\"\ncommand = [\"/bin/true\"]\noperation = \"fetch\"\n"
                .to_owned(),
            "hub.jobs.x.operation",
            "specs operations",
        ),
        (
            "[hub.jobs.x]\ntype = \"command\"\ncommand = [\"/bin/true\"]\ndocuments = [\"33.128\"]\n"
                .to_owned(),
            "hub.jobs.x.documents",
            "specs-only",
        ),
        (
            "[hub.jobs.x]\ntype = \"command\"\ncommand = [\"/bin/true\"]\npurge = false\n"
                .to_owned(),
            "hub.jobs.x.purge",
            "specs-only",
        ),
        (
            "[hub.jobs.x]\ntype = \"command\"\ncommand = [\"/bin/true\"]\nprefer_pdf = false\n"
                .to_owned(),
            "hub.jobs.x.prefer_pdf",
            "specs-only",
        ),
        (
            "[hub.jobs.x]\ntype = \"command\"\ncommand = [\"/bin/true\"]\nforce = false\n"
                .to_owned(),
            "hub.jobs.x.force",
            "specs-only",
        ),
        (
            "[hub.jobs.x]\ntype = \"command\"\ncommand = [\"/bin/true\"]\ndry_run = false\n"
                .to_owned(),
            "hub.jobs.x.dry_run",
            "specs-only",
        ),
        (
            "[hub.jobs.x]\ntype = \"scas\"\noperation = \"sync\"\n".to_owned(),
            "hub.jobs.x.operation",
            "specs operations",
        ),
        (
            "[hub.jobs.x]\ntype = \"scas\"\ndocuments = [\"33.128\"]\n".to_owned(),
            "hub.jobs.x.documents",
            "specs-only",
        ),
        (
            "[hub.jobs.x]\ntype = \"scas\"\npurge = true\nprefer_pdf = true\nforce = true\ndry_run = true\n"
                .to_owned(),
            "hub.jobs.x.purge",
            "specs-only",
        ),
    ];

    for (extra, field, needle) in cases {
        assert_validation_issue(
            Config::from_toml_str(&hub_extra_toml(dir.path(), &extra)),
            field,
            needle,
        );
    }
}

#[test]
fn hub_jobs_backward_compatible_without_specs_fields() {
    let dir = TempDir::new("hub-jobs-backward-compatible");
    let extra = r#"
[hub.jobs.command_job]
type = "command"
command = ["/bin/true"]
timeout = 30

[hub.jobs.scas_job]
type = "scas"
operation = "update"
run_etsi = false
timeout = 60

[hub.jobs.scas_report]
type = "scas"
operation = "ais_report_update"
refresh_verzeichnisse = true
"#;
    let config = Config::from_toml_str(&hub_extra_toml(dir.path(), extra))
        .expect("old configs remain valid");
    let hub = config.hub.expect("hub section");
    let command_job = hub.jobs.get("command_job").expect("command job");
    assert_eq!(command_job.operation, None);
    assert_eq!(command_job.scas_operation(), HubScasOperation::Update);
    let scas_job = hub.jobs.get("scas_job").expect("scas job");
    assert_eq!(scas_job.operation, Some(HubJobOperation::Update));
    assert_eq!(scas_job.scas_operation(), HubScasOperation::Update);
    let scas_report = hub.jobs.get("scas_report").expect("scas report");
    assert_eq!(
        scas_report.scas_operation(),
        HubScasOperation::AisReportUpdate
    );
}

#[test]
fn hub_actions_reject_invalid_definitions() {
    let dir = TempDir::new("hub-actions-invalid");
    let cases = [
        (
            r#"[hub.actions.a]
type = "job"
"#,
            "hub.actions.a.job",
            "requires",
        ),
        (
            r#"[hub.actions.a]
type = "job"
job = "missing"
"#,
            "hub.actions.a.job",
            "unknown job",
        ),
        (
            r#"[hub.actions.a]
type = "command"
"#,
            "hub.actions.a.command",
            "non-empty",
        ),
        (
            r#"[hub.actions.a]
type = "command"
command = ["   "]
"#,
            "hub.actions.a.command",
            "argv[0]",
        ),
        (
            r#"[hub.actions.a]
type = "command"
command = ["/bin/echo", "a\u0000b"]
"#,
            "hub.actions.a.command",
            "NUL",
        ),
        (
            r#"[hub.actions.a]
type = "command"
command = ["/bin/true"]
job = "some_job"
"#,
            "hub.actions.a.job",
            "must not configure a job",
        ),
        (
            r#"[hub.actions.a]
type = "command"
command = ["/bin/true"]
url = "https://example.com"
"#,
            "hub.actions.a.url",
            "must not configure a URL",
        ),
        (
            r#"[hub.actions.a]
type = "command"
command = ["/bin/true"]
body = "text"
"#,
            "hub.actions.a.body",
            "must not configure a body",
        ),
        (
            r#"[hub.actions.a]
type = "command"
command = ["/bin/true"]
json = { a = 1 }
"#,
            "hub.actions.a.json",
            "must not configure a JSON body",
        ),
        (
            r#"[hub.actions.a]
type = "command"
command = ["/bin/true"]
cwd = "relative/work"
"#,
            "hub.actions.a.cwd",
            "absolute",
        ),
        (
            r#"[hub.actions.a]
type = "http"
"#,
            "hub.actions.a.url",
            "empty",
        ),
        (
            r#"[hub.actions.a]
type = "http"
url = "/api/fetch"
"#,
            "hub.actions.a.url",
            "absolute http://",
        ),
        (
            r#"[hub.actions.a]
type = "http"
url = "ftp://example.com"
"#,
            "hub.actions.a.url",
            "unsupported URL scheme",
        ),
        (
            r#"[hub.actions.a]
type = "http"
url = "https://"
"#,
            "hub.actions.a.url",
            "include a host",
        ),
        (
            r#"[hub.actions.a]
type = "http"
url = "https://exa mple.com"
"#,
            "hub.actions.a.url",
            "whitespace",
        ),
        (
            r#"[hub.actions.a]
type = "http"
url = "https://example.com\\path"
"#,
            "hub.actions.a.url",
            "backslash",
        ),
        (
            r#"[hub.actions.a]
type = "http"
url = "https://example.com/api"
method = "TRACE"
"#,
            "hub.actions.a.method",
            "unsupported HTTP method",
        ),
        (
            r#"[hub.actions.a]
type = "http"
url = "https://example.com/api"
json = [1, 2]
"#,
            "hub.actions.a.json",
            "JSON object",
        ),
        (
            r#"[hub.actions.a]
type = "http"
url = "https://example.com/api"
body = "raw"
json = { a = 1 }
"#,
            "hub.actions.a.json",
            "`body`",
        ),
        (
            r#"[hub.actions.a]
type = "http"
url = "https://example.com/api"
command = ["/bin/true"]
"#,
            "hub.actions.a.command",
            "must not configure a command",
        ),
        (
            r#"[hub.actions.a]
type = "http"
url = "https://example.com/api"
headers = { "X-Test" = "ok\r\nInjected: x" }
"#,
            "hub.actions.a.headers.X-Test",
            "CR/LF",
        ),
        (
            r#"[hub.actions.a]
type = "http"
url = "https://example.com/api"
headers = { "Bad Header" = "value" }
"#,
            "hub.actions.a.headers.Bad Header",
            "token",
        ),
        (
            r#"[hub.actions.a]
type = "command"
command = ["/bin/true"]
timeout = 0
"#,
            "hub.actions.a.timeout",
            "greater than zero",
        ),
        (
            r#"[hub.actions."bad action"]
type = "command"
command = ["/bin/true"]
"#,
            "hub.actions.bad action",
            "only ASCII",
        ),
    ];

    for (extra, field, needle) in cases {
        assert_validation_issue(
            Config::from_toml_str(&hub_extra_toml(dir.path(), extra)),
            field,
            needle,
        );
    }

    let configured_job = r#"[hub.jobs.real]
type = "command"
command = ["/bin/true"]

[hub.actions.a]
type = "job"
job = "real"
command = ["/bin/true"]
url = "https://example.com"
body = "raw"
json = { a = 1 }
"#;
    let error = Config::from_toml_str(&hub_extra_toml(dir.path(), configured_job))
        .expect_err("job action with extra fields is invalid");
    let issues = error.issues().expect("validation issues");
    for (field, needle) in [
        ("hub.actions.a.command", "must not configure a command"),
        ("hub.actions.a.url", "must not configure a URL"),
        ("hub.actions.a.body", "must not configure a body"),
        ("hub.actions.a.json", "must not configure a JSON body"),
    ] {
        assert!(
            issues
                .iter()
                .any(|issue| issue.field == field && issue.message.contains(needle)),
            "expected issue on {field:?} containing {needle:?}, got {issues:?}"
        );
    }

    let long_name = "a".repeat(MAX_HUB_NAME_BYTES + 1);
    let extra =
        format!("[hub.actions.{long_name}]\ntype = \"command\"\ncommand = [\"/bin/true\"]\n");
    assert_validation_issue(
        Config::from_toml_str(&hub_extra_toml(dir.path(), &extra)),
        &format!("hub.actions.{long_name}"),
        "at most",
    );

    let long_header = "x".repeat(129);
    let extra = format!(
        "[hub.actions.a]\ntype = \"http\"\nurl = \"https://example.com/api\"\nheaders = {{ \"{long_header}\" = \"value\" }}\n"
    );
    assert_validation_issue(
        Config::from_toml_str(&hub_extra_toml(dir.path(), &extra)),
        &format!("hub.actions.a.headers.{long_header}"),
        "at most",
    );
}

#[test]
fn hub_extended_sections_reject_unknown_fields() {
    let dir = TempDir::new("hub-extended-unknown");
    let cases = [
        (
            "[[hub.apps]]\nname = \"A\"\nurl = \"https://a.example\"\nbogus = 1\n",
            "bogus",
        ),
        ("[hub.watchlist]\nbogus = []\n", "bogus"),
        ("[hub.notify]\nbogus = true\n", "bogus"),
        (
            "[hub.jobs.x]\ntype = \"command\"\ncommand = [\"/bin/true\"]\nbogus = 1\n",
            "bogus",
        ),
        (
            "[hub.actions.x]\ntype = \"command\"\ncommand = [\"/bin/true\"]\nbogus = 1\n",
            "bogus",
        ),
    ];

    for (extra, needle) in cases {
        assert_parse_error(
            Config::from_toml_str(&hub_extra_toml(dir.path(), extra)),
            &["unknown field", needle],
        );
    }
}
