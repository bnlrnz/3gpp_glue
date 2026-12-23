//! Operation persistence and startup reconciliation.
//!
//! Operations are persisted rows in a role's control database. Status moves
//! only forward through explicit transitions: `queued -> running -> terminal`.
//! Every write opens a short-lived SQLite connection and uses an immediate
//! transaction so concurrent processes cannot both win the same transition.
//!
//! The shared core schema (operations and events) is defined once here as
//! [`CORE_MIGRATIONS`] and reused by the event log and task runner.

use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{params, Connection, Row, TransactionBehavior};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::db::{self, DbError, Migration, MigrationError};
use crate::error::GlueError;

/// Error stored on operations marked interrupted at startup or shutdown.
pub const INTERRUPTED_ERROR: &str = "interrupted: owner process exited before completion";

/// Core migrations shared by operations, events and tasks (version 1).
pub const CORE_MIGRATIONS: &[Migration] = &[Migration {
    version: 1,
    name: "core_operations_events",
    sql: "
        CREATE TABLE IF NOT EXISTS operations (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            kind TEXT NOT NULL,
            resource TEXT,
            status TEXT NOT NULL,
            params_json TEXT,
            result TEXT,
            error TEXT,
            requested_by TEXT,
            owner_pid INTEGER,
            created_at TEXT NOT NULL,
            started_at TEXT,
            finished_at TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_operations_status
            ON operations(status);
        CREATE INDEX IF NOT EXISTS idx_operations_resource
            ON operations(resource);

        CREATE TABLE IF NOT EXISTS events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            kind TEXT NOT NULL,
            source TEXT NOT NULL,
            severity TEXT NOT NULL,
            key TEXT,
            payload TEXT NOT NULL,
            operation_id INTEGER,
            created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_events_kind
            ON events(kind);
        CREATE INDEX IF NOT EXISTS idx_events_operation
            ON events(operation_id);
    ",
}];

/// Returns the embedded core migrations.
pub fn core_migrations() -> &'static [Migration] {
    CORE_MIGRATIONS
}

/// Lifecycle status of an operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationStatus {
    Queued,
    Running,
    Succeeded,
    Failed,
    Interrupted,
    Cancelled,
}

impl OperationStatus {
    /// Stable lowercase database and API representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
            Self::Cancelled => "cancelled",
        }
    }

    /// True for statuses an operation can still leave.
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Running)
    }

    /// True for final statuses.
    pub const fn is_terminal(self) -> bool {
        !self.is_active()
    }
}

impl std::fmt::Display for OperationStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for OperationStatus {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "queued" => Ok(Self::Queued),
            "running" => Ok(Self::Running),
            "succeeded" => Ok(Self::Succeeded),
            "failed" => Ok(Self::Failed),
            "interrupted" => Ok(Self::Interrupted),
            "cancelled" => Ok(Self::Cancelled),
            other => Err(format!("unknown operation status {other:?}")),
        }
    }
}

/// A persisted operation row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Operation {
    pub id: i64,
    pub kind: String,
    pub resource: Option<String>,
    pub status: OperationStatus,
    pub params_json: Option<String>,
    pub result: Option<String>,
    pub error: Option<String>,
    pub requested_by: Option<String>,
    pub owner_pid: Option<i64>,
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
}

/// Errors from operation persistence and transitions.
#[derive(Debug, Error)]
pub enum OpsError {
    #[error(transparent)]
    Db(#[from] DbError),

    #[error(transparent)]
    Migration(#[from] MigrationError),

    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("operation id {0} not found")]
    NotFound(i64),

    #[error("invalid operation input: {0}")]
    InvalidInput(String),

    #[error("invalid operation transition for {id}: {from} -> {to}")]
    InvalidTransition {
        id: i64,
        from: OperationStatus,
        to: OperationStatus,
    },
}

impl From<OpsError> for GlueError {
    fn from(err: OpsError) -> Self {
        match err {
            OpsError::Db(e) => GlueError::Db(e),
            OpsError::Migration(e) => GlueError::Migration(e),
            OpsError::Io(e) => GlueError::Io(e),
            other => GlueError::InvalidInput(other.to_string()),
        }
    }
}

/// Persisted operations store backed by a SQLite file.
#[derive(Debug, Clone)]
pub struct OperationStore {
    path: PathBuf,
}

impl OperationStore {
    /// Opens or creates the database and applies [`CORE_MIGRATIONS`].
    pub fn open(path: impl AsRef<Path>) -> Result<Self, OpsError> {
        let path = path.as_ref().to_path_buf();
        ensure_file_backed(&path)?;
        ensure_parent(&path)?;
        let mut conn = db::open(&path)?;
        db::run_migrations(&mut conn, CORE_MIGRATIONS)?;
        Ok(Self { path })
    }

