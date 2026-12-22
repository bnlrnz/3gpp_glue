//! Supervisor registry database, migrations and session/credential/trash store
//! (S7-03).
//!
//! The supervisor control database lives at `<state_dir>/registry.sqlite`
//! (see [`SupervisorRegistry::path_for_state_dir`]). Its core schema comes from
//! [`glue_core::CORE_MIGRATIONS`] (version 1: `operations`, `events`,
//! `schema_migrations`). Supervisor migration version 2 adds the `sessions`
//! and `session_credentials` tables described in [`SUPERVISOR_SCHEMA_SQL`].
//! Opening applies both migration sets in ascending order, so new databases,
//! existing core-only databases and already-upgraded databases are handled
//! idempotently without touching existing operation or event rows.
//!
//! Connections are short-lived (`glue_core::db` enables WAL, foreign keys and
//! the busy timeout). Reads use read-only connections. Mutations use immediate
//! transactions and append their `session.*` event atomically.
//!
//! # Lifecycle transitions
//!
//! `sessions.state` moves through `stopped`, `starting`, `running`, `failed`
//! and `trashed`; `desired_state` is `running` or `stopped`. The registry
//! enforces:
//!
//! - creation starts in `stopped` with desired `running`;
//! - `mark_starting`: from `stopped` or `failed`, requires desired `running`,
//!   records a positive pid and optional process start id, clears previous
//!   failure/backoff/log-tail state, and increments `restart_count` when
//!   restarting from `failed`;
//! - `mark_running`: from `starting`, sets `last_health_at`;
//! - `record_health`: only while `running`, refreshes `last_health_at`;
//! - `mark_failed`: from `starting`, `running` or `failed`, clears process
//!   identity, stores bounded error/exit code and optional `next_restart_at`
//!   (only when desired `running`);
//! - `mark_stopped`: from `starting`, `running`, `failed` (or idempotently
//!   `stopped`), requires desired `stopped`, clears process identity and
//!   failure scheduling;
//! - `trash_session`: from any non-trashed state, clears process identity,
//!   sets state `trashed` and desired `stopped`, and records trash location;
//! - `purge_session`: only for `trashed` rows, deleting the row and cascading
//!   its credential hash.
//!
//! Trashed rows reject all other transitions and metadata/credential writes.
//! Event payloads never include credential hashes.

use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use chrono::{DateTime, SecondsFormat, Utc};
use glue_core::db::{self, DbError, Migration, MigrationError};
use glue_core::events::{self, Event, EventLog, EventsError, NewEvent, Severity};
use glue_core::ops::{Operation, OperationStore, OpsError};
use glue_core::task::{TaskError, TaskRunner};
use glue_core::CORE_MIGRATIONS;
use rusqlite::{params, Connection, Row, TransactionBehavior};
use serde_json::{json, Value};
use thiserror::Error;

use super::models::{
    bound_text, normalize_display_name, normalize_meeting_tags, validate_path_text,
    validate_process_start_id, CredentialHash, DesiredState, ModelError, NewSession, SessionRecord,
    SessionState, MAX_ERROR_BYTES, MAX_LOG_TAIL_BYTES,
};

/// Event source label used by supervisor registry and task runner rows.
pub const SUPERVISOR_SOURCE: &str = "meetings-supervisor";

/// Supervisor control database filename under a state directory.
pub const DEFAULT_REGISTRY_FILENAME: &str = "registry.sqlite";

/// SQL schema for supervisor session and credential tables (migration v2).
///
/// `sessions` stores immutable identity (`id`, `slug`, `folder_path`,
/// `socket_path`, `meeting_tags_json`, `created_at`) plus cached lifecycle,
/// routing and display state. Credential hashes live only in
/// `session_credentials` and cascade-delete on purge.
pub const SUPERVISOR_SCHEMA_SQL: &str = "\
CREATE TABLE IF NOT EXISTS sessions (
    id                TEXT PRIMARY KEY,
    slug              TEXT NOT NULL UNIQUE,
    folder_path       TEXT NOT NULL UNIQUE,
    socket_path       TEXT NOT NULL UNIQUE,
    state             TEXT NOT NULL
        CHECK (state IN ('stopped', 'starting', 'running', 'failed', 'trashed')),
    desired_state     TEXT NOT NULL
        CHECK (desired_state IN ('running', 'stopped')),
    pid               INTEGER,
    process_start_id  TEXT,
    started_at        TEXT,
    last_health_at    TEXT,
    last_exit_code    INTEGER,
    last_error        TEXT,
    log_tail          TEXT,
    restart_count     INTEGER NOT NULL DEFAULT 0 CHECK (restart_count >= 0),
    next_restart_at   TEXT,
    display_name      TEXT,
    meeting_tags_json TEXT NOT NULL,
    created_at        TEXT NOT NULL,
    updated_at        TEXT NOT NULL,
    trashed_at        TEXT,
    trash_path        TEXT,
    CHECK (
        (state IN ('starting', 'running') AND pid IS NOT NULL AND pid > 0)
        OR (state NOT IN ('starting', 'running') AND pid IS NULL)
    ),
    CHECK (
        (
            state = 'trashed'
            AND desired_state = 'stopped'
            AND trashed_at IS NOT NULL
            AND trash_path IS NOT NULL
            AND next_restart_at IS NULL
        )
        OR (
            state <> 'trashed'
            AND trashed_at IS NULL
            AND trash_path IS NULL
        )
    )
);

