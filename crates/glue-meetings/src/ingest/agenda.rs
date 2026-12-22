//! Persistence for Mirko agenda HTML and pre-meeting Excel allocation
//! ingestion (S6-13).
//!
//! This module ports the persistence half of legacy
//! `mirko.ingest.agenda_ingest`: `ingest_run` content-hash idempotence, TDoc
//! projection upserts, append-only lineage/decision assertions, deterministic
//! conflict opening/closing and `select_latest_agenda`. Parsing and lineage
//! derivation are delegated to S6-11 (`agenda_html`), S6-12 (`agenda_lineage`)
//! and S6-14 (`excel`).
//!
//! # Precedence and idempotence
//!
//! * HTML ingestion is authoritative: non-empty HTML fields update the `tdoc`
//!   projection and always replace `decision`, `state_source` and `raw_meta`.
//! * Excel ingestion only fills gaps. Existing non-empty projection fields and
//!   existing HTML/user state (`state_source` in `html`/`user`) are preserved;
//!   otherwise Excel may populate the pre-meeting decision/state/raw metadata.
//! * The latest successful `ingest_run` for the same kind with the same SHA-256
//!   content hash makes a subsequent ingest a no-op (`unchanged`) unless
//!   [`IngestOptions::force`] is set. A forced or changed ingest creates a new
//!   run and re-applies the projection/assertion sync without duplicating
//!   active assertions.
//!
//! # Append-only assertions and conflicts
//!
//! * Lineage edges (`revision_of`, `merged_into`, `based_on`) and decisions are
//!   stored as append-only `assertion` rows. HTML assertions are `verified`
//!   when the source explicitly provided the fact; Excel assertions are always
//!   unverified and confidence is capped at `0.5`.
//! * Re-ingesting a changed fact inserts a new assertion and deactivates/mutes
//!   the previous one with `superseded_by` when a single replacement exists.
//! * HTML-covered Excel assertions are muted/deactivated and never remain the
//!   active duplicate fact.
//! * HTML ingestion reconciles active `source='user'` decision assertions:
//!   agreement re-verifies the user assertion and closes an open conflict with
//!   resolution `html_agrees`; disagreement opens/merges an open `decision`
//!   conflict. Lineage/parser issues open conflicts with predicate `lineage`
//!   for `missing_replaced_by`/`revision_conflict`, otherwise the issue kind.
//!
//! User conflict resolution mutations (`accept_html`, `keep_mine`, `repair`)
//! belong to the repository mutation layer (S6-24), not ingest; this module
//! exposes [`open_conflict`], [`close_conflict`] and [`list_conflicts`] hooks
//! for that layer and for tests.
//!
//! All database mutations for one ingest happen in a single transaction; parse
//! or persistence failures leave the database unchanged. Legacy agenda/Excel
//! ingest never writes blobs or `artifact` rows, so neither does this port.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::config::ConfigError;
use crate::db::{MirkoDb, MirkoDbError};
use crate::folder::{MeetingFolder, MeetingFolderError};
use crate::ingest::agenda_html::{
    parse_agenda_html_str, timestamp_from_filename, AgendaHtmlError, AgendaRow, LineageIssue,
};
use crate::ingest::agenda_lineage::{
    enrich_parsed_agenda, parse_agenda_bytes_with_lineage, AgendaLineageResult, LineageEdge,
};
use crate::ingest::excel::{parse_allocation_excel_bytes_with_lineage, ExcelParseError};
use crate::policy::SessionPolicy;

/// `ingest_run.kind` for agenda HTML snapshots.
pub const INGEST_KIND: &str = "agenda_html";
/// `ingest_run.kind` for pre-meeting allocation workbooks.
pub const EXCEL_KIND: &str = "allocation_excel";
/// Assertion `source` for authoritative HTML agenda values.
pub const SOURCE_HTML: &str = "html";
/// Assertion `source` for pre-meeting Excel values.
pub const SOURCE_EXCEL: &str = "excel";
/// Assertion `source` for user assertions.
pub const SOURCE_USER: &str = "user";
/// Default legacy glob for agenda HTML filenames.
pub const DEFAULT_AGENDA_PATTERN: &str = "AgendaWithTdocAllocation_*.htm";
/// Lineage predicates projected into `edge_current`.
pub const LINEAGE_PREDICATES: [&str; 3] = ["revision_of", "merged_into", "based_on"];

/// Outcome of one agenda/Excel ingest call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IngestStatus {
    /// A new `ingest_run` was recorded and projections were updated.
    Ingested,
    /// The latest successful run already had the same content hash.
    Unchanged,
}

impl IngestStatus {
    /// Legacy status string (`"ingested"` or `"unchanged"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ingested => "ingested",
            Self::Unchanged => "unchanged",
        }
    }
}

