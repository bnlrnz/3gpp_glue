//! Read-only SA3 status manifest and cached-index scan.
//!
//! The `/api/status` manifest preserves the legacy SA3 Document Manager JSON
//! shape exactly: `name`, `version`, `health`, `data`, `capabilities` and
//! `links`. Collection is filesystem-only and never contacts the network,
//! mutates state or creates directories. Missing or unreadable workbook
//! directories/files are tolerated and reported as zero cached indexes with a
//! healthy manifest, matching the legacy route.

use std::fs;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::config::{INDEX_FILE_PREFIX, INDEX_FILE_SUFFIX};
use crate::model::CachedIndex;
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
