use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use chrono::DateTime;
use glue_meetings::db::{
    open_mirko_db, open_mirko_db_read_only, open_mirko_db_with_migrations, open_read_only, MirkoDb,
    MirkoDbError, MIRKO_BUSY_TIMEOUT,
};
use glue_meetings::migrations::{
    apply_migrations, apply_migrations_with, current_schema_version, schema_indexes, schema_tables,
    schema_version, schema_views, validate_schema, MigrationError, MirkoMigration,
    LATEST_SCHEMA_VERSION, MIRKO_MIGRATIONS, REQUIRED_INDEXES, REQUIRED_TABLES, REQUIRED_VIEWS,
};
use rusqlite::{params, Connection};
use tempfile::tempdir;

fn pragma_i64(conn: &Connection, pragma: &str) -> i64 {
    conn.query_row(&format!("PRAGMA {pragma}"), [], |row| row.get(0))
        .expect("read integer pragma")
}

fn pragma_string(conn: &Connection, pragma: &str) -> String {
    conn.query_row(&format!("PRAGMA {pragma}"), [], |row| row.get(0))
        .expect("read string pragma")
}

fn migration_rows(conn: &Connection) -> Vec<(i64, String)> {
    let mut statement = conn
        .prepare("SELECT version, applied_at FROM schema_migration ORDER BY version")
        .expect("prepare migration rows");
    let rows = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("query migration rows");
    rows.map(|row| row.expect("migration row")).collect()
}

fn table_counts(conn: &Connection) -> BTreeMap<String, i64> {
    let mut counts = BTreeMap::new();
    for table in REQUIRED_TABLES {
        let sql = format!("SELECT COUNT(*) FROM \"{table}\"");
        let count: i64 = conn
            .query_row(&sql, [], |row| row.get(0))
            .unwrap_or_else(|error| panic!("count {table}: {error}"));
        counts.insert((*table).to_owned(), count);
    }
    counts
}

fn table_columns(conn: &Connection, table: &str) -> Vec<String> {
    let mut statement = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .expect("prepare table_info");
    let rows = statement
        .query_map([], |row| row.get::<_, String>(1))
        .expect("query table_info");
    rows.map(|row| row.expect("column row")).collect()
}

/// Build a database containing only migrations `1..=up_to` (1..=7 max).
fn create_partial_database(path: &Path, up_to: usize) -> MirkoDb {
    let db = open_mirko_db_with_migrations(path, false).expect("open without migrations");
    let mut conn = db.connect().expect("connect");
    let expected: Vec<i64> = (1..=i64::try_from(up_to).expect("version fits")).collect();
    assert_eq!(
        apply_migrations_with(&mut conn, &MIRKO_MIGRATIONS[..up_to])
            .expect("apply partial migrations"),
        expected
    );
    drop(conn);
    db
}

