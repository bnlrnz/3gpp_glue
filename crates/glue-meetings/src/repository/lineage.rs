//! Mirko lineage projection/read model (S6-21).
//!
//! This module is the Rust counterpart of legacy `repository.lineage()`,
//! `repository._attach_edge_emails()` and the matching `LineageNode`,
//! `LineageEdge` and `LineageResponse` pydantic models in `mirko/api.py`.
//!
//! # Options
//!
//! [`LineageQuery`] mirrors `/api/lineage?tracked=&include_inactive=&include_drafts=`
//! and legacy `lineage(connection, *, tracked_only=, include_inactive=,
//! include_drafts=)`:
//!
//! * Default (`tracked_only = false`, `include_inactive = false`,
//!   `include_drafts = false`) returns every existing TDoc node and every
//!   active, non-muted lineage assertion from the `edge_current` view, ordered
//!   by `target, source, kind`.
//! * `include_inactive = true` reads every matching assertion predicate
//!   (`revision_of`, `merged_into`, `based_on`) from `assertion`, regardless of
//!   `active`/`muted`, preserving the actual `active`/`muted` flags. Branches
//!   are not deduplicated (legacy keeps every assertion row, deterministic tie
//!   break by assertion id).
//! * `tracked_only = true` keeps edges touching at least one tracked TDoc
//!   (`tdoc.is_tracked = 1`), includes all tracked TDocs plus edge endpoints,
//!   and filters edges to endpoints that actually exist as TDoc rows. With no
//!   tracked TDocs the result is `{nodes: [], edges: []}`.
//! * `include_drafts = true` appends one `draft:<artifact_id>` node for each
//!   `working_draft` artifact whose parent TDoc is in the projected node set,
//!   ordered by `(tdoc_number, first_seen_at, id)`, plus `has_draft` edges from
//!   parent to draft. Draft nodes carry legacy fields plus the additive
//!   artifact metadata (`filename`, `kind`, `blob_hash`, `remote_size`,
//!   `is_ephemeral`). `has_draft` edges are excluded from edge-email matching.
//!
//! Legacy has no `in_scope`/hidden-node filter on `/api/lineage`: hidden nodes
//! are returned with `is_hidden = true` (the UI's "Show hidden" filter lives in
//! S6-31), and node `node_status`/`notes_count` are returned separately.
//!
//! # Nodes and edges
//!
//! TDoc nodes follow the legacy `/api/lineage` shape: `tdoc_number`, `title`,
//! `decision`, `state_source`, `agenda_item`, `topic`, `type`, `source`,
//! `is_tracked`, `is_provisional`, `first_seen_at`, `notes_count`,
//! `node_status`, `is_hidden`, `node_kind = "tdoc"` and the nullable draft
//! fields. Ordered by `COALESCE(agenda_item, ''), tdoc_number`, matching
//! legacy SQLite ordering. Additive fields are omitted from JSON when empty:
//! `merged_from` (active-edge merge sources, matching `get_tdoc`) and draft
//! artifact metadata.
//!
//! Assertion edges keep the legacy core fields (`source`, `target`, `kind`,
//! `confidence`, `verified`, `source_ref`, `active`, `muted`, `emails`) and
//! add optional source projection metadata (`assertion_id`, `assertion_source`,
//! `observed_at`, `detail`) skipped when `None`, so `has_draft` edges
//! serialize byte-for-byte like legacy JSON. `source` remains the node id
//! (legacy's duplicate SQL column alias hides assertion provenance; the
//! additive `assertion_source` preserves it).
//!
//! # Edge emails
//!
//! [`attach_edge_emails`] matches legacy `_attach_edge_emails` exactly:
//! emails mentioning any endpoint of any non-`has_draft` edge are collected
//! once (deduplicated per email, mentions collapsed to a set of TDocs), and
//! each email is assigned to a single edge with the best score:
//!
//! * 3 — mentions both `source` and `target`
//! * 2 — mentions only `target`
//! * 1 — mentions only `source`
//!
//! Ties in score prefer the lower edge-kind priority (`revision_of`,
//! `merged_into`, `based_on`, then other kinds), and remaining ties keep the
//! first edge in edge order. Each edge's emails are sorted by
//! `(date_utc or ingested_at or "", id)`. Emails never attach to `has_draft`
//! edges. Loading mail uses [`MailSummary`], the same DTO/shape as S6-20.
//!
//! # Read-only guarantee
//!
//! Every query in this module is a `SELECT`; callers typically pass a
//! read-only `MirkoDb::connect_read_only()` connection (or use
//! [`lineage_in_db`], which opens one). No function panics on missing or
//! malformed rows: nullable columns are handled as `Option`, malformed JSON
//! uses the legacy parse-or-raw-string fallback, and edges with missing
//! endpoints are dropped like legacy.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, HashMap};