    /// Path to the backing database.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn open_write(&self) -> Result<Connection, OpsError> {
        Ok(db::open(&self.path)?)
    }

    fn open_read(&self) -> Result<Connection, OpsError> {
        Ok(db::open_read_only(&self.path)?)
    }

    /// Inserts a new operation in `queued` status.
    pub fn create(
        &self,
        kind: &str,
        resource: Option<&str>,
        params_json: Option<&str>,
        requested_by: Option<&str>,
    ) -> Result<Operation, OpsError> {
        let mut conn = self.open_write()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let operation = insert_operation(&tx, kind, resource, params_json, requested_by)?;
        tx.commit()?;
        Ok(operation)
    }

    /// Transitions a `queued` operation to `running` and records the owner PID.
    pub fn start(&self, id: i64, owner_pid: i64) -> Result<Operation, OpsError> {
        let mut conn = self.open_write()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let operation = start_operation(&tx, id, owner_pid)?;
        tx.commit()?;
        Ok(operation)
    }

    /// Transitions a `running` operation to a terminal status.
    ///
    /// `status` must be terminal; non-terminal targets fail with
    /// [`OpsError::InvalidTransition`] (or [`OpsError::NotFound`]).
    pub fn finish(
        &self,
        id: i64,
        status: OperationStatus,
        result: Option<&str>,
        error: Option<&str>,
    ) -> Result<Operation, OpsError> {
        let mut conn = self.open_write()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let operation = finish_operation(&tx, id, status, result, error)?;
        tx.commit()?;
        Ok(operation)
    }

    /// Fetches one operation by id.
    pub fn get(&self, id: i64) -> Result<Option<Operation>, OpsError> {
        let conn = self.open_read()?;
        fetch_operation(&conn, id)
    }

