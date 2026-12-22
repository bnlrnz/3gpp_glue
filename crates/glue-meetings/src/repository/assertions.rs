//! Mirko assertions, manual links, conflict resolution and discovery
//! promotion (S6-24).
//!
//! This module ports the assertion/conflict write paths of legacy
//! `mirko/repository.py` (`add_assertion`, `_reconcile_manual_assertion`,
//! `set_assertion_state`, `list_assertions`, `list_conflicts`, `get_conflict`,
//! `resolve_conflict`) and wires the discovery `track`/`promote` actions into a
//! typed operation. Every mutation runs inside a nestable SQLite `SAVEPOINT`
//! and records `user_action` audit rows in the same transaction, so a failure
//! (including a trigger-injected failure) rolls back all state changes.
//!
//! # Manual assertions and conflicts
//!
//! * [`add_assertion`] validates the TDoc subject/target, predicate, self-link,
//!   confidence and decision value before inserting an append-only
//!   `source = 'user'` assertion (`active = 1`, `muted = 0`, `verified = 0`).
//!   Supported predicates are [`ALLOWED_PREDICATES`]: the three lineage
//!   predicates (`revision_of`, `merged_into`, `based_on`) and `decision`.
//!   Lineage assertions require an existing `tdoc` target; `decision`
//!   assertions require a non-empty `value` and no object.
//! * After insertion the user assertion is reconciled with active, unmuted
//!   `source = 'html'` assertions for the same `(subject_ref, predicate)`:
//!   a matching `(object_ref, value)` marks the user assertion verified; any
//!   mismatch opens (or merges into) the single open `conflict` row for
//!   `(predicate, subject_ref)` using the S6-13 [`open_conflict`] helper, with
//!   the user assertion id first followed by the disagreeing HTML ids. An
//!   identical user assertion is reused instead of appended, so repeating the
//!   request neither duplicates assertions nor conflicts.
//! * User assertions are appended once and never deleted. State changes go
//!   through [`set_assertion_state`], which can update `active`, `muted`,
//!   `verified` and `superseded_by` (or clear it). Superseding validates the
//!   target assertion id and defaults the obsolete branch to `active = false`,
//!   `muted = true`; explicitly activating a superseded assertion is rejected.
//! * [`list_assertions`] filters on subject/object/predicate/source and the
//!   boolean state columns and orders by `(observed_at, id)` exactly like
//!   legacy. [`list_conflicts`]/[`get_conflict`] hydrate conflicts with their
//!   assertions ordered by id; the default open-only query excludes resolved
//!   conflicts.
//!
//! # Conflict resolution
//!
//! [`resolve_conflict`] accepts [`ConflictResolutionKind::AcceptHtml`],
//! [`ConflictResolutionKind::KeepMine`] or [`ConflictResolutionKind::Repair`]:
//!
//! * `accept_html` mutes/deactivates user assertions and activates/verifies
//!   HTML assertions; `keep_mine` does the reverse.
//! * `repair` follows `keep_mine` unless the request supplies corrected
//!   `value`/`object_ref`/`object_kind`/`predicate` fields (or there is no
//!   user assertion). When corrected fields differ from the existing user
//!   assertion, a new verified, active user assertion is appended and the
//!   replaced user assertions are muted/superseded. A repair of a lineage
//!   issue conflict (`predicate = 'lineage'`, empty assertion ids) may name an
//!   explicit predicate (for example `revision_of`) and target TDoc; without
//!   overrides it still resolves like legacy.
//! * Losing assertions become `active = 0`, `muted = 1` and point
//!   `superseded_by` at the primary winning assertion id; winners become
//!   `active = 1`, `muted = 0`, `verified = 1`, `superseded_by = NULL`.
//! * For `decision` conflicts the TDoc projection is reconciled to the winning
//!   assertion: `decision` becomes the winning value and `state_source` becomes
//!   `'html'` (`accept_html`) or `'user'` (`keep_mine`/`repair`). Existing
//!   `raw_meta`, notes, artifacts and emails are left untouched.
//! * The conflict row is marked `resolved` with `resolution` set to the
//!   non-empty request note (legacy `resolution_note or resolution`) or the
//!   resolution spelling, and `resolved_at` set from the injected clock.
//!   Already-resolved/unknown conflicts and invalid resolutions return typed
//!   errors.
//!
//! Legacy `resolve_conflict` did not update the TDoc projection or record
//! `user_action`; those extensions keep the TDoc consistent with the active
//! branch and provide the audit trail required by the session API. Deactivating
//! the HTML branch does not prevent a later HTML re-ingest from re-adding the
//! authoritative assertion and re-opening a conflict, matching S6-13.
//!
//! # Discovery promotion
//!
//! [`promote_discovery`] maps a discovery item (or
//! [`PromoteDiscoveryRequest`]) to a typed mutation:
//!
//! * `provisional_tdoc` delegates to S6-23 [`set_tracked`], expanding the
//!   active lineage component and recording the legacy `track` action.
//! * `filename_hint` promotes a ghost `source = 'filename'` assertion into an
//!   active `source = 'user'` manual assertion with the same subject, predicate,
//!   target/confidence/detail. Missing TDocs are created as minimal provisional
//!   rows (`state_source = 'filename'`, `raw_meta = {"discovered_by":
//!   "filename"}`) so the link is representable; HTML reconciliation runs as
//!   for a manual assertion. The ghost row is retained but muted and
//!   superseded by the user assertion; its `active` flag is set to 1 so
//!   S6-22 discovery (`source = 'filename' AND active = 0`) no longer lists
//!   the promoted hint.
//! * `agenda_mail` has no legacy promotion action and returns a typed
//!   [`AssertionError::UnsupportedDiscoveryKind`].
//!
//! # Audit action names
//!
//! * `assertion_created` — `target_kind = subject_kind`, `target_ref =
//!   subject_ref`, `detail = predicate` (only when a new assertion is
//!   inserted).
//! * `assertion_updated` — `target_kind = "assertion"`, `target_ref =
//!   assertion id`, `detail = "field=value,..."` for changed fields.
//! * `conflict_resolved` — `target_kind = "conflict"`, `target_ref = conflict
//!   id`, `detail = stored resolution` (note or resolution spelling).
//! * `assertion_promoted` — `target_kind = "assertion"`, `target_ref = ghost
//!   assertion id`, `detail = predicate`.
//!
//! Timestamps use the legacy shapes: assertion `observed_at` and conflict
//! `created_at`/`resolved_at` use microsecond `%Y-%m-%dT%H:%M:%S.%6fZ`
//! (Python `datetime.strftime`); `user_action.created_at` uses the legacy
//! SQLite millisecond format shared with S6-23.

#![forbid(unsafe_code)]

use std::str::FromStr;

use chrono::{DateTime, Utc};
use rusqlite::types::Value as SqlValue;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use thiserror::Error;

use crate::ingest::agenda::{
    format_utc_timestamp, open_conflict, parse_assertion_ids, AgendaIngestError,
};
use crate::repository::collab::{DiscoveryItem, DiscoveryKind};
use crate::repository::mutations::{record_user_action, set_tracked, MutationError, TrackResult};

/// Assertion `source` written by manual user assertions.
pub const SOURCE_USER: &str = "user";
/// Assertion `source` for authoritative agenda HTML assertions.
pub const SOURCE_HTML: &str = "html";
/// Assertion `source` for filename-derived ghost hints.
pub const SOURCE_FILENAME: &str = "filename";
/// Predicates accepted by [`add_assertion`] and repair overrides.
pub const ALLOWED_PREDICATES: [&str; 4] = ["revision_of", "merged_into", "based_on", "decision"];
/// Lineage predicates projected into `edge_current`.
pub const LINEAGE_PREDICATES: [&str; 3] = ["revision_of", "merged_into", "based_on"];
/// Default confidence matching legacy `AssertionRequest`.
pub const DEFAULT_CONFIDENCE: f64 = 0.5;

