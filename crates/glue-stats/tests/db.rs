//! Stats schema, validation, atomic rebuild/backup and restore tests (P4-02).

use std::fs;
use std::path::{Path, PathBuf};

use glue_core::db;
use glue_stats::db::{
    backup_path, rebuild_stats_database, restore_stats_backup, validate_stats_database,
    StatsDatabaseValidation, StatsDb, StatsDbError,
};
use glue_stats::schema::{ensure_stats_schema, REQUIRED_TABLES, STATS_SCHEMA_SQL};
use glue_stats::snapshots::{get_latest_snapshot, record_fetch_log, store_snapshot};
use rusqlite::Connection;
use tempfile::tempdir;

fn column_signature(conn: &Connection, table: &str) -> Vec<String> {
    let mut statement = conn
        .prepare(&format!("PRAGMA table_info(\"{table}\")"))
        .unwrap();
    statement
        .query_map([], |row| {
            let name: String = row.get(1)?;
            let kind: String = row.get(2)?;
            let notnull: i64 = row.get(3)?;
            let default: Option<String> = row.get(4)?;
            let pk: i64 = row.get(5)?;
            Ok(format!(
                "{name}|{kind}|{notnull}|{}|{pk}",
                default.unwrap_or_else(|| "-".to_owned())
            ))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn expected_columns(table: &str) -> Vec<&'static str> {
    match table {
        "snapshot" => vec![
            "id|INTEGER|0|-|1",
            "kind|TEXT|1|-|0",
            "key|TEXT|1|-|0",
            "fetched_at|TEXT|1|-|0",
            "sha256|TEXT|1|-|0",
            "body|TEXT|1|-|0",
        ],
        "fetch_log" => vec![
            "id|INTEGER|0|-|1",
            "kind|TEXT|1|-|0",
            "key|TEXT|1|-|0",
            "status|TEXT|1|-|0",
            "fetched_at|TEXT|1|-|0",
            "note|TEXT|0|-|0",
        ],
        "meeting" => vec![
            "meeting_id|INTEGER|0|-|1",
            "tb_id|INTEGER|0|-|0",
            "tb|TEXT|0|-|0",
            "group_code|TEXT|0|-|0",
            "type|TEXT|0|-|0",
            "title|TEXT|0|-|0",
            "short_title|TEXT|0|-|0",
            "start_date|TEXT|0|-|0",
            "end_date|TEXT|0|-|0",
            "location|TEXT|0|-|0",
            "online|INTEGER|0|-|0",
            "doc_count|INTEGER|0|-|0",
            "cancelled|INTEGER|0|0|0",
            "truncated|INTEGER|0|0|0",
            "f2f_reported|INTEGER|0|-|0",
            "weight|REAL|0|1.0|0",
        ],
        "person" => vec![
            "person_id|INTEGER|0|-|1",
            "display|TEXT|0|-|0",
            "first_seen|TEXT|0|-|0",
            "last_seen|TEXT|0|-|0",
        ],
        "org" => vec![
            "org_id|INTEGER|0|-|1",
            "canonical_name|TEXT|1|-|0",
            "kind|TEXT|0|-|0",
        ],
        "org_alias" => vec![
            "alias_id|INTEGER|0|-|1",
            "raw_name_norm|TEXT|1|-|0",
            "org_id|INTEGER|1|-|0",
            "seen_count|INTEGER|0|0|0",
            "source|TEXT|0|-|0",
        ],
        "org_ownership" => vec![
            "id|INTEGER|0|-|1",
            "org_id|INTEGER|1|-|0",
            "version|INTEGER|1|-|0",
            "ultimate_org_id|INTEGER|0|-|0",
            "registration_country|TEXT|0|-|0",
            "owner_country|TEXT|0|-|0",
            "worker_country|TEXT|0|-|0",
            "method|TEXT|1|-|0",
            "confidence|REAL|1|-|0",
            "evidence_url|TEXT|0|-|0",
            "decided_at|TEXT|1|-|0",
            "decided_by|TEXT|0|-|0",
        ],
        "attendance" => vec![
            "participant_id|INTEGER|0|-|1",
            "person_id|INTEGER|1|-|0",
            "meeting_id|INTEGER|1|-|0",
            "hiring_org_id|INTEGER|1|-|0",
            "representing_org_id|INTEGER|0|-|0",
            "role_raw|TEXT|0|-|0",
            "role_class|TEXT|0|-|0",
            "presence_type|INTEGER|0|-|0",
            "presence_confirmed|INTEGER|0|-|0",
            "registered_at|TEXT|0|-|0",
            "confirmed_at|TEXT|0|-|0",
            "registration_country|TEXT|0|-|0",
            "legacy_owner_country|TEXT|0|-|0",
            "resolution_version|INTEGER|1|-|0",
        ],
        other => panic!("unexpected table {other}"),
    }
}

fn index_columns(conn: &Connection, index: &str) -> Vec<String> {
    let mut statement = conn
        .prepare(&format!("PRAGMA index_info(\"{index}\")"))
        .unwrap();
    statement
        .query_map([], |row| row.get::<_, String>(2))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn unique_index_columns(conn: &Connection, table: &str) -> Vec<Vec<String>> {
    let mut statement = conn
        .prepare(&format!("PRAGMA index_list(\"{table}\")"))
        .unwrap();
    let rows: Vec<(String, i64, String)> = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let mut unique = Vec::new();
    for (name, is_unique, origin) in rows {
        if is_unique == 1 && origin == "u" {
            unique.push(index_columns(conn, &name));
        }
    }
    unique.sort();
    unique
}

fn insert_sample_rows(conn: &Connection) {
    conn.execute_batch(
        "INSERT INTO org (org_id, canonical_name, kind) VALUES (1, 'Acme', 'company');
         INSERT INTO org_alias (alias_id, raw_name_norm, org_id, seen_count, source)
           VALUES (1, 'acme', 1, 2, 'portal');
         INSERT INTO org_ownership
           (id, org_id, version, method, confidence, decided_at)
           VALUES (1, 1, 1, 'manual', 0.9, '2026-01-01T00:00:00Z');
         INSERT INTO meeting (meeting_id, title, online, cancelled, weight)
           VALUES (1, 'SA3#1', 0, 0, 1.0);
         INSERT INTO person (person_id, display) VALUES (1, 'Alice');
         INSERT INTO attendance
           (participant_id, person_id, meeting_id, hiring_org_id, resolution_version)
           VALUES (1, 1, 1, 1, 1);",
    )
    .unwrap();
    store_snapshot(
        conn,
        "meetings",
        "2026",
        "2026-01-01T00:00:00Z",
        "{\"meetings\":[]}",
    )
    .unwrap();
    record_fetch_log(
        conn,
        "meetings",
        "2026",
        "ok",
        "2026-01-01T00:00:00Z",
        Some("fetched"),
    )
    .unwrap();
}

fn create_stats_db(path: &Path) -> Connection {
    let mut conn = db::open(path).unwrap();
    ensure_stats_schema(&mut conn).unwrap();
    insert_sample_rows(&conn);
    conn
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn directory_entries(path: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn assert_no_sidecars(path: &Path) {
    for suffix in ["-wal", "-shm", "-journal"] {
        assert!(
            !sidecar(path, suffix).exists(),
            "unexpected sidecar {}",
            sidecar(path, suffix).display()
        );
    }
}

fn snapshot_ids(path: &Path) -> Vec<i64> {
    let conn = db::open_read_only(path).unwrap();
    let mut statement = conn.prepare("SELECT id FROM snapshot ORDER BY id").unwrap();
    statement
        .query_map([], |row| row.get::<_, i64>(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[test]
fn new_database_has_exact_legacy_schema_and_records_migration() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("3gpp.sqlite");
    let db = StatsDb::open(&path).unwrap();
    assert_eq!(db.path(), path);
    let conn = db.connect_read_only().unwrap();

    let mut expected_tables: Vec<String> = REQUIRED_TABLES
        .iter()
        .map(|table| (*table).to_owned())
        .collect();
    expected_tables.push("schema_migrations".to_owned());
    expected_tables.sort();
    let actual_tables: Vec<String> = {
        let mut statement = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap();
        statement
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(actual_tables, expected_tables);

    for table in REQUIRED_TABLES {
        assert_eq!(
            column_signature(&conn, table),
            expected_columns(table),
            "column mismatch for {table}"
        );
    }

    let recorded: (i64, String) = conn
        .query_row(
            "SELECT version, name FROM schema_migrations ORDER BY version",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(recorded, (1, "stats_canonical_schema".to_owned()));
    let applied_at: String = conn
        .query_row("SELECT applied_at FROM schema_migrations", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert!(applied_at.ends_with('Z'));

    let mut indexes: Vec<String> = {
        let mut statement = conn
            .prepare(
                "SELECT name FROM sqlite_master
                 WHERE type = 'index' AND name NOT LIKE 'sqlite_autoindex%'
                 ORDER BY name",
            )
            .unwrap();
        statement
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    indexes.sort();
    assert_eq!(
        indexes,
        vec![
            "idx_att_meeting",
            "idx_att_org",
            "idx_att_person",
            "idx_own_org_version"
        ]
    );
    assert_eq!(index_columns(&conn, "idx_att_meeting"), vec!["meeting_id"]);
    assert_eq!(index_columns(&conn, "idx_att_person"), vec!["person_id"]);
    assert_eq!(index_columns(&conn, "idx_att_org"), vec!["hiring_org_id"]);
    assert_eq!(
        index_columns(&conn, "idx_own_org_version"),
        vec!["org_id", "version"]
    );

    assert_eq!(
        unique_index_columns(&conn, "snapshot"),
        vec![vec![
            "kind".to_owned(),
            "key".to_owned(),
            "sha256".to_owned()
        ]]
    );
    assert_eq!(
        unique_index_columns(&conn, "org_ownership"),
        vec![vec!["org_id".to_owned(), "version".to_owned()]]
    );

    for table in ["org_alias", "org_ownership"] {
        let mut statement = conn
            .prepare(&format!("PRAGMA foreign_key_list(\"{table}\")"))
            .unwrap();
        let foreign_keys: Vec<(String, String, String)> = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            foreign_keys,
            vec![("org".to_owned(), "org_id".to_owned(), "org_id".to_owned())],
            "foreign key mismatch for {table}"
        );
    }

    let foreign_keys: i64 = conn
        .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
        .unwrap();
    assert_eq!(foreign_keys, 1);
}

#[test]
fn legacy_database_without_migrations_is_preserved_and_migration_is_idempotent() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("legacy.sqlite");

    // Simulate an existing legacy gpp_stats database: schema applied directly
    // from gpp_stats/db.py, data present, no schema_migrations table.
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(STATS_SCHEMA_SQL).unwrap();
        insert_sample_rows(&conn);
    }
    let legacy_tables: Vec<String> = {
        let conn = Connection::open(&path).unwrap();
        let mut statement = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap();
        statement
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert!(!legacy_tables.iter().any(|name| name == "schema_migrations"));

    let db = StatsDb::open(&path).unwrap();
    db.ensure_schema().unwrap();
    db.ensure_schema().unwrap();

    let conn = db.connect_writable().unwrap();
    let foreign_keys: i64 = conn
        .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
        .unwrap();
    assert_eq!(foreign_keys, 1);

    let migration_rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM schema_migrations", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(migration_rows, 1);
    let migration: (i64, String) = conn
        .query_row("SELECT version, name FROM schema_migrations", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!(migration, (1, "stats_canonical_schema".to_owned()));

    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM org", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM attendance", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM snapshot", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM fetch_log", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        get_latest_snapshot(&conn, "meetings", "2026")
            .unwrap()
            .unwrap()
            .body,
        "{\"meetings\":[]}"
    );

    // Foreign keys are enforced on connections opened by StatsDb.
    assert!(conn
        .execute(
            "INSERT INTO org_alias (alias_id, raw_name_norm, org_id) VALUES (2, 'orphan', 999)",
            [],
        )
        .is_err());

    // Legacy data survived and the schema shape was unchanged.
    for table in REQUIRED_TABLES {
        assert_eq!(column_signature(&conn, table), expected_columns(table));
    }
}

#[test]
fn validate_good_database_reports_tables_and_counts_without_modifying_it() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("3gpp.sqlite");
    let conn = create_stats_db(&path);
    drop(conn);
    let original = fs::read(&path).unwrap();

    let validation = validate_stats_database(&path).unwrap();
    let expected_tables: Vec<String> = {
        let mut tables: Vec<String> = REQUIRED_TABLES
            .iter()
            .map(|table| (*table).to_owned())
            .collect();
        tables.sort();
        tables
    };
    assert_eq!(
        validation,
        StatsDatabaseValidation {
            path: path.clone(),
            file_size: fs::metadata(&path).unwrap().len(),
            required_tables: expected_tables,
            snapshot_count: 1,
            fetch_log_count: 1,
            meeting_count: 1,
            person_count: 1,
            org_count: 1,
            org_alias_count: 1,
            org_ownership_count: 1,
            attendance_count: 1,
        }
    );
    assert_eq!(fs::read(&path).unwrap(), original);
    assert_no_sidecars(&path);
}

#[test]
fn validate_rejects_missing_nonregular_missing_table_and_corrupt_databases() {
    let dir = tempdir().unwrap();
    let missing = dir.path().join("missing.sqlite");
    match validate_stats_database(&missing).unwrap_err() {
        StatsDbError::MissingDatabase { path } => assert_eq!(path, missing),
        other => panic!("unexpected error: {other}"),
    }
    match validate_stats_database(dir.path()).unwrap_err() {
        StatsDbError::NotRegularFile { path } => assert_eq!(path, dir.path()),
        other => panic!("unexpected error: {other}"),
    }

    let incomplete = dir.path().join("incomplete.sqlite");
    {
        let conn = db::open(&incomplete).unwrap();
        conn.execute_batch("CREATE TABLE snapshot (id INTEGER PRIMARY KEY);")
            .unwrap();
    }
    match validate_stats_database(&incomplete).unwrap_err() {
        StatsDbError::MissingTables { path, missing } => {
            assert_eq!(path, incomplete);
            assert_eq!(
                missing,
                "attendance, fetch_log, meeting, org, org_alias, org_ownership, person"
            );
        }
        other => panic!("unexpected error: {other}"),
    }
    assert_no_sidecars(&incomplete);

    let garbage = dir.path().join("garbage.sqlite");
    fs::write(&garbage, b"definitely not a SQLite database").unwrap();
    match validate_stats_database(&garbage).unwrap_err() {
        StatsDbError::Unreadable { path, message } => {
            assert_eq!(path, garbage);
            assert!(!message.is_empty());
        }
        other => panic!("unexpected error: {other}"),
    }
    assert_no_sidecars(&garbage);

    let truncated = dir.path().join("truncated.sqlite");
    create_stats_db(&truncated);
    fs::write(&truncated, b"SQLite format 3\0short").unwrap();
    assert!(matches!(
        validate_stats_database(&truncated),
        Err(StatsDbError::Unreadable { .. })
    ));
    assert_no_sidecars(&truncated);
}

#[test]
fn rebuild_creates_new_database_without_backup() {
    let dir = tempdir().unwrap();
    let state = dir.path().join("missing-parent");
    let canonical = state.join("3gpp.sqlite");

    let outcome = rebuild_stats_database(&canonical, |stage| {
        let mut conn = db::open(stage).map_err(|error| StatsDbError::Build(error.to_string()))?;
        ensure_stats_schema(&mut conn).map_err(|error| StatsDbError::Build(error.to_string()))?;
        conn.execute_batch("PRAGMA wal_autocheckpoint = 0;")
            .map_err(|error| StatsDbError::Build(error.to_string()))?;
        insert_sample_rows(&conn);
        Ok(())
    })
    .unwrap();

    assert_eq!(outcome.canonical_path, canonical);
    assert_eq!(outcome.backup_path, None);
    assert!(canonical.is_file());
    assert!(!backup_path(&canonical).exists());
    assert_eq!(outcome.validation.path, canonical);
    assert_eq!(outcome.validation.snapshot_count, 1);
    assert_eq!(outcome.validation.fetch_log_count, 1);
    assert_eq!(outcome.validation.meeting_count, 1);
    assert_eq!(outcome.validation.person_count, 1);
    assert_eq!(outcome.validation.org_count, 1);
    assert_eq!(outcome.validation.org_alias_count, 1);
    assert_eq!(outcome.validation.org_ownership_count, 1);
    assert_eq!(outcome.validation.attendance_count, 1);
    assert_eq!(
        outcome.validation.file_size,
        fs::metadata(&canonical).unwrap().len()
    );
    assert_no_sidecars(&canonical);
    assert_eq!(directory_entries(&state), vec!["3gpp.sqlite".to_owned()]);
}

#[test]
fn rebuild_over_existing_retains_previous_database_as_backup() {
    let dir = tempdir().unwrap();
    let canonical = dir.path().join("3gpp.sqlite");
    let backup = backup_path(&canonical);
    let conn = create_stats_db(&canonical);
    drop(conn);
    fs::write(&backup, b"stale backup").unwrap();

    let outcome = rebuild_stats_database(&canonical, |stage| {
        let conn = db::open(stage).map_err(|error| StatsDbError::Build(error.to_string()))?;
        store_snapshot(
            &conn,
            "meetings",
            "2027",
            "2027-01-01T00:00:00Z",
            "{\"meetings\":[2]}",
        )
        .map_err(|error| StatsDbError::Build(error.to_string()))?;
        Ok(())
    })
    .unwrap();

    assert_eq!(outcome.canonical_path, canonical);
    assert_eq!(outcome.backup_path, Some(backup.clone()));
    assert_eq!(outcome.validation.path, canonical);
    assert_eq!(outcome.validation.snapshot_count, 2);
    assert_eq!(snapshot_ids(&canonical), vec![1, 2]);
    assert_eq!(snapshot_ids(&backup), vec![1]);
    let backup_validation = validate_stats_database(&backup).unwrap();
    assert_eq!(backup_validation.path, backup);
    assert_eq!(backup_validation.snapshot_count, 1);
    assert_no_sidecars(&canonical);
    assert_no_sidecars(&backup);
    assert_eq!(
        directory_entries(dir.path()),
        vec!["3gpp.sqlite".to_owned(), "3gpp.sqlite.bak".to_owned()]
    );
}

#[test]
fn rebuild_closure_failure_leaves_canonical_and_existing_backup_untouched() {
    let dir = tempdir().unwrap();
    let canonical = dir.path().join("3gpp.sqlite");
    let backup = backup_path(&canonical);
    let conn = create_stats_db(&canonical);
    drop(conn);
    let canonical_before = fs::read(&canonical).unwrap();
    let backup_before = b"existing backup".to_vec();
    fs::write(&backup, &backup_before).unwrap();

    let error = rebuild_stats_database(&canonical, |stage| {
        let conn = db::open(stage).map_err(|error| StatsDbError::Build(error.to_string()))?;
        store_snapshot(
            &conn,
            "meetings",
            "partial",
            "2026-02-01T00:00:00Z",
            "partial",
        )
        .map_err(|error| StatsDbError::Build(error.to_string()))?;
        Err(StatsDbError::Build("simulated closure failure".to_owned()))
    })
    .unwrap_err();

    assert!(matches!(error, StatsDbError::Build(_)));
    assert_eq!(fs::read(&canonical).unwrap(), canonical_before);
    assert_eq!(fs::read(&backup).unwrap(), backup_before);
    assert_eq!(
        directory_entries(dir.path()),
        vec!["3gpp.sqlite".to_owned(), "3gpp.sqlite.bak".to_owned()]
    );
    assert_no_sidecars(&canonical);
}

#[test]
fn rebuild_validation_failure_leaves_canonical_and_backup_untouched() {
    let dir = tempdir().unwrap();
    let canonical = dir.path().join("3gpp.sqlite");
    let backup = backup_path(&canonical);
    let conn = create_stats_db(&canonical);
    drop(conn);
    let canonical_before = fs::read(&canonical).unwrap();
    let backup_before = b"existing backup".to_vec();
    fs::write(&backup, &backup_before).unwrap();

    match rebuild_stats_database(&canonical, |stage| {
        let conn = db::open(stage).map_err(|error| StatsDbError::Build(error.to_string()))?;
        conn.execute_batch("DROP TABLE attendance; DROP TABLE person;")
            .map_err(|error| StatsDbError::Build(error.to_string()))?;
        Ok(())
    })
    .unwrap_err()
    {
        StatsDbError::MissingTables { path, missing } => {
            assert_ne!(path, canonical);
            assert_eq!(missing, "attendance, person");
        }
        other => panic!("unexpected error: {other}"),
    }

    assert_eq!(fs::read(&canonical).unwrap(), canonical_before);
    assert_eq!(fs::read(&backup).unwrap(), backup_before);
    assert_eq!(
        directory_entries(dir.path()),
        vec!["3gpp.sqlite".to_owned(), "3gpp.sqlite.bak".to_owned()]
    );
    assert_no_sidecars(&canonical);

    assert!(matches!(
        rebuild_stats_database(&canonical, |stage| {
            fs::write(stage, b"not sqlite").map_err(|error| StatsDbError::Build(error.to_string()))
        }),
        Err(StatsDbError::Unreadable { .. })
    ));
    assert_eq!(fs::read(&canonical).unwrap(), canonical_before);
    assert_eq!(fs::read(&backup).unwrap(), backup_before);
    assert_eq!(
        directory_entries(dir.path()),
        vec!["3gpp.sqlite".to_owned(), "3gpp.sqlite.bak".to_owned()]
    );
}

#[test]
fn rebuild_preserves_uncheckpointed_wal_rows_and_normalizes_staging() {
    let dir = tempdir().unwrap();
    let canonical = dir.path().join("3gpp.sqlite");
    let backup = backup_path(&canonical);

    // Keep the writer open with autocheckpoint disabled so the row lives only
    // in the canonical -wal sidecar while the rebuild snapshots it.
    let mut writer = db::open(&canonical).unwrap();
    writer
        .execute_batch("PRAGMA wal_autocheckpoint = 0;")
        .unwrap();
    ensure_stats_schema(&mut writer).unwrap();
    store_snapshot(
        &writer,
        "meetings",
        "wal-key",
        "2026-01-01T00:00:00Z",
        "wal-body",
    )
    .unwrap();
    assert!(sidecar(&canonical, "-wal").exists());

    let outcome = rebuild_stats_database(&canonical, |stage| {
        let mut conn = db::open(stage).map_err(|error| StatsDbError::Build(error.to_string()))?;
        ensure_stats_schema(&mut conn).map_err(|error| StatsDbError::Build(error.to_string()))?;
        conn.execute_batch("PRAGMA wal_autocheckpoint = 0;")
            .map_err(|error| StatsDbError::Build(error.to_string()))?;
        store_snapshot(
            &conn,
            "meetings",
            "new-key",
            "2026-01-02T00:00:00Z",
            "new-body",
        )
        .map_err(|error| StatsDbError::Build(error.to_string()))?;
        Ok(())
    })
    .unwrap();
    drop(writer);

    assert_eq!(outcome.backup_path, Some(backup.clone()));
    assert_eq!(outcome.validation.snapshot_count, 2);
    assert_eq!(snapshot_ids(&canonical), vec![1, 2]);
    assert_eq!(snapshot_ids(&backup), vec![1]);
    let conn = db::open_read_only(&canonical).unwrap();
    assert_eq!(
        get_latest_snapshot(&conn, "meetings", "wal-key")
            .unwrap()
            .unwrap()
            .body,
        "wal-body"
    );
    drop(conn);
    assert_eq!(validate_stats_database(&backup).unwrap().snapshot_count, 1);
    assert_no_sidecars(&canonical);
    assert_no_sidecars(&backup);
}

#[test]
fn restore_backup_replaces_canonical_and_keeps_backup() {
    let dir = tempdir().unwrap();
    let canonical = dir.path().join("3gpp.sqlite");
    let backup = backup_path(&canonical);
    let conn = create_stats_db(&canonical);
    drop(conn);
    let outcome = rebuild_stats_database(&canonical, |stage| {
        let conn = db::open(stage).map_err(|error| StatsDbError::Build(error.to_string()))?;
        store_snapshot(
            &conn,
            "meetings",
            "2027",
            "2027-01-01T00:00:00Z",
            "{\"meetings\":[2]}",
        )
        .map_err(|error| StatsDbError::Build(error.to_string()))?;
        Ok(())
    })
    .unwrap();
    assert_eq!(outcome.backup_path, Some(backup.clone()));
    let backup_before = fs::read(&backup).unwrap();

    // Mutate canonical after the rebuild so restore has a visible effect.
    {
        let conn = db::open(&canonical).unwrap();
        store_snapshot(
            &conn,
            "meetings",
            "2028",
            "2028-01-01T00:00:00Z",
            "{\"meetings\":[3]}",
        )
        .unwrap();
    }
    assert_eq!(snapshot_ids(&canonical), vec![1, 2, 3]);

    let validation = restore_stats_backup(&canonical).unwrap();
    assert_eq!(validation.path, canonical);
    assert_eq!(validation.snapshot_count, 1);
    assert_eq!(snapshot_ids(&canonical), vec![1]);
    assert_eq!(fs::read(&backup).unwrap(), backup_before);
    assert_eq!(validate_stats_database(&backup).unwrap().snapshot_count, 1);
    assert_no_sidecars(&canonical);
    assert_eq!(
        directory_entries(dir.path()),
        vec!["3gpp.sqlite".to_owned(), "3gpp.sqlite.bak".to_owned()]
    );
}

#[test]
fn restore_backup_errors_when_backup_missing_or_invalid() {
    let dir = tempdir().unwrap();
    let canonical = dir.path().join("3gpp.sqlite");
    let backup = backup_path(&canonical);
    let conn = create_stats_db(&canonical);
    drop(conn);
    let canonical_before = fs::read(&canonical).unwrap();

    match restore_stats_backup(&canonical).unwrap_err() {
        StatsDbError::MissingBackup { path } => assert_eq!(path, backup),
        other => panic!("unexpected error: {other}"),
    }
    assert_eq!(fs::read(&canonical).unwrap(), canonical_before);
    assert!(!backup.exists());

    fs::write(&backup, b"invalid backup").unwrap();
    let backup_before = fs::read(&backup).unwrap();
    assert!(matches!(
        restore_stats_backup(&canonical),
        Err(StatsDbError::Unreadable { .. })
    ));
    assert_eq!(fs::read(&canonical).unwrap(), canonical_before);
    assert_eq!(fs::read(&backup).unwrap(), backup_before);
    assert_eq!(
        directory_entries(dir.path()),
        vec!["3gpp.sqlite".to_owned(), "3gpp.sqlite.bak".to_owned()]
    );
}
