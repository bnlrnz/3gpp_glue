//! Hub durable event aggregation and its bounded task runner.
//!
//! The Hub owns a single control database at
//! `<state_dir>/operations.db`. Migration version 1 (`CORE_MIGRATIONS`) holds
//! Hub operations and Hub's own append-only event log; migration version 2
//! (`HUB_MIGRATIONS`) adds the rebuildable aggregate (`hub_events`) and the
//! durable per-source cursors (`peer_cursors`); migration version 3 adds the
//! small key/value `hub_meta` table used for durable Hub state such as the
//! latest daily report and daily event cursor.
//!
//! Each role exposes its own event log through
//! `GET /internal/v1/events` on its internal Unix socket. The Hub pulls events
//! from the local Hub log and from each configured peer socket, copying one
//! batch plus the advanced cursor atomically so an outage never loses or
//! duplicates events.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, SecondsFormat, Utc};
use glue_core::config::Config;
use glue_core::db::{self, DbError, Migration, MigrationError};
use glue_core::events::{Event, EventsError, Severity};
use glue_core::ops::{Operation, OperationStore, OpsError};
use glue_core::task::{SubmitOutcome, TaskError, TaskRunner, DEFAULT_DB_FILENAME};
use rusqlite::{
    params, params_from_iter, types::Value as SqlValue, Connection, Row, TransactionBehavior,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use thiserror::Error;

use glue_core::ops::CORE_MIGRATIONS;

/// Event source name used for the Hub's own operation/event log.
pub const HUB_SOURCE: &str = "hub";

/// Event kind used by the internal dummy-operation endpoint.
pub const DUMMY_OPERATION_KIND: &str = "dummy";

/// Batch size used when pulling events from one source.
pub const PULL_BATCH_LIMIT: usize = 100;

/// Timeout applied to one internal peer HTTP request.
pub const PEER_HTTP_TIMEOUT: Duration = Duration::from_secs(2);

/// Default number of aggregated events returned by the public feed.
pub const DEFAULT_EVENT_LIMIT: usize = 50;

/// Maximum number of aggregated events returned by the public feed.
pub const MAX_EVENT_LIMIT: usize = 200;

/// Default limit for internal role event answers.
pub const DEFAULT_INTERNAL_EVENT_LIMIT: usize = 100;

/// Maximum limit for internal role event answers.
pub const MAX_INTERNAL_EVENT_LIMIT: usize = 500;

/// Default limit for operation listings.
pub const DEFAULT_OPERATION_LIMIT: usize = 50;

/// Maximum limit for operation listings.
pub const MAX_OPERATION_LIMIT: usize = 200;

/// Hub worker pool size. Dummy and Hub-owned operations stay bounded.
const HUB_TASK_CONCURRENCY: usize = 2;

/// Maximum peer HTTP response size accepted by the puller (8 MiB).
const MAX_PEER_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// Hub-only schema migrations (versions 2 and 3), applied over
/// `CORE_MIGRATIONS`.
pub const HUB_MIGRATIONS: &[Migration] = &[
    Migration {
        version: 2,
        name: "hub_event_aggregate",
        sql: "
        CREATE TABLE IF NOT EXISTS hub_events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            source TEXT NOT NULL,
            source_event_id INTEGER NOT NULL,
            kind TEXT NOT NULL,
            severity TEXT NOT NULL,
            key TEXT,
            payload TEXT NOT NULL,
            operation_id INTEGER,
            created_at TEXT NOT NULL,
            ingested_at TEXT NOT NULL,
            UNIQUE(source, source_event_id)
        );
        CREATE INDEX IF NOT EXISTS idx_hub_events_source
            ON hub_events(source);
        CREATE INDEX IF NOT EXISTS idx_hub_events_kind
            ON hub_events(kind);
        CREATE INDEX IF NOT EXISTS idx_hub_events_severity
            ON hub_events(severity);
        CREATE INDEX IF NOT EXISTS idx_hub_events_created
            ON hub_events(created_at);

        CREATE TABLE IF NOT EXISTS peer_cursors (
            source TEXT PRIMARY KEY,
            last_event_id INTEGER NOT NULL DEFAULT 0,
            updated_at TEXT NOT NULL,
            last_error TEXT
        );
    ",
    },
    Migration {
        version: 3,
        name: "hub_meta",
        sql: "
        CREATE TABLE IF NOT EXISTS hub_meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
    ",
    },
];

