//! Mirko repository read models for TDocs, drafts, timelines and mail (S6-20).
//!
//! These queries are the Rust counterpart of legacy `mirko/repository.py`
//! (`list_tdocs`, `get_tdoc`, `get_draft`, `timeline`, `list_mail`,
//! `get_mail`) and the corresponding pydantic response models in
//! `mirko/api.py`:
//!
//! * [`list_tdocs`] applies exact-equality filters for agenda item, type,
//!   release, work-item code, source and decision state plus the optional
//!   tracked flag, and orders by `is_tracked DESC, agenda_item, tdoc_number`.
//!   All TDocs (including provisional and hidden nodes) are listed; legacy
//!   `list_tdocs` has no hidden/provisional filters.
//! * [`get_tdoc`] returns the summary plus parsed `raw_meta`, artifacts
//!   ordered by `logical_path, id`, notes ordered by `created_at, id`, mentioning
//!   emails ordered by `date_utc DESC, id DESC`, all assertions for the TDoc
//!   ordered by `id`, node status, hidden flag and the `merged_from` sources
//!   computed from active `edge_current` rows. `merged_from` is populated
//!   only when the node has an incoming `merged_into` edge; it then lists
//!   distinct incoming `revision_of`/`merged_into` sources sorted by TDoc
//!   number.
//! * [`get_draft`] reads `working_draft` artifacts joined to their parent
//!   TDoc and adds node status, hidden flag and draft notes (`target_ref` is
//!   the artifact id rendered as text).
//! * [`timeline`] reproduces legacy event kinds (`discovered`, `artifact`,
//!   `email`, `note`, `state`, `lineage`), sorted by
//!   `(occurred_at, kind, title)` with a stable pass and zero-based
//!   `sequence`. Assertions appear regardless of active/muted state and no
//!   node-status/hidden/tracked events are synthesized, matching legacy.
//! * [`list_mail`] / [`search_mail`] use the `email_fts` table with the legacy
//!   escaped phrase query (`"..."`, embedded quotes doubled), filter by TDoc
//!   mention and/or agenda item, and order by `date_utc DESC, id DESC` with
//!   `LIMIT`. Malformed FTS queries fall back to a deterministic literal
//!   `LIKE` scan over indexed subject/body text instead of failing.
//! * [`get_mail`] returns the legacy detail summary plus decoded UTF-8 body
//!   text from the portable [`BlobStore`] (errors yield an empty body,
//!   matching legacy `_mail_body`). [`get_mail_record`] exposes the raw
//!   `body_blob_hash`/`raw_blob_hash` and [`MailRecord::read_raw`] reads raw
//!   MIME bytes without silently discarding blob errors.
//!
//! All functions take an existing connection and perform reads only; callers
//! normally pass a read-only [`crate::db::MirkoDb::connect_read_only`]
//! connection (or use [`get_mail_in_folder`] for a portable folder). No
//! function panics on missing/malformed data: absent rows use typed
//! [`TdocReadError::NotFound`], malformed JSON is preserved using the legacy
//! parse-or-raw-string rule, and missing/corrupt blobs render an empty body.

#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::ops::Deref;

use rusqlite::{params_from_iter, types::Value as SqlValue, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::blobs::{BlobError, BlobStore};
use crate::db::MirkoDbError;
use crate::folder::{MeetingFolder, MeetingFolderError};

/// Default mail list limit matching the legacy `/api/mail` query default.
pub const DEFAULT_MAIL_LIMIT: i64 = 100;
/// Maximum mail list limit accepted by the legacy `/api/mail` query.
pub const MAX_MAIL_LIMIT: i64 = 1000;

/// Typed errors from Mirko read-model queries.
#[derive(Debug, Error)]
pub enum TdocReadError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("failed to open portable meeting folder database: {0}")]
    Db(#[from] MirkoDbError),

    #[error(transparent)]
    Folder(#[from] MeetingFolderError),

    #[error("{kind} not found: {id}")]
    NotFound { kind: &'static str, id: String },
}

/// Filters for [`list_tdocs`], matching legacy `/api/tdocs` query params.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TdocListQuery {
    pub agenda: Option<String>,
    #[serde(rename = "type")]
    pub tdoc_type: Option<String>,
    pub release: Option<String>,
    pub wi: Option<String>,
    pub source: Option<String>,
    pub state: Option<String>,
    pub tracked: Option<bool>,
}

/// One TDoc summary row as returned by `/api/tdocs`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TdocSummary {
    pub tdoc_number: String,
    pub agenda_item: Option<String>,
    pub topic: Option<String>,
    pub title: Option<String>,
    pub source: Option<String>,
    #[serde(rename = "type")]
    pub tdoc_type: Option<String>,
    pub for_action: Option<String>,
    pub release: Option<String>,
    pub wi_code: Option<String>,
    pub avail: Option<bool>,
    pub treated: Option<bool>,
    pub treated_note: Option<String>,
    pub decision: Option<String>,
    pub state_source: Option<String>,
    pub first_seen_at: String,
    pub last_seen_at: String,
    pub is_tracked: bool,
    pub is_provisional: bool,
    pub notes_count: usize,
    pub artifact_count: usize,
    pub mention_count: usize,
    pub has_conflict: bool,
}

