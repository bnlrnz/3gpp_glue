//! Mirko filename ingest: attach draft/inbox artifacts to TDocs using filename
//! hints, create provisional TDocs and record ghost lineage assertions (S6-16).
//!
//! This is the Rust port of legacy `mirko/ingest/filename_ingest.py`. Parsing
//! is delegated to S6-15 ([`crate::ingest::filename::parse_filename`]); this
//! module owns the SQLite projection and reporting.
//!
//! # Behavior
//!
//! * Artifact selection matches legacy exactly: every `artifact` row whose
//!   `kind` is `working_draft` or `inbox_document`, ordered by `id`. Legacy
//!   does **not** filter on `status`, so `present`, `remote` (lazy drafts),
//!   `failed` and `missing` artifacts are all parsed and attached. Other
//!   artifact kinds (agenda, excel, mail, ...) are ignored.
//! * For each artifact the basename (`filename`, falling back to the POSIX
//!   basename of `logical_path` when empty) is parsed with the session policy's
//!   filename-hint context. Parse metadata is merged into `artifact.raw_meta`
//!   under the `"filename_parse"` key, preserving existing keys. Malformed
//!   `raw_meta` JSON is preserved under `"unparsed_raw_meta"`, matching legacy.
//!   Legacy filename ingest does **not** write an `ingest_run` row or
//!   `tdoc.raw_meta`; neither does this port.
//! * An artifact with a primary TDoc is attached by setting
//!   `artifact.tdoc_number` (overwriting a previous attachment if the filename
//!   changed). If that TDoc row does not exist, a minimal provisional row is
//!   inserted (`state_source = 'filename'`, `is_tracked = 0`,
//!   `is_provisional = 1`, `raw_meta = {"discovered_by":"filename"}`, both
//!   timestamps set to the observation timestamp). Existing TDoc rows are
//!   never modified or re-flagged, preserving authoritative/HTML/user/tracked
//!   state and metadata.
//! * Every parsed source hint on a filed artifact produces an append-only,
//!   inactive (`active = 0`, `verified = 0`, `muted = 0`) `based_on` assertion
//!   with `source = 'filename'`, subject the hint TDoc, object the primary
//!   TDoc, `source_ref` the artifact `logical_path`, confidence capped at
//!   `0.7`, and detail JSON `{"hint_kind", "working_rev", "tier"}`. A hint is
//!   not duplicated when an assertion with the same subject/target/source/
//!   source_ref already exists, so repeated ingest is idempotent and
//!   append-only observations survive filename changes. Hints on unfiled
//!   artifacts (no primary TDoc) are not asserted, matching legacy.
//! * Artifacts without a primary TDoc are reported in `unfiled`; parse issues
//!   are reported as `"<logical_path>: <issue>"`.
//! * All database work for one ingest runs in a single transaction. Any
//!   error rolls the transaction back, leaving artifacts, TDocs and assertions
//!   untouched. No blobs or artifact rows are created, and no network access is
//!   performed.
//!
//! # Discovery state
//!
//! [`discover_new_numbers`] mirrors legacy: it has no cursor or marker and
//! returns **all** currently provisional TDocs (`is_provisional = 1`), grouped
//! with their attached artifact count and sorted artifact basenames, ordered
//! by `first_seen_at` then `tdoc_number`. Provisional TDocs are removed from
//! this view when agenda/mail ingestion promotes or prunes them. Callers that
//! need incremental notifications compare against previously seen numbers.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use thiserror::Error;

use crate::config::ConfigError;
use crate::db::{MirkoDb, MirkoDbError};
use crate::folder::{MeetingFolder, MeetingFolderError};
use crate::ingest::agenda::format_utc_timestamp;
use crate::ingest::filename::{parse_filename, FilenameInfo};
use crate::policy::SessionPolicy;

/// Artifact kinds processed by filename ingest (legacy `ARTIFACT_KINDS`).
pub const ARTIFACT_KINDS: [&str; 2] = ["working_draft", "inbox_document"];

/// Assertion `source` value for filename-derived ghost hints.
pub const SOURCE_FILENAME: &str = "filename";

/// Maximum confidence recorded on filename ghost assertions.
pub const MAX_HINT_CONFIDENCE: f64 = 0.7;

/// One provisional TDoc with its attached artifacts, as reported by
/// [`discover_new_numbers`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewNumber {
    /// Provisional TDoc number.
    pub tdoc_number: String,
    /// `tdoc.first_seen_at` timestamp.
    pub first_seen_at: String,
    /// Number of artifacts currently attached to this TDoc.
    pub artifact_count: usize,
    /// Sorted artifact basenames (duplicates retained), matching legacy
    /// `NewNumber.filenames`.
    pub filenames: Vec<String>,
}

