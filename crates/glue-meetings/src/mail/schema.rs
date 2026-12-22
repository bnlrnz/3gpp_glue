//! Central shared mail store schema, migrations and connection helpers (S7-14).
//!
//! The central mail store is a standalone SQLite database at
//! `<mail_store_dir>/mail.sqlite` owned by the supervisor mail service. It is
//! deliberately separate from the session `mirko.sqlite` databases and from
//! the supervisor `registry.sqlite`: there are no cross-database joins, and
//! deleting a session never touches this database.
//!
//! Embedded migrations are applied through [`glue_core::db::run_migrations`],
//! which maintains its own `schema_migrations(version, name, applied_at)`
//! table. [`MAIL_MIGRATIONS`] currently contains version 1 (`mail_store_schema`)
//! creating:
//!
//! * `mail_sources` — operator-managed named sources (schema ready for the
//!   S7-15 source CRUD/migration layer).
//! * `mail_source_files` — durable per-source/file reader cursor and status
//!   state keyed by `(source_name, file_key)` (S7-16/S7-17 state helpers).
//! * `mail_messages` — one row per distinct raw MIME SHA-256; metadata,
//!   threading and parse status only, never raw MIME or body bytes.
//! * `mail_message_tags` — every detected subject tag in ordinal order with
//!   `is_first` marking ordinal 0 (legacy first-tag compatibility).
//! * `mail_occurrences` — where a stored message was seen (source/file/message
//!   key). The same raw message can occur in several sources/files/offsets
//!   without duplicating the message row.
//!
//! # Dedup and foreign-key semantics
//!
//! `mail_messages.raw_sha256` is `UNIQUE`: content-addressed dedup is per raw
//! MIME bytes. `mail_message_tags` and `mail_occurrences` reference
//! `mail_messages(raw_sha256)` with `ON DELETE CASCADE`, so an explicit future
//! retention prune that deletes a message also removes its tags and
//! occurrences. Deleting occurrences alone never deletes the message.
//!
//! Occurrences are unique on
//! `(source_name, file_key, COALESCE(message_key, ''), raw_sha256)`, so
//! re-ingesting the same physical occurrence is idempotent while the same raw
//! message at another source/file/message key adds a new occurrence row.
//! `source_name` and `file_key` are logical references rather than foreign
//! keys to `mail_sources`: source config lifecycle cleanup is owned by the
//! source layer, and removing a source configuration does not implicitly
//! delete archived central mail or cursor audit rows.
//!
//! # Connections
//!
//! Writable and read-only connections go through [`glue_core::db`], which
//! enables WAL (file databases), `PRAGMA foreign_keys = ON` and the 5 second
//! busy timeout. Read-only connections reject writes at the SQLite layer and
//! verify that the schema is current and complete before use.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use glue_core::db::{self, DbError, Migration, MigrationError};
use rusqlite::{Connection, OptionalExtension};
use thiserror::Error;

/// Default central mail database filename inside `mail_store_dir`.
pub const MAIL_DB_FILENAME: &str = "mail.sqlite";

/// Directory name under `mail_store_dir` holding content-addressed blobs.
pub const MAIL_BLOBS_DIRNAME: &str = "blobs";

/// Latest embedded central mail schema migration version.
pub const MAIL_SCHEMA_VERSION: i64 = 1;

/// Migration name recorded for [`MAIL_SCHEMA_VERSION`].
pub const MAIL_SCHEMA_MIGRATION_NAME: &str = "mail_store_schema";

/// SQL schema for central mail migration version 1.
pub const MAIL_SCHEMA_SQL: &str = "\
CREATE TABLE IF NOT EXISTS mail_sources (
    name            TEXT PRIMARY KEY,
    kind            TEXT NOT NULL,
    path            TEXT NOT NULL,
    enabled         INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL,
    last_scan_at    TEXT,
    last_success_at TEXT,
    last_error      TEXT,
    config_revision INTEGER NOT NULL DEFAULT 1 CHECK (config_revision >= 1)
);

CREATE INDEX IF NOT EXISTS idx_mail_sources_enabled
    ON mail_sources(enabled);