/// Artifact summary embedded in TDoc/draft detail responses.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactSummary {
    pub id: i64,
    pub kind: String,
    pub logical_path: String,
    pub filename: String,
    pub status: String,
    pub is_ephemeral: bool,
    pub blob_hash: Option<String>,
    pub remote_size: Option<i64>,
    pub remote_mtime: Option<String>,
    pub first_seen_at: String,
    pub last_seen_at: String,
}

/// Note summary for a TDoc or draft.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteSummary {
    pub id: i64,
    pub target_kind: String,
    pub target_ref: String,
    pub body: String,
    pub author: Option<String>,
    pub source: String,
    pub created_at: String,
    pub updated_at: String,
}

/// Mail summary returned by list endpoints and embedded in TDoc detail.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailSummary {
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
    pub inference: Option<Value>,
}

/// Mail detail response: summary plus body text from the blob store.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailDetail {
    #[serde(flatten)]
    pub summary: MailSummary,
    pub body: String,
}

impl Deref for MailDetail {
    type Target = MailSummary;

    fn deref(&self) -> &Self::Target {
        &self.summary
    }
}

/// Mail database detail including content-addressed body/raw hashes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailRecord {
    #[serde(flatten)]
    pub summary: MailSummary,
    pub body_blob_hash: Option<String>,
    pub raw_blob_hash: Option<String>,
}

impl MailRecord {
    /// Read and decode the UTF-8 body blob, returning empty text on any
    /// missing/corrupt/non-UTF-8 blob (legacy `_mail_body` behavior).
    pub fn body_text(&self, blobs: &BlobStore) -> String {
        read_mail_body_blob(blobs, self.body_blob_hash.as_deref())
    }

    /// Read raw MIME bytes from the blob store when a raw hash is present.
    pub fn read_raw(&self, blobs: &BlobStore) -> Result<Option<Vec<u8>>, BlobError> {
        read_mail_raw_blob(blobs, self.raw_blob_hash.as_deref())
    }

    /// Convert this record into the API-facing [`MailDetail`], loading the
    /// body when a blob store is supplied.
    pub fn into_detail(self, blobs: Option<&BlobStore>) -> MailDetail {
        let body = blobs
            .map(|store| read_mail_body_blob(store, self.body_blob_hash.as_deref()))
            .unwrap_or_default();
        MailDetail {
            summary: self.summary,
            body,
        }
    }
}

/// One email-to-TDoc mention row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MailMention {
    pub email_id: i64,
    pub tdoc_number: String,
    pub scope: String,
    pub confidence: f64,
}

/// Mail thread header row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailThread {
    pub id: i64,
    pub root_message_id: Option<String>,
    pub normalized_subject: String,
}

/// Assertion summary embedded in TDoc detail.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssertionSummary {
    pub id: i64,
    pub predicate: String,
    pub object_kind: Option<String>,
    pub object_ref: Option<String>,
    pub value: Option<String>,
    pub source: String,
    pub confidence: f64,
    pub verified: bool,
    pub active: bool,
    pub muted: bool,
    pub superseded_by: Option<i64>,
    pub observed_at: String,
    pub detail: Option<Value>,
}

/// One source TDoc explaining why a merged node exists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeSource {
    pub tdoc_number: String,
    pub title: Option<String>,
}

/// Full TDoc detail response.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TdocDetail {
    #[serde(flatten)]
    pub summary: TdocSummary,
    pub raw_meta: Option<Value>,
    pub node_status: Option<String>,
    pub is_hidden: bool,
    pub artifacts: Vec<ArtifactSummary>,
    pub notes: Vec<NoteSummary>,
    pub emails: Vec<MailSummary>,
    pub assertions: Vec<AssertionSummary>,
    pub merged_from: Vec<MergeSource>,
}

impl Deref for TdocDetail {
    type Target = TdocSummary;

    fn deref(&self) -> &Self::Target {
        &self.summary
    }
}

/// Draft detail response.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftDetail {
    pub id: i64,
    pub kind: String,
    pub logical_path: String,
    pub filename: String,
    pub status: String,
    pub is_ephemeral: bool,
    pub blob_hash: Option<String>,
    pub remote_size: Option<i64>,
    pub remote_mtime: Option<String>,
    pub first_seen_at: String,
    pub last_seen_at: String,
    pub tdoc_number: String,
    pub title: String,
    pub parent_title: Option<String>,
    pub agenda_item: Option<String>,
    pub node_status: Option<String>,
    pub is_hidden: bool,
    pub notes: Vec<NoteSummary>,
}

/// One timeline event, matching legacy `TimelineEvent` JSON.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineEvent {
    pub kind: String,
    pub occurred_at: Option<String>,
    pub title: Option<String>,
    pub detail: Option<String>,
    pub source: Option<String>,
    pub artifact_id: Option<i64>,
    pub email_id: Option<i64>,
    pub ephemeral: bool,
    pub sequence: usize,
}

/// Filters for [`list_mail`], matching legacy `/api/mail` query params.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MailListQuery {
    pub tdoc: Option<String>,
    pub agenda: Option<String>,
    #[serde(alias = "query")]
    pub q: Option<String>,
    pub limit: i64,
}