impl std::fmt::Display for IngestStatus {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl PartialEq<&str> for IngestStatus {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<IngestStatus> for &str {
    fn eq(&self, other: &IngestStatus) -> bool {
        *self == other.as_str()
    }
}

/// Typed errors from agenda/Excel persistence.
#[derive(Debug, Error)]
pub enum AgendaIngestError {
    #[error(transparent)]
    Html(#[from] AgendaHtmlError),

    #[error(transparent)]
    Excel(#[from] ExcelParseError),

    #[error(transparent)]
    Db(#[from] MirkoDbError),

    #[error(transparent)]
    Folder(#[from] MeetingFolderError),

    #[error(transparent)]
    Config(#[from] ConfigError),

    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),

    #[error(transparent)]
    Json(#[from] serde_json::Error),

    #[error("failed to read {path}: {source}")]
    ReadFile {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// Options controlling one agenda/Excel ingest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IngestOptions {
    /// Bypass content-hash idempotence and record a new run.
    pub force: bool,
    /// Override `ingest_run.endpoint_id` (defaults to the folder source
    /// endpoint when constructed from a [`MeetingFolder`]).
    pub endpoint_id: Option<String>,
    /// Override assertion `source_ref`; defaults to `path` or the content hash.
    pub source_ref: Option<String>,
    /// Explicit agenda HTML encoding label passed to the S6-11 decoder.
    pub encoding_override: Option<String>,
}

impl IngestOptions {
    /// Default options (`force = false`).
    pub fn new() -> Self {
        Self::default()
    }

    /// Set [`Self::force`].
    pub fn with_force(mut self, force: bool) -> Self {
        self.force = force;
        self
    }

    /// Set [`Self::endpoint_id`].
    pub fn with_endpoint_id(mut self, endpoint_id: impl Into<String>) -> Self {
        self.endpoint_id = Some(endpoint_id.into());
        self
    }

    /// Set [`Self::source_ref`].
    pub fn with_source_ref(mut self, source_ref: impl Into<String>) -> Self {
        self.source_ref = Some(source_ref.into());
        self
    }

    /// Set [`Self::encoding_override`].
    pub fn with_encoding_override(mut self, encoding: impl Into<String>) -> Self {
        self.encoding_override = Some(encoding.into());
        self
    }
}

/// Result of persisting one agenda HTML or Excel allocation snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgendaIngestResult {
    pub status: IngestStatus,
    pub ingest_run_id: i64,
    pub content_hash: String,
    pub row_count: usize,
    pub edge_count: usize,
    pub issue_count: usize,
    pub source_timestamp: Option<String>,
    #[serde(default)]
    pub issues: Vec<LineageIssue>,
}

/// One conflict row with its parsed assertion id list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictRow {
    pub id: i64,
    pub predicate: String,
    pub subject_ref: String,
    pub assertion_ids: Vec<i64>,
    pub status: String,
    pub resolution: Option<String>,
    pub created_at: String,
    pub resolved_at: Option<String>,
}

/// Clock used for deterministic timestamps in tests and callers.
pub type AgendaClock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

fn system_now() -> DateTime<Utc> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = i64::try_from(duration.as_secs()).unwrap_or(i64::MAX);
    DateTime::<Utc>::from_timestamp(seconds, duration.subsec_nanos()).unwrap_or_else(|| {
        DateTime::<Utc>::from_timestamp(0, 0).expect("Unix epoch is a valid UTC timestamp")
    })
}

/// Format a moment in legacy `%Y-%m-%dT%H:%M:%S.%fZ` UTC form.
pub fn format_utc_timestamp(moment: DateTime<Utc>) -> String {
    moment.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()
}

/// Current UTC time in legacy timestamp form.
pub fn now_utc_timestamp() -> String {
    format_utc_timestamp(system_now())
}

/// SHA-256 of `bytes` as lowercase hexadecimal.
pub fn content_hash(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut output, "{byte:02x}");
    }
    output
}

/// Tolerant parser for `conflict.assertion_ids` JSON (legacy `_assertion_ids`).
pub fn parse_assertion_ids(raw: &str) -> Vec<i64> {
    if raw.trim().is_empty() {
        return Vec::new();
    }
    let Ok(serde_json::Value::Array(items)) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Vec::new();
    };
    let mut ids = Vec::with_capacity(items.len());
    for item in items {
        match item {
            serde_json::Value::Number(number) => match number.as_i64() {
                Some(id) => ids.push(id),
                None => return Vec::new(),
            },
            serde_json::Value::String(text) => match text.parse::<i64>() {
                Ok(id) => ids.push(id),
                Err(_) => return Vec::new(),
            },
            _ => return Vec::new(),
        }
    }
    ids
}

/// Encode conflict assertion ids in legacy `json.dumps(list)` spacing.
fn encode_assertion_ids(ids: &[i64]) -> String {
    if ids.is_empty() {
        return "[]".to_owned();
    }
    let parts: Vec<String> = ids.iter().map(i64::to_string).collect();
    format!("[{}]", parts.join(", "))
}

/// Open (or merge assertion ids into) the single open conflict for
/// `(predicate, subject_ref)`.
///
/// Does not commit; callers own the transaction.
pub fn open_conflict(
    connection: &Connection,
    predicate: &str,
    subject_ref: &str,
    assertion_ids: &[i64],
    observed_at: &str,
) -> Result<i64, AgendaIngestError> {
    let existing = connection
        .query_row(
            "SELECT id, assertion_ids FROM conflict \
             WHERE predicate = ?1 AND subject_ref = ?2 AND status = 'open'",
            params![predicate, subject_ref],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .optional()?;

    if let Some((existing_id, existing_raw)) = existing {
        let mut merged_ids = parse_assertion_ids(existing_raw.as_deref().unwrap_or(""));
        for assertion_id in assertion_ids {
            if !merged_ids.contains(assertion_id) {
                merged_ids.push(*assertion_id);
            }
        }
        let payload = encode_assertion_ids(&merged_ids);
        connection.execute(
            "UPDATE conflict SET assertion_ids = ? WHERE id = ?",
            params![payload, existing_id],
        )?;
        return Ok(existing_id);
    }

    let mut unique_ids: Vec<i64> = Vec::new();
    for assertion_id in assertion_ids {
        if !unique_ids.contains(assertion_id) {
            unique_ids.push(*assertion_id);
        }
    }
    let payload = encode_assertion_ids(&unique_ids);
    connection.execute(
        "INSERT INTO conflict(predicate, subject_ref, assertion_ids, status, created_at) \
         VALUES (?1, ?2, ?3, 'open', ?4)",
        params![predicate, subject_ref, payload, observed_at],
    )?;
    Ok(connection.last_insert_rowid())
}

/// Close open conflicts for `(predicate, subject_ref)` with `resolution`.
///
/// Does not commit; callers own the transaction. Returns the number of rows
/// updated (legacy updates all open matches for the subject/predicate).
pub fn close_conflict(
    connection: &Connection,
    predicate: &str,
    subject_ref: &str,
    resolution: &str,
    observed_at: &str,
) -> Result<usize, AgendaIngestError> {
    Ok(connection.execute(
        "UPDATE conflict SET status = 'resolved', resolution = ?, resolved_at = ? \
         WHERE predicate = ? AND subject_ref = ? AND status = 'open'",
        params![resolution, observed_at, predicate, subject_ref],
    )?)
}

/// List conflict rows ordered by `(created_at, id)`, optionally filtered by
/// status. Mirrors legacy repository ordering without performing resolution.
pub fn list_conflicts(
    connection: &Connection,
    status: Option<&str>,
) -> Result<Vec<ConflictRow>, AgendaIngestError> {
    let sql = if status.is_some() {
        "SELECT id, predicate, subject_ref, assertion_ids, status, resolution, \
                created_at, resolved_at FROM conflict WHERE status = ? \
         ORDER BY created_at, id"
    } else {
        "SELECT id, predicate, subject_ref, assertion_ids, status, resolution, \
                created_at, resolved_at FROM conflict ORDER BY created_at, id"
    };
    let mut statement = connection.prepare(sql)?;
    let mut rows = Vec::new();
    match status {
        Some(value) => {
            let mapped = statement.query_map(params![value], map_conflict_row)?;
            for row in mapped {
                rows.push(row?);
            }
        }
        None => {
            let mapped = statement.query_map([], map_conflict_row)?;
            for row in mapped {
                rows.push(row?);
            }
        }
    }
    Ok(rows)
}

fn map_conflict_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ConflictRow> {
    let raw_ids: Option<String> = row.get(3)?;
    Ok(ConflictRow {
        id: row.get(0)?,
        predicate: row.get(1)?,
        subject_ref: row.get(2)?,
        assertion_ids: parse_assertion_ids(raw_ids.as_deref().unwrap_or("")),
        status: row.get(4)?,
        resolution: row.get(5)?,
        created_at: row.get(6)?,
        resolved_at: row.get(7)?,
    })
}

/// Agenda/Excel persistence facade over a [`MirkoDb`] and [`SessionPolicy`].
#[derive(Clone)]
pub struct AgendaIngestor {
    db: MirkoDb,
    policy: SessionPolicy,
    endpoint_id: Option<String>,
    clock: AgendaClock,
}

impl AgendaIngestor {
    /// Create an ingestor over a migrated Mirko database handle.
    pub fn new(db: MirkoDb, policy: SessionPolicy) -> Self {
        Self {
            db,
            policy,
            endpoint_id: None,
            clock: Arc::new(system_now),
        }
    }

    /// Create an ingestor from an open portable meeting folder, deriving the
    /// policy and endpoint id from `meeting.json`.
    pub fn from_folder(folder: &MeetingFolder) -> Result<Self, AgendaIngestError> {
        let policy = folder.policy()?;
        let db = folder.open_db()?;
        let endpoint_id = folder.config().source.endpoint_id();
        Ok(Self::new(db, policy).with_endpoint_id(endpoint_id))
    }

    /// Override `ingest_run.endpoint_id`.
    pub fn with_endpoint_id(mut self, endpoint_id: impl Into<String>) -> Self {
        self.endpoint_id = Some(endpoint_id.into());
        self
    }

    /// Override the clock used for observation timestamps (tests).
    pub fn with_clock<F>(mut self, clock: F) -> Self
    where
        F: Fn() -> DateTime<Utc> + Send + Sync + 'static,
    {
        self.clock = Arc::new(clock);
        self
    }

    /// Policy used by this ingestor.
    pub fn policy(&self) -> &SessionPolicy {
        &self.policy
    }

    /// Database handle used by this ingestor.
    pub fn db(&self) -> &MirkoDb {
        &self.db
    }

    /// Ingest agenda HTML bytes (optionally recording a logical source path).
    pub fn ingest_html(
        &self,
        bytes: impl AsRef<[u8]>,
        path: Option<&str>,
        options: &IngestOptions,
    ) -> Result<AgendaIngestResult, AgendaIngestError> {
        let raw = bytes.as_ref();
        let parsed = parse_agenda_bytes_with_lineage(
            raw,
            &self.policy,
            options.encoding_override.as_deref(),
        )?;
        self.persist(parsed, raw, INGEST_KIND, SOURCE_HTML, path, options)
    }

    /// Ingest already-decoded agenda HTML text.
    pub fn ingest_html_str(
        &self,
        text: &str,
        path: Option<&str>,
        options: &IngestOptions,
    ) -> Result<AgendaIngestResult, AgendaIngestError> {
        let raw = text.as_bytes();
        let parsed = enrich_parsed_agenda(parse_agenda_html_str(text, &self.policy), &self.policy);
        self.persist(parsed, raw, INGEST_KIND, SOURCE_HTML, path, options)
    }

    /// Read and ingest an agenda HTML file.
    pub fn ingest_html_file(
        &self,
        file_path: impl AsRef<Path>,
        logical_path: Option<&str>,
        options: &IngestOptions,
    ) -> Result<AgendaIngestResult, AgendaIngestError> {
        let file_path = file_path.as_ref();
        let bytes = fs::read(file_path).map_err(|source| AgendaIngestError::ReadFile {
            path: file_path.to_path_buf(),
            source,
        })?;
        self.ingest_html(bytes, logical_path, options)
    }

    /// Ingest pre-meeting Excel allocation workbook bytes.
    pub fn ingest_excel(
        &self,
        bytes: impl AsRef<[u8]>,
        path: Option<&str>,
        options: &IngestOptions,
    ) -> Result<AgendaIngestResult, AgendaIngestError> {
        let raw = bytes.as_ref();
        let parsed = parse_allocation_excel_bytes_with_lineage(raw, &self.policy)?;
        self.persist(parsed, raw, EXCEL_KIND, SOURCE_EXCEL, path, options)
    }

    /// Read and ingest a pre-meeting Excel allocation workbook file.
    pub fn ingest_excel_file(
        &self,
        file_path: impl AsRef<Path>,
        logical_path: Option<&str>,
        options: &IngestOptions,
    ) -> Result<AgendaIngestResult, AgendaIngestError> {
        let file_path = file_path.as_ref();
        let bytes = fs::read(file_path).map_err(|source| AgendaIngestError::ReadFile {
            path: file_path.to_path_buf(),
            source,
        })?;
        self.ingest_excel(bytes, logical_path, options)
    }

    fn persist(
        &self,
        parsed: AgendaLineageResult,
        raw: &[u8],
        kind: &str,
        source: &str,
        path: Option<&str>,
        options: &IngestOptions,
    ) -> Result<AgendaIngestResult, AgendaIngestError> {
        let observed_at = format_utc_timestamp((self.clock)());
        let endpoint_id = options
            .endpoint_id
            .as_deref()
            .or(self.endpoint_id.as_deref());
        let mut connection = self.db.connect()?;
        persist_in_connection(
            &mut connection,
            &parsed,
            raw,
            kind,
            source,
            path,
            options,
            endpoint_id,
            &observed_at,
        )
    }
}

/// Ingest agenda HTML bytes into a [`MirkoDb`] using the current UTC clock.
pub fn ingest_html(
    db: &MirkoDb,
    policy: &SessionPolicy,
    bytes: impl AsRef<[u8]>,
    path: Option<&str>,
    options: &IngestOptions,
) -> Result<AgendaIngestResult, AgendaIngestError> {
    let raw = bytes.as_ref();
    let parsed =
        parse_agenda_bytes_with_lineage(raw, policy, options.encoding_override.as_deref())?;
    let mut connection = db.connect()?;
    persist_in_connection(
        &mut connection,
        &parsed,
        raw,
        INGEST_KIND,
        SOURCE_HTML,
        path,
        options,
        options.endpoint_id.as_deref(),
        &now_utc_timestamp(),
    )
}

/// Ingest pre-meeting Excel allocation bytes into a [`MirkoDb`].
pub fn ingest_excel(
    db: &MirkoDb,
    policy: &SessionPolicy,
    bytes: impl AsRef<[u8]>,
    path: Option<&str>,
    options: &IngestOptions,
) -> Result<AgendaIngestResult, AgendaIngestError> {
    let raw = bytes.as_ref();
    let parsed = parse_allocation_excel_bytes_with_lineage(raw, policy)?;
    let mut connection = db.connect()?;
    persist_in_connection(
        &mut connection,
        &parsed,
        raw,
        EXCEL_KIND,
        SOURCE_EXCEL,
        path,
        options,
        options.endpoint_id.as_deref(),
        &now_utc_timestamp(),
    )
}

/// Persist an already parsed agenda HTML byte snapshot over an existing
/// connection and explicit `observed_at` timestamp.
#[allow(clippy::too_many_arguments)]
pub fn ingest_html_in_connection(
    connection: &mut Connection,
    policy: &SessionPolicy,
    bytes: impl AsRef<[u8]>,
    path: Option<&str>,
    options: &IngestOptions,
    observed_at: &str,
) -> Result<AgendaIngestResult, AgendaIngestError> {
    let raw = bytes.as_ref();
    let parsed =
        parse_agenda_bytes_with_lineage(raw, policy, options.encoding_override.as_deref())?;
    persist_in_connection(
        connection,
        &parsed,
        raw,
        INGEST_KIND,
        SOURCE_HTML,
        path,
        options,
        options.endpoint_id.as_deref(),
        observed_at,
    )
}

/// Persist an already parsed Excel allocation snapshot over an existing
/// connection and explicit `observed_at` timestamp.
#[allow(clippy::too_many_arguments)]
pub fn ingest_excel_in_connection(
    connection: &mut Connection,
    policy: &SessionPolicy,
    bytes: impl AsRef<[u8]>,
    path: Option<&str>,
    options: &IngestOptions,
    observed_at: &str,
) -> Result<AgendaIngestResult, AgendaIngestError> {
    let raw = bytes.as_ref();
    let parsed = parse_allocation_excel_bytes_with_lineage(raw, policy)?;
    persist_in_connection(
        connection,
        &parsed,
        raw,
        EXCEL_KIND,
        SOURCE_EXCEL,
        path,
        options,
        options.endpoint_id.as_deref(),
        observed_at,
    )
}

/// Choose the newest agenda HTML path/name by filename timestamp then full
/// name, matching legacy `select_latest_agenda`.
pub fn select_latest_agenda<I, S>(names: I) -> Option<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    select_latest_agenda_with_pattern(names, DEFAULT_AGENDA_PATTERN)
}

/// Like [`select_latest_agenda`] with a custom legacy shell-style pattern
/// matched case-sensitively against the POSIX basename.
pub fn select_latest_agenda_with_pattern<I, S>(names: I, pattern: &str) -> Option<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut best: Option<(String, String)> = None;
    for name in names {
        let name = name.as_ref();
        let basename = posix_basename(name);
        if !fnmatchcase(basename, pattern) {
            continue;
        }
        let timestamp = timestamp_from_filename(basename).unwrap_or_default();
        let candidate = (timestamp, name.to_owned());
        let replace = match &best {
            None => true,
            Some(existing) => candidate > *existing,
        };
        if replace {
            best = Some(candidate);
        }
    }
    best.map(|(_, name)| name)
}

fn posix_basename(name: &str) -> &str {
    let trimmed = name.trim_end_matches('/');
    if trimmed.is_empty() {
        return "";
    }
    trimmed.rsplit('/').next().unwrap_or(trimmed)
}

fn fnmatchcase(name: &str, pattern: &str) -> bool {
    let name_chars: Vec<char> = name.chars().collect();
    let pattern_chars: Vec<char> = pattern.chars().collect();
    let mut memo: HashMap<(usize, usize), bool> = HashMap::new();
    fn matches(
        name: &[char],
        pattern: &[char],
        ni: usize,
        pi: usize,
        memo: &mut HashMap<(usize, usize), bool>,
    ) -> bool {
        if let Some(cached) = memo.get(&(ni, pi)) {
            return *cached;
        }
        let result = if pi >= pattern.len() {
            ni >= name.len()
        } else {
            match pattern[pi] {
                '*' => {
                    let mut next = pi + 1;
                    while next < pattern.len() && pattern[next] == '*' {
                        next += 1;
                    }
                    let mut index = ni;
                    loop {
                        if matches(name, pattern, index, next, memo) {
                            break true;
                        }
                        if index >= name.len() {
                            break false;
                        }
                        index += 1;
                    }
                }
                '?' => ni < name.len() && matches(name, pattern, ni + 1, pi + 1, memo),
                '[' => {
                    let mut closing = pi + 1;
                    let mut negate = false;
                    if closing < pattern.len()
                        && (pattern[closing] == '!' || pattern[closing] == '^')
                    {
                        negate = true;
                        closing += 1;
                    }
                    let content_start = closing;
                    if closing < pattern.len() && pattern[closing] == ']' {
                        closing += 1;
                    }
                    while closing < pattern.len() && pattern[closing] != ']' {
                        closing += 1;
                    }
                    if closing >= pattern.len() {
                        ni < name.len()
                            && name[ni] == '['
                            && matches(name, pattern, ni + 1, pi + 1, memo)
                    } else if ni >= name.len() {
                        false
                    } else {
                        let content = &pattern[content_start..closing];
                        let matched = class_matches(name[ni], content);
                        let class_ok = if negate { !matched } else { matched };
                        class_ok && matches(name, pattern, ni + 1, closing + 1, memo)
                    }
                }
                literal => {
                    ni < name.len()
                        && name[ni] == literal
                        && matches(name, pattern, ni + 1, pi + 1, memo)
                }
            }
        };
        memo.insert((ni, pi), result);
        result
    }
    matches(&name_chars, &pattern_chars, 0, 0, &mut memo)
}

fn class_matches(character: char, content: &[char]) -> bool {
    let mut index = 0;
    while index < content.len() {
        if index + 2 < content.len() && content[index + 1] == '-' {
            if content[index] <= character && character <= content[index + 2] {
                return true;
            }
            index += 3;
        } else {
            if content[index] == character {
                return true;
            }
            index += 1;
        }
    }
    false
}

fn bool_as_i64(value: bool) -> i64 {
    if value {
        1
    } else {
        0
    }
}

fn row_state_source(row: &AgendaRow, source: &str) -> String {
    let has_decision = row
        .raw
        .get("decision")
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false);
    if has_decision {
        source.to_owned()
    } else {
        "inferred".to_owned()
    }
}

