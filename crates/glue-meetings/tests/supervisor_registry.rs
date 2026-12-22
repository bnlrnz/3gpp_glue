//! Supervisor registry schema/migrations, session models and store tests (S7-03).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};
use std::thread;

use chrono::{DateTime, Utc};
use glue_core::db;
use glue_core::events::{EventLog, NewEvent, Severity};
use glue_core::ops::{OperationStore, INTERRUPTED_ERROR};
use glue_core::CORE_MIGRATIONS;
use glue_meetings::supervisor::models::{
    bound_text, CredentialHash, DesiredState, ModelError, NewSession, SessionRecord, SessionState,
    MAX_CREDENTIAL_HASH_LEN, MAX_DISPLAY_NAME_LEN, MAX_ERROR_BYTES, MAX_LOG_TAIL_BYTES,
    RESERVED_SLUGS,
};
use glue_meetings::supervisor::registry::{
    open_task_runner, supervisor_migrations, RegistryError, SupervisorRegistry,
    DEFAULT_REGISTRY_FILENAME, SUPERVISOR_MIGRATIONS, SUPERVISOR_SOURCE,
};
use rusqlite::params;
use serde_json::json;
use tempfile::tempdir;

const HASH_1: &str = "argon2id$v=19$m=19456,t=2,p=1$c3ludGhldGljU2FsdA$c3ludGhldGljSGFzaDE";
const HASH_2: &str = "argon2id$v=19$m=19456,t=2,p=1$c3ludGhldGljU2FsdA$c3ludGhldGljSGFzaDI";

fn ts(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .expect("valid timestamp")
        .with_timezone(&Utc)
}

fn db_path(dir: &Path) -> PathBuf {
    dir.join("registry.sqlite")
}

fn open_registry(dir: &Path) -> SupervisorRegistry {
    SupervisorRegistry::open(db_path(dir)).expect("open registry")
}

fn base_input(dir: &Path, id: &str, slug: &str) -> NewSession {
    NewSession::new(
        id,
        slug,
        dir.join("sessions").join(id),
        dir.join("run").join(format!("{slug}.sock")),
    )
}

fn hash(raw: &str) -> CredentialHash {
    CredentialHash::new(raw).expect("valid credential hash")
}

fn migration_rows(path: &Path) -> Vec<(i64, String)> {
    let conn = db::open_read_only(path).expect("open read-only");
    let mut stmt = conn
        .prepare("SELECT version, name FROM schema_migrations ORDER BY version")
        .expect("prepare migrations");
    stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("query migrations")
        .map(|row| row.expect("migration row"))
        .collect()
}

fn table_names(path: &Path) -> Vec<String> {
    let conn = db::open_read_only(path).expect("open read-only");
    let mut stmt = conn
        .prepare(
            "SELECT name FROM sqlite_master
             WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )
        .expect("prepare tables");
    stmt.query_map([], |row| row.get::<_, String>(0))
        .expect("query tables")
        .map(|row| row.expect("table row"))
        .collect()
}

fn index_names(path: &Path) -> Vec<String> {
    let conn = db::open_read_only(path).expect("open read-only");
    let mut stmt = conn
        .prepare(
            "SELECT name FROM sqlite_master
             WHERE type = 'index' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )
        .expect("prepare indexes");
    stmt.query_map([], |row| row.get::<_, String>(0))
        .expect("query indexes")
        .map(|row| row.expect("index row"))
        .collect()
}

fn scalar_i64(path: &Path, sql: &str) -> i64 {
    let conn = db::open_read_only(path).expect("open read-only");
    conn.query_row(sql, [], |row| row.get(0))
        .expect("scalar query")
}

fn scalar_string(path: &Path, sql: &str) -> String {
    let conn = db::open_read_only(path).expect("open read-only");
    conn.query_row(sql, [], |row| row.get(0))
        .expect("scalar string query")
}

fn session_count(path: &Path) -> i64 {
    scalar_i64(path, "SELECT COUNT(*) FROM sessions")
}

fn credential_count(path: &Path) -> i64 {
    scalar_i64(path, "SELECT COUNT(*) FROM session_credentials")
}

fn event_count(path: &Path) -> i64 {
    scalar_i64(path, "SELECT COUNT(*) FROM events")
}

fn event_kinds(reg: &SupervisorRegistry) -> Vec<String> {
    reg.list_events_after(0, 1_000)
        .expect("list events")
        .into_iter()
        .map(|event| event.kind)
        .collect()
}

#[test]
fn migrations_are_idempotent_and_schema_is_complete() {
    let dir = tempdir().unwrap();
    let path = db_path(dir.path());
    assert_eq!(supervisor_migrations(), SUPERVISOR_MIGRATIONS);
    assert_eq!(SUPERVISOR_MIGRATIONS.len(), 1);
    assert_eq!(SUPERVISOR_MIGRATIONS[0].version, 2);
    assert_eq!(
        SupervisorRegistry::path_for_state_dir("/var/lib/glue/meetings"),
        PathBuf::from("/var/lib/glue/meetings").join(DEFAULT_REGISTRY_FILENAME)
    );
    assert_eq!(DEFAULT_REGISTRY_FILENAME, "registry.sqlite");

    let registry = SupervisorRegistry::open(&path).expect("open new registry");
    assert_eq!(registry.path(), path);
    let tables = table_names(&path);
    for expected in [
        "events",
        "operations",
        "schema_migrations",
        "session_credentials",
        "sessions",
    ] {
        assert!(
            tables.iter().any(|name| name == expected),
            "missing table {expected} in {tables:?}"
        );
    }
    let indexes = index_names(&path);
    for expected in [
        "idx_events_kind",
        "idx_sessions_desired_state",
        "idx_sessions_state",
        "idx_sessions_trashed",
    ] {
        assert!(
            indexes.iter().any(|name| name == expected),
            "missing index {expected} in {indexes:?}"
        );
    }
    let expected_migrations = vec![
        (1, "core_operations_events".to_owned()),
        (2, "supervisor_sessions_credentials".to_owned()),
    ];
    assert_eq!(migration_rows(&path), expected_migrations);

    registry.migrate().expect("idempotent migrate");
    let reopened = SupervisorRegistry::open(&path).expect("reopen registry");
    assert_eq!(migration_rows(&path), expected_migrations);
    let session = reopened
        .create_session(
            &base_input(dir.path(), "sess-1", "meeting-one"),
            ts("2026-12-22T10:00:00Z"),
        )
        .expect("create after reopen");
    assert_eq!(session.id, "sess-1");
    assert_eq!(session_count(&path), 1);

    assert!(matches!(
        SupervisorRegistry::open(""),
        Err(RegistryError::InvalidPath { .. })
    ));
    assert!(matches!(
        SupervisorRegistry::open(":memory:"),
        Err(RegistryError::InvalidPath { .. })
    ));
    assert!(matches!(
        SupervisorRegistry::open(dir.path()),
        Err(RegistryError::InvalidPath { .. })
    ));
}