/// Errors from Hub runtime initialization, aggregation and queries.
#[derive(Debug, Error)]
pub enum HubError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),

    #[error(transparent)]
    Db(#[from] DbError),

    #[error(transparent)]
    Migration(#[from] MigrationError),

    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error(transparent)]
    Task(#[from] TaskError),

    #[error(transparent)]
    Events(#[from] EventsError),

    #[error(transparent)]
    Ops(#[from] OpsError),

    #[error("invalid Hub input: {0}")]
    InvalidInput(String),
}

/// One event in the Hub's rebuildable aggregate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AggregatedEvent {
    /// Monotonic aggregate cursor id.
    pub id: i64,
    /// Source/role name (`hub` for the Hub's own log, peer key otherwise).
    pub source: String,
    /// Event id inside the source role's own event log.
    pub source_event_id: i64,
    pub kind: String,
    pub severity: Severity,
    pub key: Option<String>,
    pub payload: Value,
    pub operation_id: Option<i64>,
    pub created_at: DateTime<Utc>,
    pub ingested_at: DateTime<Utc>,
}

/// Filter and paging inputs for [`HubRuntime::query_events`].
///
/// Ordering is deterministic: when `after_id` is present events are ordered
/// oldest first (`id ASC`) for cursor polling; otherwise newest first
/// (`id DESC`). `before_id` further bounds the result in either mode.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventQuery {
    pub after_id: Option<i64>,
    pub before_id: Option<i64>,
    pub source: Option<String>,
    pub kind: Option<String>,
    pub severity: Option<String>,
    pub search: Option<String>,
    /// Inclusive lower bound on `created_at` (RFC 3339 UTC).
    pub date_from: Option<String>,
    /// Exclusive upper bound on `created_at` (RFC 3339 UTC).
    pub date_to: Option<String>,
    pub limit: usize,
    pub offset: usize,
}

/// New rows/cursor outcome for one source during a pull.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourcePullSummary {
    pub source: String,
    /// Events fetched from the source in this pull.
    pub fetched: usize,
    /// New rows inserted into `hub_events`.
    pub inserted: usize,
    /// Durable cursor after the pull (unchanged on error).
    pub cursor: i64,
    /// Number of committed batches applied in this pull.
    pub batches: usize,
    /// Error message when this source failed; omitted on success.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Summary returned by [`HubRuntime::pull_all`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullSummary {
    /// Total new aggregate rows inserted across all sources.
    pub pulled: usize,
    /// Per-source results in pull order (local `hub` first, peers sorted).
    pub sources: Vec<SourcePullSummary>,
    /// Human-readable error list (`"<source>: <message>"`); empty on success.
    pub errors: Vec<String>,
}

/// Request body for the internal dummy-operation endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DummyOperationRequest {
    #[serde(default = "default_dummy_resource")]
    pub resource: String,
    #[serde(default)]
    pub fail: bool,
}

fn default_dummy_resource() -> String {
    "dummy".to_owned()
}

impl Default for DummyOperationRequest {
    fn default() -> Self {
        Self {
            resource: default_dummy_resource(),
            fail: false,
        }
    }
}

/// Validates a dummy-operation resource label.
pub fn validate_dummy_resource(resource: &str) -> Result<(), String> {
    if resource.is_empty() {
        return Err("resource must not be empty".to_owned());
    }
    if resource.len() > 64 {
        return Err("resource must be at most 64 characters".to_owned());
    }
    let mut chars = resource.chars();
    let Some(first) = chars.next() else {
        return Err("resource must not be empty".to_owned());
    };
    if !(first.is_ascii_alphanumeric() || first == '_' || first == '-') {
        return Err("resource must start with an ASCII letter, digit, `_` or `-`".to_owned());
    }
    if !chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || ch == '.') {
        return Err("resource must contain only ASCII letters, digits, `.`, `_` or `-`".to_owned());
    }
    Ok(())
}

/// Hub runtime: task runner, local log, peer sockets and aggregate queries.
pub struct HubRuntime {
    state_dir: PathBuf,
    db_path: PathBuf,
    peers: BTreeMap<String, PathBuf>,
    runner: TaskRunner,
    pull_timeout: Duration,
    pull_lock: Mutex<()>,
}

