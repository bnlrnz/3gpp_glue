//! Read-only Stats status manifest (P4-17a).
//!
//! Status collection never mutates role state: it checks configured paths,
//! validates the canonical `3gpp.sqlite` read-only and queries the Stats
//! control database through short-lived read-only connections. Missing,
//! corrupt or incomplete databases and missing artifact directories produce a
//! degraded manifest with diagnostic reasons instead of an error.
//!
//! `data.updated_at` is deterministic: callers may inject `now`; otherwise it
//! is derived from the newest persisted run/artifact/fetch timestamp. No hidden
//! system clock is read here.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use chrono::{DateTime, SecondsFormat, Utc};
use glue_core::db;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::db::{validate_stats_database, StatsDbError};
use crate::recipes::RECIPE_NAMES;
use crate::settings::StatsSettings;

/// Role display name reported in the status manifest.
pub const STATS_STATUS_NAME: &str = "Stats";
/// Stable role identifier reported in the status manifest.
pub const STATS_ROLE: &str = "stats";
/// Capabilities advertised by the Stats role manifest.
pub const STATS_CAPABILITIES: &[&str] = &[
    "fetch",
    "ingest",
    "resolve",
    "recipes",
    "artifacts",
    "legacy_import",
    "prune",
];

const REQUIRED_CONTROL_TABLES: [&str; 4] = ["operations", "events", "runs", "run_artifacts"];

/// Health summary embedded in the Stats status manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatsHealth {
    /// True when no degraded reason was observed.
    pub ok: bool,
    /// Human-readable summary (`Stats state is healthy` or joined reasons).
    pub detail: String,
    /// Individual degraded reasons (empty when healthy).
    #[serde(default)]
    pub degraded_reasons: Vec<String>,
}

/// Data summary embedded in the Stats status manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatsData {
    /// RFC 3339 UTC timestamp derived from data or the injected clock.
    pub updated_at: Option<String>,
    /// Stable count names (`runs`, `artifacts`, `meetings`, `snapshots`, ...).
    pub counts: BTreeMap<String, u64>,
}

/// Internal API links advertised by the Stats manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatsLinks {
    /// Internal API root.
    pub internal_api: String,
    /// Health endpoint.
    pub health: String,
    /// Status manifest endpoint.
    pub status: String,
    /// Operations listing endpoint.
    pub operations: String,
    /// Events listing endpoint.
    pub events: String,
    /// Recipes listing endpoint.
    pub recipes: String,
    /// Runs listing endpoint.
    pub runs: String,
    /// Artifact streaming root.
    pub artifacts: String,
}

impl Default for StatsLinks {
    fn default() -> Self {
        Self {
            internal_api: "/internal/v1".to_owned(),
            health: "/internal/v1/stats/health".to_owned(),
            status: "/internal/v1/stats/status".to_owned(),
            operations: "/internal/v1/stats/operations".to_owned(),
            events: "/internal/v1/stats/events".to_owned(),
            recipes: "/internal/v1/stats/recipes".to_owned(),
            runs: "/internal/v1/stats/runs".to_owned(),
            artifacts: "/internal/v1/stats/artifacts".to_owned(),
        }
    }
}

/// Latest persisted run summary included in the status manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatsLatestRun {
    pub run_id: String,
    pub recipe: String,
    pub status: String,
    pub created_at: String,
}

/// Latest fetch-log row summary included in the status manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatsLastFetch {
    pub kind: String,
    pub key: String,
    pub status: String,
    pub fetched_at: String,
    pub note: Option<String>,
}

/// Stable serializable Stats status manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatsStatus {
    pub name: String,
    pub role: String,
    pub version: String,
    pub health: StatsHealth,
    pub data: StatsData,
    pub capabilities: Vec<String>,
    pub links: StatsLinks,
    pub latest_run: Option<StatsLatestRun>,
    pub last_fetch: Option<StatsLastFetch>,
}

impl StatsStatus {
    /// Collects the manifest from resolved settings without mutating state.
    pub fn collect(settings: &StatsSettings, now: Option<DateTime<Utc>>) -> Self {
        collect_status(settings, now)
    }
}

/// Alias matching the shared role status manifest naming.
pub type StatsManifest = StatsStatus;