impl Default for MailListQuery {
    fn default() -> Self {
        Self {
            tdoc: None,
            agenda: None,
            q: None,
            limit: DEFAULT_MAIL_LIMIT,
        }
    }
}

const TDOC_SUMMARY_COLUMNS: &str = "\
    t.tdoc_number, t.agenda_item, t.topic, t.title, t.source, t.type, \
    t.for_action, t.release, t.wi_code, t.avail, t.treated, \
    t.treated_note, t.decision, t.state_source, t.first_seen_at, \
    t.last_seen_at, t.is_tracked, t.is_provisional, \
    (SELECT COUNT(*) FROM note n WHERE n.target_kind = 'tdoc' \
     AND n.target_ref = t.tdoc_number) AS notes_count, \
    (SELECT COUNT(*) FROM artifact a WHERE a.tdoc_number = t.tdoc_number) \
     AS artifact_count, \
    (SELECT COUNT(*) FROM email_mention m \
     WHERE m.tdoc_number = t.tdoc_number) AS mention_count, \
    EXISTS(SELECT 1 FROM conflict c WHERE c.subject_ref = t.tdoc_number \
     AND c.status = 'open') AS has_conflict";

/// List TDocs with legacy filters and ordering.
pub fn list_tdocs(
    conn: &Connection,
    query: &TdocListQuery,
) -> Result<Vec<TdocSummary>, TdocReadError> {
    let mut clauses: Vec<&str> = Vec::new();
    let mut params: Vec<SqlValue> = Vec::new();
    if let Some(value) = &query.agenda {
        clauses.push("t.agenda_item = ?");
        params.push(SqlValue::Text(value.clone()));
    }
    if let Some(value) = &query.tdoc_type {
        clauses.push("t.type = ?");
        params.push(SqlValue::Text(value.clone()));
    }
    if let Some(value) = &query.release {
        clauses.push("t.release = ?");
        params.push(SqlValue::Text(value.clone()));
    }
    if let Some(value) = &query.wi {
        clauses.push("t.wi_code = ?");
        params.push(SqlValue::Text(value.clone()));
    }
    if let Some(value) = &query.source {
        clauses.push("t.source = ?");
        params.push(SqlValue::Text(value.clone()));
    }
    if let Some(value) = &query.state {
        clauses.push("t.decision = ?");
        params.push(SqlValue::Text(value.clone()));
    }
    if let Some(tracked) = query.tracked {
        clauses.push("t.is_tracked = ?");
        params.push(SqlValue::Integer(if tracked { 1 } else { 0 }));
    }
    let where_sql = if clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", clauses.join(" AND "))
    };
    let sql = format!(
        "SELECT {TDOC_SUMMARY_COLUMNS} FROM tdoc t{where_sql} \
         ORDER BY t.is_tracked DESC, t.agenda_item, t.tdoc_number"
    );
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map(params_from_iter(params.iter()), map_tdoc_summary)?;
    let mut result = Vec::new();
    for row in rows {
        result.push(row?);
    }
    Ok(result)
}

/// Find a TDoc detail, returning `Ok(None)` when the TDoc does not exist.
pub fn find_tdoc(
    conn: &Connection,
    tdoc_number: &str,
) -> Result<Option<TdocDetail>, TdocReadError> {
    let sql =
        format!("SELECT {TDOC_SUMMARY_COLUMNS}, t.raw_meta FROM tdoc t WHERE t.tdoc_number = ?");
    let mut statement = conn.prepare(&sql)?;
    let row = statement
        .query_row([tdoc_number], |row| {
            let summary = map_tdoc_summary(row)?;
            let raw_meta: Option<String> = row.get("raw_meta")?;
            Ok((summary, raw_meta))
        })
        .optional()?;
    let Some((summary, raw_meta)) = row else {
        return Ok(None);
    };

    let mut detail = TdocDetail {
        summary,
        raw_meta: json_value(raw_meta),
        node_status: status_for(conn, "tdoc", tdoc_number)?,
        is_hidden: hidden_for(conn, "tdoc", tdoc_number)?,
        artifacts: list_tdoc_artifacts(conn, tdoc_number)?,
        notes: list_notes(conn, "tdoc", tdoc_number)?,
        emails: list_tdoc_emails(conn, tdoc_number)?,
        assertions: list_tdoc_assertions(conn, tdoc_number)?,
        merged_from: Vec::new(),
    };
    detail.merged_from = merged_from_sources(conn, tdoc_number)?;
    Ok(Some(detail))
}

/// Get a TDoc detail or a typed [`TdocReadError::NotFound`].
pub fn get_tdoc(conn: &Connection, tdoc_number: &str) -> Result<TdocDetail, TdocReadError> {
    find_tdoc(conn, tdoc_number)?.ok_or_else(|| TdocReadError::NotFound {
        kind: "tdoc",
        id: tdoc_number.to_owned(),
    })
}

