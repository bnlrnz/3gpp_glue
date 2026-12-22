//! Read-only SA3 status manifest and cached-index scan.
//!
//! The `/api/status` manifest preserves the legacy SA3 Document Manager JSON
//! shape exactly: `name`, `version`, `health`, `data`, `capabilities` and
//! `links`. Collection is filesystem-only and never contacts the network,
//! mutates state or creates directories. Missing or unreadable workbook
//! directories/files are tolerated and reported as zero cached indexes with a
//! healthy manifest, matching the legacy route.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::config::{INDEX_FILE_PREFIX, INDEX_FILE_SUFFIX};
use crate::index_cache::{scan_manifests, IndexSource};
use crate::model::{CachedIndex, Sa3Meeting};
use crate::paths::Sa3Paths;

/// Role display name reported in the legacy status manifest.
pub const SA3_STATUS_NAME: &str = "SA3 Document Manager";
/// Crate version reported in the status manifest.
///
/// Legacy read `pyproject.toml` and fell back to the static value `"1.2"` only
/// when packaging metadata was missing. The new binary uses its crate version;
/// the field is informational and keeps the same string JSON shape.
pub const SA3_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Capabilities advertised by the SA3 manifest (empty in the legacy shape).
pub const SA3_CAPABILITIES: &[&str] = &[];

/// Health summary embedded in the SA3 status manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sa3Health {
    pub ok: bool,
    pub detail: String,
}

/// Counts embedded in the SA3 status manifest.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sa3Counts {
    pub indexes: usize,
}

/// Data summary embedded in the SA3 status manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sa3Data {
    /// Newest cached index mtime as legacy-style UTC ISO (`+00:00` suffix), or
    /// `None` when no cached index exists.
    pub updated_at: Option<String>,
    pub counts: Sa3Counts,
}

/// Public links advertised by the SA3 status manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sa3Links {
    pub home: String,
    pub meetings: String,
    pub filter_options: String,
}

impl Default for Sa3Links {
    fn default() -> Self {
        Self {
            home: "/".to_owned(),
            meetings: "/meetings".to_owned(),
            filter_options: "/filter_options".to_owned(),
        }
    }
}

/// Legacy-compatible SA3 `/api/status` manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sa3StatusManifest {
    pub name: String,
    pub version: String,
    pub health: Sa3Health,
    pub data: Sa3Data,
    pub capabilities: Vec<String>,
    pub links: Sa3Links,
}

/// Alternate name matching the shared role manifest vocabulary.
pub type Sa3Manifest = Sa3StatusManifest;

impl Sa3StatusManifest {
    /// Builds the manifest from already-collected cached index metadata.
    pub fn from_cached_indexes(entries: &[CachedIndex]) -> Self {
        let count = entries.len();
        let updated_at = entries
            .iter()
            .map(|entry| entry.modified_at)
            .max()
            .map(format_utc_iso);
        let detail = if count == 0 {
            "No cached meeting index found; select a meeting to download one.".to_owned()
        } else {
            let noun = if count == 1 { "index" } else { "indexes" };
            format!("{count} cached meeting {noun} available.")
        };

        Self {
            name: SA3_STATUS_NAME.to_owned(),
            version: SA3_VERSION.to_owned(),
            health: Sa3Health { ok: true, detail },
            data: Sa3Data {
                updated_at,
                counts: Sa3Counts { indexes: count },
            },
            capabilities: SA3_CAPABILITIES
                .iter()
                .map(|capability| (*capability).to_owned())
                .collect(),
            links: Sa3Links::default(),
        }
    }
}

