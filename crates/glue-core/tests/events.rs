use glue_core::events::{EventLog, EventsError, NewEvent, Severity, MAX_PAYLOAD_BYTES};
use glue_core::ops::{fetch_operation, insert_operation};
use glue_core::{open, run_migrations, CORE_MIGRATIONS};
use rusqlite::TransactionBehavior;
use serde_json::json;
use tempfile::tempdir;

fn sample(kind: &str, source: &str, payload: serde_json::Value) -> NewEvent {
    NewEvent::new(kind, source, Severity::Info, payload)
}

#[test]
fn append_assigns_monotonic_ids_and_roundtrips_fields() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("events.db");
    let log = EventLog::open(&path).expect("open");
    assert_eq!(log.path(), path);

    let first = log
        .append(
            &NewEvent::new(
                "document.added",
                "specs",
                Severity::Warning,
                json!({"name": "spec.pdf", "count": 2}),
            )
            .with_key("release-18")
            .with_operation_id(42),
        )
        .expect("append first");
    let second = log
        .append(&sample("report.generated", "scas", json!(null)))
        .expect("append second");
    let third = log
        .append(&NewEvent::new(
            "operation.failed",
            "stats",
            Severity::Error,
            json!({"error": "boom"}),
        ))
        .expect("append third");

    assert!(first.id > 0);
    assert_eq!(second.id, first.id + 1);
    assert_eq!(third.id, second.id + 1);

    assert_eq!(first.kind, "document.added");
    assert_eq!(first.source, "specs");
    assert_eq!(first.severity, Severity::Warning);
    assert_eq!(first.key.as_deref(), Some("release-18"));
    assert_eq!(first.payload, json!({"name": "spec.pdf", "count": 2}));
    assert_eq!(first.operation_id, Some(42));
    assert!(first.created_at.timestamp() > 0);

    let fetched = log.get(first.id).expect("get").expect("present");
    assert_eq!(fetched, first);
    assert!(log.get(99_999).expect("get").is_none());

    let third = log.get(third.id).expect("get").expect("present");
    assert_eq!(third.severity, Severity::Error);
    assert_eq!(third.key, None);
    assert_eq!(third.operation_id, None);
}

#[test]
fn cursor_pagination_latest_and_operation_filter() {
    let dir = tempdir().expect("tempdir");
    let log = EventLog::open(dir.path().join("events.db")).expect("open");

    let mut ids = Vec::new();
    for index in 0..5 {
        let event = log
            .append(
                &sample("item", "hub", json!({"index": index}))
                    .with_operation_id(if index % 2 == 0 { 7 } else { 8 }),
            )
            .expect("append");
        ids.push(event.id);
    }

    let page1 = log.list_after(0, 2).expect("page 1");
    assert_eq!(page1.iter().map(|e| e.id).collect::<Vec<_>>(), ids[0..2]);
    let cursor = page1.last().expect("cursor").id;
    let page2 = log.list_after(cursor, 2).expect("page 2");
    assert_eq!(page2.iter().map(|e| e.id).collect::<Vec<_>>(), ids[2..4]);
    let page3 = log.list_after(page2[1].id, 2).expect("page 3");
    assert_eq!(page3.iter().map(|e| e.id).collect::<Vec<_>>(), ids[4..5]);
    assert!(log.list_after(ids[4], 10).expect("past end").is_empty());
    assert!(log.list_after(0, 0).expect("zero limit").is_empty());
    assert!(log.list_after(-10, 100).expect("negative cursor").len() == 5);

    let latest = log.latest(3).expect("latest");
    assert_eq!(
        latest.iter().map(|e| e.id).collect::<Vec<_>>(),
        vec![ids[4], ids[3], ids[2]]
    );
    assert!(log.latest(0).expect("zero latest").is_empty());

    let for_op = log.for_operation(7, 10).expect("for op");
    assert_eq!(for_op.len(), 3);
    assert!(for_op
        .iter()
        .all(|event| event.operation_id == Some(7) && event.payload["index"].is_u64()));
}