/// Find a working-draft detail by artifact id.
pub fn find_draft(
    conn: &Connection,
    artifact_id: i64,
) -> Result<Option<DraftDetail>, TdocReadError> {
    let mut statement = conn.prepare(
        "SELECT a.*, t.title AS tdoc_title, t.agenda_item AS agenda_item \
         FROM artifact a JOIN tdoc t ON t.tdoc_number = a.tdoc_number \
         WHERE a.id = ? AND a.kind = 'working_draft'",
    )?;
    let row = statement
        .query_row([artifact_id], |row| {
            let filename: String = row.get("filename")?;
            let logical_path: String = row.get("logical_path")?;
            let title = if filename.is_empty() {
                logical_path.clone()
            } else {
                filename.clone()
            };
            let tdoc_number: Option<String> = row.get("tdoc_number")?;
            Ok(DraftDetail {
                id: row.get("id")?,
                kind: row.get("kind")?,
                logical_path,
                filename,
                status: row.get("status")?,
                is_ephemeral: int_bool(row.get::<_, i64>("is_ephemeral")?),
                blob_hash: row.get("blob_hash")?,
                remote_size: row.get("remote_size")?,
                remote_mtime: row.get("remote_mtime")?,
                first_seen_at: row.get("first_seen_at")?,
                last_seen_at: row.get("last_seen_at")?,
                tdoc_number: tdoc_number.unwrap_or_default(),
                title,
                parent_title: row.get("tdoc_title")?,
                agenda_item: row.get("agenda_item")?,
                node_status: None,
                is_hidden: false,
                notes: Vec::new(),
            })
        })
        .optional()?;
    let Some(mut draft) = row else {
        return Ok(None);
    };
    let reference = artifact_id.to_string();
    draft.node_status = status_for(conn, "draft", &reference)?;
    draft.is_hidden = hidden_for(conn, "draft", &reference)?;
    draft.notes = list_notes(conn, "draft", &reference)?;
    Ok(Some(draft))
}

/// Get a working-draft detail or a typed [`TdocReadError::NotFound`].
pub fn get_draft(conn: &Connection, artifact_id: i64) -> Result<DraftDetail, TdocReadError> {
    find_draft(conn, artifact_id)?.ok_or_else(|| TdocReadError::NotFound {
        kind: "draft",
        id: artifact_id.to_string(),
    })
}

