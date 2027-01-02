//! Mirko collaboration read models (S6-22): discovery, notifications,
//! user-action log and sync status.
//!
//! Every entry point in this module opens a short-lived read-only connection
//! through [`MirkoDb::connect_read_only`], verifies the current schema and
//! performs `SELECT` queries only. Marking notifications seen and recording
//! user actions are mutations owned by S6-23; this module never writes.
//!
//! # Legacy parity
//!
//! * [`discovery`] mirrors `repository.discovery()`
//!   (`mirko/repository.py` and `discover_new_numbers`): provisional TDocs with
//!   attached artifacts, inactive filename ghost hints and agenda-only mail
//!   without a subject mention. Items are ordered by `created_at` descending
//!   with the legacy stable section order, then optionally filtered and
//!   limited. Extra `artifacts`/`assertion`/`email` evidence is attached for
//!   the API/UI without changing the legacy scalar fields.
//! * [`notifications`] mirrors `repository.notifications()`: lineage links
//!   between tracked and untracked TDocs, new draft/inbox artifacts and
//!   decision assertions for tracked TDocs since `tracked_tdoc.added_at`, with
//!   deduplicated lineage links and `notification_seen` flags. Notification
//!   references are stable and identical to the legacy scheme: lineage is
//!   `"{source}-{target}-{kind}"`, artifact is its `logical_path`, and
//!   decision is `"decision-{assertion.id}"`. S6-23 can persist exactly these
//!   strings in `notification_seen.ref`.
//! * [`user_actions`] mirrors `repository.user_actions()` and [`log`] is the
//!   legacy `/api/log` view. Legacy `/api/log` returns the `user_action` table
//!   only; it is not a combination of `ingest_run`, `sync_state` or
//!   observations (those stay available through their own models and the TDoc
//!   timeline owned by S6-20).
//! * [`sync_status`] mirrors `repository.sync_status()` plus the new schema
//!   fields requested for the session API: `source_kind`/`endpoint_id`,
//!   all `sync_state` rows, artifact status counts, `remote_entry` fetch-state
//!   counts and a mail summary. Legacy fields (`endpoint`, `health`,
//!   timestamps, `interval_s`, `mode`, `stale`, `refresh`, `counts`,
//!   `server_time`) keep their legacy names and values.
//!
//! Timestamp ordering is lexicographic on the canonical UTC ISO strings stored
//! by the legacy schema. SQL tie-breakers (`id` or `logical_path`) make every
//! result deterministic even when timestamps collide.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, NaiveDateTime, TimeDelta, Utc};
use rusqlite::types::Value;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::db::{MirkoDb, MirkoDbError};
use crate::mail::ingest::load_mail_notification_baseline;

/// Default limit for notification and user-action queries (legacy API default).
pub const DEFAULT_COLLAB_LIMIT: usize = 100;

/// Typed errors from collaboration read models.
#[derive(Debug, Error)]
pub enum CollabError {
    #[error(transparent)]
    Db(#[from] MirkoDbError),

    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

// ---------------------------------------------------------------------------
// Discovery
// ---------------------------------------------------------------------------

/// Kind of a discovery item (`DiscoveryItem.kind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscoveryKind {
    ProvisionalTdoc,
    FilenameHint,
    AgendaMail,
}

impl DiscoveryKind {
    /// Legacy string spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ProvisionalTdoc => "provisional_tdoc",
            Self::FilenameHint => "filename_hint",
            Self::AgendaMail => "agenda_mail",
        }
    }
}

/// Suggested discovery action (`DiscoveryItem.action`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscoveryAction {
    Track,
    Promote,
}

impl DiscoveryAction {
    /// Legacy string spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Track => "track",
            Self::Promote => "promote",
        }
    }
}

/// One artifact attached to a provisional TDoc in discovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveryArtifact {
    pub id: i64,
    pub tdoc_number: String,
    pub kind: String,
    pub logical_path: String,
    pub filename: String,
    pub status: String,
    pub blob_hash: Option<String>,
    pub remote_size: Option<i64>,
    pub remote_mtime: Option<String>,
    pub first_seen_at: String,
    pub last_seen_at: String,
    pub source_kind: String,
    pub endpoint_id: Option<String>,
}

/// Inactive filename assertion evidence attached to a filename hint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiscoveryAssertion {
    pub id: i64,
    pub subject_kind: String,
    pub subject_ref: String,
    pub predicate: String,
    pub object_kind: Option<String>,
    pub object_ref: Option<String>,
    pub value: Option<String>,
    pub source: String,
    pub source_ref: Option<String>,
    pub confidence: f64,
    pub verified: bool,
    pub active: bool,
    pub muted: bool,
    pub observed_at: String,
    pub detail: Option<String>,
}

/// Mail evidence attached to an agenda-only mail discovery item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveryEmail {
    pub id: i64,
    pub message_id: String,
    pub thread_id: Option<i64>,
    pub subject: Option<String>,
    pub from_addr: Option<String>,
    pub to_addrs: Option<String>,
    pub cc_addrs: Option<String>,
    pub date_utc: Option<String>,
    pub agenda_item: Option<String>,
    pub meeting_id: Option<String>,
    pub ingested_at: String,
}