/// Scan the configured workbook cache directory for `meeting_index_*.xlsx`
/// files without mutating state or contacting the network.
///
/// Results are sorted by filename for deterministic callers. Unreadable
/// directories, disappearing files, metadata errors and non-regular files are
/// ignored; a missing directory yields an empty list.
pub fn scan_cached_indexes(paths: &Sa3Paths) -> Vec<CachedIndex> {
    let Ok(read_dir) = fs::read_dir(&paths.workbooks_dir) else {
        return Vec::new();
    };

    let mut entries = Vec::new();
    for entry in read_dir.flatten() {
        let filename = entry.file_name().to_string_lossy().into_owned();
        let Some(meeting) = meeting_from_index_filename(&filename) else {
            continue;
        };
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        entries.push(CachedIndex {
            meeting: meeting.to_owned(),
            filename,
            path: entry.path(),
            size_bytes: metadata.len(),
            modified_at: DateTime::<Utc>::from(modified),
            sha256: None,
        });
    }

    entries.sort_by(|left, right| {
        left.filename
            .cmp(&right.filename)
            .then_with(|| left.path.cmp(&right.path))
    });
    entries
}

/// Builds the read-only SA3 status manifest by scanning `paths.workbooks_dir`.
pub fn collect_status(paths: &Sa3Paths) -> Sa3StatusManifest {
    let entries = scan_cached_indexes(paths);
    Sa3StatusManifest::from_cached_indexes(&entries)
}

/// Formats a UTC timestamp like Python's `datetime.isoformat()` for a
/// timezone-aware UTC value: `YYYY-MM-DDTHH:MM:SS+00:00`, adding six
/// fractional digits only when the microsecond component is non-zero.
pub fn format_utc_iso(timestamp: DateTime<Utc>) -> String {
    let micros = timestamp.timestamp_subsec_micros();
    if micros == 0 {
        timestamp.format("%Y-%m-%dT%H:%M:%S+00:00").to_string()
    } else {
        format!(
            "{}.{micros:06}+00:00",
            timestamp.format("%Y-%m-%dT%H:%M:%S")
        )
    }
}

/// Returns true when `filename` matches the cached meeting-index pattern
/// `meeting_index_*.xlsx` (case-sensitive, matching legacy `glob`).
pub fn is_index_filename(filename: &str) -> bool {
    filename.starts_with(INDEX_FILE_PREFIX)
        && filename.ends_with(INDEX_FILE_SUFFIX)
        && filename.len() >= INDEX_FILE_PREFIX.len() + INDEX_FILE_SUFFIX.len()
}

/// Extracts the meeting identifier from a cached index filename, if it matches
/// `meeting_index_*.xlsx`.
pub fn meeting_from_index_filename(filename: &str) -> Option<&str> {
    if !is_index_filename(filename) {
        return None;
    }
    Some(&filename[INDEX_FILE_PREFIX.len()..filename.len() - INDEX_FILE_SUFFIX.len()])
}

/// Stable role identifier reported in the typed SA3 status manifest.
pub const SA3_ROLE: &str = "sa3";

/// Capabilities advertised by the typed SA3 role manifest.
pub const SA3_TYPED_CAPABILITIES: &[&str] = &[
    "meetings",
    "index",
    "filter",
    "table",
    "downloads",
    "search",
    "fetch",
];

/// Health summary embedded in the typed SA3 status manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sa3TypedHealth {
    /// True when no degraded reason was observed.
    pub ok: bool,
    /// Human-readable summary (`SA3 state is healthy` or joined reasons).
    pub detail: String,
    /// Individual degraded reasons (empty when healthy).
    #[serde(default)]
    pub degraded_reasons: Vec<String>,
}

/// Data summary embedded in the typed SA3 status manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sa3TypedData {
    /// Newest cached-index/control timestamp in legacy-style UTC ISO, or the
    /// injected clock when no data timestamp exists.
    pub updated_at: Option<String>,
    /// Stable count names (`indexes`, `manifests`, `operations`, `events`).
    pub counts: BTreeMap<String, u64>,
}

/// Public/internal links advertised by the typed SA3 status manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sa3TypedLinks {
    pub home: String,
    pub meetings: String,
    pub filter_options: String,
    pub table: String,
    pub health: String,
    pub api_status: String,
    pub api_v1: String,
    pub internal: String,
    pub operations: String,
    pub events: String,
}

