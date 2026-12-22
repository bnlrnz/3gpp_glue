//! SCAS control database, task runner and processor log helper tests (S3-05).

use std::fs;
use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Utc};
use glue_core::db;
use glue_core::task::SubmitOutcome;
use glue_core::{NewEvent, OperationStatus, Severity, INTERRUPTED_ERROR};
use glue_scas::control::{
    append_update_log, format_log_line, open_task_runner, scas_migrations, LogEntry, LogLevel,
    ScasControlStore, SCAS_MIGRATIONS, SCAS_SOURCE,
};
use serde_json::json;
use tempfile::tempdir;

fn schema_migrations(path: &Path) -> Vec<(i64, String)> {
    let conn = db::open(path).unwrap();
    let mut statement = conn
        .prepare("SELECT version, name FROM schema_migrations ORDER BY version")
        .unwrap();
    let rows = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    rows
}

fn tables(path: &Path) -> Vec<String> {
    let conn = db::open(path).unwrap();
    let mut statement = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
        .unwrap();
    statement
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn timestamp(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .unwrap()
        .with_timezone(&Utc)
}

#[test]
fn open_creates_parent_core_schema_and_core_migration() {
    let dir = tempdir().unwrap();
    let state = dir.path().join("nested").join("state");
    let db_path = ScasControlStore::path_for_state_dir(&state);
    assert_eq!(db_path, state.join("operations.db"));
    assert!(scas_migrations().is_empty());
    assert!(SCAS_MIGRATIONS.is_empty());

    let store = ScasControlStore::open(&db_path).unwrap();
    assert_eq!(store.path(), db_path);
    assert!(db_path.is_file());

    let tables = tables(&db_path);
    for expected in ["events", "operations", "schema_migrations"] {
        assert!(
            tables.iter().any(|name| name == expected),
            "missing table {expected} in {tables:?}"
        );
    }
    assert_eq!(
        schema_migrations(&db_path),
        vec![(1, "core_operations_events".to_owned())]
    );
}

#[test]
fn reopening_store_is_idempotent_and_preserves_operations_and_events() {
    let dir = tempdir().unwrap();
    let state = dir.path().join("state");
    let db_path = ScasControlStore::path_for_state_dir(&state);
    let store = ScasControlStore::open(&db_path).unwrap();

    let operation = store
        .operation_store()
        .unwrap()
        .create(
            "scas.rebuild",
            Some("scas.database"),
            Some(r#"{"reason":"test"}"#),
            Some("tester"),
        )
        .unwrap();
    let event = store
        .append_event(
            &NewEvent::new(
                "scas.rebuilt",
                SCAS_SOURCE,
                Severity::Info,
                json!({"operation_id": operation.id, "ok": true}),
            )
            .with_key("scas.database"),
        )
        .unwrap();
    drop(store);

    let reopened = ScasControlStore::open(&db_path).unwrap();
    assert_eq!(reopened.path(), db_path);
    let operations = reopened.list_operations(10).unwrap();
    assert_eq!(operations.len(), 1);
    assert_eq!(operations[0].id, operation.id);
    assert_eq!(operations[0].kind, "scas.rebuild");
    assert_eq!(operations[0].status, OperationStatus::Queued);
    assert_eq!(
        operations[0].params_json.as_deref(),
        Some(r#"{"reason":"test"}"#)
    );

    let events = reopened.list_events_after(0, 10).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].id, event.id);
    assert_eq!(events[0].kind, "scas.rebuilt");
    assert_eq!(events[0].source, "scas");
    assert_eq!(
        events[0].payload,
        json!({"operation_id": operation.id, "ok": true})
    );
    assert_eq!(
        reopened.event_log().unwrap().get(event.id).unwrap(),
        Some(event)
    );

    assert_eq!(
        schema_migrations(&db_path),
        vec![(1, "core_operations_events".to_owned())]
    );
}

#[test]
fn open_task_runner_creates_state_dirs_and_runs_submitted_operation() {
    let dir = tempdir().unwrap();
    let state = dir.path().join("scas-state");
    let runner = open_task_runner(&state, 1).unwrap();

    assert_eq!(runner.source(), SCAS_SOURCE);
    assert_eq!(runner.source(), "scas");
    assert_eq!(
        runner.db_path(),
        ScasControlStore::path_for_state_dir(&state)
    );
    assert!(state.join("locks").is_dir());
    assert!(runner.db_path().is_file());

    let submitted = runner
        .submit(
            "scas.noop",
            Some("scas.test"),
            Some("{}"),
            Some("tester"),
            || Ok(Some("done".to_owned())),
        )
        .unwrap();
    let operation = match submitted {
        SubmitOutcome::Accepted(operation) => operation,
        SubmitOutcome::Busy { resource, .. } => panic!("unexpected busy on {resource}"),
    };
    let finished = runner
        .wait(operation.id, Duration::from_secs(5))
        .unwrap()
        .expect("operation finished");
    assert_eq!(finished.status, OperationStatus::Succeeded);
    assert_eq!(finished.result.as_deref(), Some("done"));

    let events = runner.events().for_operation(operation.id, 100).unwrap();
    assert!(events.iter().any(|event| event.kind == "operation.queued"));
    assert!(events.iter().any(|event| event.kind == "operation.started"));
    assert!(events
        .iter()
        .any(|event| event.kind == "operation.succeeded"));
    assert!(events.iter().all(|event| event.source == SCAS_SOURCE));

    runner.shutdown();
}

#[test]
fn open_task_runner_reconciles_orphaned_operations() {
    let dir = tempdir().unwrap();
    let state = dir.path().join("scas-state");
    let db_path = ScasControlStore::path_for_state_dir(&state);
    let store = ScasControlStore::open(&db_path).unwrap();
    let operations = store.operation_store().unwrap();
    let orphan = operations
        .create(
            "scas.rebuild",
            Some("scas.database"),
            Some("{}"),
            Some("tester"),
        )
        .unwrap();
    let started = operations.start(orphan.id, i64::from(i32::MAX)).unwrap();
    assert_eq!(started.status, OperationStatus::Running);
    drop(operations);
    drop(store);

    let runner = open_task_runner(&state, 1).unwrap();
    let reconciled = runner
        .operation(orphan.id)
        .unwrap()
        .expect("orphan row retained");
    assert_eq!(reconciled.status, OperationStatus::Interrupted);
    assert_eq!(reconciled.error.as_deref(), Some(INTERRUPTED_ERROR));
    let events = runner.events().for_operation(orphan.id, 10).unwrap();
    assert!(events
        .iter()
        .any(|event| event.kind == "operation.interrupted" && event.source == SCAS_SOURCE));
    runner.shutdown();

    // A second reconciliation is a no-op for already interrupted rows.
    let restarted = open_task_runner(&state, 1).unwrap();
    assert_eq!(
        restarted.operation(orphan.id).unwrap().unwrap().status,
        OperationStatus::Interrupted
    );
    assert!(
        restarted
            .events()
            .for_operation(orphan.id, 10)
            .unwrap()
            .iter()
            .filter(|event| event.kind == "operation.interrupted")
            .count()
            == 1
    );
    restarted.shutdown();
}

#[test]
fn processor_log_helpers_format_and_append_exact_lines() {
    let dir = tempdir().unwrap();
    let log_path = dir.path().join("logs").join("update.log");

    assert_eq!(
        format_log_line(LogLevel::Info, "message", timestamp("2026-12-22T09:08:07Z")),
        "2026-12-22 09:08:07 [INFO ] message"
    );
    assert_eq!(
        format_log_line(LogLevel::Warn, "message", timestamp("2026-12-22T09:08:07Z")),
        "2026-12-22 09:08:07 [WARN ] message"
    );
    assert_eq!(
        format_log_line(
            LogLevel::Debug,
            "message",
            timestamp("2026-12-22T09:08:07Z")
        ),
        "2026-12-22 09:08:07 [DEBUG] message"
    );
    assert_eq!(
        format_log_line(
            LogLevel::Error,
            "message",
            timestamp("2026-12-22T09:08:07Z")
        ),
        "2026-12-22 09:08:07 [ERROR] message"
    );

    append_update_log(
        &log_path,
        &[LogEntry::at(
            timestamp("2026-12-22T09:08:07Z"),
            LogLevel::Info,
            "ingest finished",
        )],
    )
    .unwrap();
    // Convenience constructor uses the current UTC clock and remains append-only.
    let now_line = LogEntry::new(LogLevel::Warn, "current").format_line();
    assert!(now_line.ends_with(" [WARN ] current"));
    assert_eq!(now_line.len(), 19 + " [WARN ] current".len());
    append_update_log(&log_path, &[LogEntry::new(LogLevel::Warn, "current")]).unwrap();

    let contents = fs::read_to_string(&log_path).unwrap();
    let mut lines = contents.lines();
    assert_eq!(
        lines.next(),
        Some("2026-12-22 09:08:07 [INFO ] ingest finished")
    );
    let second = lines.next().expect("second line");
    assert!(second.ends_with(" [WARN ] current"));
    assert!(lines.next().is_none());
}