#[derive(Serialize)]
struct RawMeta<'a> {
    raw: &'a BTreeMap<String, String>,
    zip_path: Option<&'a str>,
    ingest_run_id: i64,
    source_timestamp: Option<&'a str>,
}

#[derive(Serialize)]
struct LineageDetail<'a> {
    reason: &'a str,
    content_hash: &'a str,
    source_timestamp: Option<&'a str>,
}

#[derive(Serialize)]
struct DecisionDetail<'a> {
    state_source: &'a str,
    content_hash: &'a str,
    source_timestamp: Option<&'a str>,
}

fn raw_meta_json(
    row: &AgendaRow,
    run_id: i64,
    parsed: &AgendaLineageResult,
) -> Result<String, AgendaIngestError> {
    Ok(serde_json::to_string(&RawMeta {
        raw: &row.raw,
        zip_path: row.zip_path.as_deref(),
        ingest_run_id: run_id,
        source_timestamp: parsed.source_timestamp.as_deref(),
    })?)
}

#[allow(clippy::too_many_arguments)]
fn persist_in_connection(
    connection: &mut Connection,
    parsed: &AgendaLineageResult,
    raw: &[u8],
    kind: &str,
    source: &str,
    path: Option<&str>,
    options: &IngestOptions,
    endpoint_id: Option<&str>,
    observed_at: &str,
) -> Result<AgendaIngestResult, AgendaIngestError> {
    let hash = content_hash(raw);
    let transaction = connection.transaction()?;

    let previous = transaction
        .query_row(
            "SELECT id, content_hash, row_count FROM ingest_run \
             WHERE kind = ?1 AND status IN ('success', 'unchanged') \
             ORDER BY id DESC LIMIT 1",
            params![kind],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                ))
            },
        )
        .optional()?;

    if !options.force {
        if let Some((previous_id, Some(previous_hash), previous_row_count)) = previous {
            if previous_hash == hash {
                return Ok(AgendaIngestResult {
                    status: IngestStatus::Unchanged,
                    ingest_run_id: previous_id,
                    content_hash: hash.clone(),
                    row_count: usize::try_from(previous_row_count.unwrap_or(0)).unwrap_or(0),
                    edge_count: parsed.edges.len(),
                    issue_count: parsed.issues.len(),
                    source_timestamp: parsed.source_timestamp.clone(),
                    issues: parsed.issues.clone(),
                });
            }
        }
    }

    transaction.execute(
        "INSERT INTO ingest_run( \
             kind, endpoint_id, path, fetched_at, content_hash, row_count, status \
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'success')",
        params![
            kind,
            endpoint_id,
            path,
            observed_at,
            hash.clone(),
            i64::try_from(parsed.rows.len()).unwrap_or(i64::MAX),
        ],
    )?;
    let run_id = transaction.last_insert_rowid();

    upsert_documents(&transaction, parsed, run_id, observed_at, source)?;

    let source_ref = options
        .source_ref
        .as_deref()
        .filter(|value| !value.is_empty())
        .or(path.filter(|value| !value.is_empty()))
        .unwrap_or(hash.as_str());

    sync_lineage(&transaction, parsed, &hash, source_ref, observed_at, source)?;
    sync_decisions(&transaction, parsed, &hash, source_ref, observed_at, source)?;

    if source == SOURCE_HTML {
        reconcile_conflicts(&transaction, parsed, observed_at)?;
    } else {
        retire_excel_covered_by_html(&transaction)?;
    }

    transaction.commit()?;

    Ok(AgendaIngestResult {
        status: IngestStatus::Ingested,
        ingest_run_id: run_id,
        content_hash: hash.clone(),
        row_count: parsed.rows.len(),
        edge_count: parsed.edges.len(),
        issue_count: parsed.issues.len(),
        source_timestamp: parsed.source_timestamp.clone(),
        issues: parsed.issues.clone(),
    })
}