fn seed_full_dataset(conn: &Connection) {
    conn.execute_batch(
        r#"INSERT INTO meeting_meta(key, value) VALUES
               ('meeting_id', 'SA3-130'),
               ('title', 'Synthetic SA3 meeting');
           INSERT INTO sync_state(source_kind, endpoint_id, last_attempt_at, last_success_at, next_due_at, health)
               VALUES ('ftp', 'endpoint-1', '2026-10-16T12:00:00.000Z', '2026-10-16T12:00:05.000Z', '2026-10-16T12:10:00.000Z', 'ok');
           INSERT INTO remote_entry(endpoint_id, path, name, size, mtime, last_blob_hash, fetch_state)
               VALUES ('endpoint-1', '/Inbox/', 'agenda.html', 123, '2026-10-16T11:00:00.000Z', 'sha256:abc123', 'cached');
           INSERT INTO blob(hash, size) VALUES ('sha256:abc123', 123);
           INSERT INTO tdoc(tdoc_number, agenda_item, topic, title, source, type, decision, state_source, is_tracked, is_provisional, raw_meta)
               VALUES ('S3-264202', '10.1', 'Security', 'Synthetic security draft', 'ftp', 'TDoc', 'approved', 'agenda', 1, 0, '{"k":1}'),
                      ('S3-264203', '10.2', 'Security', 'Synthetic revision draft', 'excel', 'TDoc', NULL, 'workbook', 1, 1, NULL);
           INSERT INTO artifact(id, kind, logical_path, filename, tdoc_number, blob_hash, remote_size, remote_mtime, source_kind, endpoint_id, status, raw_meta)
               VALUES (1, 'draft', 'Inbox/Drafts/S3-264202.docx', 'S3-264202.docx', 'S3-264202', 'sha256:abc123', 123, '2026-10-16T11:00:00.000Z', 'ftp', 'endpoint-1', 'present', NULL);
           INSERT INTO artifact_observation(id, artifact_id, observed_at, remote_size, blob_hash, change_kind)
               VALUES (1, 1, '2026-10-16T12:00:00.000Z', 123, 'sha256:abc123', 'added');
           INSERT INTO ingest_run(id, kind, endpoint_id, path, fetched_at, content_hash, row_count, status)
               VALUES (1, 'agenda', 'endpoint-1', '/Inbox/agenda.html', '2026-10-16T12:00:00.000Z', 'sha256:def456', 2, 'ok');
           INSERT INTO tracked_tdoc(tdoc_number, added_by, origin) VALUES ('S3-264202', 'ben', 'manual');
           INSERT INTO assertion(id, subject_kind, subject_ref, predicate, object_kind, object_ref, value, source, source_ref, confidence, verified, active, muted, observed_at, detail)
               VALUES (1, 'tdoc', 'S3-264203', 'revision_of', 'tdoc', 'S3-264202', NULL, 'agenda', 'agenda.html', 1.0, 1, 1, 0, '2026-10-16T12:00:00.000Z', 'Synthetic lineage'),
                      (2, 'tdoc', 'S3-264203', 'based_on', 'tdoc', 'S3-264202', NULL, 'mail', 'msg-1', 0.8, 0, 1, 0, '2026-10-16T12:01:00.000Z', 'Synthetic assertion');
           INSERT INTO conflict(id, predicate, subject_ref, assertion_ids, status, resolution)
               VALUES (1, 'revision_of', 'S3-264203', '1,2', 'open', NULL);
           INSERT INTO note(id, target_kind, target_ref, body, author, source, created_at, updated_at)
               VALUES (1, 'tdoc', 'S3-264202', 'Synthetic clarify note', 'ben', 'user', '2026-10-16T12:02:00.000Z', '2026-10-16T12:02:00.000Z');
           INSERT INTO thread(id, root_message_id, normalized_subject) VALUES (1, 'msg-1', 'synthetic meeting');
           INSERT INTO email(id, message_id, thread_id, subject, from_addr, to_addrs, date_utc, body_blob_hash, raw_blob_hash, inference)
               VALUES (1, 'msg-1', 1, 'Synthetic meeting draft', 'a@example.invalid', 'b@example.invalid', '2026-10-16T12:00:00.000Z', 'sha256:abc123', 'sha256:abc123', 'mention');
           INSERT INTO email_mention(email_id, tdoc_number, scope, confidence) VALUES (1, 'S3-264202', 'body', 0.9);
           INSERT INTO user_action(id, action, target_kind, target_ref, detail, created_at)
               VALUES (1, 'note.added', 'tdoc', 'S3-264202', 'Synthetic action', '2026-10-16T12:03:00.000Z');
           INSERT INTO node_status(target_kind, target_ref, status, updated_at)
               VALUES ('tdoc', 'S3-264202', 'Clarify', '2026-10-16T12:02:00.000Z');
           INSERT INTO hidden_node(target_kind, target_ref, hidden_at)
               VALUES ('tdoc', 'S3-264203', '2026-10-16T12:04:00.000Z');
           INSERT INTO notification_seen(ref, seen_at) VALUES ('conflict:1', '2026-10-16T12:05:00.000Z');
           INSERT INTO tdoc_fts(tdoc_number, title) VALUES ('S3-264202', 'Synthetic security draft');
           INSERT INTO email_fts(message_id, body) VALUES ('msg-1', 'Synthetic meeting draft lineage clarification');"#,
    )
    .expect("seed synthetic dataset");
}

