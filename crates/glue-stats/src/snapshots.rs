//! Immutable raw snapshot and fetch-log storage helpers for Stats (P4-02).
//!
//! Raw portal responses are stored verbatim in `snapshot(kind, key,
//! fetched_at, sha256, body)`. The table is append-only: this module exposes
//! no update or delete helper, and duplicates with the same `(kind, key,
//! sha256)` are ignored by `INSERT OR IGNORE`, preserving the original row and
//! its id. Bodies are validated as UTF-8 and stored in the legacy `TEXT`
//! column.
//!
//! `fetch_log` records every fetch attempt (status, timestamp, optional note)
//! independently of whether a new snapshot was written. Connection-level
//! helpers take `&Connection` so callers can compose them in their own
//! transactions; [`SnapshotStore`] provides short-lived connection convenience
//! methods over a database path.

use std::fs;
use std::path::{Path, PathBuf};

use glue_core::db::{self, DbError, MigrationError};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::schema::ensure_stats_schema;

/// Compute the lowercase hexadecimal SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Size in bytes of a stored snapshot body (`TEXT` is stored as UTF-8 bytes).
pub fn snapshot_size_bytes(body: &str) -> usize {
    body.len()
}

/// Typed errors from snapshot/fetch-log storage.
#[derive(Debug, Error)]
pub enum SnapshotError {
    #[error(transparent)]
    Db(#[from] DbError),

    #[error(transparent)]
    Migration(#[from] MigrationError),

    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("snapshot body is not valid UTF-8: {0}")]
    InvalidUtf8(#[from] std::str::Utf8Error),

    #[error("invalid Stats snapshot store path: {path}")]
    InvalidPath { path: PathBuf },

    #[error("failed to create directory {path}: {source}")]
    CreateDir {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("snapshot ({kind}, {key}, {sha256}) disappeared after duplicate insert")]
    MissingSnapshot {
        kind: String,
        key: String,
        sha256: String,
    },
}

/// One immutable snapshot row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotRecord {
    pub id: i64,
    pub kind: String,
    pub key: String,
    pub fetched_at: String,
    pub sha256: String,
    pub body: String,
    /// True when [`store_snapshot`] found an existing identical row instead of
    /// inserting a new one. Always false for read queries.
    #[serde(default)]
    pub deduplicated: bool,
}

/// One fetch-log row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchLogRecord {
    pub id: i64,
    pub kind: String,
    pub key: String,
    pub status: String,
    pub fetched_at: String,
    pub note: Option<String>,
}

/// Stores a raw snapshot, deduplicating on `(kind, key, sha256)`.
///
/// `body` may be `&str`, `&[u8]` or another `AsRef<[u8]>`; it must be valid
/// UTF-8 because the legacy schema stores it as `TEXT`. Returns the existing
/// row with `deduplicated = true` when an identical snapshot is already
/// present, otherwise the newly inserted row with `deduplicated = false`.
pub fn store_snapshot(
    conn: &Connection,
    kind: &str,
    key: &str,
    fetched_at: &str,
    body: impl AsRef<[u8]>,
) -> Result<SnapshotRecord, SnapshotError> {
    let bytes = body.as_ref();
    let body_text = std::str::from_utf8(bytes)?;
    let sha256 = sha256_hex(bytes);

    let inserted_id: Option<i64> = conn
        .query_row(
            "INSERT OR IGNORE INTO snapshot (kind, key, fetched_at, sha256, body)
             VALUES (?1, ?2, ?3, ?4, ?5)
             RETURNING id",
            params![kind, key, fetched_at, sha256, body_text],
            |row| row.get(0),
        )
        .optional()?;

    match inserted_id {
        Some(id) => Ok(SnapshotRecord {
            id,
            kind: kind.to_owned(),
            key: key.to_owned(),
            fetched_at: fetched_at.to_owned(),
            sha256,
            body: body_text.to_owned(),
            deduplicated: false,
        }),
        None => {
            let existing = snapshot_by_sha(conn, kind, key, &sha256)?.ok_or_else(|| {
                SnapshotError::MissingSnapshot {
                    kind: kind.to_owned(),
                    key: key.to_owned(),
                    sha256: sha256.clone(),
                }
            })?;
            Ok(SnapshotRecord {
                deduplicated: true,
                ..existing
            })
        }
    }
}

/// Latest snapshot for `(kind, key)`, ordered deterministically by
/// `fetched_at DESC, id DESC`.
pub fn get_latest_snapshot(
    conn: &Connection,
    kind: &str,
    key: &str,
) -> Result<Option<SnapshotRecord>, SnapshotError> {
    Ok(conn
        .query_row(
            "SELECT id, kind, key, fetched_at, sha256, body
             FROM snapshot
             WHERE kind = ?1 AND key = ?2
             ORDER BY fetched_at DESC, id DESC
             LIMIT 1",
            params![kind, key],
            snapshot_from_row,
        )
        .optional()?)
}