const HTML_UPSERT_SQL: &str = "\
INSERT INTO tdoc( \
    tdoc_number, agenda_item, topic, title, source, type, \
    for_action, avail, treated, treated_note, decision, \
    state_source, first_seen_at, last_seen_at, is_tracked, \
    is_provisional, raw_meta \
) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13, 0, 0, ?14) \
ON CONFLICT(tdoc_number) DO UPDATE SET \
    agenda_item = COALESCE(NULLIF(excluded.agenda_item, ''), tdoc.agenda_item), \
    topic = COALESCE(NULLIF(excluded.topic, ''), tdoc.topic), \
    title = COALESCE(NULLIF(excluded.title, ''), tdoc.title), \
    source = COALESCE(NULLIF(excluded.source, ''), tdoc.source), \
    type = COALESCE(NULLIF(excluded.type, ''), tdoc.type), \
    for_action = COALESCE(NULLIF(excluded.for_action, ''), tdoc.for_action), \
    avail = COALESCE(excluded.avail, tdoc.avail), \
    treated = COALESCE(excluded.treated, tdoc.treated), \
    treated_note = COALESCE(NULLIF(excluded.treated_note, ''), tdoc.treated_note), \
    decision = excluded.decision, \
    state_source = excluded.state_source, \
    last_seen_at = excluded.last_seen_at, \
    is_provisional = 0, \
    raw_meta = excluded.raw_meta";