/// Outcome of one filename ingest run, mirroring legacy
/// `FilenameIngestResult`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilenameIngestResult {
    /// Artifact rows examined (`working_draft`/`inbox_document`).
    pub processed: usize,
    /// Artifacts with a primary TDoc attached on this run.
    pub attached: usize,
    /// Provisional TDoc numbers newly inserted on this run, deduplicated in
    /// first-seen order.
    pub provisional: Vec<String>,
    /// Ghost assertions inserted on this run.
    pub hints: usize,
    /// Logical paths of artifacts with no primary TDoc.
    pub unfiled: Vec<String>,
    /// All currently provisional TDocs with attached artifacts after the run.
    pub new_numbers: Vec<NewNumber>,
    /// Parse issues formatted as `"<logical_path>: <issue>"`.
    #[serde(default)]
    pub issues: Vec<String>,
}

/// Typed errors from filename ingest and discovery.
#[derive(Debug, Error)]
pub enum FilenameIngestError {
    #[error(transparent)]
    Config(#[from] ConfigError),

    #[error(transparent)]
    Folder(#[from] MeetingFolderError),

    #[error(transparent)]
    Db(#[from] MirkoDbError),

    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),

    #[error(transparent)]
    Json(#[from] serde_json::Error),

    #[error("artifact {artifact_id} raw_meta is not a JSON object")]
    InvalidRawMeta { artifact_id: i64 },
}

type FilenameClock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

fn system_now() -> DateTime<Utc> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = i64::try_from(duration.as_secs()).unwrap_or(i64::MAX);
    DateTime::<Utc>::from_timestamp(seconds, duration.subsec_nanos()).unwrap_or_else(|| {
        DateTime::<Utc>::from_timestamp(0, 0).expect("Unix epoch is a valid UTC timestamp")
    })
}

/// Filename ingest facade over a [`MirkoDb`] and [`SessionPolicy`].
#[derive(Clone)]
pub struct FilenameIngestor {
    db: MirkoDb,
    policy: SessionPolicy,
    endpoint_id: Option<String>,
    clock: FilenameClock,
}

impl FilenameIngestor {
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
    /// policy and source endpoint id from `meeting.json`.
    pub fn from_folder(folder: &MeetingFolder) -> Result<Self, FilenameIngestError> {
        let policy = folder.policy()?;
        let db = folder.open_db()?;
        let endpoint_id = folder.config().source.endpoint_id();
        Ok(Self::new(db, policy).with_endpoint_id(endpoint_id))
    }

    /// Record a source endpoint id for callers composing sync/ingest. Legacy
    /// filename ingest does not filter artifacts by endpoint or write an
    /// `ingest_run` row; this value is retained for integration and inspection.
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

    /// Optional source endpoint id (see [`Self::with_endpoint_id`]).
    pub fn endpoint_id(&self) -> Option<&str> {
        self.endpoint_id.as_deref()
    }

    /// Ingest all `working_draft` and `inbox_document` artifacts.
    pub fn ingest(&self) -> Result<FilenameIngestResult, FilenameIngestError> {
        self.ingest_selected(None)
    }

    /// Alias for [`Self::ingest`] emphasizing artifact scanning.
    pub fn ingest_artifacts(&self) -> Result<FilenameIngestResult, FilenameIngestError> {
        self.ingest()
    }

    /// Ingest one artifact by id. If the id does not exist or its kind is not
    /// one of [`ARTIFACT_KINDS`], the result reports `processed = 0` and the
    /// database is unchanged.
    pub fn ingest_artifact(
        &self,
        artifact_id: i64,
    ) -> Result<FilenameIngestResult, FilenameIngestError> {
        self.ingest_selected(Some(artifact_id))
    }

    /// Discover all currently provisional TDocs using a fresh connection.
    pub fn discover_new_numbers(&self) -> Result<Vec<NewNumber>, FilenameIngestError> {
        discover_new_numbers_in_db(&self.db)
    }

    fn ingest_selected(
        &self,
        artifact_id: Option<i64>,
    ) -> Result<FilenameIngestResult, FilenameIngestError> {
        let observed_at = format_utc_timestamp((self.clock)());
        let mut connection = self.db.connect()?;
        let transaction = connection.transaction()?;
        let result = ingest_in_transaction(&transaction, &self.policy, &observed_at, artifact_id)?;
        transaction.commit()?;
        Ok(result)
    }
}

/// Discover all currently provisional TDocs with their attached artifacts.
///
/// This is the legacy `discover_new_numbers(connection)` query: there is no
/// persisted cursor; the result is ordered by `first_seen_at` then
/// `tdoc_number`, and `filenames` contains sorted artifact basenames
/// (duplicates retained) from all artifacts attached to each provisional TDoc.
pub fn discover_new_numbers(
    connection: &Connection,
) -> Result<Vec<NewNumber>, FilenameIngestError> {
    let mut statement = connection.prepare(
        "SELECT t.tdoc_number, t.first_seen_at, COUNT(a.id) AS artifact_count, \
                GROUP_CONCAT(a.logical_path, '\n') AS paths \
         FROM tdoc t JOIN artifact a ON a.tdoc_number = t.tdoc_number \
         WHERE t.is_provisional = 1 \
         GROUP BY t.tdoc_number, t.first_seen_at \
         ORDER BY t.first_seen_at, t.tdoc_number",
    )?;
    let mapped = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, Option<String>>(3)?,
        ))
    })?;
    let mut numbers = Vec::new();
    for row in mapped {
        let (tdoc_number, first_seen_at, artifact_count, paths) = row?;
        let mut filenames: Vec<String> = paths
            .unwrap_or_default()
            .split('\n')
            .filter(|path| !path.is_empty())
            .map(posix_basename)
            .collect();
        filenames.sort();
        numbers.push(NewNumber {
            tdoc_number,
            first_seen_at,
            artifact_count: usize::try_from(artifact_count).unwrap_or(0),
            filenames,
        });
    }
    Ok(numbers)
}

