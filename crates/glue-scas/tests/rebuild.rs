//! Atomic SCAS rebuild, validation, backup/restore and update-log tests (S3-05).

use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use glue_core::db;
use glue_scas::control::{
    append_update_log, append_update_log_lines, format_log_line, LogEntry, LogLevel,
};
use glue_scas::ingest::ensure_core_schema;
use glue_scas::rebuild::{
    backup_path, rebuild_scas_database, restore_scas_backup, validate_scas_database,
    DatabaseValidation, RebuildError, REQUIRED_TABLES,
};
use rusqlite::Connection;
use tempfile::tempdir;

fn insert_doc(conn: &Connection, doc_id: &str) {
    conn.execute(
        "INSERT INTO doc VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        rusqlite::params![doc_id, "33.511", "gNB", 17, "h", "00"],
    )
    .unwrap();
    let test_id = format!("test-{doc_id}");
    conn.execute(
        "INSERT INTO test VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        rusqlite::params![
            test_id, "1", "Section", "Threat", "Test", "Req", "33.501", "Desc", "Purpose", "Pre",
            "Steps", "Results", "Evidence"
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO test_to_doc VALUES (?1, ?2)",
        rusqlite::params![doc_id, test_id],
    )
    .unwrap();
}

fn create_core_db(path: &Path, doc_ids: &[&str]) {
    let conn = db::open(path).unwrap();
    ensure_core_schema(&conn).unwrap();
    for doc_id in doc_ids {
        insert_doc(&conn, doc_id);
    }
}

fn doc_ids(path: &Path) -> Vec<String> {
    let conn = db::open_read_only(path).unwrap();
    let mut statement = conn
        .prepare("SELECT doc_id FROM doc ORDER BY doc_id")
        .unwrap();
    statement
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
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

fn timestamp(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .unwrap()
        .with_timezone(&Utc)
}

#[test]
fn validate_good_database_reports_tables_counts_and_leaves_no_sidecars() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("scas.db");
    create_core_db(&db_path, &["33511-h00", "33512-h00"]);
    let original = fs::read(&db_path).unwrap();

    let validation = validate_scas_database(&db_path).unwrap();
    let expected_tables: Vec<String> = REQUIRED_TABLES.iter().map(|t| (*t).to_owned()).collect();
    assert_eq!(validation.path, db_path);
    assert!(validation.file_size > 0);
    assert_eq!(validation.required_tables, expected_tables);
    assert_eq!(validation.doc_count, 2);
    assert_eq!(validation.test_count, 2);
    assert_eq!(validation.test_to_doc_count, 2);
    assert_eq!(fs::read(&db_path).unwrap(), original);
    assert_no_sidecars(&db_path);
}

#[test]
fn validate_rejects_missing_and_non_regular_paths() {
    let dir = tempdir().unwrap();
    let missing = dir.path().join("missing.db");
    match validate_scas_database(&missing).unwrap_err() {
        RebuildError::MissingDatabase { path } => assert_eq!(path, missing),
        other => panic!("unexpected error: {other}"),
    }
    match validate_scas_database(dir.path()).unwrap_err() {
        RebuildError::NotRegularFile { path } => assert_eq!(path, dir.path()),
        other => panic!("unexpected error: {other}"),
    }
}

#[test]
fn validate_rejects_missing_tables_with_sorted_names() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("incomplete.db");
    {
        let conn = db::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE doc(doc_id PRIMARY KEY, doc_number, nf_name, release, mid_v, min_v);",
        )
        .unwrap();
    }
    match validate_scas_database(&db_path).unwrap_err() {
        RebuildError::MissingTables { path, missing } => {
            assert_eq!(path, db_path);
            assert_eq!(missing, "test, test_to_doc");
        }
        other => panic!("unexpected error: {other}"),
    }
    assert_no_sidecars(&db_path);
}

#[test]
fn validate_rejects_garbage_and_corrupt_files() {
    let dir = tempdir().unwrap();
    let garbage = dir.path().join("garbage.db");
    fs::write(&garbage, b"definitely not a SQLite database").unwrap();
    match validate_scas_database(&garbage).unwrap_err() {
        RebuildError::Unreadable { path, message } => {
            assert_eq!(path, garbage);
            assert!(!message.is_empty());
        }
        other => panic!("unexpected error: {other}"),
    }
    assert_no_sidecars(&garbage);

    let truncated = dir.path().join("truncated.db");
    create_core_db(&truncated, &["33511-h00"]);
    fs::write(&truncated, b"SQLite format 3\0short").unwrap();
    assert!(matches!(
        validate_scas_database(&truncated),
        Err(RebuildError::Unreadable { .. })
    ));
    assert_no_sidecars(&truncated);
}