CREATE TABLE IF NOT EXISTS mail_source_files (
    source_name          TEXT NOT NULL,
    file_key             TEXT NOT NULL,
    inode                INTEGER,
    size_bytes           INTEGER,
    mtime_ns             INTEGER,
    prefix_sha256        TEXT,
    last_complete_offset INTEGER NOT NULL DEFAULT 0 CHECK (last_complete_offset >= 0),
    status               TEXT NOT NULL,
    error                TEXT,
    updated_at           TEXT NOT NULL,
    PRIMARY KEY (source_name, file_key)
);

CREATE INDEX IF NOT EXISTS idx_mail_source_files_status
    ON mail_source_files(source_name, status);

CREATE TABLE IF NOT EXISTS mail_messages (
    seq                INTEGER PRIMARY KEY AUTOINCREMENT,
    raw_sha256         TEXT NOT NULL UNIQUE,
    body_sha256        TEXT,
    message_id         TEXT,
    subject            TEXT,
    normalized_subject TEXT,
    from_addr          TEXT,
    to_addrs           TEXT,
    cc_addrs           TEXT,
    date_utc           TEXT,
    references_json    TEXT,
    in_reply_to        TEXT,
    parse_status       TEXT NOT NULL,
    size_bytes         INTEGER NOT NULL CHECK (size_bytes >= 0),
    ingested_at        TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_mail_messages_raw_sha256
    ON mail_messages(raw_sha256);
CREATE INDEX IF NOT EXISTS idx_mail_messages_message_id
    ON mail_messages(message_id);
CREATE INDEX IF NOT EXISTS idx_mail_messages_normalized_subject
    ON mail_messages(normalized_subject);
CREATE INDEX IF NOT EXISTS idx_mail_messages_ingested_at
    ON mail_messages(ingested_at);

CREATE TABLE IF NOT EXISTS mail_message_tags (
    raw_sha256 TEXT NOT NULL,
    tag_raw    TEXT NOT NULL,
    tag_norm   TEXT NOT NULL,
    ordinal    INTEGER NOT NULL CHECK (ordinal >= 0),
    is_first   INTEGER NOT NULL CHECK (is_first IN (0, 1)),
    PRIMARY KEY (raw_sha256, ordinal),
    FOREIGN KEY (raw_sha256) REFERENCES mail_messages(raw_sha256) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_mail_message_tags_tag_norm
    ON mail_message_tags(tag_norm, ordinal);
CREATE INDEX IF NOT EXISTS idx_mail_message_tags_is_first
    ON mail_message_tags(is_first);
CREATE INDEX IF NOT EXISTS idx_mail_message_tags_raw_sha256
    ON mail_message_tags(raw_sha256);
CREATE UNIQUE INDEX IF NOT EXISTS idx_mail_message_tags_one_first
    ON mail_message_tags(raw_sha256) WHERE is_first = 1;

CREATE TABLE IF NOT EXISTS mail_occurrences (
    seq           INTEGER PRIMARY KEY AUTOINCREMENT,
    raw_sha256    TEXT NOT NULL,
    source_name   TEXT NOT NULL,
    file_key      TEXT NOT NULL,
    message_key   TEXT,
    discovered_at TEXT NOT NULL,
    FOREIGN KEY (raw_sha256) REFERENCES mail_messages(raw_sha256) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_mail_occurrences_source_seq
    ON mail_occurrences(source_name, seq);
CREATE INDEX IF NOT EXISTS idx_mail_occurrences_raw_sha256
    ON mail_occurrences(raw_sha256);
CREATE INDEX IF NOT EXISTS idx_mail_occurrences_source_file
    ON mail_occurrences(source_name, file_key);
CREATE UNIQUE INDEX IF NOT EXISTS idx_mail_occurrences_identity
    ON mail_occurrences(source_name, file_key, COALESCE(message_key, ''), raw_sha256);
";

/// Embedded central mail migrations in ascending version order.
pub const MAIL_MIGRATIONS: &[Migration] = &[Migration {
    version: MAIL_SCHEMA_VERSION,
    name: MAIL_SCHEMA_MIGRATION_NAME,
    sql: MAIL_SCHEMA_SQL,
}];

/// Returns the embedded central mail migrations.
pub fn mail_migrations() -> &'static [Migration] {
    MAIL_MIGRATIONS
}

/// Tables expected after all embedded migrations have been applied.
pub const REQUIRED_TABLES: &[&str] = &[
    "schema_migrations",
    "mail_sources",
    "mail_source_files",
    "mail_messages",
    "mail_message_tags",
    "mail_occurrences",
];

/// Explicit indexes expected after all embedded migrations have been applied.
pub const REQUIRED_INDEXES: &[&str] = &[
    "idx_mail_sources_enabled",
    "idx_mail_source_files_status",
    "idx_mail_messages_raw_sha256",
    "idx_mail_messages_message_id",
    "idx_mail_messages_normalized_subject",
    "idx_mail_messages_ingested_at",
    "idx_mail_message_tags_tag_norm",
    "idx_mail_message_tags_is_first",
    "idx_mail_message_tags_raw_sha256",
    "idx_mail_message_tags_one_first",
    "idx_mail_occurrences_source_seq",
    "idx_mail_occurrences_raw_sha256",
    "idx_mail_occurrences_source_file",
    "idx_mail_occurrences_identity",
];

const REQUIRED_COLUMNS: &[(&str, &[&str])] = &[
    ("schema_migrations", &["version", "name", "applied_at"]),
    (
        "mail_sources",
        &[
            "name",
            "kind",
            "path",
            "enabled",
            "created_at",
            "updated_at",
            "last_scan_at",
            "last_success_at",
            "last_error",
            "config_revision",
        ],
    ),
    (
        "mail_source_files",
        &[
            "source_name",
            "file_key",
            "inode",
            "size_bytes",
            "mtime_ns",
            "prefix_sha256",
            "last_complete_offset",
            "status",
            "error",
            "updated_at",
        ],
    ),
    (
        "mail_messages",
        &[
            "seq",
            "raw_sha256",
            "body_sha256",
            "message_id",
            "subject",
            "normalized_subject",
            "from_addr",
            "to_addrs",
            "cc_addrs",
            "date_utc",
            "references_json",
            "in_reply_to",
            "parse_status",
            "size_bytes",
            "ingested_at",
        ],
    ),
    (
        "mail_message_tags",
        &["raw_sha256", "tag_raw", "tag_norm", "ordinal", "is_first"],
    ),
    (
        "mail_occurrences",
        &[
            "seq",
            "raw_sha256",
            "source_name",
            "file_key",
            "message_key",
            "discovered_at",
        ],
    ),
];

/// Typed errors from central mail schema migration and validation.
#[derive(Debug, Error)]
pub enum SchemaError {
    #[error(transparent)]
    Db(#[from] DbError),

    #[error(transparent)]
    Migration(#[from] MigrationError),

    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("mail database not found: {path}")]
    MissingDatabase { path: PathBuf },

    #[error("mail database path is not a regular file: {path}")]
    NotRegularFile { path: PathBuf },

    #[error("failed to inspect {path}: {source}")]
    Inspect {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("failed to create directory {path}: {source}")]
    CreateDir {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("mail database schema is missing migration version {version} ({name})")]
    MissingMigration { version: i64, name: &'static str },

    #[error(
        "mail database schema migration {version} is recorded as {recorded:?}, expected {expected:?}"
    )]
    MigrationNameMismatch {
        version: i64,
        recorded: String,
        expected: &'static str,
    },

    #[error("mail database schema is missing {kind} {name}")]
    MissingObject { kind: &'static str, name: String },

    #[error("mail database table {table} is missing column {column}")]
    MissingColumn {
        table: &'static str,
        column: &'static str,
    },
}

/// Returns `<store_dir>/mail.sqlite`.
pub fn mail_db_path(store_dir: impl AsRef<Path>) -> PathBuf {
    store_dir.as_ref().join(MAIL_DB_FILENAME)
}

/// Returns `<store_dir>/blobs`.
pub fn mail_blobs_dir(store_dir: impl AsRef<Path>) -> PathBuf {
    store_dir.as_ref().join(MAIL_BLOBS_DIRNAME)
}

/// Applies all pending central mail migrations to `conn`.
pub fn apply_migrations(conn: &mut Connection) -> Result<(), SchemaError> {
    Ok(db::run_migrations(conn, MAIL_MIGRATIONS)?)
}

/// Opens a writable connection, applies migrations and validates the schema.
///
/// Creates missing parent directories. WAL, foreign keys and the busy timeout
/// are configured by [`glue_core::db::open`]. Safe and idempotent on new and
/// already-migrated databases.
pub fn open_writable(path: impl AsRef<Path>) -> Result<Connection, SchemaError> {
    let path = path.as_ref();
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|source| SchemaError::CreateDir {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    ensure_regular_or_missing(path)?;
    let mut conn = db::open(path)?;
    apply_migrations(&mut conn)?;
    validate_schema(&conn)?;
    Ok(conn)
}

/// Opens a configured writable connection without running migrations.
///
/// Callers must already have opened/migrated the store (normally via
/// [`open_writable`] or `CentralMailStore::open`). Parent directories are
/// created if missing; WAL, foreign keys and the busy timeout are configured.
pub fn connect_writable(path: impl AsRef<Path>) -> Result<Connection, SchemaError> {
    let path = path.as_ref();
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|source| SchemaError::CreateDir {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    ensure_regular_or_missing(path)?;
    Ok(db::open(path)?)
}

/// Opens a read-only connection and validates that the schema is current.
///
/// Missing paths return [`SchemaError::MissingDatabase`]; directories and
/// symlinks to non-files return [`SchemaError::NotRegularFile`]. Writes are
/// rejected by SQLite.
pub fn connect_read_only(path: impl AsRef<Path>) -> Result<Connection, SchemaError> {
    let path = path.as_ref();
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(source) if source.kind() == io::ErrorKind::NotFound => {
            return Err(SchemaError::MissingDatabase {
                path: path.to_path_buf(),
            });
        }
        Err(source) => {
            return Err(SchemaError::Inspect {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(SchemaError::NotRegularFile {
            path: path.to_path_buf(),
        });
    }
    let conn = db::open_read_only(path)?;
    validate_schema(&conn)?;
    Ok(conn)
}

/// Alias for [`connect_read_only`].
pub fn open_read_only(path: impl AsRef<Path>) -> Result<Connection, SchemaError> {
    connect_read_only(path)
}

/// Validates that all required migration rows, tables, columns and indexes
/// exist in `conn` without modifying the database.
pub fn validate_schema(conn: &Connection) -> Result<(), SchemaError> {
    let existing_tables = object_names(conn, "table")?;
    for table in REQUIRED_TABLES {
        if !existing_tables.contains(*table) {
            return Err(SchemaError::MissingObject {
                kind: "table",
                name: (*table).to_owned(),
            });
        }
    }

    let existing_indexes = object_names(conn, "index")?;
    for index in REQUIRED_INDEXES {
        if !existing_indexes.contains(*index) {
            return Err(SchemaError::MissingObject {
                kind: "index",
                name: (*index).to_owned(),
            });
        }
    }

    let recorded: Option<String> = conn
        .query_row(
            "SELECT name FROM schema_migrations WHERE version = ?1",
            [MAIL_SCHEMA_VERSION],
            |row| row.get(0),
        )
        .optional()?;
    match recorded {
        None => {
            return Err(SchemaError::MissingMigration {
                version: MAIL_SCHEMA_VERSION,
                name: MAIL_SCHEMA_MIGRATION_NAME,
            });
        }
        Some(name) if name != MAIL_SCHEMA_MIGRATION_NAME => {
            return Err(SchemaError::MigrationNameMismatch {
                version: MAIL_SCHEMA_VERSION,
                recorded: name,
                expected: MAIL_SCHEMA_MIGRATION_NAME,
            });
        }
        Some(_) => {}
    }

    for (table, required_columns) in REQUIRED_COLUMNS {
        let mut statement = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let columns: HashSet<String> = statement
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<Result<HashSet<_>, _>>()?;
        for column in *required_columns {
            if !columns.contains(*column) {
                return Err(SchemaError::MissingColumn { table, column });
            }
        }
    }

    Ok(())
}

fn object_names(conn: &Connection, kind: &str) -> Result<HashSet<String>, SchemaError> {
    let mut statement = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = ?1 AND name NOT LIKE 'sqlite_%'")?;
    let names = statement
        .query_map([kind], |row| row.get::<_, String>(0))?
        .collect::<Result<HashSet<_>, _>>()?;
    Ok(names)
}

fn ensure_regular_or_missing(path: &Path) -> Result<(), SchemaError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            Err(SchemaError::NotRegularFile {
                path: path.to_path_buf(),
            })
        }
        Ok(_) => Ok(()),
        Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(SchemaError::Inspect {
            path: path.to_path_buf(),
            source,
        }),
    }
}