impl fmt::Debug for HubRuntime {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HubRuntime")
            .field("state_dir", &self.state_dir)
            .field("db_path", &self.db_path)
            .field("source", &HUB_SOURCE)
            .field("peers", &self.peers.keys().collect::<Vec<_>>())
            .field("pull_timeout", &self.pull_timeout)
            .finish_non_exhaustive()
    }
}

impl HubRuntime {
    /// Opens the Hub runtime from a validated Hub configuration.
    ///
    /// Applies the combined core + Hub migrations, starts the bounded task
    /// runner and reconciles operations orphaned by a previous process.
    pub fn from_config(config: &Config) -> Result<Self, HubError> {
        let peers = config
            .hub
            .as_ref()
            .map(|hub| hub.peers.clone())
            .unwrap_or_default();
        Self::open(&config.state_dir, peers)
    }

    /// Opens a Hub runtime for `state_dir` with explicit peer sockets.
    pub fn open(
        state_dir: impl AsRef<Path>,
        peers: BTreeMap<String, PathBuf>,
    ) -> Result<Self, HubError> {
        let state_dir = state_dir.as_ref().to_path_buf();
        fs::create_dir_all(&state_dir)?;
        let db_path = state_dir.join(DEFAULT_DB_FILENAME);

        apply_hub_migrations(&db_path)?;

        let runner = TaskRunner::new(&state_dir, HUB_SOURCE, HUB_TASK_CONCURRENCY)?;
        runner.reconcile_startup()?;

        Ok(Self {
            state_dir,
            db_path,
            peers,
            runner,
            pull_timeout: PEER_HTTP_TIMEOUT,
            pull_lock: Mutex::new(()),
        })
    }

    /// Hub state directory.
    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// Hub control database path (`<state_dir>/operations.db`).
    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    /// Configured peer sockets keyed by source name.
    pub fn peers(&self) -> &BTreeMap<String, PathBuf> {
        &self.peers
    }

    /// Override the per-peer HTTP timeout (used by tests/embedding).
    pub fn set_pull_timeout(&mut self, timeout: Duration) {
        self.pull_timeout = timeout;
    }

    /// The Hub's bounded task runner.
    pub fn runner(&self) -> &TaskRunner {
        &self.runner
    }

    /// Local operation store accessor.
    pub fn operations(&self) -> &OperationStore {
        self.runner.ops()
    }

    /// Submits a `dummy` operation through the Hub task runner.
    pub fn submit_dummy(&self, request: &DummyOperationRequest) -> Result<SubmitOutcome, HubError> {
        validate_dummy_resource(&request.resource).map_err(HubError::InvalidInput)?;
        let resource = request.resource.clone();
        let fail = request.fail;
        let params_json = json!({
            "resource": request.resource,
            "fail": request.fail,
        })
        .to_string();
        let outcome = self.runner.submit(
            DUMMY_OPERATION_KIND,
            Some(&resource),
            Some(&params_json),
            Some("hub-internal"),
            move || {
                if fail {
                    Err("requested failure".to_owned())
                } else {
                    Ok(Some(json!({"ok": true}).to_string()))
                }
            },
        )?;
        Ok(outcome)
    }