#[test]
fn validate_rejects_integrity_failures() {
    let dir = tempdir().unwrap();
    let good = dir.path().join("good.db");
    {
        let conn = db::open(&good).unwrap();
        ensure_core_schema(&conn).unwrap();
        for index in 0..120 {
            insert_doc(&conn, &format!("doc-{index:03}"));
        }
    }
    let bytes = fs::read(&good).unwrap();
    let page_size = 4096usize;
    let page_count = bytes.len().div_ceil(page_size);
    let probe = dir.path().join("probe.db");
    let mut integrity_error = None;

    'search: for page in 1..page_count {
        let start = page * page_size;
        let end = ((page + 1) * page_size).min(bytes.len());
        for offset in [start + 16, start + page_size / 2, end.saturating_sub(32)] {
            if offset + 32 > bytes.len() {
                continue;
            }
            let mut corrupted = bytes.clone();
            for byte in &mut corrupted[offset..offset + 32] {
                *byte ^= 0xff;
            }
            fs::write(&probe, &corrupted).unwrap();
            if let Err(RebuildError::Integrity { path, detail }) = validate_scas_database(&probe) {
                assert_eq!(path, probe);
                assert!(!detail.is_empty());
                integrity_error = Some(detail);
                break 'search;
            }
        }
    }
    assert!(
        integrity_error.is_some(),
        "expected one corrupted page to fail PRAGMA integrity_check"
    );
}

#[test]
fn rebuild_creates_new_database_without_backup() {
    let dir = tempdir().unwrap();
    let state = dir.path().join("missing-parent");
    let canonical = state.join("scas.db");

    let outcome = rebuild_scas_database(&canonical, |stage| {
        let conn = db::open(stage).map_err(|error| RebuildError::Build(error.to_string()))?;
        ensure_core_schema(&conn).map_err(|error| RebuildError::Build(error.to_string()))?;
        conn.execute_batch("PRAGMA wal_autocheckpoint = 0;")
            .map_err(|error| RebuildError::Build(error.to_string()))?;
        insert_doc(&conn, "33511-h00");
        Ok(())
    })
    .unwrap();

    assert_eq!(outcome.canonical_path, canonical);
    assert_eq!(outcome.backup_path, None);
    assert!(canonical.is_file());
    assert!(!backup_path(&canonical).exists());
    assert_eq!(
        outcome.validation,
        DatabaseValidation {
            path: canonical.clone(),
            file_size: fs::metadata(&canonical).unwrap().len(),
            required_tables: vec![
                "doc".to_owned(),
                "test".to_owned(),
                "test_to_doc".to_owned()
            ],
            doc_count: 1,
            test_count: 1,
            test_to_doc_count: 1,
        }
    );
    assert_eq!(doc_ids(&canonical), vec!["33511-h00".to_owned()]);
    assert_no_sidecars(&canonical);
    assert_eq!(directory_entries(&state), vec!["scas.db".to_owned()]);
}

#[test]
fn rebuild_over_existing_retains_previous_database_as_backup() {
    let dir = tempdir().unwrap();
    let canonical = dir.path().join("scas.db");
    let backup = backup_path(&canonical);
    create_core_db(&canonical, &["33511-h00"]);
    // A stale prior backup is replaced with a consistent snapshot of the
    // previous canonical database.
    fs::write(&backup, b"stale backup").unwrap();

    let outcome = rebuild_scas_database(&canonical, |stage| {
        let conn = db::open(stage).map_err(|error| RebuildError::Build(error.to_string()))?;
        ensure_core_schema(&conn).map_err(|error| RebuildError::Build(error.to_string()))?;
        insert_doc(&conn, "33512-h00");
        Ok(())
    })
    .unwrap();

    assert_eq!(outcome.canonical_path, canonical);
    assert_eq!(outcome.backup_path, Some(backup.clone()));
    assert_eq!(outcome.validation.path, canonical);
    assert_eq!(outcome.validation.doc_count, 2);
    assert_eq!(
        doc_ids(&canonical),
        vec!["33511-h00".to_owned(), "33512-h00".to_owned()]
    );
    assert_eq!(doc_ids(&backup), vec!["33511-h00".to_owned()]);
    let backup_validation = validate_scas_database(&backup).unwrap();
    assert_eq!(backup_validation.path, backup);
    assert_eq!(backup_validation.doc_count, 1);
    assert_no_sidecars(&canonical);
    assert_eq!(
        directory_entries(dir.path()),
        vec!["scas.db".to_owned(), "scas.db.bak".to_owned()]
    );
}

