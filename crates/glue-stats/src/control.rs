//! Stats control database, operations/events and task runner helpers (P4-16a).
//!
//! The Stats control database is the role's `operations.db` under its state
//! directory. Core version 1 (`operations`, `events`, `schema_migrations`)
//! comes from [`glue_core::CORE_MIGRATIONS`]; Stats version 2 adds the
//! immutable run/artifact tables described in [`STATS_CONTROL_SCHEMA_SQL`].
//! Opening the store applies both migration sets in ascending, idempotent
//! order, so an existing core-only database is upgraded in place without
//! touching its operation or event rows.
//!
//! [`open_task_runner`] assembles the bounded runtime task runner over
//! `<state_dir>/operations.db` and `<state_dir>/locks` with event source
//! `"stats"`, mirroring the SCAS control layer. Startup reconciliation marks
//! orphaned active operations from dead owner processes as `interrupted` and
//! emits `operation.interrupted` events before returning the runner.

use std::fs;
use std::path::{Path, PathBuf};

use glue_core::db::{self, DbError, Migration, MigrationError};
use glue_core::events::{Event, EventLog, EventsError, NewEvent};
use glue_core::ops::{Operation, OperationStore, OpsError};
use glue_core::task::{TaskError, TaskRunner};
use glue_core::CORE_MIGRATIONS;
use rusqlite::Connection;
use thiserror::Error;

/// Event source label used by Stats control-database rows.
pub const STATS_SOURCE: &str = "stats";

/// SQL for the Stats-owned run and artifact metadata tables (migration v2).
///
/// Paths in `run_artifacts.relative_path` are relative to the run directory
/// and validated by the run store before every read, stream or bundle.
pub const STATS_CONTROL_SCHEMA_SQL: &str = "\
CREATE TABLE IF NOT EXISTS runs (
    run_id        TEXT PRIMARY KEY,
    run_key       TEXT NOT NULL UNIQUE,
    recipe        TEXT NOT NULL,
    params_json   TEXT NOT NULL,
    status        TEXT NOT NULL,
    origin        TEXT NOT NULL,
    source_label  TEXT,
    source_path   TEXT,
    created_at    TEXT NOT NULL,
    finished_at   TEXT,
    error         TEXT
);

CREATE INDEX IF NOT EXISTS idx_runs_created
    ON runs(created_at DESC);
CREATE INDEX IF NOT EXISTS idx_runs_status
    ON runs(status);

CREATE TABLE IF NOT EXISTS run_artifacts (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id         TEXT NOT NULL REFERENCES runs(run_id) ON DELETE CASCADE,
    name           TEXT NOT NULL,
    kind           TEXT NOT NULL,
    relative_path  TEXT NOT NULL,
    media_type     TEXT NOT NULL,
    size_bytes     INTEGER NOT NULL,
    sha256         TEXT NOT NULL,
    visible        INTEGER NOT NULL DEFAULT 1 CHECK (visible IN (0, 1)),
    sidecar_for    TEXT,
    created_at     TEXT NOT NULL,
    UNIQUE(run_id, name)
);

CREATE INDEX IF NOT EXISTS idx_run_artifacts_run
    ON run_artifacts(run_id);
CREATE INDEX IF NOT EXISTS idx_run_artifacts_visible
    ON run_artifacts(run_id, visible);
";

/// Stats role migrations, starting at version 2 (version 1 is core).
pub const STATS_CONTROL_MIGRATIONS: &[Migration] = &[Migration {
    version: 2,
    name: "stats_runs_artifacts",
    sql: STATS_CONTROL_SCHEMA_SQL,
}];

/// Returns the embedded Stats control migrations (version 2 and later).
pub fn stats_control_migrations() -> &'static [Migration] {
    STATS_CONTROL_MIGRATIONS
}

