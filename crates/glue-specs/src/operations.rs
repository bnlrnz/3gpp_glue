//! Specs control-database schema, persisted fetch status/history and the
//! shared downloader operation lock resource.
//!
//! The Specs control database is the role's `operations.db`: the core schema
//! (`glue_core::CORE_MIGRATIONS`, version 1) owns `operations`, `events` and
//! `schema_migrations`; [`SPECS_MIGRATIONS`] starts at version 2 and adds the
//! persisted latest fetch status plus fetch/sync history. Migrations are
//! applied in ascending order, idempotently, with existing rows preserved.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, SecondsFormat, Utc};
use glue_core::db::{self, DbError, Migration, MigrationError};
use glue_core::events::{insert_event, Event, NewEvent};
use glue_core::ops::{Operation, OpsError};
use glue_core::task::{TaskError, TaskRunner, DEFAULT_DB_FILENAME};
use glue_core::CORE_MIGRATIONS;
use rusqlite::{params, Connection, Row, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::json;
use thiserror::Error;

use crate::events::ScanBaseline;
use crate::fetch::FetchStatus;

/// Resource shared by fetch and sync operations so they never overlap, in
/// this process or another process sharing the state directory.
pub const SPECS_DOWNLOAD_RESOURCE: &str = "specs.download";

/// Resource shared by title-catalog update/check operations so they never
/// overlap, in this process or another process sharing the state directory.
pub const SPECS_CATALOG_RESOURCE: &str = "specs.catalog";

/// Specs role migrations, starting at version 2 (version 1 is core).
pub const SPECS_MIGRATIONS: &[Migration] = &[
    Migration {
        version: 2,
        name: "specs_fetch_state_history",
        sql: "
        CREATE TABLE IF NOT EXISTS specs_fetch_state (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            status_json TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS specs_fetch_history (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            operation_id INTEGER,
            kind TEXT NOT NULL,
            documents_json TEXT NOT NULL,
            status TEXT NOT NULL,
            started_at TEXT,
            finished_at TEXT,
            output TEXT NOT NULL,
            error TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_specs_fetch_history_kind
            ON specs_fetch_history(kind);
        CREATE INDEX IF NOT EXISTS idx_specs_fetch_history_operation
            ON specs_fetch_history(operation_id);
    ",
    },
    Migration {
        version: 3,
        name: "specs_scan_baseline",
        sql: "
        CREATE TABLE IF NOT EXISTS specs_scan_baseline (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            baseline_json TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
    ",
    },
];

/// Returns the embedded Specs migrations (version 2 and later).
pub fn specs_migrations() -> &'static [Migration] {
    SPECS_MIGRATIONS
}

/// Errors from the Specs control-database store.
#[derive(Debug, Error)]
pub enum SpecsStoreError {
    #[error(transparent)]
    Db(#[from] DbError),

    #[error(transparent)]
    Migration(#[from] MigrationError),

    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("I/O error: {0}")]
    Io(#[from] io::Error),

    #[error("could not serialize or parse persisted JSON: {0}")]
    Json(#[from] serde_json::Error),
}

/// Typed errors from Specs operations.
#[derive(Debug, Error)]
pub enum SpecsOpsError {
    /// No remote transport is configured (`SPEC_DOWNLOADER` equivalent).
    #[error("no downloader configured (set SPEC_DOWNLOADER)")]
    NoDownloaderConfigured,

    /// The single-run download resource is held by another operation.
    #[error("a fetch is already running")]
    Busy { existing: Option<Box<Operation>> },

    /// Invalid caller input (document list, wrong JSON type, missing archive).
    #[error("{0}")]
    InvalidInput(String),

    #[error(transparent)]
    Task(#[from] TaskError),

    #[error(transparent)]
    Store(#[from] SpecsStoreError),
}

impl SpecsOpsError {
    /// The active operation occupying the download lock, when known.
    pub fn existing_operation(&self) -> Option<&Operation> {
        match self {
            Self::Busy { existing, .. } => existing.as_deref(),
            _ => None,
        }
    }
}

/// One persisted fetch/sync history row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchHistoryEntry {
    pub id: i64,
    pub operation_id: Option<i64>,
    pub kind: String,
    pub documents: Vec<String>,
    pub status: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub output: String,
    pub error: Option<String>,
}

impl FetchHistoryEntry {
    pub fn id(&self) -> i64 {
        self.id
    }

    pub fn operation_id(&self) -> Option<i64> {
        self.operation_id
    }

    pub fn kind(&self) -> &str {
        &self.kind
    }

    pub fn documents(&self) -> &[String] {
        &self.documents
    }

    pub fn status(&self) -> &str {
        &self.status
    }

    pub fn started_at(&self) -> Option<&str> {
        self.started_at.as_deref()
    }

    pub fn finished_at(&self) -> Option<&str> {
        self.finished_at.as_deref()
    }

    pub fn output(&self) -> &str {
        &self.output
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }
}

/// Draft history row inserted when an operation completes or is reconciled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchHistoryRecord {
    pub operation_id: Option<i64>,
    pub kind: String,
    pub documents: Vec<String>,
    pub status: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub output: String,
    pub error: Option<String>,
}

/// Persisted Specs control store (`operations.db`).
#[derive(Debug, Clone)]
pub struct SpecsControlStore {
    path: PathBuf,
}

impl SpecsControlStore {
    /// Opens or creates the control database and applies core + Specs
    /// migrations in ascending order.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, SpecsStoreError> {
        let path = path.as_ref().to_path_buf();
        if path.as_os_str().is_empty() || path == Path::new(":memory:") {
            return Err(SpecsStoreError::Sqlite(rusqlite::Error::InvalidPath(path)));
        }
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)?;
        }
        let mut conn = db::open(&path)?;
        let mut all: Vec<Migration> =
            Vec::with_capacity(CORE_MIGRATIONS.len() + SPECS_MIGRATIONS.len());
        all.extend_from_slice(CORE_MIGRATIONS);
        all.extend_from_slice(SPECS_MIGRATIONS);
        db::run_migrations(&mut conn, &all)?;
        Ok(Self { path })
    }

    /// Control database path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Path of the shared control database under `state_dir`.
    pub fn path_for_state_dir(state_dir: impl AsRef<Path>) -> PathBuf {
        state_dir.as_ref().join(DEFAULT_DB_FILENAME)
    }

    fn open_write(&self) -> Result<Connection, SpecsStoreError> {
        Ok(db::open(&self.path)?)
    }

    fn open_read(&self) -> Result<Connection, SpecsStoreError> {
        Ok(db::open_read_only(&self.path)?)
    }

    /// Reads the latest persisted fetch status, if any.
    pub fn fetch_status(&self) -> Result<Option<FetchStatus>, SpecsStoreError> {
        let conn = self.open_read()?;
        fetch_status_in(&conn)
    }

    /// Persists the latest fetch status, replacing any previous singleton row.
    pub fn upsert_fetch_status(&self, status: &FetchStatus) -> Result<(), SpecsStoreError> {
        let mut conn = self.open_write()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        upsert_fetch_status_in(&tx, status)?;
        tx.commit()?;
        Ok(())
    }

    /// Inserts one history row and returns the persisted entry.
    pub fn insert_history(
        &self,
        record: &FetchHistoryRecord,
    ) -> Result<FetchHistoryEntry, SpecsStoreError> {
        let mut conn = self.open_write()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let entry = insert_history_in(&tx, record)?;
        tx.commit()?;
        Ok(entry)
    }

    /// Atomically persists the terminal fetch status, its history row and an
    /// optional role event (for example `specs.fetch.succeeded`).
    pub fn complete_fetch(
        &self,
        status: &FetchStatus,
        record: &FetchHistoryRecord,
        event: Option<&NewEvent>,
    ) -> Result<FetchHistoryEntry, SpecsStoreError> {
        let mut conn = self.open_write()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        upsert_fetch_status_in(&tx, status)?;
        let entry = insert_history_in(&tx, record)?;
        if let Some(event) = event {
            insert_event(&tx, event).map_err(store_event_error)?;
        }
        tx.commit()?;
        Ok(entry)
    }

    /// Atomically records a sync (or reconciled) history row and optional
    /// event.
    pub fn record_history(
        &self,
        record: &FetchHistoryRecord,
        event: Option<&NewEvent>,
    ) -> Result<FetchHistoryEntry, SpecsStoreError> {
        let mut conn = self.open_write()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let entry = insert_history_in(&tx, record)?;
        if let Some(event) = event {
            insert_event(&tx, event).map_err(store_event_error)?;
        }
        tx.commit()?;
        Ok(entry)
    }

    /// Lists newest history rows first, optionally filtered by kind.
    pub fn history(
        &self,
        kind: Option<&str>,
        limit: usize,
    ) -> Result<Vec<FetchHistoryEntry>, SpecsStoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let conn = self.open_read()?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut entries = Vec::new();
        match kind {
            Some(kind) => {
                let mut statement = conn.prepare(
                    "SELECT id, operation_id, kind, documents_json, status, started_at,
                            finished_at, output, error
                     FROM specs_fetch_history
                     WHERE kind = ?1
                     ORDER BY id DESC
                     LIMIT ?2",
                )?;
                let rows = statement.query_map(params![kind, limit], row_to_history)?;
                for row in rows {
                    entries.push(row?);
                }
            }
            None => {
                let mut statement = conn.prepare(
                    "SELECT id, operation_id, kind, documents_json, status, started_at,
                            finished_at, output, error
                     FROM specs_fetch_history
                     ORDER BY id DESC
                     LIMIT ?1",
                )?;
                let rows = statement.query_map(params![limit], row_to_history)?;
                for row in rows {
                    entries.push(row?);
                }
            }
        }
        Ok(entries)
    }

    /// Latest persisted fetch status parsed from `status_json`.
    pub fn try_fetch_status(&self) -> Result<FetchStatus, SpecsStoreError> {
        Ok(self.fetch_status()?.unwrap_or_else(FetchStatus::idle))
    }

    /// Reads the last persisted scan baseline, if any.
    pub fn scan_baseline(&self) -> Result<Option<ScanBaseline>, SpecsStoreError> {
        let conn = self.open_read()?;
        scan_baseline_in(&conn)
    }

    /// Atomically diffs the previous baseline, appends the resulting events
    /// and stores the new baseline in one control-database transaction.
    ///
    /// The closure receives the persisted previous baseline (if any) so the
    /// diff is computed against the same state the transaction commits.
    pub fn apply_scan_update<F>(
        &self,
        baseline: &ScanBaseline,
        build_events: F,
    ) -> Result<Vec<Event>, SpecsStoreError>
    where
        F: FnOnce(Option<&ScanBaseline>) -> Vec<NewEvent>,
    {
        let mut conn = self.open_write()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let previous = scan_baseline_in(&tx)?;
        let events = build_events(previous.as_ref());
        let mut stored = Vec::with_capacity(events.len());
        for event in &events {
            stored.push(insert_event(&tx, event).map_err(store_event_error)?);
        }
        let serialized = serde_json::to_string(baseline)?;
        let updated_at = now_rfc3339();
        tx.execute(
            "INSERT INTO specs_scan_baseline (id, baseline_json, updated_at)
             VALUES (1, ?1, ?2)
             ON CONFLICT(id) DO UPDATE SET
                 baseline_json = excluded.baseline_json,
                 updated_at = excluded.updated_at",
            params![serialized, updated_at],
        )?;
        tx.commit()?;
        Ok(stored)
    }
}

fn scan_baseline_in(conn: &Connection) -> Result<Option<ScanBaseline>, SpecsStoreError> {
    let mut statement = conn.prepare(
        "SELECT baseline_json
         FROM specs_scan_baseline
         WHERE id = 1",
    )?;
    let mut rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    match rows.next() {
        Some(row) => {
            let raw = row?;
            match serde_json::from_str::<ScanBaseline>(&raw) {
                Ok(baseline) => Ok(Some(baseline)),
                // A corrupt baseline is treated as missing so the next
                // successful scan re-establishes it silently instead of
                // repeatedly failing event emission.
                Err(_) => Ok(None),
            }
        }
        None => Ok(None),
    }
}

fn store_event_error(error: glue_core::EventsError) -> SpecsStoreError {
    match error {
        glue_core::EventsError::Db(db) => SpecsStoreError::Db(db),
        glue_core::EventsError::Migration(migration) => SpecsStoreError::Migration(migration),
        glue_core::EventsError::Sqlite(sqlite) => SpecsStoreError::Sqlite(sqlite),
        glue_core::EventsError::Io(io) => SpecsStoreError::Io(io),
        other => SpecsStoreError::Sqlite(rusqlite::Error::ToSqlConversionFailure(Box::new(other))),
    }
}

fn fetch_status_in(conn: &Connection) -> Result<Option<FetchStatus>, SpecsStoreError> {
    let mut statement = conn.prepare(
        "SELECT status_json
         FROM specs_fetch_state
         WHERE id = 1",
    )?;
    let mut rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    match rows.next() {
        Some(row) => {
            let raw = row?;
            Ok(Some(serde_json::from_str(&raw)?))
        }
        None => Ok(None),
    }
}

fn upsert_fetch_status_in(conn: &Connection, status: &FetchStatus) -> Result<(), SpecsStoreError> {
    let serialized = serde_json::to_string(status)?;
    let updated_at = now_rfc3339();
    conn.execute(
        "INSERT INTO specs_fetch_state (id, status_json, updated_at)
         VALUES (1, ?1, ?2)
         ON CONFLICT(id) DO UPDATE SET
             status_json = excluded.status_json,
             updated_at = excluded.updated_at",
        params![serialized, updated_at],
    )?;
    Ok(())
}

fn insert_history_in(
    conn: &Connection,
    record: &FetchHistoryRecord,
) -> Result<FetchHistoryEntry, SpecsStoreError> {
    let documents_json = serde_json::to_string(&record.documents)?;
    conn.execute(
        "INSERT INTO specs_fetch_history
            (operation_id, kind, documents_json, status, started_at, finished_at, output, error)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            record.operation_id,
            record.kind,
            documents_json,
            record.status,
            record.started_at,
            record.finished_at,
            record.output,
            record.error,
        ],
    )?;
    let id = conn.last_insert_rowid();
    Ok(FetchHistoryEntry {
        id,
        operation_id: record.operation_id,
        kind: record.kind.clone(),
        documents: record.documents.clone(),
        status: record.status.clone(),
        started_at: record.started_at.clone(),
        finished_at: record.finished_at.clone(),
        output: record.output.clone(),
        error: record.error.clone(),
    })
}

fn row_to_history(row: &Row<'_>) -> rusqlite::Result<FetchHistoryEntry> {
    let documents_json: String = row.get(3)?;
    let documents: Vec<String> = serde_json::from_str(&documents_json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(error))
    })?;
    Ok(FetchHistoryEntry {
        id: row.get(0)?,
        operation_id: row.get(1)?,
        kind: row.get(2)?,
        documents,
        status: row.get(4)?,
        started_at: row.get(5)?,
        finished_at: row.get(6)?,
        output: row.get(7)?,
        error: row.get(8)?,
    })
}

