//! Mirko user mutations (S6-23): tracked component expansion, notes CRUD,
//! node status/hidden flags, notification-seen markers and the user-action
//! audit log.
//!
//! This module is the Rust counterpart of the write paths in legacy
//! `mirko/repository.py` and the body of the legacy `/api/*` mutation routes in
//! `mirko/api.py`. Every function takes an existing writable
//! [`rusqlite::Connection`] (normally [`crate::db::MirkoDb::connect`]) and an
//! explicit UTC instant, so callers can inject the API/session clock and tests
//! remain deterministic. [`system_now`] returns the current UTC instant for
//! callers without an injected clock.
//!
//! # Transactions and audit trail
//!
//! Each public mutation runs inside a SQLite `SAVEPOINT`, so the data change
//! and its `user_action` row commit or roll back together. Savepoints are
//! nestable: callers may wrap several mutations in their own transaction and
//! roll them all back, and a failure (including a trigger-injected audit
//! failure) rolls back both the mutation and the action row.
//!
//! Legacy action names and details are preserved exactly:
//!
//! * tracking: `track` / `untrack` (`target_kind = "tdoc"`, no detail);
//! * notes: `note_created` / `note_updated` / `note_deleted` (target fields
//!   and the note body as detail; deletes log the old body);
//! * status: `status_set` with the status spelling as detail, or
//!   `status_cleared` with no detail;
//! * hidden: `node_hidden` / `node_shown` (no detail).
//!
//! Legacy `mark_notifications_seen` does not write a `user_action` row; that
//! behavior is preserved because there is no legacy action name for it.
//!
//! # Legacy parity details
//!
//! * [`set_tracked`] expands a tracked TDoc to its complete connected
//!   component in the active, unmuted `edge_current` view
//!   (`revision_of`, `merged_into`, `based_on`, treated as undirected and
//!   cycle-safe) intersected with existing `tdoc` rows. Existing
//!   `tracked_tdoc` rows are left untouched (`ON CONFLICT DO NOTHING`), and
//!   untracking removes only the selected TDoc.
//! * [`add_note`], [`set_node_status`] and [`set_node_hidden`] validate the
//!   target like legacy `require_target`: a `tdoc` must exist and a `draft`
//!   must be the decimal id of an existing `working_draft` artifact.
//!   Blank note bodies are rejected; notes store the original body text.
//! * [`set_node_status`] accepts only `Support`, `Object` or `Clarify`, and
//!   `None` clears the row. [`set_node_hidden`] inserts, refreshes or deletes
//!   the `hidden_node` row.
//! * [`mark_notifications_seen`] trims, drops blank strings, deduplicates and
//!   sorts refs, inserts `notification_seen` rows with `ON CONFLICT DO
//!   NOTHING` and returns the number of unique non-blank refs (matching legacy,
//!   not the number of newly inserted rows).
//! * Timestamps use the legacy UTC shapes: `%Y-%m-%dT%H:%M:%S.%3fZ`
//!   (SQLite `strftime('%Y-%m-%dT%H:%M:%fZ', 'now')`) for inserted rows and
//!   audit rows, and `%Y-%m-%dT%H:%M:%S.%6fZ` for `note.updated_at` on edit
//!   (legacy `update_note` used Python `datetime.strftime("%Y-%m-%dT%H:%M:%S.%fZ")`).

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::manifest::format_timestamp;
use crate::repository::tdocs::NoteSummary;

/// Default note source stored by [`add_note`] callers (legacy API default).
pub const DEFAULT_NOTE_SOURCE: &str = "user";

/// Savepoint name used to make each mutation atomic and nestable.
const MUTATION_SAVEPOINT: &str = "glue_meetings_mutation";