#[test]
fn core_only_database_upgrades_without_losing_operations_or_events() {
    let dir = tempdir().unwrap();
    let path = db_path(dir.path());
    let (operation_id, event_id) = {
        let mut conn = db::open(&path).expect("open raw db");
        db::run_migrations(&mut conn, CORE_MIGRATIONS).expect("core migrations");
        drop(conn);
        let operation = OperationStore::open(&path)
            .expect("operation store")
            .create(
                "meeting.sync",
                Some("sa3-130"),
                Some("{\"mode\":\"manual\"}"),
                Some("tester"),
            )
            .expect("create operation");
        let event = EventLog::open(&path)
            .expect("event log")
            .append(
                &NewEvent::new(
                    "meeting.sync.requested",
                    SUPERVISOR_SOURCE,
                    Severity::Info,
                    json!({"operation_id": operation.id}),
                )
                .with_key("sa3-130")
                .with_operation_id(operation.id),
            )
            .expect("append event");
        (operation.id, event.id)
    };
    assert_eq!(
        migration_rows(&path),
        vec![(1, "core_operations_events".to_owned())]
    );

    let registry = SupervisorRegistry::open(&path).expect("upgrade registry");
    assert_eq!(
        migration_rows(&path),
        vec![
            (1, "core_operations_events".to_owned()),
            (2, "supervisor_sessions_credentials".to_owned()),
        ]
    );
    let operations = registry.list_operations(10).expect("list operations");
    assert_eq!(operations.len(), 1);
    assert_eq!(operations[0].id, operation_id);
    assert_eq!(operations[0].kind, "meeting.sync");
    let events = registry.list_events_after(0, 10).expect("list events");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].id, event_id);
    assert_eq!(events[0].kind, "meeting.sync.requested");

    registry
        .create_session(
            &base_input(dir.path(), "sess-1", "meeting-one"),
            ts("2026-12-22T10:00:00Z"),
        )
        .expect("create session after upgrade");

    let reopened = SupervisorRegistry::open(&path).expect("reopen upgraded db");
    assert_eq!(reopened.list_operations(10).unwrap().len(), 1);
    assert_eq!(reopened.list_events_after(0, 10).unwrap().len(), 2);
    assert_eq!(session_count(&path), 1);
}

#[test]
fn connections_use_wal_foreign_keys_and_busy_timeout() {
    let dir = tempdir().unwrap();
    let path = db_path(dir.path());
    open_registry(dir.path());
    let conn = db::open_read_only(&path).expect("open read-only connection");
    let journal_mode: String = conn
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .expect("journal mode");
    let foreign_keys: i64 = conn
        .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
        .expect("foreign keys");
    let busy_timeout: i64 = conn
        .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
        .expect("busy timeout");
    assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
    assert_eq!(foreign_keys, 1);
    assert_eq!(busy_timeout, 5_000);
}

#[test]
fn task_runner_uses_registry_db_and_reconciles_orphaned_operations() {
    let dir = tempdir().unwrap();
    let state = dir.path().join("state");
    let registry_path = SupervisorRegistry::path_for_state_dir(&state);
    let registry = SupervisorRegistry::open(&registry_path).expect("open registry");
    let operation = registry
        .operation_store()
        .expect("operation store")
        .create(
            "meeting.sync",
            Some("sa3-130"),
            Some("{\"mode\":\"manual\"}"),
            Some("tester"),
        )
        .expect("create orphan operation");

    let runner = open_task_runner(&state, 1).expect("open task runner");
    assert_eq!(runner.source(), SUPERVISOR_SOURCE);
    assert_eq!(runner.db_path(), registry_path);
    assert_eq!(runner.lock_dir(), state.join("locks"));
    assert!(state.join("locks").is_dir());

    let reconciled = registry
        .operation_store()
        .unwrap()
        .get(operation.id)
        .unwrap()
        .expect("operation row");
    assert_eq!(reconciled.status, glue_core::OperationStatus::Interrupted);
    assert_eq!(reconciled.error.as_deref(), Some(INTERRUPTED_ERROR));
    let events = registry.list_events_after(0, 100).unwrap();
    let interrupted = events
        .iter()
        .find(|event| event.kind == "operation.interrupted")
        .expect("operation.interrupted event");
    assert_eq!(interrupted.source, SUPERVISOR_SOURCE);
    assert_eq!(interrupted.key.as_deref(), Some("sa3-130"));
    assert_eq!(interrupted.operation_id, Some(operation.id));
}

#[test]
fn create_get_list_summary_and_deterministic_order() {
    let dir = tempdir().unwrap();
    let path = db_path(dir.path());
    let registry = open_registry(dir.path());
    let gamma_input = base_input(dir.path(), "gamma", "meeting-gamma")
        .with_display_name("  Gamma Meeting  ")
        .with_meeting_tags(["SA3-130", " S3#130 ", "SA3-130"]);
    let gamma = registry
        .create_session(&gamma_input, ts("2026-12-22T09:00:00Z"))
        .expect("create gamma");
    assert_eq!(gamma.display_name.as_deref(), Some("Gamma Meeting"));
    assert_eq!(gamma.meeting_tags, vec!["SA3-130", "S3#130"]);
    assert_eq!(gamma.state, SessionState::Stopped);
    assert_eq!(gamma.desired_state, DesiredState::Running);
    assert_eq!(gamma.pid, None);
    assert_eq!(gamma.restart_count, 0);
    assert_eq!(gamma.created_at, ts("2026-12-22T09:00:00Z"));
    assert_eq!(gamma.updated_at, ts("2026-12-22T09:00:00Z"));

    let beta = registry
        .create_session(
            &base_input(dir.path(), "beta", "meeting-beta"),
            ts("2026-12-22T10:00:00Z"),
        )
        .expect("create beta");
    assert_eq!(beta.meeting_tags, vec!["beta"]);
    registry
        .create_session(
            &base_input(dir.path(), "alpha", "meeting-alpha"),
            ts("2026-12-22T10:00:00Z"),
        )
        .expect("create alpha");

    let listed: Vec<String> = registry
        .list_sessions(false)
        .expect("list sessions")
        .into_iter()
        .map(|session| session.id)
        .collect();
    assert_eq!(listed, vec!["gamma", "alpha", "beta"]);
    let listed_with_trashed: Vec<String> = registry
        .list_sessions(true)
        .expect("list all sessions")
        .into_iter()
        .map(|session| session.id)
        .collect();
    assert_eq!(listed_with_trashed, listed);

    assert_eq!(registry.get_session("beta").unwrap(), Some(beta.clone()));
    assert_eq!(registry.get_session("missing").unwrap(), None);
    assert_eq!(
        registry
            .get_session_by_slug("meeting-alpha")
            .unwrap()
            .expect("alpha by slug")
            .id,
        "alpha"
    );
    assert_eq!(registry.get_session_by_slug("missing").unwrap(), None);
    assert_eq!(
        scalar_string(&path, "SELECT created_at FROM sessions WHERE id = 'gamma'"),
        "2026-12-22T09:00:00.000Z"
    );

    let summary = beta.summary();
    assert_eq!(summary.public_path(), "/meeting-beta/");
    assert_eq!(summary.state, SessionState::Stopped);
    assert_eq!(summary.desired_state, DesiredState::Running);
    assert!(!summary.trashed);
    let summary_json = serde_json::to_value(&summary).unwrap();
    assert_eq!(summary_json["slug"], "meeting-beta");

    let updated = registry
        .update_display_cache("beta", Some("  Beta  "), ts("2026-12-22T10:05:00Z"))
        .expect("update display cache");
    assert_eq!(updated.display_name.as_deref(), Some("Beta"));
    assert_eq!(updated.updated_at, ts("2026-12-22T10:05:00Z"));
    let same = registry
        .update_display_cache("beta", Some("Beta"), ts("2026-12-22T10:06:00Z"))
        .expect("no-op display cache");
    assert_eq!(same.updated_at, updated.updated_at);
    assert_eq!(
        event_kinds(&registry),
        vec![
            "session.created",
            "session.created",
            "session.created",
            "session.metadata_updated",
        ]
    );

    let tags = vec!["beta".to_owned()];
    let synced = registry
        .update_cached_metadata(
            "beta",
            Some("Beta 2"),
            Some(&tags),
            ts("2026-12-22T10:07:00Z"),
        )
        .expect("sync metadata");
    assert_eq!(synced.display_name.as_deref(), Some("Beta 2"));
    let immutable = registry
        .update_cached_metadata(
            "beta",
            Some("Should Not Apply"),
            Some(&["other-tag".to_owned()]),
            ts("2026-12-22T10:08:00Z"),
        )
        .expect_err("tags are immutable");
    assert!(matches!(
        immutable,
        RegistryError::ImmutableField {
            field: "meeting_tags"
        }
    ));
    let after_reject = registry.get_session("beta").unwrap().unwrap();
    assert_eq!(after_reject.display_name.as_deref(), Some("Beta 2"));
    let cleared = registry
        .update_cached_metadata("beta", None, None, ts("2026-12-22T10:09:00Z"))
        .expect("clear display name");
    assert_eq!(cleared.display_name, None);
}

