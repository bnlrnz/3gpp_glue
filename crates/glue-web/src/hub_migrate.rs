//! Migration of a legacy 3GPP Hub state directory into the Hub control
//! database.
//!
//! Legacy Hub state stores its change feed in `<state>/feed.sqlite` (table
//! `events`) and the last daily summary in `<state>/daily.json`. Migration
//! reads those files read-only, copies historical feed rows into the new Hub
//! aggregate table `hub_events` under `legacy-<legacy-source>` source labels
//! (preserving payload fields and deriving title/detail/subject/url for the
//! new feed read model), and imports the last daily report into `hub_meta`.
//! Legacy job/action JSON files are intentionally not resumed.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, SecondsFormat, Utc};
use glue_core::config::{Config, Role};
use glue_core::db;
use glue_core::migrate::{
    require_source_dir, require_source_file, verify_sqlite_integrity, MigrateError,
};
use glue_core::ops::CORE_MIGRATIONS;
use glue_core::task::DEFAULT_DB_FILENAME;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use thiserror::Error;

use crate::hub::HUB_MIGRATIONS;
use crate::hub_daily::{
    DailyJobResult, DailyReport, DAILY_EVENT_CURSOR_META_KEY, DAILY_REPORT_META_KEY,
};
use crate::hub_notify::DigestEvent;

/// Options for [`migrate_hub`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubMigrationOptions {
    /// Legacy Hub state directory (containing `feed.sqlite` / `daily.json`).
    pub source_root: PathBuf,
    /// Explicit legacy feed database; defaults to `<source_root>/feed.sqlite`.
    pub source_feed: Option<PathBuf>,
    /// Explicit legacy daily JSON; defaults to `<source_root>/daily.json`.
    pub source_daily: Option<PathBuf>,
    pub dry_run: bool,
    pub overwrite: bool,
    pub now: Option<DateTime<Utc>>,
}

impl HubMigrationOptions {
    pub fn with_source_root(source_root: impl Into<PathBuf>) -> Self {
        Self {
            source_root: source_root.into(),
            source_feed: None,
            source_daily: None,
            dry_run: false,
            overwrite: false,
            now: None,
        }
    }
}

/// Typed errors from Hub state migration.
#[derive(Debug, Error)]
pub enum HubMigrateError {
    #[error(transparent)]
    Migrate(#[from] MigrateError),

    #[error(transparent)]
    Db(#[from] glue_core::db::DbError),

    #[error(transparent)]
    Migration(#[from] glue_core::db::MigrationError),

    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),

    #[error(transparent)]
    Json(#[from] serde_json::Error),

    #[error("Hub migration validation failed: {0}")]
    Validation(String),
}

/// Summary of legacy feed migration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyFeedMigration {
    pub source: PathBuf,
    /// Legacy rows read from `feed.sqlite`.
    pub legacy_events: u64,
    /// Rows inserted (or, in a dry run, that would be inserted).
    pub imported_events: u64,
    /// Rows already present in the target aggregate.
    pub already_present: u64,
    /// Rows skipped because their `created_at` was not RFC 3339.
    pub invalid_events: u64,
}

/// Summary of legacy daily report migration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyDailyMigration {
    pub source: PathBuf,
    pub ran_at: String,
    pub results: u64,
    /// True only when the report was written to `hub_meta`.
    pub applied: bool,
    /// True when an existing target daily report was kept because overwrite
    /// was not requested.
    pub skipped_existing: bool,
}

/// Serializable result of a Hub state migration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubMigrationReport {
    pub role: String,
    pub dry_run: bool,
    pub source_root: PathBuf,
    pub feed: Option<LegacyFeedMigration>,
    pub daily: Option<LegacyDailyMigration>,
    /// New `daily_event_cursor` value when migration initialized/updated it.
    pub daily_event_cursor: Option<i64>,
    pub warnings: Vec<String>,
}

struct MappedEvent {
    source: String,
    source_event_id: i64,
    kind: String,
    severity: &'static str,
    key: Option<String>,
    payload_json: String,
    created_at: String,
}

fn current_utc() -> DateTime<Utc> {
    let duration = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = i64::try_from(duration.as_secs()).unwrap_or(i64::MAX);
    DateTime::<Utc>::from_timestamp(seconds, duration.subsec_nanos())
        .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).expect("unix epoch is valid"))
}