use rusqlite::types::Value as SqlValue;
use rusqlite::{params_from_iter, Connection, Row};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::db::{MirkoDb, MirkoDbError};
use crate::repository::tdocs::{MailSummary, MergeSource};

/// Typed errors from the lineage read model.
#[derive(Debug, Error)]
pub enum LineageError {
    #[error(transparent)]
    Db(#[from] MirkoDbError),

    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

/// Options for [`lineage`], matching legacy `/api/lineage` query parameters
/// and `repository.lineage()` keyword arguments.
///
/// `tracked` is accepted as a serde alias for `tracked_only` so the legacy
/// query parameter and repository option names both deserialize.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LineageQuery {
    #[serde(alias = "tracked")]
    pub tracked_only: bool,
    pub include_inactive: bool,
    pub include_drafts: bool,
}

impl LineageQuery {
    /// Legacy default query (all TDocs, active edges only, no drafts).
    pub fn legacy() -> Self {
        Self::default()
    }
}

/// One lineage graph node (`LineageNode` API model).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LineageNode {
    pub tdoc_number: String,
    pub title: Option<String>,
    pub decision: Option<String>,
    pub state_source: Option<String>,
    pub agenda_item: Option<String>,
    pub topic: Option<String>,
    #[serde(rename = "type")]
    pub tdoc_type: Option<String>,
    pub source: Option<String>,
    pub is_tracked: bool,
    pub is_provisional: bool,
    pub first_seen_at: Option<String>,
    pub notes_count: usize,
    pub node_status: Option<String>,
    pub is_hidden: bool,
    pub node_kind: String,
    pub attached_to: Option<String>,
    pub artifact_id: Option<i64>,
    pub logical_path: Option<String>,
    pub status: Option<String>,
    pub remote_mtime: Option<String>,
    /// Additive: draft filename or artifact filename (not present on TDoc
    /// nodes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    /// Additive: draft artifact kind (`working_draft`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Additive: draft artifact blob hash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob_hash: Option<String>,
    /// Additive: draft artifact remote size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_size: Option<i64>,
    /// Additive: draft artifact ephemeral flag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_ephemeral: Option<bool>,
    /// Additive: active merge sources (same computation as `get_tdoc`'s
    /// `merged_from`), skipped when empty to preserve legacy TDoc node JSON.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub merged_from: Vec<MergeSource>,
}

impl LineageNode {
    /// Whether this node is a working-draft node (`draft:<artifact_id>`).
    pub fn is_draft(&self) -> bool {
        self.node_kind == "draft"
    }
}

/// One lineage graph edge (`LineageEdge` API model plus optional assertion
/// projection metadata).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LineageEdge {
    pub source: String,
    pub target: String,
    pub kind: String,
    pub confidence: f64,
    pub verified: bool,
    #[serde(default)]
    pub source_ref: Option<String>,
    pub active: bool,
    pub muted: bool,
    #[serde(default)]
    pub emails: Vec<MailSummary>,
    /// Additive: assertion id for assertion-backed edges.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assertion_id: Option<i64>,
    /// Additive: provenance source of the assertion (legacy SQL aliases
    /// collapse this into the endpoint column, so it is exposed separately).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assertion_source: Option<String>,
    /// Additive: assertion observation timestamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<String>,
    /// Additive: parsed assertion detail JSON (parse-or-raw-string fallback).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
}

impl LineageEdge {
    /// True when the edge is part of the active lineage projection (active and
    /// not muted). Inactive assertions returned with `include_inactive = true`
    /// report their actual flags instead.
    pub fn is_active_branch(&self) -> bool {
        self.active && !self.muted
    }

    /// Inverse of [`LineageEdge::is_active_branch`].
    pub fn is_inactive(&self) -> bool {
        !self.is_active_branch()
    }
}

/// Lineage response (`LineageResponse` API model).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LineageResponse {
    pub nodes: Vec<LineageNode>,
    pub edges: Vec<LineageEdge>,
}