/// Audit action recorded when a new manual assertion is inserted.
pub const ACTION_ASSERTION_CREATED: &str = "assertion_created";
/// Audit action recorded when an assertion's state fields change.
pub const ACTION_ASSERTION_UPDATED: &str = "assertion_updated";
/// Audit action recorded when a conflict is resolved.
pub const ACTION_CONFLICT_RESOLVED: &str = "conflict_resolved";
/// Audit action recorded when a filename ghost hint is promoted.
pub const ACTION_ASSERTION_PROMOTED: &str = "assertion_promoted";

const SAVEPOINT_NAME: &str = "glue_meetings_assertion_mutation";

const ASSERTION_COLUMNS: &str = "id, subject_kind, subject_ref, predicate, object_kind, \
     object_ref, value, source, source_ref, confidence, verified, active, muted, \
     superseded_by, observed_at, detail";

/// Typed errors from assertion, conflict and discovery-promotion mutations.
#[derive(Debug, Error)]
pub enum AssertionError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error(transparent)]
    Agenda(#[from] AgendaIngestError),

    #[error(transparent)]
    Mutation(#[from] MutationError),

    #[error("{kind} not found: {id}")]
    NotFound { kind: &'static str, id: String },

    #[error("unsupported subject kind: {subject_kind}")]
    InvalidSubjectKind { subject_kind: String },

    #[error("unsupported predicate: {predicate}")]
    InvalidPredicate { predicate: String },

    #[error("unsupported object kind for {predicate}: {object_kind:?}")]
    InvalidObjectKind {
        predicate: String,
        object_kind: Option<String>,
    },

    #[error("invalid confidence {confidence}: must be finite and between 0 and 1")]
    InvalidConfidence { confidence: f64 },

    #[error("{field} must not be empty")]
    EmptyField { field: &'static str },

    #[error("self-link is not allowed for {subject_ref}")]
    SelfLink { subject_ref: String },

    #[error("decision assertion requires a non-empty value")]
    MissingDecisionValue,

    #[error("decision assertion must not specify object_kind or object_ref")]
    DecisionObjectNotAllowed,

    #[error("conflict {id} is not open: {status}")]
    ConflictNotOpen { id: i64, status: String },

    #[error("unknown conflict resolution: {resolution}")]
    UnknownResolution { resolution: String },

    #[error("invalid repair request: {message}")]
    InvalidRepair { message: String },

    #[error("invalid assertion state transition: {message}")]
    InvalidTransition { message: String },

    #[error("unsupported discovery promotion for {kind}")]
    UnsupportedDiscoveryKind { kind: &'static str },

    #[error("invalid discovery promotion: {message}")]
    InvalidPromotion { message: String },
}

// ---------------------------------------------------------------------------
// Public models
// ---------------------------------------------------------------------------

/// One assertion row matching legacy `AssertionResponse`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Assertion {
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
    pub superseded_by: Option<i64>,
    pub observed_at: String,
    pub detail: Option<JsonValue>,
}

/// One conflict row hydrated with its assertion rows, matching legacy
/// `ConflictResponse`. Assertions are ordered by assertion id.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Conflict {
    pub id: i64,
    pub predicate: String,
    pub subject_ref: String,
    pub status: String,
    pub resolution: Option<String>,
    pub created_at: String,
    pub resolved_at: Option<String>,
    pub assertions: Vec<Assertion>,
}

/// Input for [`add_assertion`] matching legacy `AssertionRequest`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NewAssertion {
    pub subject_kind: String,
    pub subject_ref: String,
    pub predicate: String,
    pub object_kind: Option<String>,
    pub object_ref: Option<String>,
    pub value: Option<String>,
    pub confidence: f64,
    pub detail: Option<String>,
}

impl Default for NewAssertion {
    fn default() -> Self {
        Self {
            subject_kind: "tdoc".to_owned(),
            subject_ref: String::new(),
            predicate: String::new(),
            object_kind: None,
            object_ref: None,
            value: None,
            confidence: DEFAULT_CONFIDENCE,
            detail: None,
        }
    }
}

impl NewAssertion {
    /// Build a manual lineage link (`subject -> object`) with default
    /// confidence.
    pub fn manual_link(
        subject_ref: impl Into<String>,
        predicate: impl Into<String>,
        object_ref: impl Into<String>,
    ) -> Self {
        Self {
            subject_kind: "tdoc".to_owned(),
            subject_ref: subject_ref.into(),
            predicate: predicate.into(),
            object_kind: Some("tdoc".to_owned()),
            object_ref: Some(object_ref.into()),
            ..Self::default()
        }
    }

    /// Build a decision assertion (`value`) with default confidence.
    pub fn decision(subject_ref: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            subject_kind: "tdoc".to_owned(),
            subject_ref: subject_ref.into(),
            predicate: "decision".to_owned(),
            value: Some(value.into()),
            ..Self::default()
        }
    }
}

/// Outcome of [`add_assertion`]: the asserted row, the (new or existing)
/// conflict it participates in, and whether a new row was appended.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AddAssertionResult {
    pub assertion: Assertion,
    pub conflict: Option<Conflict>,
    pub created: bool,
}

/// Filters for [`list_assertions`]. All provided filters are ANDed; the result
/// is ordered by `(observed_at, id)`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AssertionListQuery {
    pub subject_kind: Option<String>,
    pub subject_ref: Option<String>,
    pub object_kind: Option<String>,
    pub object_ref: Option<String>,
    pub predicate: Option<String>,
    pub source: Option<String>,
    pub active: Option<bool>,
    pub muted: Option<bool>,
    pub verified: Option<bool>,
    pub superseded_by: Option<i64>,
}

/// State patch for [`set_assertion_state`]. `None` leaves a field unchanged;
/// set `clear_superseded_by` to clear `superseded_by` back to `NULL`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AssertionStatePatch {
    pub active: Option<bool>,
    pub muted: Option<bool>,
    pub verified: Option<bool>,
    pub superseded_by: Option<i64>,
    pub clear_superseded_by: bool,
}

impl AssertionStatePatch {
    /// Patch only `active`.
    pub fn active(active: bool) -> Self {
        Self {
            active: Some(active),
            ..Self::default()
        }
    }

    /// Patch only `muted`.
    pub fn muted(muted: bool) -> Self {
        Self {
            muted: Some(muted),
            ..Self::default()
        }
    }
}

/// Legacy conflict resolution kinds (`accept_html`, `keep_mine`, `repair`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictResolutionKind {
    AcceptHtml,
    KeepMine,
    Repair,
}

impl ConflictResolutionKind {
    /// Legacy string spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AcceptHtml => "accept_html",
            Self::KeepMine => "keep_mine",
            Self::Repair => "repair",
        }
    }

    /// Parse a legacy resolution string, returning a typed error for unknown
    /// values.
    pub fn parse(value: &str) -> Result<Self, AssertionError> {
        match value {
            "accept_html" => Ok(Self::AcceptHtml),
            "keep_mine" => Ok(Self::KeepMine),
            "repair" => Ok(Self::Repair),
            other => Err(AssertionError::UnknownResolution {
                resolution: other.to_owned(),
            }),
        }
    }
}