/// UTC timestamp formatted consistently with the core operation rows
/// (RFC 3339 with millisecond precision and a `Z` suffix).
pub(crate) fn now_rfc3339() -> String {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = i64::try_from(duration.as_secs()).unwrap_or(i64::MAX);
    let timestamp = DateTime::<Utc>::from_timestamp(seconds, duration.subsec_nanos())
        .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).expect("unix epoch is valid"));
    timestamp.to_rfc3339_opts(SecondsFormat::Millis, true)
}

impl From<OpsError> for SpecsOpsError {
    fn from(error: OpsError) -> Self {
        match error {
            OpsError::Db(db) => Self::Store(SpecsStoreError::Db(db)),
            OpsError::Migration(migration) => Self::Store(SpecsStoreError::Migration(migration)),
            OpsError::Sqlite(sqlite) => Self::Store(SpecsStoreError::Sqlite(sqlite)),
            OpsError::Io(io) => Self::Store(SpecsStoreError::Io(io)),
            other => Self::InvalidInput(other.to_string()),
        }
    }
}

/// Fetch event payload shared by completion and startup reconciliation.
pub(crate) fn operation_event(
    kind: &str,
    operation_id: Option<i64>,
    documents: &[String],
    status: &str,
    error: Option<&str>,
    finished_at: Option<&str>,
    source: &str,
) -> NewEvent {
    let (event_kind, severity) = match (kind, status) {
        ("sync", "ok") => ("specs.sync.succeeded", glue_core::Severity::Info),
        ("sync", _) => ("specs.sync.failed", glue_core::Severity::Error),
        (_, "ok") => ("specs.fetch.succeeded", glue_core::Severity::Info),
        (_, _) => ("specs.fetch.failed", glue_core::Severity::Error),
    };
    let payload = json!({
        "operation_id": operation_id,
        "kind": kind,
        "documents": documents,
        "status": status,
        "error": error,
        "finished_at": finished_at,
    });
    let event =
        NewEvent::new(event_kind, source, severity, payload).with_key(SPECS_DOWNLOAD_RESOURCE);
    match operation_id {
        Some(id) => event.with_operation_id(id),
        None => event,
    }
}

/// Shared state used by task closures without capturing the runner itself
/// (capturing an `Arc<TaskRunner>` inside its own worker would create a drop
/// cycle on the worker thread).
#[derive(Clone)]
pub(crate) struct RuntimeContext {
    pub(crate) settings: std::sync::Arc<crate::settings::SpecsFetchSettings>,
    pub(crate) store: SpecsControlStore,
    pub(crate) status_lock: std::sync::Arc<std::sync::Mutex<()>>,
    pub(crate) source: String,
}

/// Creates a runner for a Specs service and wires the shared control store.
pub(crate) fn open_runner(
    state_dir: &Path,
    source: &str,
    concurrency: usize,
) -> Result<(std::sync::Arc<TaskRunner>, SpecsControlStore), SpecsOpsError> {
    let runner = TaskRunner::new(state_dir, source, concurrency.max(1))?;
    let store = SpecsControlStore::open(runner.db_path())?;
    Ok((std::sync::Arc::new(runner), store))
}

/// Re-exported for callers constructing a Specs runner directly.
pub use glue_core::ops::OperationStore;