#[test]
fn duplicate_identity_fields_conflict_and_leave_no_partial_rows() {
    let dir = tempdir().unwrap();
    let path = db_path(dir.path());
    let registry = open_registry(dir.path());
    let base = base_input(dir.path(), "sess-1", "meeting-one");
    let record = registry
        .create_session(&base, ts("2026-12-22T10:00:00Z"))
        .expect("create base");

    let mut duplicate_id = base_input(dir.path(), "sess-1", "other-slug");
    duplicate_id.credential_hash = Some(hash(HASH_1));
    assert!(matches!(
        registry.create_session(&duplicate_id, ts("2026-12-22T10:01:00Z")),
        Err(RegistryError::Conflict { field: "id" })
    ));
    assert!(matches!(
        registry.create_session(
            &base_input(dir.path(), "sess-2", "meeting-one"),
            ts("2026-12-22T10:01:00Z")
        ),
        Err(RegistryError::Conflict { field: "slug" })
    ));
    let mut duplicate_folder = base_input(dir.path(), "sess-3", "meeting-three");
    duplicate_folder.folder_path = record.folder_path.clone();
    assert!(matches!(
        registry.create_session(&duplicate_folder, ts("2026-12-22T10:01:00Z")),
        Err(RegistryError::Conflict {
            field: "folder_path"
        })
    ));
    let mut duplicate_socket = base_input(dir.path(), "sess-4", "meeting-four");
    duplicate_socket.socket_path = record.socket_path.clone();
    assert!(matches!(
        registry.create_session(&duplicate_socket, ts("2026-12-22T10:01:00Z")),
        Err(RegistryError::Conflict {
            field: "socket_path"
        })
    ));

    assert_eq!(session_count(&path), 1);
    assert_eq!(credential_count(&path), 0);
    assert_eq!(event_count(&path), 1);
    assert_eq!(event_kinds(&registry), vec!["session.created"]);
}

#[test]
fn validation_rejects_unsafe_session_inputs() {
    let dir = tempdir().unwrap();
    let path = db_path(dir.path());
    let registry = open_registry(dir.path());
    let now = ts("2026-12-22T10:00:00Z");

    let long_id = "x".repeat(65);
    for bad_id in [
        "",
        "bad id",
        "../x",
        "-abc",
        "abc-",
        "a/b",
        "é",
        "a\nb",
        long_id.as_str(),
    ] {
        let mut input = base_input(dir.path(), "placeholder", "valid-slug");
        input.id = bad_id.to_owned();
        assert!(
            matches!(
                registry.create_session(&input, now),
                Err(RegistryError::Validation(ModelError::InvalidSessionId(_)))
            ),
            "id {bad_id:?} should be rejected"
        );
    }

    let long_slug = "x".repeat(65);
    for bad_slug in [
        "",
        "Bad",
        "bad_slug",
        "-bad",
        "bad-",
        "bad--slug",
        "a/b",
        "spaced slug",
        long_slug.as_str(),
    ] {
        let input = NewSession::new(
            "valid-id",
            bad_slug,
            dir.path().join("sessions/valid"),
            dir.path().join("run/valid.sock"),
        );
        assert!(
            matches!(
                registry.create_session(&input, now),
                Err(RegistryError::Validation(ModelError::InvalidSlug(_)))
            ),
            "slug {bad_slug:?} should be rejected"
        );
    }
    for reserved in RESERVED_SLUGS {
        let input = NewSession::new(
            "valid-id",
            *reserved,
            dir.path().join("sessions/valid"),
            dir.path().join("run/valid.sock"),
        );
        assert!(matches!(
            registry.create_session(&input, now),
            Err(RegistryError::Validation(ModelError::ReservedSlug(_)))
        ));
    }

    let mut relative_folder = base_input(dir.path(), "path-1", "path-one");
    relative_folder.folder_path = PathBuf::from("relative/session");
    assert!(matches!(
        registry.create_session(&relative_folder, now),
        Err(RegistryError::Validation(ModelError::InvalidPath {
            field: "folder_path",
            ..
        }))
    ));

    let mut parent_folder = base_input(dir.path(), "path-2", "path-two");
    parent_folder.folder_path = dir.path().join("sessions/../outside");
    assert!(matches!(
        registry.create_session(&parent_folder, now),
        Err(RegistryError::Validation(ModelError::InvalidPath {
            field: "folder_path",
            ..
        }))
    ));

    let mut root_folder = base_input(dir.path(), "path-3", "path-three");
    root_folder.folder_path = PathBuf::from("/");
    assert!(matches!(
        registry.create_session(&root_folder, now),
        Err(RegistryError::Validation(ModelError::InvalidPath {
            field: "folder_path",
            ..
        }))
    ));

    let mut dot_folder = base_input(dir.path(), "path-4", "path-four");
    dot_folder.folder_path = dir.path().join("sessions/./x");
    assert!(matches!(
        registry.create_session(&dot_folder, now),
        Err(RegistryError::Validation(ModelError::InvalidPath {
            field: "folder_path",
            ..
        }))
    ));

    let mut nul_folder = base_input(dir.path(), "path-5", "path-five");
    nul_folder.folder_path = PathBuf::from("/tmp/bad\0path");
    assert!(matches!(
        registry.create_session(&nul_folder, now),
        Err(RegistryError::Validation(ModelError::InvalidPath {
            field: "folder_path",
            ..
        }))
    ));

    let mut relative_socket = base_input(dir.path(), "path-6", "path-six");
    relative_socket.socket_path = PathBuf::from("run/socket.sock");
    assert!(matches!(
        registry.create_session(&relative_socket, now),
        Err(RegistryError::Validation(ModelError::InvalidPath {
            field: "socket_path",
            ..
        }))
    ));

    let mut parent_socket = base_input(dir.path(), "path-7", "path-seven");
    parent_socket.socket_path = dir.path().join("run/../socket.sock");
    assert!(matches!(
        registry.create_session(&parent_socket, now),
        Err(RegistryError::Validation(ModelError::InvalidPath {
            field: "socket_path",
            ..
        }))
    ));

    let mut long_socket = base_input(dir.path(), "path-8", "path-eight");
    long_socket.socket_path = PathBuf::from(format!("/tmp/{}.sock", "a".repeat(120)));
    assert!(matches!(
        registry.create_session(&long_socket, now),
        Err(RegistryError::Validation(ModelError::InvalidPath {
            field: "socket_path",
            ..
        }))
    ));

    for bad_display in [
        "   ".to_owned(),
        "bad\nname".to_owned(),
        "x".repeat(MAX_DISPLAY_NAME_LEN + 1),
    ] {
        let mut input = base_input(dir.path(), "display-1", "display-one");
        input.display_name = Some(bad_display);
        assert!(matches!(
            registry.create_session(&input, now),
            Err(RegistryError::Validation(ModelError::InvalidDisplayName(_)))
        ));
    }

    let bad_tag_sets: Vec<Vec<String>> = vec![
        vec!["".to_owned()],
        vec!["   ".to_owned()],
        vec!["bad\ntag".to_owned()],
        vec!["x".repeat(129)],
        (0..65).map(|index| format!("tag-{index}")).collect(),
    ];
    for tags in bad_tag_sets {
        let mut input = base_input(dir.path(), "tags-1", "tags-one");
        input.meeting_tags = tags;
        assert!(matches!(
            registry.create_session(&input, now),
            Err(RegistryError::Validation(ModelError::InvalidMeetingTags(_)))
        ));
    }

    assert_eq!(session_count(&path), 0);
    assert_eq!(credential_count(&path), 0);
    assert_eq!(event_count(&path), 0);
}