    /// Lists Hub operations newest first, up to `limit`.
    pub fn list_operations(&self, limit: usize) -> Result<Vec<Operation>, HubError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        Ok(self.runner.ops().list(limit)?)
    }

    /// Returns the durable cursor for a source (`0` when not yet recorded).
    pub fn cursor(&self, source: &str) -> Result<i64, HubError> {
        let conn = db::open_read_only(&self.db_path)?;
        read_cursor(&conn, source)
    }

    /// Returns the last recorded pull error for a source, if any.
    pub fn last_error(&self, source: &str) -> Result<Option<String>, HubError> {
        let conn = db::open_read_only(&self.db_path)?;
        let mut stmt = conn.prepare("SELECT last_error FROM peer_cursors WHERE source = ?1")?;
        let mut rows = stmt.query(params![source])?;
        match rows.next()? {
            Some(row) => Ok(row.get::<_, Option<String>>(0)?),
            None => Ok(None),
        }
    }

    /// Alias for [`HubRuntime::query_events`] matching the aggregate feed API.
    pub fn list_events(&self, query: &EventQuery) -> Result<Vec<AggregatedEvent>, HubError> {
        self.query_events(query)
    }

    /// Queries aggregated events with deterministic ordering and filters.
    pub fn query_events(&self, query: &EventQuery) -> Result<Vec<AggregatedEvent>, HubError> {
        if query.limit == 0 {
            return Ok(Vec::new());
        }
        let conn = db::open_read_only(&self.db_path)?;
        let mut sql = String::from(
            "SELECT id, source, source_event_id, kind, severity, key, payload,
                    operation_id, created_at, ingested_at
             FROM hub_events",
        );
        let (clauses, mut params_vec) = event_filter_clauses(query);
        if !clauses.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&clauses.join(" AND "));
        }
        if query.after_id.is_some() {
            sql.push_str(" ORDER BY id ASC");
        } else {
            sql.push_str(" ORDER BY id DESC");
        }
        sql.push_str(" LIMIT ? OFFSET ?");
        params_vec.push(SqlValue::Integer(
            i64::try_from(query.limit).unwrap_or(i64::MAX),
        ));
        params_vec.push(SqlValue::Integer(
            i64::try_from(query.offset).unwrap_or(i64::MAX),
        ));

        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params_vec), row_to_aggregated)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Counts aggregated events matching `query`'s filters.
    ///
    /// Cursor bounds (`after_id`/`before_id`) and all filters are applied;
    /// `limit` and `offset` are ignored.
    pub fn count_events(&self, query: &EventQuery) -> Result<usize, HubError> {
        let conn = db::open_read_only(&self.db_path)?;
        let mut sql = String::from("SELECT COUNT(*) FROM hub_events");
        let (clauses, params_vec) = event_filter_clauses(query);
        if !clauses.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&clauses.join(" AND "));
        }
        let mut stmt = conn.prepare(&sql)?;
        let count: i64 = stmt.query_row(params_from_iter(params_vec), |row| row.get(0))?;
        Ok(usize::try_from(count).unwrap_or_default())
    }

    /// Pulls events from the local Hub log and every configured peer.
    ///
    /// Per-source failures are recorded in the returned summary and in
    /// `peer_cursors.last_error`; the cursor is not advanced on failure and
    /// other sources still get pulled. The returned summary always reflects
    /// HTTP 200 semantics for the internal pull endpoint.
    pub fn pull_all(&self) -> PullSummary {
        let _guard = self
            .pull_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut summary = PullSummary {
            pulled: 0,
            sources: Vec::new(),
            errors: Vec::new(),
        };

        let local = self.pull_source(HUB_SOURCE, None);
        if let Some(error) = &local.error {
            summary.errors.push(format!("{}: {error}", local.source));
        }
        summary.pulled += local.inserted;
        summary.sources.push(local);

        for (source, socket) in &self.peers {
            let result = self.pull_source(source, Some(socket));
            if let Some(error) = &result.error {
                summary.errors.push(format!("{}: {error}", result.source));
            }
            summary.pulled += result.inserted;
            summary.sources.push(result);
        }
        summary
    }

    fn pull_source(&self, source: &str, peer_socket: Option<&Path>) -> SourcePullSummary {
        let mut result = SourcePullSummary {
            source: source.to_owned(),
            fetched: 0,
            inserted: 0,
            cursor: 0,
            batches: 0,
            error: None,
        };
        let cursor = match self.cursor(source) {
            Ok(cursor) => cursor,
            Err(error) => {
                let message = format!("could not read cursor: {error}");
                let _ = self.write_source_state(source, 0, Some(&message));
                result.error = Some(message);
                return result;
            }
        };
        let mut cursor = cursor;
        result.cursor = cursor;

        loop {
            let batch: Result<Vec<Event>, String> = match peer_socket {
                None => self
                    .runner
                    .events()
                    .list_after(cursor, PULL_BATCH_LIMIT)
                    .map_err(|error| error.to_string()),
                Some(socket) => self
                    .fetch_peer_events(socket, cursor, PULL_BATCH_LIMIT)
                    .map_err(|error| error.to_string()),
            };
            let events = match batch {
                Ok(events) => events,
                Err(message) => {
                    self.record_source_error(&mut result, cursor, message);
                    return result;
                }
            };
            if events.is_empty() {
                if let Err(error) = self.write_source_state(source, cursor, None) {
                    self.record_source_error(&mut result, cursor, error.to_string());
                    return result;
                }
                result.cursor = cursor;
                return result;
            }

            let max_id = events.iter().map(|event| event.id).max().unwrap_or(cursor);
            if max_id <= cursor {
                let message =
                    format!("source returned non-advancing event id {max_id} at cursor {cursor}");
                self.record_source_error(&mut result, cursor, message);
                return result;
            }
            let batch_len = events.len();
            match self.commit_batch(source, max_id, &events) {
                Ok(inserted) => {
                    result.fetched += batch_len;
                    result.inserted += inserted;
                    result.batches += 1;
                    result.cursor = max_id;
                    result.error = None;
                    cursor = max_id;
                    if batch_len < PULL_BATCH_LIMIT {
                        return result;
                    }
                }
                Err(error) => {
                    self.record_source_error(&mut result, cursor, error.to_string());
                    return result;
                }
            }
        }
    }

    fn record_source_error(&self, result: &mut SourcePullSummary, cursor: i64, message: String) {
        let _ = self.write_source_state(&result.source, cursor, Some(&message));
        result.cursor = cursor;
        result.error = Some(message);
    }

    fn write_source_state(
        &self,
        source: &str,
        cursor: i64,
        last_error: Option<&str>,
    ) -> Result<(), HubError> {
        let mut conn = db::open(&self.db_path)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        upsert_cursor(&tx, source, cursor, last_error)?;
        tx.commit()?;
        Ok(())
    }

    /// Inserts one batch and advances the source cursor in one transaction.
    fn commit_batch(&self, source: &str, max_id: i64, events: &[Event]) -> Result<usize, HubError> {
        let mut conn = db::open(&self.db_path)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let ingested_at = format_ts(now_utc());
        let mut inserted = 0_usize;
        for event in events {
            let payload = serde_json::to_string(&event.payload)?;
            let created_at = format_ts(event.created_at);
            let changed = tx.execute(
                "INSERT OR IGNORE INTO hub_events
                    (source, source_event_id, kind, severity, key, payload,
                     operation_id, created_at, ingested_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    source,
                    event.id,
                    event.kind,
                    event.severity.as_str(),
                    event.key,
                    payload,
                    event.operation_id,
                    created_at,
                    ingested_at
                ],
            )?;
            inserted += changed;
        }
        upsert_cursor(&tx, source, max_id, None)?;
        tx.commit()?;
        Ok(inserted)
    }

    fn fetch_peer_events(
        &self,
        socket: &Path,
        after: i64,
        limit: usize,
    ) -> Result<Vec<Event>, String> {
        fetch_peer_events(socket, after, limit, self.pull_timeout)
    }
}

