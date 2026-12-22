//! Import legacy raw cache files into immutable Stats snapshots (P4-05).
//!
//! Reads `meetings.json` and `part_<numeric>.json` from an existing legacy raw
//! directory without modifying them, stores the exact UTF-8 bytes as immutable
//! snapshots (`meetings`/`meetings` and `participants`/`<meeting id>`) and
//! records `fetch_log` rows with status `ok` and note `legacy-import`.
//! Re-running on unchanged files is idempotent: snapshots deduplicate on
//! `(kind, key, sha256)` and no duplicate import log row is appended.

use std::path::{Path, PathBuf};

use glue_core::fs::read_to_string_limited;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::fetch::meetings::{KEY_MEETINGS, KIND_MEETINGS};
use crate::fetch::participants::KIND_PARTICIPANTS;
use crate::fetch::{utc_now_rfc3339, FetchError, MAX_RAW_FILE_BYTES};
use crate::snapshots::{record_fetch_log, store_snapshot, SnapshotError};

/// Outcome of importing one legacy raw directory.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportReport {
    pub raw_dir: PathBuf,
    /// True when the raw directory did not exist (reported, not an error).
    pub raw_dir_missing: bool,
    pub meetings_imported: bool,
    pub participants_imported: usize,
    /// Participant meeting-id keys in numeric filename order.
    pub participant_keys: Vec<String>,
    /// New immutable snapshot rows inserted.
    pub snapshots_inserted: usize,
    /// Identical snapshot rows deduplicated.
    pub snapshots_deduplicated: usize,
    /// New fetch-log rows appended.
    pub fetch_logs_recorded: usize,
}

/// Import legacy raw cache files into the canonical snapshot/fetch-log tables.
///
/// The connection must already have the canonical Stats schema. Legacy files
/// are read-only inputs and are never modified.
pub fn import_legacy_raw_dir(
    conn: &Connection,
    raw_dir: impl AsRef<Path>,
) -> Result<ImportReport, FetchError> {
    let raw_dir = raw_dir.as_ref();
    let mut report = ImportReport {
        raw_dir: raw_dir.to_path_buf(),
        ..ImportReport::default()
    };
    match std::fs::metadata(raw_dir) {
        Ok(metadata) => {
            if !metadata.is_dir() {
                return Err(FetchError::NotDirectory {
                    path: raw_dir.to_path_buf(),
                });
            }
        }
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
            report.raw_dir_missing = true;
            return Ok(report);
        }
        Err(source) => {
            return Err(FetchError::Io {
                path: raw_dir.to_path_buf(),
                source,
            });
        }
    }

    let fetched_at = utc_now_rfc3339();
    let meetings_path = raw_dir.join("meetings.json");
    match std::fs::metadata(&meetings_path) {
        Ok(metadata) if metadata.is_file() => {
            import_raw_file(
                conn,
                KIND_MEETINGS,
                KEY_MEETINGS,
                &meetings_path,
                &fetched_at,
                &mut report,
            )?;
            report.meetings_imported = true;
        }
        Ok(_) => {
            return Err(FetchError::NotDirectory {
                path: meetings_path,
            });
        }
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(FetchError::Io {
                path: meetings_path,
                source,
            });
        }
    }

    let entries = std::fs::read_dir(raw_dir).map_err(|source| FetchError::Io {
        path: raw_dir.to_path_buf(),
        source,
    })?;
    let mut part_files: Vec<(u64, String, PathBuf)> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| FetchError::Io {
            path: raw_dir.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Some(id_digits) = name
            .strip_prefix("part_")
            .and_then(|rest| rest.strip_suffix(".json"))
        else {
            continue;
        };
        if id_digits.is_empty() || !id_digits.chars().all(|ch| ch.is_ascii_digit()) {
            continue;
        }
        let Ok(numeric) = id_digits.parse::<u64>() else {
            continue;
        };
        part_files.push((numeric, id_digits.to_owned(), path));
    }
    part_files.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));

    for (_, meeting_id, path) in part_files {
        import_raw_file(
            conn,
            KIND_PARTICIPANTS,
            &meeting_id,
            &path,
            &fetched_at,
            &mut report,
        )?;
        report.participants_imported += 1;
        report.participant_keys.push(meeting_id);
    }
    Ok(report)
}

fn import_raw_file(
    conn: &Connection,
    kind: &str,
    key: &str,
    path: &Path,
    fetched_at: &str,
    report: &mut ImportReport,
) -> Result<(), FetchError> {
    let body = read_to_string_limited(path, MAX_RAW_FILE_BYTES)?;
    let snapshot = store_snapshot(conn, kind, key, fetched_at, &body)?;
    if snapshot.deduplicated {
        report.snapshots_deduplicated += 1;
    } else {
        report.snapshots_inserted += 1;
    }
    if !snapshot.deduplicated || !legacy_import_log_exists(conn, kind, key)? {
        record_fetch_log(conn, kind, key, "ok", fetched_at, Some("legacy-import"))?;
        report.fetch_logs_recorded += 1;
    }
    Ok(())
}

fn legacy_import_log_exists(
    conn: &Connection,
    kind: &str,
    key: &str,
) -> Result<bool, SnapshotError> {
    let exists: i64 = conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM fetch_log
            WHERE kind = ?1 AND key = ?2 AND status = 'ok' AND note = 'legacy-import'
        )",
        rusqlite::params![kind, key],
        |row| row.get(0),
    )?;
    Ok(exists != 0)
}
