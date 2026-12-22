//! Deterministic whole-meeting Markdown export, finalization and mirror
//! materialization (S6-25).
//!
//! This module ports legacy `mirko/export.py` with injected UTC timestamps so
//! output never depends on hidden clocks:
//!
//! * [`ExportOptions`] mirrors the legacy `/api/export/markdown` query and
//!   `render_markdown` keyword options (all serde defaults match legacy).
//! * [`render_markdown`] renders deterministic Markdown from the repository
//!   projections (`list_tdocs`, `get_tdoc`, `timeline`, `lineage` with
//!   `include_inactive = true`), including header/freshness/counts, summary
//!   table, Mermaid `graph LR` lineage with inactive/muted branches, and
//!   detail sections only for TDocs with rendered annotation content.
//! * [`export_markdown`] atomically writes
//!   `exports/mirko-<sanitized-meeting-id>-<UTC timestamp>.md` through
//!   `write_contained_file_private` and returns the path and rendered text.
//! * [`reingest_latest_agenda`] selects the newest cached `agenda_html`
//!   artifact (`select_latest_agenda` on fixture filename/logical path) and
//!   reingests its blob bytes through [`AgendaIngestor`], returning `None`
//!   when there is no matching agenda artifact. A missing/corrupt blob is a
//!   typed error, matching legacy propagation.
//! * [`materialize_mirror`] links cached artifacts under `cache/mirror` with
//!   relative targets resolving to the content-addressed blobs. Existing
//!   links/files are atomically replaced by the S6-04 symlink helper; invalid
//!   paths, containment/symlink escapes and missing blobs are skipped and
//!   counted. Unlike legacy, dangling symlinks are not created for missing
//!   blobs.
//! * [`finalize`] mirrors legacy ordering: reingest the latest agenda, write
//!   the all-TDocs Markdown export, optionally materialize the mirror, then
//!   set `finalized`, `finalized_at` and `export_path` in `meeting_meta`
//!   within one SQLite transaction. Export writes and database metadata are
//!   atomic individually; if mirror/materialization or the metadata
//!   transaction fails, the already-completed export file remains but the
//!   `meeting_meta` flags are unchanged and no partial file is left behind.
//!   Re-finalizing at the same timestamp is idempotent (same path/bytes/flags).

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::blobs::{
    materialize_relative_symlink, validate_relative_path, write_contained_file_private, BlobError,
    BlobStore, ContainmentError,
};
use crate::config::ConfigError;
use crate::db::MirkoDbError;
use crate::folder::{MeetingFolder, MeetingFolderError};
use crate::ingest::agenda::{
    select_latest_agenda, AgendaIngestError, AgendaIngestResult, AgendaIngestor, IngestOptions,
    INGEST_KIND,
};
use crate::repository::lineage::{lineage, LineageEdge, LineageError, LineageNode, LineageQuery};
use crate::repository::tdocs::{
    find_tdoc, list_tdocs, timeline, MailSummary, TdocDetail, TdocListQuery, TdocReadError,
    TdocSummary,
};

fn default_true() -> bool {
    true
}

/// Options for [`render_markdown`] and [`export_markdown`].
///
/// Field defaults exactly match legacy `render_markdown` / `/api/export/markdown`:
/// tracked TDocs only, all sections enabled, mail disabled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExportOptions {
    #[serde(default = "default_true")]
    pub tracked_only: bool,
    pub agenda_item: Option<String>,
    #[serde(default = "default_true")]
    pub include_lineage: bool,
    #[serde(default = "default_true")]
    pub include_timeline: bool,
    #[serde(default = "default_true")]
    pub include_artifacts: bool,
    #[serde(default = "default_true")]
    pub include_notes: bool,
    #[serde(default = "default_true")]
    pub include_meeting_notes: bool,
    #[serde(default = "default_true")]
    pub include_state: bool,
    pub include_mail: bool,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            tracked_only: true,
            agenda_item: None,
            include_lineage: true,
            include_timeline: true,
            include_artifacts: true,
            include_notes: true,
            include_meeting_notes: true,
            include_state: true,
            include_mail: false,
        }
    }
}