fn verify_seeded_data(conn: &Connection) {
    let title: String = conn
        .query_row(
            "SELECT value FROM meeting_meta WHERE key = 'meeting_id'",
            [],
            |row| row.get(0),
        )
        .expect("meeting_meta");
    assert_eq!(title, "SA3-130");

    let fetch_state: String = conn
        .query_row(
            "SELECT fetch_state FROM remote_entry WHERE endpoint_id = 'endpoint-1'",
            [],
            |row| row.get(0),
        )
        .expect("remote_entry");
    assert_eq!(fetch_state, "cached");

    let tdoc_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM tdoc", [], |row| row.get(0))
        .expect("tdoc count");
    assert_eq!(tdoc_count, 2);
    let draft_title: String = conn
        .query_row(
            "SELECT title FROM tdoc WHERE tdoc_number = 'S3-264202'",
            [],
            |row| row.get(0),
        )
        .expect("tdoc title");
    assert_eq!(draft_title, "Synthetic security draft");

    let artifact_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM artifact", [], |row| row.get(0))
        .expect("artifact count");
    assert_eq!(artifact_count, 1);
    let observation_kind: String = conn
        .query_row(
            "SELECT change_kind FROM artifact_observation WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .expect("observation");
    assert_eq!(observation_kind, "added");

    let assertion_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM assertion", [], |row| row.get(0))
        .expect("assertion count");
    assert_eq!(assertion_count, 2);
    let edge_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM edge_current", [], |row| row.get(0))
        .expect("edge_current count");
    assert_eq!(edge_count, 2);
    let current_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM tdoc_current", [], |row| row.get(0))
        .expect("tdoc_current count");
    assert_eq!(current_count, 2);

    let conflict_status: String = conn
        .query_row("SELECT status FROM conflict WHERE id = 1", [], |row| {
            row.get(0)
        })
        .expect("conflict status");
    assert_eq!(conflict_status, "open");

    let note_body: String = conn
        .query_row("SELECT body FROM note WHERE id = 1", [], |row| row.get(0))
        .expect("note body");
    assert_eq!(note_body, "Synthetic clarify note");

    let email_subject: String = conn
        .query_row("SELECT subject FROM email WHERE id = 1", [], |row| {
            row.get(0)
        })
        .expect("email subject");
    assert_eq!(email_subject, "Synthetic meeting draft");
    let mention_confidence: f64 = conn
        .query_row(
            "SELECT confidence FROM email_mention WHERE email_id = 1 AND tdoc_number = 'S3-264202'",
            [],
            |row| row.get(0),
        )
        .expect("mention");
    assert!((mention_confidence - 0.9).abs() < f64::EPSILON);

    let action_detail: String = conn
        .query_row("SELECT detail FROM user_action WHERE id = 1", [], |row| {
            row.get(0)
        })
        .expect("user_action");
    assert_eq!(action_detail, "Synthetic action");

    let status: String = conn
        .query_row(
            "SELECT status FROM node_status WHERE target_kind = 'tdoc' AND target_ref = 'S3-264202'",
            [],
            |row| row.get(0),
        )
        .expect("node_status");
    assert_eq!(status, "Clarify");

    let hidden_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM hidden_node", [], |row| row.get(0))
        .expect("hidden_node count");
    assert_eq!(hidden_count, 1);
    let seen_ref: String = conn
        .query_row("SELECT ref FROM notification_seen", [], |row| row.get(0))
        .expect("notification_seen");
    assert_eq!(seen_ref, "conflict:1");

    let fts_tdoc: String = conn
        .query_row(
            "SELECT tdoc_number FROM tdoc_fts WHERE tdoc_fts MATCH ?1",
            ["security"],
            |row| row.get(0),
        )
        .expect("tdoc_fts match");
    assert_eq!(fts_tdoc, "S3-264202");
    let fts_email: String = conn
        .query_row(
            "SELECT message_id FROM email_fts WHERE email_fts MATCH ?1",
            ["clarification"],
            |row| row.get(0),
        )
        .expect("email_fts match");
    assert_eq!(fts_email, "msg-1");
}

#[test]
fn embedded_migrations_have_legacy_versions_and_names() {
    assert_eq!(LATEST_SCHEMA_VERSION, 7);
    assert_eq!(
        MIRKO_MIGRATIONS
            .iter()
            .map(|migration| migration.version)
            .collect::<Vec<_>>(),
        vec![1, 2, 3, 4, 5, 6, 7]
    );
    assert_eq!(
        MIRKO_MIGRATIONS
            .iter()
            .map(|migration| migration.name)
            .collect::<Vec<_>>(),
        vec![
            "initial",
            "projection_views",
            "lazy_manifest",
            "user_action",
            "node_status",
            "hidden_node",
            "notification_seen",
        ]
    );
    for migration in MIRKO_MIGRATIONS {
        assert!(!migration.sql.trim().is_empty());
        assert_eq!(
            migration.file_name(),
            format!("{:04}_{}.sql", migration.version, migration.name)
        );
    }
}

#[test]
fn fresh_database_applies_migrations_sets_pragmas_and_has_full_schema() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("meeting").join("mirko.sqlite");
    assert!(!path.exists());

    let db = open_mirko_db(&path).expect("open fresh database");
    assert_eq!(db.path(), path.as_path());
    assert!(path.is_file());
    assert_eq!(db.schema_version().expect("schema version"), 7);
    assert_eq!(db.current_schema_version().expect("current version"), 7);

    let conn = db.connect().expect("connect");
    assert_eq!(
        pragma_string(&conn, "journal_mode").to_ascii_lowercase(),
        "wal"
    );
    assert_eq!(pragma_i64(&conn, "foreign_keys"), 1);
    assert_eq!(pragma_i64(&conn, "synchronous"), 1);
    assert_eq!(
        pragma_i64(&conn, "busy_timeout"),
        i64::try_from(MIRKO_BUSY_TIMEOUT.as_millis()).expect("timeout fits")
    );
    assert_eq!(pragma_i64(&conn, "busy_timeout"), 5000);
    assert_eq!(pragma_i64(&conn, "user_version"), 7);

    let rows = migration_rows(&conn);
    assert_eq!(
        rows.iter().map(|(version, _)| *version).collect::<Vec<_>>(),
        vec![1, 2, 3, 4, 5, 6, 7]
    );
    for (_, applied_at) in &rows {
        assert!(!applied_at.is_empty());
        let parsed = DateTime::parse_from_rfc3339(applied_at).expect("RFC3339 timestamp");
        assert_eq!(parsed.offset().local_minus_utc(), 0);
        assert!(applied_at.ends_with('Z'));
    }

    let tables = schema_tables(&conn).expect("tables");
    for table in REQUIRED_TABLES {
        assert!(tables.contains(*table), "missing table {table}");
    }
    let views = schema_views(&conn).expect("views");
    for view in REQUIRED_VIEWS {
        assert!(views.contains(*view), "missing view {view}");
    }
    let indexes = schema_indexes(&conn).expect("indexes");
    for index in REQUIRED_INDEXES {
        assert!(indexes.contains(*index), "missing index {index}");
    }
    validate_schema(&conn).expect("validate schema");

    // FTS5 virtual tables accept and return matches.
    conn.execute(
        "INSERT INTO tdoc_fts(tdoc_number, title) VALUES (?1, ?2)",
        ["S3-264481", "NTN security discussion"],
    )
    .expect("insert tdoc_fts");
    let found_tdoc: String = conn
        .query_row(
            "SELECT tdoc_number FROM tdoc_fts WHERE tdoc_fts MATCH ?1",
            ["security"],
            |row| row.get(0),
        )
        .expect("match tdoc_fts");
    assert_eq!(found_tdoc, "S3-264481");

    conn.execute(
        "INSERT INTO email_fts(message_id, body) VALUES (?1, ?2)",
        ["msg-fts-1", "Lineage clarification for synthetic draft"],
    )
    .expect("insert email_fts");
    let found_message: String = conn
        .query_row(
            "SELECT message_id FROM email_fts WHERE email_fts MATCH ?1",
            ["clarification"],
            |row| row.get(0),
        )
        .expect("match email_fts");
    assert_eq!(found_message, "msg-fts-1");

    // Foreign keys are enforced, not just reported.
    let error = conn
        .execute(
            "INSERT INTO artifact(kind, logical_path, filename, source_kind, tdoc_number) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params!["draft", "Inbox/Drafts/a.docx", "a.docx", "ftp", "S3-000000"],
        )
        .expect_err("orphan artifact tdoc must be rejected");
    assert!(
        matches!(error, rusqlite::Error::SqliteFailure(_, _)),
        "unexpected error: {error:?}"
    );
}