impl std::fmt::Display for ConflictResolutionKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for ConflictResolutionKind {
    type Err = AssertionError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

/// Input for [`resolve_conflict`]. The `note`, `value`, `object_kind`,
/// `object_ref`, `predicate` and `detail` fields are optional; the repair
/// override fields are only accepted with [`ConflictResolutionKind::Repair`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResolveConflictRequest {
    pub resolution: ConflictResolutionKind,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub object_kind: Option<String>,
    #[serde(default)]
    pub object_ref: Option<String>,
    #[serde(default)]
    pub predicate: Option<String>,
    #[serde(default)]
    pub detail: Option<String>,
}

impl ResolveConflictRequest {
    /// Create a resolution request with no note or repair overrides.
    pub fn new(resolution: ConflictResolutionKind) -> Self {
        Self {
            resolution,
            note: None,
            value: None,
            object_kind: None,
            object_ref: None,
            predicate: None,
            detail: None,
        }
    }

    /// Set the resolution note (stored verbatim when non-empty).
    pub fn with_note(mut self, note: impl Into<String>) -> Self {
        self.note = Some(note.into());
        self
    }
}

/// Input for [`promote_discovery`]. Can be constructed directly or mapped from
/// an S6-22 [`DiscoveryItem`] via `PromoteDiscoveryRequest::from(&item)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromoteDiscoveryRequest {
    pub kind: DiscoveryKind,
    #[serde(rename = "ref")]
    pub reference: String,
    #[serde(default)]
    pub assertion_id: Option<i64>,
}

impl From<&DiscoveryItem> for PromoteDiscoveryRequest {
    fn from(item: &DiscoveryItem) -> Self {
        Self {
            kind: item.kind,
            reference: item.reference.clone(),
            assertion_id: item.assertion_id,
        }
    }
}

/// Outcome of [`promote_discovery`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PromotionResult {
    pub kind: DiscoveryKind,
    pub reference: String,
    /// Present for `provisional_tdoc` (delegated to [`set_tracked`]).
    pub tracked: Option<TrackResult>,
    /// The promoted/manual assertion (present for `filename_hint`).
    pub assertion: Option<Assertion>,
    /// Open conflict opened/merged by HTML reconciliation during promotion.
    pub conflict: Option<Conflict>,
    /// The ghost hint assertion id that was promoted, if any.
    pub source_assertion_id: Option<i64>,
    /// Provisional TDocs created while making the hint target representable.
    pub created_provisional_tdocs: Vec<String>,
}

// ---------------------------------------------------------------------------
// Savepoint transaction guard
// ---------------------------------------------------------------------------

struct MutationTransaction<'a> {
    conn: &'a Connection,
    active: bool,
}

impl<'a> MutationTransaction<'a> {
    fn begin(conn: &'a Connection) -> Result<Self, AssertionError> {
        conn.execute_batch(&format!("SAVEPOINT {SAVEPOINT_NAME}"))?;
        Ok(Self { conn, active: true })
    }

    fn commit(mut self) -> Result<(), AssertionError> {
        self.conn
            .execute_batch(&format!("RELEASE SAVEPOINT {SAVEPOINT_NAME}"))?;
        self.active = false;
        Ok(())
    }
}

impl Drop for MutationTransaction<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = self.conn.execute_batch(&format!(
                "ROLLBACK TO SAVEPOINT {SAVEPOINT_NAME}; \
                 RELEASE SAVEPOINT {SAVEPOINT_NAME};"
            ));
        }
    }
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn map_mutation_error(error: MutationError) -> AssertionError {
    match error {
        MutationError::Sqlite(source) => AssertionError::Sqlite(source),
        MutationError::NotFound { kind, id } => AssertionError::NotFound { kind, id },
        other => AssertionError::Mutation(other),
    }
}

fn record_action(
    conn: &Connection,
    action: &str,
    target_kind: Option<&str>,
    target_ref: Option<&str>,
    detail: Option<&str>,
    now: DateTime<Utc>,
) -> Result<i64, AssertionError> {
    record_user_action(conn, action, target_kind, target_ref, detail, now)
        .map_err(map_mutation_error)
}

fn bool_flag(value: bool) -> i64 {
    if value {
        1
    } else {
        0
    }
}

fn parse_detail(raw: Option<String>) -> Option<JsonValue> {
    let raw = raw?;
    if raw.is_empty() {
        return None;
    }
    match serde_json::from_str::<JsonValue>(&raw) {
        Ok(JsonValue::Null) => None,
        Ok(value) => Some(value),
        Err(_) => Some(JsonValue::String(raw)),
    }
}

fn encode_assertion_ids(ids: &[i64]) -> String {
    if ids.is_empty() {
        return "[]".to_owned();
    }
    let parts: Vec<String> = ids.iter().map(i64::to_string).collect();
    format!("[{}]", parts.join(", "))
}

fn map_assertion(row: &Row<'_>) -> rusqlite::Result<Assertion> {
    let detail: Option<String> = row.get(15)?;
    Ok(Assertion {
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
        superseded_by: row.get(13)?,
        observed_at: row.get(14)?,
        detail: parse_detail(detail),
    })
}

fn tdoc_exists(conn: &Connection, tdoc_number: &str) -> Result<bool, AssertionError> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM tdoc WHERE tdoc_number = ?1",
            [tdoc_number],
            |row| row.get(0),
        )
        .optional()?;
    Ok(exists.is_some())
}

fn require_tdoc_exists(conn: &Connection, tdoc_number: &str) -> Result<(), AssertionError> {
    if !tdoc_exists(conn, tdoc_number)? {
        return Err(AssertionError::NotFound {
            kind: "tdoc",
            id: tdoc_number.to_owned(),
        });
    }
    Ok(())
}

fn find_user_assertion(
    conn: &Connection,
    subject_ref: &str,
    predicate: &str,
    object_kind: Option<&str>,
    object_ref: Option<&str>,
    value: Option<&str>,
) -> Result<Option<Assertion>, AssertionError> {
    let id: Option<i64> = conn
        .query_row(
            "SELECT id FROM assertion WHERE source = 'user' \
             AND subject_kind = 'tdoc' AND subject_ref = ?1 AND predicate = ?2 \
             AND object_kind IS ?3 AND object_ref IS ?4 AND value IS ?5 \
             ORDER BY id LIMIT 1",
            params![subject_ref, predicate, object_kind, object_ref, value],
            |row| row.get(0),
        )
        .optional()?;
    match id {
        Some(id) => find_assertion(conn, id),
        None => Ok(None),
    }
}

struct UserAssertionInsert<'a> {
    subject_ref: &'a str,
    predicate: &'a str,
    object_kind: Option<&'a str>,
    object_ref: Option<&'a str>,
    value: Option<&'a str>,
    confidence: f64,
    verified: bool,
    active: bool,
    muted: bool,
    observed_at: &'a str,
    detail: Option<&'a str>,
}