/// One discovery item, preserving the legacy `DiscoveryItem` JSON fields and
/// adding structured evidence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiscoveryItem {
    pub kind: DiscoveryKind,
    #[serde(rename = "ref")]
    pub reference: String,
    pub title: String,
    pub detail: Option<String>,
    pub tdocs: Vec<String>,
    pub agenda_item: Option<String>,
    pub confidence: f64,
    pub created_at: Option<String>,
    pub action: Option<DiscoveryAction>,
    pub assertion_id: Option<i64>,
    pub artifact_count: usize,
    pub artifacts: Vec<DiscoveryArtifact>,
    pub assertion: Option<DiscoveryAssertion>,
    pub email: Option<DiscoveryEmail>,
}

/// Optional filters and limit for [`discovery`]. The default returns the full
/// legacy discovery view.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscoveryQuery {
    pub kind: Option<DiscoveryKind>,
    pub action: Option<DiscoveryAction>,
    /// Match items whose `tdocs` contains this TDoc number.
    pub tdoc: Option<String>,
    pub agenda_item: Option<String>,
    /// Truncate after ordering and filtering; `Some(0)` returns nothing.
    pub limit: Option<usize>,
}

impl DiscoveryQuery {
    /// Empty query equivalent to the legacy `/api/discovery` response.
    pub fn legacy() -> Self {
        Self::default()
    }
}

/// Build the discovery view from `db` using a short-lived read-only
/// connection.
pub fn discovery(db: &MirkoDb, query: &DiscoveryQuery) -> Result<Vec<DiscoveryItem>, CollabError> {
    let connection = db.connect_read_only()?;
    discovery_on_connection(&connection, query)
}

fn discovery_on_connection(
    connection: &Connection,
    query: &DiscoveryQuery,
) -> Result<Vec<DiscoveryItem>, CollabError> {
    let mut items: Vec<DiscoveryItem> = Vec::new();

    // Provisional TDocs with at least one attached artifact, ordered exactly
    // like legacy discover_new_numbers (first_seen_at, tdoc_number).
    let mut provisional: Vec<(String, String)> = Vec::new();
    {
        let mut statement = connection.prepare(
            "SELECT t.tdoc_number, t.first_seen_at \
             FROM tdoc t JOIN artifact a ON a.tdoc_number = t.tdoc_number \
             WHERE t.is_provisional = 1 \
             GROUP BY t.tdoc_number, t.first_seen_at \
             ORDER BY t.first_seen_at, t.tdoc_number",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            provisional.push(row?);
        }
    }

    let mut artifacts_by_tdoc: BTreeMap<String, Vec<DiscoveryArtifact>> = BTreeMap::new();
    {
        let mut statement = connection.prepare(
            "SELECT a.id, a.tdoc_number, a.kind, a.logical_path, a.filename, \
                    a.status, a.blob_hash, a.remote_size, a.remote_mtime, \
                    a.first_seen_at, a.last_seen_at, a.source_kind, a.endpoint_id \
             FROM artifact a JOIN tdoc t ON t.tdoc_number = a.tdoc_number \
             WHERE t.is_provisional = 1 \
             ORDER BY a.tdoc_number, a.logical_path, a.id",
        )?;
        let rows = statement.query_map([], read_discovery_artifact)?;
        for row in rows {
            let artifact = row?;
            artifacts_by_tdoc
                .entry(artifact.tdoc_number.clone())
                .or_default()
                .push(artifact);
        }
    }

    for (tdoc_number, first_seen_at) in provisional {
        let artifacts = artifacts_by_tdoc.remove(&tdoc_number).unwrap_or_default();
        let mut filenames: Vec<String> = artifacts
            .iter()
            .map(|artifact| posix_basename(&artifact.logical_path))
            .collect();
        filenames.sort();
        items.push(DiscoveryItem {
            kind: DiscoveryKind::ProvisionalTdoc,
            reference: tdoc_number.clone(),
            title: format!("{tdoc_number} (provisional)"),
            detail: Some(filenames.join(", ")),
            tdocs: vec![tdoc_number],
            agenda_item: None,
            confidence: 0.7,
            created_at: Some(first_seen_at),
            action: Some(DiscoveryAction::Track),
            assertion_id: None,
            artifact_count: artifacts.len(),
            artifacts,
            assertion: None,
            email: None,
        });
    }

    // Inactive filename ghost hints.
    {
        let mut statement = connection.prepare(
            "SELECT id, subject_kind, subject_ref, predicate, object_kind, \
                    object_ref, value, source, source_ref, confidence, verified, \
                    active, muted, observed_at, detail \
             FROM assertion \
             WHERE source = 'filename' AND active = 0 \
             ORDER BY observed_at DESC, id DESC",
        )?;
        let rows = statement.query_map([], read_discovery_assertion)?;
        for row in rows {
            let assertion = row?;
            let reference = match assertion.source_ref.as_deref() {
                Some(source_ref) if !source_ref.is_empty() => source_ref.to_owned(),
                _ => assertion.id.to_string(),
            };
            let object_display = assertion.object_ref.as_deref().unwrap_or("None");
            let mut tdocs = vec![assertion.subject_ref.clone()];
            if let Some(object_ref) = &assertion.object_ref {
                tdocs.push(object_ref.clone());
            }
            items.push(DiscoveryItem {
                kind: DiscoveryKind::FilenameHint,
                reference,
                title: format!("{} → {}", assertion.subject_ref, object_display),
                detail: assertion.detail.clone(),
                tdocs,
                agenda_item: None,
                confidence: assertion.confidence,
                created_at: Some(assertion.observed_at.clone()),
                action: Some(DiscoveryAction::Promote),
                assertion_id: Some(assertion.id),
                artifact_count: 0,
                artifacts: Vec::new(),
                assertion: Some(assertion),
                email: None,
            });
        }
    }

    // Agenda-only mail without a subject mention.
    {
        let mut statement = connection.prepare(
            "SELECT e.id, e.message_id, e.thread_id, e.subject, e.from_addr, \
                    e.to_addrs, e.cc_addrs, e.date_utc, e.agenda_item, \
                    e.meeting_id, e.ingested_at \
             FROM email e \
             WHERE e.agenda_item IS NOT NULL \
               AND NOT EXISTS (SELECT 1 FROM email_mention m \
                               WHERE m.email_id = e.id AND m.scope = 'subject') \
             ORDER BY e.date_utc DESC, e.id DESC",
        )?;
        let rows = statement.query_map([], read_discovery_email)?;
        for row in rows {
            let email = row?;
            let created_at = match email.date_utc.as_deref() {
                Some(date) if !date.is_empty() => Some(date.to_owned()),
                _ => Some(email.ingested_at.clone()),
            };
            items.push(DiscoveryItem {
                kind: DiscoveryKind::AgendaMail,
                reference: email.id.to_string(),
                title: email.subject.clone().unwrap_or_default(),
                detail: email.from_addr.clone(),
                tdocs: Vec::new(),
                agenda_item: email.agenda_item.clone(),
                confidence: 0.4,
                created_at,
                action: None,
                assertion_id: None,
                artifact_count: 0,
                artifacts: Vec::new(),
                assertion: None,
                email: Some(email),
            });
        }
    }

    // Legacy stable sort by created_at descending (empty string for None).
    items.sort_by(|left, right| {
        let left_created = left.created_at.as_deref().unwrap_or("");
        let right_created = right.created_at.as_deref().unwrap_or("");
        right_created.cmp(left_created)
    });

    if let Some(kind) = query.kind {
        items.retain(|item| item.kind == kind);
    }
    if let Some(action) = query.action {
        items.retain(|item| item.action == Some(action));
    }
    if let Some(tdoc) = &query.tdoc {
        items.retain(|item| item.tdocs.iter().any(|candidate| candidate == tdoc));
    }
    if let Some(agenda_item) = &query.agenda_item {
        items.retain(|item| item.agenda_item.as_deref() == Some(agenda_item.as_str()));
    }
    if let Some(limit) = query.limit {
        items.truncate(limit);
    }
    Ok(items)
}