#[test]
fn credential_hash_validation_and_redaction() {
    let dir = tempdir().unwrap();
    let path = db_path(dir.path());
    let registry = open_registry(dir.path());

    let credential = hash(HASH_1);
    assert_eq!(credential.as_str(), HASH_1);
    let debug = format!("{credential:?}");
    assert!(debug.contains("<redacted>"));
    assert!(!debug.contains(HASH_1));
    let display = format!("{credential}");
    assert!(display.contains("redacted"));
    assert!(!display.contains(HASH_1));

    assert!(matches!(
        CredentialHash::new(""),
        Err(ModelError::InvalidCredentialHash(_))
    ));
    let spaced = "secret-token with spaces";
    let spaced_err = CredentialHash::new(spaced).unwrap_err();
    assert!(!spaced_err.to_string().contains(spaced));
    let too_long = "x".repeat(MAX_CREDENTIAL_HASH_LEN + 1);
    let long_err = CredentialHash::new(&too_long).unwrap_err();
    assert!(!long_err.to_string().contains("xxxxxxxx"));
    assert!(matches!(
        CredentialHash::new("line\nbreak"),
        Err(ModelError::InvalidCredentialHash(_))
    ));
    assert!(matches!(
        CredentialHash::new("non-ascii-é"),
        Err(ModelError::InvalidCredentialHash(_))
    ));

    let input = base_input(dir.path(), "sess-1", "meeting-one")
        .with_display_name("Synthetic Meeting")
        .with_credential_hash(credential.clone());
    let input_debug = format!("{input:?}");
    assert!(!input_debug.contains(HASH_1));
    assert!(input_debug.contains("<redacted>"));
    let validated = input.validate().unwrap();
    let validated_debug = format!("{validated:?}");
    assert!(!validated_debug.contains(HASH_1));

    let record = registry
        .create_session(&input, ts("2026-12-22T10:00:00Z"))
        .expect("create with credential");
    assert!(!record.folder_path.exists());
    let record_debug = format!("{record:?}");
    assert!(!record_debug.contains(HASH_1));
    assert!(!record_debug.contains("credential"));
    let record_json = serde_json::to_value(&record).expect("serialize session record");
    assert!(record_json.get("credential_hash").is_none());
    assert!(record_json.get("hash").is_none());
    assert!(!serde_json::to_string(&record_json)
        .unwrap()
        .contains(HASH_1));
    let parsed: SessionRecord = serde_json::from_value(record_json).expect("deserialize");
    assert_eq!(parsed, record);
    let summary = record.summary();
    let summary_json = serde_json::to_value(&summary).unwrap();
    assert!(summary_json.get("credential_hash").is_none());
    assert!(summary_json.get("hash").is_none());
    assert!(!serde_json::to_string(&summary_json)
        .unwrap()
        .contains(HASH_1));

    assert_eq!(
        registry
            .get_credential_hash("sess-1")
            .unwrap()
            .expect("stored hash")
            .as_str(),
        HASH_1
    );
    assert_eq!(
        registry
            .get_credential_hash_by_slug("meeting-one")
            .unwrap()
            .expect("stored hash by slug")
            .as_str(),
        HASH_1
    );

    for (state, expected) in [
        (SessionState::Stopped, "\"stopped\""),
        (SessionState::Starting, "\"starting\""),
        (SessionState::Running, "\"running\""),
        (SessionState::Failed, "\"failed\""),
        (SessionState::Trashed, "\"trashed\""),
    ] {
        assert_eq!(serde_json::to_string(&state).unwrap(), expected);
        assert_eq!(state.to_string(), expected.trim_matches('"'));
    }
    for (desired, expected) in [
        (DesiredState::Running, "\"running\""),
        (DesiredState::Stopped, "\"stopped\""),
    ] {
        assert_eq!(serde_json::to_string(&desired).unwrap(), expected);
        assert_eq!(desired.to_string(), expected.trim_matches('"'));
    }
    assert_eq!(session_count(&path), 1);
}