const EXCEL_UPSERT_SQL: &str = "\
INSERT INTO tdoc( \
    tdoc_number, agenda_item, topic, title, source, type, \
    for_action, avail, treated, treated_note, decision, \
    state_source, first_seen_at, last_seen_at, is_tracked, \
    is_provisional, raw_meta \
) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13, 0, 0, ?14) \
ON CONFLICT(tdoc_number) DO UPDATE SET \
    agenda_item = COALESCE(NULLIF(tdoc.agenda_item, ''), excluded.agenda_item), \
    topic = COALESCE(NULLIF(tdoc.topic, ''), excluded.topic), \
    title = COALESCE(NULLIF(tdoc.title, ''), excluded.title), \
    source = COALESCE(NULLIF(tdoc.source, ''), excluded.source), \
    type = COALESCE(NULLIF(tdoc.type, ''), excluded.type), \
    for_action = COALESCE(NULLIF(tdoc.for_action, ''), excluded.for_action), \
    avail = COALESCE(tdoc.avail, excluded.avail), \
    treated = COALESCE(tdoc.treated, excluded.treated), \
    treated_note = COALESCE(NULLIF(tdoc.treated_note, ''), excluded.treated_note), \
    decision = CASE WHEN tdoc.state_source IN ('html', 'user') \
                    THEN tdoc.decision ELSE excluded.decision END, \
    state_source = CASE WHEN tdoc.state_source IN ('html', 'user') \
                        THEN tdoc.state_source ELSE excluded.state_source END, \
    last_seen_at = excluded.last_seen_at, \
    is_provisional = 0, \
    raw_meta = CASE WHEN tdoc.state_source IN ('html', 'user') \
                    THEN tdoc.raw_meta ELSE excluded.raw_meta END";

