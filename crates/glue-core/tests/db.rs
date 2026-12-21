use std::time::Duration;

use chrono::DateTime;
use glue_core::db::{
    open, open_in_memory, open_read_only, open_with, run_migrations, ConnectionOptions, DbError,
    Migration, MigrationError, DEFAULT_BUSY_TIMEOUT,
};
use rusqlite::Connection;
use tempfile::tempdir;

fn pragma_i64(conn: &Connection, pragma: &str) -> i64 {
    conn.query_row(&format!("PRAGMA {pragma}"), [], |row| row.get(0))
        .expect("read pragma")
}

fn pragma_string(conn: &Connection, pragma: &str) -> String {
    conn.query_row(&format!("PRAGMA {pragma}"), [], |row| row.get(0))
        .expect("read pragma")
}

#[test]
fn file_database_enables_wal_foreign_keys_and_busy_timeout() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("test.db");
    let options = ConnectionOptions {
        busy_timeout: Duration::from_millis(1234),
        wal: true,
    };
    let conn = open_with(&path, options).expect("open database");

    assert_eq!(
        pragma_string(&conn, "journal_mode").to_ascii_lowercase(),
        "wal"
    );
    assert_eq!(pragma_i64(&conn, "foreign_keys"), 1);
    assert_eq!(pragma_i64(&conn, "busy_timeout"), 1234);

    // Foreign keys are actually enforced, not just reported.
    conn.execute_batch(
        "CREATE TABLE parent (id INTEGER PRIMARY KEY);
         CREATE TABLE child (id INTEGER PRIMARY KEY, parent_id INTEGER NOT NULL REFERENCES parent(id));",
    )
    .expect("create schema");
    assert!(conn
        .execute("INSERT INTO child (id, parent_id) VALUES (1, 99)", [])
        .is_err());
}

#[test]
fn default_open_uses_default_busy_timeout() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("default.db");
    let conn = open(&path).expect("open database");
    assert_eq!(
        pragma_i64(&conn, "busy_timeout"),
        i64::try_from(DEFAULT_BUSY_TIMEOUT.as_millis()).expect("timeout fits")
    );
    assert_eq!(
        pragma_string(&conn, "journal_mode").to_ascii_lowercase(),
        "wal"
    );
}

#[test]
fn in_memory_database_opens_without_wal() {
    let conn = open_in_memory().expect("open in-memory database");
    assert_eq!(
        pragma_string(&conn, "journal_mode").to_ascii_lowercase(),
        "memory"
    );
    assert_eq!(pragma_i64(&conn, "foreign_keys"), 1);
}

#[test]
fn read_only_open_rejects_writes() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("readonly.db");
    {
        let conn = open(&path).expect("open database");
        conn.execute_batch(
            "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
             INSERT INTO items (id, name) VALUES (1, 'alpha');",
        )
        .expect("seed database");
    }

    let conn = open_read_only(&path).expect("open read-only database");
    let name: String = conn
        .query_row("SELECT name FROM items WHERE id = 1", [], |row| row.get(0))
        .expect("read item");
    assert_eq!(name, "alpha");

    let error = conn
        .execute("INSERT INTO items (id, name) VALUES (2, 'beta')", [])
        .expect_err("write must fail");
    assert!(
        matches!(error, rusqlite::Error::SqliteFailure(_, _)),
        "unexpected error: {error:?}"
    );
    assert!(open_read_only(dir.path().join("missing.db")).is_err());
}

#[test]
fn migrations_apply_in_order_and_rerun_is_noop() {
    let mut conn = open_in_memory().expect("open database");
    let migrations = [
        Migration {
            version: 1,
            name: "create_items",
            sql: "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL);",
        },
        Migration {
            version: 2,
            name: "add_description",
            sql: "ALTER TABLE items ADD COLUMN description TEXT;",
        },
    ];

    run_migrations(&mut conn, &migrations).expect("apply migrations");

    let columns: Vec<String> = {
        let mut statement = conn.prepare("PRAGMA table_info(items)").expect("prepare");
        let rows = statement
            .query_map([], |row| row.get::<_, String>(1))
            .expect("query columns");
        rows.map(|row| row.expect("column row")).collect()
    };
    assert_eq!(columns, vec!["id", "name", "description"]);

    let recorded: Vec<(i64, String, String)> = {
        let mut statement = conn
            .prepare("SELECT version, name, applied_at FROM schema_migrations ORDER BY version")
            .expect("prepare");
        let rows = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .expect("query migrations");
        rows.map(|row| row.expect("migration row")).collect()
    };
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].0, 1);
    assert_eq!(recorded[0].1, "create_items");
    assert_eq!(recorded[1].0, 2);
    assert_eq!(recorded[1].1, "add_description");
    for (_, _, applied_at) in &recorded {
        let parsed = DateTime::parse_from_rfc3339(applied_at).expect("RFC3339 timestamp");
        assert_eq!(parsed.offset().local_minus_utc(), 0);
        assert!(applied_at.ends_with('Z'));
    }

    // Rerunning is a no-op and does not rewrite applied_at.
    run_migrations(&mut conn, &migrations).expect("rerun migrations");
    let recorded_after: Vec<(i64, String, String)> = {
        let mut statement = conn
            .prepare("SELECT version, name, applied_at FROM schema_migrations ORDER BY version")
            .expect("prepare");
        let rows = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .expect("query migrations");
        rows.map(|row| row.expect("migration row")).collect()
    };
    assert_eq!(recorded, recorded_after);
}