/// Typed errors from Mirko user mutations.
#[derive(Debug, Error)]
pub enum MutationError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("{kind} not found: {id}")]
    NotFound { kind: &'static str, id: String },

    #[error("unsupported target kind: {target_kind}")]
    InvalidTargetKind { target_kind: String },

    #[error("invalid target reference for {target_kind}: {target_ref}")]
    InvalidTargetRef {
        target_kind: String,
        target_ref: String,
    },

    #[error("note body is empty")]
    EmptyNoteBody,

    #[error("unsupported status: {status}")]
    InvalidStatus { status: String },
}

/// Supported node status labels (legacy `NODE_STATUSES`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NodeStatus {
    Support,
    Object,
    Clarify,
}

impl NodeStatus {
    /// All valid statuses in legacy spelling order.
    pub const ALL: [Self; 3] = [Self::Support, Self::Object, Self::Clarify];

    /// Legacy spelling (`"Support"`, `"Object"`, `"Clarify"`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Support => "Support",
            Self::Object => "Object",
            Self::Clarify => "Clarify",
        }
    }

    /// Parse a legacy status string, returning a typed error for unknown
    /// labels.
    pub fn parse(value: &str) -> Result<Self, MutationError> {
        match value {
            "Support" => Ok(Self::Support),
            "Object" => Ok(Self::Object),
            "Clarify" => Ok(Self::Clarify),
            other => Err(MutationError::InvalidStatus {
                status: other.to_owned(),
            }),
        }
    }
}

impl std::fmt::Display for NodeStatus {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for NodeStatus {
    type Err = MutationError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

/// Outcome of [`set_tracked`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackResult {
    /// The TDoc named by the request.
    pub tdoc_number: String,
    /// New tracked state of the selected TDoc.
    pub is_tracked: bool,
    /// Sorted TDocs touched by the request: the full active lineage component
    /// when tracking, or only the selected TDoc when untracking.
    pub affected_tdocs: Vec<String>,
    /// Sorted TDocs whose tracked state actually changed (for example, empty
    /// when re-tracking an already fully tracked component).
    pub changed_tdocs: Vec<String>,
}

/// Current UTC instant, used by callers without an injected clock.
pub fn system_now() -> DateTime<Utc> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = i64::try_from(duration.as_secs()).unwrap_or(i64::MAX);
    DateTime::<Utc>::from_timestamp(seconds, duration.subsec_nanos())
        .unwrap_or(DateTime::<Utc>::UNIX_EPOCH)
}

fn format_micros_timestamp(moment: DateTime<Utc>) -> String {
    moment.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()
}

/// Guard around a mutation savepoint. The mutation commits on
/// [`MutationTransaction::commit`]; any early return or error drops the guard
/// and rolls the savepoint back.
struct MutationTransaction<'a> {
    conn: &'a Connection,
    active: bool,
}

impl<'a> MutationTransaction<'a> {
    fn begin(conn: &'a Connection) -> Result<Self, MutationError> {
        conn.execute_batch(&format!("SAVEPOINT {MUTATION_SAVEPOINT}"))?;
        Ok(Self { conn, active: true })
    }

    fn commit(mut self) -> Result<(), MutationError> {
        self.conn
            .execute_batch(&format!("RELEASE SAVEPOINT {MUTATION_SAVEPOINT}"))?;
        self.active = false;
        Ok(())
    }
}

impl Drop for MutationTransaction<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = self.conn.execute_batch(&format!(
                "ROLLBACK TO SAVEPOINT {MUTATION_SAVEPOINT}; \
                 RELEASE SAVEPOINT {MUTATION_SAVEPOINT};"
            ));
        }
    }
}

