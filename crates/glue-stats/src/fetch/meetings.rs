//! Fetch and merge the 3GPP portal meeting list (P4-05).
//!
//! Mirrors `gpp_stats/fetch/meetings.py`: page size 1000, at most 100 pages,
//! legacy date normalization, exact `getMeetingsInput` body, merge into an
//! existing `meetings.json` by `Id` unless `refresh` is set, descending
//! `StartDate` order and an atomic file replacement.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use glue_core::fs::{atomic_write_create_parents, read_to_string_limited};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::fetch::client::{PortalTransport, URL_MEETINGS};
use crate::fetch::{
    meeting_notes, record_error_fetch_log, utc_now_rfc3339, FetchError, RawMeetingSummary,
    MAX_RAW_FILE_BYTES,
};
use crate::snapshots::{record_fetch_log, store_snapshot};

/// Legacy portal meeting page size.
pub const PAGE: usize = 1000;
/// Legacy maximum meeting pages fetched in one run.
pub const MAX_PAGES: usize = 100;
/// Exported page size alias.
pub const MEETINGS_PAGE_SIZE: usize = PAGE;
/// Exported maximum-page alias.
pub const MEETINGS_MAX_PAGES: usize = MAX_PAGES;
/// Legacy default range start.
pub const DEFAULT_START: &str = "2024-01-01 00:00:00";
/// Legacy default range end.
pub const DEFAULT_END: &str = "2026-09-01 00:00:00";

pub(crate) const KIND_MEETINGS: &str = "meetings";
pub(crate) const KEY_MEETINGS: &str = "meetings";

/// Options for [`fetch_meetings`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeetingsFetchOptions {
    pub start: String,
    pub end: String,
    pub refresh: bool,
}

impl Default for MeetingsFetchOptions {
    fn default() -> Self {
        Self {
            start: DEFAULT_START.to_owned(),
            end: DEFAULT_END.to_owned(),
            refresh: false,
        }
    }
}

impl MeetingsFetchOptions {
    /// Build options with explicit start/end values and no refresh.
    pub fn new(start: impl Into<String>, end: impl Into<String>) -> Self {
        Self {
            start: start.into(),
            end: end.into(),
            refresh: false,
        }
    }
}

/// Outcome of one meeting-list fetch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeetingsFetchReport {
    /// Path of the atomically written `meetings.json`.
    pub path: std::path::PathBuf,
    /// Number of portal pages requested.
    pub pages: usize,
    /// Total meeting rows returned by the portal across all pages.
    pub fetched: usize,
    /// Existing entries loaded from `meetings.json` (zero on refresh).
    pub existing: usize,
    /// Final number of meetings written.
    pub entries: usize,
    /// Fetched rows applied to the merge map.
    pub merged: usize,
    /// Existing entries preserved unchanged because the portal did not return
    /// the same `Id`.
    pub skipped: usize,
    /// True when all [`MAX_PAGES`] pages were full and pagination stopped.
    pub truncated: bool,
    /// Snapshot row id when database persistence was configured.
    pub snapshot_id: Option<i64>,
    /// True when an identical snapshot row already existed.
    pub snapshot_deduplicated: bool,
    /// Fetch-log row id when database persistence was configured.
    pub fetch_log_id: Option<i64>,
}

/// Normalize a bare `YYYY-MM-DD` date to the portal's `YYYY-MM-DD 00:00:00`
/// format; longer values are returned trimmed unchanged.
pub fn normalize_portal_datetime(value: &str) -> String {
    let value = value.trim();
    if value.len() > 10 {
        value.to_owned()
    } else {
        format!("{value} 00:00:00")
    }
}

/// Build the exact legacy `getMeetingsInput` request body for one page.
pub fn meetings_body(start: &str, end: &str, start_row: usize) -> Value {
    serde_json::json!({
        "getMeetingsInput": {
            "StartRow": start_row,
            "ResultsPerPage": PAGE,
            "SortBy": "Date",
            "SortAscending": "false",
            "StartDate": start,
            "EndDate": end,
            "Tbs": [369],
            "IncludeChildTbs": "true",
            "IncludeNonTBMeetings": "false",
            "Reference": "",
            "Registered": "false",
        }
    })
}

/// Fetch the portal meeting list, merge it with existing `meetings.json` and
/// atomically replace the file.
///
/// The caller is expected to have logged the transport in already (see
/// [`crate::fetch::PortalFetchService`]).
pub fn fetch_meetings<C: PortalTransport>(
    client: &mut C,
    raw_dir: impl AsRef<Path>,
    options: &MeetingsFetchOptions,
) -> Result<MeetingsFetchReport, FetchError> {
    fetch_meetings_impl(client, None, raw_dir.as_ref(), options)
}

/// Like [`fetch_meetings`], also storing the immutable snapshot and fetch-log
/// rows through an existing canonical connection.
pub fn fetch_meetings_with_connection<C: PortalTransport>(
    client: &mut C,
    conn: &Connection,
    raw_dir: impl AsRef<Path>,
    options: &MeetingsFetchOptions,
) -> Result<MeetingsFetchReport, FetchError> {
    fetch_meetings_impl(client, Some(conn), raw_dir.as_ref(), options)
}

fn fetch_meetings_impl<C: PortalTransport>(
    client: &mut C,
    conn: Option<&Connection>,
    raw_dir: &Path,
    options: &MeetingsFetchOptions,
) -> Result<MeetingsFetchReport, FetchError> {
    match fetch_meetings_inner(client, conn, raw_dir, options) {
        Ok(report) => Ok(report),
        Err(error) => {
            record_error_fetch_log(conn, KIND_MEETINGS, KEY_MEETINGS, &error);
            Err(error)
        }
    }
}