CREATE INDEX IF NOT EXISTS idx_sessions_state
    ON sessions(state);
CREATE INDEX IF NOT EXISTS idx_sessions_desired_state
    ON sessions(desired_state);
CREATE INDEX IF NOT EXISTS idx_sessions_trashed
    ON sessions(trashed_at);
CREATE INDEX IF NOT EXISTS idx_sessions_updated
    ON sessions(updated_at);

CREATE TABLE IF NOT EXISTS session_credentials (
    session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
    hash       TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
";

/// Supervisor role migrations, starting at version 2 (version 1 is core).
pub const SUPERVISOR_MIGRATIONS: &[Migration] = &[Migration {
    version: 2,
    name: "supervisor_sessions_credentials",
    sql: SUPERVISOR_SCHEMA_SQL,
}];

/// Returns the embedded supervisor migrations (version 2 and later).
pub fn supervisor_migrations() -> &'static [Migration] {
    SUPERVISOR_MIGRATIONS
}

const SESSION_COLUMNS: &str = "\
    id, slug, folder_path, socket_path, state, desired_state, pid, process_start_id,
    started_at, last_health_at, last_exit_code, last_error, log_tail, restart_count,
    next_restart_at, display_name, meeting_tags_json, created_at, updated_at,
    trashed_at, trash_path";

