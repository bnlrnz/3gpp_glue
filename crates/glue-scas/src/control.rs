//! SCAS control database, operations/events and processor log helpers (S3-05).
//!
//! The SCAS control database is the role's `operations.db`. Its core schema
//! comes from [`glue_core::CORE_MIGRATIONS`] (version 1: `operations`, `events`
//! and `schema_migrations`). SCAS currently needs no additional persisted
//! tables, so [`SCAS_MIGRATIONS`] is empty and [`scas_migrations`] returns an
//! empty slice; opening a store still applies all core migrations in ascending,
//! idempotent order. If a later SCAS feature needs persisted state it can add a
//! version 2 migration here without disturbing existing rows.
//!
//! [`open_task_runner`] assembles the SCAS runtime's bounded task runner over
//! `<state_dir>/operations.db` and `<state_dir>/locks`, using the event source
//! `"scas"`, and reconciles orphaned operations from dead owners on startup.
//!
//! Processor log helpers ([`format_log_line`], [`append_update_log`] and
//! [`append_update_log_lines`]) write the legacy `update.log` line format
//! `YYYY-MM-DD HH:MM:SS [LEVEL] message` with the level left-justified to five
//! characters (`[INFO ]`, `[WARN ]`, `[ERROR]`, `[DEBUG]`). The path is always
//! supplied explicitly; configuration resolution (including the legacy
//! `SCAS_PROCESSOR_LOG` environment equivalent) belongs to the caller.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use glue_core::db::{self, DbError, Migration, MigrationError};
use glue_core::events::{Event, EventLog, EventsError, NewEvent};
use glue_core::ops::{Operation, OperationStore, OpsError};
use glue_core::task::{TaskError, TaskRunner};
use glue_core::CORE_MIGRATIONS;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Event source label used by SCAS control-database rows.
pub const SCAS_SOURCE: &str = "scas";

/// SCAS role migrations, starting at version 2 (version 1 is core).
///
/// Empty for now: operations and events are fully owned by the core schema.
pub const SCAS_MIGRATIONS: &[Migration] = &[];

/// Returns the embedded SCAS migrations (version 2 and later).
pub fn scas_migrations() -> &'static [Migration] {
    SCAS_MIGRATIONS
}

/// Errors from the SCAS control database, task runner and update-log helpers.
#[derive(Debug, Error)]
pub enum ControlError {
    #[error(transparent)]
    Db(#[from] DbError),

    #[error(transparent)]
    Migration(#[from] MigrationError),

    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("I/O error: {0}")]
    Io(#[from] io::Error),

    #[error("failed to create directory {path}: {source}")]
    CreateDir {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("failed to write SCAS update log {path}: {source}")]
    LogIo {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error(transparent)]
    Events(#[from] EventsError),

    #[error(transparent)]
    Ops(#[from] OpsError),

    #[error(transparent)]
    Task(#[from] TaskError),
}

/// Persisted SCAS control store (`operations.db`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScasControlStore {
    path: PathBuf,
}

impl ScasControlStore {
    /// Opens or creates the control database and applies core + SCAS
    /// migrations in ascending order.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, ControlError> {
        let path = path.as_ref().to_path_buf();
        if path.as_os_str().is_empty() || path == Path::new(":memory:") {
            return Err(ControlError::Sqlite(rusqlite::Error::InvalidPath(path)));
        }
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)?;
        }
        let mut conn: Connection = db::open(&path)?;
        let mut all: Vec<Migration> =
            Vec::with_capacity(CORE_MIGRATIONS.len() + SCAS_MIGRATIONS.len());
        all.extend_from_slice(CORE_MIGRATIONS);
        all.extend_from_slice(SCAS_MIGRATIONS);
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

/// Creates the SCAS task runner over `state_dir` and reconciles interrupted
/// operations from previous processes.
///
/// The runner uses `<state_dir>/operations.db` for operations/events and
/// `<state_dir>/locks` for per-resource advisory locks, with event source
/// [`SCAS_SOURCE`]. Missing state directories are created. Active operations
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
    let db_path = ScasControlStore::path_for_state_dir(state_dir);
    // Apply any SCAS migrations before the task runner opens its own stores.
    ScasControlStore::open(&db_path)?;
    let runner = TaskRunner::new(state_dir, SCAS_SOURCE, max_concurrency)?;
    let _ = runner.reconcile_startup()?;
    Ok(runner)
}

/// Legacy processor log levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

impl LogLevel {
    /// Upper-case level label emitted in `update.log`.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }
}

impl std::fmt::Display for LogLevel {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.label())
    }
}

