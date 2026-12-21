//! Append-only per-role event log.
//!
//! Events have monotonically increasing integer ids assigned by SQLite. The
//! log is append-only through the public API; reads support cursor pagination
//! with `id > after_id`, newest-first listing and lookup by id.
//!
//! Events share the core schema ([`crate::ops::CORE_MIGRATIONS`]) with
//! operations so callers can atomically persist a transition and its event in
//! one SQLite transaction via [`append_in`].

use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, Row, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::db::{self, DbError, MigrationError};
use crate::error::GlueError;
use crate::ops::{self, OpsError};

/// Maximum serialized payload size accepted by the event log (256 KiB).
pub const MAX_PAYLOAD_BYTES: usize = 256 * 1024;

/// Event severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Info,
    Warning,
    Error,
}

impl Severity {
    /// Stable lowercase database and API representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }
}

impl std::fmt::Display for Severity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Severity {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "info" => Ok(Self::Info),
            "warning" => Ok(Self::Warning),
            "error" => Ok(Self::Error),
            other => Err(format!("unknown event severity {other:?}")),
        }
    }
}

/// Input for appending an event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewEvent {
    pub kind: String,
    pub source: String,
    pub severity: Severity,
    pub key: Option<String>,
    pub payload: Value,
    pub operation_id: Option<i64>,
}

impl NewEvent {
    /// Creates an info-level event with no key or operation link.
    pub fn new(
        kind: impl Into<String>,
        source: impl Into<String>,
        severity: Severity,
        payload: Value,
    ) -> Self {
        Self {
            kind: kind.into(),
            source: source.into(),
            severity,
            key: None,
            payload,
            operation_id: None,
        }
    }

    /// Sets the optional grouping key (for example a resource name).
    pub fn with_key(mut self, key: impl Into<String>) -> Self {
        self.key = Some(key.into());
        self
    }

    /// Links the event to an operation row.
    pub fn with_operation_id(mut self, operation_id: i64) -> Self {
        self.operation_id = Some(operation_id);
        self
    }
}

/// A persisted event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub id: i64,
    pub kind: String,
    pub source: String,
    pub severity: Severity,
    pub key: Option<String>,
    pub payload: Value,
    pub operation_id: Option<i64>,
    pub created_at: DateTime<Utc>,
}

/// Errors from event persistence and queries.
#[derive(Debug, Error)]
pub enum EventsError {
    #[error(transparent)]
    Db(#[from] DbError),

    #[error(transparent)]
    Migration(#[from] MigrationError),

    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("invalid event input: {0}")]
    InvalidInput(String),

    #[error("event payload is {size} bytes, exceeding the {limit} byte limit")]
    PayloadTooLarge { size: usize, limit: usize },

    #[error("could not serialize event payload: {0}")]
    Json(#[from] serde_json::Error),
}

impl From<EventsError> for GlueError {
    fn from(err: EventsError) -> Self {
        match err {
            EventsError::Db(e) => GlueError::Db(e),
            EventsError::Migration(e) => GlueError::Migration(e),
            EventsError::Io(e) => GlueError::Io(e),
            other => GlueError::InvalidInput(other.to_string()),
        }
    }
}

/// Append-only event log backed by a SQLite file.
#[derive(Debug, Clone)]
pub struct EventLog {
    path: PathBuf,
}

impl EventLog {
    /// Opens or creates the database and applies
    /// [`crate::ops::CORE_MIGRATIONS`].
    pub fn open(path: impl AsRef<Path>) -> Result<Self, EventsError> {
        let path = path.as_ref().to_path_buf();
        ensure_file_backed(&path)?;
        ensure_parent(&path)?;
        let mut conn = db::open(&path)?;
        db::run_migrations(&mut conn, ops::CORE_MIGRATIONS)?;
        Ok(Self { path })
    }

    /// Path to the backing database.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn open_write(&self) -> Result<Connection, EventsError> {
        Ok(db::open(&self.path)?)
    }

    fn open_read(&self) -> Result<Connection, EventsError> {
        Ok(db::open_read_only(&self.path)?)
    }

    /// Appends an event and returns the persisted row with its assigned id.
    pub fn append(&self, event: &NewEvent) -> Result<Event, EventsError> {
        let mut conn = self.open_write()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let stored = insert_event(&tx, event)?;
        tx.commit()?;
        Ok(stored)
    }

    /// Appends an event using an existing connection or transaction.
    ///
    /// Wrap the call in a transaction to commit a state change and its event
    /// atomically.
    pub fn append_in(conn: &Connection, event: &NewEvent) -> Result<Event, EventsError> {
        insert_event(conn, event)
    }

    /// Fetches one event by id.
    pub fn get(&self, id: i64) -> Result<Option<Event>, EventsError> {
        let conn = self.open_read()?;
        let mut stmt = conn.prepare(
            "SELECT id, kind, source, severity, key, payload, operation_id, created_at
             FROM events
             WHERE id = ?1",
        )?;
        let mut rows = stmt.query_map(params![id], row_to_event)?;
        match rows.next() {
            Some(row) => Ok(Some(row?)),
            None => Ok(None),
        }
    }

    /// Returns up to `limit` events with `id > after_id`, oldest first.
    ///
    /// This is the cursor pagination primitive used by role APIs and the Hub
    /// feed aggregator.
    pub fn list_after(&self, after_id: i64, limit: usize) -> Result<Vec<Event>, EventsError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let conn = self.open_read()?;
        let mut stmt = conn.prepare(
            "SELECT id, kind, source, severity, key, payload, operation_id, created_at
             FROM events
             WHERE id > ?1
             ORDER BY id ASC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![after_id, to_limit(limit)], row_to_event)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Returns up to `limit` newest events, newest first.
    pub fn latest(&self, limit: usize) -> Result<Vec<Event>, EventsError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let conn = self.open_read()?;
        let mut stmt = conn.prepare(
            "SELECT id, kind, source, severity, key, payload, operation_id, created_at
             FROM events
             ORDER BY id DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![to_limit(limit)], row_to_event)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Returns up to `limit` events linked to `operation_id`, oldest first.
    pub fn for_operation(
        &self,
        operation_id: i64,
        limit: usize,
    ) -> Result<Vec<Event>, EventsError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let conn = self.open_read()?;
        let mut stmt = conn.prepare(
            "SELECT id, kind, source, severity, key, payload, operation_id, created_at
             FROM events
             WHERE operation_id = ?1
             ORDER BY id ASC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![operation_id, to_limit(limit)], row_to_event)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }
}

