//! Fetch participant lists for wanted meetings (P4-05).
//!
//! Mirrors `gpp_stats/fetch/participants.py`: reads `meetings.json`, filters
//! with the `RAN`/`SA`/`CT` markers and cancellation rule (unless
//! `include_all`), pages with size 1000 up to 50 pages per meeting, skips
//! existing `part_<Id>.json` files unless `refresh`, writes each file
//! atomically and records truncation when all 50 pages were full.

use std::collections::BTreeMap;
use std::path::Path;

use glue_core::fs::{atomic_write_create_parents, read_to_string_limited};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::fetch::client::{PortalTransport, URL_PARTICIPANTS};
use crate::fetch::meetings::meeting_id_key;
use crate::fetch::{record_error_fetch_log, utc_now_rfc3339, FetchError, MAX_RAW_FILE_BYTES};
use crate::snapshots::{record_fetch_log, store_snapshot};

/// Legacy portal participant page size.
pub const PAGE: usize = 1000;
/// Legacy maximum participant pages fetched per meeting.
pub const MAX_PAGES: usize = 50;
/// Exported page size alias.
pub const PARTICIPANTS_PAGE_SIZE: usize = PAGE;
/// Exported maximum-page alias.
pub const PARTICIPANTS_MAX_PAGES: usize = MAX_PAGES;
/// Working-group markers used by the legacy wanted filter.
pub const GROUP_MARKERS: [&str; 3] = ["RAN", "SA", "CT"];

pub(crate) const KIND_PARTICIPANTS: &str = "participants";
const KEY_PARTICIPANTS_GLOBAL: &str = "meetings.json";

/// Options for [`fetch_participants`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParticipantsFetchOptions {
    pub include_all: bool,
    pub refresh: bool,
}

/// Outcome of one participant fetch run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParticipantsFetchReport {
    /// Participant files written.
    pub written: usize,
    /// Existing participant files skipped.
    pub skipped: usize,
    /// Meetings that hit [`MAX_PAGES`] with full pages.
    pub truncated: usize,
    /// Meeting ids whose participant files were written.
    pub written_ids: Vec<String>,
    /// Meeting ids skipped because `part_<Id>.json` already existed.
    pub skipped_ids: Vec<String>,
    /// Meeting ids reported truncated.
    pub truncated_ids: Vec<String>,
    /// Total portal page requests made.
    pub pages: usize,
    /// Portal page requests per fetched meeting id.
    pub pages_by_meeting: BTreeMap<String, usize>,
    /// New immutable participant snapshots inserted.
    pub snapshots_written: usize,
    /// Identical participant snapshots deduplicated.
    pub snapshots_deduplicated: usize,
    /// Fetch-log rows appended (ok/skip).
    pub fetch_log_entries: usize,
}

/// Legacy wanted-meeting filter: include all, otherwise reject `Cancelled`
/// meetings and require any [`GROUP_MARKERS`] substring in `ShortTitle`.
pub fn wanted(meeting: &Value, include_all: bool) -> bool {
    if include_all {
        return true;
    }
    if meeting.get("Status").and_then(Value::as_str) == Some("Cancelled") {
        return false;
    }
    let title = meeting
        .get("ShortTitle")
        .and_then(Value::as_str)
        .unwrap_or("");
    GROUP_MARKERS.iter().any(|marker| title.contains(marker))
}

/// Build the exact legacy `getParticipantsInput` request body for one page.
pub fn participants_body(meeting_id: &str, start_row: usize) -> Value {
    serde_json::json!({
        "getParticipantsInput": {
            "MeetingId": meeting_id,
            "ResultsPerPage": PAGE,
            "StartRow": start_row,
            "PresenceType": "null",
            "PresenceStatus": "null",
            "Role": "null",
        }
    })
}

/// Fetch participant lists for wanted meetings in `raw_dir/meetings.json`.
///
/// The caller is expected to have logged the transport in already (see
/// [`crate::fetch::PortalFetchService`]).
pub fn fetch_participants<C: PortalTransport>(
    client: &mut C,
    raw_dir: impl AsRef<Path>,
    options: &ParticipantsFetchOptions,
) -> Result<ParticipantsFetchReport, FetchError> {
    fetch_participants_impl(client, None, raw_dir.as_ref(), options)
}

/// Like [`fetch_participants`], also storing immutable snapshots and
/// fetch-log rows through an existing canonical connection.
pub fn fetch_participants_with_connection<C: PortalTransport>(
    client: &mut C,
    conn: &Connection,
    raw_dir: impl AsRef<Path>,
    options: &ParticipantsFetchOptions,
) -> Result<ParticipantsFetchReport, FetchError> {
    fetch_participants_impl(client, Some(conn), raw_dir.as_ref(), options)
}