impl Default for Sa3TypedLinks {
    fn default() -> Self {
        Self {
            home: "/".to_owned(),
            meetings: "/meetings".to_owned(),
            filter_options: "/filter_options".to_owned(),
            table: "/table".to_owned(),
            health: "/health".to_owned(),
            api_status: "/api/status".to_owned(),
            api_v1: "/api/v1".to_owned(),
            internal: "/internal/v1".to_owned(),
            operations: "/internal/v1/sa3/operations".to_owned(),
            events: "/internal/v1/sa3/events".to_owned(),
        }
    }
}

/// Concise latest-operation summary embedded in the typed status manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sa3LatestOperation {
    pub id: i64,
    pub kind: String,
    pub resource: Option<String>,
    pub status: String,
    pub created_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub error: Option<String>,
}

/// Summary of the in-memory selected meeting embedded in typed status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sa3SelectedMeeting {
    pub meeting: Sa3Meeting,
    pub index_filename: String,
    pub rows: usize,
    pub columns: usize,
    pub source: IndexSource,
    pub cached: bool,
    pub downloaded: bool,
    pub fallback: bool,
    pub manual_upload: bool,
    pub warnings: Vec<String>,
    pub last_error: Option<String>,
}

/// Typed SA3 role status manifest (successor to the legacy exact shape).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sa3TypedStatus {
    pub role: String,
    pub name: String,
    pub version: String,
    pub health: Sa3TypedHealth,
    pub data: Sa3TypedData,
    pub selected_meeting: Option<Sa3SelectedMeeting>,
    pub capabilities: Vec<String>,
    pub links: Sa3TypedLinks,
    pub latest_operation: Option<Sa3LatestOperation>,
}

#[derive(Debug, Default)]
struct ControlStatusInfo {
    operations: u64,
    events: u64,
    latest_operation: Option<Sa3LatestOperation>,
    timestamps: Vec<DateTime<Utc>>,
}

struct LatestOperationRow {
    id: i64,
    kind: String,
    resource: Option<String>,
    status: String,
    created_at: String,
    started_at: Option<String>,
    finished_at: Option<String>,
    error: Option<String>,
}