/// Discover provisional TDocs using a short-lived connection to `db`.
pub fn discover_new_numbers_in_db(db: &MirkoDb) -> Result<Vec<NewNumber>, FilenameIngestError> {
    let connection = db.connect()?;
    discover_new_numbers(&connection)
}

struct ArtifactRow {
    id: i64,
    logical_path: String,
    filename: String,
    raw_meta: Option<String>,
}

fn load_artifacts(
    connection: &Connection,
    artifact_id: Option<i64>,
) -> Result<Vec<ArtifactRow>, FilenameIngestError> {
    let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<ArtifactRow> {
        Ok(ArtifactRow {
            id: row.get(0)?,
            logical_path: row.get(1)?,
            filename: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
            raw_meta: row.get(3)?,
        })
    };
    let mut rows = Vec::new();
    if let Some(id) = artifact_id {
        let mut statement = connection.prepare(
            "SELECT id, logical_path, filename, raw_meta FROM artifact \
             WHERE kind IN (?1, ?2) AND id = ?3 ORDER BY id",
        )?;
        let mapped =
            statement.query_map(params![ARTIFACT_KINDS[0], ARTIFACT_KINDS[1], id], map_row)?;
        for row in mapped {
            rows.push(row?);
        }
    } else {
        let mut statement = connection.prepare(
            "SELECT id, logical_path, filename, raw_meta FROM artifact \
             WHERE kind IN (?1, ?2) ORDER BY id",
        )?;
        let mapped = statement.query_map(params![ARTIFACT_KINDS[0], ARTIFACT_KINDS[1]], map_row)?;
        for row in mapped {
            rows.push(row?);
        }
    }
    Ok(rows)
}

fn ingest_in_transaction(
    connection: &Connection,
    policy: &SessionPolicy,
    observed_at: &str,
    artifact_id: Option<i64>,
) -> Result<FilenameIngestResult, FilenameIngestError> {
    let rows = load_artifacts(connection, artifact_id)?;
    let mut provisional: Vec<String> = Vec::new();
    let mut unfiled: Vec<String> = Vec::new();
    let mut issues: Vec<String> = Vec::new();
    let mut attached = 0usize;
    let mut hints = 0usize;

    for row in &rows {
        let name = if row.filename.is_empty() {
            posix_basename(&row.logical_path)
        } else {
            row.filename.clone()
        };
        let info = parse_filename(&name, policy);
        for issue in &info.issues {
            issues.push(format!("{}: {issue}", row.logical_path));
        }
        record_parse(connection, row.id, row.raw_meta.as_deref(), &info)?;

        let Some(primary_tdoc) = info.primary_tdoc.as_deref() else {
            unfiled.push(row.logical_path.clone());
            continue;
        };

        if ensure_tdoc(connection, primary_tdoc, SOURCE_FILENAME, observed_at)?
            && !provisional.iter().any(|item| item == primary_tdoc)
        {
            provisional.push(primary_tdoc.to_owned());
        }
        connection.execute(
            "UPDATE artifact SET tdoc_number = ?1 WHERE id = ?2",
            params![primary_tdoc, row.id],
        )?;
        attached += 1;

        for source in &info.source_hints {
            if insert_hint(
                connection,
                source,
                primary_tdoc,
                &info,
                &row.logical_path,
                observed_at,
            )? {
                hints += 1;
            }
        }
    }

    let new_numbers = discover_new_numbers(connection)?;

    Ok(FilenameIngestResult {
        processed: rows.len(),
        attached,
        provisional,
        hints,
        unfiled,
        new_numbers,
        issues,
    })
}