#[test]
fn reapplying_migrations_is_idempotent_and_preserves_metadata() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("mirko.sqlite");
    let db = open_mirko_db(&path).expect("open");
    let conn = db.connect().expect("connect");
    seed_full_dataset(&conn);
    let before = migration_rows(&conn);
    drop(conn);

    assert!(db.apply_migrations().expect("db apply").is_empty());
    let mut conn = db.connect().expect("connect");
    assert!(apply_migrations(&mut conn)
        .expect("direct apply")
        .is_empty());
    assert_eq!(migration_rows(&conn), before);
    assert_eq!(pragma_i64(&conn, "user_version"), 7);
    verify_seeded_data(&conn);

    drop(conn);
    let reopened = open_mirko_db(&path).expect("reopen");
    assert_eq!(reopened.schema_version().expect("schema version"), 7);
    assert!(reopened
        .apply_migrations()
        .expect("reopen apply")
        .is_empty());
    let conn = reopened.connect().expect("connect after reopen");
    assert_eq!(migration_rows(&conn), before);
    verify_seeded_data(&conn);
}

#[test]
fn adopts_existing_v7_database_without_modifying_data_or_metadata() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("mirko.sqlite");
    let db = open_mirko_db(&path).expect("open");
    let conn = db.connect().expect("connect");
    seed_full_dataset(&conn);
    let counts_before = table_counts(&conn);
    let rows_before = migration_rows(&conn);
    let tables_before = schema_tables(&conn).expect("tables");
    let views_before = schema_views(&conn).expect("views");
    let indexes_before = schema_indexes(&conn).expect("indexes");
    verify_seeded_data(&conn);
    drop(conn);
    drop(db);

    let adopted = open_mirko_db(&path).expect("adopt v7 database");
    assert_eq!(adopted.schema_version().expect("schema version"), 7);
    assert!(adopted.apply_migrations().expect("no-op apply").is_empty());
    let conn = adopted.connect().expect("connect adopted");
    assert_eq!(table_counts(&conn), counts_before);
    assert_eq!(migration_rows(&conn), rows_before);
    assert_eq!(schema_tables(&conn).expect("tables"), tables_before);
    assert_eq!(schema_views(&conn).expect("views"), views_before);
    assert_eq!(schema_indexes(&conn).expect("indexes"), indexes_before);
    assert_eq!(pragma_i64(&conn, "user_version"), 7);
    verify_seeded_data(&conn);
}

#[test]
fn adopts_legacy_metadata_with_zeroed_user_version() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("mirko.sqlite");
    let db = open_mirko_db(&path).expect("open");
    let conn = db.connect().expect("connect");
    seed_full_dataset(&conn);
    let rows_before = migration_rows(&conn);
    conn.execute_batch("PRAGMA user_version = 0;")
        .expect("zero user_version");
    drop(conn);
    drop(db);

    let adopted = open_mirko_db(&path).expect("adopt legacy rows");
    assert_eq!(adopted.schema_version().expect("schema version"), 7);
    assert_eq!(
        schema_version(&adopted.connect().expect("connect")).expect("raw version"),
        7
    );
    assert!(adopted.apply_migrations().expect("no-op apply").is_empty());
    let conn = adopted.connect().expect("connect adopted");
    assert_eq!(migration_rows(&conn), rows_before);
    assert_eq!(pragma_i64(&conn, "user_version"), 7);
    verify_seeded_data(&conn);
}