#[test]
fn credential_store_set_get_delete_and_events_never_include_hash() {
    let dir = tempdir().unwrap();
    let path = db_path(dir.path());
    let registry = open_registry(dir.path());

    let record = registry
        .create_session(
            &base_input(dir.path(), "sess-1", "meeting-one").with_credential_hash(hash(HASH_1)),
            ts("2026-12-22T10:00:00Z"),
        )
        .expect("create");
    assert_eq!(
        scalar_string(
            &path,
            "SELECT updated_at FROM session_credentials WHERE session_id = 'sess-1'"
        ),
        "2026-12-22T10:00:00.000Z"
    );
    let events = registry.list_events_after(0, 100).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, "session.created");
    assert!(!format!("{:?}", events[0].payload).contains(HASH_1));

    registry
        .set_credential_hash("sess-1", &hash(HASH_2), ts("2026-12-22T10:05:00Z"))
        .expect("reset credential");
    assert_eq!(
        registry
            .get_credential_hash("sess-1")
            .unwrap()
            .unwrap()
            .as_str(),
        HASH_2
    );
    assert_eq!(credential_count(&path), 1);
    assert_eq!(
        scalar_string(
            &path,
            "SELECT updated_at FROM session_credentials WHERE session_id = 'sess-1'"
        ),
        "2026-12-22T10:05:00.000Z"
    );
    let reset_event = registry.list_events_after(0, 100).unwrap().pop().unwrap();
    assert_eq!(reset_event.kind, "session.credential_reset");
    assert_eq!(reset_event.source, SUPERVISOR_SOURCE);
    assert_eq!(reset_event.key.as_deref(), Some(record.id.as_str()));
    let reset_payload = serde_json::to_string(&reset_event.payload).unwrap();
    assert!(!reset_payload.contains(HASH_1));
    assert!(!reset_payload.contains(HASH_2));
    assert!(!reset_payload.contains("hash"));

    assert!(registry
        .delete_credential_hash("sess-1")
        .expect("delete credential"));
    assert_eq!(registry.get_credential_hash("sess-1").unwrap(), None);
    assert_eq!(
        registry.get_credential_hash_by_slug("meeting-one").unwrap(),
        None
    );
    assert!(!registry
        .delete_credential_hash("sess-1")
        .expect("delete missing credential"));
    let events = registry.list_events_after(0, 100).unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == "session.credential_cleared")
            .count(),
        1
    );
    for event in &events {
        let payload = serde_json::to_string(&event.payload).unwrap();
        assert!(!payload.contains(HASH_1));
        assert!(!payload.contains(HASH_2));
    }

    registry
        .create_session(
            &base_input(dir.path(), "sess-2", "meeting-two"),
            ts("2026-12-22T10:10:00Z"),
        )
        .expect("create without credential");
    assert_eq!(registry.get_credential_hash("sess-2").unwrap(), None);
    assert_eq!(
        registry.get_credential_hash_by_slug("meeting-two").unwrap(),
        None
    );
    assert!(matches!(
        registry.set_credential_hash("missing", &hash(HASH_1), ts("2026-12-22T10:11:00Z")),
        Err(RegistryError::NotFound(id)) if id == "missing"
    ));
    assert!(matches!(
        registry.get_credential_hash("missing"),
        Err(RegistryError::NotFound(id)) if id == "missing"
    ));
    assert_eq!(
        registry.get_credential_hash_by_slug("missing").unwrap(),
        None
    );
    assert!(matches!(
        registry.delete_credential_hash("missing"),
        Err(RegistryError::NotFound(id)) if id == "missing"
    ));
}

#[test]
fn lifecycle_transition_rules_pid_backoff_logs_and_bounds() {
    let dir = tempdir().unwrap();
    let path = db_path(dir.path());
    let registry = open_registry(dir.path());
    let created = registry
        .create_session(
            &base_input(dir.path(), "sess-1", "meeting-one"),
            ts("2026-12-22T10:00:00Z"),
        )
        .expect("create");
    assert_eq!(created.state, SessionState::Stopped);
    assert_eq!(created.desired_state, DesiredState::Running);

    assert!(matches!(
        registry.mark_stopped("sess-1", None, ts("2026-12-22T10:01:00Z")),
        Err(RegistryError::UnexpectedDesiredState {
            desired: DesiredState::Running,
            expected: DesiredState::Stopped,
            ..
        })
    ));
    assert!(matches!(
        registry.mark_running("sess-1", ts("2026-12-22T10:01:00Z")),
        Err(RegistryError::InvalidTransition {
            from: SessionState::Stopped,
            to: SessionState::Running,
            ..
        })
    ));
    assert!(matches!(
        registry.mark_failed(
            "sess-1",
            Some(1),
            "cannot start",
            None,
            ts("2026-12-22T10:01:00Z")
        ),
        Err(RegistryError::InvalidTransition {
            from: SessionState::Stopped,
            to: SessionState::Failed,
            ..
        })
    ));
    assert!(matches!(
        registry.mark_starting("sess-1", 0, None, ts("2026-12-22T10:01:00Z")),
        Err(RegistryError::Validation(ModelError::InvalidPid(0)))
    ));
    assert!(matches!(
        registry.mark_starting("sess-1", 1234, Some(" "), ts("2026-12-22T10:01:00Z")),
        Err(RegistryError::Validation(
            ModelError::InvalidProcessStartId(_)
        ))
    ));

    let starting = registry
        .mark_starting("sess-1", 1234, Some("start-1"), ts("2026-12-22T10:02:00Z"))
        .expect("mark starting");
    assert_eq!(starting.state, SessionState::Starting);
    assert_eq!(starting.pid, Some(1234));
    assert_eq!(starting.process_start_id.as_deref(), Some("start-1"));
    assert_eq!(starting.started_at, Some(ts("2026-12-22T10:02:00Z")));
    assert_eq!(starting.last_health_at, None);
    assert_eq!(starting.last_error, None);
    assert_eq!(starting.log_tail, None);
    assert_eq!(starting.restart_count, 0);
    assert!(matches!(
        registry.mark_starting("sess-1", 1235, None, ts("2026-12-22T10:02:30Z")),
        Err(RegistryError::InvalidTransition {
            from: SessionState::Starting,
            to: SessionState::Starting,
            ..
        })
    ));

    let running = registry
        .mark_running("sess-1", ts("2026-12-22T10:03:00Z"))
        .expect("mark running");
    assert_eq!(running.state, SessionState::Running);
    assert_eq!(running.pid, Some(1234));
    assert_eq!(running.last_health_at, Some(ts("2026-12-22T10:03:00Z")));
    let healthy = registry
        .record_health("sess-1", ts("2026-12-22T10:04:00Z"))
        .expect("record health");
    assert_eq!(healthy.last_health_at, Some(ts("2026-12-22T10:04:00Z")));
    assert_eq!(healthy.updated_at, ts("2026-12-22T10:04:00Z"));

    let long_tail = format!("tail\0{}", "é".repeat(MAX_LOG_TAIL_BYTES));
    let logged = registry
        .update_log_tail("sess-1", Some(&long_tail), ts("2026-12-22T10:04:30Z"))
        .expect("log tail");
    let stored_tail = logged.log_tail.expect("stored tail");
    assert!(stored_tail.len() <= MAX_LOG_TAIL_BYTES);
    assert!(!stored_tail.contains('\0'));
    assert!(stored_tail.starts_with("tail"));
    assert!(stored_tail["tail".len()..].chars().all(|ch| ch == 'é'));
    let cleared_tail = registry
        .update_log_tail("sess-1", None, ts("2026-12-22T10:04:45Z"))
        .expect("clear log tail");
    assert_eq!(cleared_tail.log_tail, None);

    let long_error = format!("boom\0{}", "x".repeat(MAX_ERROR_BYTES * 2));
    let failed = registry
        .mark_failed(
            "sess-1",
            Some(2),
            &long_error,
            Some(ts("2026-12-22T10:06:00Z")),
            ts("2026-12-22T10:05:00Z"),
        )
        .expect("mark failed");
    assert_eq!(failed.state, SessionState::Failed);
    assert_eq!(failed.pid, None);
    assert_eq!(failed.process_start_id, None);
    assert_eq!(failed.last_exit_code, Some(2));
    assert_eq!(failed.next_restart_at, Some(ts("2026-12-22T10:06:00Z")));
    assert_eq!(failed.restart_count, 0);
    let stored_error = failed.last_error.expect("stored error");
    assert!(stored_error.len() <= MAX_ERROR_BYTES);
    assert!(stored_error.starts_with("boom"));
    assert!(!stored_error.contains('\0'));

    let restarted = registry
        .mark_starting("sess-1", 2345, Some("start-2"), ts("2026-12-22T10:06:30Z"))
        .expect("restart");
    assert_eq!(restarted.state, SessionState::Starting);
    assert_eq!(restarted.restart_count, 1);
    assert_eq!(restarted.pid, Some(2345));
    assert_eq!(restarted.process_start_id.as_deref(), Some("start-2"));
    assert_eq!(restarted.last_error, None);
    assert_eq!(restarted.last_exit_code, None);
    assert_eq!(restarted.next_restart_at, None);
    assert_eq!(restarted.log_tail, None);
    assert_eq!(restarted.last_health_at, None);
    assert_eq!(restarted.started_at, Some(ts("2026-12-22T10:06:30Z")));

    registry
        .mark_running("sess-1", ts("2026-12-22T10:07:00Z"))
        .expect("running again");
    registry
        .mark_failed(
            "sess-1",
            Some(3),
            "down",
            Some(ts("2026-12-22T10:09:00Z")),
            ts("2026-12-22T10:08:00Z"),
        )
        .expect("fail again");
    let desired_stopped = registry
        .set_desired_state("sess-1", DesiredState::Stopped, ts("2026-12-22T10:08:30Z"))
        .expect("desired stopped");
    assert_eq!(desired_stopped.desired_state, DesiredState::Stopped);
    assert_eq!(desired_stopped.state, SessionState::Failed);
    assert_eq!(desired_stopped.next_restart_at, None);
    assert!(matches!(
        registry.mark_failed(
            "sess-1",
            Some(4),
            "still down",
            Some(ts("2026-12-22T10:10:00Z")),
            ts("2026-12-22T10:09:00Z")
        ),
        Err(RegistryError::UnexpectedDesiredState {
            desired: DesiredState::Stopped,
            expected: DesiredState::Running,
            ..
        })
    ));

    let stopped = registry
        .mark_stopped("sess-1", Some(0), ts("2026-12-22T10:09:30Z"))
        .expect("stop");
    assert_eq!(stopped.state, SessionState::Stopped);
    assert_eq!(stopped.pid, None);
    assert_eq!(stopped.process_start_id, None);
    assert_eq!(stopped.last_exit_code, Some(0));
    assert_eq!(stopped.last_error, None);
    assert_eq!(stopped.next_restart_at, None);
    let events_after_stop = event_count(&path);
    let stopped_again = registry
        .mark_stopped("sess-1", None, ts("2026-12-22T10:09:40Z"))
        .expect("idempotent stop");
    assert_eq!(stopped_again.updated_at, stopped.updated_at);
    assert_eq!(event_count(&path), events_after_stop);

    assert!(matches!(
        registry.mark_failed("sess-1", Some(1), "error", None, ts("2026-12-22T10:09:50Z")),
        Err(RegistryError::InvalidTransition {
            from: SessionState::Stopped,
            to: SessionState::Failed,
            ..
        })
    ));

    registry
        .set_desired_state("sess-1", DesiredState::Running, ts("2026-12-22T10:10:00Z"))
        .expect("desired running");
    let started_again = registry
        .mark_starting("sess-1", 3456, None, ts("2026-12-22T10:11:00Z"))
        .expect("start after stop");
    assert_eq!(started_again.restart_count, 1);
    registry
        .mark_running("sess-1", ts("2026-12-22T10:12:00Z"))
        .expect("run after stop");
    let reset = registry
        .reset_restart_count("sess-1", ts("2026-12-22T10:13:00Z"))
        .expect("reset restart count");
    assert_eq!(reset.restart_count, 0);
    assert!(matches!(
        registry.record_health("missing", ts("2026-12-22T10:13:00Z")),
        Err(RegistryError::NotFound(id)) if id == "missing"
    ));

    registry
        .create_session(
            &base_input(dir.path(), "sess-2", "meeting-two"),
            ts("2026-12-22T10:00:00Z"),
        )
        .expect("create second");
    registry
        .set_desired_state("sess-2", DesiredState::Stopped, ts("2026-12-22T10:00:30Z"))
        .expect("desired stopped for second");
    assert!(matches!(
        registry.mark_starting("sess-2", 111, None, ts("2026-12-22T10:01:00Z")),
        Err(RegistryError::UnexpectedDesiredState {
            desired: DesiredState::Stopped,
            expected: DesiredState::Running,
            ..
        })
    ));

    let kinds = event_kinds(&registry);
    for expected in [
        "session.starting",
        "session.running",
        "session.failed",
        "session.desired_state_changed",
        "session.stopped",
    ] {
        assert!(
            kinds.iter().any(|kind| kind == expected),
            "missing event {expected} in {kinds:?}"
        );
    }
    for event in registry.list_events_after(0, 1_000).unwrap() {
        assert_eq!(event.source, SUPERVISOR_SOURCE);
        assert!(!serde_json::to_string(&event.payload)
            .unwrap()
            .contains("credential"));
    }
}