fn fetch_meetings_inner<C: PortalTransport>(
    client: &mut C,
    conn: Option<&Connection>,
    raw_dir: &Path,
    options: &MeetingsFetchOptions,
) -> Result<MeetingsFetchReport, FetchError> {
    std::fs::create_dir_all(raw_dir).map_err(|source| FetchError::Io {
        path: raw_dir.to_path_buf(),
        source,
    })?;
    let out = raw_dir.join("meetings.json");
    let start = normalize_portal_datetime(&options.start);
    let end = normalize_portal_datetime(&options.end);

    let mut fetched: Vec<Value> = Vec::new();
    let mut pages = 0usize;
    let mut truncated = false;
    for page in 0..MAX_PAGES {
        let body = meetings_body(&start, &end, page * PAGE);
        let value = client.post_json(URL_MEETINGS, &body)?;
        pages += 1;
        let chunk = parse_meetings_response(value)?;
        let chunk_len = chunk.len();
        fetched.extend(chunk);
        if chunk_len < PAGE {
            break;
        }
        if page + 1 == MAX_PAGES {
            truncated = true;
        }
    }
    let fetched_total = fetched.len();

    let mut entries: Vec<Value> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut existing_keys: HashSet<String> = HashSet::new();
    if out.exists() && !options.refresh {
        let text = read_to_string_limited(&out, MAX_RAW_FILE_BYTES)?;
        let parsed: Value =
            serde_json::from_str(&text).map_err(|error| FetchError::MalformedJson {
                path: out.clone(),
                message: error.to_string(),
            })?;
        let existing = match parsed {
            Value::Array(items) => items,
            _ => {
                return Err(FetchError::MalformedJson {
                    path: out.clone(),
                    message: "expected JSON array".to_owned(),
                });
            }
        };
        for meeting in existing {
            let key = meeting_id_key(&meeting).ok_or_else(|| FetchError::MalformedJson {
                path: out.clone(),
                message: "meeting entry missing scalar Id".to_owned(),
            })?;
            existing_keys.insert(key.clone());
            if let Some(&position) = index.get(&key) {
                entries[position] = meeting;
            } else {
                index.insert(key, entries.len());
                entries.push(meeting);
            }
        }
    }
    let existing_count = entries.len();

    let mut fetched_keys: HashSet<String> = HashSet::new();
    let mut merged_count = 0usize;
    for meeting in fetched {
        let key = meeting_id_key(&meeting).ok_or_else(|| FetchError::InvalidPortalData {
            url: URL_MEETINGS.to_owned(),
            message: "meeting entry missing scalar Id".to_owned(),
        })?;
        fetched_keys.insert(key.clone());
        if let Some(&position) = index.get(&key) {
            entries[position] = meeting;
        } else {
            index.insert(key, entries.len());
            entries.push(meeting);
        }
        merged_count += 1;
    }
    let skipped_count = existing_keys
        .iter()
        .filter(|key| !fetched_keys.contains(*key))
        .count();

    entries.sort_by(|left, right| {
        let left_date = left.get("StartDate").and_then(Value::as_str).unwrap_or("");
        let right_date = right.get("StartDate").and_then(Value::as_str).unwrap_or("");
        right_date.cmp(left_date)
    });

    let bytes = serde_json::to_vec(&entries).map_err(|error| FetchError::MalformedJson {
        path: out.clone(),
        message: error.to_string(),
    })?;
    atomic_write_create_parents(&out, &bytes)?;

    let summary = RawMeetingSummary {
        pages,
        fetched: fetched_total,
        existing: existing_count,
        entries: entries.len(),
        merged: merged_count,
        skipped: skipped_count,
        truncated,
    };
    let mut snapshot_id = None;
    let mut snapshot_deduplicated = false;
    let mut fetch_log_id = None;
    if let Some(conn) = conn {
        let fetched_at = utc_now_rfc3339();
        let snapshot = store_snapshot(conn, KIND_MEETINGS, KEY_MEETINGS, &fetched_at, &bytes)?;
        snapshot_id = Some(snapshot.id);
        snapshot_deduplicated = snapshot.deduplicated;
        let note = meeting_notes(&summary);
        fetch_log_id = Some(record_fetch_log(
            conn,
            KIND_MEETINGS,
            KEY_MEETINGS,
            "ok",
            &fetched_at,
            Some(&note),
        )?);
    }

    Ok(MeetingsFetchReport {
        path: out,
        pages,
        fetched: fetched_total,
        existing: existing_count,
        entries: entries.len(),
        merged: merged_count,
        skipped: skipped_count,
        truncated,
        snapshot_id,
        snapshot_deduplicated,
        fetch_log_id,
    })
}

fn parse_meetings_response(value: Value) -> Result<Vec<Value>, FetchError> {
    match value {
        Value::Array(items) => {
            for item in &items {
                if !item.is_object() || meeting_id_key(item).is_none() {
                    return Err(FetchError::InvalidPortalData {
                        url: URL_MEETINGS.to_owned(),
                        message: "expected meeting objects with scalar Id".to_owned(),
                    });
                }
            }
            Ok(items)
        }
        _ => Err(FetchError::InvalidPortalData {
            url: URL_MEETINGS.to_owned(),
            message: "expected JSON array".to_owned(),
        }),
    }
}

pub(crate) fn meeting_id_key(meeting: &Value) -> Option<String> {
    match meeting.get("Id")? {
        Value::Number(number) => Some(number.to_string()),
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        _ => None,
    }
}