/// Options for [`finalize`], mirroring legacy `finalize(include_mail, mirror)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FinalizeOptions {
    pub include_mail: bool,
    #[serde(default = "default_true")]
    pub mirror: bool,
}

impl Default for FinalizeOptions {
    fn default() -> Self {
        Self {
            include_mail: false,
            mirror: true,
        }
    }
}

/// Outcome of [`export_markdown`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkdownExport {
    /// Target path (`<folder>/exports/mirko-<slug>-<stamp>.md`).
    pub path: PathBuf,
    /// Folder-relative POSIX path (`exports/mirko-...md`), matching legacy
    /// `meeting_meta.export_path`.
    pub relative_path: String,
    /// Rendered Markdown text that was written.
    pub markdown: String,
}

/// Counts from [`materialize_mirror`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirrorReport {
    /// Relative symlinks successfully materialized/replaced.
    pub linked: usize,
    /// Rows skipped because of invalid/unsafe paths, containment/symlink
    /// issues, missing blobs or an existing directory target.
    pub skipped: usize,
}

/// Outcome of [`finalize`], matching legacy `FinalizeResponse`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinalizeResult {
    pub status: String,
    pub export_path: String,
    pub mirror_links: usize,
    pub finalized_at: String,
}

/// Typed errors from export, finalize and mirror operations.
#[derive(Debug, Error)]
pub enum ExportError {
    #[error(transparent)]
    Folder(#[from] MeetingFolderError),

    #[error(transparent)]
    Db(#[from] MirkoDbError),

    #[error(transparent)]
    Config(#[from] ConfigError),

    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),

    #[error(transparent)]
    Tdoc(#[from] TdocReadError),

    #[error(transparent)]
    Lineage(#[from] LineageError),

    #[error(transparent)]
    Agenda(#[from] AgendaIngestError),

    #[error(transparent)]
    Blob(#[from] BlobError),

    #[error(transparent)]
    Containment(#[from] ContainmentError),

    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

/// Render the deterministic Markdown export for a portable meeting folder.
pub fn render_markdown(
    folder: &MeetingFolder,
    options: &ExportOptions,
    generated_at: DateTime<Utc>,
) -> Result<String, ExportError> {
    let connection = folder.open_db_read_only()?;
    render_markdown_in_connection(&connection, folder, options, generated_at)
}

/// Render the deterministic Markdown export over an existing connection.
pub fn render_markdown_in_connection(
    connection: &Connection,
    folder: &MeetingFolder,
    options: &ExportOptions,
    generated_at: DateTime<Utc>,
) -> Result<String, ExportError> {
    let config = folder.config();
    let moment = generated_at;
    let agenda_item = options
        .agenda_item
        .as_deref()
        .filter(|value| !value.is_empty());

    let mut summaries = list_tdocs(connection, &TdocListQuery::default())?;
    if options.tracked_only {
        summaries.retain(|item| item.is_tracked);
    }
    if let Some(item) = agenda_item {
        summaries.retain(|summary| summary.agenda_item.as_deref() == Some(item));
    }
    let tracked_count = summaries.iter().filter(|item| item.is_tracked).count();

    let endpoint_id = config.source.endpoint_id();
    let state: Option<(Option<String>, Option<String>)> = connection
        .query_row(
            "SELECT last_success_at, last_error FROM sync_state \
             WHERE endpoint_id = ?1",
            [endpoint_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;

    let graph = lineage(
        connection,
        &LineageQuery {
            tracked_only: options.tracked_only,
            include_inactive: true,
            include_drafts: false,
        },
    )?;
    let (nodes, edges) = filter_graph(graph.nodes, graph.edges, agenda_item);

    let mut lines: Vec<String> = Vec::new();
    lines.push(format!("# {}", config.meeting.title));
    lines.push(String::new());
    lines.push(format!("- Meeting: `{}`", config.meeting.id));
    lines.push(format!("- Generated: {}", stamp(moment)));
    lines.push(format!("- Endpoint: `{endpoint_id}`"));
    match &state {
        None => lines.push("- Freshness: never synced".to_owned()),
        Some((last_success_at, last_error)) => {
            let last_sync = last_success_at
                .as_deref()
                .filter(|value| !value.is_empty())
                .unwrap_or("never");
            lines.push(format!("- Last sync: {last_sync}"));
            if let Some(error) = last_error.as_deref().filter(|value| !value.is_empty()) {
                lines.push(format!("- Last sync error: {error}"));
            }
        }
    }
    let mut scope = if options.tracked_only {
        "tracked only".to_owned()
    } else {
        "all TDocs".to_owned()
    };
    if let Some(item) = agenda_item {
        scope.push_str(&format!(", agenda {item}"));
    }
    lines.push(format!(
        "- Counts: {} TDocs ({}), {} tracked, {} lineage edges",
        summaries.len(),
        scope,
        tracked_count,
        edges.len()
    ));
    lines.push(String::new());

    lines.push("## Summary".to_owned());
    lines.push(String::new());
    let mut columns = vec!["TDoc", "Agenda", "Type"];
    if options.include_state {
        columns.push("State");
    }
    columns.push("Source");
    if options.include_notes {
        columns.push("Notes");
    }
    columns.push("Tracked");
    lines.push(format!("| {} |", columns.join(" | ")));
    lines.push(format!("|{}", "---|".repeat(columns.len())));
    for item in &summaries {
        let mut cells = vec![
            cell(Some(item.tdoc_number.as_str())),
            cell(item.agenda_item.as_deref()),
            cell(item.tdoc_type.as_deref()),
        ];
        if options.include_state {
            cells.push(cell(item.decision.as_deref()));
        }
        cells.push(cell(item.source.as_deref()));
        if options.include_notes {
            cells.push(item.notes_count.to_string());
        }
        cells.push(if item.is_tracked { "yes" } else { "no" }.to_owned());
        lines.push(format!("| {} |", cells.join(" | ")));
    }
    lines.push(String::new());

    if options.include_lineage {
        lines.push("## Lineage".to_owned());
        lines.push(String::new());
        let (mermaid_lines, inactive) = mermaid(&nodes, &edges);
        lines.extend(mermaid_lines);
        lines.push(String::new());
        if !inactive.is_empty() {
            lines.push("Muted / inactive branches:".to_owned());
            lines.push(String::new());
            lines.extend(inactive);
            lines.push(String::new());
        }
    }

    for summary in &summaries {
        if !has_detail_content(
            summary,
            options.include_mail,
            options.include_notes,
            options.include_meeting_notes,
        ) {
            continue;
        }
        let Some(detail) = find_tdoc(connection, &summary.tdoc_number)? else {
            continue;
        };
        render_detail(connection, &detail, options, &mut lines)?;
    }

    let mut rendered = lines.join("\n");
    let trimmed_len = rendered.trim_end().len();
    rendered.truncate(trimmed_len);
    rendered.push('\n');
    Ok(rendered)
}

fn render_detail(
    connection: &Connection,
    detail: &TdocDetail,
    options: &ExportOptions,
    lines: &mut Vec<String>,
) -> Result<(), ExportError> {
    lines.push(format!("## {}", detail.tdoc_number));
    lines.push(String::new());
    if let Some(title) = detail.title.as_deref().filter(|value| !value.is_empty()) {
        lines.push(format!("**{title}**"));
        lines.push(String::new());
    }
    lines.push(format!("- Agenda: {}", cell(detail.agenda_item.as_deref())));
    lines.push(format!("- Type: {}", cell(detail.tdoc_type.as_deref())));
    if options.include_state {
        lines.push(format!("- State: {}", cell(detail.decision.as_deref())));
        if let Some(status) = detail
            .node_status
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            lines.push(format!("- Status: {}", cell(Some(status))));
        }
    }
    lines.push(format!("- Source: {}", cell(detail.source.as_deref())));
    lines.push(format!("- For: {}", cell(detail.for_action.as_deref())));
    lines.push(format!(
        "- Release / WI: {} / {}",
        cell(detail.release.as_deref()),
        cell(detail.wi_code.as_deref())
    ));
    if options.include_meeting_notes {
        if let Some(note) = detail
            .treated_note
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            lines.push(format!("- Meeting note: {}", cell(Some(note))));
        }
    }
    lines.push(String::new());

    if options.include_timeline {
        lines.push("### Timeline".to_owned());
        lines.push(String::new());
        let events = timeline(connection, &detail.tdoc_number)?;
        if events.is_empty() {
            lines.push("_No events._".to_owned());
        }
        for event in &events {
            let when = event
                .occurred_at
                .as_deref()
                .filter(|value| !value.is_empty())
                .unwrap_or("unknown");
            let suffix = if event.ephemeral {
                " _(ephemeral)_"
            } else {
                ""
            };
            let extra = event
                .detail
                .as_deref()
                .filter(|value| !value.is_empty())
                .map(|value| format!(" — {value}"))
                .unwrap_or_default();
            let title = event.title.as_deref().unwrap_or("");
            lines.push(format!("- {when} · {}: {title}{extra}{suffix}", event.kind));
        }
        lines.push(String::new());
    }

    if options.include_artifacts {
        lines.push("### Artifacts".to_owned());
        lines.push(String::new());
        if detail.artifacts.is_empty() {
            lines.push("_No cached artifacts._".to_owned());
        }
        for artifact in &detail.artifacts {
            let suffix = if artifact.is_ephemeral {
                " _(ephemeral)_"
            } else {
                ""
            };
            lines.push(format!(
                "- `{}` ({}, {}){suffix}",
                artifact.logical_path, artifact.kind, artifact.status
            ));
        }
        lines.push(String::new());
    }

    if options.include_notes {
        lines.push("### Notes".to_owned());
        lines.push(String::new());
        if detail.notes.is_empty() {
            lines.push("_No notes._".to_owned());
        }
        for note in &detail.notes {
            lines.push(format!("- {}", note.body));
        }
        lines.push(String::new());
    }

    if options.include_mail {
        lines.push("### Mail".to_owned());
        lines.push(String::new());
        if detail.emails.is_empty() {
            lines.push("_No linked mail._".to_owned());
        }
        for mail in &detail.emails {
            lines.push(format_mail_line(mail));
        }
        lines.push(String::new());
    }
    Ok(())
}

fn format_mail_line(mail: &MailSummary) -> String {
    let date = mail
        .date_utc
        .as_deref()
        .filter(|value| !value.is_empty())
        .unwrap_or(&mail.ingested_at);
    let from = mail
        .from_addr
        .as_deref()
        .filter(|value| !value.is_empty())
        .unwrap_or("unknown");
    let subject = mail
        .subject
        .as_deref()
        .filter(|value| !value.is_empty())
        .unwrap_or("(no subject)");
    format!("- {date} · {from} · {subject}")
}

fn has_detail_content(
    summary: &TdocSummary,
    include_mail: bool,
    include_notes: bool,
    include_meeting_notes: bool,
) -> bool {
    if include_notes && summary.notes_count != 0 {
        return true;
    }
    if include_meeting_notes
        && summary
            .treated_note
            .as_deref()
            .is_some_and(|value| !value.is_empty())
    {
        return true;
    }
    if include_mail && summary.mention_count != 0 {
        return true;
    }
    false
}

fn filter_graph(
    nodes: Vec<LineageNode>,
    edges: Vec<LineageEdge>,
    agenda_item: Option<&str>,
) -> (Vec<LineageNode>, Vec<LineageEdge>) {
    let Some(item) = agenda_item else {
        return (nodes, edges);
    };
    let keep: BTreeSet<String> = nodes
        .iter()
        .filter(|node| node.agenda_item.as_deref() == Some(item))
        .map(|node| node.tdoc_number.clone())
        .collect();
    let nodes = nodes
        .into_iter()
        .filter(|node| keep.contains(&node.tdoc_number))
        .collect();
    let edges = edges
        .into_iter()
        .filter(|edge| keep.contains(&edge.source) && keep.contains(&edge.target))
        .collect();
    (nodes, edges)
}

fn mermaid(nodes: &[LineageNode], edges: &[LineageEdge]) -> (Vec<String>, Vec<String>) {
    let mut lines = vec!["```mermaid".to_owned(), "graph LR".to_owned()];
    for node in nodes {
        let title = label(node.title.as_deref());
        lines.push(format!(
            "  {}[\"{}<br/>{}\"]",
            node_id(&node.tdoc_number),
            node.tdoc_number,
            title
        ));
    }
    let mut inactive: Vec<String> = Vec::new();
    let mut muted_nodes: BTreeSet<String> = BTreeSet::new();
    for edge in edges {
        let source = node_id(&edge.source);
        let target = node_id(&edge.target);
        let edge_label = label(Some(&edge.kind));
        let inactive_edge = !edge.active || edge.muted;
        let arrow = if inactive_edge { "-.->" } else { "-->" };
        lines.push(format!("  {source} {arrow}|{edge_label}| {target}"));
        if inactive_edge {
            inactive.push(format!(
                "- {} → {} ({}, inactive hint)",
                edge.source, edge.target, edge.kind
            ));
            muted_nodes.insert(source);
            muted_nodes.insert(target);
        }
    }
    if !muted_nodes.is_empty() {
        lines.push("  classDef muted stroke-dasharray: 4 4,stroke:#999,color:#777".to_owned());
        lines.push(format!(
            "  class {} muted",
            muted_nodes.into_iter().collect::<Vec<_>>().join(",")
        ));
    }
    lines.push("```".to_owned());
    (lines, inactive)
}

fn cell(value: Option<&str>) -> String {
    value.unwrap_or("").replace('|', "\\|").replace('\n', " ")
}

fn label(value: Option<&str>) -> String {
    value
        .unwrap_or("")
        .replace('"', "'")
        .replace('|', "/")
        .replace('\n', "<br/>")
}

fn node_id(tdoc: &str) -> String {
    let mut rendered = String::from("T_");
    for character in tdoc.chars() {
        if character.is_ascii_alphanumeric() || character == '_' {
            rendered.push(character);
        } else {
            rendered.push('_');
        }
    }
    rendered
}

fn stamp(moment: DateTime<Utc>) -> String {
    moment.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn export_stamp(moment: DateTime<Utc>) -> String {
    moment.format("%Y%m%dT%H%M%SZ").to_string()
}

fn slug(meeting_id: &str) -> String {
    let mut rendered = String::new();
    let mut in_invalid_run = false;
    for character in meeting_id.chars() {
        if character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-') {
            rendered.push(character);
            in_invalid_run = false;
        } else if !in_invalid_run {
            rendered.push('-');
            in_invalid_run = true;
        }
    }
    rendered
}

/// Export Markdown atomically under `exports/`, returning path and text.
pub fn export_markdown(
    folder: &MeetingFolder,
    options: &ExportOptions,
    generated_at: DateTime<Utc>,
) -> Result<MarkdownExport, ExportError> {
    let markdown = render_markdown(folder, options, generated_at)?;
    let filename = format!(
        "mirko-{}-{}.md",
        slug(&folder.config().meeting.id),
        export_stamp(generated_at)
    );
    let relative_path = format!("exports/{filename}");
    let path = write_contained_file_private(folder.root(), &relative_path, markdown.as_bytes())?;
    Ok(MarkdownExport {
        path,
        relative_path,
        markdown,
    })
}

/// Reingest the newest cached `agenda_html` artifact, returning the ingest
/// outcome or `None` when no matching agenda artifact exists.
pub fn reingest_latest_agenda(
    folder: &MeetingFolder,
    generated_at: DateTime<Utc>,
) -> Result<Option<AgendaIngestResult>, ExportError> {
    #[derive(Clone)]
    struct AgendaArtifact {
        logical_path: String,
        blob_hash: String,
    }

    let (by_name, latest_path) = {
        let connection = folder.open_db_read_only()?;
        let mut statement = connection.prepare(
            "SELECT logical_path, filename, blob_hash FROM artifact \
             WHERE kind = ?1 AND blob_hash IS NOT NULL ORDER BY id DESC",
        )?;
        let rows = statement
            .query_map([INGEST_KIND], |row| {
                let logical_path: String = row.get(0)?;
                let filename: String = row.get(1)?;
                let blob_hash: String = row.get(2)?;
                Ok((logical_path, filename, blob_hash))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut by_name: BTreeMap<String, AgendaArtifact> = BTreeMap::new();
        for (logical_path, filename, blob_hash) in rows {
            let name = if filename.is_empty() {
                logical_path.clone()
            } else {
                filename
            };
            by_name.insert(
                name,
                AgendaArtifact {
                    logical_path,
                    blob_hash,
                },
            );
        }
        let latest = select_latest_agenda(by_name.keys().map(String::as_str));
        (by_name, latest)
    };

    let Some(latest) = latest_path else {
        return Ok(None);
    };
    let Some(artifact) = by_name.get(&latest) else {
        return Ok(None);
    };
    let blobs = BlobStore::new(folder.blobs_dir());
    let raw = blobs.read_bytes(&artifact.blob_hash)?;
    let ingestor = AgendaIngestor::from_folder(folder)?.with_clock(move || generated_at);
    let result = ingestor.ingest_html(
        &raw,
        Some(&artifact.logical_path),
        &IngestOptions::default(),
    )?;
    Ok(Some(result))
}

/// Materialize the Markdown mirror using the folder's blob store.
pub fn materialize_mirror(folder: &MeetingFolder) -> Result<MirrorReport, ExportError> {
    let blobs = BlobStore::new(folder.blobs_dir());
    let connection = folder.open_db_read_only()?;
    materialize_mirror_in_connection(&connection, folder, &blobs)
}

/// Materialize the Markdown mirror with an explicit blob store.
pub fn materialize_mirror_with_store(
    folder: &MeetingFolder,
    blobs: &BlobStore,
) -> Result<MirrorReport, ExportError> {
    let connection = folder.open_db_read_only()?;
    materialize_mirror_in_connection(&connection, folder, blobs)
}

/// Materialize the Markdown mirror over an existing read-only connection.
pub fn materialize_mirror_in_connection(
    connection: &Connection,
    folder: &MeetingFolder,
    blobs: &BlobStore,
) -> Result<MirrorReport, ExportError> {
    let rows: Vec<(String, String)> = {
        let mut statement = connection.prepare(
            "SELECT logical_path, blob_hash FROM artifact \
             WHERE blob_hash IS NOT NULL ORDER BY logical_path, id",
        )?;
        let rows = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };

    let mirror_root = folder.mirror_dir();
    let mut report = MirrorReport::default();
    for (logical_path, blob_hash) in rows {
        if validate_relative_path(&logical_path).is_err() {
            report.skipped += 1;
            continue;
        }
        let blob_exists = matches!(blobs.has(&blob_hash), Ok(true));
        if !blob_exists {
            report.skipped += 1;
            continue;
        }
        let blob_path = match blobs.path_for(&blob_hash) {
            Ok(path) => path,
            Err(_) => {
                report.skipped += 1;
                continue;
            }
        };
        let target_path = mirror_root.join(&logical_path);
        let parent = target_path.parent().unwrap_or(&mirror_root);
        let Some(target_relative) = relative_link_target(parent, &blob_path) else {
            report.skipped += 1;
            continue;
        };
        match materialize_relative_symlink(&mirror_root, &logical_path, &target_relative) {
            Ok(_) => report.linked += 1,
            Err(error) if is_unsafe_containment(&error) => {
                report.skipped += 1;
            }
            Err(error) => return Err(ExportError::Containment(error)),
        }
    }
    Ok(report)
}

fn is_unsafe_containment(error: &ContainmentError) -> bool {
    matches!(
        error,
        ContainmentError::InvalidPath(_)
            | ContainmentError::InvalidLinkTarget { .. }
            | ContainmentError::EmptyRoot
            | ContainmentError::SymlinkRoot(_)
            | ContainmentError::RootNotDirectory(_)
            | ContainmentError::SymlinkComponent(_)
            | ContainmentError::NotDirectory(_)
            | ContainmentError::TargetIsDirectory(_)
            | ContainmentError::NotRegularFile(_)
    )
}

/// Compute a relative symlink target from `link_parent` to `blob_path`.
fn relative_link_target(
    link_parent: &std::path::Path,
    blob_path: &std::path::Path,
) -> Option<String> {
    use std::path::Component;

    if link_parent.is_absolute() != blob_path.is_absolute() {
        return None;
    }
    const ROOT_SENTINEL: &str = "\u{0}root";
    fn components(path: &std::path::Path) -> Option<Vec<String>> {
        path.components()
            .filter_map(|component| match component {
                Component::CurDir => None,
                Component::ParentDir => Some(Some("..".to_owned())),
                Component::Normal(part) => Some(part.to_str().map(str::to_owned)),
                Component::RootDir => Some(Some(ROOT_SENTINEL.to_owned())),
                Component::Prefix(prefix) => Some(prefix.as_os_str().to_str().map(str::to_owned)),
            })
            .collect()
    }
    let from = components(link_parent)?;
    let to = components(blob_path)?;
    let mut common = 0;
    while common < from.len() && common < to.len() && from[common] == to[common] {
        common += 1;
    }
    let mut parts: Vec<&str> = Vec::new();
    for component in &from[common..] {
        if component == ROOT_SENTINEL || component.is_empty() || component == ".." {
            return None;
        }
        parts.push("..");
    }
    for component in &to[common..] {
        if component == ROOT_SENTINEL || component.is_empty() {
            return None;
        }
        parts.push(component.as_str());
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

/// Finalize the meeting: reingest latest agenda, export Markdown, optionally
/// materialize the mirror, then atomically record metadata flags.
pub fn finalize(
    folder: &MeetingFolder,
    options: &FinalizeOptions,
    generated_at: DateTime<Utc>,
) -> Result<FinalizeResult, ExportError> {
    let moment = generated_at;
    let _ = reingest_latest_agenda(folder, moment)?;
    let export_options = ExportOptions {
        tracked_only: false,
        include_mail: options.include_mail,
        ..ExportOptions::default()
    };
    let exported = export_markdown(folder, &export_options, moment)?;
    let mirror_report = if options.mirror {
        materialize_mirror(folder)?
    } else {
        MirrorReport::default()
    };
    let finalized_at = stamp(moment);

    let db = folder.open_db()?;
    let mut connection = db.connect()?;
    let transaction = connection.transaction()?;
    transaction.execute(
        "INSERT INTO meeting_meta(key, value) VALUES ('finalized', '1') \
         ON CONFLICT(key) DO UPDATE SET value = '1'",
        [],
    )?;
    transaction.execute(
        "INSERT INTO meeting_meta(key, value) VALUES ('finalized_at', ?1) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [finalized_at.as_str()],
    )?;
    transaction.execute(
        "INSERT INTO meeting_meta(key, value) VALUES ('export_path', ?1) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [exported.relative_path.as_str()],
    )?;
    transaction.commit()?;

    Ok(FinalizeResult {
        status: "finalized".to_owned(),
        export_path: exported.relative_path,
        mirror_links: mirror_report.linked,
        finalized_at,
    })
}