fn fetch_participants_impl<C: PortalTransport>(
    client: &mut C,
    conn: Option<&Connection>,
    raw_dir: &Path,
    options: &ParticipantsFetchOptions,
) -> Result<ParticipantsFetchReport, FetchError> {
    let meetings_path = raw_dir.join("meetings.json");
    let meetings = match load_meetings(&meetings_path) {
        Ok(meetings) => meetings,
        Err(error) => {
            record_error_fetch_log(conn, KIND_PARTICIPANTS, KEY_PARTICIPANTS_GLOBAL, &error);
            return Err(error);
        }
    };

    let mut report = ParticipantsFetchReport::default();
    for meeting in meetings {
        if !wanted(&meeting, options.include_all) {
            continue;
        }
        let meeting_id = match meeting_id_key(&meeting) {
            Some(id) => id,
            None => {
                let error = FetchError::MalformedJson {
                    path: meetings_path.clone(),
                    message: "wanted meeting entry missing scalar Id".to_owned(),
                };
                record_error_fetch_log(conn, KIND_PARTICIPANTS, KEY_PARTICIPANTS_GLOBAL, &error);
                return Err(error);
            }
        };
        if let Err(error) = validate_meeting_file_id(&meeting_id) {
            record_error_fetch_log(conn, KIND_PARTICIPANTS, &meeting_id, &error);
            return Err(error);
        }
        let out = raw_dir.join(format!("part_{meeting_id}.json"));

        if out.exists() && !options.refresh {
            report.skipped += 1;
            report.skipped_ids.push(meeting_id.clone());
            if let Some(conn) = conn {
                let fetched_at = utc_now_rfc3339();
                record_fetch_log(
                    conn,
                    KIND_PARTICIPANTS,
                    &meeting_id,
                    "skip",
                    &fetched_at,
                    Some("existing"),
                )?;
                report.fetch_log_entries += 1;
            }
            continue;
        }

        let outcome = fetch_one_meeting(client, conn, &out, &meeting_id);
        match outcome {
            Ok(outcome) => {
                report.written += 1;
                report.written_ids.push(meeting_id.clone());
                if outcome.truncated {
                    report.truncated += 1;
                    report.truncated_ids.push(meeting_id.clone());
                }
                report.pages += outcome.pages;
                report.pages_by_meeting.insert(meeting_id, outcome.pages);
                if outcome.snapshot_written {
                    report.snapshots_written += 1;
                }
                if outcome.snapshot_deduplicated {
                    report.snapshots_deduplicated += 1;
                }
                if outcome.fetch_log_recorded {
                    report.fetch_log_entries += 1;
                }
            }
            Err(error) => {
                record_error_fetch_log(conn, KIND_PARTICIPANTS, &meeting_id, &error);
                return Err(error);
            }
        }
    }
    Ok(report)
}

struct MeetingOutcome {
    pages: usize,
    truncated: bool,
    snapshot_written: bool,
    snapshot_deduplicated: bool,
    fetch_log_recorded: bool,
}

fn fetch_one_meeting<C: PortalTransport>(
    client: &mut C,
    conn: Option<&Connection>,
    out: &Path,
    meeting_id: &str,
) -> Result<MeetingOutcome, FetchError> {
    let mut rows: Vec<Value> = Vec::new();
    let mut pages = 0usize;
    let mut truncated = false;
    for page in 0..MAX_PAGES {
        let body = participants_body(meeting_id, page * PAGE);
        let value = client.post_json(URL_PARTICIPANTS, &body)?;
        pages += 1;
        let chunk = parse_participants_response(value)?;
        let chunk_len = chunk.len();
        rows.extend(chunk);
        if chunk_len < PAGE {
            break;
        }
        if page + 1 == MAX_PAGES {
            truncated = true;
        }
    }

    let bytes = serde_json::to_vec(&rows).map_err(|error| FetchError::MalformedJson {
        path: out.to_path_buf(),
        message: error.to_string(),
    })?;
    atomic_write_create_parents(out, &bytes)?;

    let mut snapshot_written = false;
    let mut snapshot_deduplicated = false;
    let mut fetch_log_recorded = false;
    if let Some(conn) = conn {
        let fetched_at = utc_now_rfc3339();
        let snapshot = store_snapshot(conn, KIND_PARTICIPANTS, meeting_id, &fetched_at, &bytes)?;
        snapshot_written = !snapshot.deduplicated;
        snapshot_deduplicated = snapshot.deduplicated;
        let note = if truncated {
            format!("pages={pages} truncated=true")
        } else {
            format!("pages={pages}")
        };
        record_fetch_log(
            conn,
            KIND_PARTICIPANTS,
            meeting_id,
            "ok",
            &fetched_at,
            Some(&note),
        )?;
        fetch_log_recorded = true;
    }

    Ok(MeetingOutcome {
        pages,
        truncated,
        snapshot_written,
        snapshot_deduplicated,
        fetch_log_recorded,
    })
}

fn load_meetings(path: &Path) -> Result<Vec<Value>, FetchError> {
    if !path.exists() {
        return Err(FetchError::MissingRawFile {
            path: path.to_path_buf(),
        });
    }
    let text = read_to_string_limited(path, MAX_RAW_FILE_BYTES)?;
    let value: Value = serde_json::from_str(&text).map_err(|error| FetchError::MalformedJson {
        path: path.to_path_buf(),
        message: error.to_string(),
    })?;
    match value {
        Value::Array(items) => Ok(items),
        _ => Err(FetchError::MalformedJson {
            path: path.to_path_buf(),
            message: "expected JSON array".to_owned(),
        }),
    }
}

fn parse_participants_response(value: Value) -> Result<Vec<Value>, FetchError> {
    match value {
        Value::Array(items) => Ok(items),
        _ => Err(FetchError::InvalidPortalData {
            url: URL_PARTICIPANTS.to_owned(),
            message: "expected JSON array".to_owned(),
        }),
    }
}

fn validate_meeting_file_id(id: &str) -> Result<(), FetchError> {
    if id.is_empty()
        || id == "."
        || id == ".."
        || id
            .chars()
            .any(|ch| !(ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'))
    {
        return Err(FetchError::InvalidMeetingId { id: id.to_owned() });
    }
    Ok(())
}