/// Build the legacy lineage projection over an existing connection.
///
/// Performs read-only `SELECT` queries and never writes. Callers normally pass
/// a read-only connection; see [`lineage_in_db`] for a convenience wrapper
/// that opens one.
pub fn lineage(conn: &Connection, query: &LineageQuery) -> Result<LineageResponse, LineageError> {
    // All TDoc rows in legacy node order, reused for tracking/title lookups.
    let all_tdocs = load_tdoc_nodes(conn)?;
    let tracked: BTreeSet<String> = all_tdocs
        .iter()
        .filter(|node| node.is_tracked)
        .map(|node| node.tdoc_number.clone())
        .collect();
    let mut all_edges = load_edges(conn, query.include_inactive)?;

    let node_ids: BTreeSet<String> = if query.tracked_only {
        all_edges.retain(|edge| tracked.contains(&edge.source) || tracked.contains(&edge.target));
        let mut ids = tracked.clone();
        for edge in &all_edges {
            ids.insert(edge.source.clone());
            ids.insert(edge.target.clone());
        }
        ids
    } else {
        all_tdocs
            .iter()
            .map(|node| node.tdoc_number.clone())
            .collect()
    };

    let mut nodes: Vec<LineageNode> = all_tdocs
        .iter()
        .filter(|node| node_ids.contains(&node.tdoc_number))
        .cloned()
        .collect();
    let existing_ids: BTreeSet<String> =
        nodes.iter().map(|node| node.tdoc_number.clone()).collect();

    let mut edges: Vec<LineageEdge> = all_edges
        .into_iter()
        .filter(|edge| existing_ids.contains(&edge.source) && existing_ids.contains(&edge.target))
        .collect();

    // Additive `merged_from`: computed from active edge_current rows exactly
    // like S6-20 `get_tdoc`, independent of include_inactive.
    let titles: BTreeMap<String, Option<String>> = all_tdocs
        .iter()
        .map(|node| (node.tdoc_number.clone(), node.title.clone()))
        .collect();
    let merged = merged_from_map(conn, &titles)?;
    for node in &mut nodes {
        if let Some(sources) = merged.get(&node.tdoc_number) {
            node.merged_from = sources.clone();
        }
    }

    if query.include_drafts && !existing_ids.is_empty() {
        add_draft_nodes(conn, &existing_ids, &mut nodes, &mut edges)?;
    }

    attach_edge_emails(conn, &mut edges)?;

    Ok(LineageResponse { nodes, edges })
}

/// Convenience wrapper that opens a read-only connection from `db` (verifying
/// the current schema) and builds the lineage projection.
pub fn lineage_in_db(db: &MirkoDb, query: &LineageQuery) -> Result<LineageResponse, LineageError> {
    let conn = db.connect_read_only()?;
    lineage(&conn, query)
}

fn load_tdoc_nodes(conn: &Connection) -> Result<Vec<LineageNode>, rusqlite::Error> {
    let mut statement = conn.prepare(
        "SELECT t.tdoc_number, t.title, t.decision, t.state_source, \
                t.agenda_item, t.topic, t.type, t.source, t.is_tracked, \
                t.is_provisional, t.first_seen_at, \
                (SELECT COUNT(*) FROM note n WHERE n.target_kind = 'tdoc' \
                 AND n.target_ref = t.tdoc_number) AS notes_count, \
                ns.status AS node_status, \
                CASE WHEN hn.target_ref IS NULL THEN 0 ELSE 1 END AS is_hidden \
         FROM tdoc t \
         LEFT JOIN node_status ns \
           ON ns.target_kind = 'tdoc' AND ns.target_ref = t.tdoc_number \
         LEFT JOIN hidden_node hn \
           ON hn.target_kind = 'tdoc' AND hn.target_ref = t.tdoc_number \
         ORDER BY COALESCE(t.agenda_item, ''), t.tdoc_number",
    )?;
    let rows = statement.query_map([], |row| {
        Ok(LineageNode {
            tdoc_number: row.get("tdoc_number")?,
            title: row.get("title")?,
            decision: row.get("decision")?,
            state_source: row.get("state_source")?,
            agenda_item: row.get("agenda_item")?,
            topic: row.get("topic")?,
            tdoc_type: row.get("type")?,
            source: row.get("source")?,
            is_tracked: int_bool(row.get::<_, i64>("is_tracked")?),
            is_provisional: int_bool(row.get::<_, i64>("is_provisional")?),
            first_seen_at: row.get("first_seen_at")?,
            notes_count: count_usize(row.get::<_, i64>("notes_count")?),
            node_status: row.get("node_status")?,
            is_hidden: int_bool(row.get::<_, i64>("is_hidden")?),
            node_kind: "tdoc".to_owned(),
            attached_to: None,
            artifact_id: None,
            logical_path: None,
            status: None,
            remote_mtime: None,
            filename: None,
            kind: None,
            blob_hash: None,
            remote_size: None,
            is_ephemeral: None,
            merged_from: Vec::new(),
        })
    })?;
    let mut nodes = Vec::new();
    for row in rows {
        nodes.push(row?);
    }
    Ok(nodes)
}