/// Distinct keys with at least one snapshot of `kind`, sorted by key.
pub fn list_snapshot_keys(conn: &Connection, kind: &str) -> Result<Vec<String>, SnapshotError> {
    let mut statement =
        conn.prepare("SELECT DISTINCT key FROM snapshot WHERE kind = ?1 ORDER BY key ASC")?;
    let rows = statement.query_map(params![kind], |row| row.get::<_, String>(0))?;
    let mut keys = Vec::new();
    for row in rows {
        keys.push(row?);
    }
    Ok(keys)
}

/// Distinct snapshot kinds, sorted by kind.
pub fn list_snapshot_kinds(conn: &Connection) -> Result<Vec<String>, SnapshotError> {
    let mut statement = conn.prepare("SELECT DISTINCT kind FROM snapshot ORDER BY kind ASC")?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    let mut kinds = Vec::new();
    for row in rows {
        kinds.push(row?);
    }
    Ok(kinds)
}

/// Snapshot matching the unique `(kind, key, sha256)` triple.
pub fn snapshot_by_sha(
    conn: &Connection,
    kind: &str,
    key: &str,
    sha256: &str,
) -> Result<Option<SnapshotRecord>, SnapshotError> {
    Ok(conn
        .query_row(
            "SELECT id, kind, key, fetched_at, sha256, body
             FROM snapshot
             WHERE kind = ?1 AND key = ?2 AND sha256 = ?3",
            params![kind, key, sha256],
            snapshot_from_row,
        )
        .optional()?)
}

/// All snapshots whose body has `sha256`, ordered by id.
pub fn snapshots_with_sha(
    conn: &Connection,
    sha256: &str,
) -> Result<Vec<SnapshotRecord>, SnapshotError> {
    let mut statement = conn.prepare(
        "SELECT id, kind, key, fetched_at, sha256, body
         FROM snapshot
         WHERE sha256 = ?1
         ORDER BY id ASC",
    )?;
    let rows = statement.query_map(params![sha256], snapshot_from_row)?;
    let mut snapshots = Vec::new();
    for row in rows {
        snapshots.push(row?);
    }
    Ok(snapshots)
}

/// Appends a fetch-log row and returns its id.
pub fn record_fetch_log(
    conn: &Connection,
    kind: &str,
    key: &str,
    status: &str,
    fetched_at: &str,
    note: Option<&str>,
) -> Result<i64, SnapshotError> {
    conn.execute(
        "INSERT INTO fetch_log (kind, key, status, fetched_at, note)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![kind, key, status, fetched_at, note],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Latest fetch-log entry for `(kind, key)`, ordered by
/// `fetched_at DESC, id DESC`.
pub fn latest_fetch_log(
    conn: &Connection,
    kind: &str,
    key: &str,
) -> Result<Option<FetchLogRecord>, SnapshotError> {
    Ok(conn
        .query_row(
            "SELECT id, kind, key, status, fetched_at, note
             FROM fetch_log
             WHERE kind = ?1 AND key = ?2
             ORDER BY fetched_at DESC, id DESC
             LIMIT 1",
            params![kind, key],
            fetch_log_from_row,
        )
        .optional()?)
}

/// Fetch-log history for `(kind, key)`, newest first by
/// `fetched_at DESC, id DESC`.
pub fn fetch_log_for_key(
    conn: &Connection,
    kind: &str,
    key: &str,
) -> Result<Vec<FetchLogRecord>, SnapshotError> {
    let mut statement = conn.prepare(
        "SELECT id, kind, key, status, fetched_at, note
         FROM fetch_log
         WHERE kind = ?1 AND key = ?2
         ORDER BY fetched_at DESC, id DESC",
    )?;
    let rows = statement.query_map(params![kind, key], fetch_log_from_row)?;
    let mut entries = Vec::new();
    for row in rows {
        entries.push(row?);
    }
    Ok(entries)
}

/// Recent fetch-log entries across all keys, newest first by
/// `fetched_at DESC, id DESC`, limited to `limit` rows.
pub fn list_fetch_log(
    conn: &Connection,
    limit: usize,
) -> Result<Vec<FetchLogRecord>, SnapshotError> {
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut statement = conn.prepare(
        "SELECT id, kind, key, status, fetched_at, note
         FROM fetch_log
         ORDER BY fetched_at DESC, id DESC
         LIMIT ?1",
    )?;
    let rows = statement.query_map(params![limit], fetch_log_from_row)?;
    let mut entries = Vec::new();
    for row in rows {
        entries.push(row?);
    }
    Ok(entries)
}

/// Total number of fetch-log rows.
pub fn count_fetch_log(conn: &Connection) -> Result<u64, SnapshotError> {
    let count: i64 = conn.query_row("SELECT COUNT(*) FROM fetch_log", [], |row| row.get(0))?;
    Ok(u64::try_from(count).unwrap_or(0))
}

/// Number of fetch-log rows for `(kind, key)`.
pub fn count_fetch_log_for_key(
    conn: &Connection,
    kind: &str,
    key: &str,
) -> Result<u64, SnapshotError> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM fetch_log WHERE kind = ?1 AND key = ?2",
        params![kind, key],
        |row| row.get(0),
    )?;
    Ok(u64::try_from(count).unwrap_or(0))
}