/// Builds the read-only typed SA3 status manifest without mutating state or
/// contacting the network.
pub fn collect_typed_status(
    paths: &Sa3Paths,
    selected: Option<Sa3SelectedMeeting>,
    now: Option<DateTime<Utc>>,
) -> Sa3TypedStatus {
    let mut reasons = Vec::new();
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    let mut timestamps: Vec<DateTime<Utc>> = Vec::new();

    let cached_indexes = scan_cached_indexes(paths);
    let manifests = scan_manifests(paths);
    counts.insert("indexes".to_owned(), cached_indexes.len() as u64);
    counts.insert("manifests".to_owned(), manifests.len() as u64);
    for entry in &cached_indexes {
        timestamps.push(entry.modified_at);
    }

    match fs::metadata(&paths.workbooks_dir) {
        Ok(metadata) if metadata.is_dir() => {
            if let Err(error) = fs::read_dir(&paths.workbooks_dir) {
                reasons.push(format!(
                    "workbooks directory unreadable at {}: {error}",
                    paths.workbooks_dir.display()
                ));
            }
        }
        Ok(_) => reasons.push(format!(
            "workbooks directory is not a directory: {}",
            paths.workbooks_dir.display()
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => reasons.push(format!(
            "workbooks directory missing: {}",
            paths.workbooks_dir.display()
        )),
        Err(error) => reasons.push(format!(
            "workbooks directory unreadable at {}: {error}",
            paths.workbooks_dir.display()
        )),
    }

    let control = inspect_control_db(&paths.control_db_path);
    match control {
        Ok(info) => {
            counts.insert("operations".to_owned(), info.operations);
            counts.insert("events".to_owned(), info.events);
            timestamps.extend(info.timestamps);
            let latest_operation = info.latest_operation;
            let updated_at = timestamps.into_iter().max().or(now).map(format_utc_iso);
            let ok = reasons.is_empty();
            let detail = if ok {
                "SA3 state is healthy".to_owned()
            } else {
                reasons.join("; ")
            };
            return build_typed_status(
                counts,
                updated_at,
                selected,
                reasons,
                ok,
                detail,
                latest_operation,
            );
        }
        Err(reason) => {
            reasons.push(reason);
            counts.insert("operations".to_owned(), 0);
            counts.insert("events".to_owned(), 0);
        }
    }

    let updated_at = timestamps.into_iter().max().or(now).map(format_utc_iso);
    let ok = reasons.is_empty();
    let detail = if ok {
        "SA3 state is healthy".to_owned()
    } else {
        reasons.join("; ")
    };
    build_typed_status(counts, updated_at, selected, reasons, ok, detail, None)
}

#[allow(clippy::too_many_arguments)]
fn build_typed_status(
    counts: BTreeMap<String, u64>,
    updated_at: Option<String>,
    selected_meeting: Option<Sa3SelectedMeeting>,
    degraded_reasons: Vec<String>,
    ok: bool,
    detail: String,
    latest_operation: Option<Sa3LatestOperation>,
) -> Sa3TypedStatus {
    Sa3TypedStatus {
        role: SA3_ROLE.to_owned(),
        name: SA3_STATUS_NAME.to_owned(),
        version: SA3_VERSION.to_owned(),
        health: Sa3TypedHealth {
            ok,
            detail,
            degraded_reasons,
        },
        data: Sa3TypedData { updated_at, counts },
        selected_meeting,
        capabilities: SA3_TYPED_CAPABILITIES
            .iter()
            .map(|capability| (*capability).to_owned())
            .collect(),
        links: Sa3TypedLinks::default(),
        latest_operation,
    }
}

fn inspect_control_db(path: &Path) -> Result<ControlStatusInfo, String> {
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

    let conn = glue_core::db::open_read_only(path)
        .map_err(|error| format!("control database unreadable: {error}"))?;

    let operations: i64 = conn
        .query_row("SELECT COUNT(*) FROM operations", [], |row| row.get(0))
        .map_err(|error| format!("control database unreadable: {error}"))?;
    let events: i64 = conn
        .query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))
        .map_err(|error| format!("control database unreadable: {error}"))?;

    let latest_raw: Option<LatestOperationRow> = conn
        .query_row(
            "SELECT id, kind, resource, status, created_at, started_at, finished_at, error
             FROM operations
             ORDER BY id DESC
             LIMIT 1",
            [],
            |row| {
                Ok(LatestOperationRow {
                    id: row.get(0)?,
                    kind: row.get(1)?,
                    resource: row.get(2)?,
                    status: row.get(3)?,
                    created_at: row.get(4)?,
                    started_at: row.get(5)?,
                    finished_at: row.get(6)?,
                    error: row.get(7)?,
                })
            },
        )
        .ok();
    let latest_operation = latest_raw.map(|row| Sa3LatestOperation {
        id: row.id,
        kind: row.kind,
        resource: row.resource,
        status: row.status,
        created_at: row.created_at,
        started_at: row.started_at,
        finished_at: row.finished_at,
        error: row.error,
    });

    let mut timestamps = Vec::new();
    for query in [
        "SELECT MAX(created_at) FROM operations",
        "SELECT MAX(finished_at) FROM operations",
        "SELECT MAX(created_at) FROM events",
    ] {
        let value: Option<String> = conn
            .query_row(query, [], |row| row.get(0))
            .map_err(|error| format!("control database unreadable: {error}"))?;
        if let Some(raw) = value {
            if let Ok(parsed) = DateTime::parse_from_rfc3339(&raw) {
                timestamps.push(parsed.with_timezone(&Utc));
            }
        }
    }

    Ok(ControlStatusInfo {
        operations: u64::try_from(operations).unwrap_or(0),
        events: u64::try_from(events).unwrap_or(0),
        latest_operation,
        timestamps,
    })
}