#[test]
fn rebuild_closure_failure_leaves_canonical_and_existing_backup_untouched() {
    let dir = tempdir().unwrap();
    let canonical = dir.path().join("scas.db");
    let backup = backup_path(&canonical);
    create_core_db(&canonical, &["33511-h00"]);
    let canonical_before = fs::read(&canonical).unwrap();
    let backup_before = b"existing backup".to_vec();
    fs::write(&backup, &backup_before).unwrap();

    let error = rebuild_scas_database(&canonical, |stage| {
        // Even when the closure writes a partial/staged database before
        // failing, the canonical files must stay untouched.
        let conn = db::open(stage).map_err(|error| RebuildError::Build(error.to_string()))?;
        ensure_core_schema(&conn).map_err(|error| RebuildError::Build(error.to_string()))?;
        insert_doc(&conn, "partial");
        Err(RebuildError::Build("simulated closure failure".to_owned()))
    })
    .unwrap_err();

    assert!(matches!(error, RebuildError::Build(_)));
    assert_eq!(fs::read(&canonical).unwrap(), canonical_before);
    assert_eq!(fs::read(&backup).unwrap(), backup_before);
    assert_eq!(
        directory_entries(dir.path()),
        vec!["scas.db".to_owned(), "scas.db.bak".to_owned()]
    );
    assert_no_sidecars(&canonical);
}

#[test]
fn rebuild_validation_failure_leaves_canonical_and_backup_untouched() {
    let dir = tempdir().unwrap();
    let canonical = dir.path().join("scas.db");
    let backup = backup_path(&canonical);
    create_core_db(&canonical, &["33511-h00"]);
    let canonical_before = fs::read(&canonical).unwrap();
    let backup_before = b"existing backup".to_vec();
    fs::write(&backup, &backup_before).unwrap();

    match rebuild_scas_database(&canonical, |stage| {
        let conn = db::open(stage).map_err(|error| RebuildError::Build(error.to_string()))?;
        conn.execute_batch("DROP TABLE test; DROP TABLE test_to_doc;")
            .map_err(|error| RebuildError::Build(error.to_string()))?;
        Ok(())
    })
    .unwrap_err()
    {
        RebuildError::MissingTables { path, missing } => {
            assert_ne!(path, canonical);
            assert_eq!(missing, "test, test_to_doc");
        }
        other => panic!("unexpected error: {other}"),
    }

    assert_eq!(fs::read(&canonical).unwrap(), canonical_before);
    assert_eq!(fs::read(&backup).unwrap(), backup_before);
    assert_eq!(
        directory_entries(dir.path()),
        vec!["scas.db".to_owned(), "scas.db.bak".to_owned()]
    );
    assert_no_sidecars(&canonical);

    // A closure that writes garbage also fails validation cleanly.
    assert!(matches!(
        rebuild_scas_database(&canonical, |stage| {
            fs::write(stage, b"not sqlite").map_err(|error| RebuildError::Build(error.to_string()))
        }),
        Err(RebuildError::Unreadable { .. })
    ));
    assert_eq!(fs::read(&canonical).unwrap(), canonical_before);
    assert_eq!(fs::read(&backup).unwrap(), backup_before);
}

#[test]
fn rebuild_preserves_uncheckpointed_wal_rows_and_normalizes_staging() {
    let dir = tempdir().unwrap();
    let canonical = dir.path().join("scas.db");
    let backup = backup_path(&canonical);

    // Keep the writer open with autocheckpoint disabled so the row lives only
    // in the canonical `-wal` sidecar while the rebuild snapshots it.
    let writer = db::open(&canonical).unwrap();
    writer
        .execute_batch("PRAGMA wal_autocheckpoint = 0;")
        .unwrap();
    ensure_core_schema(&writer).unwrap();
    insert_doc(&writer, "wal-doc");
    assert!(sidecar(&canonical, "-wal").exists());

    let outcome = rebuild_scas_database(&canonical, |stage| {
        let conn = db::open(stage).map_err(|error| RebuildError::Build(error.to_string()))?;
        ensure_core_schema(&conn).map_err(|error| RebuildError::Build(error.to_string()))?;
        conn.execute_batch("PRAGMA wal_autocheckpoint = 0;")
            .map_err(|error| RebuildError::Build(error.to_string()))?;
        insert_doc(&conn, "new-doc");
        Ok(())
    })
    .unwrap();
    drop(writer);

    assert_eq!(outcome.backup_path, Some(backup.clone()));
    assert_eq!(outcome.validation.doc_count, 2);
    assert_eq!(
        doc_ids(&canonical),
        vec!["new-doc".to_owned(), "wal-doc".to_owned()]
    );
    assert_eq!(doc_ids(&backup), vec!["wal-doc".to_owned()]);
    assert_eq!(validate_scas_database(&backup).unwrap().doc_count, 1);
    assert_no_sidecars(&canonical);
    assert_no_sidecars(&backup);
}