fn event_filter_clauses(query: &EventQuery) -> (Vec<&'static str>, Vec<SqlValue>) {
    let mut clauses: Vec<&'static str> = Vec::new();
    let mut params_vec: Vec<SqlValue> = Vec::new();
    if let Some(after_id) = query.after_id {
        clauses.push("id > ?");
        params_vec.push(SqlValue::Integer(after_id));
    }
    if let Some(before_id) = query.before_id {
        clauses.push("id < ?");
        params_vec.push(SqlValue::Integer(before_id));
    }
    if let Some(source) = query.source.as_deref().filter(|v| !v.trim().is_empty()) {
        clauses.push("source = ?");
        params_vec.push(SqlValue::Text(source.to_owned()));
    }
    if let Some(kind) = query.kind.as_deref().filter(|v| !v.trim().is_empty()) {
        clauses.push("kind = ?");
        params_vec.push(SqlValue::Text(kind.to_owned()));
    }
    if let Some(severity) = query.severity.as_deref().filter(|v| !v.trim().is_empty()) {
        clauses.push("severity = ?");
        params_vec.push(SqlValue::Text(severity.to_owned()));
    }
    if let Some(search) = query.search.as_deref().filter(|v| !v.trim().is_empty()) {
        clauses.push(
            "(instr(lower(kind), lower(?)) > 0
              OR instr(lower(COALESCE(key, '')), lower(?)) > 0
              OR instr(lower(payload), lower(?)) > 0
              OR instr(lower(source), lower(?)) > 0)",
        );
        for _ in 0..4 {
            params_vec.push(SqlValue::Text(search.to_owned()));
        }
    }
    if let Some(date_from) = query
        .date_from
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        clauses.push("created_at >= ?");
        params_vec.push(SqlValue::Text(date_from.to_owned()));
    }
    if let Some(date_to) = query
        .date_to
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        clauses.push("created_at < ?");
        params_vec.push(SqlValue::Text(date_to.to_owned()));
    }
    (clauses, params_vec)
}