#[test]
fn adopts_user_version_with_missing_or_partial_schema_migration_table() {
    let dir = tempdir().expect("tempdir");

    // Case 1: user_version = 7 but schema_migration table is missing entirely.
    let missing_table_path = dir.path().join("missing-table.sqlite");
    let db = open_mirko_db(&missing_table_path).expect("open");
    let conn = db.connect().expect("connect");
    seed_full_dataset(&conn);
    conn.execute_batch("DROP TABLE schema_migration; PRAGMA user_version = 7;")
        .expect("drop metadata table");
    drop(conn);
    drop(db);

    let adopted = open_mirko_db(&missing_table_path).expect("adopt without metadata table");
    assert_eq!(
        adopted.apply_migrations().expect("no-op apply"),
        Vec::<i64>::new()
    );
    let conn = adopted.connect().expect("connect");
    assert_eq!(pragma_i64(&conn, "user_version"), 7);
    let rows = migration_rows(&conn);
    assert_eq!(
        rows.iter().map(|(version, _)| *version).collect::<Vec<_>>(),
        vec![1, 2, 3, 4, 5, 6, 7]
    );
    assert!(rows.iter().all(|(_, applied_at)| !applied_at.is_empty()));
    verify_seeded_data(&conn);
    drop(conn);

    // Case 2: user_version = 7, table exists with rows 1..=5; only 6 and 7
    // are backfilled and existing timestamps stay untouched.
    let partial_rows_path = dir.path().join("partial-rows.sqlite");
    let db = open_mirko_db(&partial_rows_path).expect("open");
    let conn = db.connect().expect("connect");
    seed_full_dataset(&conn);
    conn.execute_batch("DELETE FROM schema_migration WHERE version > 5; PRAGMA user_version = 7;")
        .expect("truncate metadata rows");
    let existing_before: Vec<(i64, String)> = migration_rows(&conn);
    assert_eq!(existing_before.len(), 5);
    drop(conn);
    drop(db);

    let adopted = open_mirko_db(&partial_rows_path).expect("adopt partial metadata rows");
    assert!(adopted.apply_migrations().expect("no-op apply").is_empty());
    let conn = adopted.connect().expect("connect");
    let existing_after = migration_rows(&conn);
    assert_eq!(existing_after.len(), 7);
    assert_eq!(&existing_after[..5], &existing_before[..]);
    assert_eq!(pragma_i64(&conn, "user_version"), 7);
    verify_seeded_data(&conn);
}

#[test]
fn adopts_legacy_metadata_when_user_version_lags_behind_rows() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("mirko.sqlite");
    let db = open_mirko_db(&path).expect("open");
    let conn = db.connect().expect("connect");
    seed_full_dataset(&conn);
    let rows_before = migration_rows(&conn);
    conn.execute_batch("PRAGMA user_version = 3;")
        .expect("lower user_version");
    drop(conn);
    drop(db);

    let adopted = open_mirko_db(&path).expect("adopt lagging user_version");
    assert_eq!(adopted.schema_version().expect("schema version"), 7);
    assert!(adopted.apply_migrations().expect("no-op apply").is_empty());
    let conn = adopted.connect().expect("connect");
    assert_eq!(migration_rows(&conn), rows_before);
    assert_eq!(pragma_i64(&conn, "user_version"), 7);
    assert_eq!(current_schema_version(&conn).expect("effective version"), 7);
    verify_seeded_data(&conn);
}