#[test]
fn append_only_log_persists_and_ids_continue_across_reopen() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("nested").join("events.db");
    let first_id = {
        let log = EventLog::open(&path).expect("open");
        let event = log
            .append(&sample("a", "role", json!({"n": 1})))
            .expect("append");
        event.id
    };
    let log = EventLog::open(&path).expect("reopen");
    let latest = log.latest(10).expect("latest");
    assert_eq!(latest.len(), 1);
    assert_eq!(latest[0].id, first_id);

    let next = log
        .append(&sample("b", "role", json!({"n": 2})))
        .expect("append after reopen");
    assert!(next.id > first_id);
    assert_eq!(log.list_after(0, 10).expect("list").len(), 2);
}

#[test]
fn validates_input_and_bounds_payload_size() {
    let dir = tempdir().expect("tempdir");
    let log = EventLog::open(dir.path().join("events.db")).expect("open");

    assert!(matches!(
        log.append(&sample(" ", "role", json!({}))),
        Err(EventsError::InvalidInput(_))
    ));
    assert!(matches!(
        log.append(&sample("kind", "", json!({}))),
        Err(EventsError::InvalidInput(_))
    ));
    assert!(matches!(
        log.append(&sample("kind", "role", json!({})).with_key("")),
        Err(EventsError::InvalidInput(_))
    ));

    let huge = "x".repeat(MAX_PAYLOAD_BYTES);
    assert!(matches!(
        log.append(&sample("kind", "role", json!({"data": huge}))),
        Err(EventsError::PayloadTooLarge { .. })
    ));
    assert!(log.latest(10).expect("latest").is_empty());

    let ok = log
        .append(&sample("kind", "role", json!({"ok": true})))
        .expect("append after rejected");
    assert_eq!(ok.id, 1);
    assert!(matches!(
        EventLog::open(":memory:"),
        Err(EventsError::InvalidInput(_))
    ));
}

#[test]
fn severity_serializes_lowercase() {
    for (severity, raw) in [
        (Severity::Info, "info"),
        (Severity::Warning, "warning"),
        (Severity::Error, "error"),
    ] {
        assert_eq!(
            serde_json::to_string(&severity).expect("serde"),
            format!("\"{raw}\"")
        );
        let decoded: Severity = serde_json::from_str(&format!("\"{raw}\"")).expect("de");
        assert_eq!(decoded, severity);
        assert_eq!(severity.to_string(), raw);
    }
}

#[test]
fn append_in_commits_atomically_with_operation_transition() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("core.db");
    let mut conn = open(&path).expect("open");
    run_migrations(&mut conn, CORE_MIGRATIONS).expect("migrate");

    // Rolled back event is not visible.
    {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .expect("tx");
        EventLog::append_in(&tx, &sample("rolled.back", "hub", json!({}))).expect("append in tx");
        tx.rollback().expect("rollback");
    }
    let log = EventLog::open(&path).expect("open log");
    assert!(log.latest(10).expect("latest").is_empty());

    // Operation + event commit together.
    {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .expect("tx");
        let operation = insert_operation(&tx, "demo", Some("res"), None, None).expect("op");
        let event = EventLog::append_in(
            &tx,
            &sample(
                "operation.queued",
                "hub",
                json!({"operation_id": operation.id}),
            )
            .with_key("res")
            .with_operation_id(operation.id),
        )
        .expect("event");
        tx.commit().expect("commit");
        assert_eq!(event.operation_id, Some(operation.id));
        assert_eq!(event.kind, "operation.queued");
    }

    let stored = log.list_after(0, 10).expect("list");
    assert_eq!(stored.len(), 1);
    let operation_id = stored[0].operation_id.expect("linked");
    let mut conn = open(&path).expect("open");
    let operation = fetch_operation(&conn, operation_id)
        .expect("fetch")
        .expect("op present");
    assert_eq!(operation.resource.as_deref(), Some("res"));

    // Standalone store APIs see the same rows.
    let store = glue_core::OperationStore::open(&path).expect("store");
    assert_eq!(
        store.get(operation_id).expect("get").expect("present").kind,
        "demo"
    );
    let _ = &mut conn;
}