fn insert_user_assertion_row(
    conn: &Connection,
    spec: UserAssertionInsert<'_>,
) -> Result<i64, AssertionError> {
    conn.execute(
        "INSERT INTO assertion( \
             subject_kind, subject_ref, predicate, object_kind, object_ref, value, \
             source, source_ref, confidence, verified, active, muted, \
             superseded_by, observed_at, detail \
         ) VALUES ('tdoc', ?1, ?2, ?3, ?4, ?5, 'user', NULL, ?6, ?7, ?8, ?9, NULL, ?10, ?11)",
        params![
            spec.subject_ref,
            spec.predicate,
            spec.object_kind,
            spec.object_ref,
            spec.value,
            spec.confidence,
            bool_flag(spec.verified),
            bool_flag(spec.active),
            bool_flag(spec.muted),
            spec.observed_at,
            spec.detail,
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Reconcile a newly inserted user assertion with active, unmuted HTML
/// assertions for the same `(subject_ref, predicate)`. Does not commit; the
/// caller owns the savepoint.
fn reconcile_manual_assertion(
    conn: &Connection,
    assertion_id: i64,
    subject_ref: &str,
    predicate: &str,
    object_ref: Option<&str>,
    value: Option<&str>,
    observed_at: &str,
) -> Result<Option<i64>, AssertionError> {
    let html_rows: Vec<(i64, Option<String>, Option<String>)> = {
        let mut statement = conn.prepare(
            "SELECT id, object_ref, value FROM assertion \
             WHERE source = 'html' AND subject_kind = 'tdoc' \
             AND subject_ref = ?1 AND predicate = ?2 AND active = 1 AND muted = 0 \
             ORDER BY id",
        )?;
        let mapped = statement.query_map(params![subject_ref, predicate], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
        mapped.collect::<rusqlite::Result<Vec<_>>>()?
    };

    let mut agrees = false;
    let mut conflicts: Vec<i64> = Vec::new();
    for (html_id, html_object_ref, html_value) in html_rows {
        if html_object_ref.as_deref() != object_ref || html_value.as_deref() != value {
            conflicts.push(html_id);
        } else {
            agrees = true;
        }
    }
    if agrees {
        conn.execute(
            "UPDATE assertion SET verified = 1 WHERE id = ?1",
            [assertion_id],
        )?;
    }
    if conflicts.is_empty() {
        return Ok(None);
    }
    let mut ids = Vec::with_capacity(conflicts.len() + 1);
    ids.push(assertion_id);
    ids.extend(conflicts);
    let conflict_id = open_conflict(conn, predicate, subject_ref, &ids, observed_at)?;
    Ok(Some(conflict_id))
}

fn find_open_conflict_containing(
    conn: &Connection,
    assertion_id: i64,
) -> Result<Option<Conflict>, AssertionError> {
    let conflict_ids: Vec<i64> = {
        let mut statement =
            conn.prepare("SELECT id FROM conflict WHERE status = 'open' ORDER BY created_at, id")?;
        let mapped = statement.query_map([], |row| row.get(0))?;
        mapped.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for conflict_id in conflict_ids {
        let Some(record) = load_conflict_record(conn, conflict_id)? else {
            continue;
        };
        if record.assertion_ids.contains(&assertion_id) {
            return load_conflict(conn, conflict_id);
        }
    }
    Ok(None)
}

struct ConflictRecord {
    id: i64,
    predicate: String,
    subject_ref: String,
    assertion_ids: Vec<i64>,
    status: String,
    resolution: Option<String>,
    created_at: String,
    resolved_at: Option<String>,
}

fn load_conflict_record(
    conn: &Connection,
    conflict_id: i64,
) -> Result<Option<ConflictRecord>, AssertionError> {
    let record = conn
        .query_row(
            "SELECT id, predicate, subject_ref, assertion_ids, status, \
                    resolution, created_at, resolved_at \
             FROM conflict WHERE id = ?1",
            [conflict_id],
            |row| {
                let raw_ids: Option<String> = row.get(3)?;
                Ok(ConflictRecord {
                    id: row.get(0)?,
                    predicate: row.get(1)?,
                    subject_ref: row.get(2)?,
                    assertion_ids: parse_assertion_ids(raw_ids.as_deref().unwrap_or("")),
                    status: row.get(4)?,
                    resolution: row.get(5)?,
                    created_at: row.get(6)?,
                    resolved_at: row.get(7)?,
                })
            },
        )
        .optional()?;
    Ok(record)
}

fn load_assertions_by_ids(
    conn: &Connection,
    ids: &[i64],
) -> Result<Vec<Assertion>, AssertionError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders = vec!["?"; ids.len()].join(", ");
    let sql = format!(
        "SELECT {ASSERTION_COLUMNS} FROM assertion WHERE id IN ({placeholders}) ORDER BY id"
    );
    let mut statement = conn.prepare(&sql)?;
    let mapped = statement.query_map(params_from_iter(ids.iter()), map_assertion)?;
    let rows = mapped.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn load_conflict(conn: &Connection, conflict_id: i64) -> Result<Option<Conflict>, AssertionError> {
    let Some(record) = load_conflict_record(conn, conflict_id)? else {
        return Ok(None);
    };
    let assertions = load_assertions_by_ids(conn, &record.assertion_ids)?;
    Ok(Some(Conflict {
        id: record.id,
        predicate: record.predicate,
        subject_ref: record.subject_ref,
        status: record.status,
        resolution: record.resolution,
        created_at: record.created_at,
        resolved_at: record.resolved_at,
        assertions,
    }))
}

// ---------------------------------------------------------------------------
// Assertion reads and state
// ---------------------------------------------------------------------------

/// Find one assertion row, returning `Ok(None)` when it does not exist.
pub fn find_assertion(
    conn: &Connection,
    assertion_id: i64,
) -> Result<Option<Assertion>, AssertionError> {
    let sql = format!("SELECT {ASSERTION_COLUMNS} FROM assertion WHERE id = ?1");
    let row = conn
        .query_row(&sql, [assertion_id], map_assertion)
        .optional()?;
    Ok(row)
}

/// Get one assertion row or a typed not-found error.
pub fn get_assertion(conn: &Connection, assertion_id: i64) -> Result<Assertion, AssertionError> {
    find_assertion(conn, assertion_id)?.ok_or_else(|| AssertionError::NotFound {
        kind: "assertion",
        id: assertion_id.to_string(),
    })
}

/// List assertions matching `query`, ordered deterministically by
/// `(observed_at, id)` like legacy `list_assertions`.
pub fn list_assertions(
    conn: &Connection,
    query: &AssertionListQuery,
) -> Result<Vec<Assertion>, AssertionError> {
    let mut clauses: Vec<&str> = Vec::new();
    let mut params: Vec<SqlValue> = Vec::new();
    if let Some(value) = &query.subject_kind {
        clauses.push("subject_kind = ?");
        params.push(SqlValue::Text(value.clone()));
    }
    if let Some(value) = &query.subject_ref {
        clauses.push("subject_ref = ?");
        params.push(SqlValue::Text(value.clone()));
    }
    if let Some(value) = &query.object_kind {
        clauses.push("object_kind = ?");
        params.push(SqlValue::Text(value.clone()));
    }
    if let Some(value) = &query.object_ref {
        clauses.push("object_ref = ?");
        params.push(SqlValue::Text(value.clone()));
    }
    if let Some(value) = &query.predicate {
        clauses.push("predicate = ?");
        params.push(SqlValue::Text(value.clone()));
    }
    if let Some(value) = &query.source {
        clauses.push("source = ?");
        params.push(SqlValue::Text(value.clone()));
    }
    if let Some(value) = query.active {
        clauses.push("active = ?");
        params.push(SqlValue::Integer(bool_flag(value)));
    }
    if let Some(value) = query.muted {
        clauses.push("muted = ?");
        params.push(SqlValue::Integer(bool_flag(value)));
    }
    if let Some(value) = query.verified {
        clauses.push("verified = ?");
        params.push(SqlValue::Integer(bool_flag(value)));
    }
    if let Some(value) = query.superseded_by {
        clauses.push("superseded_by = ?");
        params.push(SqlValue::Integer(value));
    }
    let where_sql = if clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", clauses.join(" AND "))
    };
    let sql =
        format!("SELECT {ASSERTION_COLUMNS} FROM assertion{where_sql} ORDER BY observed_at, id");
    let mut statement = conn.prepare(&sql)?;
    let mapped = statement.query_map(params_from_iter(params.iter()), map_assertion)?;
    let rows = mapped.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Find one conflict row hydrated with its assertions, returning `Ok(None)`
/// when it does not exist.
pub fn find_conflict(
    conn: &Connection,
    conflict_id: i64,
) -> Result<Option<Conflict>, AssertionError> {
    load_conflict(conn, conflict_id)
}

/// Get one conflict row hydrated with its assertions or a typed not-found
/// error.
pub fn get_conflict(conn: &Connection, conflict_id: i64) -> Result<Conflict, AssertionError> {
    load_conflict(conn, conflict_id)?.ok_or_else(|| AssertionError::NotFound {
        kind: "conflict",
        id: conflict_id.to_string(),
    })
}

/// List conflicts ordered by `(created_at, id)`. `status = Some("open")`
/// excludes resolved conflicts; `None` returns every status.
pub fn list_conflicts(
    conn: &Connection,
    status: Option<&str>,
) -> Result<Vec<Conflict>, AssertionError> {
    let ids: Vec<i64> = match status {
        Some(value) => {
            let mut statement =
                conn.prepare("SELECT id FROM conflict WHERE status = ?1 ORDER BY created_at, id")?;
            let mapped = statement.query_map([value], |row| row.get(0))?;
            mapped.collect::<rusqlite::Result<Vec<_>>>()?
        }
        None => {
            let mut statement = conn.prepare("SELECT id FROM conflict ORDER BY created_at, id")?;
            let mapped = statement.query_map([], |row| row.get(0))?;
            mapped.collect::<rusqlite::Result<Vec<_>>>()?
        }
    };
    let mut conflicts = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(conflict) = load_conflict(conn, id)? {
            conflicts.push(conflict);
        }
    }
    Ok(conflicts)
}

/// List open conflicts (the legacy `/api/conflicts` default).
pub fn list_open_conflicts(conn: &Connection) -> Result<Vec<Conflict>, AssertionError> {
    list_conflicts(conn, Some("open"))
}

// ---------------------------------------------------------------------------
// Add manual assertion
// ---------------------------------------------------------------------------

/// Add a manual user assertion, reconcile it with authoritative HTML
/// assertions and return the assertion plus any conflict it participates in.
///
/// Repeating an identical `source = 'user'` assertion (same subject, predicate,
/// object and value) is idempotent: no duplicate assertion/conflict/action is
/// created and the existing assertion is returned with `created = false`.
pub fn add_assertion(
    conn: &Connection,
    input: &NewAssertion,
    now: DateTime<Utc>,
) -> Result<AddAssertionResult, AssertionError> {
    let transaction = MutationTransaction::begin(conn)?;

    let subject_kind = input.subject_kind.trim();
    if subject_kind != "tdoc" {
        return Err(AssertionError::InvalidSubjectKind {
            subject_kind: input.subject_kind.clone(),
        });
    }
    let subject_ref = input.subject_ref.trim();
    if subject_ref.is_empty() {
        return Err(AssertionError::EmptyField {
            field: "subject_ref",
        });
    }
    let predicate = input.predicate.trim();
    if !ALLOWED_PREDICATES.contains(&predicate) {
        return Err(AssertionError::InvalidPredicate {
            predicate: input.predicate.clone(),
        });
    }
    if !input.confidence.is_finite() || !(0.0..=1.0).contains(&input.confidence) {
        return Err(AssertionError::InvalidConfidence {
            confidence: input.confidence,
        });
    }
    require_tdoc_exists(conn, subject_ref)?;

    let (object_kind, object_ref, value): (Option<String>, Option<String>, Option<String>) =
        if predicate == "decision" {
            let has_object_kind = input
                .object_kind
                .as_deref()
                .map(str::trim)
                .is_some_and(|value| !value.is_empty());
            let has_object_ref = input
                .object_ref
                .as_deref()
                .map(str::trim)
                .is_some_and(|value| !value.is_empty());
            if has_object_kind || has_object_ref {
                return Err(AssertionError::DecisionObjectNotAllowed);
            }
            let value = input
                .value
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or(AssertionError::MissingDecisionValue)?;
            (None, None, Some(value.to_owned()))
        } else {
            let object_kind = match input.object_kind.as_deref().map(str::trim) {
                None | Some("") => "tdoc".to_owned(),
                Some("tdoc") => "tdoc".to_owned(),
                Some(other) => {
                    return Err(AssertionError::InvalidObjectKind {
                        predicate: predicate.to_owned(),
                        object_kind: Some(other.to_owned()),
                    });
                }
            };
            let object_ref = input
                .object_ref
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or(AssertionError::EmptyField {
                    field: "object_ref",
                })?
                .to_owned();
            if object_ref == subject_ref {
                return Err(AssertionError::SelfLink {
                    subject_ref: subject_ref.to_owned(),
                });
            }
            require_tdoc_exists(conn, &object_ref)?;
            (Some(object_kind), Some(object_ref), input.value.clone())
        };

    if let Some(existing) = find_user_assertion(
        conn,
        subject_ref,
        predicate,
        object_kind.as_deref(),
        object_ref.as_deref(),
        value.as_deref(),
    )? {
        let conflict = find_open_conflict_containing(conn, existing.id)?;
        transaction.commit()?;
        return Ok(AddAssertionResult {
            assertion: existing,
            conflict,
            created: false,
        });
    }

    let observed_at = format_utc_timestamp(now);
    let assertion_id = insert_user_assertion_row(
        conn,
        UserAssertionInsert {
            subject_ref,
            predicate,
            object_kind: object_kind.as_deref(),
            object_ref: object_ref.as_deref(),
            value: value.as_deref(),
            confidence: input.confidence,
            verified: false,
            active: true,
            muted: false,
            observed_at: &observed_at,
            detail: input.detail.as_deref(),
        },
    )?;
    let conflict_id = reconcile_manual_assertion(
        conn,
        assertion_id,
        subject_ref,
        predicate,
        object_ref.as_deref(),
        value.as_deref(),
        &observed_at,
    )?;
    record_action(
        conn,
        ACTION_ASSERTION_CREATED,
        Some(subject_kind),
        Some(subject_ref),
        Some(predicate),
        now,
    )?;
    let assertion = get_assertion(conn, assertion_id)?;
    let conflict = match conflict_id {
        Some(id) => Some(get_conflict(conn, id)?),
        None => None,
    };
    transaction.commit()?;
    Ok(AddAssertionResult {
        assertion,
        conflict,
        created: true,
    })
}

// ---------------------------------------------------------------------------
// Assertion state updates
// ---------------------------------------------------------------------------

/// Update an assertion's `active`, `muted`, `verified` and/or `superseded_by`
/// state, recording `assertion_updated` when values actually change.
///
/// Setting `superseded_by` validates the target assertion id, rejects
/// self-supersession and explicit activation, and defaults the obsolete branch
/// to `active = false`, `muted = true`. An empty or no-op patch returns the
/// current row without recording an action.
pub fn set_assertion_state(
    conn: &Connection,
    assertion_id: i64,
    patch: &AssertionStatePatch,
    now: DateTime<Utc>,
) -> Result<Assertion, AssertionError> {
    let transaction = MutationTransaction::begin(conn)?;
    let existing = get_assertion(conn, assertion_id)?;

    if patch.superseded_by.is_some() && patch.clear_superseded_by {
        return Err(AssertionError::InvalidTransition {
            message: "cannot set and clear superseded_by at the same time".to_owned(),
        });
    }
    if patch.superseded_by == Some(assertion_id) {
        return Err(AssertionError::InvalidTransition {
            message: "an assertion cannot supersede itself".to_owned(),
        });
    }
    if let Some(target_id) = patch.superseded_by {
        if find_assertion(conn, target_id)?.is_none() {
            return Err(AssertionError::NotFound {
                kind: "assertion",
                id: target_id.to_string(),
            });
        }
        if patch.active == Some(true) {
            return Err(AssertionError::InvalidTransition {
                message: "a superseded assertion cannot be active".to_owned(),
            });
        }
    }
    if existing.superseded_by.is_some()
        && patch.active == Some(true)
        && !patch.clear_superseded_by
        && patch.superseded_by.is_none()
    {
        return Err(AssertionError::InvalidTransition {
            message: "clear superseded_by before reactivating an assertion".to_owned(),
        });
    }

    let has_any_field = patch.active.is_some()
        || patch.muted.is_some()
        || patch.verified.is_some()
        || patch.superseded_by.is_some()
        || patch.clear_superseded_by;
    if !has_any_field {
        transaction.commit()?;
        return Ok(existing);
    }

    let superseding = patch.superseded_by.is_some();
    let new_active = patch
        .active
        .unwrap_or(if superseding { false } else { existing.active });
    let new_muted = patch
        .muted
        .unwrap_or(if superseding { true } else { existing.muted });
    let new_verified = patch.verified.unwrap_or(existing.verified);
    let new_superseded_by = if patch.clear_superseded_by {
        None
    } else if patch.superseded_by.is_some() {
        patch.superseded_by
    } else {
        existing.superseded_by
    };

    if new_active == existing.active
        && new_muted == existing.muted
        && new_verified == existing.verified
        && new_superseded_by == existing.superseded_by
    {
        transaction.commit()?;
        return Ok(existing);
    }

    conn.execute(
        "UPDATE assertion SET active = ?1, muted = ?2, verified = ?3, superseded_by = ?4 \
         WHERE id = ?5",
        params![
            bool_flag(new_active),
            bool_flag(new_muted),
            bool_flag(new_verified),
            new_superseded_by,
            assertion_id
        ],
    )?;

    let mut changes: Vec<String> = Vec::new();
    if new_active != existing.active {
        changes.push(format!("active={new_active}"));
    }
    if new_muted != existing.muted {
        changes.push(format!("muted={new_muted}"));
    }
    if new_verified != existing.verified {
        changes.push(format!("verified={new_verified}"));
    }
    if new_superseded_by != existing.superseded_by {
        let value = new_superseded_by.map_or_else(|| "null".to_owned(), |id| id.to_string());
        changes.push(format!("superseded_by={value}"));
    }
    let detail = changes.join(",");
    let id_text = assertion_id.to_string();
    record_action(
        conn,
        ACTION_ASSERTION_UPDATED,
        Some("assertion"),
        Some(&id_text),
        Some(&detail),
        now,
    )?;
    let updated = get_assertion(conn, assertion_id)?;
    transaction.commit()?;
    Ok(updated)
}

// ---------------------------------------------------------------------------
// Conflict resolution
// ---------------------------------------------------------------------------

/// Resolve an open conflict with `accept_html`, `keep_mine` or `repair`.
///
/// Applies branch active/muted/verified/superseded state, reconciles the TDoc
/// decision projection for decision conflicts, updates the conflict row and
/// records `conflict_resolved` in one savepoint transaction.
pub fn resolve_conflict(
    conn: &Connection,
    conflict_id: i64,
    request: &ResolveConflictRequest,
    now: DateTime<Utc>,
) -> Result<Conflict, AssertionError> {
    let transaction = MutationTransaction::begin(conn)?;
    let record =
        load_conflict_record(conn, conflict_id)?.ok_or_else(|| AssertionError::NotFound {
            kind: "conflict",
            id: conflict_id.to_string(),
        })?;
    if record.status != "open" {
        return Err(AssertionError::ConflictNotOpen {
            id: conflict_id,
            status: record.status,
        });
    }
    let kind = request.resolution;
    let has_repair_override = request.value.is_some()
        || request.object_kind.is_some()
        || request.object_ref.is_some()
        || request.predicate.is_some()
        || request.detail.is_some();
    if kind != ConflictResolutionKind::Repair && has_repair_override {
        return Err(AssertionError::InvalidRepair {
            message: format!(
                "value/object/predicate/detail overrides require resolution=repair, got {kind}"
            ),
        });
    }

    let rows = load_assertions_by_ids(conn, &record.assertion_ids)?;
    let html_ids: Vec<i64> = rows
        .iter()
        .filter(|assertion| assertion.source == SOURCE_HTML)
        .map(|assertion| assertion.id)
        .collect();
    let user_ids: Vec<i64> = rows
        .iter()
        .filter(|assertion| assertion.source == SOURCE_USER)
        .map(|assertion| assertion.id)
        .collect();
    let existing_users: Vec<&Assertion> = rows
        .iter()
        .filter(|assertion| assertion.source == SOURCE_USER)
        .collect();

    let mut conflict_assertion_ids = record.assertion_ids.clone();
    let winners: Vec<i64>;
    let losers: Vec<i64>;
    let mut superseded_old_users: Vec<i64> = Vec::new();
    let mut winning_decision: Option<(String, &'static str)> = None;

    match kind {
        ConflictResolutionKind::AcceptHtml => {
            winners = html_ids;
            losers = user_ids;
            if record.predicate == "decision" {
                if let Some(assertion) = rows.iter().find(|assertion| {
                    assertion.source == SOURCE_HTML
                        && assertion.predicate == "decision"
                        && assertion.value.is_some()
                }) {
                    if let Some(value) = &assertion.value {
                        winning_decision = Some((value.clone(), SOURCE_HTML));
                    }
                }
            }
        }
        ConflictResolutionKind::KeepMine => {
            winners = user_ids;
            losers = html_ids;
            if record.predicate == "decision" {
                if let Some(assertion) = rows.iter().find(|assertion| {
                    assertion.source == SOURCE_USER
                        && assertion.predicate == "decision"
                        && assertion.value.is_some()
                }) {
                    if let Some(value) = &assertion.value {
                        winning_decision = Some((value.clone(), SOURCE_USER));
                    }
                }
            }
        }
        ConflictResolutionKind::Repair => {
            let has_override = request.value.is_some()
                || request.object_kind.is_some()
                || request.object_ref.is_some()
                || request.predicate.is_some();
            if !has_override {
                winners = user_ids;
                losers = html_ids;
                if record.predicate == "decision" {
                    if let Some(assertion) = rows.iter().find(|assertion| {
                        assertion.source == SOURCE_USER
                            && assertion.predicate == "decision"
                            && assertion.value.is_some()
                    }) {
                        if let Some(value) = &assertion.value {
                            winning_decision = Some((value.clone(), SOURCE_USER));
                        }
                    }
                }
            } else {
                let effective_predicate = match request.predicate.as_deref().map(str::trim) {
                    Some(value) if !value.is_empty() => {
                        if !ALLOWED_PREDICATES.contains(&value) {
                            return Err(AssertionError::InvalidPredicate {
                                predicate: value.to_owned(),
                            });
                        }
                        if ALLOWED_PREDICATES.contains(&record.predicate.as_str())
                            && value != record.predicate
                        {
                            return Err(AssertionError::InvalidRepair {
                                message: format!(
                                    "repair predicate {value} does not match conflict predicate {}",
                                    record.predicate
                                ),
                            });
                        }
                        value.to_owned()
                    }
                    Some(_) => {
                        return Err(AssertionError::InvalidRepair {
                            message: "repair predicate must not be empty".to_owned(),
                        });
                    }
                    None => {
                        if ALLOWED_PREDICATES.contains(&record.predicate.as_str()) {
                            record.predicate.clone()
                        } else {
                            return Err(AssertionError::InvalidRepair {
                                message: format!(
                                    "repair override needs an explicit predicate for conflict predicate {}",
                                    record.predicate
                                ),
                            });
                        }
                    }
                };
                require_tdoc_exists(conn, &record.subject_ref)?;

                if effective_predicate == "decision" {
                    let has_object = request
                        .object_kind
                        .as_deref()
                        .map(str::trim)
                        .is_some_and(|value| !value.is_empty())
                        || request
                            .object_ref
                            .as_deref()
                            .map(str::trim)
                            .is_some_and(|value| !value.is_empty());
                    if has_object {
                        return Err(AssertionError::InvalidRepair {
                            message: "decision repair must not specify an object".to_owned(),
                        });
                    }
                    let value = request
                        .value
                        .as_deref()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                        .or_else(|| {
                            existing_users
                                .iter()
                                .find(|assertion| {
                                    assertion.predicate == "decision" && assertion.value.is_some()
                                })
                                .and_then(|assertion| assertion.value.clone())
                        })
                        .ok_or_else(|| AssertionError::InvalidRepair {
                            message: "decision repair requires a non-empty value".to_owned(),
                        })?;
                    let matching = existing_users.iter().find(|assertion| {
                        assertion.predicate == "decision"
                            && assertion.object_kind.is_none()
                            && assertion.object_ref.is_none()
                            && assertion.value.as_deref() == Some(value.as_str())
                    });
                    let winner_id = if let Some(assertion) = matching {
                        assertion.id
                    } else {
                        let observed_at = format_utc_timestamp(now);
                        let confidence = existing_users
                            .first()
                            .map_or(DEFAULT_CONFIDENCE, |assertion| assertion.confidence);
                        let detail = request.detail.clone().or_else(|| request.note.clone());
                        let new_id = insert_user_assertion_row(
                            conn,
                            UserAssertionInsert {
                                subject_ref: &record.subject_ref,
                                predicate: "decision",
                                object_kind: None,
                                object_ref: None,
                                value: Some(&value),
                                confidence,
                                verified: true,
                                active: true,
                                muted: false,
                                observed_at: &observed_at,
                                detail: detail.as_deref(),
                            },
                        )?;
                        if !conflict_assertion_ids.contains(&new_id) {
                            conflict_assertion_ids.push(new_id);
                        }
                        new_id
                    };
                    for assertion in &existing_users {
                        if assertion.id != winner_id {
                            superseded_old_users.push(assertion.id);
                        }
                    }
                    winners = vec![winner_id];
                    losers = html_ids;
                    winning_decision = Some((value, SOURCE_USER));
                } else {
                    let object_kind = match request.object_kind.as_deref().map(str::trim) {
                        None | Some("") => "tdoc".to_owned(),
                        Some("tdoc") => "tdoc".to_owned(),
                        Some(other) => {
                            return Err(AssertionError::InvalidObjectKind {
                                predicate: effective_predicate,
                                object_kind: Some(other.to_owned()),
                            });
                        }
                    };
                    let object_ref = request
                        .object_ref
                        .as_deref()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                        .or_else(|| {
                            existing_users
                                .iter()
                                .find(|assertion| assertion.object_ref.is_some())
                                .and_then(|assertion| assertion.object_ref.clone())
                        })
                        .ok_or_else(|| AssertionError::InvalidRepair {
                            message: "lineage repair requires an object_ref".to_owned(),
                        })?;
                    if object_ref == record.subject_ref {
                        return Err(AssertionError::SelfLink {
                            subject_ref: record.subject_ref.clone(),
                        });
                    }
                    require_tdoc_exists(conn, &object_ref)?;
                    let requested_value = request
                        .value
                        .as_deref()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned);
                    let matching = existing_users.iter().find(|assertion| {
                        assertion.predicate == effective_predicate
                            && assertion.object_kind.as_deref() == Some("tdoc")
                            && assertion.object_ref.as_deref() == Some(object_ref.as_str())
                            && (requested_value.is_none()
                                || assertion.value.as_deref() == requested_value.as_deref())
                    });
                    let winner_id = if let Some(assertion) = matching {
                        assertion.id
                    } else {
                        let observed_at = format_utc_timestamp(now);
                        let confidence = existing_users
                            .first()
                            .map_or(DEFAULT_CONFIDENCE, |assertion| assertion.confidence);
                        let detail = request.detail.clone().or_else(|| request.note.clone());
                        let new_id = insert_user_assertion_row(
                            conn,
                            UserAssertionInsert {
                                subject_ref: &record.subject_ref,
                                predicate: &effective_predicate,
                                object_kind: Some(&object_kind),
                                object_ref: Some(&object_ref),
                                value: requested_value.as_deref(),
                                confidence,
                                verified: true,
                                active: true,
                                muted: false,
                                observed_at: &observed_at,
                                detail: detail.as_deref(),
                            },
                        )?;
                        if !conflict_assertion_ids.contains(&new_id) {
                            conflict_assertion_ids.push(new_id);
                        }
                        new_id
                    };
                    for assertion in &existing_users {
                        if assertion.id != winner_id {
                            superseded_old_users.push(assertion.id);
                        }
                    }
                    winners = vec![winner_id];
                    losers = html_ids;
                }
            }
        }
    }

    let primary_winner = winners.first().copied();
    let mut updated_losers: Vec<i64> = Vec::new();
    for assertion_id in losers.iter().chain(superseded_old_users.iter()) {
        if updated_losers.contains(assertion_id) {
            continue;
        }
        updated_losers.push(*assertion_id);
        conn.execute(
            "UPDATE assertion SET active = 0, muted = 1, superseded_by = ?1 WHERE id = ?2",
            params![primary_winner, assertion_id],
        )?;
    }
    for assertion_id in &winners {
        conn.execute(
            "UPDATE assertion SET active = 1, muted = 0, verified = 1, \
                    superseded_by = NULL WHERE id = ?1",
            [assertion_id],
        )?;
    }

    if record.predicate == "decision" {
        if let Some((value, state_source)) = winning_decision {
            conn.execute(
                "UPDATE tdoc SET decision = ?1, state_source = ?2 WHERE tdoc_number = ?3",
                params![value, state_source, record.subject_ref],
            )?;
        }
    }

    let stored_resolution = request
        .note
        .as_deref()
        .filter(|note| !note.is_empty())
        .unwrap_or(kind.as_str())
        .to_owned();
    let resolved_at = format_utc_timestamp(now);
    let encoded_ids = encode_assertion_ids(&conflict_assertion_ids);
    conn.execute(
        "UPDATE conflict SET status = 'resolved', resolution = ?1, \
                resolved_at = ?2, assertion_ids = ?3 WHERE id = ?4",
        params![stored_resolution, resolved_at, encoded_ids, conflict_id],
    )?;
    record_action(
        conn,
        ACTION_CONFLICT_RESOLVED,
        Some("conflict"),
        Some(&conflict_id.to_string()),
        Some(&stored_resolution),
        now,
    )?;
    let conflict = get_conflict(conn, conflict_id)?;
    transaction.commit()?;
    Ok(conflict)
}

// ---------------------------------------------------------------------------
// Discovery promotion
// ---------------------------------------------------------------------------

fn ensure_provisional_tdoc(
    conn: &Connection,
    tdoc_number: &str,
    observed_at: &str,
) -> Result<bool, AssertionError> {
    if tdoc_exists(conn, tdoc_number)? {
        return Ok(false);
    }
    conn.execute(
        "INSERT INTO tdoc( \
             tdoc_number, state_source, first_seen_at, last_seen_at, \
             is_tracked, is_provisional, raw_meta \
         ) VALUES (?1, 'filename', ?2, ?2, 0, 1, '{\"discovered_by\":\"filename\"}') \
         ON CONFLICT(tdoc_number) DO NOTHING",
        params![tdoc_number, observed_at],
    )?;
    Ok(true)
}

/// Promote one discovery item: track a provisional TDoc or confirm a filename
/// ghost hint into an active manual link. See the module documentation for
/// exact mapping, audit actions and idempotence rules.
pub fn promote_discovery(
    conn: &Connection,
    request: &PromoteDiscoveryRequest,
    now: DateTime<Utc>,
) -> Result<PromotionResult, AssertionError> {
    match request.kind {
        DiscoveryKind::ProvisionalTdoc => {
            let tracked =
                set_tracked(conn, &request.reference, true, now).map_err(map_mutation_error)?;
            Ok(PromotionResult {
                kind: request.kind,
                reference: request.reference.clone(),
                tracked: Some(tracked),
                assertion: None,
                conflict: None,
                source_assertion_id: None,
                created_provisional_tdocs: Vec::new(),
            })
        }
        DiscoveryKind::FilenameHint => promote_filename_hint(conn, request, now),
        DiscoveryKind::AgendaMail => Err(AssertionError::UnsupportedDiscoveryKind {
            kind: request.kind.as_str(),
        }),
    }
}

fn promote_filename_hint(
    conn: &Connection,
    request: &PromoteDiscoveryRequest,
    now: DateTime<Utc>,
) -> Result<PromotionResult, AssertionError> {
    let transaction = MutationTransaction::begin(conn)?;
    let hint = match request.assertion_id {
        Some(assertion_id) => {
            let assertion = get_assertion(conn, assertion_id)?;
            if assertion.source != SOURCE_FILENAME {
                return Err(AssertionError::InvalidPromotion {
                    message: format!(
                        "assertion {assertion_id} has source {}, not filename",
                        assertion.source
                    ),
                });
            }
            assertion
        }
        None => {
            let id: Option<i64> = conn
                .query_row(
                    "SELECT id FROM assertion WHERE source = 'filename' AND active = 0 \
                     AND (source_ref = ?1 OR CAST(id AS TEXT) = ?1) \
                     ORDER BY observed_at DESC, id DESC LIMIT 1",
                    [&request.reference],
                    |row| row.get(0),
                )
                .optional()?;
            let id = id.ok_or_else(|| AssertionError::NotFound {
                kind: "filename_hint",
                id: request.reference.clone(),
            })?;
            get_assertion(conn, id)?
        }
    };

    // Already promoted (or manually activated): idempotent, no new action.
    if let Some(winner_id) = hint.superseded_by {
        if let Some(winner) = find_assertion(conn, winner_id)? {
            let conflict = find_open_conflict_containing(conn, winner.id)?;
            transaction.commit()?;
            return Ok(PromotionResult {
                kind: request.kind,
                reference: request.reference.clone(),
                tracked: None,
                assertion: Some(winner),
                conflict,
                source_assertion_id: Some(hint.id),
                created_provisional_tdocs: Vec::new(),
            });
        }
    }
    if hint.active {
        transaction.commit()?;
        return Ok(PromotionResult {
            kind: request.kind,
            reference: request.reference.clone(),
            tracked: None,
            assertion: Some(hint),
            conflict: None,
            source_assertion_id: None,
            created_provisional_tdocs: Vec::new(),
        });
    }

    if hint.subject_kind != "tdoc" {
        return Err(AssertionError::InvalidPromotion {
            message: format!("ghost hint subject kind {} is not tdoc", hint.subject_kind),
        });
    }
    if !LINEAGE_PREDICATES.contains(&hint.predicate.as_str()) {
        return Err(AssertionError::InvalidPromotion {
            message: format!(
                "ghost hint predicate {} is not a lineage predicate",
                hint.predicate
            ),
        });
    }
    let subject_ref = hint.subject_ref.trim();
    if subject_ref.is_empty() {
        return Err(AssertionError::EmptyField {
            field: "subject_ref",
        });
    }
    let object_ref = hint
        .object_ref
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| AssertionError::InvalidPromotion {
            message: "ghost hint has no object_ref".to_owned(),
        })?;
    let object_kind = match hint.object_kind.as_deref() {
        None | Some("tdoc") => "tdoc",
        Some(other) => {
            return Err(AssertionError::InvalidObjectKind {
                predicate: hint.predicate.clone(),
                object_kind: Some(other.to_owned()),
            });
        }
    };
    if subject_ref == object_ref {
        return Err(AssertionError::SelfLink {
            subject_ref: subject_ref.to_owned(),
        });
    }
    if !hint.confidence.is_finite() || !(0.0..=1.0).contains(&hint.confidence) {
        return Err(AssertionError::InvalidConfidence {
            confidence: hint.confidence,
        });
    }

    let observed_at = format_utc_timestamp(now);
    let mut created_provisional_tdocs = Vec::new();
    for number in [subject_ref, object_ref] {
        if ensure_provisional_tdoc(conn, number, &observed_at)? {
            created_provisional_tdocs.push(number.to_owned());
        }
    }

    let existing_user = find_user_assertion(
        conn,
        subject_ref,
        &hint.predicate,
        Some(object_kind),
        Some(object_ref),
        hint.value.as_deref(),
    )?;
    let (user_assertion, conflict, newly_created) = match existing_user {
        Some(assertion) => {
            let conflict = find_open_conflict_containing(conn, assertion.id)?;
            (assertion, conflict, false)
        }
        None => {
            let detail_string = hint.detail.as_ref().map(|value| value.to_string());
            let user_id = insert_user_assertion_row(
                conn,
                UserAssertionInsert {
                    subject_ref,
                    predicate: &hint.predicate,
                    object_kind: Some(object_kind),
                    object_ref: Some(object_ref),
                    value: hint.value.as_deref(),
                    confidence: hint.confidence,
                    verified: false,
                    active: true,
                    muted: false,
                    observed_at: &observed_at,
                    detail: detail_string.as_deref(),
                },
            )?;
            let conflict_id = reconcile_manual_assertion(
                conn,
                user_id,
                subject_ref,
                &hint.predicate,
                Some(object_ref),
                hint.value.as_deref(),
                &observed_at,
            )?;
            let assertion = get_assertion(conn, user_id)?;
            let conflict = match conflict_id {
                Some(id) => Some(get_conflict(conn, id)?),
                None => None,
            };
            (assertion, conflict, true)
        }
    };

    // Retain the ghost row but hide it from discovery (`source='filename' AND
    // active=0`) and from active edge projections (`muted=1`).
    conn.execute(
        "UPDATE assertion SET active = 1, muted = 1, superseded_by = ?1 WHERE id = ?2",
        params![user_assertion.id, hint.id],
    )?;
    if newly_created || hint.superseded_by != Some(user_assertion.id) {
        record_action(
            conn,
            ACTION_ASSERTION_PROMOTED,
            Some("assertion"),
            Some(&hint.id.to_string()),
            Some(&hint.predicate),
            now,
        )?;
    }
    transaction.commit()?;
    Ok(PromotionResult {
        kind: request.kind,
        reference: request.reference.clone(),
        tracked: None,
        assertion: Some(user_assertion),
        conflict,
        source_assertion_id: Some(hint.id),
        created_provisional_tdocs,
    })
}