fn upsert_documents(
    connection: &Connection,
    parsed: &AgendaLineageResult,
    run_id: i64,
    observed_at: &str,
    source: &str,
) -> Result<(), AgendaIngestError> {
    let sql = if source == SOURCE_EXCEL {
        EXCEL_UPSERT_SQL
    } else {
        HTML_UPSERT_SQL
    };
    for row in &parsed.rows {
        let state_source = row_state_source(row, source);
        let raw_meta = raw_meta_json(row, run_id, parsed)?;
        connection.execute(
            sql,
            params![
                row.tdoc,
                row.agenda_item.as_deref(),
                row.topic.as_deref(),
                row.title,
                row.source,
                row.r#type.as_deref(),
                row.for_action.as_deref(),
                row.avail.map(bool_as_i64),
                row.treated.map(bool_as_i64),
                row.treated_note.as_deref(),
                row.decision.as_deref(),
                state_source,
                observed_at,
                raw_meta,
            ],
        )?;
    }
    Ok(())
}

type AssertionKey = (String, String, String, String, String);

fn assertion_key(
    subject_ref: &str,
    predicate: &str,
    object_kind: Option<&str>,
    object_ref: Option<&str>,
    value: Option<&str>,
) -> AssertionKey {
    (
        subject_ref.to_owned(),
        predicate.to_owned(),
        object_kind.unwrap_or("").to_owned(),
        object_ref.unwrap_or("").to_owned(),
        value.unwrap_or("").to_owned(),
    )
}