fn read_discovery_artifact(row: &Row<'_>) -> rusqlite::Result<DiscoveryArtifact> {
    Ok(DiscoveryArtifact {
        id: row.get(0)?,
        tdoc_number: row.get(1)?,
        kind: row.get(2)?,
        logical_path: row.get(3)?,
        filename: row.get(4)?,
        status: row.get(5)?,
        blob_hash: row.get(6)?,
        remote_size: row.get(7)?,
        remote_mtime: row.get(8)?,
        first_seen_at: row.get(9)?,
        last_seen_at: row.get(10)?,
        source_kind: row.get(11)?,
        endpoint_id: row.get(12)?,
    })
}

fn read_discovery_assertion(row: &Row<'_>) -> rusqlite::Result<DiscoveryAssertion> {
    Ok(DiscoveryAssertion {
        id: row.get(0)?,
        subject_kind: row.get(1)?,
        subject_ref: row.get(2)?,
        predicate: row.get(3)?,
        object_kind: row.get(4)?,
        object_ref: row.get(5)?,
        value: row.get(6)?,
        source: row.get(7)?,
        source_ref: row.get(8)?,
        confidence: row.get(9)?,
        verified: row.get::<_, i64>(10)? != 0,
        active: row.get::<_, i64>(11)? != 0,
        muted: row.get::<_, i64>(12)? != 0,
        observed_at: row.get(13)?,
        detail: row.get(14)?,
    })
}

fn read_discovery_email(row: &Row<'_>) -> rusqlite::Result<DiscoveryEmail> {
    Ok(DiscoveryEmail {
        id: row.get(0)?,
        message_id: row.get(1)?,
        thread_id: row.get(2)?,
        subject: row.get(3)?,
        from_addr: row.get(4)?,
        to_addrs: row.get(5)?,
        cc_addrs: row.get(6)?,
        date_utc: row.get(7)?,
        agenda_item: row.get(8)?,
        meeting_id: row.get(9)?,
        ingested_at: row.get(10)?,
    })
}

fn posix_basename(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    trimmed.rsplit('/').next().unwrap_or(trimmed).to_owned()
}

// ---------------------------------------------------------------------------
// Notifications
// ---------------------------------------------------------------------------

/// Kind of notification item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationKind {
    Lineage,
    Artifact,
    Decision,
    Mail,
}

impl NotificationKind {
    /// Stable string spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lineage => "lineage",
            Self::Artifact => "artifact",
            Self::Decision => "decision",
            Self::Mail => "mail",
        }
    }
}

/// Optional notification action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationAction {
    Track,
}

/// One notification, matching the legacy `NotificationItem` response fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationItem {
    pub kind: NotificationKind,
    #[serde(rename = "ref")]
    pub reference: String,
    pub title: String,
    pub detail: Option<String>,
    pub tdocs: Vec<String>,
    pub tdoc_titles: BTreeMap<String, String>,
    pub agenda_item: Option<String>,
    pub created_at: Option<String>,
    pub action: Option<NotificationAction>,
    pub action_ref: Option<String>,
    pub seen: bool,
}