/// Typed errors from supervisor registry persistence and lifecycle updates.
#[derive(Debug, Error)]
pub enum RegistryError {
    #[error(transparent)]
    Db(#[from] DbError),

    #[error(transparent)]
    Migration(#[from] MigrationError),

    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error(transparent)]
    Events(#[from] EventsError),

    #[error(transparent)]
    Ops(#[from] OpsError),

    #[error(transparent)]
    Task(#[from] TaskError),

    #[error(transparent)]
    Validation(#[from] ModelError),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("failed to create directory {path}: {source}")]
    CreateDir {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("invalid registry database path: {path:?}")]
    InvalidPath { path: PathBuf },

    #[error("session {0} not found")]
    NotFound(String),

    #[error("duplicate session {field}")]
    Conflict { field: &'static str },

    #[error("session field {field} is immutable after creation")]
    ImmutableField { field: &'static str },

    #[error("session {id} cannot transition from {from} to {to}")]
    InvalidTransition {
        id: String,
        from: SessionState,
        to: SessionState,
    },

    #[error("session {id} is desired {desired}, expected {expected}")]
    UnexpectedDesiredState {
        id: String,
        desired: DesiredState,
        expected: DesiredState,
    },

    #[error("session {id} is trashed")]
    SessionTrashed { id: String },

    #[error("session {id} is already trashed")]
    AlreadyTrashed { id: String },

    #[error("session {id} must be trashed before purge (state is {state})")]
    NotTrashed { id: String, state: SessionState },
}

/// Supervisor registry store backed by `registry.sqlite`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupervisorRegistry {
    path: PathBuf,
}

impl SupervisorRegistry {
    /// Opens or creates the registry database and applies core + supervisor
    /// migrations in ascending order.
    ///
    /// Safe and idempotent on new databases, existing core-only databases and
    /// databases already upgraded to the supervisor schema.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, RegistryError> {
        let path = path.as_ref().to_path_buf();
        validate_registry_path(&path)?;
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).map_err(|source| RegistryError::CreateDir {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let mut conn = db::open(&path)?;
        apply_migrations(&mut conn)?;
        drop(conn);
        Ok(Self { path })
    }

    /// Registry database path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Registry database path under a supervisor state directory.
    pub fn path_for_state_dir(state_dir: impl AsRef<Path>) -> PathBuf {
        state_dir.as_ref().join(DEFAULT_REGISTRY_FILENAME)
    }

    /// Re-applies pending core + supervisor migrations on a short-lived
    /// writable connection (idempotent).
    pub fn migrate(&self) -> Result<(), RegistryError> {
        let mut conn = self.open_write()?;
        apply_migrations(&mut conn)
    }

    fn open_write(&self) -> Result<Connection, RegistryError> {
        Ok(db::open(&self.path)?)
    }

    fn open_read(&self) -> Result<Connection, RegistryError> {
        Ok(db::open_read_only(&self.path)?)
    }

    /// Opens the operation store over this registry database.
    pub fn operation_store(&self) -> Result<OperationStore, RegistryError> {
        Ok(OperationStore::open(&self.path)?)
    }

    /// Opens the event log over this registry database.
    pub fn event_log(&self) -> Result<EventLog, RegistryError> {
        Ok(EventLog::open(&self.path)?)
    }

    /// Appends one event to this registry database.
    pub fn append_event(&self, event: &NewEvent) -> Result<Event, RegistryError> {
        Ok(self.event_log()?.append(event)?)
    }

    /// Lists operations newest first, up to `limit`.
    pub fn list_operations(&self, limit: usize) -> Result<Vec<Operation>, RegistryError> {
        Ok(self.operation_store()?.list(limit)?)
    }

    /// Returns up to `limit` events with `id > after_id`, oldest first.
    pub fn list_events_after(
        &self,
        after_id: i64,
        limit: usize,
    ) -> Result<Vec<Event>, RegistryError> {
        Ok(self.event_log()?.list_after(after_id, limit)?)
    }

    /// Creates a session row, optional credential hash and `session.created`
    /// event atomically.
    ///
    /// Immutable identity fields are validated and checked for uniqueness
    /// before insertion. New sessions start in `stopped` with desired state
    /// `running`.
    pub fn create_session(
        &self,
        input: &NewSession,
        now: DateTime<Utc>,
    ) -> Result<SessionRecord, RegistryError> {
        let validated = input.validate()?;
        let folder_text = validate_path_text("folder_path", &validated.folder_path)?;
        let socket_text = validate_path_text("socket_path", &validated.socket_path)?;
        let now_text = format_ts(now);
        let tags_json = serde_json::to_string(&validated.meeting_tags)?;

        let mut conn = self.open_write()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        if exists(
            &tx,
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1)",
            &validated.id,
        )? {
            return Err(RegistryError::Conflict { field: "id" });
        }
        if exists(
            &tx,
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE slug = ?1)",
            &validated.slug,
        )? {
            return Err(RegistryError::Conflict { field: "slug" });
        }
        if exists(
            &tx,
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE folder_path = ?1)",
            &folder_text,
        )? {
            return Err(RegistryError::Conflict {
                field: "folder_path",
            });
        }
        if exists(
            &tx,
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE socket_path = ?1)",
            &socket_text,
        )? {
            return Err(RegistryError::Conflict {
                field: "socket_path",
            });
        }

        tx.execute(
            "INSERT INTO sessions
                (id, slug, folder_path, socket_path, state, desired_state,
                 display_name, meeting_tags_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, 'stopped', 'running', ?5, ?6, ?7, ?7)",
            params![
                validated.id,
                validated.slug,
                folder_text,
                socket_text,
                validated.display_name,
                tags_json,
                now_text
            ],
        )?;

        if let Some(hash) = &validated.credential_hash {
            tx.execute(
                "INSERT INTO session_credentials (session_id, hash, updated_at)
                 VALUES (?1, ?2, ?3)",
                params![validated.id, hash.as_str(), now_text],
            )?;
        }

        let payload = json!({
            "session_id": validated.id,
            "slug": validated.slug,
            "state": SessionState::Stopped.as_str(),
            "desired_state": DesiredState::Running.as_str(),
            "display_name": validated.display_name,
            "meeting_tags": validated.meeting_tags,
        });
        let event = new_session_event("session.created", Severity::Info, &validated.id, payload);
        events::insert_event(&tx, &event)?;

        let record = fetch_session(&tx, &validated.id)?
            .ok_or_else(|| RegistryError::NotFound(validated.id.clone()))?;
        tx.commit()?;
        Ok(record)
    }

    /// Fetches a session by id (including trashed rows).
    pub fn get_session(&self, id: &str) -> Result<Option<SessionRecord>, RegistryError> {
        let conn = self.open_read()?;
        fetch_session(&conn, id)
    }

    /// Fetches a session by public slug (including trashed rows).
    pub fn get_session_by_slug(&self, slug: &str) -> Result<Option<SessionRecord>, RegistryError> {
        let conn = self.open_read()?;
        fetch_session_by_slug(&conn, slug)
    }

    /// Fetches a routable (`starting`/`running`, non-trashed) session by slug
    /// for the public gateway.
    pub fn get_routable_session_by_slug(
        &self,
        slug: &str,
    ) -> Result<Option<SessionRecord>, RegistryError> {
        let conn = self.open_read()?;
        let sql = format!(
            "SELECT {SESSION_COLUMNS} FROM sessions
             WHERE slug = ?1 AND state IN ('starting', 'running') AND trashed_at IS NULL"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query_map(params![slug], row_to_session)?;
        match rows.next() {
            Some(row) => Ok(Some(row?)),
            None => Ok(None),
        }
    }

    /// Lists sessions in deterministic order (`created_at`, then `id`).
    ///
    /// Trashed rows are omitted unless `include_trashed` is true.
    pub fn list_sessions(
        &self,
        include_trashed: bool,
    ) -> Result<Vec<SessionRecord>, RegistryError> {
        let conn = self.open_read()?;
        let sql = if include_trashed {
            format!(
                "SELECT {SESSION_COLUMNS} FROM sessions
                 ORDER BY created_at ASC, id ASC"
            )
        } else {
            format!(
                "SELECT {SESSION_COLUMNS} FROM sessions
                 WHERE state <> 'trashed'
                 ORDER BY created_at ASC, id ASC"
            )
        };
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], row_to_session)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Lists routable sessions (`starting`/`running`, non-trashed) ordered by
    /// slug.
    pub fn list_routable_sessions(&self) -> Result<Vec<SessionRecord>, RegistryError> {
        let conn = self.open_read()?;
        let sql = format!(
            "SELECT {SESSION_COLUMNS} FROM sessions
             WHERE state IN ('starting', 'running') AND trashed_at IS NULL
             ORDER BY slug ASC, id ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], row_to_session)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Updates the editable display-name cache from portable config.
    pub fn update_display_cache(
        &self,
        id: &str,
        display_name: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<SessionRecord, RegistryError> {
        self.update_cached_metadata(id, display_name, None, now)
    }

    /// Synchronizes cached metadata from portable config while enforcing
    /// immutable meeting tags.
    ///
    /// `display_name` is updated when it differs from the cached value.
    /// `meeting_tags` is checked for equality; attempting to change tags after
    /// creation returns [`RegistryError::ImmutableField`].
    pub fn update_cached_metadata(
        &self,
        id: &str,
        display_name: Option<&str>,
        meeting_tags: Option<&[String]>,
        now: DateTime<Utc>,
    ) -> Result<SessionRecord, RegistryError> {
        let normalized_name = normalize_display_name(display_name)?;
        let normalized_tags = match meeting_tags {
            Some(tags) => Some(normalize_meeting_tags(tags)?),
            None => None,
        };

        let mut conn = self.open_write()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let record = require_session(&tx, id)?;
        if record.is_trashed() {
            return Err(RegistryError::SessionTrashed {
                id: record.id.clone(),
            });
        }
        if let Some(tags) = &normalized_tags {
            let current: Vec<String> = record.meeting_tags.clone();
            if *tags != current {
                return Err(RegistryError::ImmutableField {
                    field: "meeting_tags",
                });
            }
        }
        if record.display_name == normalized_name {
            return Ok(record);
        }

        let now_text = format_ts(now);
        tx.execute(
            "UPDATE sessions SET display_name = ?1, updated_at = ?2 WHERE id = ?3",
            params![normalized_name, now_text, id],
        )?;
        let payload = json!({
            "session_id": record.id,
            "slug": record.slug,
            "display_name": normalized_name,
        });
        let event = new_session_event(
            "session.metadata_updated",
            Severity::Info,
            &record.id,
            payload,
        );
        events::insert_event(&tx, &event)?;
        let updated = require_session(&tx, id)?;
        tx.commit()?;
        Ok(updated)
    }

    /// Changes the operator-desired state (no-op when unchanged).
    pub fn set_desired_state(
        &self,
        id: &str,
        desired: DesiredState,
        now: DateTime<Utc>,
    ) -> Result<SessionRecord, RegistryError> {
        let mut conn = self.open_write()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let record = require_session(&tx, id)?;
        if record.is_trashed() {
            return Err(RegistryError::SessionTrashed {
                id: record.id.clone(),
            });
        }
        if record.desired_state == desired {
            return Ok(record);
        }
        let now_text = format_ts(now);
        tx.execute(
            "UPDATE sessions
             SET desired_state = ?1,
                 next_restart_at = CASE WHEN ?1 = 'stopped' THEN NULL ELSE next_restart_at END,
                 updated_at = ?2
             WHERE id = ?3",
            params![desired.as_str(), now_text, id],
        )?;
        let payload = json!({
            "session_id": record.id,
            "slug": record.slug,
            "from": record.desired_state.as_str(),
            "desired_state": desired.as_str(),
        });
        let event = new_session_event(
            "session.desired_state_changed",
            Severity::Info,
            &record.id,
            payload,
        );
        events::insert_event(&tx, &event)?;
        let updated = require_session(&tx, id)?;
        tx.commit()?;
        Ok(updated)
    }

    /// Records a new process attempt and moves the session to `starting`.
    ///
    /// Allowed from `stopped` or `failed` while desired state is `running`.
    /// Restarting from `failed` increments `restart_count`.
    pub fn mark_starting(
        &self,
        id: &str,
        pid: i64,
        process_start_id: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<SessionRecord, RegistryError> {
        if pid <= 0 {
            return Err(RegistryError::Validation(ModelError::InvalidPid(pid)));
        }
        let process_start_id = validate_process_start_id(process_start_id)?;

        let mut conn = self.open_write()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let record = require_session(&tx, id)?;
        if record.is_trashed() {
            return Err(RegistryError::SessionTrashed {
                id: record.id.clone(),
            });
        }
        if record.desired_state != DesiredState::Running {
            return Err(RegistryError::UnexpectedDesiredState {
                id: record.id,
                desired: record.desired_state,
                expected: DesiredState::Running,
            });
        }
        if !matches!(record.state, SessionState::Stopped | SessionState::Failed) {
            return Err(RegistryError::InvalidTransition {
                id: record.id,
                from: record.state,
                to: SessionState::Starting,
            });
        }

        let restart_count = if record.state == SessionState::Failed {
            record.restart_count.saturating_add(1)
        } else {
            record.restart_count
        };
        let now_text = format_ts(now);
        tx.execute(
            "UPDATE sessions
             SET state = 'starting', pid = ?1, process_start_id = ?2,
                 started_at = ?3, last_health_at = NULL, last_exit_code = NULL,
                 last_error = NULL, log_tail = NULL, restart_count = ?4,
                 next_restart_at = NULL, updated_at = ?5
             WHERE id = ?6",
            params![pid, process_start_id, now_text, restart_count, now_text, id],
        )?;
        let payload = json!({
            "session_id": record.id,
            "slug": record.slug,
            "pid": pid,
            "restart_count": restart_count,
        });
        let event = new_session_event("session.starting", Severity::Info, &record.id, payload);
        events::insert_event(&tx, &event)?;
        let updated = require_session(&tx, id)?;
        tx.commit()?;
        Ok(updated)
    }

    /// Marks a `starting` session `running` and records a health timestamp.
    pub fn mark_running(
        &self,
        id: &str,
        now: DateTime<Utc>,
    ) -> Result<SessionRecord, RegistryError> {
        let mut conn = self.open_write()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let record = require_session(&tx, id)?;
        if record.is_trashed() {
            return Err(RegistryError::SessionTrashed {
                id: record.id.clone(),
            });
        }
        if record.state != SessionState::Starting {
            return Err(RegistryError::InvalidTransition {
                id: record.id,
                from: record.state,
                to: SessionState::Running,
            });
        }
        let now_text = format_ts(now);
        tx.execute(
            "UPDATE sessions
             SET state = 'running', last_health_at = ?1, last_error = NULL,
                 updated_at = ?2
             WHERE id = ?3",
            params![now_text, now_text, id],
        )?;
        let payload = json!({
            "session_id": record.id,
            "slug": record.slug,
            "pid": record.pid,
        });
        let event = new_session_event("session.running", Severity::Info, &record.id, payload);
        events::insert_event(&tx, &event)?;
        let updated = require_session(&tx, id)?;
        tx.commit()?;
        Ok(updated)
    }

    /// Refreshes `last_health_at` for a `running` session.
    pub fn record_health(
        &self,
        id: &str,
        now: DateTime<Utc>,
    ) -> Result<SessionRecord, RegistryError> {
        let mut conn = self.open_write()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let record = require_session(&tx, id)?;
        if record.is_trashed() {
            return Err(RegistryError::SessionTrashed {
                id: record.id.clone(),
            });
        }
        if record.state != SessionState::Running {
            return Err(RegistryError::InvalidTransition {
                id: record.id,
                from: record.state,
                to: SessionState::Running,
            });
        }
        let now_text = format_ts(now);
        tx.execute(
            "UPDATE sessions SET last_health_at = ?1, updated_at = ?1 WHERE id = ?2",
            params![now_text, id],
        )?;
        let updated = require_session(&tx, id)?;
        tx.commit()?;
        Ok(updated)
    }

    /// Marks a session `stopped` after a clean/requested stop.
    ///
    /// Requires desired state `stopped`; allowed from `starting`, `running`,
    /// `failed` or idempotently `stopped`. Clears process identity and
    /// failure scheduling, and stores the exit code.
    pub fn mark_stopped(
        &self,
        id: &str,
        exit_code: Option<i32>,
        now: DateTime<Utc>,
    ) -> Result<SessionRecord, RegistryError> {
        let mut conn = self.open_write()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let record = require_session(&tx, id)?;
        if record.is_trashed() {
            return Err(RegistryError::SessionTrashed {
                id: record.id.clone(),
            });
        }
        if record.desired_state != DesiredState::Stopped {
            return Err(RegistryError::UnexpectedDesiredState {
                id: record.id,
                desired: record.desired_state,
                expected: DesiredState::Stopped,
            });
        }
        if record.state == SessionState::Stopped {
            return Ok(record);
        }
        let now_text = format_ts(now);
        tx.execute(
            "UPDATE sessions
             SET state = 'stopped', pid = NULL, process_start_id = NULL,
                 last_exit_code = ?1, last_error = NULL, next_restart_at = NULL,
                 updated_at = ?2
             WHERE id = ?3",
            params![exit_code, now_text, id],
        )?;
        let payload = json!({
            "session_id": record.id,
            "slug": record.slug,
            "exit_code": exit_code,
        });
        let event = new_session_event("session.stopped", Severity::Info, &record.id, payload);
        events::insert_event(&tx, &event)?;
        let updated = require_session(&tx, id)?;
        tx.commit()?;
        Ok(updated)
    }

    /// Records a crash/start failure and moves the session to `failed`.
    ///
    /// Allowed from `starting`, `running` or `failed`. `error` is trimmed and
    /// bounded to [`MAX_ERROR_BYTES`]; `next_restart_at` is only accepted when
    /// desired state is `running`.
    pub fn mark_failed(
        &self,
        id: &str,
        exit_code: Option<i32>,
        error: &str,
        next_restart_at: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> Result<SessionRecord, RegistryError> {
        let bounded = bound_text(error.trim(), MAX_ERROR_BYTES);
        let stored_error = if bounded.is_empty() {
            None
        } else {
            Some(bounded)
        };
        let next_restart_text = next_restart_at.map(format_ts);

        let mut conn = self.open_write()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let record = require_session(&tx, id)?;
        if record.is_trashed() {
            return Err(RegistryError::SessionTrashed {
                id: record.id.clone(),
            });
        }
        if !matches!(
            record.state,
            SessionState::Starting | SessionState::Running | SessionState::Failed
        ) {
            return Err(RegistryError::InvalidTransition {
                id: record.id,
                from: record.state,
                to: SessionState::Failed,
            });
        }
        if next_restart_text.is_some() && record.desired_state != DesiredState::Running {
            return Err(RegistryError::UnexpectedDesiredState {
                id: record.id,
                desired: record.desired_state,
                expected: DesiredState::Running,
            });
        }

        let now_text = format_ts(now);
        tx.execute(
            "UPDATE sessions
             SET state = 'failed', pid = NULL, process_start_id = NULL,
                 last_exit_code = ?1, last_error = ?2, next_restart_at = ?3,
                 updated_at = ?4
             WHERE id = ?5",
            params![
                exit_code,
                stored_error.as_deref(),
                next_restart_text.as_deref(),
                now_text,
                id
            ],
        )?;
        let payload = json!({
            "session_id": record.id,
            "slug": record.slug,
            "exit_code": exit_code,
            "error": stored_error,
            "next_restart_at": next_restart_text,
        });
        let event = new_session_event("session.failed", Severity::Warning, &record.id, payload);
        events::insert_event(&tx, &event)?;
        let updated = require_session(&tx, id)?;
        tx.commit()?;
        Ok(updated)
    }

    /// Marks a session failed before any process was spawned (configuration
    /// preflight error or spawner failure). Allowed from `stopped` or `failed`
    /// without a pid; clears process identity and stores a bounded error.
    /// `next_restart_at` is only accepted while desired state is `running`.
    /// When `increment_restart` is true and the row was already `failed`,
    /// `restart_count` increases by one to account for the failed attempt.
    pub fn mark_failed_without_process(
        &self,
        id: &str,
        error: &str,
        next_restart_at: Option<DateTime<Utc>>,
        increment_restart: bool,
        now: DateTime<Utc>,
    ) -> Result<SessionRecord, RegistryError> {
        let bounded = bound_text(error.trim(), MAX_ERROR_BYTES);
        let stored_error = if bounded.is_empty() {
            None
        } else {
            Some(bounded)
        };
        let next_restart_text = next_restart_at.map(format_ts);

        let mut conn = self.open_write()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let record = require_session(&tx, id)?;
        if record.is_trashed() {
            return Err(RegistryError::SessionTrashed { id: record.id });
        }
        if !matches!(record.state, SessionState::Stopped | SessionState::Failed) {
            return Err(RegistryError::InvalidTransition {
                id: record.id,
                from: record.state,
                to: SessionState::Failed,
            });
        }
        if next_restart_text.is_some() && record.desired_state != DesiredState::Running {
            return Err(RegistryError::UnexpectedDesiredState {
                id: record.id,
                desired: record.desired_state,
                expected: DesiredState::Running,
            });
        }
        let restart_count = if increment_restart && record.state == SessionState::Failed {
            record.restart_count.saturating_add(1)
        } else {
            record.restart_count
        };
        let now_text = format_ts(now);
        tx.execute(
            "UPDATE sessions
             SET state = 'failed', pid = NULL, process_start_id = NULL,
                 last_exit_code = NULL, last_error = ?1, next_restart_at = ?2,
                 restart_count = ?3, updated_at = ?4
             WHERE id = ?5",
            params![
                stored_error.as_deref(),
                next_restart_text.as_deref(),
                restart_count,
                now_text,
                id
            ],
        )?;
        let payload = json!({
            "session_id": record.id,
            "slug": record.slug,
            "exit_code": null,
            "error": stored_error,
            "next_restart_at": next_restart_text,
        });
        let event = new_session_event("session.failed", Severity::Warning, &record.id, payload);
        events::insert_event(&tx, &event)?;
        let updated = require_session(&tx, id)?;
        tx.commit()?;
        Ok(updated)
    }

    /// Updates the bounded cached log tail for a non-trashed session.
    pub fn update_log_tail(
        &self,
        id: &str,
        log_tail: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<SessionRecord, RegistryError> {
        let stored = log_tail.map(|raw| bound_text(raw, MAX_LOG_TAIL_BYTES));
        let stored = stored.filter(|text| !text.is_empty());

        let mut conn = self.open_write()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let record = require_session(&tx, id)?;
        if record.is_trashed() {
            return Err(RegistryError::SessionTrashed {
                id: record.id.clone(),
            });
        }
        let now_text = format_ts(now);
        tx.execute(
            "UPDATE sessions SET log_tail = ?1, updated_at = ?2 WHERE id = ?3",
            params![stored, now_text, id],
        )?;
        let updated = require_session(&tx, id)?;
        tx.commit()?;
        Ok(updated)
    }

    /// Resets the persisted restart counter to zero.
    pub fn reset_restart_count(
        &self,
        id: &str,
        now: DateTime<Utc>,
    ) -> Result<SessionRecord, RegistryError> {
        let mut conn = self.open_write()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let record = require_session(&tx, id)?;
        if record.is_trashed() {
            return Err(RegistryError::SessionTrashed {
                id: record.id.clone(),
            });
        }
        let now_text = format_ts(now);
        tx.execute(
            "UPDATE sessions SET restart_count = 0, updated_at = ?1 WHERE id = ?2",
            params![now_text, id],
        )?;
        let updated = require_session(&tx, id)?;
        tx.commit()?;
        Ok(updated)
    }

    /// Stores or replaces a session credential hash.
    ///
    /// Records `session.credential_reset` without the hash. Trashed sessions
    /// reject credential resets.
    pub fn set_credential_hash(
        &self,
        session_id: &str,
        hash: &CredentialHash,
        now: DateTime<Utc>,
    ) -> Result<(), RegistryError> {
        let now_text = format_ts(now);
        let mut conn = self.open_write()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let record = require_session(&tx, session_id)?;
        if record.is_trashed() {
            return Err(RegistryError::SessionTrashed { id: record.id });
        }
        tx.execute(
            "INSERT INTO session_credentials (session_id, hash, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(session_id) DO UPDATE SET
                 hash = excluded.hash,
                 updated_at = excluded.updated_at",
            params![record.id, hash.as_str(), now_text],
        )?;
        let payload = json!({
            "session_id": record.id,
            "slug": record.slug,
        });
        let event = new_session_event(
            "session.credential_reset",
            Severity::Info,
            &record.id,
            payload,
        );
        events::insert_event(&tx, &event)?;
        tx.commit()?;
        Ok(())
    }

    /// Fetches one session's stored credential hash, if any.
    ///
    /// Returns [`RegistryError::NotFound`] when the session does not exist.
    pub fn get_credential_hash(
        &self,
        session_id: &str,
    ) -> Result<Option<CredentialHash>, RegistryError> {
        let conn = self.open_read()?;
        if fetch_session(&conn, session_id)?.is_none() {
            return Err(RegistryError::NotFound(session_id.to_owned()));
        }
        let mut stmt =
            conn.prepare("SELECT hash FROM session_credentials WHERE session_id = ?1")?;
        let mut rows = stmt.query_map(params![session_id], |row| row.get::<_, String>(0))?;
        match rows.next() {
            Some(row) => {
                let raw = row?;
                CredentialHash::new(raw)
                    .map(Some)
                    .map_err(RegistryError::Validation)
            }
            None => Ok(None),
        }
    }

    /// Fetches a non-trashed session's credential hash by public slug.
    ///
    /// Missing, trashed or credential-less sessions return `Ok(None)` so
    /// authentication failures do not distinguish unknown slugs.
    pub fn get_credential_hash_by_slug(
        &self,
        slug: &str,
    ) -> Result<Option<CredentialHash>, RegistryError> {
        let conn = self.open_read()?;
        let mut stmt = conn.prepare(
            "SELECT c.hash
             FROM session_credentials c
             JOIN sessions s ON s.id = c.session_id
             WHERE s.slug = ?1 AND s.state <> 'trashed'",
        )?;
        let mut rows = stmt.query_map(params![slug], |row| row.get::<_, String>(0))?;
        match rows.next() {
            Some(row) => {
                let raw = row?;
                CredentialHash::new(raw)
                    .map(Some)
                    .map_err(RegistryError::Validation)
            }
            None => Ok(None),
        }
    }

    /// Deletes a session's credential hash, returning whether a row existed.
    ///
    /// Records `session.credential_cleared` when a hash was removed.
    pub fn delete_credential_hash(&self, session_id: &str) -> Result<bool, RegistryError> {
        let mut conn = self.open_write()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let record = require_session(&tx, session_id)?;
        let changed = tx.execute(
            "DELETE FROM session_credentials WHERE session_id = ?1",
            params![session_id],
        )?;
        if changed > 0 {
            let payload = json!({
                "session_id": record.id,
                "slug": record.slug,
            });
            let event = new_session_event(
                "session.credential_cleared",
                Severity::Info,
                &record.id,
                payload,
            );
            events::insert_event(&tx, &event)?;
        }
        tx.commit()?;
        Ok(changed > 0)
    }

    /// Moves a session to the trashed state and records its trash location.
    ///
    /// Clears process identity and failure scheduling, sets desired state to
    /// `stopped`, excludes the session from routing, and records
    /// `session.trashed`. The folder filesystem move is S7-07's responsibility.
    pub fn trash_session(
        &self,
        id: &str,
        trash_path: &Path,
        now: DateTime<Utc>,
    ) -> Result<SessionRecord, RegistryError> {
        let trash_text = validate_path_text("trash_path", trash_path)?;

        let mut conn = self.open_write()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let record = require_session(&tx, id)?;
        if record.is_trashed() {
            return Err(RegistryError::AlreadyTrashed { id: record.id });
        }
        if trash_path == record.folder_path || trash_path == record.socket_path {
            return Err(RegistryError::Validation(ModelError::InvalidPath {
                field: "trash_path",
                reason: "must differ from the session folder and socket paths".to_owned(),
            }));
        }

        let now_text = format_ts(now);
        tx.execute(
            "UPDATE sessions
             SET state = 'trashed', desired_state = 'stopped', pid = NULL,
                 process_start_id = NULL, next_restart_at = NULL,
                 trashed_at = ?1, trash_path = ?2, updated_at = ?1
             WHERE id = ?3",
            params![now_text, trash_text, id],
        )?;
        let payload = json!({
            "session_id": record.id,
            "slug": record.slug,
        });
        let event = new_session_event("session.trashed", Severity::Info, &record.id, payload);
        events::insert_event(&tx, &event)?;
        let updated = require_session(&tx, id)?;
        tx.commit()?;
        Ok(updated)
    }

    /// Permanently removes a trashed session row and cascades its credential
    /// hash, recording `session.purged`.
    ///
    /// Active (non-trashed) sessions are rejected with
    /// [`RegistryError::NotTrashed`].
    pub fn purge_session(&self, id: &str) -> Result<SessionRecord, RegistryError> {
        let mut conn = self.open_write()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let record = require_session(&tx, id)?;
        if !record.is_trashed() {
            return Err(RegistryError::NotTrashed {
                id: record.id,
                state: record.state,
            });
        }
        tx.execute("DELETE FROM sessions WHERE id = ?1", params![id])?;
        let payload = json!({
            "session_id": record.id,
            "slug": record.slug,
        });
        let event = new_session_event("session.purged", Severity::Info, &record.id, payload);
        events::insert_event(&tx, &event)?;
        tx.commit()?;
        Ok(record)
    }
}

/// Creates the supervisor task runner over `state_dir/registry.sqlite` and
/// `state_dir/locks`, applying migrations and reconciling orphaned operations.
///
/// Uses event source [`SUPERVISOR_SOURCE`]. Active operations with no owner or
/// a dead owner are marked `interrupted` and receive an
/// `operation.interrupted` event before the runner is returned.
pub fn open_task_runner(
    state_dir: impl AsRef<Path>,
    max_concurrency: usize,
) -> Result<TaskRunner, RegistryError> {
    let state_dir = state_dir.as_ref();
    let db_path = SupervisorRegistry::path_for_state_dir(state_dir);
    SupervisorRegistry::open(&db_path)?;
    let lock_dir = state_dir.join("locks");
    let runner = TaskRunner::with_paths(&db_path, &lock_dir, SUPERVISOR_SOURCE, max_concurrency)?;
    let _ = runner.reconcile_startup()?;
    Ok(runner)
}

fn validate_registry_path(path: &Path) -> Result<(), RegistryError> {
    if path.as_os_str().is_empty() || path == Path::new(":memory:") || path.file_name().is_none() {
        return Err(RegistryError::InvalidPath {
            path: path.to_path_buf(),
        });
    }
    if let Ok(metadata) = fs::metadata(path) {
        if metadata.is_dir() {
            return Err(RegistryError::InvalidPath {
                path: path.to_path_buf(),
            });
        }
    }
    Ok(())
}

fn apply_migrations(conn: &mut Connection) -> Result<(), RegistryError> {
    let mut all = Vec::with_capacity(CORE_MIGRATIONS.len() + SUPERVISOR_MIGRATIONS.len());
    all.extend_from_slice(CORE_MIGRATIONS);
    all.extend_from_slice(SUPERVISOR_MIGRATIONS);
    db::run_migrations(conn, &all)?;
    Ok(())
}

fn format_ts(timestamp: DateTime<Utc>) -> String {
    timestamp.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn new_session_event(kind: &str, severity: Severity, session_id: &str, payload: Value) -> NewEvent {
    NewEvent::new(kind, SUPERVISOR_SOURCE, severity, payload).with_key(session_id)
}

fn exists(conn: &Connection, sql: &str, value: &str) -> Result<bool, RegistryError> {
    let found: i64 = conn.query_row(sql, params![value], |row| row.get(0))?;
    Ok(found != 0)
}

fn require_session(conn: &Connection, id: &str) -> Result<SessionRecord, RegistryError> {
    fetch_session(conn, id)?.ok_or_else(|| RegistryError::NotFound(id.to_owned()))
}

fn fetch_session(conn: &Connection, id: &str) -> Result<Option<SessionRecord>, RegistryError> {
    let sql = format!("SELECT {SESSION_COLUMNS} FROM sessions WHERE id = ?1");
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query_map(params![id], row_to_session)?;
    match rows.next() {
        Some(row) => Ok(Some(row?)),
        None => Ok(None),
    }
}

fn fetch_session_by_slug(
    conn: &Connection,
    slug: &str,
) -> Result<Option<SessionRecord>, RegistryError> {
    let sql = format!("SELECT {SESSION_COLUMNS} FROM sessions WHERE slug = ?1");
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query_map(params![slug], row_to_session)?;
    match rows.next() {
        Some(row) => Ok(Some(row?)),
        None => Ok(None),
    }
}

fn row_to_session(row: &Row<'_>) -> rusqlite::Result<SessionRecord> {
    let folder_path: String = row.get(2)?;
    let socket_path: String = row.get(3)?;
    let state = parse_state(4, row.get::<_, String>(4)?)?;
    let desired_state = parse_desired_state(5, row.get::<_, String>(5)?)?;
    let meeting_tags = parse_tags(16, row.get::<_, String>(16)?)?;
    let created_at = parse_ts(17, row.get::<_, String>(17)?)?;
    let updated_at = parse_ts(18, row.get::<_, String>(18)?)?;
    Ok(SessionRecord {
        id: row.get(0)?,
        slug: row.get(1)?,
        folder_path: PathBuf::from(folder_path),
        socket_path: PathBuf::from(socket_path),
        state,
        desired_state,
        pid: row.get(6)?,
        process_start_id: row.get(7)?,
        started_at: parse_optional_ts(8, row.get::<_, Option<String>>(8)?)?,
        last_health_at: parse_optional_ts(9, row.get::<_, Option<String>>(9)?)?,
        last_exit_code: row.get(10)?,
        last_error: row.get(11)?,
        log_tail: row.get(12)?,
        restart_count: row.get(13)?,
        next_restart_at: parse_optional_ts(14, row.get::<_, Option<String>>(14)?)?,
        display_name: row.get(15)?,
        meeting_tags,
        created_at,
        updated_at,
        trashed_at: parse_optional_ts(19, row.get::<_, Option<String>>(19)?)?,
        trash_path: row.get::<_, Option<String>>(20)?.map(PathBuf::from),
    })
}

fn parse_state(index: usize, raw: String) -> rusqlite::Result<SessionState> {
    SessionState::from_str(&raw).map_err(|message| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            message.into(),
        )
    })
}

fn parse_desired_state(index: usize, raw: String) -> rusqlite::Result<DesiredState> {
    DesiredState::from_str(&raw).map_err(|message| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            message.into(),
        )
    })
}

fn parse_tags(index: usize, raw: String) -> rusqlite::Result<Vec<String>> {
    serde_json::from_str(&raw).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

fn parse_ts(index: usize, raw: String) -> rusqlite::Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(&raw)
        .map(|timestamp| timestamp.with_timezone(&Utc))
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                index,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })
}

fn parse_optional_ts(index: usize, raw: Option<String>) -> rusqlite::Result<Option<DateTime<Utc>>> {
    match raw {
        Some(raw) => parse_ts(index, raw).map(Some),
        None => Ok(None),
    }
}