/// One structured `update.log` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogEntry {
    pub timestamp: DateTime<Utc>,
    pub level: LogLevel,
    pub message: String,
}

impl LogEntry {
    /// Creates an entry stamped with the current UTC time.
    pub fn new(level: LogLevel, message: impl Into<String>) -> Self {
        Self {
            timestamp: now_utc(),
            level,
            message: message.into(),
        }
    }

    /// Creates an entry with an explicit timestamp.
    pub fn at(timestamp: DateTime<Utc>, level: LogLevel, message: impl Into<String>) -> Self {
        Self {
            timestamp,
            level,
            message: message.into(),
        }
    }

    /// Formats this entry exactly as it appears in `update.log` (no newline).
    pub fn format_line(&self) -> String {
        format_log_line(self.level, &self.message, self.timestamp)
    }
}

/// Formats one log line in the legacy processor `update.log` shape.
///
/// The result is `YYYY-MM-DD HH:MM:SS [LEVEL] message` without a trailing
/// newline. The level is left-justified to five characters, giving `[INFO ]`,
/// `[WARN ]`, `[ERROR]` and `[DEBUG]`.
pub fn format_log_line(level: LogLevel, message: &str, timestamp: DateTime<Utc>) -> String {
    let stamp = timestamp.format("%Y-%m-%d %H:%M:%S");
    format!("{stamp} [{:<5}] {message}", level.label())
}

/// Appends structured entries to the SCAS update log, one LF-terminated line
/// per entry. Missing parent directories are created.
pub fn append_update_log(path: impl AsRef<Path>, entries: &[LogEntry]) -> Result<(), ControlError> {
    let path = path.as_ref();
    ensure_log_parent(path)?;
    if entries.is_empty() {
        return Ok(());
    }
    let mut payload = String::new();
    for entry in entries {
        payload.push_str(&entry.format_line());
        payload.push('\n');
    }
    append_payload(path, &payload)
}

/// Appends preformatted lines to the SCAS update log, one LF-terminated line
/// per item. Missing parent directories are created.
pub fn append_update_log_lines(
    path: impl AsRef<Path>,
    lines: &[String],
) -> Result<(), ControlError> {
    let path = path.as_ref();
    ensure_log_parent(path)?;
    if lines.is_empty() {
        return Ok(());
    }
    let mut payload = String::new();
    for line in lines {
        payload.push_str(line);
        payload.push('\n');
    }
    append_payload(path, &payload)
}

fn ensure_log_parent(path: &Path) -> Result<(), ControlError> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|source| ControlError::CreateDir {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    Ok(())
}

fn append_payload(path: &Path, payload: &str) -> Result<(), ControlError> {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|source| ControlError::LogIo {
            path: path.to_path_buf(),
            source,
        })?;
    file.write_all(payload.as_bytes())
        .map_err(|source| ControlError::LogIo {
            path: path.to_path_buf(),
            source,
        })?;
    Ok(())
}

fn now_utc() -> DateTime<Utc> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = i64::try_from(duration.as_secs()).unwrap_or(i64::MAX);
    DateTime::<Utc>::from_timestamp(seconds, duration.subsec_nanos())
        .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).unwrap_or_default())
}