fn apply_hub_migrations(db_path: &Path) -> Result<(), HubError> {
    let mut conn = db::open(db_path)?;
    let mut migrations = CORE_MIGRATIONS.to_vec();
    migrations.extend_from_slice(HUB_MIGRATIONS);
    db::run_migrations(&mut conn, &migrations)?;
    Ok(())
}

fn read_cursor(conn: &Connection, source: &str) -> Result<i64, HubError> {
    let mut stmt = conn.prepare("SELECT last_event_id FROM peer_cursors WHERE source = ?1")?;
    let mut rows = stmt.query(params![source])?;
    match rows.next()? {
        Some(row) => Ok(row.get(0)?),
        None => Ok(0),
    }
}

fn upsert_cursor(
    conn: &Connection,
    source: &str,
    cursor: i64,
    last_error: Option<&str>,
) -> Result<(), HubError> {
    let updated_at = format_ts(now_utc());
    conn.execute(
        "INSERT INTO peer_cursors (source, last_event_id, updated_at, last_error)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(source) DO UPDATE SET
            last_event_id = excluded.last_event_id,
            updated_at = excluded.updated_at,
            last_error = excluded.last_error",
        params![source, cursor, updated_at, last_error],
    )?;
    Ok(())
}

fn format_ts(timestamp: DateTime<Utc>) -> String {
    timestamp.to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub(crate) fn now_utc() -> DateTime<Utc> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = i64::try_from(duration.as_secs()).unwrap_or(i64::MAX);
    DateTime::<Utc>::from_timestamp(seconds, duration.subsec_nanos())
        .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).expect("unix epoch is valid"))
}

fn parse_ts(raw: &str) -> Result<DateTime<Utc>, chrono::ParseError> {
    DateTime::parse_from_rfc3339(raw).map(|timestamp| timestamp.with_timezone(&Utc))
}

fn row_to_aggregated(row: &Row<'_>) -> rusqlite::Result<AggregatedEvent> {
    let severity_raw: String = row.get(4)?;
    let severity = Severity::from_str(&severity_raw).map_err(|message| {
        rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, message.into())
    })?;
    let payload_raw: String = row.get(6)?;
    let payload: Value = serde_json::from_str(&payload_raw).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(6, rusqlite::types::Type::Text, Box::new(error))
    })?;
    let created_raw: String = row.get(8)?;
    let created_at = parse_ts(&created_raw).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(8, rusqlite::types::Type::Text, Box::new(error))
    })?;
    let ingested_raw: String = row.get(9)?;
    let ingested_at = parse_ts(&ingested_raw).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(9, rusqlite::types::Type::Text, Box::new(error))
    })?;
    Ok(AggregatedEvent {
        id: row.get(0)?,
        source: row.get(1)?,
        source_event_id: row.get(2)?,
        kind: row.get(3)?,
        severity,
        key: row.get(5)?,
        payload,
        operation_id: row.get(7)?,
        created_at,
        ingested_at,
    })
}