#[test]
fn migrations_allow_version_gaps() {
    let mut conn = open_in_memory().expect("open database");
    let migrations = [
        Migration {
            version: 1,
            name: "one",
            sql: "CREATE TABLE one (id INTEGER PRIMARY KEY);",
        },
        Migration {
            version: 3,
            name: "three",
            sql: "CREATE TABLE three (id INTEGER PRIMARY KEY);",
        },
    ];
    run_migrations(&mut conn, &migrations).expect("apply migrations");

    let versions: Vec<i64> = {
        let mut statement = conn
            .prepare("SELECT version FROM schema_migrations ORDER BY version")
            .expect("prepare");
        let rows = statement.query_map([], |row| row.get(0)).expect("query");
        rows.map(|row| row.expect("row")).collect()
    };
    assert_eq!(versions, vec![1, 3]);
}

#[test]
fn duplicate_and_out_of_order_migrations_are_rejected() {
    let mut conn = open_in_memory().expect("open database");

    let duplicate = [
        Migration {
            version: 1,
            name: "first",
            sql: "CREATE TABLE first (id INTEGER PRIMARY KEY);",
        },
        Migration {
            version: 1,
            name: "second",
            sql: "CREATE TABLE second (id INTEGER PRIMARY KEY);",
        },
    ];
    let error = run_migrations(&mut conn, &duplicate).expect_err("duplicate rejected");
    assert!(matches!(
        error,
        MigrationError::DuplicateVersion {
            version: 1,
            previous: 1,
            ..
        }
    ));

    let out_of_order = [
        Migration {
            version: 2,
            name: "two",
            sql: "CREATE TABLE two (id INTEGER PRIMARY KEY);",
        },
        Migration {
            version: 1,
            name: "one",
            sql: "CREATE TABLE one (id INTEGER PRIMARY KEY);",
        },
    ];
    let error = run_migrations(&mut conn, &out_of_order).expect_err("order rejected");
    assert!(matches!(
        error,
        MigrationError::OutOfOrder {
            previous: 2,
            version: 1
        }
    ));

    // Validation happens before any database change.
    let migration_table_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations'",
            [],
            |row| row.get(0),
        )
        .expect("query sqlite_master");
    assert_eq!(migration_table_count, 0);
}

#[test]
fn failed_migration_rolls_back_only_its_own_changes() {
    let mut conn = open_in_memory().expect("open database");
    let migrations = [
        Migration {
            version: 1,
            name: "create_items",
            sql: "CREATE TABLE items (id INTEGER PRIMARY KEY);",
        },
        Migration {
            version: 2,
            name: "broken",
            sql: "CREATE TABLE rolled_back (id INTEGER PRIMARY KEY);
                  INSERT INTO missing_table (id) VALUES (1);",
        },
    ];

    let error = run_migrations(&mut conn, &migrations).expect_err("migration fails");
    assert!(matches!(
        error,
        MigrationError::Apply {
            version: 2,
            name: "broken",
            ..
        }
    ));

    let rolled_back_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'rolled_back'",
            [],
            |row| row.get(0),
        )
        .expect("query sqlite_master");
    assert_eq!(rolled_back_count, 0);

    let items_exist: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'items'",
            [],
            |row| row.get(0),
        )
        .expect("query sqlite_master");
    assert_eq!(items_exist, 1);

    let versions: Vec<i64> = {
        let mut statement = conn
            .prepare("SELECT version FROM schema_migrations ORDER BY version")
            .expect("prepare");
        let rows = statement.query_map([], |row| row.get(0)).expect("query");
        rows.map(|row| row.expect("row")).collect()
    };
    assert_eq!(versions, vec![1]);
}

#[test]
fn applied_migration_name_mismatch_is_rejected() {
    let mut conn = open_in_memory().expect("open database");
    let initial = [Migration {
        version: 1,
        name: "original",
        sql: "CREATE TABLE original (id INTEGER PRIMARY KEY);",
    }];
    run_migrations(&mut conn, &initial).expect("apply migration");

    let changed = [Migration {
        version: 1,
        name: "renamed",
        sql: "CREATE TABLE original (id INTEGER PRIMARY KEY);",
    }];
    let error = run_migrations(&mut conn, &changed).expect_err("mismatch rejected");
    assert!(matches!(
        error,
        MigrationError::NameMismatch { version: 1, .. }
    ));
}

#[test]
fn open_error_is_typed() {
    let dir = tempdir().expect("tempdir");
    // A directory path cannot be opened as a SQLite database.
    let error = open(dir.path()).expect_err("directory open fails");
    assert!(matches!(error, DbError::Open { .. }));
}