/// Errors from the Stats control database and task runner helpers.
#[derive(Debug, Error)]
pub enum ControlError {
    #[error(transparent)]
    Db(#[from] DbError),

    #[error(transparent)]
    Migration(#[from] MigrationError),

    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("failed to create directory {path}: {source}")]
    CreateDir {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("invalid Stats control database path: {path}")]
    InvalidPath { path: PathBuf },

    #[error(transparent)]
    Events(#[from] EventsError),

    #[error(transparent)]
    Ops(#[from] OpsError),

    #[error(transparent)]
    Task(#[from] TaskError),
}

/// Persisted Stats control store (`operations.db`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatsControlStore {
    path: PathBuf,
}

impl StatsControlStore {
    /// Opens or creates the control database and applies core + Stats
    /// migrations in ascending order.
    ///
    /// Safe and idempotent on new databases, existing core-only databases
    /// and databases already upgraded to the Stats schema.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, ControlError> {
        let path = path.as_ref().to_path_buf();
        if path.as_os_str().is_empty() || path == Path::new(":memory:") {
            return Err(ControlError::InvalidPath { path });
        }
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).map_err(|source| ControlError::CreateDir {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let mut conn: Connection = db::open(&path)?;
        let mut all: Vec<Migration> =
            Vec::with_capacity(CORE_MIGRATIONS.len() + STATS_CONTROL_MIGRATIONS.len());
        all.extend_from_slice(CORE_MIGRATIONS);
        all.extend_from_slice(STATS_CONTROL_MIGRATIONS);
        db::run_migrations(&mut conn, &all)?;
        Ok(Self { path })
    }

    /// Control database path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Path of the control database under `state_dir`.
    pub fn path_for_state_dir(state_dir: impl AsRef<Path>) -> PathBuf {
        state_dir.as_ref().join("operations.db")
    }

    /// Opens the operation store over this control database.
    pub fn operation_store(&self) -> Result<OperationStore, ControlError> {
        Ok(OperationStore::open(&self.path)?)
    }

    /// Opens the event log over this control database.
    pub fn event_log(&self) -> Result<EventLog, ControlError> {
        Ok(EventLog::open(&self.path)?)
    }

    /// Appends one event to this control database.
    pub fn append_event(&self, event: &NewEvent) -> Result<Event, ControlError> {
        Ok(self.event_log()?.append(event)?)
    }

    /// Lists operations newest first, up to `limit`.
    pub fn list_operations(&self, limit: usize) -> Result<Vec<Operation>, ControlError> {
        Ok(self.operation_store()?.list(limit)?)
    }

    /// Returns up to `limit` events with `id > after_id`, oldest first.
    pub fn list_events_after(
        &self,
        after_id: i64,
        limit: usize,
    ) -> Result<Vec<Event>, ControlError> {
        Ok(self.event_log()?.list_after(after_id, limit)?)
    }
}

/// Creates the Stats task runner over `state_dir` and reconciles interrupted
/// operations from previous processes.
///
/// The runner uses `<state_dir>/operations.db` for operations/events and
/// `<state_dir>/locks` for per-resource advisory locks with event source
/// [`STATS_SOURCE`]. Missing state directories are created. Active operations
/// with no owner or a dead owner are marked `interrupted` and receive an
/// `operation.interrupted` event before the runner is returned.
///
/// The caller owns the returned runner; dropping or shutting it down stops its
/// worker threads after queued jobs finish.
pub fn open_task_runner(
    state_dir: impl AsRef<Path>,
    max_concurrency: usize,
) -> Result<TaskRunner, ControlError> {
    let state_dir = state_dir.as_ref();
    let db_path = StatsControlStore::path_for_state_dir(state_dir);
    // Apply core + Stats migrations before the task runner opens its stores.
    StatsControlStore::open(&db_path)?;
    let runner = TaskRunner::new(state_dir, STATS_SOURCE, max_concurrency)?;
    let _ = runner.reconcile_startup()?;
    Ok(runner)
}