fn insert_user_action(
    conn: &Connection,
    action: &str,
    target_kind: Option<&str>,
    target_ref: Option<&str>,
    detail: Option<&str>,
    created_at: &str,
) -> Result<i64, MutationError> {
    conn.execute(
        "INSERT INTO user_action(action, target_kind, target_ref, detail, created_at) \
         VALUES (?, ?, ?, ?, ?)",
        params![action, target_kind, target_ref, detail, created_at],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Record one `user_action` audit row and return its row id.
///
/// This is the shared audit helper used by the mutation functions (inside
/// their savepoints). Standalone callers get an immediately committed insert
/// unless they already have an open transaction.
pub fn record_user_action(
    conn: &Connection,
    action: &str,
    target_kind: Option<&str>,
    target_ref: Option<&str>,
    detail: Option<&str>,
    now: DateTime<Utc>,
) -> Result<i64, MutationError> {
    let created_at = format_timestamp(now);
    insert_user_action(conn, action, target_kind, target_ref, detail, &created_at)
}

fn require_target(
    conn: &Connection,
    target_kind: &str,
    target_ref: &str,
) -> Result<(), MutationError> {
    match target_kind {
        "tdoc" => {
            let exists: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM tdoc WHERE tdoc_number = ?",
                    [target_ref],
                    |row| row.get(0),
                )
                .optional()?;
            if exists.is_none() {
                return Err(MutationError::NotFound {
                    kind: "tdoc",
                    id: target_ref.to_owned(),
                });
            }
            Ok(())
        }
        "draft" => {
            let artifact_id =
                target_ref
                    .parse::<i64>()
                    .map_err(|_| MutationError::InvalidTargetRef {
                        target_kind: "draft".to_owned(),
                        target_ref: target_ref.to_owned(),
                    })?;
            let exists: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM artifact a \
                     JOIN tdoc t ON t.tdoc_number = a.tdoc_number \
                     WHERE a.id = ? AND a.kind = 'working_draft'",
                    [artifact_id],
                    |row| row.get(0),
                )
                .optional()?;
            if exists.is_none() {
                return Err(MutationError::NotFound {
                    kind: "draft",
                    id: artifact_id.to_string(),
                });
            }
            Ok(())
        }
        other => Err(MutationError::InvalidTargetKind {
            target_kind: other.to_owned(),
        }),
    }
}