#[test]
fn upgrades_v4_database_backfills_latest_node_status_and_drops_position_tag() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("v4.sqlite");
    let db = create_partial_database(&path, 4);
    let mut conn = db.connect().expect("connect");

    let notes = [
        (
            "tdoc",
            "S3-264202",
            "Older support",
            Some("Support"),
            "2026-10-16T13:00:00.000000Z",
            "2026-10-16T13:05:00.000000Z",
        ),
        (
            "tdoc",
            "S3-264202",
            "Clarify",
            Some("Clarify"),
            "2026-10-16T14:00:00.000000Z",
            "2026-10-16T14:05:00.000000Z",
        ),
        (
            "tdoc",
            "S3-264202",
            "Latest object",
            Some("Object"),
            "2026-10-16T15:00:00.000000Z",
            "2026-10-16T15:05:00.000000Z",
        ),
        (
            "tdoc",
            "S3-264203",
            "Null tag",
            None,
            "2026-10-16T12:00:00.000000Z",
            "2026-10-16T12:00:00.000000Z",
        ),
        (
            "tdoc",
            "S3-264203",
            "Support before tie",
            Some("Support"),
            "2026-10-16T13:00:00.000000Z",
            "2026-10-16T13:10:00.000000Z",
        ),
        (
            "tdoc",
            "S3-264203",
            "Clarify wins tie on id",
            Some("Clarify"),
            "2026-10-16T13:00:00.000000Z",
            "2026-10-16T13:10:00.000000Z",
        ),
        (
            "tdoc",
            "S3-264204",
            "Only untagged",
            None,
            "2026-10-16T12:00:00.000000Z",
            "2026-10-16T12:00:00.000000Z",
        ),
        (
            "assertion",
            "A-1",
            "Older object",
            Some("Object"),
            "2026-10-16T10:00:00.000000Z",
            "2026-10-16T10:05:00.000000Z",
        ),
        (
            "assertion",
            "A-1",
            "Newer object",
            Some("Object"),
            "2026-10-16T11:00:00.000000Z",
            "2026-10-16T11:10:00.000000Z",
        ),
    ];
    for (target_kind, target_ref, body, position_tag, created_at, updated_at) in notes {
        conn.execute(
            "INSERT INTO note(target_kind, target_ref, body, position_tag, author, source, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, 'ben', 'user', ?5, ?6)",
            params![target_kind, target_ref, body, position_tag, created_at, updated_at],
        )
        .expect("insert v4 note");
    }
    let rows_before = migration_rows(&conn);
    assert_eq!(rows_before.len(), 4);
    assert_eq!(pragma_i64(&conn, "user_version"), 4);

    assert_eq!(
        apply_migrations(&mut conn).expect("upgrade v4"),
        vec![5, 6, 7]
    );
    assert_eq!(pragma_i64(&conn, "user_version"), 7);
    let rows_after = migration_rows(&conn);
    assert_eq!(rows_after.len(), 7);
    assert_eq!(&rows_after[..4], &rows_before[..]);

    let statuses: Vec<(String, String, String, String)> = {
        let mut statement = conn
            .prepare(
                "SELECT target_kind, target_ref, status, updated_at FROM node_status \
                 ORDER BY target_kind, target_ref",
            )
            .expect("prepare node_status");
        let rows = statement
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .expect("query node_status");
        rows.map(|row| row.expect("status row")).collect()
    };
    assert_eq!(
        statuses,
        vec![
            (
                "assertion".to_owned(),
                "A-1".to_owned(),
                "Object".to_owned(),
                "2026-10-16T11:10:00.000000Z".to_owned(),
            ),
            (
                "tdoc".to_owned(),
                "S3-264202".to_owned(),
                "Object".to_owned(),
                "2026-10-16T15:05:00.000000Z".to_owned(),
            ),
            (
                "tdoc".to_owned(),
                "S3-264203".to_owned(),
                "Clarify".to_owned(),
                "2026-10-16T13:10:00.000000Z".to_owned(),
            ),
        ]
    );

    let note_columns = table_columns(&conn, "note");
    assert!(!note_columns.iter().any(|column| column == "position_tag"));
    let note_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM note", [], |row| row.get(0))
        .expect("note count");
    assert_eq!(note_count, 9);
    let body: String = conn
        .query_row(
            "SELECT body FROM note WHERE target_ref = 'S3-264204'",
            [],
            |row| row.get(0),
        )
        .expect("preserved note body");
    assert_eq!(body, "Only untagged");
    validate_schema(&conn).expect("schema after v4 upgrade");
    drop(conn);

    let reopened = open_mirko_db(&path).expect("reopen upgraded v4");
    assert!(reopened.apply_migrations().expect("no-op").is_empty());
    let conn = reopened.connect().expect("connect reopened");
    let status_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM node_status", [], |row| row.get(0))
        .expect("status count");
    assert_eq!(status_count, 3);
}

#[test]
fn upgrades_from_v5_and_v6_apply_only_missing_migrations() {
    for (up_to, expected_applied) in [(5usize, vec![6, 7]), (6usize, vec![7])] {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("partial.sqlite");
        let db = create_partial_database(&path, up_to);
        let mut conn = db.connect().expect("connect");
        conn.execute(
            "INSERT INTO note(target_kind, target_ref, body, author, source) \
             VALUES ('tdoc', 'S3-264202', 'Preserved note', 'ben', 'user')",
            [],
        )
        .expect("insert note");
        if up_to == 6 {
            conn.execute(
                "INSERT INTO hidden_node(target_kind, target_ref) VALUES ('tdoc', 'S3-264202')",
                [],
            )
            .expect("insert hidden node");
        }
        let rows_before = migration_rows(&conn);
        assert_eq!(rows_before.len(), up_to);

        assert_eq!(
            apply_migrations(&mut conn).expect("apply remaining migrations"),
            expected_applied
        );
        assert_eq!(pragma_i64(&conn, "user_version"), 7);
        let rows_after = migration_rows(&conn);
        assert_eq!(rows_after.len(), 7);
        assert_eq!(&rows_after[..up_to], &rows_before[..]);
        assert_eq!(
            rows_after
                .iter()
                .map(|(version, _)| *version)
                .collect::<Vec<_>>(),
            vec![1, 2, 3, 4, 5, 6, 7]
        );

        let note_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM note WHERE body = 'Preserved note'",
                [],
                |row| row.get(0),
            )
            .expect("note count");
        assert_eq!(note_count, 1);
        let hidden_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM hidden_node", [], |row| row.get(0))
            .expect("hidden node count");
        assert_eq!(hidden_count, i64::from(up_to == 6));
        let notification_tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'notification_seen'",
                [],
                |row| row.get(0),
            )
            .expect("notification_seen exists");
        assert_eq!(notification_tables, 1);
        validate_schema(&conn).expect("schema after partial upgrade");
        drop(conn);

        let reopened = open_mirko_db(&path).expect("reopen upgraded database");
        assert!(reopened.apply_migrations().expect("no-op").is_empty());
        assert_eq!(reopened.schema_version().expect("version"), 7);
    }
}