/// Options for [`notifications`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationQuery {
    /// Maximum number of items returned (legacy default 100).
    pub limit: usize,
    /// When true, only notifications without a `notification_seen` row are
    /// returned before applying `limit`.
    pub only_unseen: bool,
}

impl Default for NotificationQuery {
    fn default() -> Self {
        Self {
            limit: DEFAULT_COLLAB_LIMIT,
            only_unseen: false,
        }
    }
}

impl NotificationQuery {
    /// Legacy query: newest 100 notifications, including seen ones.
    pub fn legacy() -> Self {
        Self::default()
    }
}

#[derive(Debug, Clone)]
struct TdocNode {
    title: Option<String>,
    agenda_item: Option<String>,
    first_seen_at: String,
}

/// Build notifications from `db` using a short-lived read-only connection.
pub fn notifications(
    db: &MirkoDb,
    query: &NotificationQuery,
) -> Result<Vec<NotificationItem>, CollabError> {
    let connection = db.connect_read_only()?;
    notifications_on_connection(&connection, query)
}

fn notifications_on_connection(
    connection: &Connection,
    query: &NotificationQuery,
) -> Result<Vec<NotificationItem>, CollabError> {
    let mut tracked: BTreeMap<String, String> = BTreeMap::new();
    {
        let mut statement = connection.prepare(
            "SELECT t.tdoc_number, tt.added_at \
             FROM tdoc t JOIN tracked_tdoc tt ON tt.tdoc_number = t.tdoc_number \
             WHERE t.is_tracked = 1",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (tdoc_number, added_at) = row?;
            tracked.insert(tdoc_number, added_at);
        }
    }
    let mut items: Vec<NotificationItem> = Vec::new();
    let mut node_cache: BTreeMap<String, Option<TdocNode>> = BTreeMap::new();

    #[derive(Debug)]
    struct EdgeRow {
        source: String,
        target: String,
        kind: String,
        confidence: f64,
        observed_at: String,
    }

    let mut edges: Vec<EdgeRow> = Vec::new();
    {
        let mut statement = connection.prepare(
            "SELECT source, target, kind, confidence, observed_at \
             FROM edge_current \
             ORDER BY observed_at DESC, assertion_id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(EdgeRow {
                source: row.get(0)?,
                target: row.get(1)?,
                kind: row.get(2)?,
                confidence: row.get(3)?,
                observed_at: row.get(4)?,
            })
        })?;
        for row in rows {
            edges.push(row?);
        }
    }

    let mut seen_links: BTreeSet<(String, String, String)> = BTreeSet::new();
    for edge in edges {
        let link_key = (edge.source.clone(), edge.target.clone(), edge.kind.clone());
        if !seen_links.insert(link_key) {
            continue;
        }
        let source_tracked = tracked.contains_key(&edge.source);
        let target_tracked = tracked.contains_key(&edge.target);
        if source_tracked == target_tracked {
            continue;
        }
        let (tracked_side, other) = if source_tracked {
            (edge.source.clone(), edge.target.clone())
        } else {
            (edge.target.clone(), edge.source.clone())
        };
        let Some(other_node) = load_node(connection, &mut node_cache, &other)? else {
            continue;
        };
        let created_at = if edge.observed_at >= other_node.first_seen_at {
            edge.observed_at.clone()
        } else {
            other_node.first_seen_at.clone()
        };
        let tracked_added = tracked.get(&tracked_side).map(String::as_str).unwrap_or("");
        if created_at.as_str() < tracked_added {
            continue;
        }
        let tracked_node = load_node(connection, &mut node_cache, &tracked_side)?;
        let mut tdoc_titles = BTreeMap::new();
        if let Some(node) = &tracked_node {
            if let Some(title) = node.title.as_ref().filter(|title| !title.is_empty()) {
                tdoc_titles.insert(tracked_side.clone(), title.clone());
            }
        }
        if let Some(title) = other_node.title.as_ref().filter(|title| !title.is_empty()) {
            tdoc_titles.insert(other.clone(), title.clone());
        }
        let percent = (edge.confidence * 100.0).round_ties_even() as i64;
        items.push(NotificationItem {
            kind: NotificationKind::Lineage,
            reference: format!("{}-{}-{}", edge.source, edge.target, edge.kind),
            title: format!("New link to {other}"),
            detail: Some(format!(
                "{} with tracked {tracked_side} ({percent}%)",
                edge.kind
            )),
            tdocs: vec![tracked_side, other.clone()],
            tdoc_titles,
            agenda_item: other_node.agenda_item,
            created_at: Some(created_at),
            action: Some(NotificationAction::Track),
            action_ref: Some(other),
            seen: false,
        });
    }

    {
        let mut statement = connection.prepare(
            "SELECT a.tdoc_number, a.filename, a.logical_path, a.remote_mtime, \
                    a.first_seen_at, t.agenda_item \
             FROM artifact a \
             JOIN tracked_tdoc tt ON tt.tdoc_number = a.tdoc_number \
             JOIN tdoc t ON t.tdoc_number = a.tdoc_number \
             WHERE a.kind IN ('working_draft', 'inbox_document') \
               AND a.first_seen_at >= tt.added_at \
             ORDER BY a.first_seen_at DESC, a.id DESC",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        })?;
        for row in rows {
            let (tdoc_number, filename, logical_path, remote_mtime, first_seen_at, agenda_item) =
                row?;
            let filename = if filename.is_empty() {
                logical_path.clone()
            } else {
                filename
            };
            let mut detail = filename.clone();
            if let Some(stamp) = remote_mtime.as_deref().filter(|stamp| !stamp.is_empty()) {
                detail.push_str(" · FTP ");
                detail.push_str(stamp);
            }
            let mut tdoc_titles = BTreeMap::new();
            tdoc_titles.insert(tdoc_number.clone(), filename);
            items.push(NotificationItem {
                kind: NotificationKind::Artifact,
                reference: logical_path,
                title: format!("New file for {tdoc_number}"),
                detail: Some(detail),
                tdocs: vec![tdoc_number],
                tdoc_titles,
                agenda_item,
                created_at: Some(first_seen_at),
                action: None,
                action_ref: None,
                seen: false,
            });
        }
    }

    {
        let mut statement = connection.prepare(
            "SELECT a.id, a.subject_ref, a.value, a.source, a.observed_at, \
                    t.title, t.agenda_item \
             FROM assertion a \
             JOIN tracked_tdoc tt ON tt.tdoc_number = a.subject_ref \
             JOIN tdoc t ON t.tdoc_number = a.subject_ref \
             WHERE a.subject_kind = 'tdoc' AND a.predicate = 'decision' \
               AND a.active = 1 AND a.muted = 0 AND a.value IS NOT NULL \
               AND a.observed_at >= tt.added_at \
             ORDER BY a.observed_at DESC, a.id DESC",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
            ))
        })?;
        for row in rows {
            let (id, subject_ref, value, source, observed_at, title, agenda_item) = row?;
            let mut tdoc_titles = BTreeMap::new();
            if let Some(title) = title.filter(|title| !title.is_empty()) {
                tdoc_titles.insert(subject_ref.clone(), title);
            }
            items.push(NotificationItem {
                kind: NotificationKind::Decision,
                reference: format!("decision-{id}"),
                title: format!("{subject_ref} is now {value}"),
                detail: Some(format!("via {source}")),
                tdocs: vec![subject_ref],
                tdoc_titles,
                agenda_item,
                created_at: Some(observed_at),
                action: None,
                action_ref: None,
                seen: false,
            });
        }
    }

    if let Some(baseline) = load_mail_notification_baseline(connection)? {
        let mut statement = connection.prepare(
            "SELECT id, subject, from_addr, date_utc, ingested_at, agenda_item \
             FROM email WHERE id > ?1 \
             ORDER BY ingested_at DESC, id DESC",
        )?;
        let rows = statement.query_map([baseline], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        })?;
        for row in rows {
            let (id, subject, from_addr, date_utc, ingested_at, agenda_item) = row?;
            let subject = subject.unwrap_or_default();
            let subject = subject.trim();
            let title = if subject.is_empty() {
                "New mail".to_owned()
            } else {
                format!("New mail: {subject}")
            };
            let from = from_addr
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or("unknown sender");
            let when = date_utc
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or(ingested_at.as_str());
            items.push(NotificationItem {
                kind: NotificationKind::Mail,
                reference: format!("mail-{id}"),
                title,
                detail: Some(format!("{from} · {when}")),
                tdocs: Vec::new(),
                tdoc_titles: BTreeMap::new(),
                agenda_item,
                created_at: Some(ingested_at),
                action: None,
                action_ref: None,
                seen: false,
            });
        }
    }

    let mut seen_refs: BTreeSet<String> = BTreeSet::new();
    {
        let mut statement = connection.prepare("SELECT ref FROM notification_seen")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        for row in rows {
            seen_refs.insert(row?);
        }
    }

    // Legacy stable sort by created_at descending: equal timestamps keep the
    // section insertion order lineage -> artifact -> decision.
    items.sort_by(|left, right| {
        let left_created = left.created_at.as_deref().unwrap_or("");
        let right_created = right.created_at.as_deref().unwrap_or("");
        right_created.cmp(left_created)
    });
    for item in &mut items {
        item.seen = seen_refs.contains(&item.reference);
    }
    if query.only_unseen {
        items.retain(|item| !item.seen);
    }
    items.truncate(query.limit);
    Ok(items)
}