fn load_edges(
    conn: &Connection,
    include_inactive: bool,
) -> Result<Vec<LineageEdge>, rusqlite::Error> {
    // Active mode reads the `edge_current` projection (active = 1 AND
    // muted = 0). Inactive mode reads every matching assertion with its real
    // active/muted flags. Both join/read assertion provenance separately
    // because edge_current has duplicate legacy `source` column names.
    let sql = if include_inactive {
        "SELECT a.id AS assertion_id, a.subject_ref AS source, \
                a.object_ref AS target, a.predicate AS kind, \
                a.source AS assertion_source, a.source_ref, a.confidence, \
                a.verified, a.active, a.muted, a.observed_at, a.detail \
         FROM assertion a \
         WHERE a.subject_kind = 'tdoc' AND a.object_kind = 'tdoc' \
           AND a.predicate IN ('revision_of', 'merged_into', 'based_on') \
         ORDER BY target, source, kind, assertion_id"
    } else {
        "SELECT ec.assertion_id, ec.source, ec.target, ec.kind, \
                a.source AS assertion_source, ec.source_ref, ec.confidence, \
                ec.verified, 1 AS active, 0 AS muted, ec.observed_at, ec.detail \
         FROM edge_current ec \
         JOIN assertion a ON a.id = ec.assertion_id \
         ORDER BY ec.target, ec.source, ec.kind, ec.assertion_id"
    };
    let mut statement = conn.prepare(sql)?;
    let rows = statement.query_map([], map_edge)?;
    let mut edges = Vec::new();
    for row in rows {
        if let Some(edge) = row? {
            edges.push(edge);
        }
    }
    Ok(edges)
}

fn map_edge(row: &Row<'_>) -> rusqlite::Result<Option<LineageEdge>> {
    let source: Option<String> = row.get("source")?;
    let target: Option<String> = row.get("target")?;
    let (Some(source), Some(target)) = (source, target) else {
        // Malformed assertion with a null endpoint can never connect two
        // existing TDoc nodes; legacy drops it after node filtering.
        return Ok(None);
    };
    let detail_raw: Option<String> = row.get("detail")?;
    Ok(Some(LineageEdge {
        source,
        target,
        kind: row.get("kind")?,
        confidence: row.get("confidence")?,
        verified: int_bool(row.get::<_, i64>("verified")?),
        source_ref: row.get("source_ref")?,
        active: int_bool(row.get::<_, i64>("active")?),
        muted: int_bool(row.get::<_, i64>("muted")?),
        emails: Vec::new(),
        assertion_id: row.get("assertion_id")?,
        assertion_source: row.get("assertion_source")?,
        observed_at: row.get("observed_at")?,
        detail: json_value(detail_raw),
    }))
}

fn merged_from_map(
    conn: &Connection,
    titles: &BTreeMap<String, Option<String>>,
) -> Result<BTreeMap<String, Vec<MergeSource>>, rusqlite::Error> {
    let mut statement = conn
        .prepare("SELECT target, source, kind FROM edge_current ORDER BY target, source, kind")?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, Option<String>>("target")?,
            row.get::<_, Option<String>>("source")?,
            row.get::<_, String>("kind")?,
        ))
    })?;
    // target -> (has merged_into, sources from revision_of/merged_into)
    let mut grouped: BTreeMap<String, (bool, BTreeSet<String>)> = BTreeMap::new();
    for row in rows {
        let (target, source, kind) = row?;
        let (Some(target), Some(source)) = (target, source) else {
            continue;
        };
        let entry = grouped.entry(target).or_default();
        if kind == "merged_into" {
            entry.0 = true;
        }
        if kind == "revision_of" || kind == "merged_into" {
            entry.1.insert(source);
        }
    }
    let mut merged = BTreeMap::new();
    for (target, (has_merge, sources)) in grouped {
        if !has_merge {
            continue;
        }
        let sources: Vec<MergeSource> = sources
            .into_iter()
            .map(|source| {
                let title = titles.get(&source).cloned().flatten();
                MergeSource {
                    tdoc_number: source,
                    title,
                }
            })
            .collect();
        merged.insert(target, sources);
    }
    Ok(merged)
}