#[test]
fn newer_schema_version_is_rejected_without_writes() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("newer.sqlite");
    {
        let conn = Connection::open(&path).expect("raw open");
        conn.execute_batch("PRAGMA user_version = 8;")
            .expect("set newer version");
    }

    let error = open_mirko_db(&path).expect_err("newer schema rejected");
    match error {
        MirkoDbError::Migration(MigrationError::NewerSchema {
            found: 8,
            latest: 7,
        }) => {}
        other => panic!("unexpected error: {other:?}"),
    }
    {
        let conn = Connection::open(&path).expect("raw inspect");
        assert_eq!(pragma_i64(&conn, "user_version"), 8);
        assert!(schema_tables(&conn).expect("tables").is_empty());
    }

    let db = open_mirko_db_with_migrations(&path, false).expect("open without migrating");
    assert_eq!(db.schema_version().expect("raw version"), 8);
    let error = db.apply_migrations().expect_err("apply rejected");
    assert!(matches!(
        error,
        MirkoDbError::Migration(MigrationError::NewerSchema {
            found: 8,
            latest: 7
        })
    ));
    let error = open_read_only(&path).expect_err("read-only rejects newer schema");
    assert!(matches!(
        error,
        MirkoDbError::Migration(MigrationError::NewerSchema {
            found: 8,
            latest: 7
        })
    ));

    // Newer legacy schema_migration row is also rejected even with user_version 0.
    let legacy_path = dir.path().join("newer-legacy.sqlite");
    {
        let conn = Connection::open(&legacy_path).expect("raw open");
        conn.execute_batch(
            "CREATE TABLE schema_migration (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL);
             INSERT INTO schema_migration(version, applied_at) VALUES (8, '2026-10-16T00:00:00.000Z');
             PRAGMA user_version = 0;",
        )
        .expect("seed newer legacy metadata");
    }
    let error = open_mirko_db(&legacy_path).expect_err("newer legacy schema rejected");
    assert!(matches!(
        error,
        MirkoDbError::Migration(MigrationError::NewerSchema {
            found: 8,
            latest: 7
        })
    ));
}

#[test]
fn failed_migration_rolls_back_atomically_with_version_name_and_message() {
    const CUSTOM: [MirkoMigration; 2] = [
        MirkoMigration {
            version: 1,
            name: "good",
            sql: "CREATE TABLE schema_migration (
                    version INTEGER PRIMARY KEY,
                    applied_at TEXT NOT NULL
                 );
                 CREATE TABLE good (id INTEGER PRIMARY KEY);",
        },
        MirkoMigration {
            version: 2,
            name: "bad",
            sql: "CREATE TABLE partial (id INTEGER PRIMARY KEY);
                  THIS IS NOT VALID SQL;",
        },
    ];

    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("rollback.sqlite");
    let db = open_mirko_db_with_migrations(&path, false).expect("open without migrations");
    let mut conn = db.connect().expect("connect");
    let error = apply_migrations_with(&mut conn, &CUSTOM).expect_err("migration fails");
    match &error {
        MigrationError::Apply {
            version,
            name,
            source,
        } => {
            assert_eq!(*version, 2);
            assert_eq!(*name, "bad");
            assert!(!source.to_string().is_empty());
            assert!(source.to_string().contains("syntax"));
        }
        other => panic!("unexpected error: {other:?}"),
    }
    let message = error.to_string();
    assert!(message.contains("0002_bad.sql"));
    assert!(message.contains("failed"));
    assert_eq!(schema_version(&conn).expect("schema version"), 1);
    assert_eq!(pragma_i64(&conn, "user_version"), 1);
    assert_eq!(
        migration_rows(&conn)
            .into_iter()
            .map(|(version, _)| version)
            .collect::<Vec<_>>(),
        vec![1]
    );
    let tables = schema_tables(&conn).expect("tables");
    assert!(tables.contains("good"));
    assert!(!tables.contains("partial"));
}

#[test]
fn embedded_migration_failure_rolls_back_without_partial_objects() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("embedded-failure.sqlite");
    let db = create_partial_database(&path, 5);
    let conn = db.connect().expect("connect");
    // Pre-existing conflicting object makes migration 0006 fail at runtime.
    conn.execute_batch("CREATE TABLE hidden_node (dummy TEXT);")
        .expect("create conflicting table");
    drop(conn);
    drop(db);

    let error = open_mirko_db(&path).expect_err("migration 6 must fail");
    match &error {
        MirkoDbError::Migration(MigrationError::Apply { version, name, .. }) => {
            assert_eq!(*version, 6);
            assert_eq!(*name, "hidden_node");
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert!(error.to_string().contains("0006_hidden_node.sql"));

    let db = open_mirko_db_with_migrations(&path, false).expect("inspect database");
    let conn = db.connect().expect("connect");
    assert_eq!(pragma_i64(&conn, "user_version"), 5);
    assert_eq!(
        migration_rows(&conn)
            .into_iter()
            .map(|(version, _)| version)
            .collect::<Vec<_>>(),
        vec![1, 2, 3, 4, 5]
    );
    let notification_seen: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'notification_seen'",
            [],
            |row| row.get(0),
        )
        .expect("check notification_seen");
    assert_eq!(notification_seen, 0);
    assert_eq!(table_columns(&conn, "hidden_node"), vec!["dummy"]);
}