fn load_node(
    connection: &Connection,
    cache: &mut BTreeMap<String, Option<TdocNode>>,
    tdoc_number: &str,
) -> rusqlite::Result<Option<TdocNode>> {
    if let Some(node) = cache.get(tdoc_number) {
        return Ok(node.clone());
    }
    let node = connection
        .query_row(
            "SELECT title, agenda_item, first_seen_at FROM tdoc \
             WHERE tdoc_number = ?1",
            params![tdoc_number],
            |row| {
                Ok(TdocNode {
                    title: row.get(0)?,
                    agenda_item: row.get(1)?,
                    first_seen_at: row.get(2)?,
                })
            },
        )
        .optional()?;
    cache.insert(tdoc_number.to_owned(), node.clone());
    Ok(node)
}

// ---------------------------------------------------------------------------
// User actions / legacy /api/log
// ---------------------------------------------------------------------------

/// One `user_action` row (legacy `UserActionItem`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserAction {
    pub id: i64,
    pub action: String,
    pub target_kind: Option<String>,
    pub target_ref: Option<String>,
    pub detail: Option<String>,
    pub created_at: Option<String>,
}

/// Ordering for [`user_actions`] / [`log`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserActionOrder {
    /// Legacy default: `created_at DESC, id DESC`.
    #[default]
    NewestFirst,
    /// `created_at ASC, id ASC`.
    OldestFirst,
}