#[test]
fn trash_excludes_routing_purge_rejects_active_and_cascades_credentials() {
    let dir = tempdir().unwrap();
    let path = db_path(dir.path());
    let registry = open_registry(dir.path());
    let now = ts("2026-12-22T10:00:00Z");

    for (id, slug) in [("sess-1", "sa3-130"), ("sess-2", "sa3-131")] {
        registry
            .create_session(
                &base_input(dir.path(), id, slug).with_credential_hash(hash(HASH_1)),
                now,
            )
            .expect("create session");
        registry
            .mark_starting(id, 1000, Some("boot-1"), now)
            .expect("starting");
        registry
            .mark_running(id, ts("2026-12-22T10:01:00Z"))
            .expect("running");
    }
    let routable: Vec<String> = registry
        .list_routable_sessions()
        .unwrap()
        .into_iter()
        .map(|session| session.id)
        .collect();
    assert_eq!(routable, vec!["sess-1", "sess-2"]);
    assert_eq!(
        registry
            .get_routable_session_by_slug("sa3-130")
            .unwrap()
            .unwrap()
            .id,
        "sess-1"
    );

    let trash_dir = dir.path().join("trash");
    let trash_path = trash_dir.join("sess-1-2026-12-22T10-05-00Z");
    let trashed = registry
        .trash_session("sess-1", &trash_path, ts("2026-12-22T10:05:00Z"))
        .expect("trash");
    assert_eq!(trashed.state, SessionState::Trashed);
    assert_eq!(trashed.desired_state, DesiredState::Stopped);
    assert_eq!(trashed.pid, None);
    assert_eq!(trashed.process_start_id, None);
    assert_eq!(trashed.next_restart_at, None);
    assert_eq!(trashed.trashed_at, Some(ts("2026-12-22T10:05:00Z")));
    assert_eq!(trashed.trash_path.as_deref(), Some(trash_path.as_path()));
    assert!(trashed.is_trashed());
    assert!(!trashed.is_routable());

    let routable: Vec<String> = registry
        .list_routable_sessions()
        .unwrap()
        .into_iter()
        .map(|session| session.id)
        .collect();
    assert_eq!(routable, vec!["sess-2"]);
    assert_eq!(
        registry.get_routable_session_by_slug("sa3-130").unwrap(),
        None
    );
    assert_eq!(
        registry
            .get_session_by_slug("sa3-130")
            .unwrap()
            .expect("trashed row still listed by slug")
            .state,
        SessionState::Trashed
    );
    let active_list: Vec<String> = registry
        .list_sessions(false)
        .unwrap()
        .into_iter()
        .map(|session| session.id)
        .collect();
    assert_eq!(active_list, vec!["sess-2"]);
    let all_list: Vec<String> = registry
        .list_sessions(true)
        .unwrap()
        .into_iter()
        .map(|session| session.id)
        .collect();
    assert_eq!(all_list, vec!["sess-1", "sess-2"]);
    assert_eq!(
        registry.get_credential_hash_by_slug("sa3-130").unwrap(),
        None
    );

    assert!(matches!(
        registry.trash_session("sess-1", &trash_dir.join("again"), ts("2026-12-22T10:06:00Z")),
        Err(RegistryError::AlreadyTrashed { id }) if id == "sess-1"
    ));
    assert!(matches!(
        registry.mark_running("sess-1", ts("2026-12-22T10:06:00Z")),
        Err(RegistryError::SessionTrashed { id }) if id == "sess-1"
    ));
    assert!(matches!(
        registry.set_desired_state(
            "sess-1",
            DesiredState::Running,
            ts("2026-12-22T10:06:00Z")
        ),
        Err(RegistryError::SessionTrashed { id }) if id == "sess-1"
    ));
    assert!(matches!(
        registry.update_display_cache("sess-1", Some("Nope"), ts("2026-12-22T10:06:00Z")),
        Err(RegistryError::SessionTrashed { id }) if id == "sess-1"
    ));
    assert!(matches!(
        registry.update_log_tail("sess-1", Some("tail"), ts("2026-12-22T10:06:00Z")),
        Err(RegistryError::SessionTrashed { id }) if id == "sess-1"
    ));
    assert!(matches!(
        registry.set_credential_hash(
            "sess-1",
            &hash(HASH_2),
            ts("2026-12-22T10:06:00Z")
        ),
        Err(RegistryError::SessionTrashed { id }) if id == "sess-1"
    ));

    assert!(matches!(
        registry.purge_session("sess-2"),
        Err(RegistryError::NotTrashed {
            id,
            state: SessionState::Running
        }) if id == "sess-2"
    ));
    assert!(matches!(
        registry.purge_session("missing"),
        Err(RegistryError::NotFound(id)) if id == "missing"
    ));
    assert!(
        registry.get_session("sess-2").unwrap().is_some(),
        "active session survives rejected purge"
    );
    assert_eq!(credential_count(&path), 2);

    let purged = registry.purge_session("sess-1").expect("purge trashed");
    assert_eq!(purged.id, "sess-1");
    assert_eq!(purged.slug, "sa3-130");
    assert_eq!(registry.get_session("sess-1").unwrap(), None);
    assert!(matches!(
        registry.get_credential_hash("sess-1"),
        Err(RegistryError::NotFound(id)) if id == "sess-1"
    ));
    assert_eq!(credential_count(&path), 1);
    assert_eq!(
        scalar_i64(
            &path,
            "SELECT COUNT(*) FROM session_credentials WHERE session_id = 'sess-2'"
        ),
        1
    );
    assert!(matches!(
        registry.purge_session("sess-1"),
        Err(RegistryError::NotFound(id)) if id == "sess-1"
    ));
    assert_eq!(
        event_kinds(&registry).last().map(String::as_str),
        Some("session.purged")
    );

    assert!(matches!(
        registry.trash_session(
            "sess-2",
            Path::new("trash/relative"),
            ts("2026-12-22T10:07:00Z")
        ),
        Err(RegistryError::Validation(ModelError::InvalidPath {
            field: "trash_path",
            ..
        }))
    ));
    let parent_escape = dir.path().join("trash/../escape");
    assert!(matches!(
        registry.trash_session("sess-2", &parent_escape, ts("2026-12-22T10:07:00Z")),
        Err(RegistryError::Validation(ModelError::InvalidPath {
            field: "trash_path",
            ..
        }))
    ));
    let s2 = registry.get_session("sess-2").unwrap().unwrap();
    assert!(matches!(
        registry.trash_session("sess-2", &s2.folder_path, ts("2026-12-22T10:07:00Z")),
        Err(RegistryError::Validation(ModelError::InvalidPath {
            field: "trash_path",
            ..
        }))
    ));
    assert!(matches!(
        registry.trash_session("sess-2", &s2.socket_path, ts("2026-12-22T10:07:00Z")),
        Err(RegistryError::Validation(ModelError::InvalidPath {
            field: "trash_path",
            ..
        }))
    ));
    assert!(matches!(
        registry.trash_session(
            "missing",
            &trash_dir.join("missing"),
            ts("2026-12-22T10:07:00Z")
        ),
        Err(RegistryError::NotFound(id)) if id == "missing"
    ));
}