fn add_draft_nodes(
    conn: &Connection,
    existing_ids: &BTreeSet<String>,
    nodes: &mut Vec<LineageNode>,
    edges: &mut Vec<LineageEdge>,
) -> Result<(), rusqlite::Error> {
    let mut statement = conn.prepare(
        "SELECT a.id, a.tdoc_number, a.filename, a.logical_path, a.kind, \
                a.status, a.first_seen_at, a.remote_mtime, a.blob_hash, \
                a.remote_size, a.is_ephemeral, \
                t.agenda_item, t.topic, t.is_tracked, \
                (SELECT COUNT(*) FROM note n WHERE n.target_kind = 'draft' \
                 AND n.target_ref = CAST(a.id AS TEXT)) AS notes_count, \
                ns.status AS node_status, \
                CASE WHEN hn.target_ref IS NULL THEN 0 ELSE 1 END AS is_hidden \
         FROM artifact a JOIN tdoc t ON t.tdoc_number = a.tdoc_number \
         LEFT JOIN node_status ns \
           ON ns.target_kind = 'draft' AND ns.target_ref = CAST(a.id AS TEXT) \
         LEFT JOIN hidden_node hn \
           ON hn.target_kind = 'draft' AND hn.target_ref = CAST(a.id AS TEXT) \
         WHERE a.kind = 'working_draft' \
         ORDER BY a.tdoc_number, a.first_seen_at, a.id",
    )?;
    let rows = statement.query_map([], |row| {
        let id: i64 = row.get("id")?;
        let parent: String = row.get("tdoc_number")?;
        let filename: String = row.get("filename")?;
        let logical_path: String = row.get("logical_path")?;
        let artifact_kind: String = row.get("kind")?;
        let status: String = row.get("status")?;
        let title = if filename.is_empty() {
            logical_path.clone()
        } else {
            filename.clone()
        };
        let node = LineageNode {
            tdoc_number: format!("draft:{id}"),
            title: Some(title),
            decision: Some(status.clone()),
            state_source: Some("artifact".to_owned()),
            agenda_item: row.get("agenda_item")?,
            topic: row.get("topic")?,
            tdoc_type: Some("working draft".to_owned()),
            source: None,
            is_tracked: int_bool(row.get::<_, i64>("is_tracked")?),
            is_provisional: false,
            first_seen_at: row.get("first_seen_at")?,
            notes_count: count_usize(row.get::<_, i64>("notes_count")?),
            node_status: row.get("node_status")?,
            is_hidden: int_bool(row.get::<_, i64>("is_hidden")?),
            node_kind: "draft".to_owned(),
            attached_to: Some(parent.clone()),
            artifact_id: Some(id),
            logical_path: Some(logical_path),
            status: Some(status),
            remote_mtime: row.get("remote_mtime")?,
            filename: Some(filename),
            kind: Some(artifact_kind),
            blob_hash: row.get("blob_hash")?,
            remote_size: row.get("remote_size")?,
            is_ephemeral: Some(int_bool(row.get::<_, i64>("is_ephemeral")?)),
            merged_from: Vec::new(),
        };
        Ok((parent, node))
    })?;
    let mut drafts = Vec::new();
    for row in rows {
        drafts.push(row?);
    }
    for (parent, node) in drafts {
        if !existing_ids.contains(&parent) {
            continue;
        }
        let node_id = node.tdoc_number.clone();
        nodes.push(node);
        edges.push(LineageEdge {
            source: parent,
            target: node_id,
            kind: "has_draft".to_owned(),
            confidence: 1.0,
            verified: true,
            source_ref: None,
            active: true,
            muted: false,
            emails: Vec::new(),
            assertion_id: None,
            assertion_source: None,
            observed_at: None,
            detail: None,
        });
    }
    Ok(())
}