struct DesiredAssertion {
    subject_ref: String,
    predicate: String,
    object_kind: Option<String>,
    object_ref: Option<String>,
    value: Option<String>,
    confidence: f64,
    verified: bool,
    detail: String,
}

#[derive(Default)]
struct DesiredAssertions {
    order: Vec<AssertionKey>,
    by_key: HashMap<AssertionKey, DesiredAssertion>,
}

impl DesiredAssertions {
    fn insert(&mut self, key: AssertionKey, assertion: DesiredAssertion) {
        if !self.by_key.contains_key(&key) {
            self.order.push(key.clone());
        }
        self.by_key.insert(key, assertion);
    }

    fn contains_key(&self, key: &AssertionKey) -> bool {
        self.by_key.contains_key(key)
    }

    fn get(&self, key: &AssertionKey) -> Option<&DesiredAssertion> {
        self.by_key.get(key)
    }

    fn subjects(&self) -> Vec<String> {
        let mut subjects: Vec<String> = self.order.iter().map(|key| key.0.clone()).collect();
        subjects.sort();
        subjects.dedup();
        subjects
    }
}

fn sync_lineage(
    connection: &Connection,
    parsed: &AgendaLineageResult,
    content_hash: &str,
    source_ref: &str,
    observed_at: &str,
    source: &str,
) -> Result<(), AgendaIngestError> {
    let verified_source = source == SOURCE_HTML;
    let mut desired = DesiredAssertions::default();
    for edge in &parsed.edges {
        add_lineage_assertion(
            &mut desired,
            edge,
            parsed.source_timestamp.as_deref(),
            content_hash,
            verified_source,
        )?;
    }
    sync_assertions(
        connection,
        &desired,
        &LINEAGE_PREDICATES,
        source,
        source_ref,
        observed_at,
    )
}

fn add_lineage_assertion(
    desired: &mut DesiredAssertions,
    edge: &LineageEdge,
    source_timestamp: Option<&str>,
    content_hash: &str,
    verified_source: bool,
) -> Result<(), AgendaIngestError> {
    let key = assertion_key(
        &edge.source,
        &edge.kind,
        Some("tdoc"),
        Some(&edge.target),
        None,
    );
    let detail = serde_json::to_string(&LineageDetail {
        reason: &edge.reason,
        content_hash,
        source_timestamp,
    })?;
    let confidence = if verified_source {
        edge.confidence
    } else {
        edge.confidence.min(0.5)
    };
    desired.insert(
        key,
        DesiredAssertion {
            subject_ref: edge.source.clone(),
            predicate: edge.kind.clone(),
            object_kind: Some("tdoc".to_owned()),
            object_ref: Some(edge.target.clone()),
            value: None,
            confidence,
            verified: edge.verified && verified_source,
            detail,
        },
    );
    Ok(())
}

fn sync_decisions(
    connection: &Connection,
    parsed: &AgendaLineageResult,
    content_hash: &str,
    source_ref: &str,
    observed_at: &str,
    source: &str,
) -> Result<(), AgendaIngestError> {
    let mut desired = DesiredAssertions::default();
    for row in &parsed.rows {
        let state_source = row_state_source(row, source);
        let verified = source == SOURCE_HTML && state_source == SOURCE_HTML;
        let decision = row
            .decision
            .as_deref()
            .filter(|value| !value.is_empty())
            .unwrap_or("open")
            .to_owned();
        let key = assertion_key(&row.tdoc, "decision", None, None, Some(&decision));
        let detail = serde_json::to_string(&DecisionDetail {
            state_source: &state_source,
            content_hash,
            source_timestamp: parsed.source_timestamp.as_deref(),
        })?;
        desired.insert(
            key,
            DesiredAssertion {
                subject_ref: row.tdoc.clone(),
                predicate: "decision".to_owned(),
                object_kind: None,
                object_ref: None,
                value: Some(decision),
                confidence: if verified { 1.0 } else { 0.5 },
                verified,
                detail,
            },
        );
    }
    sync_assertions(
        connection,
        &desired,
        &["decision"],
        source,
        source_ref,
        observed_at,
    )
}

