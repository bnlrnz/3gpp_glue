//! Immutable snapshot and fetch-log storage tests (P4-02).

use glue_core::db;
use glue_stats::schema::ensure_stats_schema;
use glue_stats::snapshots::{
    count_fetch_log, count_fetch_log_for_key, fetch_log_for_key, get_latest_snapshot,
    latest_fetch_log, list_fetch_log, list_snapshot_keys, list_snapshot_kinds, record_fetch_log,
    sha256_hex, snapshot_by_sha, snapshot_size_bytes, snapshots_with_sha, store_snapshot,
    SnapshotError, SnapshotStore,
};
use tempfile::tempdir;

fn memory_db() -> rusqlite::Connection {
    let mut conn = db::open_in_memory().unwrap();
    ensure_stats_schema(&mut conn).unwrap();
    conn
}

#[test]
fn sha256_hex_matches_known_vector_and_size_counts_utf8_bytes() {
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(snapshot_size_bytes(""), 0);
    assert_eq!(snapshot_size_bytes("abc"), 3);
    assert_eq!(snapshot_size_bytes("é"), 2);
}

#[test]
fn store_snapshot_dedupes_same_kind_key_sha_and_preserves_original_row() {
    let conn = memory_db();
    let body = "{\"meetings\":[]}";

    let first = store_snapshot(&conn, "meetings", "2026", "2026-01-01T00:00:00Z", body).unwrap();
    assert!(!first.deduplicated);
    assert_eq!(first.id, 1);
    assert_eq!(first.kind, "meetings");
    assert_eq!(first.key, "2026");
    assert_eq!(first.fetched_at, "2026-01-01T00:00:00Z");
    assert_eq!(first.sha256, sha256_hex(body.as_bytes()));
    assert_eq!(first.body, body);

    let duplicate =
        store_snapshot(&conn, "meetings", "2026", "2026-02-01T00:00:00Z", body).unwrap();
    assert!(duplicate.deduplicated);
    assert_eq!(duplicate.id, first.id);
    assert_eq!(duplicate.fetched_at, first.fetched_at);
    assert_eq!(duplicate.sha256, first.sha256);
    assert_eq!(duplicate.body, body);

    let different_body = store_snapshot(
        &conn,
        "meetings",
        "2026",
        "2026-02-01T00:00:00Z",
        "{\"meetings\":[1]}",
    )
    .unwrap();
    assert!(!different_body.deduplicated);
    assert_ne!(different_body.id, first.id);

    let different_key =
        store_snapshot(&conn, "meetings", "2027", "2026-01-01T00:00:00Z", body).unwrap();
    assert!(!different_key.deduplicated);
    assert_ne!(different_key.id, first.id);

    let different_kind =
        store_snapshot(&conn, "participants", "2026", "2026-01-01T00:00:00Z", body).unwrap();
    assert!(!different_kind.deduplicated);
    assert_ne!(different_kind.id, first.id);

    // Byte slices are accepted too; invalid UTF-8 is rejected before insert.
    let from_bytes = store_snapshot(
        &conn,
        "meetings",
        "bytes",
        "2026-01-01T00:00:00Z",
        b"hello".as_slice(),
    )
    .unwrap();
    assert_eq!(from_bytes.body, "hello");
    assert_eq!(from_bytes.sha256, sha256_hex(b"hello"));

    let error = store_snapshot(
        &conn,
        "meetings",
        "invalid",
        "2026-01-01T00:00:00Z",
        &[0xff, 0xfe][..],
    )
    .unwrap_err();
    assert!(matches!(error, SnapshotError::InvalidUtf8(_)));

    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM snapshot", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 5);
}

#[test]
fn latest_snapshot_and_key_queries_are_deterministic() {
    let conn = memory_db();

    let first = store_snapshot(&conn, "meetings", "k", "2026-01-01T00:00:00Z", "body-a").unwrap();
    let second = store_snapshot(&conn, "meetings", "k", "2026-01-02T00:00:00Z", "body-b").unwrap();
    let third = store_snapshot(&conn, "meetings", "k", "2026-01-02T00:00:00Z", "body-c").unwrap();
    let other_key =
        store_snapshot(&conn, "meetings", "k2", "2026-01-03T00:00:00Z", "body-d").unwrap();
    let other_kind =
        store_snapshot(&conn, "participants", "k", "2026-01-04T00:00:00Z", "body-a").unwrap();

    let latest = get_latest_snapshot(&conn, "meetings", "k")
        .unwrap()
        .unwrap();
    assert_eq!(latest.id, third.id);
    assert_eq!(latest.body, "body-c");
    assert!(!latest.deduplicated);

    assert_eq!(
        get_latest_snapshot(&conn, "meetings", "k2")
            .unwrap()
            .unwrap()
            .id,
        other_key.id
    );
    assert_eq!(
        get_latest_snapshot(&conn, "participants", "k")
            .unwrap()
            .unwrap()
            .id,
        other_kind.id
    );
    assert!(get_latest_snapshot(&conn, "meetings", "missing")
        .unwrap()
        .is_none());

    assert_eq!(
        list_snapshot_keys(&conn, "meetings").unwrap(),
        vec!["k".to_owned(), "k2".to_owned()]
    );
    assert_eq!(
        list_snapshot_keys(&conn, "participants").unwrap(),
        vec!["k".to_owned()]
    );
    assert!(list_snapshot_keys(&conn, "unknown").unwrap().is_empty());
    assert_eq!(
        list_snapshot_kinds(&conn).unwrap(),
        vec!["meetings".to_owned(), "participants".to_owned()]
    );

    let by_sha = snapshot_by_sha(&conn, "meetings", "k", &second.sha256)
        .unwrap()
        .unwrap();
    assert_eq!(by_sha.id, second.id);
    assert_eq!(by_sha.body, "body-b");
    assert!(snapshot_by_sha(&conn, "meetings", "k", "deadbeef")
        .unwrap()
        .is_none());

    let same_body: Vec<i64> = snapshots_with_sha(&conn, &first.sha256)
        .unwrap()
        .into_iter()
        .map(|record| record.id)
        .collect();
    assert_eq!(same_body, vec![first.id, other_kind.id]);
}