/// Raw HTTP/1.1 GET against a peer's internal Unix socket.
fn fetch_peer_events(
    socket: &Path,
    after: i64,
    limit: usize,
    timeout: Duration,
) -> Result<Vec<Event>, String> {
    let mut stream = UnixStream::connect(socket)
        .map_err(|error| format!("connect {}: {error}", socket.display()))?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|error| format!("set write timeout: {error}"))?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|error| format!("set read timeout: {error}"))?;

    let request = format!(
        "GET /internal/v1/events?after={after}&limit={limit} HTTP/1.1\r\n\
         Host: localhost\r\n\
         Accept: application/json\r\n\
         Connection: close\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|error| format!("write {}: {error}", socket.display()))?;
    stream
        .flush()
        .map_err(|error| format!("flush {}: {error}", socket.display()))?;

    let mut raw = Vec::new();
    let mut buffer = [0_u8; 8192];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                if raw.len() + read > MAX_PEER_RESPONSE_BYTES {
                    return Err(format!(
                        "response from {} exceeds {MAX_PEER_RESPONSE_BYTES} bytes",
                        socket.display()
                    ));
                }
                raw.extend_from_slice(&buffer[..read]);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Err(format!(
                    "request to {} timed out after {} ms",
                    socket.display(),
                    timeout.as_millis()
                ));
            }
            Err(error) => {
                return Err(format!("read {}: {error}", socket.display()));
            }
        }
    }

    let response = parse_peer_response(&raw)?;
    let parsed: PeerEventsResponse = serde_json::from_slice(&response)
        .map_err(|error| format!("invalid events JSON from {}: {error}", socket.display()))?;
    Ok(parsed.events)
}

#[derive(Debug, Deserialize)]
struct PeerEventsResponse {
    events: Vec<Event>,
}

fn parse_peer_response(raw: &[u8]) -> Result<Vec<u8>, String> {
    let header_end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| "malformed HTTP response: missing header terminator".to_owned())?;
    let head = std::str::from_utf8(&raw[..header_end])
        .map_err(|_| "malformed HTTP response headers".to_owned())?;
    let mut lines = head.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| "malformed HTTP response: missing status line".to_owned())?;
    let mut status_parts = status_line.split_whitespace();
    let _version = status_parts
        .next()
        .ok_or_else(|| "malformed HTTP status line".to_owned())?;
    let status_code = status_parts
        .next()
        .ok_or_else(|| "malformed HTTP status line".to_owned())?
        .parse::<u16>()
        .map_err(|_| format!("malformed HTTP status code in {status_line:?}"))?;
    if status_code != 200 {
        return Err(format!("peer returned HTTP {status_code} (expected 200)"));
    }

    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        match name.trim().to_ascii_lowercase().as_str() {
            "content-length" => {
                content_length = Some(
                    value
                        .trim()
                        .parse::<usize>()
                        .map_err(|_| format!("invalid Content-Length {value:?}"))?,
                );
            }
            "transfer-encoding" if value.to_ascii_lowercase().contains("chunked") => {
                chunked = true;
            }
            _ => {}
        }
    }

    let body = &raw[header_end + 4..];
    let decoded = if chunked {
        decode_chunked(body)?
    } else if let Some(length) = content_length {
        if length > MAX_PEER_RESPONSE_BYTES {
            return Err(format!("response body of {length} bytes exceeds limit"));
        }
        if body.len() < length {
            return Err(format!(
                "truncated response body: expected {length} bytes, got {}",
                body.len()
            ));
        }
        body[..length].to_vec()
    } else {
        body.to_vec()
    };
    if decoded.len() > MAX_PEER_RESPONSE_BYTES {
        return Err("response body exceeds size limit".to_owned());
    }
    Ok(decoded)
}

fn decode_chunked(mut data: &[u8]) -> Result<Vec<u8>, String> {
    let mut output = Vec::new();
    loop {
        let line_end = data
            .windows(2)
            .position(|window| window == b"\r\n")
            .ok_or_else(|| "malformed chunked response: missing size line".to_owned())?;
        let size_line = std::str::from_utf8(&data[..line_end])
            .map_err(|_| "malformed chunked response size line".to_owned())?;
        let size_text = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|_| format!("invalid chunk size {size_text:?}"))?;
        data = &data[line_end + 2..];
        if size == 0 {
            break;
        }
        if data.len() < size + 2 {
            return Err("truncated chunked response body".to_owned());
        }
        if output.len() + size > MAX_PEER_RESPONSE_BYTES {
            return Err("chunked response body exceeds size limit".to_owned());
        }
        output.extend_from_slice(&data[..size]);
        if &data[size..size + 2] != b"\r\n" {
            return Err("malformed chunked response: missing chunk terminator".to_owned());
        }
        data = &data[size + 2..];
    }
    Ok(output)
}

/// Convenience shared handle for handlers.
pub type SharedHubRuntime = Arc<HubRuntime>;