fn sync_assertions(
    connection: &Connection,
    desired: &DesiredAssertions,
    predicates: &[&str],
    source: &str,
    source_ref: &str,
    observed_at: &str,
) -> Result<(), AgendaIngestError> {
    let placeholders = vec!["?"; predicates.len()].join(", ");
    let sql = format!(
        "SELECT id, subject_ref, predicate, object_kind, object_ref, value \
         FROM assertion WHERE source = ? AND subject_kind = 'tdoc' \
         AND active = 1 AND muted = 0 AND predicate IN ({placeholders}) \
         ORDER BY id"
    );
    let mut query_values: Vec<&str> = Vec::with_capacity(1 + predicates.len());
    query_values.push(source);
    query_values.extend(predicates.iter().copied());

    let mut existing_order: Vec<AssertionKey> = Vec::new();
    let mut existing_ids: HashMap<AssertionKey, i64> = HashMap::new();
    {
        let mut statement = connection.prepare(&sql)?;
        let mapped = statement.query_map(params_from_iter(query_values), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        })?;
        for row in mapped {
            let (id, subject_ref, predicate, object_kind, object_ref, value) = row?;
            let key = assertion_key(
                &subject_ref,
                &predicate,
                object_kind.as_deref(),
                object_ref.as_deref(),
                value.as_deref(),
            );
            if !existing_ids.contains_key(&key) {
                existing_order.push(key.clone());
            }
            existing_ids.insert(key, id);
        }
    }

    let mut inserted: Vec<(AssertionKey, i64)> = Vec::new();
    for key in &desired.order {
        if existing_ids.contains_key(key) {
            continue;
        }
        let Some(spec) = desired.get(key) else {
            continue;
        };
        connection.execute(
            "INSERT INTO assertion( \
                 subject_kind, subject_ref, predicate, object_kind, object_ref, \
                 value, source, source_ref, confidence, verified, active, muted, \
                 observed_at, detail \
             ) VALUES ('tdoc', ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1, 0, ?10, ?11)",
            params![
                spec.subject_ref,
                spec.predicate,
                spec.object_kind.as_deref(),
                spec.object_ref.as_deref(),
                spec.value.as_deref(),
                source,
                source_ref,
                spec.confidence,
                bool_as_i64(spec.verified),
                observed_at,
                spec.detail,
            ],
        )?;
        inserted.push((key.clone(), connection.last_insert_rowid()));
    }

    for key in &existing_order {
        if desired.contains_key(key) {
            continue;
        }
        let Some(assertion_id) = existing_ids.get(key).copied() else {
            continue;
        };
        let replacements: Vec<i64> = inserted
            .iter()
            .filter(|(new_key, _)| new_key.0 == key.0 && new_key.1 == key.1)
            .map(|(_, new_id)| *new_id)
            .collect();
        let superseded_by = if replacements.len() == 1 {
            Some(replacements[0])
        } else {
            None
        };
        connection.execute(
            "UPDATE assertion SET active = 0, muted = 1, superseded_by = ? WHERE id = ?",
            params![superseded_by, assertion_id],
        )?;
    }

    if source == SOURCE_HTML {
        retire_excel_assertions(connection, desired, predicates)?;
    }
    Ok(())
}

fn retire_excel_assertions(
    connection: &Connection,
    desired: &DesiredAssertions,
    predicates: &[&str],
) -> Result<(), AgendaIngestError> {
    let subjects = desired.subjects();
    if subjects.is_empty() {
        return Ok(());
    }
    let subject_placeholders = vec!["?"; subjects.len()].join(", ");
    let predicate_placeholders = vec!["?"; predicates.len()].join(", ");
    let sql = format!(
        "UPDATE assertion SET active = 0, muted = 1 \
         WHERE source = 'excel' AND subject_kind = 'tdoc' \
         AND active = 1 AND muted = 0 \
         AND subject_ref IN ({subject_placeholders}) \
         AND predicate IN ({predicate_placeholders})"
    );
    let mut values: Vec<&str> = Vec::with_capacity(subjects.len() + predicates.len());
    values.extend(subjects.iter().map(String::as_str));
    values.extend(predicates.iter().copied());
    connection.execute(&sql, params_from_iter(values))?;
    Ok(())
}

fn retire_excel_covered_by_html(connection: &Connection) -> Result<(), AgendaIngestError> {
    connection.execute(
        "UPDATE assertion SET active = 0, muted = 1 \
         WHERE source = 'excel' AND active = 1 AND muted = 0 \
         AND EXISTS ( \
             SELECT 1 FROM assertion AS html \
             WHERE html.source = 'html' AND html.active = 1 AND html.muted = 0 \
             AND html.subject_ref = assertion.subject_ref \
             AND html.predicate = assertion.predicate \
         )",
        [],
    )?;
    Ok(())
}

fn reconcile_conflicts(
    connection: &Connection,
    parsed: &AgendaLineageResult,
    observed_at: &str,
) -> Result<(), AgendaIngestError> {
    let mut html_by_subject: BTreeMap<String, (i64, Option<String>)> = BTreeMap::new();
    {
        let mut statement = connection.prepare(
            "SELECT id, subject_ref, value FROM assertion \
             WHERE source = 'html' AND predicate = 'decision' \
             AND active = 1 AND muted = 0 ORDER BY id",
        )?;
        let mapped = statement.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?;
        for row in mapped {
            let (id, subject, value) = row?;
            html_by_subject.insert(subject, (id, value));
        }
    }

    let mut user_rows: Vec<(i64, String, Option<String>)> = Vec::new();
    {
        let mut statement = connection.prepare(
            "SELECT id, subject_ref, value FROM assertion \
             WHERE source = 'user' AND predicate = 'decision' \
             AND active = 1 AND muted = 0 ORDER BY id",
        )?;
        let mapped = statement.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?;
        for row in mapped {
            user_rows.push(row?);
        }
    }

    for (user_id, subject, user_value) in user_rows {
        let Some((html_id, html_value)) = html_by_subject.get(&subject) else {
            continue;
        };
        if html_value.as_deref() == user_value.as_deref() {
            connection.execute(
                "UPDATE assertion SET verified = 1 WHERE id = ?",
                params![user_id],
            )?;
            close_conflict(connection, "decision", &subject, "html_agrees", observed_at)?;
        } else {
            open_conflict(
                connection,
                "decision",
                &subject,
                &[user_id, *html_id],
                observed_at,
            )?;
        }
    }

    for issue in &parsed.issues {
        let Some(tdoc) = issue.tdoc.as_deref() else {
            continue;
        };
        let predicate = match issue.kind.as_str() {
            "missing_replaced_by" | "revision_conflict" => "lineage",
            other => other,
        };
        open_conflict(connection, predicate, tdoc, &[], observed_at)?;
    }
    Ok(())
}