/// Filters, ordering and limit for [`user_actions`] / [`log`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UserActionQuery {
    pub action: Option<String>,
    pub target_kind: Option<String>,
    pub target_ref: Option<String>,
    pub order: UserActionOrder,
    pub limit: usize,
}

impl Default for UserActionQuery {
    fn default() -> Self {
        Self {
            action: None,
            target_kind: None,
            target_ref: None,
            order: UserActionOrder::NewestFirst,
            limit: DEFAULT_COLLAB_LIMIT,
        }
    }
}

impl UserActionQuery {
    /// Legacy `/api/log` query: newest 100 rows without filters.
    pub fn legacy() -> Self {
        Self::default()
    }
}

/// Query the `user_action` log using a short-lived read-only connection.
pub fn user_actions(db: &MirkoDb, query: &UserActionQuery) -> Result<Vec<UserAction>, CollabError> {
    let connection = db.connect_read_only()?;
    user_actions_on_connection(&connection, query)
}

fn user_actions_on_connection(
    connection: &Connection,
    query: &UserActionQuery,
) -> Result<Vec<UserAction>, CollabError> {
    let mut sql = String::from(
        "SELECT id, action, target_kind, target_ref, detail, created_at \
         FROM user_action",
    );
    let mut clauses: Vec<String> = Vec::new();
    let mut values: Vec<Value> = Vec::new();
    if let Some(action) = &query.action {
        values.push(Value::Text(action.clone()));
        clauses.push(format!("action = ?{}", values.len()));
    }
    if let Some(target_kind) = &query.target_kind {
        values.push(Value::Text(target_kind.clone()));
        clauses.push(format!("target_kind = ?{}", values.len()));
    }
    if let Some(target_ref) = &query.target_ref {
        values.push(Value::Text(target_ref.clone()));
        clauses.push(format!("target_ref = ?{}", values.len()));
    }
    if !clauses.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&clauses.join(" AND "));
    }
    match query.order {
        UserActionOrder::NewestFirst => sql.push_str(" ORDER BY created_at DESC, id DESC"),
        UserActionOrder::OldestFirst => sql.push_str(" ORDER BY created_at ASC, id ASC"),
    }
    values.push(Value::Integer(
        i64::try_from(query.limit).unwrap_or(i64::MAX),
    ));
    sql.push_str(&format!(" LIMIT ?{}", values.len()));

    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map(params_from_iter(values.iter()), |row| {
        Ok(UserAction {
            id: row.get(0)?,
            action: row.get(1)?,
            target_kind: row.get(2)?,
            target_ref: row.get(3)?,
            detail: row.get(4)?,
            created_at: row.get(5)?,
        })
    })?;
    let mut items = Vec::new();
    for row in rows {
        items.push(row?);
    }
    Ok(items)
}

/// Legacy `/api/log` view.
///
/// Legacy `/api/log` returns exactly `user_actions()` over the `user_action`
/// table (newest first, default limit 100). It is not a combined view of
/// `ingest_run`, `sync_state` or artifact observations; those remain separate
/// read models and the TDoc timeline is owned by S6-20.
pub fn log(db: &MirkoDb, query: &UserActionQuery) -> Result<Vec<UserAction>, CollabError> {
    user_actions(db, query)
}

// ---------------------------------------------------------------------------
// Sync status
// ---------------------------------------------------------------------------

/// One `sync_state` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncStateRow {
    pub source_kind: String,
    pub endpoint_id: String,
    pub health: String,
    pub last_attempt_at: Option<String>,
    pub last_success_at: Option<String>,
    pub last_error: Option<String>,
    pub next_due_at: Option<String>,
}

/// Legacy `refresh` timestamps: latest observation/ingest time per source.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SyncRefreshStatus {
    pub drafts: Option<String>,
    pub inbox: Option<String>,
    pub agenda: Option<String>,
    pub mail: Option<String>,
}

/// Legacy database count summary.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SyncCounts {
    pub tdocs: i64,
    pub artifacts: i64,
    pub emails: i64,
    pub open_conflicts: i64,
}

/// Artifact counts by status.
///
/// `pending` counts both `remote` (the legacy deferred/lazy artifact status)
/// and any literal `pending` status. `other` counts any other status value.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SyncArtifactCounts {
    pub total: i64,
    pub present: i64,
    pub pending: i64,
    pub failed: i64,
    pub missing: i64,
    pub other: i64,
}

/// `remote_entry` counts by fetch state and missing marker.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SyncRemoteEntryCounts {
    pub total: i64,
    pub cached: i64,
    pub pending: i64,
    pub other: i64,
    /// Rows with `missing_since IS NOT NULL` (not mutually exclusive with the
    /// fetch-state buckets).
    pub missing: i64,
}

/// Mail table summary included in sync status.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SyncMailSummary {
    pub emails: i64,
    pub threads: i64,
    pub mentions: i64,
    pub with_agenda_item: i64,
    pub last_ingested_at: Option<String>,
    pub latest_email_date: Option<String>,
}

