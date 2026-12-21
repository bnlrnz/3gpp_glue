use std::sync::mpsc;
use std::time::Duration;

use glue_core::events::Severity;
use glue_core::ops::{OperationStatus, OperationStore, INTERRUPTED_ERROR};
use glue_core::task::{SubmitOutcome, TaskError, TaskRunner};
use serde_json::json;
use tempfile::tempdir;

fn accepted(outcome: SubmitOutcome) -> glue_core::Operation {
    match outcome {
        SubmitOutcome::Accepted(operation) => operation,
        SubmitOutcome::Busy { resource, existing } => {
            panic!("expected accepted, got Busy for {resource:?} / {existing:?}")
        }
    }
}

#[test]
fn success_persists_operation_and_emits_transition_events() {
    let dir = tempdir().expect("tempdir");
    let runner = TaskRunner::new(dir.path(), "specs", 2).expect("runner");
    assert_eq!(runner.source(), "specs");
    assert_eq!(runner.max_concurrency(), 2);
    assert_eq!(runner.db_path(), dir.path().join("operations.db"));
    assert_eq!(runner.lock_dir(), dir.path().join("locks"));
    assert!(runner.db_path().exists());
    assert!(runner.lock_dir().is_dir());

    let operation = accepted(
        runner
            .submit(
                "specs.refresh",
                Some("archive/specs"),
                Some(r#"{"full":true}"#),
                Some("operator"),
                || Ok(Some(r#"{"files":3}"#.to_owned())),
            )
            .expect("submit"),
    );
    assert_eq!(operation.status, OperationStatus::Queued);
    assert_eq!(operation.kind, "specs.refresh");
    assert_eq!(operation.resource.as_deref(), Some("archive/specs"));
    assert_eq!(operation.params_json.as_deref(), Some(r#"{"full":true}"#));
    assert_eq!(operation.requested_by.as_deref(), Some("operator"));

    let finished = runner
        .wait(operation.id, Duration::from_secs(10))
        .expect("wait")
        .expect("terminal");
    assert_eq!(finished.status, OperationStatus::Succeeded);
    assert_eq!(finished.result.as_deref(), Some(r#"{"files":3}"#));
    assert_eq!(finished.error, None);
    assert_eq!(finished.owner_pid, Some(i64::from(std::process::id())));
    assert!(finished.started_at.is_some());
    assert!(finished.finished_at.is_some());

    let events = runner.events().list_after(0, 100).expect("events");
    let kinds: Vec<&str> = events.iter().map(|event| event.kind.as_str()).collect();
    assert_eq!(
        kinds,
        vec![
            "operation.queued",
            "operation.started",
            "operation.succeeded"
        ]
    );
    for event in &events {
        assert_eq!(event.source, "specs");
        assert_eq!(event.severity, Severity::Info);
        assert_eq!(event.operation_id, Some(operation.id));
        assert_eq!(event.key.as_deref(), Some("archive/specs"));
        assert_eq!(event.payload["operation_id"], json!(operation.id));
        assert_eq!(event.payload["kind"], "specs.refresh");
    }
    assert_eq!(events[2].payload["result"], r#"{"files":3}"#);

    // The operation is readable through an independent store instance.
    let store = OperationStore::open(runner.db_path()).expect("store");
    let persisted = store.get(operation.id).expect("get").expect("present");
    assert_eq!(persisted, finished);
    assert!(store.list_active().expect("active").is_empty());

    let db_path = runner.db_path().to_path_buf();
    drop(runner);
    let reopened = OperationStore::open(&db_path).expect("reopen");
    assert_eq!(
        reopened
            .get(operation.id)
            .expect("get")
            .expect("present")
            .status,
        OperationStatus::Succeeded
    );
}

#[test]
fn failure_records_error_releases_lock_and_allows_rerun() {
    let dir = tempdir().expect("tempdir");
    let runner = TaskRunner::new(dir.path(), "scas", 1).expect("runner");

    let first = accepted(
        runner
            .submit("scas.rebuild", Some("canonical-db"), None, None, || {
                Err("zip was corrupt".to_owned())
            })
            .expect("submit"),
    );
    let failed = runner
        .wait(first.id, Duration::from_secs(10))
        .expect("wait")
        .expect("terminal");
    assert_eq!(failed.status, OperationStatus::Failed);
    assert_eq!(failed.error.as_deref(), Some("zip was corrupt"));
    assert_eq!(failed.result, None);
    assert!(failed.finished_at.is_some());

    let events = runner.events().list_after(0, 100).expect("events");
    let failed_event = events.last().expect("failed event");
    assert_eq!(failed_event.kind, "operation.failed");
    assert_eq!(failed_event.severity, Severity::Error);
    assert_eq!(failed_event.operation_id, Some(first.id));
    assert_eq!(failed_event.payload["error"], "zip was corrupt");

    // The failed task released its resource lock; an explicit rerun succeeds.
    let second = accepted(
        runner
            .submit("scas.rebuild", Some("canonical-db"), None, None, || {
                Ok(Some(r#"{"ok":true}"#.to_owned()))
            })
            .expect("resubmit"),
    );
    assert_ne!(second.id, first.id);
    let succeeded = runner
        .wait(second.id, Duration::from_secs(10))
        .expect("wait")
        .expect("terminal");
    assert_eq!(succeeded.status, OperationStatus::Succeeded);
    assert_eq!(succeeded.result.as_deref(), Some(r#"{"ok":true}"#));

    // Both attempts remain persisted.
    assert_eq!(runner.ops().list(10).expect("list").len(), 2);
}

#[test]
fn panic_becomes_failed_operation_and_releases_lock() {
    let dir = tempdir().expect("tempdir");
    let runner = TaskRunner::new(dir.path(), "stats", 1).expect("runner");

    let panicking = accepted(
        runner
            .submit("stats.render", Some("chart-1"), None, None, || {
                panic!("kaboom in task")
            })
            .expect("submit"),
    );
    let failed = runner
        .wait(panicking.id, Duration::from_secs(10))
        .expect("wait")
        .expect("terminal");
    assert_eq!(failed.status, OperationStatus::Failed);
    let error = failed.error.expect("panic error");
    assert!(error.contains("panic: kaboom in task"), "error: {error}");

    let events = runner.events().list_after(0, 100).expect("events");
    let last = events.last().expect("event");
    assert_eq!(last.kind, "operation.failed");
    assert_eq!(last.severity, Severity::Error);
    assert!(last.payload["error"]
        .as_str()
        .expect("error string")
        .contains("kaboom in task"));

    let rerun = accepted(
        runner
            .submit("stats.render", Some("chart-1"), None, None, || {
                Ok(Some("done".to_owned()))
            })
            .expect("rerun"),
    );
    let done = runner
        .wait(rerun.id, Duration::from_secs(10))
        .expect("wait")
        .expect("terminal");
    assert_eq!(done.status, OperationStatus::Succeeded);
}

#[test]
fn same_resource_overlap_is_busy_and_other_resources_run_concurrently() {
    let dir = tempdir().expect("tempdir");
    let runner = TaskRunner::new(dir.path(), "hub", 2).expect("runner");

    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let first = accepted(
        runner
            .submit("job.long", Some("resource-a"), None, None, move || {
                started_tx.send(()).expect("signal started");
                let _ = release_rx.recv();
                Ok(Some("a".to_owned()))
            })
            .expect("submit first"),
    );
    started_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("first task started");

    let running = runner.operation(first.id).expect("get").expect("present");
    assert_eq!(running.status, OperationStatus::Running);

    let events_before_busy = runner
        .events()
        .list_after(0, 100)
        .expect("events before busy")
        .len();
    let busy = runner
        .submit("job.duplicate", Some("resource-a"), None, None, || Ok(None))
        .expect("submit duplicate");
    match busy {
        SubmitOutcome::Busy { resource, existing } => {
            assert_eq!(resource, "resource-a");
            let existing = existing.expect("existing active operation");
            assert_eq!(existing.id, first.id);
            assert_eq!(existing.kind, "job.long");
            assert_eq!(existing.status, OperationStatus::Running);
        }
        other => panic!("expected Busy, got {other:?}"),
    }
    // Rejected overlap did not create an operation row or queued event.
    assert_eq!(runner.ops().list(10).expect("list").len(), 1);
    assert_eq!(
        runner.events().list_after(0, 100).expect("events").len(),
        events_before_busy
    );

    // A different resource uses the second worker while the first is blocked.
    let second = accepted(
        runner
            .submit("job.short", Some("resource-b"), None, None, || {
                Ok(Some("b".to_owned()))
            })
            .expect("submit second"),
    );
    let second_done = runner
        .wait(second.id, Duration::from_secs(10))
        .expect("wait second")
        .expect("second terminal");
    assert_eq!(second_done.status, OperationStatus::Succeeded);
    assert_eq!(second_done.result.as_deref(), Some("b"));
    assert_eq!(
        runner
            .operation(first.id)
            .expect("get")
            .expect("present")
            .status,
        OperationStatus::Running
    );

    release_tx.send(()).expect("release first");
    drop(release_tx);
    let first_done = runner
        .wait(first.id, Duration::from_secs(10))
        .expect("wait first")
        .expect("first terminal");
    assert_eq!(first_done.status, OperationStatus::Succeeded);
    assert_eq!(first_done.result.as_deref(), Some("a"));
}

#[test]
fn max_concurrency_one_queues_second_operation_until_first_finishes() {
    let dir = tempdir().expect("tempdir");
    let runner = TaskRunner::new(dir.path(), "hub", 1).expect("runner");

    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let first = accepted(
        runner
            .submit("job.first", Some("res-1"), None, None, move || {
                started_tx.send(()).expect("started");
                let _ = release_rx.recv();
                Ok(Some("first".to_owned()))
            })
            .expect("submit first"),
    );
    started_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("first started");

    let second = accepted(
        runner
            .submit("job.second", Some("res-2"), None, None, || {
                Ok(Some("second".to_owned()))
            })
            .expect("submit second"),
    );
    assert!(runner
        .wait(second.id, Duration::from_millis(150))
        .expect("wait second")
        .is_none());
    let second_row = runner.operation(second.id).expect("get").expect("present");
    assert_eq!(second_row.status, OperationStatus::Queued);

    release_tx.send(()).expect("release first");
    drop(release_tx);
    let first_done = runner
        .wait(first.id, Duration::from_secs(10))
        .expect("wait first")
        .expect("first terminal");
    assert_eq!(first_done.status, OperationStatus::Succeeded);
    let second_done = runner
        .wait(second.id, Duration::from_secs(10))
        .expect("wait second")
        .expect("second terminal");
    assert_eq!(second_done.status, OperationStatus::Succeeded);
    assert_eq!(second_done.result.as_deref(), Some("second"));
}

#[test]
fn startup_reconciliation_marks_orphans_and_emits_events() {
    let dir = tempdir().expect("tempdir");
    let runner = TaskRunner::new(dir.path(), "hub", 1).expect("runner");

    let dead_pid = 2_000_000_000_i64;
    let dead = runner
        .ops()
        .create("job.dead", Some("dead-res"), Some("{}"), None)
        .expect("create dead");
    runner.ops().start(dead.id, dead_pid).expect("start dead");

    let live = runner
        .ops()
        .create("job.live", Some("live-res"), None, None)
        .expect("create live");
    runner
        .ops()
        .start(live.id, i64::from(std::process::id()))
        .expect("start live");

    let ownerless = runner
        .ops()
        .create("job.queued", Some("queued-res"), None, None)
        .expect("create queued");

    let terminal = runner
        .ops()
        .create("job.done", Some("done-res"), None, None)
        .expect("create terminal");
    runner
        .ops()
        .start(terminal.id, dead_pid)
        .expect("start terminal");
    runner
        .ops()
        .finish(
            terminal.id,
            OperationStatus::Failed,
            None,
            Some("old error"),
        )
        .expect("finish terminal");

    let interrupted = runner.reconcile_startup().expect("reconcile");
    let interrupted_ids: Vec<i64> = interrupted.iter().map(|op| op.id).collect();
    assert_eq!(interrupted_ids, vec![dead.id, ownerless.id]);
    for operation in &interrupted {
        assert_eq!(operation.status, OperationStatus::Interrupted);
        assert_eq!(operation.error.as_deref(), Some(INTERRUPTED_ERROR));
        assert!(operation.finished_at.is_some());
    }

    let live_row = runner.operation(live.id).expect("get").expect("present");
    assert_eq!(live_row.status, OperationStatus::Running);
    let terminal_row = runner
        .operation(terminal.id)
        .expect("get")
        .expect("present");
    assert_eq!(terminal_row.status, OperationStatus::Failed);
    assert_eq!(terminal_row.error.as_deref(), Some("old error"));

    let events = runner.events().list_after(0, 100).expect("events");
    assert_eq!(events.len(), 2);
    for event in &events {
        assert_eq!(event.kind, "operation.interrupted");
        assert_eq!(event.source, "hub");
        assert_eq!(event.severity, Severity::Warning);
        assert!(["dead-res", "queued-res"].contains(&event.key.as_deref().unwrap()));
        assert!(matches!(event.operation_id, Some(id) if id == dead.id || id == ownerless.id));
        assert_eq!(event.payload["status"], "interrupted");
    }

    // Reconcile is idempotent and terminal/interrupted rows are history.
    assert!(runner.reconcile_startup().expect("again").is_empty());
    assert_eq!(runner.events().list_after(0, 100).expect("events").len(), 2);

    // A fresh runner on the same state directory sees the same reconciliation
    // result without duplicating work.
    drop(runner);
    let restarted = TaskRunner::new(dir.path(), "hub", 1).expect("restarted");
    assert!(restarted
        .reconcile_startup()
        .expect("fresh reconcile")
        .is_empty());
    let reopened = OperationStore::open(restarted.db_path()).expect("reopen");
    assert_eq!(
        reopened.get(dead.id).expect("get").expect("present").status,
        OperationStatus::Interrupted
    );
    assert_eq!(
        reopened.get(live.id).expect("get").expect("present").status,
        OperationStatus::Running
    );
}

#[test]
fn explicit_paths_shutdown_and_configuration_validation() {
    let dir = tempdir().expect("tempdir");

    assert!(matches!(
        TaskRunner::new(dir.path(), "hub", 0),
        Err(TaskError::InvalidConfig(_))
    ));
    assert!(matches!(
        TaskRunner::new(dir.path(), "   ", 1),
        Err(TaskError::InvalidConfig(_))
    ));

    let db_path = dir.path().join("custom").join("role.db");
    let lock_dir = dir.path().join("custom-locks");
    let runner = TaskRunner::with_paths(&db_path, &lock_dir, "scas", 1).expect("with_paths");
    assert_eq!(runner.db_path(), db_path);
    assert_eq!(runner.lock_dir(), lock_dir);
    assert!(lock_dir.is_dir());

    let operation = accepted(
        runner
            .submit("job.any", None, None, None, || Ok(Some("ok".to_owned())))
            .expect("submit"),
    );
    let done = runner
        .wait(operation.id, Duration::from_secs(10))
        .expect("wait")
        .expect("terminal");
    assert_eq!(done.status, OperationStatus::Succeeded);
    assert_eq!(done.resource, None);

    runner.shutdown();
    runner.shutdown();
    assert!(matches!(
        runner.submit("job.after", None, None, None, || Ok(None)),
        Err(TaskError::Closed)
    ));
    assert_eq!(runner.ops().list(10).expect("list").len(), 1);
}
