use glue_core::ops::{
    process_is_alive, OperationStatus, OperationStore, OpsError, INTERRUPTED_ERROR,
};
use glue_core::{core_migrations, run_migrations, CORE_MIGRATIONS};
use serde_json::json;
use tempfile::tempdir;

#[test]
fn core_migrations_are_valid_idempotent_and_shared() {
    assert_eq!(core_migrations(), CORE_MIGRATIONS);
    assert_eq!(CORE_MIGRATIONS[0].version, 1);
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("ops.db");
    let mut conn = glue_core::open(&path).expect("open");
    run_migrations(&mut conn, CORE_MIGRATIONS).expect("first run");
    run_migrations(&mut conn, CORE_MIGRATIONS).expect("second run is a no-op");
    let count: i64 = conn
        .query_row("SELECT count(*) FROM schema_migrations", [], |row| {
            row.get(0)
        })
        .expect("count migrations");
    assert_eq!(count, CORE_MIGRATIONS.len() as i64);
}

#[test]
fn create_start_finish_persists_across_reopen() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("nested").join("ops.db");

    let created = {
        let store = OperationStore::open(&path).expect("open store");
        assert_eq!(store.path(), path);
        let op = store
            .create(
                "specs.refresh",
                Some("archive:specs"),
                Some(r#"{"full":true}"#),
                Some("operator"),
            )
            .expect("create");
        assert_eq!(op.kind, "specs.refresh");
        assert_eq!(op.resource.as_deref(), Some("archive:specs"));
        assert_eq!(op.status, OperationStatus::Queued);
        assert_eq!(op.params_json.as_deref(), Some(r#"{"full":true}"#));
        assert_eq!(op.requested_by.as_deref(), Some("operator"));
        assert_eq!(op.owner_pid, None);
        assert_eq!(op.started_at, None);
        assert_eq!(op.finished_at, None);

        let started = store.start(op.id, 4242).expect("start");
        assert_eq!(started.status, OperationStatus::Running);
        assert_eq!(started.owner_pid, Some(4242));
        assert!(started.started_at.is_some());
        assert!(started.finished_at.is_none());
        assert_eq!(started.created_at, op.created_at);

        let finished = store
            .finish(
                op.id,
                OperationStatus::Succeeded,
                Some(r#"{"files":3}"#),
                None,
            )
            .expect("finish");
        assert_eq!(finished.status, OperationStatus::Succeeded);
        assert_eq!(finished.result.as_deref(), Some(r#"{"files":3}"#));
        assert_eq!(finished.error, None);
        assert!(finished.finished_at.is_some());
        op.id
    };

    let reopened = OperationStore::open(&path).expect("reopen");
    let op = reopened.get(created).expect("get").expect("present");
    assert_eq!(op.status, OperationStatus::Succeeded);
    assert_eq!(op.owner_pid, Some(4242));
    assert_eq!(op.result.as_deref(), Some(r#"{"files":3}"#));
    assert_eq!(op.requested_by.as_deref(), Some("operator"));
}

#[test]
fn status_serializes_snake_case_and_roundtrips() {
    for status in [
        OperationStatus::Queued,
        OperationStatus::Running,
        OperationStatus::Succeeded,
        OperationStatus::Failed,
        OperationStatus::Interrupted,
        OperationStatus::Cancelled,
    ] {
        let encoded = serde_json::to_string(&status).expect("serialize");
        assert_eq!(encoded, format!("\"{}\"", status.as_str()));
        let decoded: OperationStatus = serde_json::from_str(&encoded).expect("deserialize");
        assert_eq!(decoded, status);
        assert_eq!(status.is_active(), !status.is_terminal());
    }
}

#[test]
fn invalid_transitions_and_missing_ids_are_typed_errors() {
    let dir = tempdir().expect("tempdir");
    let store = OperationStore::open(dir.path().join("ops.db")).expect("open");

    let op = store.create("demo", None, None, None).expect("create");

    // Cannot finish a queued operation directly.
    match store.finish(op.id, OperationStatus::Succeeded, None, None) {
        Err(OpsError::InvalidTransition { id, from, to }) => {
            assert_eq!(id, op.id);
            assert_eq!(from, OperationStatus::Queued);
            assert_eq!(to, OperationStatus::Succeeded);
        }
        other => panic!("expected InvalidTransition, got {other:?}"),
    }
    assert_eq!(
        store.get(op.id).expect("get").expect("row").status,
        OperationStatus::Queued
    );

    store.start(op.id, 1).expect("start");
    // Running cannot be started again.
    assert!(matches!(
        store.start(op.id, 2),
        Err(OpsError::InvalidTransition {
            from: OperationStatus::Running,
            to: OperationStatus::Running,
            ..
        })
    ));
    // Non-terminal target rejected.
    assert!(matches!(
        store.finish(op.id, OperationStatus::Running, None, None),
        Err(OpsError::InvalidTransition {
            from: OperationStatus::Running,
            to: OperationStatus::Running,
            ..
        })
    ));
    assert!(matches!(
        store.finish(op.id, OperationStatus::Queued, None, None),
        Err(OpsError::InvalidTransition {
            from: OperationStatus::Running,
            to: OperationStatus::Queued,
            ..
        })
    ));

    store
        .finish(op.id, OperationStatus::Failed, None, Some("boom"))
        .expect("finish failed");
    // Terminal rows cannot transition again.
    assert!(matches!(
        store.finish(op.id, OperationStatus::Succeeded, None, None),
        Err(OpsError::InvalidTransition {
            from: OperationStatus::Failed,
            to: OperationStatus::Succeeded,
            ..
        })
    ));
    assert!(matches!(
        store.start(op.id, 3),
        Err(OpsError::InvalidTransition {
            from: OperationStatus::Failed,
            to: OperationStatus::Running,
            ..
        })
    ));

    assert!(matches!(store.get(999_999), Ok(None)));
    assert!(matches!(
        store.start(999_999, 1),
        Err(OpsError::NotFound(999_999))
    ));
    assert!(matches!(
        store.finish(999_999, OperationStatus::Cancelled, None, None),
        Err(OpsError::NotFound(999_999))
    ));
}

#[test]
fn rejects_empty_kind_or_resource() {
    let dir = tempdir().expect("tempdir");
    let store = OperationStore::open(dir.path().join("ops.db")).expect("open");
    assert!(matches!(
        store.create("  ", None, None, None),
        Err(OpsError::InvalidInput(_))
    ));
    assert!(matches!(
        store.create("demo", Some(""), None, None),
        Err(OpsError::InvalidInput(_))
    ));
    assert!(matches!(
        OperationStore::open(":memory:"),
        Err(OpsError::InvalidInput(_))
    ));
}

#[test]
fn list_ordering_filtering_and_active_lookup() {
    let dir = tempdir().expect("tempdir");
    let store = OperationStore::open(dir.path().join("ops.db")).expect("open");

    let a = store
        .create("kind", Some("res-a"), None, None)
        .expect("create a");
    let b = store
        .create("kind", Some("res-b"), None, None)
        .expect("create b");
    let c = store
        .create("kind", Some("res-a"), None, None)
        .expect("create c");
    store.start(b.id, 10).expect("start b");
    store
        .finish(b.id, OperationStatus::Succeeded, Some("ok"), None)
        .expect("finish b");

    let all = store.list(10).expect("list");
    let ids: Vec<i64> = all.iter().map(|op| op.id).collect();
    assert_eq!(ids, vec![c.id, b.id, a.id]);
    assert_eq!(store.list(2).expect("limit").len(), 2);
    assert!(store.list(0).expect("zero limit").is_empty());

    let active: Vec<i64> = store
        .list_active()
        .expect("active")
        .into_iter()
        .map(|op| op.id)
        .collect();
    assert_eq!(active, vec![a.id, c.id]);

    let existing = store
        .active_for_resource("res-a")
        .expect("lookup")
        .expect("found");
    assert_eq!(existing.id, c.id);
    assert!(store
        .active_for_resource("res-b")
        .expect("lookup")
        .is_none());
}

#[test]
fn interrupted_operations_are_rerunnable_as_new_operations() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("ops.db");
    let store = OperationStore::open(&path).expect("open");

    let first = store
        .create("build", Some("res"), None, None)
        .expect("create");
    store.start(first.id, 77).expect("start");
    let interrupted = store
        .reconcile_interrupted(|pid| pid == 77)
        .expect("reconcile");
    assert!(interrupted.is_empty());

    let interrupted = store
        .reconcile_interrupted(|_| false)
        .expect("reconcile dead");
    assert_eq!(interrupted.len(), 1);
    assert_eq!(interrupted[0].id, first.id);
    assert_eq!(interrupted[0].status, OperationStatus::Interrupted);
    assert_eq!(interrupted[0].error.as_deref(), Some(INTERRUPTED_ERROR));
    assert!(interrupted[0].finished_at.is_some());

    // Explicit rerun creates a fresh operation row with the same resource.
    let second = store
        .create("build", Some("res"), None, None)
        .expect("rerun create");
    assert_ne!(second.id, first.id);
    let started = store.start(second.id, 88).expect("rerun start");
    assert_eq!(started.status, OperationStatus::Running);
    let finished = store
        .finish(second.id, OperationStatus::Succeeded, Some("ok"), None)
        .expect("rerun finish");
    assert_eq!(finished.status, OperationStatus::Succeeded);
}

#[test]
fn reconcile_marks_orphans_and_preserves_live_and_terminal() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("ops.db");
    let store = OperationStore::open(&path).expect("open");

    let alive_running = store
        .create("job", Some("alive"), None, None)
        .expect("create");
    store.start(alive_running.id, 100).expect("start");

    let dead_running = store
        .create("job", Some("dead"), None, None)
        .expect("create");
    store.start(dead_running.id, 200).expect("start");

    let ownerless_queued = store
        .create("job", Some("queued"), None, None)
        .expect("create");

    let terminal = store
        .create("job", Some("done"), None, None)
        .expect("create");
    store.start(terminal.id, 200).expect("start");
    store
        .finish(terminal.id, OperationStatus::Failed, None, Some("nope"))
        .expect("finish");

    let interrupted = store
        .reconcile_interrupted(|pid| pid == 100)
        .expect("reconcile");
    let interrupted_ids: Vec<i64> = interrupted.iter().map(|op| op.id).collect();
    assert_eq!(interrupted_ids, vec![dead_running.id, ownerless_queued.id]);
    for op in &interrupted {
        assert_eq!(op.status, OperationStatus::Interrupted);
        assert_eq!(op.error.as_deref(), Some(INTERRUPTED_ERROR));
        assert!(op.finished_at.is_some());
    }

    let alive = store.get(alive_running.id).expect("get").expect("present");
    assert_eq!(alive.status, OperationStatus::Running);
    assert_eq!(alive.error, None);

    let done = store.get(terminal.id).expect("get").expect("present");
    assert_eq!(done.status, OperationStatus::Failed);
    assert_eq!(done.error.as_deref(), Some("nope"));

    // Second reconciliation is idempotent and returns nothing new.
    assert!(store
        .reconcile_interrupted(|pid| pid == 100)
        .expect("reconcile again")
        .is_empty());

    drop(store);
    let reopened = OperationStore::open(&path).expect("reopen");
    assert_eq!(
        reopened
            .get(dead_running.id)
            .expect("get")
            .expect("present")
            .status,
        OperationStatus::Interrupted
    );
}

#[test]
fn reconcile_orphans_uses_process_liveness() {
    assert!(!process_is_alive(0));
    assert!(!process_is_alive(-5));
    assert!(process_is_alive(i64::from(std::process::id())));

    let dir = tempdir().expect("tempdir");
    let store = OperationStore::open(dir.path().join("ops.db")).expect("open");

    let own = store
        .create("job", Some("own"), None, None)
        .expect("create");
    store
        .start(own.id, i64::from(std::process::id()))
        .expect("start own");

    let dead_pid = 2_000_000_000_i64;
    assert!(!process_is_alive(dead_pid));
    let dead = store
        .create("job", Some("dead"), None, None)
        .expect("create");
    store.start(dead.id, dead_pid).expect("start dead");

    let interrupted = store.reconcile_orphans().expect("reconcile");
    assert_eq!(interrupted.len(), 1);
    assert_eq!(interrupted[0].id, dead.id);
    assert_eq!(
        store.get(own.id).expect("get").expect("present").status,
        OperationStatus::Running
    );
}

#[test]
fn operation_roundtrips_serde() {
    let dir = tempdir().expect("tempdir");
    let store = OperationStore::open(dir.path().join("ops.db")).expect("open");
    let op = store
        .create("demo", Some("r"), Some("{}"), Some("u"))
        .expect("create");
    let json = serde_json::to_value(&op).expect("to json");
    assert_eq!(json["status"], "queued");
    assert_eq!(json["kind"], "demo");
    let decoded: glue_core::Operation = serde_json::from_value(json).expect("from json");
    assert_eq!(decoded, op);
    let _ = json!({"status": op.status.as_str()});
}

#[test]
fn latest_for_filters_kind_resource_and_orders_newest() {
    let dir = tempdir().expect("tempdir");
    let store = OperationStore::open(dir.path().join("ops.db")).expect("open");

    let first_job = store
        .create("hub.job", Some("hub.job:fast"), Some("1"), Some("a"))
        .expect("create first job");
    let action = store
        .create("hub.action", Some("hub.job:fast"), Some("2"), Some("b"))
        .expect("create action");
    let newest_job = store
        .create("hub.job", Some("hub.job:fast"), Some("3"), Some("c"))
        .expect("create newest job");
    let other_job = store
        .create("hub.job", Some("hub.job:other"), Some("4"), Some("d"))
        .expect("create other job");

    assert_eq!(
        store
            .latest_for("hub.job", "hub.job:fast")
            .expect("latest job")
            .expect("present")
            .id,
        newest_job.id
    );
    assert_eq!(
        store
            .latest_for("hub.action", "hub.job:fast")
            .expect("latest action")
            .expect("present")
            .id,
        action.id
    );
    assert_eq!(
        store
            .latest_for("hub.job", "hub.job:other")
            .expect("latest other")
            .expect("present")
            .id,
        other_job.id
    );
    assert_ne!(first_job.id, newest_job.id);
    assert!(store
        .latest_for("hub.job", "hub.job:missing")
        .expect("missing")
        .is_none());
    assert!(store
        .latest_for("hub.action", "hub.job:other")
        .expect("kind mismatch")
        .is_none());
    assert!(store
        .latest_for("", "hub.job:fast")
        .expect("empty kind")
        .is_none());
    assert!(store
        .latest_for("hub.job", "")
        .expect("empty resource")
        .is_none());

    // Terminal operations remain the latest run for the resource.
    store.start(newest_job.id, 123).expect("start");
    store
        .finish(newest_job.id, OperationStatus::Failed, None, Some("five"))
        .expect("finish");
    let latest = store
        .latest_for("hub.job", "hub.job:fast")
        .expect("latest after finish")
        .expect("present");
    assert_eq!(latest.id, newest_job.id);
    assert_eq!(latest.status, OperationStatus::Failed);
    assert_eq!(latest.error.as_deref(), Some("five"));
}

#[test]
fn latest_for_treats_inputs_as_sql_parameters() {
    let dir = tempdir().expect("tempdir");
    let store = OperationStore::open(dir.path().join("ops.db")).expect("open");

    let weird_resource = "hub.job:x' OR '1'='1";
    let weird = store
        .create("hub.job", Some(weird_resource), None, None)
        .expect("create weird resource");
    store
        .create("hub.job", Some("hub.job:normal"), None, None)
        .expect("create normal");

    let found = store
        .latest_for("hub.job", weird_resource)
        .expect("quoted resource query")
        .expect("exact match");
    assert_eq!(found.id, weird.id);
    assert!(store
        .latest_for("' OR '1'='1", "hub.job:normal")
        .expect("quoted kind query")
        .is_none());
    assert!(store
        .latest_for("hub.job", "' OR '1'='1")
        .expect("injection resource query")
        .is_none());
}
