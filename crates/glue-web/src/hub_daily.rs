//! Hub daily orchestrator, persisted daily state and change-only digest mail.
//!
//! The daily timer (or `glue daily`) runs every configured `schedule = "daily"`
//! job in deterministic config-map (lexicographic) order through
//! [`HubActions`], pulls peer/local events, builds the change digest and
//! sends mail only when the watchlist-relevant feed changed or a job failed.
//! Unchanged days stay silent.
//!
//! ## Persistence
//!
//! The latest [`DailyReport`] JSON and the daily aggregated-event cursor are
//! stored together in the Hub control database's `hub_meta` table (migration
//! version 3) in one immediate transaction. [`last_daily_report`] and
//! [`daily_event_cursor`] read them back. A missing row is `None`/`0`; a
//! malformed stored value is a [`DailyError::Store`] error, never silently
//! ignored.
//!
//! ## Digest relevance assumptions
//!
//! The Hub aggregate contains every Role event plus Hub `operation.*`
//! lifecycle events. A daily digest includes:
//!
//! * any non-`operation.*` event with severity `error`;
//! * `hub_notify::NEW_DOCUMENT_KINDS`, `SCAS_KINDS` and `SPEC_KINDS`;
//! * generated report kinds `scas.ais_report.succeeded`,
//!   `scas.report.succeeded` and `stats.run.completed`;
//! * synthetic `scas.new_document` events for new documents in succeeded
//!   SCAS job results and `job.failed` events for failed daily jobs.
//!
//! All `operation.*` lifecycle events (including failed operation rows) and
//! noisy success kinds such as `scas.update.succeeded`, `scas.ingest.succeeded`,
//! `scas.etsi.succeeded` and `specs.*` are excluded so an unchanged successful
//! daily run does not notify. HUB-09 will add legacy change kinds at their
//! emitting roles where missing.
//!
//! ## Mail rules and subject
//!
//! * No events and no failed jobs: no mail; the cursor still advances over the
//!   non-relevant aggregate rows seen.
//! * Job failures always notify with a `job.failed` event and error summary,
//!   even when a watchlist `kinds` restriction would otherwise exclude them.
//!   Subject is `"new documents"` when new documents also changed, otherwise
//!   `"daily run failed"`.
//! * A non-empty watchlist (`specs`, `scas` or `kinds`) filters the changes
//!   section and mail decision with [`hub_notify::matches_watchlist`]; error
//!   events are never filtered out. Matching new document kinds use subject
//!   `"new documents"`, other matching changes use `"changes"`.
//! * An empty watchlist mails every relevant event: `"new documents"` for new
//!   document kinds, otherwise `"changes"`.
//! * `send_digest`/the sender seam returning `Ok(false)` (disabled or no
//!   recipients) is not an error and advances the cursor. An error is stored
//!   bounded in `mail_error`, does not advance the cursor so the next run
//!   retries the same events, and makes [`DailyReport::report_ok`] false.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use glue_core::config::{Config, HubJob, HubJobType, HubNotifyConfig, HubSchedule};
use glue_core::db::{self, DbError};
use glue_core::events::Severity;
use glue_core::ops::OperationStatus;
use rusqlite::{params, Connection, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::hub::{AggregatedEvent, EventQuery, HubError, HubRuntime};
use crate::hub_actions::{
    scas_new_documents, HubActions, HubActionsError, MAX_ERROR_BYTES, MAX_OUTPUT_TAIL_BYTES,
};
use crate::hub_notify::{
    self, error_summary, event_subject_from_payload, format_digest, format_events,
    matches_watchlist, DigestEvent, DigestResult, NotifyError, WatchEvent, NEW_DOCUMENT_KINDS,
    SCAS_KINDS, SPEC_KINDS,
};

/// `hub_meta` key storing the latest [`DailyReport`] JSON.
pub const DAILY_REPORT_META_KEY: &str = "daily_report";

/// `hub_meta` key storing the daily aggregated-event cursor (decimal i64).
pub const DAILY_EVENT_CURSOR_META_KEY: &str = "daily_event_cursor";

/// Maximum aggregated events read per query batch while scanning after the
/// daily cursor.
pub const DAILY_EVENT_BATCH_LIMIT: usize = 1000;

/// Maximum bytes retained from a job result in [`DailyJobResult::output`].
pub const MAX_DAILY_OUTPUT_BYTES: usize = MAX_OUTPUT_TAIL_BYTES;

/// Maximum bytes retained for bounded error fields.
pub const MAX_DAILY_ERROR_BYTES: usize = MAX_ERROR_BYTES;

/// Generated report event kinds that always make the digest relevant.
const REPORT_EVENT_KINDS: &[&str] = &[
    "scas.ais_report.succeeded",
    "scas.report.succeeded",
    "stats.run.completed",
];

const MAX_EVENT_TITLE_BYTES: usize = 1024;
const MAX_EVENT_DETAIL_BYTES: usize = 4096;

/// Errors from opening, running or reading Hub daily state.
#[derive(Debug, Error)]
pub enum DailyError {
    #[error("Hub configuration is missing the [hub] section")]
    MissingHubConfig,

    #[error(transparent)]
    Hub(#[from] HubError),

    #[error(transparent)]
    Actions(#[from] HubActionsError),

    #[error(transparent)]
    Db(#[from] DbError),

    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("corrupt Hub daily state `{key}`: {detail}")]
    Store { key: &'static str, detail: String },
}

/// One configured daily job result inside a [`DailyReport`].
///
/// `status` is `"ok"`, `"failed"` or `"busy"`. `output` is the bounded result
/// tail (always serialized, default `""`); `new_documents` is always
/// serialized (default `[]`). Optional fields are omitted when `None`.
/// Example JSON:
///
/// ```json
/// {
///   "name": "scas_update",
///   "status": "ok",
///   "started": "2026-12-23T12:00:00.123Z",
///   "finished": "2026-12-23T12:00:01.456Z",
///   "duration_s": 1.33,
///   "output": "{\"zips\":[]}",
///   "new_documents": ["33511-k00"]
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DailyJobResult {
    pub name: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_s: Option<f64>,
    #[serde(default)]
    pub output: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub new_documents: Vec<String>,
}

/// Result of one daily orchestration run.
///
/// `ran_at` is UTC RFC 3339 with second precision (`2026-12-23T12:00:00Z`).
/// `results`/`events`/`pull_errors`/`notified`/`failed`/`event_cursor` defaults
/// keep older/partial JSON parseable; `subject` and `mail_error` are omitted
/// when `None`. Example JSON:
///
/// ```json
/// {
///   "ran_at": "2026-12-23T12:00:00Z",
///   "results": [],
///   "notified": false,
///   "failed": false,
///   "events": [],
///   "pull_errors": [],
///   "event_cursor": 0
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DailyReport {
    pub ran_at: String,
    #[serde(default)]
    pub results: Vec<DailyJobResult>,
    #[serde(default)]
    pub notified: bool,
    #[serde(default)]
    pub failed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mail_error: Option<String>,
    #[serde(default)]
    pub events: Vec<DigestEvent>,
    #[serde(default)]
    pub pull_errors: Vec<String>,
    #[serde(default)]
    pub event_cursor: i64,
}

impl DailyReport {
    /// True when the run has no failed jobs and no digest mail error.
    ///
    /// Busy jobs and pull errors do not make the run unsuccessful.
    pub fn report_ok(&self) -> bool {
        !self.failed
            && self.mail_error.is_none()
            && !self.results.iter().any(|result| result.status == "failed")
    }
}

/// Returns configured `schedule = "daily"` jobs in deterministic config-map
/// (lexicographic name) order. Manual jobs are skipped. Returns empty when
/// `[hub]` is not configured.
pub fn daily_jobs(config: &Config) -> Vec<(&str, &HubJob)> {
    let Some(hub) = config.hub.as_ref() else {
        return Vec::new();
    };
    hub.jobs
        .iter()
        .filter(|(_, job)| job.schedule == HubSchedule::Daily)
        .map(|(name, job)| (name.as_str(), job))
        .collect()
}

/// Runs the daily orchestrator with the current UTC clock and real SMTP
/// digest sender.
pub fn run_daily(config: &Config, runtime: Arc<HubRuntime>) -> Result<DailyReport, DailyError> {
    run_daily_with(
        config,
        runtime,
        crate::hub::now_utc(),
        hub_notify::send_digest,
    )
}

/// Runs the daily orchestrator with an injected UTC clock and digest sender.
///
/// `now` is used for `ran_at`, fallback timeline timestamps and synthetic
/// event timestamps. `sender` receives the notify config, plain-text body and
/// subject; `Ok(true)` means sent, `Ok(false)` means disabled/no recipients and
/// `Err` is recorded in `mail_error` without advancing the cursor.
pub fn run_daily_with<F>(
    config: &Config,
    runtime: Arc<HubRuntime>,
    now: DateTime<Utc>,
    mut sender: F,
) -> Result<DailyReport, DailyError>
where
    F: FnMut(&HubNotifyConfig, &str, Option<&str>) -> Result<bool, NotifyError>,
{
    let hub = config.hub.as_ref().ok_or(DailyError::MissingHubConfig)?;
    let actions = HubActions::new(config, Arc::clone(&runtime))?;
    let previous_cursor = daily_event_cursor(&runtime)?;

    let mut results: Vec<DailyJobResult> = Vec::new();
    for (name, job) in daily_jobs(config) {
        results.push(run_daily_job(&actions, name, job, now)?);
    }

    let pull_summary = runtime.pull_all();
    let pull_errors: Vec<String> = pull_summary.errors.into_iter().map(bound_error).collect();

    let mut scan_cursor = previous_cursor;
    let mut max_seen_id = previous_cursor;
    let mut aggregated: Vec<AggregatedEvent> = Vec::new();
    loop {
        let batch = runtime.query_events(&EventQuery {
            after_id: Some(scan_cursor),
            limit: DAILY_EVENT_BATCH_LIMIT,
            ..EventQuery::default()
        })?;
        if batch.is_empty() {
            break;
        }
        let batch_len = batch.len();
        let mut batch_max = scan_cursor;
        for event in batch {
            if event.id > batch_max {
                batch_max = event.id;
            }
            if is_digest_relevant(&event.kind, event.severity) {
                aggregated.push(event);
            }
        }
        if batch_max > scan_cursor {
            scan_cursor = batch_max;
        }
        if batch_max > max_seen_id {
            max_seen_id = batch_max;
        }
        if batch_len < DAILY_EVENT_BATCH_LIMIT {
            break;
        }
    }

    let mut events: Vec<DigestEvent> = Vec::new();
    let mut watch_events: Vec<WatchEvent> = Vec::new();
    for event in &aggregated {
        let (digest, watch) = digest_event_from_aggregated(event);
        events.push(digest);
        watch_events.push(watch);
    }

    let synthetic_created_at = format_ts_millis(now);
    for result in &results {
        let created_at = result
            .finished
            .clone()
            .unwrap_or_else(|| synthetic_created_at.clone());
        for doc_id in &result.new_documents {
            events.push(DigestEvent {
                kind: "scas.new_document".to_owned(),
                severity: Severity::Info,
                title: format!("New SCAS document {doc_id}"),
                detail: String::new(),
                created_at: created_at.clone(),
            });
            watch_events.push(WatchEvent {
                kind: "scas.new_document".to_owned(),
                severity: Severity::Info,
                subject: Some(doc_id.clone()),
            });
        }
        if result.status == "failed" {
            let detail = result
                .error
                .as_deref()
                .map(error_summary)
                .unwrap_or_default();
            events.push(DigestEvent {
                kind: "job.failed".to_owned(),
                severity: Severity::Error,
                title: format!("Job {} failed", result.name),
                detail,
                created_at,
            });
            watch_events.push(WatchEvent {
                kind: "job.failed".to_owned(),
                severity: Severity::Error,
                subject: None,
            });
        }
    }

    let watchlist = &hub.watchlist;
    let watchlist_active =
        !watchlist.specs.is_empty() || !watchlist.scas.is_empty() || !watchlist.kinds.is_empty();
    let mail_events: Vec<DigestEvent> = events
        .iter()
        .zip(watch_events.iter())
        .filter(|(digest, watch)| {
            if !watchlist_active {
                return true;
            }
            matches_watchlist(watchlist, watch)
                || digest.severity == Severity::Error
                || watch.severity == Severity::Error
        })
        .map(|(digest, _)| digest.clone())
        .collect();

    let failed = results.iter().any(|result| result.status == "failed");
    let new_docs_changed = results
        .iter()
        .any(|result| !result.new_documents.is_empty())
        || events
            .iter()
            .any(|event| NEW_DOCUMENT_KINDS.contains(&event.kind.as_str()));
    let mail_has_new_documents = mail_events
        .iter()
        .any(|event| NEW_DOCUMENT_KINDS.contains(&event.kind.as_str()));

    let subject = if failed {
        if new_docs_changed {
            Some("new documents".to_owned())
        } else {
            Some("daily run failed".to_owned())
        }
    } else if mail_has_new_documents {
        Some("new documents".to_owned())
    } else if watchlist_active {
        if mail_events.is_empty() {
            None
        } else {
            Some("changes".to_owned())
        }
    } else if mail_events.is_empty() {
        None
    } else if new_docs_changed {
        Some("new documents".to_owned())
    } else {
        Some("changes".to_owned())
    };

    let mut notified = false;
    let mut mail_error: Option<String> = None;
    if let Some(subject) = subject.as_deref() {
        let digest_results: Vec<DigestResult> = results
            .iter()
            .map(|result| DigestResult {
                name: result.name.clone(),
                status: result.status.clone(),
                duration_s: result.duration_s,
                error: result.error.clone(),
                new_documents: result.new_documents.clone(),
                divergence: None,
            })
            .collect();
        let mut body = format_digest(&digest_results);
        if !mail_events.is_empty() {
            body.push_str("\n\nChanges:\n");
            body.push_str(&format_events(&mail_events));
        }
        match sender(&hub.notify, &body, Some(subject)) {
            Ok(true) => notified = true,
            Ok(false) => {}
            Err(error) => mail_error = Some(bound_error(error.to_string())),
        }
    }

    let event_cursor = if mail_error.is_none() {
        max_seen_id
    } else {
        previous_cursor
    };
    let report = DailyReport {
        ran_at: format_ts_seconds(now),
        results,
        notified,
        failed,
        subject,
        mail_error,
        events,
        pull_errors,
        event_cursor,
    };
    persist_daily_state(&runtime, &report, now)?;
    Ok(report)
}

/// Reads the latest persisted daily report.
///
/// A missing row returns `Ok(None)`; malformed stored JSON returns a typed
/// [`DailyError::Store`] error.
pub fn last_daily_report(runtime: &HubRuntime) -> Result<Option<DailyReport>, DailyError> {
    let conn = db::open_read_only(runtime.db_path())?;
    read_report(&conn)
}

/// Reads the persisted daily aggregated-event cursor (`0` when not recorded).
///
/// A malformed or negative stored value returns [`DailyError::Store`].
pub fn daily_event_cursor(runtime: &HubRuntime) -> Result<i64, DailyError> {
    let conn = db::open_read_only(runtime.db_path())?;
    read_cursor(&conn)
}

fn run_daily_job(
    actions: &HubActions,
    name: &str,
    job: &HubJob,
    now: DateTime<Utc>,
) -> Result<DailyJobResult, DailyError> {
    let operation = match actions.submit_job(name, "daily") {
        Ok(operation) => operation,
        Err(HubActionsError::Busy { .. }) => {
            return Ok(DailyJobResult {
                name: name.to_owned(),
                status: "busy".to_owned(),
                started: None,
                finished: None,
                duration_s: None,
                output: String::new(),
                error: Some(bound_error(format!("job {name} is busy"))),
                new_documents: Vec::new(),
            });
        }
        Err(error) => return Err(DailyError::Actions(error)),
    };

    let timeout = Duration::from_secs(job.timeout.saturating_add(5));
    let finished = actions.wait(operation.id, timeout)?;
    let started_dt = finished
        .as_ref()
        .and_then(|operation| operation.started_at.or(Some(operation.created_at)))
        .unwrap_or(now);
    let finished_dt = finished
        .as_ref()
        .and_then(|operation| operation.finished_at)
        .unwrap_or(now);
    let started = Some(format_ts_millis(started_dt));
    let finished_at = Some(format_ts_millis(finished_dt));
    let duration_s = Some(round_duration_ms(
        finished_dt
            .signed_duration_since(started_dt)
            .num_milliseconds()
            .max(0),
    ));

    if let Some(operation) = finished
        .as_ref()
        .filter(|operation| operation.status == OperationStatus::Succeeded)
    {
        let raw_result = operation.result.clone().unwrap_or_default();
        let new_documents = if matches!(job.kind, HubJobType::Scas) {
            scas_new_documents(&raw_result)
        } else {
            Vec::new()
        };
        return Ok(DailyJobResult {
            name: name.to_owned(),
            status: "ok".to_owned(),
            started,
            finished: finished_at,
            duration_s,
            output: tail_bytes(&raw_result, MAX_DAILY_OUTPUT_BYTES),
            error: None,
            new_documents,
        });
    }

    let error = finished
        .as_ref()
        .and_then(|operation| operation.error.as_deref())
        .filter(|error| !error.trim().is_empty())
        .map(|error| bound_error(error.to_owned()))
        .unwrap_or_else(|| format!("job {name} timed out waiting for completion"));
    Ok(DailyJobResult {
        name: name.to_owned(),
        status: "failed".to_owned(),
        started,
        finished: finished_at,
        duration_s,
        output: String::new(),
        error: Some(error),
        new_documents: Vec::new(),
    })
}

fn is_digest_relevant(kind: &str, severity: Severity) -> bool {
    if kind.starts_with("operation.") {
        return false;
    }
    if severity == Severity::Error {
        return true;
    }
    NEW_DOCUMENT_KINDS.contains(&kind)
        || SCAS_KINDS.contains(&kind)
        || SPEC_KINDS.contains(&kind)
        || REPORT_EVENT_KINDS.contains(&kind)
}

fn digest_event_from_aggregated(event: &AggregatedEvent) -> (DigestEvent, WatchEvent) {
    let title = payload_string(&event.payload, "title")
        .filter(|title| !title.trim().is_empty())
        .map(|title| bound_head(title, MAX_EVENT_TITLE_BYTES))
        .unwrap_or_else(|| event.kind.clone());
    let detail = payload_string(&event.payload, "detail")
        .map(|detail| bound_head(detail, MAX_EVENT_DETAIL_BYTES))
        .unwrap_or_default();
    let digest = DigestEvent {
        kind: event.kind.clone(),
        severity: event.severity,
        title,
        detail,
        created_at: format_ts_millis(event.created_at),
    };
    let watch = WatchEvent {
        kind: event.kind.clone(),
        severity: event.severity,
        subject: event_subject_from_payload(&event.payload),
    };
    (digest, watch)
}

fn payload_string<'a>(payload: &'a Value, field: &str) -> Option<&'a str> {
    payload.get(field).and_then(Value::as_str)
}

fn persist_daily_state(
    runtime: &HubRuntime,
    report: &DailyReport,
    updated_at: DateTime<Utc>,
) -> Result<(), DailyError> {
    let report_json = serde_json::to_string(report)?;
    let updated_at = format_ts_millis(updated_at);
    let mut conn = db::open(runtime.db_path())?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    upsert_meta(&tx, DAILY_REPORT_META_KEY, &report_json, &updated_at)?;
    upsert_meta(
        &tx,
        DAILY_EVENT_CURSOR_META_KEY,
        &report.event_cursor.to_string(),
        &updated_at,
    )?;
    tx.commit()?;
    Ok(())
}

fn upsert_meta(
    conn: &Connection,
    key: &str,
    value: &str,
    updated_at: &str,
) -> Result<(), DailyError> {
    conn.execute(
        "INSERT INTO hub_meta (key, value, updated_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(key) DO UPDATE SET
            value = excluded.value,
            updated_at = excluded.updated_at",
        params![key, value, updated_at],
    )?;
    Ok(())
}

fn read_meta(conn: &Connection, key: &str) -> Result<Option<String>, DailyError> {
    let mut stmt = conn.prepare("SELECT value FROM hub_meta WHERE key = ?1")?;
    let mut rows = stmt.query(params![key])?;
    match rows.next()? {
        Some(row) => Ok(Some(row.get(0)?)),
        None => Ok(None),
    }
}

fn read_report(conn: &Connection) -> Result<Option<DailyReport>, DailyError> {
    let Some(raw) = read_meta(conn, DAILY_REPORT_META_KEY)? else {
        return Ok(None);
    };
    serde_json::from_str::<DailyReport>(&raw)
        .map(Some)
        .map_err(|error| DailyError::Store {
            key: DAILY_REPORT_META_KEY,
            detail: error.to_string(),
        })
}

fn read_cursor(conn: &Connection) -> Result<i64, DailyError> {
    let Some(raw) = read_meta(conn, DAILY_EVENT_CURSOR_META_KEY)? else {
        return Ok(0);
    };
    let cursor = raw
        .trim()
        .parse::<i64>()
        .map_err(|error| DailyError::Store {
            key: DAILY_EVENT_CURSOR_META_KEY,
            detail: error.to_string(),
        })?;
    if cursor < 0 {
        return Err(DailyError::Store {
            key: DAILY_EVENT_CURSOR_META_KEY,
            detail: format!("cursor must not be negative: {cursor}"),
        });
    }
    Ok(cursor)
}

fn round_duration_ms(milliseconds: i64) -> f64 {
    let seconds = milliseconds as f64 / 1000.0;
    (seconds * 100.0).round() / 100.0
}

fn format_ts_millis(timestamp: DateTime<Utc>) -> String {
    timestamp.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn format_ts_seconds(timestamp: DateTime<Utc>) -> String {
    timestamp.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn bound_head(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

fn bound_error(mut text: String) -> String {
    if text.len() <= MAX_DAILY_ERROR_BYTES {
        return text;
    }
    let limit = MAX_DAILY_ERROR_BYTES.saturating_sub(3);
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str("...");
    text
}

fn tail_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut start = text.len() - max_bytes;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_owned()
}