fn format_ts(timestamp: DateTime<Utc>) -> String {
    timestamp.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn normalize_severity(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "error" | "fatal" | "critical" => "error",
        "warn" | "warning" => "warning",
        _ => "info",
    }
}

fn legacy_source_label(raw: &str) -> String {
    let trimmed = raw.trim();
    let mut label = String::from("legacy-");
    if trimmed.is_empty() {
        label.push_str("hub");
        return label;
    }
    for ch in trimmed.chars().take(64) {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            label.push(ch);
        } else {
            label.push('-');
        }
    }
    label
}

fn enrich_payload(
    raw_payload: &str,
    title: &str,
    detail: &str,
    subject: &str,
    url: &str,
    legacy_source: &str,
) -> String {
    let parsed: Value = serde_json::from_str(raw_payload).unwrap_or_else(|_| {
        if raw_payload.trim().is_empty() {
            json!({})
        } else {
            json!({ "legacy_payload": raw_payload })
        }
    });
    let mut object = match parsed {
        Value::Object(map) => map,
        other => {
            let mut map = Map::new();
            map.insert("legacy_payload".to_owned(), other);
            map
        }
    };
    for (key, value) in [
        ("title", title),
        ("detail", detail),
        ("subject", subject),
        ("url", url),
    ] {
        if !value.is_empty() {
            object.insert(key.to_owned(), Value::String(value.to_owned()));
        }
    }
    if !legacy_source.trim().is_empty() {
        object.insert(
            "legacy_source".to_owned(),
            Value::String(legacy_source.to_owned()),
        );
    }
    Value::Object(object).to_string()
}

fn read_legacy_feed(
    path: &Path,
    warnings: &mut Vec<String>,
) -> Result<(Vec<MappedEvent>, u64), HubMigrateError> {
    require_source_file(path)?;
    verify_sqlite_integrity(path)?;
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    let mut statement = conn.prepare(
        "SELECT id, kind, source, severity, title, detail, subject, url, payload, key, created_at
         FROM events ORDER BY id ASC",
    )?;
    let mut rows = statement.query([])?;
    let mut events = Vec::new();
    let mut invalid = 0_u64;
    while let Some(row) = rows.next()? {
        let legacy_id: i64 = row.get(0)?;
        let kind: String = row.get(1)?;
        let source: String = row.get(2)?;
        let severity_raw: String = row.get(3)?;
        let title: String = row.get(4)?;
        let detail: String = row.get(5)?;
        let subject: String = row.get(6)?;
        let url: String = row.get(7)?;
        let payload_raw: String = row.get(8)?;
        let key: String = row.get(9)?;
        let created_raw: String = row.get(10)?;
        let created_at = match DateTime::parse_from_rfc3339(&created_raw) {
            Ok(parsed) => format_ts(parsed.with_timezone(&Utc)),
            Err(_) => {
                invalid += 1;
                continue;
            }
        };
        events.push(MappedEvent {
            source: legacy_source_label(&source),
            source_event_id: legacy_id,
            kind,
            severity: normalize_severity(&severity_raw),
            key: (!key.is_empty()).then_some(key),
            payload_json: enrich_payload(&payload_raw, &title, &detail, &subject, &url, &source),
            created_at,
        });
    }
    if invalid > 0 {
        warnings.push(format!(
            "legacy Hub feed: skipped {invalid} row(s) with invalid created_at timestamps"
        ));
    }
    Ok((events, invalid))
}

fn existing_target_events(db_path: &Path) -> Result<HashSet<(String, i64)>, HubMigrateError> {
    let mut existing = HashSet::new();
    if !db_path.is_file() {
        return Ok(existing);
    }
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let has_table: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'hub_events')",
        [],
        |row| row.get(0),
    )?;
    if !has_table {
        return Ok(existing);
    }
    let mut statement = conn.prepare("SELECT source, source_event_id FROM hub_events")?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    for row in rows {
        existing.insert(row?);
    }
    Ok(existing)
}