fn posix_basename(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    trimmed.rsplit('/').next().unwrap_or(trimmed).to_owned()
}

/// Merge the parsed filename metadata into `artifact.raw_meta`, preserving
/// existing keys. Malformed JSON is retained under `"unparsed_raw_meta"`;
/// non-object JSON fails the transaction with [`FilenameIngestError::InvalidRawMeta`].
fn record_parse(
    connection: &Connection,
    artifact_id: i64,
    raw_meta: Option<&str>,
    info: &FilenameInfo,
) -> Result<(), FilenameIngestError> {
    let mut metadata: Map<String, Value> = match raw_meta {
        Some(text) if !text.is_empty() => match serde_json::from_str::<Value>(text) {
            Ok(Value::Object(map)) => map,
            Ok(_) => {
                return Err(FilenameIngestError::InvalidRawMeta { artifact_id });
            }
            Err(_) => {
                let mut map = Map::new();
                map.insert(
                    "unparsed_raw_meta".to_owned(),
                    Value::String(text.to_owned()),
                );
                map
            }
        },
        _ => Map::new(),
    };
    metadata.insert("filename_parse".to_owned(), serde_json::to_value(info)?);
    let encoded = serde_json::to_string(&Value::Object(metadata))?;
    connection.execute(
        "UPDATE artifact SET raw_meta = ?1 WHERE id = ?2",
        params![encoded, artifact_id],
    )?;
    Ok(())
}

/// Insert a minimal provisional TDoc row when `tdoc_number` does not exist.
/// Existing rows are never modified; returns `true` when a new row was inserted.
fn ensure_tdoc(
    connection: &Connection,
    tdoc_number: &str,
    source: &str,
    observed_at: &str,
) -> Result<bool, FilenameIngestError> {
    let existing: Option<i64> = connection
        .query_row(
            "SELECT 1 FROM tdoc WHERE tdoc_number = ?1",
            [tdoc_number],
            |row| row.get(0),
        )
        .optional()?;
    if existing.is_some() {
        return Ok(false);
    }
    let raw_meta = serde_json::to_string(&DiscoveredBy {
        discovered_by: source,
    })?;
    connection.execute(
        "INSERT INTO tdoc(tdoc_number, state_source, first_seen_at, last_seen_at, \
         is_tracked, is_provisional, raw_meta) \
         VALUES (?1, ?2, ?3, ?3, 0, 1, ?4)",
        params![tdoc_number, source, observed_at, raw_meta],
    )?;
    Ok(true)
}

#[derive(Serialize)]
struct DiscoveredBy<'a> {
    discovered_by: &'a str,
}

#[derive(Serialize)]
struct HintDetail<'a> {
    hint_kind: Option<&'a str>,
    working_rev: Option<u32>,
    tier: u8,
}

/// Insert one inactive `based_on` ghost assertion for a filename source hint.
/// Returns `false` when the same subject/target/source/source_ref assertion
/// already exists (append-only idempotence).
fn insert_hint(
    connection: &Connection,
    source: &str,
    target: &str,
    info: &FilenameInfo,
    source_ref: &str,
    observed_at: &str,
) -> Result<bool, FilenameIngestError> {
    let existing: Option<i64> = connection
        .query_row(
            "SELECT 1 FROM assertion WHERE subject_kind = 'tdoc' \
             AND subject_ref = ?1 AND predicate = 'based_on' \
             AND object_kind = 'tdoc' AND object_ref = ?2 \
             AND source = ?3 AND source_ref = ?4",
            params![source, target, SOURCE_FILENAME, source_ref],
            |row| row.get(0),
        )
        .optional()?;
    if existing.is_some() {
        return Ok(false);
    }
    let confidence = info.confidence.min(MAX_HINT_CONFIDENCE);
    let detail = serde_json::to_string(&HintDetail {
        hint_kind: info.hint_kind.as_deref(),
        working_rev: info.working_rev,
        tier: info.tier,
    })?;
    connection.execute(
        "INSERT INTO assertion( \
             subject_kind, subject_ref, predicate, object_kind, object_ref, \
             value, source, source_ref, confidence, verified, active, muted, \
             observed_at, detail \
         ) VALUES ('tdoc', ?1, 'based_on', 'tdoc', ?2, NULL, ?3, ?4, ?5, 0, 0, 0, ?6, ?7)",
        params![
            source,
            target,
            SOURCE_FILENAME,
            source_ref,
            confidence,
            observed_at,
            detail,
        ],
    )?;
    Ok(true)
}