fn snapshot_from_row(row: &Row<'_>) -> rusqlite::Result<SnapshotRecord> {
    Ok(SnapshotRecord {
        id: row.get(0)?,
        kind: row.get(1)?,
        key: row.get(2)?,
        fetched_at: row.get(3)?,
        sha256: row.get(4)?,
        body: row.get(5)?,
        deduplicated: false,
    })
}

fn fetch_log_from_row(row: &Row<'_>) -> rusqlite::Result<FetchLogRecord> {
    Ok(FetchLogRecord {
        id: row.get(0)?,
        kind: row.get(1)?,
        key: row.get(2)?,
        status: row.get(3)?,
        fetched_at: row.get(4)?,
        note: row.get(5)?,
    })
}

/// Path-based convenience store for snapshots and the fetch log.
///
/// Every method opens a short-lived connection; writes use the canonical
/// schema with WAL, foreign keys and busy timeout from
/// [`glue_core::db::open`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotStore {
    path: PathBuf,
}

impl SnapshotStore {
    /// Create a handle without touching the filesystem.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Path to the Stats database.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Open or create the database and apply the canonical schema.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, SnapshotError> {
        let store = Self::new(path);
        if store.path.as_os_str().is_empty()
            || store.path == Path::new(":memory:")
            || store.path.file_name().is_none()
        {
            return Err(SnapshotError::InvalidPath { path: store.path });
        }
        let parent = store
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|source| SnapshotError::CreateDir {
            path: parent.to_path_buf(),
            source,
        })?;
        let mut conn = db::open(&store.path)?;
        ensure_stats_schema(&mut conn)?;
        Ok(store)
    }

    /// Open a writable connection with the canonical schema applied.
    pub fn connect_writable(&self) -> Result<Connection, SnapshotError> {
        let mut conn = db::open(&self.path)?;
        ensure_stats_schema(&mut conn)?;
        Ok(conn)
    }

    /// Open a read-only connection.
    pub fn connect_read_only(&self) -> Result<Connection, SnapshotError> {
        Ok(db::open_read_only(&self.path)?)
    }

    /// Store a raw snapshot (see [`store_snapshot`]).
    pub fn store_snapshot(
        &self,
        kind: &str,
        key: &str,
        fetched_at: &str,
        body: impl AsRef<[u8]>,
    ) -> Result<SnapshotRecord, SnapshotError> {
        let conn = self.connect_writable()?;
        store_snapshot(&conn, kind, key, fetched_at, body)
    }

    /// Latest snapshot for `(kind, key)`.
    pub fn get_latest_snapshot(
        &self,
        kind: &str,
        key: &str,
    ) -> Result<Option<SnapshotRecord>, SnapshotError> {
        let conn = self.connect_read_only()?;
        get_latest_snapshot(&conn, kind, key)
    }

    /// Distinct snapshot keys for `kind`.
    pub fn list_snapshot_keys(&self, kind: &str) -> Result<Vec<String>, SnapshotError> {
        let conn = self.connect_read_only()?;
        list_snapshot_keys(&conn, kind)
    }

    /// Append a fetch-log row (see [`record_fetch_log`]).
    pub fn record_fetch_log(
        &self,
        kind: &str,
        key: &str,
        status: &str,
        fetched_at: &str,
        note: Option<&str>,
    ) -> Result<i64, SnapshotError> {
        let conn = self.connect_writable()?;
        record_fetch_log(&conn, kind, key, status, fetched_at, note)
    }

    /// Latest fetch-log entry for `(kind, key)`.
    pub fn latest_fetch_log(
        &self,
        kind: &str,
        key: &str,
    ) -> Result<Option<FetchLogRecord>, SnapshotError> {
        let conn = self.connect_read_only()?;
        latest_fetch_log(&conn, kind, key)
    }

    /// Fetch-log history for `(kind, key)`, newest first.
    pub fn fetch_log_for_key(
        &self,
        kind: &str,
        key: &str,
    ) -> Result<Vec<FetchLogRecord>, SnapshotError> {
        let conn = self.connect_read_only()?;
        fetch_log_for_key(&conn, kind, key)
    }

    /// Total number of fetch-log rows.
    pub fn count_fetch_log(&self) -> Result<u64, SnapshotError> {
        let conn = self.connect_read_only()?;
        count_fetch_log(&conn)
    }

    /// Number of fetch-log rows for `(kind, key)`.
    pub fn count_fetch_log_for_key(&self, kind: &str, key: &str) -> Result<u64, SnapshotError> {
        let conn = self.connect_read_only()?;
        count_fetch_log_for_key(&conn, kind, key)
    }
}