/// Validates and inserts an event using an existing connection/transaction.
pub fn insert_event(conn: &Connection, event: &NewEvent) -> Result<Event, EventsError> {
    if event.kind.trim().is_empty() {
        return Err(EventsError::InvalidInput(
            "event kind must not be empty".to_owned(),
        ));
    }
    if event.source.trim().is_empty() {
        return Err(EventsError::InvalidInput(
            "event source must not be empty".to_owned(),
        ));
    }
    if event
        .key
        .as_deref()
        .is_some_and(|key| key.trim().is_empty())
    {
        return Err(EventsError::InvalidInput(
            "event key must not be empty when provided".to_owned(),
        ));
    }

    let payload = serde_json::to_string(&event.payload)?;
    if payload.len() > MAX_PAYLOAD_BYTES {
        return Err(EventsError::PayloadTooLarge {
            size: payload.len(),
            limit: MAX_PAYLOAD_BYTES,
        });
    }

    let now = ops::now_rfc3339();
    conn.execute(
        "INSERT INTO events
            (kind, source, severity, key, payload, operation_id, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            event.kind,
            event.source,
            event.severity.as_str(),
            event.key,
            payload,
            event.operation_id,
            now
        ],
    )?;
    let id = conn.last_insert_rowid();
    fetch_event(conn, id)?.ok_or_else(|| EventsError::InvalidInput(format!("event {id} missing")))
}

/// Fetches one event using an existing connection.
pub fn fetch_event(conn: &Connection, id: i64) -> Result<Option<Event>, EventsError> {
    let mut stmt = conn.prepare(
        "SELECT id, kind, source, severity, key, payload, operation_id, created_at
         FROM events
         WHERE id = ?1",
    )?;
    let mut rows = stmt.query_map(params![id], row_to_event)?;
    match rows.next() {
        Some(row) => Ok(Some(row?)),
        None => Ok(None),
    }
}

fn row_to_event(row: &Row<'_>) -> rusqlite::Result<Event> {
    let severity_raw: String = row.get(3)?;
    let severity = Severity::from_str(&severity_raw).map_err(|message| {
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, message.into())
    })?;
    let payload_raw: String = row.get(5)?;
    let payload: Value = serde_json::from_str(&payload_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Text, Box::new(err))
    })?;
    let created_raw: String = row.get(7)?;
    let created_at = ops::parse_stored_ts(&created_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(7, rusqlite::types::Type::Text, Box::new(err))
    })?;
    Ok(Event {
        id: row.get(0)?,
        kind: row.get(1)?,
        source: row.get(2)?,
        severity,
        key: row.get(4)?,
        payload,
        operation_id: row.get(6)?,
        created_at,
    })
}

fn to_limit(limit: usize) -> i64 {
    i64::try_from(limit).unwrap_or(i64::MAX)
}

fn ensure_file_backed(path: &Path) -> Result<(), EventsError> {
    if path.as_os_str().is_empty() || path == Path::new(":memory:") {
        return Err(EventsError::InvalidInput(
            "event log requires a file-backed database".to_owned(),
        ));
    }
    Ok(())
}

fn ensure_parent(path: &Path) -> Result<(), EventsError> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    Ok(())
}

/// Maps operations errors raised while sharing the core database schema.
impl From<OpsError> for EventsError {
    fn from(err: OpsError) -> Self {
        match err {
            OpsError::Db(e) => Self::Db(e),
            OpsError::Migration(e) => Self::Migration(e),
            OpsError::Sqlite(e) => Self::Sqlite(e),
            OpsError::Io(e) => Self::Io(e),
            other => Self::InvalidInput(other.to_string()),
        }
    }
}