#[test]
fn schema_constraints_and_foreign_keys_are_enforced() {
    let dir = tempdir().unwrap();
    let path = db_path(dir.path());
    let registry = open_registry(dir.path());
    registry
        .create_session(
            &base_input(dir.path(), "sess-1", "meeting-one"),
            ts("2026-12-22T10:00:00Z"),
        )
        .expect("create");
    let conn = db::open(&path).expect("raw writable connection");
    let timestamp = "2026-12-22T10:00:00.000Z";

    let insert_session = |id: &str,
                          slug: &str,
                          folder: &str,
                          socket: &str,
                          state: &str,
                          desired: &str,
                          pid: Option<i64>|
     -> rusqlite::Result<usize> {
        conn.execute(
            "INSERT INTO sessions
                (id, slug, folder_path, socket_path, state, desired_state, pid,
                 meeting_tags_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, '[]', ?8, ?8)",
            params![id, slug, folder, socket, state, desired, pid, timestamp],
        )
    };

    assert!(insert_session(
        "bad-state",
        "bad-state",
        "/tmp/f1",
        "/tmp/s1",
        "bogus",
        "running",
        None
    )
    .is_err());
    assert!(insert_session(
        "bad-desired",
        "bad-desired",
        "/tmp/f2",
        "/tmp/s2",
        "stopped",
        "paused",
        None
    )
    .is_err());
    assert!(insert_session(
        "bad-pid-stopped",
        "bad-pid-stopped",
        "/tmp/f3",
        "/tmp/s3",
        "stopped",
        "running",
        Some(123)
    )
    .is_err());
    assert!(insert_session(
        "missing-pid-running",
        "missing-pid-running",
        "/tmp/f4",
        "/tmp/s4",
        "running",
        "running",
        None
    )
    .is_err());
    assert!(insert_session(
        "trashed-no-path",
        "trashed-no-path",
        "/tmp/f5",
        "/tmp/s5",
        "trashed",
        "stopped",
        None
    )
    .is_err());
    assert!(insert_session(
        "duplicate-slug",
        "meeting-one",
        "/tmp/f6",
        "/tmp/s6",
        "stopped",
        "running",
        None
    )
    .is_err());
    assert!(conn
        .execute(
            "INSERT INTO session_credentials (session_id, hash, updated_at)
             VALUES ('missing', ?1, ?2)",
            params![HASH_1, timestamp]
        )
        .is_err());
}