#[test]
fn fetch_log_records_statuses_notes_and_orders_newest_first() {
    let conn = memory_db();

    let id1 = record_fetch_log(
        &conn,
        "meetings",
        "k",
        "ok",
        "2026-01-01T00:00:00Z",
        Some("first"),
    )
    .unwrap();
    let id2 =
        record_fetch_log(&conn, "meetings", "k", "skip", "2026-01-02T00:00:00Z", None).unwrap();
    let id3 = record_fetch_log(
        &conn,
        "meetings",
        "k",
        "ok",
        "2026-01-03T00:00:00Z",
        Some("third-a"),
    )
    .unwrap();
    let id4 = record_fetch_log(
        &conn,
        "meetings",
        "k",
        "error",
        "2026-01-03T00:00:00Z",
        Some("third-b"),
    )
    .unwrap();
    let id5 = record_fetch_log(
        &conn,
        "participants",
        "other",
        "ok",
        "2026-01-04T00:00:00Z",
        Some("other-key"),
    )
    .unwrap();
    assert_eq!(vec![id1, id2, id3, id4, id5], vec![1, 2, 3, 4, 5]);

    let latest = latest_fetch_log(&conn, "meetings", "k").unwrap().unwrap();
    assert_eq!(latest.id, id4);
    assert_eq!(latest.status, "error");
    assert_eq!(latest.note.as_deref(), Some("third-b"));
    assert!(latest_fetch_log(&conn, "meetings", "missing")
        .unwrap()
        .is_none());

    let history = fetch_log_for_key(&conn, "meetings", "k").unwrap();
    assert_eq!(
        history.iter().map(|entry| entry.id).collect::<Vec<_>>(),
        vec![id4, id3, id2, id1]
    );
    assert_eq!(history[0].status, "error");
    assert_eq!(history[2].status, "skip");
    assert_eq!(history[2].note, None);
    assert_eq!(history[3].note.as_deref(), Some("first"));

    let null_notes: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM fetch_log WHERE kind = 'meetings' AND note IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(null_notes, 1);

    let recent = list_fetch_log(&conn, 2).unwrap();
    assert_eq!(
        recent.iter().map(|entry| entry.id).collect::<Vec<_>>(),
        vec![id5, id4]
    );
    assert_eq!(list_fetch_log(&conn, 0).unwrap().len(), 0);
    assert_eq!(count_fetch_log(&conn).unwrap(), 5);
    assert_eq!(count_fetch_log_for_key(&conn, "meetings", "k").unwrap(), 4);
    assert_eq!(
        count_fetch_log_for_key(&conn, "meetings", "missing").unwrap(),
        0
    );
}

#[test]
fn snapshot_store_path_helpers_open_schema_and_enforce_foreign_keys() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("nested").join("3gpp.sqlite");
    let store = SnapshotStore::open(&path).unwrap();
    assert_eq!(store.path(), path);
    assert!(path.is_file());

    let first = store
        .store_snapshot("meetings", "2026", "2026-01-01T00:00:00Z", "{\"ok\":true}")
        .unwrap();
    assert!(!first.deduplicated);
    let duplicate = store
        .store_snapshot("meetings", "2026", "2026-01-02T00:00:00Z", "{\"ok\":true}")
        .unwrap();
    assert!(duplicate.deduplicated);
    assert_eq!(duplicate.id, first.id);

    assert_eq!(
        store
            .get_latest_snapshot("meetings", "2026")
            .unwrap()
            .unwrap()
            .id,
        first.id
    );
    assert_eq!(
        store.list_snapshot_keys("meetings").unwrap(),
        vec!["2026".to_owned()]
    );

    let fetch_id = store
        .record_fetch_log(
            "meetings",
            "2026",
            "ok",
            "2026-01-01T00:00:00Z",
            Some("stored"),
        )
        .unwrap();
    let latest = store.latest_fetch_log("meetings", "2026").unwrap().unwrap();
    assert_eq!(latest.id, fetch_id);
    assert_eq!(latest.note.as_deref(), Some("stored"));
    assert_eq!(
        store.fetch_log_for_key("meetings", "2026").unwrap().len(),
        1
    );
    assert_eq!(store.count_fetch_log().unwrap(), 1);
    assert_eq!(
        store.count_fetch_log_for_key("meetings", "2026").unwrap(),
        1
    );

    // Reopening an existing store is idempotent.
    let reopened = SnapshotStore::open(&path).unwrap();
    assert_eq!(
        reopened
            .get_latest_snapshot("meetings", "2026")
            .unwrap()
            .unwrap()
            .body,
        "{\"ok\":true}"
    );

    let conn = reopened.connect_writable().unwrap();
    let foreign_keys: i64 = conn
        .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
        .unwrap();
    assert_eq!(foreign_keys, 1);
    assert!(conn
        .execute(
            "INSERT INTO org_alias (alias_id, raw_name_norm, org_id) VALUES (1, 'x', 42)",
            [],
        )
        .is_err());

    let read_only = reopened.connect_read_only().unwrap();
    assert!(read_only.execute("DELETE FROM snapshot", []).is_err());
}