fn convert_daily(raw: Value) -> Result<DailyReport, String> {
    let object = raw
        .as_object()
        .ok_or_else(|| "legacy daily.json root is not an object".to_owned())?;
    let ran_at = object
        .get("ran_at")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| "legacy daily.json has no ran_at string".to_owned())?
        .to_owned();
    let mut results = Vec::new();
    if let Some(items) = object.get("results").and_then(Value::as_array) {
        for item in items {
            let parsed: DailyJobResult = serde_json::from_value(item.clone())
                .map_err(|error| format!("invalid legacy daily results entry: {error}"))?;
            results.push(parsed);
        }
    }
    let mut events = Vec::new();
    if let Some(items) = object.get("events").and_then(Value::as_array) {
        for item in items {
            let Some(event) = item.as_object() else {
                continue;
            };
            let text = |key: &str| {
                event
                    .get(key)
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned()
            };
            let severity_raw = text("severity");
            let severity = match normalize_severity(&severity_raw) {
                "error" => glue_core::events::Severity::Error,
                "warning" => glue_core::events::Severity::Warning,
                _ => glue_core::events::Severity::Info,
            };
            events.push(DigestEvent {
                kind: text("kind"),
                severity,
                title: text("title"),
                detail: text("detail"),
                created_at: text("created_at"),
            });
        }
    }
    let notified = object
        .get("notified")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let failed = results.iter().any(|result| result.status == "failed");
    Ok(DailyReport {
        ran_at,
        results,
        notified,
        failed,
        subject: object
            .get("subject")
            .and_then(Value::as_str)
            .map(str::to_owned),
        mail_error: object
            .get("mail_error")
            .and_then(Value::as_str)
            .map(str::to_owned),
        events,
        pull_errors: Vec::new(),
        event_cursor: 0,
    })
}