#[test]
fn atomic_rollback_when_event_append_fails() {
    let dir = tempdir().unwrap();
    let path = db_path(dir.path());
    let registry = open_registry(dir.path());

    {
        let conn = db::open(&path).expect("raw db");
        conn.execute_batch(
            "CREATE TRIGGER fail_session_events
             BEFORE INSERT ON events
             BEGIN
                 SELECT RAISE(ABORT, 'forced event failure');
             END;",
        )
        .expect("create failing trigger");
    }

    let input = base_input(dir.path(), "sess-1", "meeting-one").with_credential_hash(hash(HASH_1));
    let error = registry
        .create_session(&input, ts("2026-12-22T10:00:00Z"))
        .expect_err("event failure aborts create");
    assert!(matches!(error, RegistryError::Events(_)));
    assert_eq!(session_count(&path), 0);
    assert_eq!(credential_count(&path), 0);
    assert_eq!(event_count(&path), 0);

    {
        let conn = db::open(&path).expect("raw db");
        conn.execute_batch("DROP TRIGGER fail_session_events;")
            .expect("drop trigger");
    }
    let created = registry
        .create_session(&input, ts("2026-12-22T10:00:00Z"))
        .expect("create after trigger removed");
    assert_eq!(session_count(&path), 1);
    assert_eq!(credential_count(&path), 1);
    assert_eq!(event_count(&path), 1);

    {
        let conn = db::open(&path).expect("raw db");
        conn.execute_batch(
            "CREATE TRIGGER fail_session_events
             BEFORE INSERT ON events
             BEGIN
                 SELECT RAISE(ABORT, 'forced event failure');
             END;",
        )
        .expect("recreate failing trigger");
    }
    let transition_error = registry
        .mark_starting("sess-1", 1234, Some("boot"), ts("2026-12-22T10:01:00Z"))
        .expect_err("event failure aborts transition");
    assert!(matches!(transition_error, RegistryError::Events(_)));
    let unchanged = registry.get_session("sess-1").unwrap().unwrap();
    assert_eq!(unchanged, created);
    assert_eq!(event_count(&path), 1);

    {
        let conn = db::open(&path).expect("raw db");
        conn.execute_batch("DROP TRIGGER fail_session_events;")
            .expect("drop trigger");
    }
    let started = registry
        .mark_starting("sess-1", 1234, Some("boot"), ts("2026-12-22T10:01:00Z"))
        .expect("transition after trigger removed");
    assert_eq!(started.state, SessionState::Starting);
    assert_eq!(event_count(&path), 2);
}

#[test]
fn concurrent_creation_enforces_unique_slug() {
    let dir = tempdir().unwrap();
    let path = db_path(dir.path());
    let registry = open_registry(dir.path());
    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for index in 0..2usize {
        let registry = registry.clone();
        let barrier = Arc::clone(&barrier);
        let dir = dir.path().to_path_buf();
        handles.push(thread::spawn(move || {
            let id = format!("sess-{index}");
            let input = NewSession::new(
                id.clone(),
                "shared-slug",
                dir.join("sessions").join(&id),
                dir.join("run").join(format!("{id}.sock")),
            );
            barrier.wait();
            registry.create_session(&input, ts("2026-12-22T10:00:00Z"))
        }));
    }
    let results: Vec<Result<SessionRecord, RegistryError>> = handles
        .into_iter()
        .map(|handle| handle.join().expect("thread panicked"))
        .collect();
    let successes = results.iter().filter(|result| result.is_ok()).count();
    let conflicts = results
        .iter()
        .filter(|result| matches!(result, Err(RegistryError::Conflict { field: "slug" })))
        .count();
    assert_eq!(successes, 1, "results: {results:?}");
    assert_eq!(conflicts, 1, "results: {results:?}");
    assert_eq!(session_count(&path), 1);
    assert_eq!(event_count(&path), 1);
    let sessions = registry.list_sessions(true).unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].slug, "shared-slug");
}

#[test]
fn events_are_monotonic_scoped_and_ordered() {
    let dir = tempdir().unwrap();
    let path = db_path(dir.path());
    let registry = open_registry(dir.path());
    let now = ts("2026-12-22T10:00:00Z");

    registry
        .create_session(
            &base_input(dir.path(), "sess-1", "meeting-one").with_credential_hash(hash(HASH_1)),
            now,
        )
        .expect("create");
    registry
        .mark_starting("sess-1", 1000, Some("boot-1"), now)
        .expect("starting");
    registry
        .mark_running("sess-1", ts("2026-12-22T10:01:00Z"))
        .expect("running");
    registry
        .set_credential_hash("sess-1", &hash(HASH_2), ts("2026-12-22T10:02:00Z"))
        .expect("reset credential");
    registry
        .mark_failed(
            "sess-1",
            Some(1),
            "crash",
            Some(ts("2026-12-22T10:04:00Z")),
            ts("2026-12-22T10:03:00Z"),
        )
        .expect("failed");
    registry
        .set_desired_state("sess-1", DesiredState::Stopped, ts("2026-12-22T10:05:00Z"))
        .expect("desired stopped");
    registry
        .mark_stopped("sess-1", Some(0), ts("2026-12-22T10:06:00Z"))
        .expect("stopped");
    registry
        .trash_session(
            "sess-1",
            &dir.path().join("trash/sess-1"),
            ts("2026-12-22T10:07:00Z"),
        )
        .expect("trash");
    registry.purge_session("sess-1").expect("purge");

    let events = registry.list_events_after(0, 1_000).unwrap();
    let kinds: Vec<&str> = events.iter().map(|event| event.kind.as_str()).collect();
    assert_eq!(
        kinds,
        vec![
            "session.created",
            "session.starting",
            "session.running",
            "session.credential_reset",
            "session.failed",
            "session.desired_state_changed",
            "session.stopped",
            "session.trashed",
            "session.purged",
        ]
    );
    for pair in events.windows(2) {
        assert!(pair[1].id > pair[0].id);
    }
    for event in &events {
        assert_eq!(event.source, SUPERVISOR_SOURCE);
        assert_eq!(event.key.as_deref(), Some("sess-1"));
        let payload = serde_json::to_string(&event.payload).unwrap();
        assert!(!payload.contains(HASH_1));
        assert!(!payload.contains(HASH_2));
        let object = event.payload.as_object().expect("payload object");
        assert!(!object.contains_key("hash"));
        assert!(!object.contains_key("credential_hash"));
    }

    let first_page = registry.list_events_after(0, 2).unwrap();
    assert_eq!(first_page.len(), 2);
    let second_page = registry
        .list_events_after(first_page.last().unwrap().id, 100)
        .unwrap();
    assert_eq!(second_page.len(), events.len() - 2);
    assert_eq!(second_page[0].id, events[2].id);

    let custom = registry
        .append_event(
            &NewEvent::new(
                "supervisor.custom",
                SUPERVISOR_SOURCE,
                Severity::Info,
                json!({"ok": true}),
            )
            .with_key("sess-1"),
        )
        .expect("append custom event");
    assert_eq!(custom.kind, "supervisor.custom");
    assert_eq!(
        registry
            .list_events_after(custom.id - 1, 10)
            .unwrap()
            .first()
            .unwrap()
            .id,
        custom.id
    );

    registry
        .operation_store()
        .unwrap()
        .create("meeting.sync", Some("sa3-130"), None, Some("tester"))
        .expect("create operation");
    let operations = registry.list_operations(10).unwrap();
    assert_eq!(operations.len(), 1);
    assert_eq!(operations[0].kind, "meeting.sync");
    assert_eq!(session_count(&path), 0);
}

#[test]
fn bound_text_respects_byte_limits_and_utf8_boundaries() {
    let bounded = bound_text("a\0ééé", 5);
    assert_eq!(bounded, "aéé");
    assert_eq!(bounded.len(), 5);
    assert_eq!(bound_text("", MAX_ERROR_BYTES), "");
    assert!(
        bound_text(&"é".repeat(MAX_LOG_TAIL_BYTES), MAX_LOG_TAIL_BYTES).len() <= MAX_LOG_TAIL_BYTES
    );
}
