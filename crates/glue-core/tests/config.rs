use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};

use glue_core::config::{Config, ConfigError, ListenerSpec, Role, SecretRef, WindowTime};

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