/// Sync status response. Fields up to `counts` preserve the legacy
/// `/api/sync/status` JSON shape; the remaining fields expose the new schema
/// additions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncStatus {
    pub source_kind: Option<String>,
    /// Legacy field name (`endpoint`).
    pub endpoint: String,
    /// Same value as `endpoint`; explicit alias for typed clients.
    pub endpoint_id: String,
    pub health: String,
    pub last_attempt_at: Option<String>,
    pub last_success_at: Option<String>,
    pub next_due_at: Option<String>,
    pub last_error: Option<String>,
    pub interval_s: i64,
    pub mode: String,
    pub stale: bool,
    pub refresh: SyncRefreshStatus,
    pub counts: SyncCounts,
    pub artifacts: SyncArtifactCounts,
    pub remote_entries: SyncRemoteEntryCounts,
    pub mail: SyncMailSummary,
    /// All `sync_state` rows, ordered by `(source_kind, endpoint_id)`.
    pub states: Vec<SyncStateRow>,
    pub server_time: String,
}

/// Query for [`sync_status`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncStatusQuery {
    pub endpoint_id: String,
    /// Optional source-kind selector when several rows share an endpoint id.
    pub source_kind: Option<String>,
    pub poll_interval_s: i64,
    pub poll_mode: String,
    pub now: DateTime<Utc>,
}

impl SyncStatusQuery {
    /// Build a query using the current UTC time.
    pub fn new(
        endpoint_id: impl Into<String>,
        poll_interval_s: i64,
        poll_mode: impl Into<String>,
    ) -> Self {
        Self {
            endpoint_id: endpoint_id.into(),
            source_kind: None,
            poll_interval_s,
            poll_mode: poll_mode.into(),
            now: utc_now(),
        }
    }

    /// Restrict state-row selection to one `source_kind`.
    pub fn with_source_kind(mut self, source_kind: impl Into<String>) -> Self {
        self.source_kind = Some(source_kind.into());
        self
    }

    /// Inject a deterministic clock (tests/API clock).
    pub fn with_now(mut self, now: DateTime<Utc>) -> Self {
        self.now = now;
        self
    }
}

/// Compute sync status from `db` using a short-lived read-only connection.
pub fn sync_status(db: &MirkoDb, query: &SyncStatusQuery) -> Result<SyncStatus, CollabError> {
    let connection = db.connect_read_only()?;
    sync_status_on_connection(&connection, query)
}

fn sync_status_on_connection(
    connection: &Connection,
    query: &SyncStatusQuery,
) -> Result<SyncStatus, CollabError> {
    let states = load_sync_state_rows(connection)?;
    let selected = states
        .iter()
        .find(|state| {
            state.endpoint_id == query.endpoint_id
                && query
                    .source_kind
                    .as_deref()
                    .is_none_or(|kind| state.source_kind == kind)
        })
        .cloned();

    let refresh = SyncRefreshStatus {
        drafts: max_timestamp(
            connection,
            "SELECT MAX(o.observed_at) \
             FROM artifact_observation o \
             JOIN artifact a ON a.id = o.artifact_id \
             WHERE a.kind = 'working_draft'",
        )?,
        inbox: max_timestamp(
            connection,
            "SELECT MAX(o.observed_at) \
             FROM artifact_observation o \
             JOIN artifact a ON a.id = o.artifact_id \
             WHERE a.kind = 'inbox_document'",
        )?,
        agenda: max_timestamp(
            connection,
            "SELECT MAX(fetched_at) FROM ingest_run WHERE kind = 'agenda_html'",
        )?,
        mail: max_timestamp(connection, "SELECT MAX(ingested_at) FROM email")?,
    };
    let last_sync = max_timestamp(
        connection,
        "SELECT MAX(observed_at) FROM artifact_observation",
    )?;
    let mut next_due = last_sync
        .as_deref()
        .and_then(|timestamp| next_due_from(timestamp, query.poll_interval_s));

    let (source_kind, health, last_attempt_at, last_success_at, last_error) =
        if let Some(state) = &selected {
            if let Some(stored_next) = state
                .next_due_at
                .as_deref()
                .filter(|stored| !stored.is_empty())
            {
                next_due = Some(stored_next.to_owned());
            }
            (
                Some(state.source_kind.clone()),
                state.health.clone(),
                state.last_attempt_at.clone(),
                state.last_success_at.clone(),
                state.last_error.clone(),
            )
        } else {
            (
                query.source_kind.clone(),
                if last_sync.is_some() {
                    "ok".to_owned()
                } else {
                    "unknown".to_owned()
                },
                None,
                last_sync.clone(),
                None,
            )
        };

    let counts = SyncCounts {
        tdocs: count(connection, "SELECT COUNT(*) FROM tdoc")?,
        artifacts: count(connection, "SELECT COUNT(*) FROM artifact")?,
        emails: count(connection, "SELECT COUNT(*) FROM email")?,
        open_conflicts: count(
            connection,
            "SELECT COUNT(*) FROM conflict WHERE status = 'open'",
        )?,
    };

    let artifacts = load_artifact_counts(connection, counts.artifacts)?;
    let remote_entries = load_remote_entry_counts(connection)?;
    let mail = SyncMailSummary {
        emails: counts.emails,
        threads: count(connection, "SELECT COUNT(*) FROM thread")?,
        mentions: count(connection, "SELECT COUNT(*) FROM email_mention")?,
        with_agenda_item: count(
            connection,
            "SELECT COUNT(*) FROM email WHERE agenda_item IS NOT NULL",
        )?,
        last_ingested_at: refresh.mail.clone(),
        latest_email_date: max_timestamp(connection, "SELECT MAX(date_utc) FROM email")?,
    };

    Ok(SyncStatus {
        source_kind,
        endpoint: query.endpoint_id.clone(),
        endpoint_id: query.endpoint_id.clone(),
        health,
        last_attempt_at,
        last_success_at,
        next_due_at: next_due,
        last_error,
        interval_s: query.poll_interval_s,
        mode: query.poll_mode.clone(),
        stale: last_sync.is_none(),
        refresh,
        counts,
        artifacts,
        remote_entries,
        mail,
        states,
        server_time: query.now.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string(),
    })
}