#[test]
fn open_without_migrations_and_read_only_helpers() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("migration-control.sqlite");
    let db = open_mirko_db_with_migrations(&path, false).expect("open without migrating");
    assert_eq!(db.schema_version().expect("version"), 0);
    let error = open_read_only(&path).expect_err("v0 is outdated");
    assert!(matches!(
        error,
        MirkoDbError::Migration(MigrationError::OutdatedSchema {
            found: 0,
            latest: 7
        })
    ));

    assert_eq!(
        db.apply_migrations().expect("apply"),
        vec![1, 2, 3, 4, 5, 6, 7]
    );
    assert!(db.apply_migrations().expect("second apply").is_empty());
    assert_eq!(db.schema_version().expect("version"), 7);

    let conn = open_mirko_db_read_only(&path).expect("read-only open");
    assert_eq!(pragma_i64(&conn, "foreign_keys"), 1);
    assert_eq!(
        pragma_i64(&conn, "busy_timeout"),
        i64::try_from(MIRKO_BUSY_TIMEOUT.as_millis()).expect("timeout fits")
    );
    assert_eq!(pragma_i64(&conn, "synchronous"), 1);
    assert_eq!(pragma_i64(&conn, "user_version"), 7);
    assert_eq!(
        pragma_string(&conn, "journal_mode").to_ascii_lowercase(),
        "wal"
    );
    let error = conn
        .execute(
            "INSERT INTO meeting_meta(key, value) VALUES (?1, ?2)",
            ["k", "v"],
        )
        .expect_err("read-only write rejected");
    assert!(matches!(error, rusqlite::Error::SqliteFailure(_, _)));

    let conn = db.connect_read_only().expect("handle read-only");
    let table_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'",
            [],
            |row| row.get(0),
        )
        .expect("read sqlite_master");
    assert!(table_count >= 1);
    let conn = db.open_read_only().expect("alias read-only");
    let meta_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM meeting_meta", [], |row| row.get(0))
        .expect("read meta");
    assert_eq!(meta_count, 0);
    db.validate_schema().expect("validate schema");
}

#[test]
fn schema_validation_reports_missing_objects() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("schema-check.sqlite");
    let db = open_mirko_db(&path).expect("open");
    let conn = db.connect().expect("connect");
    conn.execute_batch(
        "DROP TABLE notification_seen; DROP VIEW edge_current; DROP INDEX idx_note_target;",
    )
    .expect("damage schema");
    let error = validate_schema(&conn).expect_err("missing objects detected");
    match error {
        MigrationError::MissingSchema { missing } => {
            assert!(missing.contains("notification_seen"));
            assert!(missing.contains("edge_current"));
            assert!(missing.contains("idx_note_target"));
        }
        other => panic!("unexpected error: {other:?}"),
    }
    drop(conn);

    let error = open_mirko_db(&path).expect_err("open validates schema");
    assert!(matches!(
        error,
        MirkoDbError::Migration(MigrationError::MissingSchema { .. })
    ));
    let error = open_read_only(&path).expect_err("read-only validates schema");
    assert!(matches!(
        error,
        MirkoDbError::Migration(MigrationError::MissingSchema { .. })
    ));
}

#[test]
fn path_and_file_errors_are_typed() {
    assert!(matches!(
        open_mirko_db(Path::new("")).expect_err("empty path"),
        MirkoDbError::InvalidPath { .. }
    ));
    assert!(matches!(
        open_mirko_db(Path::new(":memory:")).expect_err("in-memory path"),
        MirkoDbError::InvalidPath { .. }
    ));

    let dir = tempdir().expect("tempdir");
    assert!(matches!(
        open_mirko_db(dir.path()).expect_err("directory path"),
        MirkoDbError::NotRegularFile { .. }
    ));
    assert!(matches!(
        open_read_only(dir.path()).expect_err("directory read-only"),
        MirkoDbError::NotRegularFile { .. }
    ));

    let missing = dir.path().join("missing.sqlite");
    assert!(matches!(
        open_read_only(&missing).expect_err("missing read-only"),
        MirkoDbError::MissingDatabase { .. }
    ));

    let blocker = dir.path().join("blocker");
    fs::write(&blocker, b"regular file blocks parent directory").expect("write blocker");
    let nested = blocker.join("nested.sqlite");
    assert!(matches!(
        open_mirko_db(&nested).expect_err("parent is a file"),
        MirkoDbError::CreateDir { .. }
    ));

    let garbage = dir.path().join("garbage.sqlite");
    fs::write(&garbage, b"this is not a SQLite database").expect("write garbage");
    let error = open_mirko_db(&garbage).expect_err("garbage database");
    assert!(matches!(
        error,
        MirkoDbError::Db(_) | MirkoDbError::Sqlite(_) | MirkoDbError::Migration(_)
    ));
    assert!(open_read_only(&garbage).is_err());

    let created_parent = dir
        .path()
        .join("created")
        .join("child")
        .join("mirko.sqlite");
    let created = open_mirko_db(&created_parent).expect("create parent directories");
    assert!(created_parent.is_file());
    assert_eq!(created.schema_version().expect("schema version"), 7);
}