/// Return the selected TDoc plus every existing TDoc reachable through the
/// active, unmuted `edge_current` view, treating lineage edges as undirected
/// (legacy `_lineage_component`).
fn lineage_component(
    conn: &Connection,
    tdoc_number: &str,
) -> Result<BTreeSet<String>, MutationError> {
    let edges: Vec<(String, String)> = {
        let mut statement = conn.prepare("SELECT source, target FROM edge_current")?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    let mut neighbours: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (source, target) in edges {
        neighbours
            .entry(source.clone())
            .or_default()
            .insert(target.clone());
        neighbours.entry(target).or_default().insert(source);
    }

    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    seen.insert(tdoc_number.to_owned());
    queue.push_back(tdoc_number.to_owned());
    while let Some(current) = queue.pop_front() {
        if let Some(others) = neighbours.get(&current) {
            for other in others {
                if seen.insert(other.clone()) {
                    queue.push_back(other.clone());
                }
            }
        }
    }

    if seen.is_empty() {
        return Ok(seen);
    }
    let placeholders = vec!["?"; seen.len()].join(", ");
    let sql = format!("SELECT tdoc_number FROM tdoc WHERE tdoc_number IN ({placeholders})");
    let mut statement = conn.prepare(&sql)?;
    let existing: Vec<String> = statement
        .query_map(params_from_iter(seen.iter().map(String::as_str)), |row| {
            row.get(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(existing.into_iter().collect())
}

/// Track or untrack a TDoc.
///
/// Tracking expands to the complete active lineage component and records
/// `user_action.action = "track"`; untracking removes only the selected TDoc
/// and records `"untrack"`. Missing TDocs return
/// [`MutationError::NotFound`] with `kind = "tdoc"`.
pub fn set_tracked(
    conn: &Connection,
    tdoc_number: &str,
    tracked: bool,
    now: DateTime<Utc>,
) -> Result<TrackResult, MutationError> {
    let transaction = MutationTransaction::begin(conn)?;
    let timestamp = format_timestamp(now);

    let current: Option<i64> = conn
        .query_row(
            "SELECT is_tracked FROM tdoc WHERE tdoc_number = ?",
            [tdoc_number],
            |row| row.get(0),
        )
        .optional()?;
    let Some(current_flag) = current else {
        return Err(MutationError::NotFound {
            kind: "tdoc",
            id: tdoc_number.to_owned(),
        });
    };

    let (affected_tdocs, changed_tdocs, is_tracked) = if tracked {
        let component = lineage_component(conn, tdoc_number)?;
        let affected: Vec<String> = component.into_iter().collect();
        let placeholders = vec!["?"; affected.len()].join(", ");

        let changed_sql = format!(
            "SELECT t.tdoc_number FROM tdoc t \
             WHERE t.tdoc_number IN ({placeholders}) \
               AND (t.is_tracked = 0 OR NOT EXISTS ( \
                   SELECT 1 FROM tracked_tdoc tt WHERE tt.tdoc_number = t.tdoc_number))"
        );
        let changed: Vec<String> = {
            let mut statement = conn.prepare(&changed_sql)?;
            let rows = statement
                .query_map(
                    params_from_iter(affected.iter().map(String::as_str)),
                    |row| row.get(0),
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };

        let update_sql =
            format!("UPDATE tdoc SET is_tracked = 1 WHERE tdoc_number IN ({placeholders})");
        conn.execute(
            &update_sql,
            params_from_iter(affected.iter().map(String::as_str)),
        )?;

        {
            let mut statement = conn.prepare(
                "INSERT INTO tracked_tdoc(tdoc_number, added_at, added_by, origin) \
                 VALUES (?, ?, 'user', 'manual') \
                 ON CONFLICT(tdoc_number) DO NOTHING",
            )?;
            for number in &affected {
                statement.execute(params![number, timestamp])?;
            }
        }
        (affected, changed, true)
    } else {
        let had_tracked_row: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM tracked_tdoc WHERE tdoc_number = ?",
                [tdoc_number],
                |row| row.get(0),
            )
            .optional()?;
        conn.execute(
            "UPDATE tdoc SET is_tracked = 0 WHERE tdoc_number = ?",
            [tdoc_number],
        )?;
        conn.execute(
            "DELETE FROM tracked_tdoc WHERE tdoc_number = ?",
            [tdoc_number],
        )?;
        let changed = if current_flag != 0 || had_tracked_row.is_some() {
            vec![tdoc_number.to_owned()]
        } else {
            Vec::new()
        };
        (vec![tdoc_number.to_owned()], changed, false)
    };

    insert_user_action(
        conn,
        if tracked { "track" } else { "untrack" },
        Some("tdoc"),
        Some(tdoc_number),
        None,
        &timestamp,
    )?;
    transaction.commit()?;
    Ok(TrackResult {
        tdoc_number: tdoc_number.to_owned(),
        is_tracked,
        affected_tdocs,
        changed_tdocs,
    })
}

fn map_note(row: &Row<'_>) -> rusqlite::Result<NoteSummary> {
    Ok(NoteSummary {
        id: row.get("id")?,
        target_kind: row.get("target_kind")?,
        target_ref: row.get("target_ref")?,
        body: row.get("body")?,
        author: row.get("author")?,
        source: row.get("source")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

fn load_note(conn: &Connection, note_id: i64) -> Result<NoteSummary, MutationError> {
    conn.query_row(
        "SELECT id, target_kind, target_ref, body, author, source, \
                created_at, updated_at FROM note WHERE id = ?",
        [note_id],
        map_note,
    )
    .optional()?
    .ok_or_else(|| MutationError::NotFound {
        kind: "note",
        id: note_id.to_string(),
    })
}

/// Create a note on a TDoc or working draft, recording `note_created`.
///
/// The body must not be blank; the original (untrimmed) body is stored. The
/// target is validated like legacy `require_target`.
pub fn add_note(
    conn: &Connection,
    target_kind: &str,
    target_ref: &str,
    body: &str,
    author: Option<&str>,
    source: &str,
    now: DateTime<Utc>,
) -> Result<NoteSummary, MutationError> {
    if body.trim().is_empty() {
        return Err(MutationError::EmptyNoteBody);
    }
    let transaction = MutationTransaction::begin(conn)?;
    require_target(conn, target_kind, target_ref)?;
    let timestamp = format_timestamp(now);
    conn.execute(
        "INSERT INTO note(target_kind, target_ref, body, author, source, \
                          created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
        params![
            target_kind,
            target_ref,
            body,
            author,
            source,
            timestamp,
            timestamp
        ],
    )?;
    let note_id = conn.last_insert_rowid();
    let note = load_note(conn, note_id)?;
    insert_user_action(
        conn,
        "note_created",
        Some(target_kind),
        Some(target_ref),
        Some(body),
        &timestamp,
    )?;
    transaction.commit()?;
    Ok(note)
}

/// Update a note body, recording `note_updated`.
///
/// `body = None` is the legacy no-op: the existing note is returned without
/// changing `updated_at` or recording an action. Editing uses the legacy
/// Python microsecond timestamp for `note.updated_at`; the audit row uses the
/// legacy SQLite millisecond format. A blank body or missing note returns a
/// typed error.
pub fn update_note(
    conn: &Connection,
    note_id: i64,
    body: Option<&str>,
    now: DateTime<Utc>,
) -> Result<NoteSummary, MutationError> {
    if let Some(value) = body {
        if value.trim().is_empty() {
            return Err(MutationError::EmptyNoteBody);
        }
    }
    let transaction = MutationTransaction::begin(conn)?;
    let existing = load_note(conn, note_id)?;
    let updated = match body {
        None => existing,
        Some(new_body) => {
            let updated_at = format_micros_timestamp(now);
            let action_at = format_timestamp(now);
            conn.execute(
                "UPDATE note SET body = ?, updated_at = ? WHERE id = ?",
                params![new_body, updated_at, note_id],
            )?;
            let updated = load_note(conn, note_id)?;
            insert_user_action(
                conn,
                "note_updated",
                Some(&updated.target_kind),
                Some(&updated.target_ref),
                Some(&updated.body),
                &action_at,
            )?;
            updated
        }
    };
    transaction.commit()?;
    Ok(updated)
}

/// Delete a note, recording `note_deleted` with the old body as detail.
///
/// Missing notes return [`MutationError::NotFound`] with `kind = "note"` and
/// do not record an action.
pub fn delete_note(
    conn: &Connection,
    note_id: i64,
    now: DateTime<Utc>,
) -> Result<(), MutationError> {
    let transaction = MutationTransaction::begin(conn)?;
    let existing = load_note(conn, note_id)?;
    let timestamp = format_timestamp(now);
    let deleted = conn.execute("DELETE FROM note WHERE id = ?", [note_id])?;
    if deleted == 0 {
        return Err(MutationError::NotFound {
            kind: "note",
            id: note_id.to_string(),
        });
    }
    insert_user_action(
        conn,
        "note_deleted",
        Some(&existing.target_kind),
        Some(&existing.target_ref),
        Some(&existing.body),
        &timestamp,
    )?;
    transaction.commit()?;
    Ok(())
}

/// Set, update or clear (`None`) a node's Support/Object/Clarify status.
///
/// Records `status_set` with the status spelling as detail or
/// `status_cleared` with no detail, and returns the stored status. Missing
/// or invalid targets return typed errors.
pub fn set_node_status(
    conn: &Connection,
    target_kind: &str,
    target_ref: &str,
    status: Option<NodeStatus>,
    now: DateTime<Utc>,
) -> Result<Option<NodeStatus>, MutationError> {
    let transaction = MutationTransaction::begin(conn)?;
    require_target(conn, target_kind, target_ref)?;
    let timestamp = format_timestamp(now);
    if let Some(status) = status {
        conn.execute(
            "INSERT INTO node_status(target_kind, target_ref, status, updated_at) \
             VALUES (?, ?, ?, ?) \
             ON CONFLICT(target_kind, target_ref) DO UPDATE SET \
                 status = excluded.status, updated_at = excluded.updated_at",
            params![target_kind, target_ref, status.as_str(), timestamp],
        )?;
        insert_user_action(
            conn,
            "status_set",
            Some(target_kind),
            Some(target_ref),
            Some(status.as_str()),
            &timestamp,
        )?;
    } else {
        conn.execute(
            "DELETE FROM node_status WHERE target_kind = ? AND target_ref = ?",
            params![target_kind, target_ref],
        )?;
        insert_user_action(
            conn,
            "status_cleared",
            Some(target_kind),
            Some(target_ref),
            None,
            &timestamp,
        )?;
    }
    let stored: Option<String> = conn
        .query_row(
            "SELECT status FROM node_status WHERE target_kind = ? AND target_ref = ?",
            params![target_kind, target_ref],
            |row| row.get(0),
        )
        .optional()?;
    let result = match stored.as_deref() {
        Some(value) => Some(NodeStatus::parse(value)?),
        None => None,
    };
    transaction.commit()?;
    Ok(result)
}

/// Hide or show a node, recording `node_hidden` or `node_shown`.
///
/// Hiding upserts `hidden_node` with the injected timestamp; showing deletes
/// the row. Returns the stored hidden flag. Missing or invalid targets return
/// typed errors.
pub fn set_node_hidden(
    conn: &Connection,
    target_kind: &str,
    target_ref: &str,
    hidden: bool,
    now: DateTime<Utc>,
) -> Result<bool, MutationError> {
    let transaction = MutationTransaction::begin(conn)?;
    require_target(conn, target_kind, target_ref)?;
    let timestamp = format_timestamp(now);
    if hidden {
        conn.execute(
            "INSERT INTO hidden_node(target_kind, target_ref, hidden_at) \
             VALUES (?, ?, ?) \
             ON CONFLICT(target_kind, target_ref) DO UPDATE SET \
                 hidden_at = excluded.hidden_at",
            params![target_kind, target_ref, timestamp],
        )?;
        insert_user_action(
            conn,
            "node_hidden",
            Some(target_kind),
            Some(target_ref),
            None,
            &timestamp,
        )?;
    } else {
        conn.execute(
            "DELETE FROM hidden_node WHERE target_kind = ? AND target_ref = ?",
            params![target_kind, target_ref],
        )?;
        insert_user_action(
            conn,
            "node_shown",
            Some(target_kind),
            Some(target_ref),
            None,
            &timestamp,
        )?;
    }
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM hidden_node WHERE target_kind = ? AND target_ref = ?",
            params![target_kind, target_ref],
            |row| row.get(0),
        )
        .optional()?;
    transaction.commit()?;
    Ok(exists.is_some())
}

/// Mark notification refs as seen, matching legacy `mark_notifications_seen`.
///
/// Refs are trimmed, blank refs are ignored, duplicates collapse, and each
/// unique ref is inserted with `ON CONFLICT(ref) DO NOTHING` (existing rows
/// keep their original `seen_at`). Returns the number of unique non-blank
/// refs, like the legacy repository function. This mutation intentionally
/// records no `user_action` row (legacy has no action for it).
pub fn mark_notifications_seen(
    conn: &Connection,
    refs: &[String],
    now: DateTime<Utc>,
) -> Result<usize, MutationError> {
    let unique: BTreeSet<String> = refs
        .iter()
        .map(|reference| reference.trim())
        .filter(|reference| !reference.is_empty())
        .map(str::to_owned)
        .collect();
    if unique.is_empty() {
        return Ok(0);
    }
    let transaction = MutationTransaction::begin(conn)?;
    let timestamp = format_timestamp(now);
    {
        let mut statement = conn.prepare(
            "INSERT INTO notification_seen(ref, seen_at) VALUES (?, ?) \
             ON CONFLICT(ref) DO NOTHING",
        )?;
        for reference in &unique {
            statement.execute(params![reference, timestamp])?;
        }
    }
    transaction.commit()?;
    Ok(unique.len())
}