#[test]
fn restore_backup_replaces_canonical_and_keeps_backup() {
    let dir = tempdir().unwrap();
    let canonical = dir.path().join("scas.db");
    let backup = backup_path(&canonical);
    create_core_db(&canonical, &["33511-h00"]);
    let outcome = rebuild_scas_database(&canonical, |stage| {
        let conn = db::open(stage).map_err(|error| RebuildError::Build(error.to_string()))?;
        ensure_core_schema(&conn).map_err(|error| RebuildError::Build(error.to_string()))?;
        insert_doc(&conn, "33512-h00");
        Ok(())
    })
    .unwrap();
    assert_eq!(outcome.backup_path, Some(backup.clone()));
    let backup_before = fs::read(&backup).unwrap();

    // Mutate canonical after the rebuild so restore has a visible effect.
    {
        let conn = db::open(&canonical).unwrap();
        insert_doc(&conn, "33513-h00");
    }
    assert_eq!(
        doc_ids(&canonical),
        vec![
            "33511-h00".to_owned(),
            "33512-h00".to_owned(),
            "33513-h00".to_owned()
        ]
    );

    let validation = restore_scas_backup(&canonical).unwrap();
    assert_eq!(validation.path, canonical);
    assert_eq!(validation.doc_count, 1);
    assert_eq!(doc_ids(&canonical), vec!["33511-h00".to_owned()]);
    assert_eq!(fs::read(&backup).unwrap(), backup_before);
    assert_eq!(validate_scas_database(&backup).unwrap().doc_count, 1);
    assert_no_sidecars(&canonical);
    assert_eq!(
        directory_entries(dir.path()),
        vec!["scas.db".to_owned(), "scas.db.bak".to_owned()]
    );
}

#[test]
fn restore_backup_errors_when_backup_missing_or_invalid() {
    let dir = tempdir().unwrap();
    let canonical = dir.path().join("scas.db");
    let backup = backup_path(&canonical);
    create_core_db(&canonical, &["33511-h00"]);
    let canonical_before = fs::read(&canonical).unwrap();

    match restore_scas_backup(&canonical).unwrap_err() {
        RebuildError::MissingBackup { path } => assert_eq!(path, backup),
        other => panic!("unexpected error: {other}"),
    }
    assert_eq!(fs::read(&canonical).unwrap(), canonical_before);
    assert!(!backup.exists());

    fs::write(&backup, b"invalid backup").unwrap();
    let backup_before = fs::read(&backup).unwrap();
    assert!(matches!(
        restore_scas_backup(&canonical),
        Err(RebuildError::Unreadable { .. })
    ));
    assert_eq!(fs::read(&canonical).unwrap(), canonical_before);
    assert_eq!(fs::read(&backup).unwrap(), backup_before);
    assert_eq!(
        directory_entries(dir.path()),
        vec!["scas.db".to_owned(), "scas.db.bak".to_owned()]
    );
}

#[test]
fn update_log_appends_exact_legacy_lines_and_creates_parents() {
    let dir = tempdir().unwrap();
    let log_path = dir.path().join("nested").join("logs").join("update.log");

    let entries = [
        LogEntry::at(
            timestamp("2026-01-02T03:04:05Z"),
            LogLevel::Info,
            "ingested 2 docs",
        ),
        LogEntry::at(
            timestamp("2026-01-02T03:04:06Z"),
            LogLevel::Warn,
            "skipped draft",
        ),
        LogEntry::at(timestamp("2026-01-02T03:04:07Z"), LogLevel::Debug, "detail"),
        LogEntry::at(timestamp("2026-01-02T03:04:08Z"), LogLevel::Error, "failed"),
    ];
    append_update_log(&log_path, &entries).unwrap();
    assert_eq!(
        fs::read_to_string(&log_path).unwrap(),
        concat!(
            "2026-01-02 03:04:05 [INFO ] ingested 2 docs\n",
            "2026-01-02 03:04:06 [WARN ] skipped draft\n",
            "2026-01-02 03:04:07 [DEBUG] detail\n",
            "2026-01-02 03:04:08 [ERROR] failed\n"
        )
    );

    // Appending to existing parents is idempotent and only appends.
    append_update_log_lines(
        &log_path,
        &["preformatted one".to_owned(), "preformatted two".to_owned()],
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(&log_path).unwrap(),
        concat!(
            "2026-01-02 03:04:05 [INFO ] ingested 2 docs\n",
            "2026-01-02 03:04:06 [WARN ] skipped draft\n",
            "2026-01-02 03:04:07 [DEBUG] detail\n",
            "2026-01-02 03:04:08 [ERROR] failed\n",
            "preformatted one\n",
            "preformatted two\n"
        )
    );

    assert_eq!(
        format_log_line(LogLevel::Warn, "message", timestamp("2026-12-22T10:11:12Z")),
        "2026-12-22 10:11:12 [WARN ] message"
    );
    assert_eq!(
        LogEntry::at(timestamp("2026-12-22T10:11:12Z"), LogLevel::Info, "line").format_line(),
        "2026-12-22 10:11:12 [INFO ] line"
    );
}