fn load_sync_state_rows(connection: &Connection) -> rusqlite::Result<Vec<SyncStateRow>> {
    let mut statement = connection.prepare(
        "SELECT source_kind, endpoint_id, health, last_attempt_at, \
                last_success_at, last_error, next_due_at \
         FROM sync_state \
         ORDER BY source_kind, endpoint_id",
    )?;
    let rows = statement.query_map([], |row| {
        Ok(SyncStateRow {
            source_kind: row.get(0)?,
            endpoint_id: row.get(1)?,
            health: row.get(2)?,
            last_attempt_at: row.get(3)?,
            last_success_at: row.get(4)?,
            last_error: row.get(5)?,
            next_due_at: row.get(6)?,
        })
    })?;
    let mut states = Vec::new();
    for row in rows {
        states.push(row?);
    }
    Ok(states)
}

fn load_artifact_counts(
    connection: &Connection,
    total: i64,
) -> rusqlite::Result<SyncArtifactCounts> {
    let mut by_status: BTreeMap<String, i64> = BTreeMap::new();
    {
        let mut statement =
            connection.prepare("SELECT status, COUNT(*) FROM artifact GROUP BY status")?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (status, count) = row?;
            by_status.insert(status, count);
        }
    }
    let lookup = |name: &str| by_status.get(name).copied().unwrap_or(0);
    let present = lookup("present");
    let pending = lookup("remote") + lookup("pending");
    let failed = lookup("failed");
    let missing = lookup("missing");
    let other = total
        .saturating_sub(present)
        .saturating_sub(pending)
        .saturating_sub(failed)
        .saturating_sub(missing);
    Ok(SyncArtifactCounts {
        total,
        present,
        pending,
        failed,
        missing,
        other,
    })
}

fn load_remote_entry_counts(connection: &Connection) -> rusqlite::Result<SyncRemoteEntryCounts> {
    let total = count(connection, "SELECT COUNT(*) FROM remote_entry")?;
    let cached = count(
        connection,
        "SELECT COUNT(*) FROM remote_entry WHERE fetch_state = 'cached'",
    )?;
    let pending = count(
        connection,
        "SELECT COUNT(*) FROM remote_entry WHERE fetch_state = 'pending'",
    )?;
    let other = total.saturating_sub(cached).saturating_sub(pending);
    let missing = count(
        connection,
        "SELECT COUNT(*) FROM remote_entry WHERE missing_since IS NOT NULL",
    )?;
    Ok(SyncRemoteEntryCounts {
        total,
        cached,
        pending,
        other,
        missing,
    })
}

fn max_timestamp(connection: &Connection, sql: &str) -> rusqlite::Result<Option<String>> {
    connection.query_row(sql, [], |row| row.get::<_, Option<String>>(0))
}

fn count(connection: &Connection, sql: &str) -> rusqlite::Result<i64> {
    connection.query_row(sql, [], |row| row.get(0))
}

fn utc_now() -> DateTime<Utc> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = i64::try_from(duration.as_secs()).unwrap_or(i64::MAX);
    DateTime::<Utc>::from_timestamp(seconds, duration.subsec_nanos())
        .unwrap_or(DateTime::<Utc>::UNIX_EPOCH)
}

fn next_due_from(last_sync: &str, poll_interval_s: i64) -> Option<String> {
    let parsed = NaiveDateTime::parse_from_str(last_sync, "%Y-%m-%dT%H:%M:%S.%fZ").ok()?;
    let interval = TimeDelta::try_seconds(poll_interval_s)?;
    let next_due = parsed.checked_add_signed(interval)?;
    Some(next_due.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_and_notification_kinds_match_legacy_strings() {
        assert_eq!(DiscoveryKind::ProvisionalTdoc.as_str(), "provisional_tdoc");
        assert_eq!(DiscoveryKind::FilenameHint.as_str(), "filename_hint");
        assert_eq!(DiscoveryKind::AgendaMail.as_str(), "agenda_mail");
        assert_eq!(DiscoveryAction::Track.as_str(), "track");
        assert_eq!(DiscoveryAction::Promote.as_str(), "promote");
        assert_eq!(NotificationKind::Lineage.as_str(), "lineage");
        assert_eq!(NotificationKind::Artifact.as_str(), "artifact");
        assert_eq!(NotificationKind::Decision.as_str(), "decision");
        assert_eq!(NotificationKind::Mail.as_str(), "mail");
    }

    #[test]
    fn next_due_uses_legacy_microsecond_format_and_rejects_bad_timestamps() {
        assert_eq!(
            next_due_from("2026-10-16T12:00:00.000Z", 45).as_deref(),
            Some("2026-10-16T12:00:45.000000Z")
        );
        assert_eq!(next_due_from("not-a-timestamp", 45), None);
    }

    #[test]
    fn posix_basename_matches_filename_ingest() {
        assert_eq!(posix_basename("Inbox/Drafts/a.docx"), "a.docx");
        assert_eq!(posix_basename("Inbox/Drafts/"), "Drafts");
        assert_eq!(posix_basename(""), "");
    }
}