fn edge_kind_priority(kind: &str) -> u8 {
    match kind {
        "revision_of" => 0,
        "merged_into" => 1,
        "based_on" => 2,
        _ => 99,
    }
}

fn attach_edge_emails(conn: &Connection, edges: &mut [LineageEdge]) -> Result<(), rusqlite::Error> {
    for edge in edges.iter_mut() {
        edge.emails.clear();
    }
    let linkable: Vec<usize> = edges
        .iter()
        .enumerate()
        .filter(|(_, edge)| edge.kind != "has_draft")
        .map(|(index, _)| index)
        .collect();
    if linkable.is_empty() {
        return Ok(());
    }
    let mut node_ids: BTreeSet<String> = BTreeSet::new();
    for &index in &linkable {
        node_ids.insert(edges[index].source.clone());
        node_ids.insert(edges[index].target.clone());
    }
    if node_ids.is_empty() {
        return Ok(());
    }

    // `(COALESCE(date_utc, ingested_at), id, mail, mention_tdoc)`.
    let mut rows_data: Vec<(String, i64, MailSummary, String)> = Vec::new();
    let node_list: Vec<String> = node_ids.into_iter().collect();
    for chunk in node_list.chunks(500) {
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT e.*, m.tdoc_number AS mention_tdoc \
             FROM email e JOIN email_mention m ON m.email_id = e.id \
             WHERE m.tdoc_number IN ({placeholders}) \
             ORDER BY COALESCE(e.date_utc, e.ingested_at), e.id"
        );
        let mut statement = conn.prepare(&sql)?;
        let mut rows = statement.query(params_from_iter(
            chunk.iter().map(|value| SqlValue::Text(value.clone())),
        ))?;
        while let Some(row) = rows.next()? {
            let mail = map_mail_summary(row)?;
            let mention: String = row.get("mention_tdoc")?;
            let sort_key = mail
                .date_utc
                .clone()
                .unwrap_or_else(|| mail.ingested_at.clone());
            let id = mail.id;
            rows_data.push((sort_key, id, mail, mention));
        }
    }
    rows_data.sort_by(|left, right| (left.0.as_str(), left.1).cmp(&(right.0.as_str(), right.1)));

    let mut emails_order: Vec<i64> = Vec::new();
    let mut emails: HashMap<i64, MailSummary> = HashMap::new();
    let mut mentions: HashMap<i64, BTreeSet<String>> = HashMap::new();
    for (_, id, mail, mention) in rows_data {
        if emails.insert(id, mail).is_none() {
            emails_order.push(id);
        }
        mentions.entry(id).or_default().insert(mention);
    }

    for email_id in emails_order {
        let Some(tdocs) = mentions.get(&email_id) else {
            continue;
        };
        let mut best_edge: Option<usize> = None;
        let mut best_score = 0u8;
        let mut best_priority = 99u8;
        for &edge_index in &linkable {
            let edge = &edges[edge_index];
            let source_match = tdocs.contains(&edge.source);
            let target_match = tdocs.contains(&edge.target);
            let score = if source_match && target_match {
                3
            } else if target_match {
                2
            } else if source_match {
                1
            } else {
                0
            };
            if score == 0 {
                continue;
            }
            let priority = edge_kind_priority(&edge.kind);
            if score > best_score || (score == best_score && priority < best_priority) {
                best_edge = Some(edge_index);
                best_score = score;
                best_priority = priority;
            }
        }
        if let Some(edge_index) = best_edge {
            if let Some(mail) = emails.get(&email_id) {
                edges[edge_index].emails.push(mail.clone());
            }
        }
    }

    for edge in edges.iter_mut() {
        edge.emails.sort_by(|left, right| {
            let left_key = edge_email_sort_key(left);
            let right_key = edge_email_sort_key(right);
            (left_key.0, left_key.1).cmp(&(right_key.0, right_key.1))
        });
    }
    Ok(())
}

fn edge_email_sort_key(mail: &MailSummary) -> (&str, i64) {
    let primary = match mail.date_utc.as_deref() {
        Some(value) if !value.is_empty() => value,
        _ if !mail.ingested_at.is_empty() => mail.ingested_at.as_str(),
        _ => "",
    };
    (primary, mail.id)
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