/// Build the deterministic timeline for an existing TDoc.
pub fn timeline(conn: &Connection, tdoc_number: &str) -> Result<Vec<TimelineEvent>, TdocReadError> {
    let tdoc = conn
        .query_row(
            "SELECT tdoc_number, first_seen_at, decision, state_source \
             FROM tdoc WHERE tdoc_number = ?",
            [tdoc_number],
            |row| {
                Ok((
                    row.get::<_, String>("tdoc_number")?,
                    row.get::<_, String>("first_seen_at")?,
                    row.get::<_, Option<String>>("decision")?,
                    row.get::<_, Option<String>>("state_source")?,
                ))
            },
        )
        .optional()?;
    let Some((number, first_seen_at, _decision, state_source)) = tdoc else {
        return Err(TdocReadError::NotFound {
            kind: "tdoc",
            id: tdoc_number.to_owned(),
        });
    };

    let mut events = Vec::new();
    events.push(TimelineEvent {
        kind: "discovered".to_owned(),
        occurred_at: Some(first_seen_at),
        title: Some(format!("{number} first seen")),
        detail: None,
        source: state_source,
        artifact_id: None,
        email_id: None,
        ephemeral: false,
        sequence: 0,
    });

    struct ArtifactTimelineRow {
        id: i64,
        kind: String,
        logical_path: String,
        filename: String,
        status: String,
        is_ephemeral: bool,
        first_seen_at: String,
    }
    let mut artifact_statement = conn.prepare(
        "SELECT id, kind, logical_path, filename, status, is_ephemeral, first_seen_at \
         FROM artifact WHERE tdoc_number = ? ORDER BY id",
    )?;
    let artifacts = artifact_statement
        .query_map([tdoc_number], |row| {
            Ok(ArtifactTimelineRow {
                id: row.get("id")?,
                kind: row.get("kind")?,
                logical_path: row.get("logical_path")?,
                filename: row.get("filename")?,
                status: row.get("status")?,
                is_ephemeral: int_bool(row.get::<_, i64>("is_ephemeral")?),
                first_seen_at: row.get("first_seen_at")?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(artifact_statement);

    for artifact in artifacts {
        let title = if artifact.filename.is_empty() {
            artifact.logical_path.clone()
        } else {
            artifact.filename.clone()
        };
        let mut observation_statement = conn.prepare(
            "SELECT observed_at, change_kind FROM artifact_observation \
             WHERE artifact_id = ? ORDER BY observed_at, id",
        )?;
        let observations = observation_statement
            .query_map([artifact.id], |row| {
                Ok((
                    row.get::<_, String>("observed_at")?,
                    row.get::<_, String>("change_kind")?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if observations.is_empty() {
            events.push(TimelineEvent {
                kind: "artifact".to_owned(),
                occurred_at: Some(artifact.first_seen_at),
                title: Some(title),
                detail: Some(artifact.status),
                source: Some(artifact.kind),
                artifact_id: Some(artifact.id),
                email_id: None,
                ephemeral: artifact.is_ephemeral,
                sequence: 0,
            });
        } else {
            for (observed_at, change_kind) in observations {
                events.push(TimelineEvent {
                    kind: "artifact".to_owned(),
                    occurred_at: Some(observed_at),
                    title: Some(title.clone()),
                    detail: Some(change_kind),
                    source: Some(artifact.kind.clone()),
                    artifact_id: Some(artifact.id),
                    email_id: None,
                    ephemeral: artifact.is_ephemeral,
                    sequence: 0,
                });
            }
        }
    }

    let mut email_statement = conn.prepare(
        "SELECT e.id, e.subject, e.from_addr, e.date_utc, e.ingested_at, \
                m.scope AS mention_scope, m.confidence AS mention_confidence \
         FROM email e JOIN email_mention m ON m.email_id = e.id \
         WHERE m.tdoc_number = ? ORDER BY e.id, m.scope",
    )?;
    let emails = email_statement
        .query_map([tdoc_number], |row| {
            Ok((
                row.get::<_, i64>("id")?,
                row.get::<_, Option<String>>("subject")?,
                row.get::<_, Option<String>>("from_addr")?,
                row.get::<_, Option<String>>("date_utc")?,
                row.get::<_, String>("ingested_at")?,
                row.get::<_, String>("mention_scope")?,
                row.get::<_, f64>("mention_confidence")?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(email_statement);
    for (id, subject, from_addr, date_utc, ingested_at, scope, confidence) in emails {
        let occurred_at = date_utc
            .filter(|value| !value.is_empty())
            .unwrap_or(ingested_at);
        let from = from_addr.unwrap_or_else(|| "None".to_owned());
        events.push(TimelineEvent {
            kind: "email".to_owned(),
            occurred_at: Some(occurred_at),
            title: subject,
            detail: Some(format!(
                "{from} (scope={scope}, confidence={})",
                python_float(confidence)
            )),
            source: Some("email".to_owned()),
            artifact_id: None,
            email_id: Some(id),
            ephemeral: false,
            sequence: 0,
        });
    }

    let notes = list_notes(conn, "tdoc", tdoc_number)?;
    for note in notes {
        events.push(TimelineEvent {
            kind: "note".to_owned(),
            occurred_at: Some(note.created_at),
            title: Some("Note".to_owned()),
            detail: Some(note.body),
            source: Some(note.source),
            artifact_id: None,
            email_id: None,
            ephemeral: false,
            sequence: 0,
        });
    }

    let mut assertion_statement = conn.prepare(
        "SELECT predicate, object_ref, value, source, verified, active, observed_at \
         FROM assertion WHERE subject_kind = 'tdoc' AND subject_ref = ? \
         AND predicate IN ('decision', 'revision_of', 'merged_into', 'based_on') \
         ORDER BY observed_at, id",
    )?;
    let assertions = assertion_statement
        .query_map([tdoc_number], |row| {
            Ok((
                row.get::<_, String>("predicate")?,
                row.get::<_, Option<String>>("object_ref")?,
                row.get::<_, Option<String>>("value")?,
                row.get::<_, String>("source")?,
                int_bool(row.get::<_, i64>("verified")?),
                int_bool(row.get::<_, i64>("active")?),
                row.get::<_, String>("observed_at")?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(assertion_statement);
    for (predicate, object_ref, value, source, verified, active, observed_at) in assertions {
        let is_decision = predicate == "decision";
        let title = if is_decision {
            value
        } else {
            Some(format!(
                "{predicate} {}",
                object_ref.unwrap_or_else(|| "None".to_owned())
            ))
        };
        events.push(TimelineEvent {
            kind: if is_decision { "state" } else { "lineage" }.to_owned(),
            occurred_at: Some(observed_at),
            title,
            detail: Some(format!(
                "source={source} verified={} active={}",
                python_bool(verified),
                python_bool(active)
            )),
            source: Some(source),
            artifact_id: None,
            email_id: None,
            ephemeral: false,
            sequence: 0,
        });
    }

    events.sort_by(|left, right| {
        (
            left.occurred_at.as_deref().unwrap_or(""),
            left.kind.as_str(),
            left.title.as_deref().unwrap_or(""),
        )
            .cmp(&(
                right.occurred_at.as_deref().unwrap_or(""),
                right.kind.as_str(),
                right.title.as_deref().unwrap_or(""),
            ))
    });
    for (index, event) in events.iter_mut().enumerate() {
        event.sequence = index;
    }
    Ok(events)
}

/// List mail summaries with legacy filters, FTS query and ordering.
pub fn list_mail(
    conn: &Connection,
    query: &MailListQuery,
) -> Result<Vec<MailSummary>, TdocReadError> {
    let has_text = query.q.as_deref().is_some_and(|value| !value.is_empty());
    if !has_text {
        return Ok(run_mail_query(conn, query, MailTextMode::None)?);
    }
    match run_mail_query(conn, query, MailTextMode::Fts) {
        Ok(rows) => Ok(rows),
        Err(fts_error) => match run_mail_query(conn, query, MailTextMode::LikeFallback) {
            Ok(rows) => Ok(rows),
            Err(_) => Err(fts_error.into()),
        },
    }
}

/// Search mail by FTS query, returning deterministic date/id-ordered results.
///
/// Empty input returns no rows. Whitespace-only input follows legacy sanitized
/// phrase behavior and returns no matches. Malformed FTS syntax falls back to
/// literal `LIKE` matching over indexed subject/body text.
pub fn search_mail(
    conn: &Connection,
    query: &str,
    limit: i64,
) -> Result<Vec<MailSummary>, TdocReadError> {
    if query.is_empty() {
        return Ok(Vec::new());
    }
    let request = MailListQuery {
        q: Some(query.to_owned()),
        limit,
        ..MailListQuery::default()
    };
    list_mail(conn, &request)
}

/// Find a mail record with body/raw blob hashes.
pub fn get_mail_record(
    conn: &Connection,
    email_id: i64,
) -> Result<Option<MailRecord>, TdocReadError> {
    let mut statement = conn.prepare("SELECT * FROM email WHERE id = ?")?;
    let record = statement
        .query_row([email_id], |row| {
            Ok(MailRecord {
                summary: map_mail_summary(row)?,
                body_blob_hash: row.get("body_blob_hash")?,
                raw_blob_hash: row.get("raw_blob_hash")?,
            })
        })
        .optional()?;
    Ok(record)
}

/// Find mail detail, loading body text from `blobs` when supplied.
pub fn find_mail(
    conn: &Connection,
    email_id: i64,
    blobs: Option<&BlobStore>,
) -> Result<Option<MailDetail>, TdocReadError> {
    Ok(get_mail_record(conn, email_id)?.map(|record| record.into_detail(blobs)))
}

/// Get mail detail or a typed [`TdocReadError::NotFound`].
///
/// When `blobs` is `None`, `body` is an empty string; hashes remain available
/// through [`get_mail_record`].
pub fn get_mail(
    conn: &Connection,
    email_id: i64,
    blobs: Option<&BlobStore>,
) -> Result<MailDetail, TdocReadError> {
    find_mail(conn, email_id, blobs)?.ok_or_else(|| TdocReadError::NotFound {
        kind: "mail",
        id: email_id.to_string(),
    })
}

/// Read mail detail directly from a portable meeting folder using a read-only
/// database connection and the folder's `cache/blobs` store.
pub fn get_mail_in_folder(
    folder: &MeetingFolder,
    email_id: i64,
) -> Result<MailDetail, TdocReadError> {
    let conn = folder.open_db_read_only()?;
    let blobs = BlobStore::new(folder.blobs_dir());
    get_mail(&conn, email_id, Some(&blobs))
}

/// List mention rows for an email, ordered by TDoc number and scope.
pub fn list_mail_mentions(
    conn: &Connection,
    email_id: i64,
) -> Result<Vec<MailMention>, TdocReadError> {
    let mut statement = conn.prepare(
        "SELECT email_id, tdoc_number, scope, confidence FROM email_mention \
         WHERE email_id = ? ORDER BY tdoc_number, scope",
    )?;
    let rows = statement
        .query_map([email_id], |row| {
            Ok(MailMention {
                email_id: row.get("email_id")?,
                tdoc_number: row.get("tdoc_number")?,
                scope: row.get("scope")?,
                confidence: row.get("confidence")?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Look up a mail thread header by id.
pub fn get_mail_thread(
    conn: &Connection,
    thread_id: i64,
) -> Result<Option<MailThread>, TdocReadError> {
    let thread = conn
        .query_row(
            "SELECT id, root_message_id, normalized_subject FROM thread WHERE id = ?",
            [thread_id],
            |row| {
                Ok(MailThread {
                    id: row.get("id")?,
                    root_message_id: row.get("root_message_id")?,
                    normalized_subject: row.get("normalized_subject")?,
                })
            },
        )
        .optional()?;
    Ok(thread)
}

/// Read body text from a blob hash, failing soft to an empty string.
pub fn read_mail_body_blob(blobs: &BlobStore, digest: Option<&str>) -> String {
    let Some(digest) = digest else {
        return String::new();
    };
    match blobs.read_bytes(digest) {
        Ok(bytes) => String::from_utf8(bytes).unwrap_or_default(),
        Err(_) => String::new(),
    }
}

/// Read raw mail bytes from a blob hash; `Ok(None)` when no hash is stored.
pub fn read_mail_raw_blob(
    blobs: &BlobStore,
    digest: Option<&str>,
) -> Result<Option<Vec<u8>>, BlobError> {
    match digest {
        Some(digest) => blobs.read_bytes(digest).map(Some),
        None => Ok(None),
    }
}

/// Escape a phrase for an FTS5 MATCH query matching legacy `_fts_query`.
fn fts_phrase(text: &str) -> String {
    let cleaned = text.replace('"', "\"\"");
    format!("\"{}\"", cleaned.trim())
}

fn escape_like(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\\' | '%' | '_' => {
                escaped.push('\\');
                escaped.push(character);
            }
            other => escaped.push(other),
        }
    }
    escaped
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MailTextMode {
    None,
    Fts,
    LikeFallback,
}

fn run_mail_query(
    conn: &Connection,
    query: &MailListQuery,
    text_mode: MailTextMode,
) -> Result<Vec<MailSummary>, rusqlite::Error> {
    let mut joins = String::new();
    let mut clauses: Vec<&str> = Vec::new();
    let mut params: Vec<SqlValue> = Vec::new();

    if let Some(tdoc) = &query.tdoc {
        joins.push_str(" JOIN email_mention m ON m.email_id = e.id");
        clauses.push("m.tdoc_number = ?");
        params.push(SqlValue::Text(tdoc.clone()));
    }
    if let Some(agenda) = &query.agenda {
        clauses.push("e.agenda_item = ?");
        params.push(SqlValue::Text(agenda.clone()));
    }
    if text_mode != MailTextMode::None {
        joins.push_str(" JOIN email_fts f ON f.message_id = e.message_id");
        let raw = query.q.as_deref().unwrap_or("");
        match text_mode {
            MailTextMode::Fts => {
                clauses.push("email_fts MATCH ?");
                params.push(SqlValue::Text(fts_phrase(raw)));
            }
            MailTextMode::LikeFallback => {
                clauses.push(
                    "(f.body LIKE ? ESCAPE '\\' OR COALESCE(e.subject, '') LIKE ? ESCAPE '\\')",
                );
                // SQLite LIKE stops at an embedded NUL; replace control
                // NULs so malformed queries cannot accidentally truncate into
                // broad prefix matches.
                let fallback = raw.trim().replace('\0', " ");
                let like = format!("%{}%", escape_like(&fallback));
                params.push(SqlValue::Text(like.clone()));
                params.push(SqlValue::Text(like));
            }
            MailTextMode::None => {}
        }
    }
    let where_sql = if clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", clauses.join(" AND "))
    };
    params.push(SqlValue::Integer(query.limit));
    let sql = format!(
        "SELECT DISTINCT e.* FROM email e{joins}{where_sql} \
         ORDER BY e.date_utc DESC, e.id DESC LIMIT ?"
    );
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map(params_from_iter(params.iter()), map_mail_summary)?;
    let mut result = Vec::new();
    for row in rows {
        result.push(row?);
    }
    Ok(result)
}

fn map_tdoc_summary(row: &Row<'_>) -> rusqlite::Result<TdocSummary> {
    Ok(TdocSummary {
        tdoc_number: row.get("tdoc_number")?,
        agenda_item: row.get("agenda_item")?,
        topic: row.get("topic")?,
        title: row.get("title")?,
        source: row.get("source")?,
        tdoc_type: row.get("type")?,
        for_action: row.get("for_action")?,
        release: row.get("release")?,
        wi_code: row.get("wi_code")?,
        avail: row.get::<_, Option<i64>>("avail")?.map(int_bool),
        treated: row.get::<_, Option<i64>>("treated")?.map(int_bool),
        treated_note: row.get("treated_note")?,
        decision: row.get("decision")?,
        state_source: row.get("state_source")?,
        first_seen_at: row.get("first_seen_at")?,
        last_seen_at: row.get("last_seen_at")?,
        is_tracked: int_bool(row.get::<_, i64>("is_tracked")?),
        is_provisional: int_bool(row.get::<_, i64>("is_provisional")?),
        notes_count: count_usize(row.get::<_, i64>("notes_count")?),
        artifact_count: count_usize(row.get::<_, i64>("artifact_count")?),
        mention_count: count_usize(row.get::<_, i64>("mention_count")?),
        has_conflict: int_bool(row.get::<_, i64>("has_conflict")?),
    })
}

fn map_mail_summary(row: &Row<'_>) -> rusqlite::Result<MailSummary> {
    let inference: Option<String> = row.get("inference")?;
    Ok(MailSummary {
        id: row.get("id")?,
        message_id: row.get("message_id")?,
        thread_id: row.get("thread_id")?,
        subject: row.get("subject")?,
        from_addr: row.get("from_addr")?,
        to_addrs: row.get("to_addrs")?,
        cc_addrs: row.get("cc_addrs")?,
        date_utc: row.get("date_utc")?,
        agenda_item: row.get("agenda_item")?,
        meeting_id: row.get("meeting_id")?,
        ingested_at: row.get("ingested_at")?,
        inference: json_value(inference),
    })
}

fn map_artifact_summary(row: &Row<'_>) -> rusqlite::Result<ArtifactSummary> {
    Ok(ArtifactSummary {
        id: row.get("id")?,
        kind: row.get("kind")?,
        logical_path: row.get("logical_path")?,
        filename: row.get("filename")?,
        status: row.get("status")?,
        is_ephemeral: int_bool(row.get::<_, i64>("is_ephemeral")?),
        blob_hash: row.get("blob_hash")?,
        remote_size: row.get("remote_size")?,
        remote_mtime: row.get("remote_mtime")?,
        first_seen_at: row.get("first_seen_at")?,
        last_seen_at: row.get("last_seen_at")?,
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

fn map_assertion_summary(row: &Row<'_>) -> rusqlite::Result<AssertionSummary> {
    let detail: Option<String> = row.get("detail")?;
    Ok(AssertionSummary {
        id: row.get("id")?,
        predicate: row.get("predicate")?,
        object_kind: row.get("object_kind")?,
        object_ref: row.get("object_ref")?,
        value: row.get("value")?,
        source: row.get("source")?,
        confidence: row.get("confidence")?,
        verified: int_bool(row.get::<_, i64>("verified")?),
        active: int_bool(row.get::<_, i64>("active")?),
        muted: int_bool(row.get::<_, i64>("muted")?),
        superseded_by: row.get("superseded_by")?,
        observed_at: row.get("observed_at")?,
        detail: json_value(detail),
    })
}

fn list_tdoc_artifacts(
    conn: &Connection,
    tdoc_number: &str,
) -> Result<Vec<ArtifactSummary>, TdocReadError> {
    let mut statement = conn.prepare(
        "SELECT id, kind, logical_path, filename, status, is_ephemeral, \
                blob_hash, remote_size, remote_mtime, first_seen_at, last_seen_at \
         FROM artifact WHERE tdoc_number = ? ORDER BY logical_path, id",
    )?;
    let rows = statement
        .query_map([tdoc_number], map_artifact_summary)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn list_notes(
    conn: &Connection,
    target_kind: &str,
    target_ref: &str,
) -> Result<Vec<NoteSummary>, TdocReadError> {
    let mut statement = conn.prepare(
        "SELECT id, target_kind, target_ref, body, author, source, \
                created_at, updated_at FROM note \
         WHERE target_kind = ? AND target_ref = ? ORDER BY created_at, id",
    )?;
    let rows = statement
        .query_map([target_kind, target_ref], map_note)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn list_tdoc_emails(
    conn: &Connection,
    tdoc_number: &str,
) -> Result<Vec<MailSummary>, TdocReadError> {
    let mut statement = conn.prepare(
        "SELECT e.* FROM email e JOIN email_mention m ON m.email_id = e.id \
         WHERE m.tdoc_number = ? ORDER BY e.date_utc DESC, e.id DESC",
    )?;
    let rows = statement
        .query_map([tdoc_number], map_mail_summary)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn list_tdoc_assertions(
    conn: &Connection,
    tdoc_number: &str,
) -> Result<Vec<AssertionSummary>, TdocReadError> {
    let mut statement = conn.prepare(
        "SELECT id, predicate, object_kind, object_ref, value, source, \
                confidence, verified, active, muted, superseded_by, \
                observed_at, detail FROM assertion \
         WHERE subject_kind = 'tdoc' AND subject_ref = ? ORDER BY id",
    )?;
    let rows = statement
        .query_map([tdoc_number], map_assertion_summary)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn merged_from_sources(
    conn: &Connection,
    tdoc_number: &str,
) -> Result<Vec<MergeSource>, TdocReadError> {
    let mut statement = conn
        .prepare("SELECT source, kind FROM edge_current WHERE target = ? ORDER BY source, kind")?;
    let incoming = statement
        .query_map([tdoc_number], |row| {
            Ok((
                row.get::<_, String>("source")?,
                row.get::<_, String>("kind")?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if !incoming.iter().any(|(_, kind)| kind == "merged_into") {
        return Ok(Vec::new());
    }
    let sources: BTreeSet<String> = incoming
        .into_iter()
        .filter(|(_, kind)| kind == "revision_of" || kind == "merged_into")
        .map(|(source, _)| source)
        .collect();
    let mut merged = Vec::with_capacity(sources.len());
    for source in sources {
        let title = conn
            .query_row(
                "SELECT title FROM tdoc WHERE tdoc_number = ?",
                [source.as_str()],
                |row| row.get::<_, Option<String>>("title"),
            )
            .optional()?
            .flatten();
        merged.push(MergeSource {
            tdoc_number: source,
            title,
        });
    }
    Ok(merged)
}

fn status_for(
    conn: &Connection,
    target_kind: &str,
    target_ref: &str,
) -> Result<Option<String>, TdocReadError> {
    let status = conn
        .query_row(
            "SELECT status FROM node_status WHERE target_kind = ? AND target_ref = ?",
            [target_kind, target_ref],
            |row| row.get::<_, String>("status"),
        )
        .optional()?;
    Ok(status)
}

fn hidden_for(
    conn: &Connection,
    target_kind: &str,
    target_ref: &str,
) -> Result<bool, TdocReadError> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM hidden_node WHERE target_kind = ? AND target_ref = ?",
            [target_kind, target_ref],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

fn json_value(raw: Option<String>) -> Option<Value> {
    let raw = raw?;
    if raw.is_empty() {
        return None;
    }
    match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Null) => None,
        Ok(value) => Some(value),
        Err(_) => Some(Value::String(raw)),
    }
}

fn int_bool(value: i64) -> bool {
    value != 0
}

fn count_usize(value: i64) -> usize {
    usize::try_from(value).unwrap_or(0)
}

fn python_bool(value: bool) -> &'static str {
    if value {
        "True"
    } else {
        "False"
    }
}

fn python_float(value: f64) -> String {
    let rendered = format!("{value}");
    if rendered.contains('.') || rendered.contains('e') || rendered.contains('E') {
        rendered
    } else {
        format!("{rendered}.0")
    }
}