    /// Lists operations newest first, up to `limit`.
    pub fn list(&self, limit: usize) -> Result<Vec<Operation>, OpsError> {
        let conn = self.open_read()?;
        let mut stmt = conn.prepare(
            "SELECT id, kind, resource, status, params_json, result, error, requested_by,
                    owner_pid, created_at, started_at, finished_at
             FROM operations
             ORDER BY id DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![to_limit(limit)], row_to_operation)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Lists active (`queued` or `running`) operations oldest first.
    pub fn list_active(&self) -> Result<Vec<Operation>, OpsError> {
        let conn = self.open_read()?;
        let mut stmt = conn.prepare(
            "SELECT id, kind, resource, status, params_json, result, error, requested_by,
                    owner_pid, created_at, started_at, finished_at
             FROM operations
             WHERE status IN ('queued', 'running')
             ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([], row_to_operation)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Finds the newest operation for an exact `kind` and `resource`, if any.
    ///
    /// Uses parameterized read-only SQL and orders by newest operation id.
    pub fn latest_for(&self, kind: &str, resource: &str) -> Result<Option<Operation>, OpsError> {
        let conn = self.open_read()?;
        let mut stmt = conn.prepare(
            "SELECT id, kind, resource, status, params_json, result, error, requested_by,
                    owner_pid, created_at, started_at, finished_at
             FROM operations
             WHERE kind = ?1 AND resource = ?2
             ORDER BY id DESC
             LIMIT 1",
        )?;
        let mut rows = stmt.query_map(params![kind, resource], row_to_operation)?;
        match rows.next() {
            Some(row) => Ok(Some(row?)),
            None => Ok(None),
        }
    }

    /// Finds the newest active operation for `resource`, if any.
    pub fn active_for_resource(&self, resource: &str) -> Result<Option<Operation>, OpsError> {
        let conn = self.open_read()?;
        let mut stmt = conn.prepare(
            "SELECT id, kind, resource, status, params_json, result, error, requested_by,
                    owner_pid, created_at, started_at, finished_at
             FROM operations
             WHERE resource = ?1 AND status IN ('queued', 'running')
             ORDER BY id DESC
             LIMIT 1",
        )?;
        let mut rows = stmt.query_map(params![resource], row_to_operation)?;
        match rows.next() {
            Some(row) => Ok(Some(row?)),
            None => Ok(None),
        }
    }

    /// Marks active operations with no owner or a dead owner as `interrupted`.
    ///
    /// `owner_alive` is called with each recorded owner PID. Operations whose
    /// owners are alive, and all terminal operations, are left untouched.
    /// Returns the newly interrupted operations ordered by id.
    pub fn reconcile_interrupted(
        &self,
        owner_alive: impl Fn(i64) -> bool,
    ) -> Result<Vec<Operation>, OpsError> {
        let mut conn = self.open_write()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let active: Vec<Operation> = {
            let mut stmt = tx.prepare(
                "SELECT id, kind, resource, status, params_json, result, error, requested_by,
                        owner_pid, created_at, started_at, finished_at
                 FROM operations
                 WHERE status IN ('queued', 'running')
                 ORDER BY id ASC",
            )?;
            let rows = stmt.query_map([], row_to_operation)?;
            rows.collect::<Result<Vec<_>, _>>()?
        };

        let now = format_ts(now_utc());
        let mut interrupted = Vec::new();
        for operation in active {
            let alive = operation.owner_pid.is_some_and(&owner_alive);
            if alive {
                continue;
            }
            let changed = tx.execute(
                "UPDATE operations
                 SET status = 'interrupted', finished_at = ?1, error = ?2
                 WHERE id = ?3 AND status IN ('queued', 'running')",
                params![now, INTERRUPTED_ERROR, operation.id],
            )?;
            if changed == 1 {
                if let Some(updated) = fetch_operation(&tx, operation.id)? {
                    interrupted.push(updated);
                }
            }
        }

        tx.commit()?;
        Ok(interrupted)
    }

    /// Reconciles active operations against OS process liveness (`/proc` on
    /// Linux; conservatively alive elsewhere).
    pub fn reconcile_orphans(&self) -> Result<Vec<Operation>, OpsError> {
        self.reconcile_interrupted(process_is_alive)
    }
}

/// Inserts a new `queued` operation using an existing connection/transaction.
///
/// Callers that need the insert and a related write (such as an event append)
/// to commit together should wrap both in their own transaction.
pub fn insert_operation(
    conn: &Connection,
    kind: &str,
    resource: Option<&str>,
    params_json: Option<&str>,
    requested_by: Option<&str>,
) -> Result<Operation, OpsError> {
    if kind.trim().is_empty() {
        return Err(OpsError::InvalidInput(
            "operation kind must not be empty".to_owned(),
        ));
    }
    if resource.is_some_and(|value| value.trim().is_empty()) {
        return Err(OpsError::InvalidInput(
            "operation resource must not be empty when provided".to_owned(),
        ));
    }

    let now = format_ts(now_utc());
    conn.execute(
        "INSERT INTO operations
            (kind, resource, status, params_json, requested_by, created_at)
         VALUES (?1, ?2, 'queued', ?3, ?4, ?5)",
        params![kind, resource, params_json, requested_by, now],
    )?;
    let id = conn.last_insert_rowid();
    fetch_operation(conn, id)?.ok_or(OpsError::NotFound(id))
}

/// Transitions `queued -> running` using an existing connection/transaction.
///
/// The conditional update makes concurrent transition attempts safe: only one
/// caller can observe the transition succeed.
pub fn start_operation(conn: &Connection, id: i64, owner_pid: i64) -> Result<Operation, OpsError> {
    let now = format_ts(now_utc());
    let changed = conn.execute(
        "UPDATE operations
         SET status = 'running', owner_pid = ?1, started_at = ?2
         WHERE id = ?3 AND status = 'queued'",
        params![owner_pid, now, id],
    )?;
    if changed == 0 {
        return Err(transition_error(conn, id, OperationStatus::Running)?);
    }
    fetch_operation(conn, id)?.ok_or(OpsError::NotFound(id))
}

/// Transitions `running -> terminal` using an existing connection/transaction.
pub fn finish_operation(
    conn: &Connection,
    id: i64,
    status: OperationStatus,
    result: Option<&str>,
    error: Option<&str>,
) -> Result<Operation, OpsError> {
    if !status.is_terminal() {
        return Err(transition_error(conn, id, status)?);
    }
    let now = format_ts(now_utc());
    let changed = conn.execute(
        "UPDATE operations
         SET status = ?1, result = ?2, error = ?3, finished_at = ?4
         WHERE id = ?5 AND status = 'running'",
        params![status.as_str(), result, error, now, id],
    )?;
    if changed == 0 {
        return Err(transition_error(conn, id, status)?);
    }
    fetch_operation(conn, id)?.ok_or(OpsError::NotFound(id))
}

fn transition_error(conn: &Connection, id: i64, to: OperationStatus) -> Result<OpsError, OpsError> {
    let from = match fetch_operation(conn, id)? {
        Some(operation) => operation.status,
        None => return Ok(OpsError::NotFound(id)),
    };
    Ok(OpsError::InvalidTransition { id, from, to })
}

/// Fetches one operation using an existing connection.
pub fn fetch_operation(conn: &Connection, id: i64) -> Result<Option<Operation>, OpsError> {
    let mut stmt = conn.prepare(
        "SELECT id, kind, resource, status, params_json, result, error, requested_by,
                owner_pid, created_at, started_at, finished_at
         FROM operations
         WHERE id = ?1",
    )?;
    let mut rows = stmt.query_map(params![id], row_to_operation)?;
    match rows.next() {
        Some(row) => Ok(Some(row?)),
        None => Ok(None),
    }
}

fn row_to_operation(row: &Row<'_>) -> rusqlite::Result<Operation> {
    let status_raw: String = row.get(3)?;
    let status = parse_status(3, &status_raw)?;
    Ok(Operation {
        id: row.get(0)?,
        kind: row.get(1)?,
        resource: row.get(2)?,
        status,
        params_json: row.get(4)?,
        result: row.get(5)?,
        error: row.get(6)?,
        requested_by: row.get(7)?,
        owner_pid: row.get(8)?,
        created_at: parse_ts(9, row.get::<_, String>(9)?)?,
        started_at: parse_optional_ts(10, row.get::<_, Option<String>>(10)?)?,
        finished_at: parse_optional_ts(11, row.get::<_, Option<String>>(11)?)?,
    })
}

fn parse_status(index: usize, raw: &str) -> rusqlite::Result<OperationStatus> {
    OperationStatus::from_str(raw).map_err(|message| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            message.into(),
        )
    })
}

fn parse_ts(index: usize, raw: String) -> rusqlite::Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(&raw)
        .map(|timestamp| timestamp.with_timezone(&Utc))
        .map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(
                index,
                rusqlite::types::Type::Text,
                Box::new(err),
            )
        })
}