/// Builds the read-only Stats status manifest.
pub fn collect_status(settings: &StatsSettings, now: Option<DateTime<Utc>>) -> StatsStatus {
    let paths = &settings.paths;
    let mut reasons: Vec<String> = Vec::new();
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    let mut timestamps: Vec<DateTime<Utc>> = Vec::new();
    let mut latest_run: Option<StatsLatestRun> = None;
    let mut last_fetch: Option<StatsLastFetch> = None;

    counts.insert("recipes".to_owned(), RECIPE_NAMES.len() as u64);

    // Canonical Stats database validation (read-only).
    match validate_stats_database(&paths.database_path) {
        Ok(validation) => {
            counts.insert("meetings".to_owned(), validation.meeting_count);
            counts.insert("persons".to_owned(), validation.person_count);
            counts.insert("orgs".to_owned(), validation.org_count);
            counts.insert("org_aliases".to_owned(), validation.org_alias_count);
            counts.insert("org_ownership".to_owned(), validation.org_ownership_count);
            counts.insert("attendance".to_owned(), validation.attendance_count);
            counts.insert("snapshots".to_owned(), validation.snapshot_count);
            counts.insert("fetch_log".to_owned(), validation.fetch_log_count);

            match db::open_read_only(&paths.database_path) {
                Ok(conn) => {
                    collect_database_timestamps(&conn, &mut timestamps);
                    match latest_fetch_log(&conn) {
                        Ok(fetch) => last_fetch = fetch,
                        Err(error) => {
                            reasons.push(format!("stats database fetch log unreadable: {error}"))
                        }
                    }
                }
                Err(error) => reasons.push(format!("stats database unreadable: {error}")),
            }
        }
        Err(StatsDbError::MissingDatabase { path }) => {
            reasons.push(format!("stats database missing: {}", path.display()));
        }
        Err(error) => reasons.push(format!("stats database degraded: {error}")),
    }

    // Control database inspection (read-only).
    match inspect_control_db(&paths.control_db_path) {
        Ok(info) => {
            counts.insert("runs".to_owned(), info.runs);
            counts.insert("artifacts".to_owned(), info.artifacts);
            counts.insert("operations".to_owned(), info.operations);
            counts.insert("events".to_owned(), info.events);
            if info.failed_or_interrupted > 0 {
                reasons.push(format!(
                    "unhealthy operations: {} failed or interrupted",
                    info.failed_or_interrupted
                ));
            }
            latest_run = info.latest_run;
            timestamps.extend(info.timestamps);
        }
        Err(reason) => reasons.push(reason),
    }

    // Artifact/runs directory layout.
    let runs_dir = paths.artifacts_dir.join("runs");
    check_dir(&paths.artifacts_dir, "artifacts directory", &mut reasons);
    check_dir(&runs_dir, "runs directory", &mut reasons);

    let updated_at = timestamps.into_iter().max().or(now).map(format_timestamp);
    let ok = reasons.is_empty();
    let detail = if ok {
        "Stats state is healthy".to_owned()
    } else {
        reasons.join("; ")
    };

    StatsStatus {
        name: STATS_STATUS_NAME.to_owned(),
        role: STATS_ROLE.to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        health: StatsHealth {
            ok,
            detail,
            degraded_reasons: reasons,
        },
        data: StatsData { updated_at, counts },
        capabilities: STATS_CAPABILITIES
            .iter()
            .map(|capability| (*capability).to_owned())
            .collect(),
        links: StatsLinks::default(),
        latest_run,
        last_fetch,
    }
}

fn check_dir(path: &Path, label: &str, reasons: &mut Vec<String>) {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => reasons.push(format!("{label} is not a directory: {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            reasons.push(format!("{label} missing: {}", path.display()));
        }
        Err(_) => reasons.push(format!("{label} unreadable: {}", path.display())),
    }
}

fn collect_database_timestamps(conn: &Connection, timestamps: &mut Vec<DateTime<Utc>>) {
    for (table, column) in [("snapshot", "fetched_at"), ("fetch_log", "fetched_at")] {
        let value: Option<Option<String>> = conn
            .query_row(&format!("SELECT MAX({column}) FROM {table}"), [], |row| {
                row.get(0)
            })
            .optional()
            .ok()
            .flatten();
        if let Some(text) = value.flatten() {
            if let Ok(parsed) = DateTime::parse_from_rfc3339(&text) {
                timestamps.push(parsed.with_timezone(&Utc));
            }
        }
    }
}