/// Migrates legacy Hub feed history and last daily summary into the configured
/// Hub state directory. The source directory and databases are read-only.
pub fn migrate_hub(
    config: &Config,
    options: &HubMigrationOptions,
) -> Result<HubMigrationReport, HubMigrateError> {
    if config.role != Role::Hub {
        return Err(HubMigrateError::Validation(format!(
            "Hub migration requires a role `hub` configuration, got `{}`",
            config.role
        )));
    }
    let now = options.now.unwrap_or_else(current_utc);
    let now_text = format_ts(now);
    require_source_dir(&options.source_root, "Hub state directory")?;

    let feed_source = options
        .source_feed
        .clone()
        .unwrap_or_else(|| options.source_root.join("feed.sqlite"));
    let daily_source = options
        .source_daily
        .clone()
        .unwrap_or_else(|| options.source_root.join("daily.json"));
    let feed_exists = feed_source.exists();
    let daily_exists = daily_source.exists();
    if !feed_exists
        && !daily_exists
        && options.source_feed.is_none()
        && options.source_daily.is_none()
    {
        let mut report = HubMigrationReport {
            role: "hub".to_owned(),
            dry_run: options.dry_run,
            source_root: options.source_root.clone(),
            feed: None,
            daily: None,
            daily_event_cursor: None,
            warnings: Vec::new(),
        };
        report.warnings.push(format!(
            "no legacy feed.sqlite or daily.json found under {}",
            options.source_root.display()
        ));
        return Ok(report);
    }

    let mut warnings = Vec::new();
    let mapped = if feed_exists || options.source_feed.is_some() {
        let (events, invalid) = read_legacy_feed(&feed_source, &mut warnings)?;
        Some((events, invalid))
    } else {
        None
    };

    let daily_report = if daily_exists || options.source_daily.is_some() {
        require_source_file(&daily_source)?;
        let text = fs::read_to_string(&daily_source).map_err(|source| {
            HubMigrateError::Validation(format!(
                "cannot read legacy daily report {}: {source}",
                daily_source.display()
            ))
        })?;
        let raw: Value = serde_json::from_str(&text)?;
        Some(convert_daily(raw).map_err(HubMigrateError::Validation)?)
    } else {
        None
    };

    let state_dir = config.state_dir.clone();
    let target_db = state_dir.join(DEFAULT_DB_FILENAME);

    if options.dry_run {
        let existing = existing_target_events(&target_db)?;
        let (feed, imported, already, invalid) = match mapped {
            Some((events, invalid)) => {
                let total = events.len() as u64 + invalid;
                let mut already = 0_u64;
                let mut newly = 0_u64;
                for event in &events {
                    if existing.contains(&(event.source.clone(), event.source_event_id)) {
                        already += 1;
                    } else {
                        newly += 1;
                    }
                }
                (Some(total), newly, already, invalid)
            }
            None => (None, 0, 0, 0),
        };
        let daily = daily_report.map(|report| LegacyDailyMigration {
            source: daily_source.clone(),
            ran_at: report.ran_at.clone(),
            results: report.results.len() as u64,
            applied: false,
            skipped_existing: false,
        });
        return Ok(HubMigrationReport {
            role: "hub".to_owned(),
            dry_run: true,
            source_root: options.source_root.clone(),
            feed: feed.map(|legacy_events| LegacyFeedMigration {
                source: feed_source.clone(),
                legacy_events,
                imported_events: imported,
                already_present: already,
                invalid_events: invalid,
            }),
            daily,
            daily_event_cursor: None,
            warnings,
        });
    }

    fs::create_dir_all(&state_dir).map_err(|source| {
        HubMigrateError::Validation(format!(
            "cannot create Hub state directory {}: {source}",
            state_dir.display()
        ))
    })?;
    let mut conn = db::open(&target_db)?;
    let mut migrations = CORE_MIGRATIONS.to_vec();
    migrations.extend_from_slice(HUB_MIGRATIONS);
    db::run_migrations(&mut conn, &migrations)?;

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut feed_report = None;
    if let Some((events, invalid)) = mapped {
        let legacy_events = events.len() as u64 + invalid;
        let mut imported = 0_u64;
        let mut already = 0_u64;
        {
            let mut insert = tx.prepare(
                "INSERT OR IGNORE INTO hub_events
                    (source, source_event_id, kind, severity, key, payload, operation_id,
                     created_at, ingested_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7, ?8)",
            )?;
            for event in &events {
                let changed = insert.execute(params![
                    event.source,
                    event.source_event_id,
                    event.kind,
                    event.severity,
                    event.key,
                    event.payload_json,
                    event.created_at,
                    now_text
                ])?;
                if changed > 0 {
                    imported += 1;
                } else {
                    already += 1;
                }
            }
        }
        feed_report = Some(LegacyFeedMigration {
            source: feed_source.clone(),
            legacy_events,
            imported_events: imported,
            already_present: already,
            invalid_events: invalid,
        });
    }

    let mut daily_report_out = None;
    if let Some(report) = daily_report {
        let existing_daily: Option<String> = tx
            .query_row(
                "SELECT value FROM hub_meta WHERE key = ?1",
                params![DAILY_REPORT_META_KEY],
                |row| row.get(0),
            )
            .optional()?;
        let skipped_existing = existing_daily.is_some() && !options.overwrite;
        let applied = if skipped_existing {
            warnings.push(
                "legacy daily.json was not imported because Hub already has a daily report (pass --overwrite to replace)"
                    .to_owned(),
            );
            false
        } else {
            let encoded = serde_json::to_string(&report)?;
            tx.execute(
                "INSERT INTO hub_meta (key, value, updated_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                params![DAILY_REPORT_META_KEY, encoded, now_text],
            )?;
            true
        };
        daily_report_out = Some(LegacyDailyMigration {
            source: daily_source.clone(),
            ran_at: report.ran_at,
            results: report.results.len() as u64,
            applied,
            skipped_existing,
        });
    }

    // Mark imported historical aggregate rows as already seen by the daily
    // digest so the first new daily run does not re-notify migrated history.
    let existing_cursor: Option<String> = tx
        .query_row(
            "SELECT value FROM hub_meta WHERE key = ?1",
            params![DAILY_EVENT_CURSOR_META_KEY],
            |row| row.get(0),
        )
        .optional()?;
    let cursor_should_update = existing_cursor.is_none() || options.overwrite;
    let cursor_value: Option<i64> = if cursor_should_update {
        let max_id: i64 =
            tx.query_row("SELECT COALESCE(MAX(id), 0) FROM hub_events", [], |row| {
                row.get(0)
            })?;
        tx.execute(
            "INSERT INTO hub_meta (key, value, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            params![DAILY_EVENT_CURSOR_META_KEY, max_id.to_string(), now_text],
        )?;
        Some(max_id)
    } else {
        existing_cursor.and_then(|value| value.parse::<i64>().ok())
    };
    tx.commit()?;

    Ok(HubMigrationReport {
        role: "hub".to_owned(),
        dry_run: false,
        source_root: options.source_root.clone(),
        feed: feed_report,
        daily: daily_report_out,
        daily_event_cursor: cursor_value,
        warnings,
    })
}