fn parse_optional_ts(index: usize, raw: Option<String>) -> rusqlite::Result<Option<DateTime<Utc>>> {
    match raw {
        Some(raw) => parse_ts(index, raw).map(Some),
        None => Ok(None),
    }
}

pub(crate) fn parse_stored_ts(raw: &str) -> Result<DateTime<Utc>, chrono::ParseError> {
    DateTime::parse_from_rfc3339(raw).map(|timestamp| timestamp.with_timezone(&Utc))
}

pub(crate) fn now_utc() -> DateTime<Utc> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = i64::try_from(duration.as_secs()).unwrap_or(i64::MAX);
    DateTime::<Utc>::from_timestamp(seconds, duration.subsec_nanos())
        .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).expect("unix epoch is valid"))
}

pub(crate) fn format_ts(timestamp: DateTime<Utc>) -> String {
    timestamp.to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub(crate) fn now_rfc3339() -> String {
    format_ts(now_utc())
}

fn to_limit(limit: usize) -> i64 {
    i64::try_from(limit).unwrap_or(i64::MAX)
}

fn ensure_file_backed(path: &Path) -> Result<(), OpsError> {
    if path.as_os_str().is_empty() || path == Path::new(":memory:") {
        return Err(OpsError::InvalidInput(
            "operation store requires a file-backed database".to_owned(),
        ));
    }
    Ok(())
}

fn ensure_parent(path: &Path) -> Result<(), OpsError> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    Ok(())
}

/// Best-effort OS process liveness check.
///
/// On Linux this consults `/proc/<pid>`. Positive PIDs are treated as alive on
/// platforms without `/proc` rather than risking false interruption.
pub fn process_is_alive(pid: i64) -> bool {
    if pid <= 0 {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        if Path::new("/proc").is_dir() {
            return Path::new("/proc").join(pid.to_string()).exists();
        }
        true
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}