fn latest_fetch_log(conn: &Connection) -> rusqlite::Result<Option<StatsLastFetch>> {
    conn.query_row(
        "SELECT kind, key, status, fetched_at, note
         FROM fetch_log
         ORDER BY id DESC
         LIMIT 1",
        [],
        |row| {
            Ok(StatsLastFetch {
                kind: row.get(0)?,
                key: row.get(1)?,
                status: row.get(2)?,
                fetched_at: row.get(3)?,
                note: row.get(4)?,
            })
        },
    )
    .optional()
}

struct ControlInfo {
    runs: u64,
    artifacts: u64,
    operations: u64,
    events: u64,
    failed_or_interrupted: u64,
    latest_run: Option<StatsLatestRun>,
    timestamps: Vec<DateTime<Utc>>,
}

fn inspect_control_db(path: &Path) -> Result<ControlInfo, String> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => {
            return Err(format!(
                "control database is not a file: {}",
                path.display()
            ))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!("control database missing: {}", path.display()));
        }
        Err(error) => {
            return Err(format!(
                "control database unreadable at {}: {error}",
                path.display()
            ));
        }
    }
    let conn = db::open_read_only(path)
        .map_err(|error| format!("control database unreadable: {error}"))?;

    let tables: Vec<String> = {
        let mut statement = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
            .map_err(|error| format!("control database unreadable: {error}"))?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|error| format!("control database unreadable: {error}"))?;
        let mut tables = Vec::new();
        for row in rows {
            tables.push(row.map_err(|error| format!("control database unreadable: {error}"))?);
        }
        tables
    };
    let missing: Vec<&str> = REQUIRED_CONTROL_TABLES
        .iter()
        .copied()
        .filter(|table| !tables.iter().any(|name| name == table))
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "control database missing tables: {}",
            missing.join(", ")
        ));
    }

    let count = |table: &str| -> Result<u64, String> {
        let value: i64 = conn
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .map_err(|error| format!("control database unreadable: {error}"))?;
        Ok(u64::try_from(value).unwrap_or(0))
    };
    let runs = count("runs")?;
    let artifacts = count("run_artifacts")?;
    let operations = count("operations")?;
    let events = count("events")?;

    let failed_or_interrupted: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM operations WHERE status IN ('failed', 'interrupted')",
            [],
            |row| row.get(0),
        )
        .map_err(|error| format!("control database unreadable: {error}"))?;
    let failed_or_interrupted = u64::try_from(failed_or_interrupted).unwrap_or(0);

    let latest_run = conn
        .query_row(
            "SELECT run_id, recipe, status, created_at
             FROM runs
             ORDER BY created_at DESC, run_id DESC
             LIMIT 1",
            [],
            |row| {
                Ok(StatsLatestRun {
                    run_id: row.get(0)?,
                    recipe: row.get(1)?,
                    status: row.get(2)?,
                    created_at: row.get(3)?,
                })
            },
        )
        .optional()
        .map_err(|error| format!("control database unreadable: {error}"))?;

    let mut timestamps = Vec::new();
    for query in [
        "SELECT MAX(created_at) FROM runs",
        "SELECT MAX(finished_at) FROM runs",
        "SELECT MAX(created_at) FROM run_artifacts",
    ] {
        let value: Option<Option<String>> = conn
            .query_row(query, [], |row| row.get(0))
            .optional()
            .map_err(|error| format!("control database unreadable: {error}"))?;
        if let Some(text) = value.flatten() {
            if let Ok(parsed) = DateTime::parse_from_rfc3339(&text) {
                timestamps.push(parsed.with_timezone(&Utc));
            }
        }
    }

    Ok(ControlInfo {
        runs,
        artifacts,
        operations,
        events,
        failed_or_interrupted,
        latest_run,
        timestamps,
    })
}

fn format_timestamp(timestamp: DateTime<Utc>) -> String {
    timestamp.to_rfc3339_opts(SecondsFormat::Millis, true)
}
