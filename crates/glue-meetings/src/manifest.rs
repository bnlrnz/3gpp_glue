//! Mirko remote manifest diffing and `remote_entry`/`sync_state` persistence
//! (S6-06).
//!
//! This module is the Rust counterpart of legacy Mirko
//! `mirko/manifest.py`, `mirko/ftp.py` remote-path validation and the
//! `sync_state` helpers used by the legacy sync worker. It contains no network
//! or filesystem logic: listings are supplied by the transport layer (S6-07)
//! and downloads/blobs by the sync layer (S6-08/S6-09).
//!
//! # Manifest model and mtime precision
//!
//! [`ManifestEntry`] mirrors the `remote_entry` table (and legacy
//! `ManifestEntry`), including `last_blob_hash` (exposed also through
//! [`ManifestEntry::blob_hash`]), `missing_since` and `fetch_state`
//! (`cached`/`pending`). [`RemoteListingEntry`] is the listing-side entry
//! (`name`, optional `size`/`mtime`, plus legacy directory/symlink/raw
//! metadata).
//!
//! Mtimes are stored as legacy strings:
//!
//! * FTP `LIST`/HTTP minute precision: `YYYY-MM-DDTHH:MM:00`;
//! * `MDTM`/precise second precision: `YYYY-MM-DDTHH:MM:SS`.
//!
//! Matching legacy `_same_mtime` exactly:
//!
//! * the first 16 characters (`YYYY-MM-DDTHH:MM`) must match;
//! * a value is treated as "precise" only when it has at least 19 characters
//!   and its seconds field is not `00` (legacy `_is_precise_mtime`);
//! * when both sides are precise, their first 19 characters must match, so a
//!   same-size edit within one minute is detected;
//! * when only one side is precise (for example an old LIST minute value
//!   upgraded by MDTM), only the minute is compared, so it stays unchanged and
//!   the unchanged path records the more precise value without re-fetching.
//!
//! A missing mtime on either side skips the mtime comparison (matching legacy:
//! one/both `None` does not by itself force a fetch). A size difference always
//! changes identity. For a non-pending entry, a missing `last_blob_hash` also
//! forces a change/fetch. For a `pending` (lazy draft) entry the content hash
//! is intentionally unknown, so matching size and mtime classify it as
//! unchanged and it stays pending; a later change in size/mtime reclassifies it
//! as changed. Pending lazy entries never force a fetch merely because their
//! hash is missing.
//!
//! # Diff classifications
//!
//! [`diff_manifest`] / [`ManifestStore::diff`] return [`ManifestDiff`] with the
//! legacy four lists `new`, `changed`, `unchanged`, `missing`, plus a derived
//! `returned` list (entries previously marked missing that appear again in the
//! listing; they are also present in `changed` or `unchanged` according to
//! identity, matching legacy). All lists are deterministically sorted by name
//! (names are the primary key within one endpoint/directory); duplicate
//! listing names keep the first occurrence. An empty listing marks every
//! existing row for that endpoint/directory as missing. Already-missing rows
//! reappear in `missing` on every listing and keep their original
//! `missing_since` timestamp (`COALESCE`), matching legacy.
//!
//! # Persistence and timestamps
//!
//! [`ManifestStore`] holds only a [`MirkoDb`] handle and endpoint id; every
//! operation opens a short-lived connection from `MirkoDb::connect()`. Mutating
//! multi-row operations (`apply_listing`, `mark_missing`) use an immediate
//! SQLite transaction so partial updates cannot survive an error. Connection
//! oriented helpers ([`load_entries`], [`record_entry`], [`mark_missing`],
//! [`mark_cached`], [`set_fetch_state`], [`load_sync_state`],
//! [`upsert_sync_state`], [`record_sync_attempt`], [`set_sync_next_due`]) are
//! also public for callers (S6-08/S6-10) that already hold a transaction.
//!
//! All store mutation timestamps are injected as [`DateTime<Utc>`] and
//! formatted as `YYYY-MM-DDTHH:MM:SS.sssZ` (UTC, millisecond precision), the
//! legacy SQLite `strftime('%Y-%m-%dT%H:%M:%fZ', 'now')` shape. This is
//! lexicographically sortable and compatible with the legacy timestamp format.
//! Low-level connection helpers accept already-formatted timestamp strings so
//! callers can preserve exact legacy values in tests or migrations.
//!
//! `record`/`record_entry` follow legacy `ManifestStore.record`: insert with
//! `first_seen_at = last_seen_at = observed_at`, update `size`, `mtime`,
//! `last_seen_at`, `last_blob_hash` (exactly the supplied value), clear
//! `missing_since`, and set `fetch_state`; `first_seen_at` is preserved on
//! conflict. `apply_listing` preserves an unchanged entry's
//! `last_blob_hash`/`fetch_state` (so unchanged pending entries stay pending)
//! while updating `last_seen_at`/`mtime` like legacy. New/changed entries get
//! the caller's [`ApplyListingOptions::fetch_state`] (`cached` by default,
//! `pending` for lazy drafts) and clear `last_blob_hash` because their new
//! content has not been fetched yet; after a successful download call
//! [`ManifestStore::mark_cached`] or record the entry with its blob hash. A
//! `cached` row without a hash remains detectable as changed on the next diff,
//! matching legacy `_identity_changed`.
//!
//! Remote paths use legacy relative Mirko semantics: backslashes normalize to
//! `/`, leading `/` is rejected, trailing slashes and redundant `.`/empty
//! segments normalize away, and `..`/control characters are rejected. Empty
//! and `.` normalize to `""` (the endpoint root directory).

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension, Row, TransactionBehavior};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::db::{MirkoDb, MirkoDbError};

/// Legacy `remote_entry.fetch_state` value for entries whose content is cached.
pub const FETCH_STATE_CACHED: &str = "cached";
/// Legacy `remote_entry.fetch_state` value for deferred lazy-draft entries.
pub const FETCH_STATE_PENDING: &str = "pending";

/// Typed errors from manifest diffing, persistence and `sync_state` helpers.
#[derive(Debug, Error)]
pub enum ManifestError {
    #[error(transparent)]
    Db(#[from] MirkoDbError),

    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("invalid remote path {path:?}")]
    InvalidRemotePath { path: String },

    #[error("invalid remote entry name {name:?}")]
    InvalidRemoteName { name: String },

    #[error(
        "invalid fetch_state {value:?} for {endpoint_id}/{path}/{name}; expected 'cached' or 'pending'"
    )]
    InvalidFetchState {
        endpoint_id: String,
        path: String,
        name: String,
        value: String,
    },

    #[error(
        "invalid sync health {value:?} for {source_kind}/{endpoint_id}; expected 'unknown', 'ok' or 'degraded'"
    )]
    InvalidSyncHealth {
        source_kind: String,
        endpoint_id: String,
        value: String,
    },

    #[error("manifest entry not found: {endpoint_id}/{path}/{name}")]
    EntryNotFound {
        endpoint_id: String,
        path: String,
        name: String,
    },
}

/// `remote_entry.fetch_state` (`cached` or `pending`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FetchState {
    /// Content is present in the blob cache (or expected to be fetched).
    #[default]
    Cached,
    /// Lazy draft whose content download was deferred.
    Pending,
}

impl FetchState {
    /// Legacy database spelling (`"cached"` / `"pending"`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cached => FETCH_STATE_CACHED,
            Self::Pending => FETCH_STATE_PENDING,
        }
    }

    /// Parse a legacy database/serde spelling.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            FETCH_STATE_CACHED => Some(Self::Cached),
            FETCH_STATE_PENDING => Some(Self::Pending),
            _ => None,
        }
    }
}

impl fmt::Display for FetchState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for FetchState {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value).ok_or_else(|| value.to_owned())
    }
}

/// `sync_state.health` values used by legacy Mirko.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncHealth {
    /// No sync attempt recorded yet (schema default).
    #[default]
    Unknown,
    /// Last attempt succeeded.
    Ok,
    /// Last attempt failed.
    Degraded,
}

impl SyncHealth {
    /// Legacy database spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Ok => "ok",
            Self::Degraded => "degraded",
        }
    }

    /// Parse a legacy database/serde spelling.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "unknown" => Some(Self::Unknown),
            "ok" => Some(Self::Ok),
            "degraded" => Some(Self::Degraded),
            _ => None,
        }
    }
}

impl fmt::Display for SyncHealth {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for SyncHealth {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value).ok_or_else(|| value.to_owned())
    }
}

/// One persistent `remote_entry` row (legacy `ManifestEntry`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub endpoint_id: String,
    /// Normalized remote directory/logical path (`""` for the endpoint root).
    pub path: String,
    pub name: String,
    #[serde(default)]
    pub size: Option<i64>,
    /// Legacy remote mtime string (see module docs for precision rules).
    #[serde(default)]
    pub mtime: Option<String>,
    /// Legacy `remote_entry.last_blob_hash`; `None` for pending/stale rows.
    #[serde(default)]
    pub last_blob_hash: Option<String>,
    #[serde(default)]
    pub first_seen_at: Option<String>,
    #[serde(default)]
    pub last_seen_at: Option<String>,
    #[serde(default)]
    pub missing_since: Option<String>,
    #[serde(default)]
    pub fetch_state: FetchState,
}

impl ManifestEntry {
    /// Convenience alias for the `last_blob_hash` column.
    pub fn blob_hash(&self) -> Option<&str> {
        self.last_blob_hash.as_deref()
    }

    /// Whether this entry is currently retained as missing.
    pub fn is_missing(&self) -> bool {
        self.missing_since.is_some()
    }
}

/// One remote listing entry (legacy `mirko.ftp.RemoteEntry`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteListingEntry {
    /// Entry basename (single path component).
    pub name: String,
    #[serde(default)]
    pub size: Option<i64>,
    /// Legacy remote mtime string (minute or second precision).
    #[serde(default)]
    pub mtime: Option<String>,
    /// Directory marker from the listing (ignored by manifest diffing).
    #[serde(default)]
    pub is_dir: bool,
    /// Symlink marker from the listing (ignored by manifest diffing).
    #[serde(default)]
    pub is_symlink: bool,
    /// Raw listing line, if available.
    #[serde(default)]
    pub raw: String,
}

impl RemoteListingEntry {
    /// Build a plain file listing entry.
    pub fn new(name: impl Into<String>, size: Option<i64>, mtime: Option<String>) -> Self {
        Self {
            name: name.into(),
            size,
            mtime,
            is_dir: false,
            is_symlink: false,
            raw: String::new(),
        }
    }
}

/// Classified manifest diff for one endpoint/directory.
///
/// All vectors are sorted by entry name. `returned` is a derived subset of
/// `changed` + `unchanged`: entries whose previous row had `missing_since` set
/// and are present again in the listing. It does not replace the legacy
/// `changed`/`unchanged` classification.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ManifestDiff {
    #[serde(default)]
    pub new: Vec<RemoteListingEntry>,
    #[serde(default)]
    pub changed: Vec<RemoteListingEntry>,
    #[serde(default)]
    pub unchanged: Vec<RemoteListingEntry>,
    #[serde(default)]
    pub missing: Vec<ManifestEntry>,
    #[serde(default)]
    pub returned: Vec<RemoteListingEntry>,
}

impl ManifestDiff {
    /// Entries requiring a download (`new` followed by `changed`).
    pub fn needs_fetch(&self) -> Vec<&RemoteListingEntry> {
        self.new.iter().chain(self.changed.iter()).collect()
    }

    /// Names of entries requiring a download, in deterministic order.
    pub fn needs_fetch_names(&self) -> Vec<&str> {
        self.needs_fetch()
            .into_iter()
            .map(|entry| entry.name.as_str())
            .collect()
    }

    /// Names of entries that returned from missing, in deterministic order.
    pub fn returned_names(&self) -> Vec<&str> {
        self.returned
            .iter()
            .map(|entry| entry.name.as_str())
            .collect()
    }

    /// Names of missing entries, in deterministic order.
    pub fn missing_names(&self) -> Vec<&str> {
        self.missing
            .iter()
            .map(|entry| entry.name.as_str())
            .collect()
    }
}

/// Options for [`ManifestStore::apply_listing`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ApplyListingOptions {
    /// Fetch state assigned to newly discovered and changed entries. Unchanged
    /// entries keep their existing state.
    #[serde(default)]
    pub fetch_state: FetchState,
}

impl ApplyListingOptions {
    /// Record new/changed entries as `cached` (default).
    pub const fn cached() -> Self {
        Self {
            fetch_state: FetchState::Cached,
        }
    }

    /// Record new/changed entries as `pending` (lazy drafts).
    pub const fn pending() -> Self {
        Self {
            fetch_state: FetchState::Pending,
        }
    }

    /// Record new/changed entries with an explicit fetch state.
    pub const fn new(fetch_state: FetchState) -> Self {
        Self { fetch_state }
    }
}

/// Result of [`ManifestStore::apply_listing`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyListingResult {
    /// Classification computed against the rows loaded before applying.
    pub diff: ManifestDiff,
    /// Resulting rows for the endpoint/directory, including retained missing
    /// rows, keyed by name.
    pub entries: PathManifest,
}

/// One `sync_state` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncState {
    pub source_kind: String,
    pub endpoint_id: String,
    #[serde(default)]
    pub last_attempt_at: Option<String>,
    #[serde(default)]
    pub last_success_at: Option<String>,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub next_due_at: Option<String>,
    #[serde(default)]
    pub health: SyncHealth,
}

/// Manifest rows for one endpoint/directory, keyed by entry name.
pub type PathManifest = BTreeMap<String, ManifestEntry>;

/// Manifest rows for one endpoint, keyed by normalized path then entry name.
pub type EndpointManifest = BTreeMap<String, PathManifest>;

/// Format a UTC timestamp in legacy SQLite millisecond ISO form.
///
/// Output example: `2026-10-16T13:00:00.000Z`. The format is UTC,
/// lexicographically sortable and matches SQLite's legacy
/// `strftime('%Y-%m-%dT%H:%M:%fZ', 'now')` shape.
pub fn format_timestamp(observed_at: DateTime<Utc>) -> String {
    observed_at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

// ---------------------------------------------------------------------------
// Path and name validation
// ---------------------------------------------------------------------------

fn has_control_characters(value: &str) -> bool {
    value.chars().any(|ch| ch <= '\u{1f}' || ch == '\u{7f}')
}

/// Normalize and validate a legacy relative remote path.
///
/// Mirrors `mirko.ftp.normalize_remote_path`: control characters are rejected,
/// backslashes become `/`, a leading `/` is rejected, surrounding `/` and
/// redundant `.`/empty components normalize away, and `..` components are
/// rejected. Empty and `.` paths normalize to `""` (the endpoint root).
pub fn normalize_remote_path(path: &str) -> Result<String, ManifestError> {
    if has_control_characters(path) {
        return Err(ManifestError::InvalidRemotePath {
            path: path.to_owned(),
        });
    }
    let text = path.replace('\\', "/");
    if text.starts_with('/') {
        return Err(ManifestError::InvalidRemotePath {
            path: path.to_owned(),
        });
    }
    let trimmed = text.trim_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        return Ok(String::new());
    }
    let mut components = Vec::new();
    for component in trimmed.split('/') {
        if component.is_empty() || component == "." {
            continue;
        }
        if component == ".." {
            return Err(ManifestError::InvalidRemotePath {
                path: path.to_owned(),
            });
        }
        components.push(component);
    }
    Ok(components.join("/"))
}

/// Whether `name` is a safe single remote filename (legacy
/// `mirko.ftp.is_safe_remote_name`).
pub fn is_safe_remote_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.starts_with('-')
        && !name.contains('/')
        && !name.contains('\\')
        && !has_control_characters(name)
}

fn validate_remote_name(name: &str) -> Result<(), ManifestError> {
    if is_safe_remote_name(name) {
        Ok(())
    } else {
        Err(ManifestError::InvalidRemoteName {
            name: name.to_owned(),
        })
    }
}

// ---------------------------------------------------------------------------
// Pure diffing
// ---------------------------------------------------------------------------

/// Legacy `_is_precise_mtime`: at least 19 characters and non-zero seconds.
///
/// A timestamp with `:00` seconds or without seconds at all is treated as
/// minute precision.
pub fn is_precise_mtime(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 19 && &bytes[17..19] != b"00"
}

fn same_minute(left: &str, right: &str) -> bool {
    let left_bytes = left.as_bytes();
    let right_bytes = right.as_bytes();
    let left_prefix = &left_bytes[..left_bytes.len().min(16)];
    let right_prefix = &right_bytes[..right_bytes.len().min(16)];
    left_prefix == right_prefix
}

/// Legacy `_same_mtime`: compare timestamps at the precision available on each
/// side.
///
/// The first 16 characters must match. When both values are precise (seconds
/// present and non-zero) the first 19 characters are compared exactly;
/// otherwise the minute match is enough and the caller may record the more
/// precise timestamp without forcing a fetch.
pub fn same_mtime(existing: &str, listed: &str) -> bool {
    if !same_minute(existing, listed) {
        return false;
    }
    if is_precise_mtime(existing) && is_precise_mtime(listed) {
        return existing.as_bytes()[..19] == listed.as_bytes()[..19];
    }
    true
}

/// Legacy `_identity_changed`: does a listing entry differ from a row?
///
/// Size mismatch always changes identity. Mtime is compared only when both
/// sides are present (using [`same_mtime`]); a missing value on either side
/// does not by itself force a fetch. Pending lazy entries deliberately have no
/// content hash, so matching size/mtime keeps them unchanged. Cached entries
/// without a blob hash always require a fetch.
pub fn identity_changed(existing: &ManifestEntry, listed: &RemoteListingEntry) -> bool {
    if existing.size != listed.size {
        return true;
    }
    if let (Some(existing_mtime), Some(listed_mtime)) = (&existing.mtime, &listed.mtime) {
        if !same_mtime(existing_mtime, listed_mtime) {
            return true;
        }
    }
    if existing.fetch_state == FetchState::Pending {
        return false;
    }
    existing.last_blob_hash.is_none()
}

fn diff_entries<'a>(
    existing: impl IntoIterator<Item = &'a ManifestEntry>,
    listing: &[RemoteListingEntry],
) -> ManifestDiff {
    let mut by_name: BTreeMap<&str, &ManifestEntry> = BTreeMap::new();
    for entry in existing {
        by_name.entry(entry.name.as_str()).or_insert(entry);
    }

    // BTreeMap gives deterministic name order; entry().or_insert keeps the
    // first occurrence of duplicate listing names, matching legacy dedup.
    let mut listed: BTreeMap<&str, &RemoteListingEntry> = BTreeMap::new();
    for entry in listing {
        listed.entry(entry.name.as_str()).or_insert(entry);
    }

    let mut diff = ManifestDiff::default();
    for (name, listed_entry) in &listed {
        match by_name.get(name) {
            Some(previous) => {
                if previous.missing_since.is_some() {
                    diff.returned.push((*listed_entry).clone());
                }
                if identity_changed(previous, listed_entry) {
                    diff.changed.push((*listed_entry).clone());
                } else {
                    diff.unchanged.push((*listed_entry).clone());
                }
            }
            None => diff.new.push((*listed_entry).clone()),
        }
    }
    for (name, previous) in &by_name {
        if !listed.contains_key(name) {
            diff.missing.push((*previous).clone());
        }
    }
    diff
}

/// Pure manifest diff for one endpoint/directory.
///
/// `existing` must already be scoped to one endpoint and normalized directory
/// (as returned by [`ManifestStore::load`]); use [`diff_manifest_scoped`] when
/// starting from a mixed slice. Classification lists are sorted by name;
/// duplicate listing names keep the first occurrence.
pub fn diff_manifest(existing: &[ManifestEntry], listing: &[RemoteListingEntry]) -> ManifestDiff {
    diff_entries(existing.iter(), listing)
}

/// Pure manifest diff filtered to one endpoint id and normalized path.
///
/// `path` is expected to be normalized (for example with
/// [`normalize_remote_path`]); entries from other endpoints or paths never
/// appear in `new`, `changed`, `unchanged`, `missing` or `returned`.
pub fn diff_manifest_scoped(
    endpoint_id: &str,
    path: &str,
    existing: &[ManifestEntry],
    listing: &[RemoteListingEntry],
) -> ManifestDiff {
    diff_entries(
        existing
            .iter()
            .filter(|entry| entry.endpoint_id == endpoint_id && entry.path == path),
        listing,
    )
}

// ---------------------------------------------------------------------------
// Connection-level persistence helpers
// ---------------------------------------------------------------------------

struct RawManifestRow {
    endpoint_id: String,
    path: String,
    name: String,
    size: Option<i64>,
    mtime: Option<String>,
    last_blob_hash: Option<String>,
    first_seen_at: Option<String>,
    last_seen_at: Option<String>,
    missing_since: Option<String>,
    fetch_state: String,
}

fn read_raw_manifest_row(row: &Row<'_>) -> rusqlite::Result<RawManifestRow> {
    Ok(RawManifestRow {
        endpoint_id: row.get(0)?,
        path: row.get(1)?,
        name: row.get(2)?,
        size: row.get(3)?,
        mtime: row.get(4)?,
        last_blob_hash: row.get(5)?,
        first_seen_at: row.get(6)?,
        last_seen_at: row.get(7)?,
        missing_since: row.get(8)?,
        fetch_state: row.get(9)?,
    })
}

impl RawManifestRow {
    fn into_entry(self) -> Result<ManifestEntry, ManifestError> {
        let fetch_state = FetchState::parse(&self.fetch_state).ok_or_else(|| {
            ManifestError::InvalidFetchState {
                endpoint_id: self.endpoint_id.clone(),
                path: self.path.clone(),
                name: self.name.clone(),
                value: self.fetch_state.clone(),
            }
        })?;
        Ok(ManifestEntry {
            endpoint_id: self.endpoint_id,
            path: self.path,
            name: self.name,
            size: self.size,
            mtime: self.mtime,
            last_blob_hash: self.last_blob_hash,
            first_seen_at: self.first_seen_at,
            last_seen_at: self.last_seen_at,
            missing_since: self.missing_since,
            fetch_state,
        })
    }
}

const MANIFEST_COLUMNS: &str = "endpoint_id, path, name, size, mtime, last_blob_hash, \
                                first_seen_at, last_seen_at, missing_since, fetch_state";

fn load_entries_normalized(
    connection: &Connection,
    endpoint_id: &str,
    directory: &str,
) -> Result<PathManifest, ManifestError> {
    let sql = format!(
        "SELECT {MANIFEST_COLUMNS} FROM remote_entry \
         WHERE endpoint_id = ?1 AND path = ?2 ORDER BY name"
    );
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map(params![endpoint_id, directory], read_raw_manifest_row)?;
    let mut entries = PathManifest::new();
    for row in rows {
        let entry = row?.into_entry()?;
        entries.insert(entry.name.clone(), entry);
    }
    Ok(entries)
}

fn load_entry_normalized(
    connection: &Connection,
    endpoint_id: &str,
    directory: &str,
    name: &str,
) -> Result<ManifestEntry, ManifestError> {
    let sql = format!(
        "SELECT {MANIFEST_COLUMNS} FROM remote_entry \
         WHERE endpoint_id = ?1 AND path = ?2 AND name = ?3"
    );
    let raw = connection
        .query_row(
            &sql,
            params![endpoint_id, directory, name],
            read_raw_manifest_row,
        )
        .optional()?
        .ok_or_else(|| ManifestError::EntryNotFound {
            endpoint_id: endpoint_id.to_owned(),
            path: directory.to_owned(),
            name: name.to_owned(),
        })?;
    raw.into_entry()
}

/// Load all `remote_entry` rows for one endpoint/path, keyed by name.
pub fn load_entries(
    connection: &Connection,
    endpoint_id: &str,
    path: &str,
) -> Result<PathManifest, ManifestError> {
    let directory = normalize_remote_path(path)?;
    load_entries_normalized(connection, endpoint_id, &directory)
}

/// Load all `remote_entry` rows for one endpoint across all paths.
pub fn load_all_entries(
    connection: &Connection,
    endpoint_id: &str,
) -> Result<EndpointManifest, ManifestError> {
    let sql = format!(
        "SELECT {MANIFEST_COLUMNS} FROM remote_entry \
         WHERE endpoint_id = ?1 ORDER BY path, name"
    );
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map(params![endpoint_id], read_raw_manifest_row)?;
    let mut manifests: EndpointManifest = EndpointManifest::new();
    for row in rows {
        let entry = row?.into_entry()?;
        manifests
            .entry(entry.path.clone())
            .or_default()
            .insert(entry.name.clone(), entry);
    }
    Ok(manifests)
}

fn record_entry_normalized(
    connection: &Connection,
    endpoint_id: &str,
    directory: &str,
    entry: &RemoteListingEntry,
    blob_hash: Option<&str>,
    observed_at: &str,
    fetch_state: FetchState,
) -> Result<(), ManifestError> {
    validate_remote_name(&entry.name)?;
    connection.execute(
        "INSERT INTO remote_entry(\
            endpoint_id, path, name, size, mtime, first_seen_at, \
            last_seen_at, last_blob_hash, missing_since, fetch_state\
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, ?9) \
         ON CONFLICT(endpoint_id, path, name) DO UPDATE SET \
            size = excluded.size, \
            mtime = excluded.mtime, \
            last_seen_at = excluded.last_seen_at, \
            last_blob_hash = excluded.last_blob_hash, \
            missing_since = NULL, \
            fetch_state = excluded.fetch_state",
        params![
            endpoint_id,
            directory,
            entry.name,
            entry.size,
            entry.mtime,
            observed_at,
            observed_at,
            blob_hash,
            fetch_state.as_str(),
        ],
    )?;
    Ok(())
}

/// Insert or update one entry according to legacy `ManifestStore.record`.
///
/// On insert, `first_seen_at = last_seen_at = observed_at`. On conflict,
/// `first_seen_at` is preserved while `size`, `mtime`, `last_seen_at`,
/// `last_blob_hash` (exactly `blob_hash`, including `None`), `missing_since`
/// (cleared) and `fetch_state` are updated. `observed_at` must already be in
/// the desired timestamp format (see [`format_timestamp`]).
pub fn record_entry(
    connection: &Connection,
    endpoint_id: &str,
    path: &str,
    entry: &RemoteListingEntry,
    blob_hash: Option<&str>,
    observed_at: &str,
    fetch_state: FetchState,
) -> Result<(), ManifestError> {
    let directory = normalize_remote_path(path)?;
    record_entry_normalized(
        connection,
        endpoint_id,
        &directory,
        entry,
        blob_hash,
        observed_at,
        fetch_state,
    )
}

fn mark_missing_normalized(
    connection: &Connection,
    endpoint_id: &str,
    directory: &str,
    entries: &[ManifestEntry],
    observed_at: &str,
) -> Result<usize, ManifestError> {
    let mut updated = 0usize;
    for entry in entries {
        validate_remote_name(&entry.name)?;
        updated += connection.execute(
            "UPDATE remote_entry SET missing_since = COALESCE(missing_since, ?1) \
             WHERE endpoint_id = ?2 AND path = ?3 AND name = ?4",
            params![observed_at, endpoint_id, directory, entry.name],
        )?;
    }
    Ok(updated)
}

/// Mark rows missing, retaining them and preserving the first `missing_since`.
///
/// `last_seen_at`, `last_blob_hash` and `fetch_state` are left untouched,
/// matching legacy `ManifestStore.mark_missing`.
pub fn mark_missing(
    connection: &Connection,
    endpoint_id: &str,
    path: &str,
    entries: &[ManifestEntry],
    observed_at: &str,
) -> Result<usize, ManifestError> {
    let directory = normalize_remote_path(path)?;
    mark_missing_normalized(connection, endpoint_id, &directory, entries, observed_at)
}

fn mark_cached_normalized(
    connection: &Connection,
    endpoint_id: &str,
    directory: &str,
    name: &str,
    blob_hash: &str,
    observed_at: &str,
) -> Result<bool, ManifestError> {
    validate_remote_name(name)?;
    let updated = connection.execute(
        "UPDATE remote_entry SET last_blob_hash = ?1, fetch_state = 'cached', \
         last_seen_at = ?2, missing_since = NULL \
         WHERE endpoint_id = ?3 AND path = ?4 AND name = ?5",
        params![blob_hash, observed_at, endpoint_id, directory, name],
    )?;
    Ok(updated > 0)
}

/// Mark an entry cached with its fetched blob hash.
///
/// Updates `last_blob_hash`, sets `fetch_state='cached'`, records
/// `last_seen_at` and clears `missing_since`. Returns `false` when no matching
/// row exists.
pub fn mark_cached(
    connection: &Connection,
    endpoint_id: &str,
    path: &str,
    name: &str,
    blob_hash: &str,
    observed_at: &str,
) -> Result<bool, ManifestError> {
    let directory = normalize_remote_path(path)?;
    mark_cached_normalized(
        connection,
        endpoint_id,
        &directory,
        name,
        blob_hash,
        observed_at,
    )
}

fn set_fetch_state_normalized(
    connection: &Connection,
    endpoint_id: &str,
    directory: &str,
    name: &str,
    state: FetchState,
) -> Result<bool, ManifestError> {
    validate_remote_name(name)?;
    let updated = connection.execute(
        "UPDATE remote_entry SET fetch_state = ?1 \
         WHERE endpoint_id = ?2 AND path = ?3 AND name = ?4",
        params![state.as_str(), endpoint_id, directory, name],
    )?;
    Ok(updated > 0)
}

/// Set only an entry's `fetch_state`. Returns `false` when no row matches.
pub fn set_fetch_state(
    connection: &Connection,
    endpoint_id: &str,
    path: &str,
    name: &str,
    state: FetchState,
) -> Result<bool, ManifestError> {
    let directory = normalize_remote_path(path)?;
    set_fetch_state_normalized(connection, endpoint_id, &directory, name, state)
}

// ---------------------------------------------------------------------------
// Short-lived store handle
// ---------------------------------------------------------------------------

/// Manifest store bound to one remote endpoint and a [`MirkoDb`] handle.
///
/// The store does not hold a SQLite connection: each operation opens a
/// short-lived connection from `MirkoDb::connect()`. Mutating multi-row
/// operations run in an immediate transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestStore {
    db: MirkoDb,
    endpoint_id: String,
}

impl ManifestStore {
    /// Create a manifest store for one remote endpoint.
    pub fn new(db: MirkoDb, endpoint_id: impl Into<String>) -> Self {
        Self {
            db,
            endpoint_id: endpoint_id.into(),
        }
    }

    /// Bound endpoint identifier.
    pub fn endpoint_id(&self) -> &str {
        &self.endpoint_id
    }

    /// Underlying database handle.
    pub fn db(&self) -> &MirkoDb {
        &self.db
    }

    /// Load all rows for `path` (including retained missing rows), keyed by
    /// name.
    pub fn load(&self, path: &str) -> Result<PathManifest, ManifestError> {
        let directory = normalize_remote_path(path)?;
        let connection = self.db.connect()?;
        load_entries_normalized(&connection, &self.endpoint_id, &directory)
    }

    /// Load all rows for this endpoint across every path.
    pub fn load_all(&self) -> Result<EndpointManifest, ManifestError> {
        let connection = self.db.connect()?;
        load_all_entries(&connection, &self.endpoint_id)
    }

    /// Diff a listing against the stored rows for `path` without writing.
    pub fn diff(
        &self,
        path: &str,
        listing: &[RemoteListingEntry],
    ) -> Result<ManifestDiff, ManifestError> {
        let existing = self.load(path)?;
        Ok(diff_entries(existing.values(), listing))
    }

    /// Apply a full directory listing atomically.
    ///
    /// Missing rows are marked missing first (retaining them and their
    /// original `missing_since`). New/changed entries are recorded with
    /// [`ApplyListingOptions::fetch_state`] and a cleared blob hash. Unchanged
    /// entries preserve their `fetch_state` and `last_blob_hash` while
    /// updating `last_seen_at`/`mtime` and clearing `missing_since`. Any error
    /// rolls back the whole listing.
    pub fn apply_listing(
        &self,
        path: &str,
        listing: &[RemoteListingEntry],
        observed_at: DateTime<Utc>,
        options: ApplyListingOptions,
    ) -> Result<ApplyListingResult, ManifestError> {
        let directory = normalize_remote_path(path)?;
        let timestamp = format_timestamp(observed_at);
        let mut connection = self.db.connect()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let existing = load_entries_normalized(&transaction, &self.endpoint_id, &directory)?;
        let diff = diff_entries(existing.values(), listing);

        mark_missing_normalized(
            &transaction,
            &self.endpoint_id,
            &directory,
            &diff.missing,
            &timestamp,
        )?;

        for entry in &diff.new {
            record_entry_normalized(
                &transaction,
                &self.endpoint_id,
                &directory,
                entry,
                None,
                &timestamp,
                options.fetch_state,
            )?;
        }
        for entry in &diff.changed {
            record_entry_normalized(
                &transaction,
                &self.endpoint_id,
                &directory,
                entry,
                None,
                &timestamp,
                options.fetch_state,
            )?;
        }
        for entry in &diff.unchanged {
            let previous =
                existing
                    .get(&entry.name)
                    .ok_or_else(|| ManifestError::EntryNotFound {
                        endpoint_id: self.endpoint_id.clone(),
                        path: directory.clone(),
                        name: entry.name.clone(),
                    })?;
            record_entry_normalized(
                &transaction,
                &self.endpoint_id,
                &directory,
                entry,
                previous.last_blob_hash.as_deref(),
                &timestamp,
                previous.fetch_state,
            )?;
        }

        let entries = load_entries_normalized(&transaction, &self.endpoint_id, &directory)?;
        transaction.commit()?;
        Ok(ApplyListingResult { diff, entries })
    }

    /// Record or update one entry atomically (legacy `record`).
    ///
    /// Returns the stored row (including the preserved `first_seen_at`).
    pub fn record(
        &self,
        path: &str,
        entry: &RemoteListingEntry,
        blob_hash: Option<&str>,
        observed_at: DateTime<Utc>,
        fetch_state: FetchState,
    ) -> Result<ManifestEntry, ManifestError> {
        let directory = normalize_remote_path(path)?;
        let timestamp = format_timestamp(observed_at);
        let mut connection = self.db.connect()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        record_entry_normalized(
            &transaction,
            &self.endpoint_id,
            &directory,
            entry,
            blob_hash,
            &timestamp,
            fetch_state,
        )?;
        let stored =
            load_entry_normalized(&transaction, &self.endpoint_id, &directory, &entry.name)?;
        transaction.commit()?;
        Ok(stored)
    }

    /// Mark the supplied current entries missing in one short transaction.
    pub fn mark_missing(
        &self,
        path: &str,
        entries: &[ManifestEntry],
        observed_at: DateTime<Utc>,
    ) -> Result<usize, ManifestError> {
        let directory = normalize_remote_path(path)?;
        let timestamp = format_timestamp(observed_at);
        let mut connection = self.db.connect()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let updated = mark_missing_normalized(
            &transaction,
            &self.endpoint_id,
            &directory,
            entries,
            &timestamp,
        )?;
        transaction.commit()?;
        Ok(updated)
    }

    /// Mark one entry cached with a fetched blob hash.
    pub fn mark_cached(
        &self,
        path: &str,
        name: &str,
        blob_hash: &str,
        observed_at: DateTime<Utc>,
    ) -> Result<bool, ManifestError> {
        let directory = normalize_remote_path(path)?;
        let timestamp = format_timestamp(observed_at);
        let connection = self.db.connect()?;
        mark_cached_normalized(
            &connection,
            &self.endpoint_id,
            &directory,
            name,
            blob_hash,
            &timestamp,
        )
    }

    /// Update only the `fetch_state` of one entry.
    pub fn set_fetch_state(
        &self,
        path: &str,
        name: &str,
        state: FetchState,
    ) -> Result<bool, ManifestError> {
        let directory = normalize_remote_path(path)?;
        let connection = self.db.connect()?;
        set_fetch_state_normalized(&connection, &self.endpoint_id, &directory, name, state)
    }
}

// ---------------------------------------------------------------------------
// sync_state helpers
// ---------------------------------------------------------------------------

const SYNC_STATE_COLUMNS: &str = "source_kind, endpoint_id, last_attempt_at, last_success_at, \
     last_error, next_due_at, health";

struct RawSyncState {
    source_kind: String,
    endpoint_id: String,
    last_attempt_at: Option<String>,
    last_success_at: Option<String>,
    last_error: Option<String>,
    next_due_at: Option<String>,
    health: String,
}

fn read_raw_sync_state(row: &Row<'_>) -> rusqlite::Result<RawSyncState> {
    Ok(RawSyncState {
        source_kind: row.get(0)?,
        endpoint_id: row.get(1)?,
        last_attempt_at: row.get(2)?,
        last_success_at: row.get(3)?,
        last_error: row.get(4)?,
        next_due_at: row.get(5)?,
        health: row.get(6)?,
    })
}

impl RawSyncState {
    fn into_state(self) -> Result<SyncState, ManifestError> {
        let health =
            SyncHealth::parse(&self.health).ok_or_else(|| ManifestError::InvalidSyncHealth {
                source_kind: self.source_kind.clone(),
                endpoint_id: self.endpoint_id.clone(),
                value: self.health.clone(),
            })?;
        Ok(SyncState {
            source_kind: self.source_kind,
            endpoint_id: self.endpoint_id,
            last_attempt_at: self.last_attempt_at,
            last_success_at: self.last_success_at,
            last_error: self.last_error,
            next_due_at: self.next_due_at,
            health,
        })
    }
}

/// Load one `sync_state` row by primary key `(source_kind, endpoint_id)`.
pub fn load_sync_state(
    connection: &Connection,
    source_kind: &str,
    endpoint_id: &str,
) -> Result<Option<SyncState>, ManifestError> {
    let sql = format!(
        "SELECT {SYNC_STATE_COLUMNS} FROM sync_state \
         WHERE source_kind = ?1 AND endpoint_id = ?2"
    );
    let raw = connection
        .query_row(&sql, params![source_kind, endpoint_id], read_raw_sync_state)
        .optional()?;
    raw.map(RawSyncState::into_state).transpose()
}

/// Insert or fully update one `sync_state` row.
pub fn upsert_sync_state(connection: &Connection, state: &SyncState) -> Result<(), ManifestError> {
    connection.execute(
        "INSERT INTO sync_state(\
            source_kind, endpoint_id, last_attempt_at, last_success_at, \
            last_error, next_due_at, health\
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
         ON CONFLICT(source_kind, endpoint_id) DO UPDATE SET \
            last_attempt_at = excluded.last_attempt_at, \
            last_success_at = excluded.last_success_at, \
            last_error = excluded.last_error, \
            next_due_at = excluded.next_due_at, \
            health = excluded.health",
        params![
            state.source_kind,
            state.endpoint_id,
            state.last_attempt_at,
            state.last_success_at,
            state.last_error,
            state.next_due_at,
            state.health.as_str(),
        ],
    )?;
    Ok(())
}

/// Record one sync attempt with legacy worker semantics.
///
/// `last_attempt_at` is set to `attempted_at`. On success `last_success_at`
/// is updated and `last_error` cleared; on failure `last_success_at` is
/// preserved and `last_error` stored. Health becomes `ok` or `degraded`, and
/// an existing `next_due_at` is preserved.
pub fn record_sync_attempt(
    connection: &Connection,
    source_kind: &str,
    endpoint_id: &str,
    attempted_at: DateTime<Utc>,
    error: Option<&str>,
) -> Result<SyncState, ManifestError> {
    let existing = load_sync_state(connection, source_kind, endpoint_id)?;
    let timestamp = format_timestamp(attempted_at);
    let failed = error.is_some();
    let last_success_at = if failed {
        existing
            .as_ref()
            .and_then(|state| state.last_success_at.clone())
    } else {
        Some(timestamp.clone())
    };
    let next_due_at = existing
        .as_ref()
        .and_then(|state| state.next_due_at.clone());
    let state = SyncState {
        source_kind: source_kind.to_owned(),
        endpoint_id: endpoint_id.to_owned(),
        last_attempt_at: Some(timestamp),
        last_success_at,
        last_error: error.map(str::to_owned),
        next_due_at,
        health: if failed {
            SyncHealth::Degraded
        } else {
            SyncHealth::Ok
        },
    };
    upsert_sync_state(connection, &state)?;
    Ok(state)
}

/// Update `next_due_at` for one `sync_state` row (legacy `set_next_due`).
pub fn set_sync_next_due(
    connection: &Connection,
    source_kind: &str,
    endpoint_id: &str,
    next_due_at: Option<&str>,
) -> Result<bool, ManifestError> {
    let updated = connection.execute(
        "UPDATE sync_state SET next_due_at = ?1 \
         WHERE source_kind = ?2 AND endpoint_id = ?3",
        params![next_due_at, source_kind, endpoint_id],
    )?;
    Ok(updated > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_format_is_utc_millisecond_z() {
        let moment = DateTime::parse_from_rfc3339("2026-10-16T13:00:00.123456Z")
            .expect("timestamp")
            .with_timezone(&Utc);
        assert_eq!(format_timestamp(moment), "2026-10-16T13:00:00.123Z");
    }

    #[test]
    fn same_mtime_precision_rules() {
        assert!(!is_precise_mtime("2026-10-16T14:00:00"));
        assert!(is_precise_mtime("2026-10-16T14:00:01"));
        assert!(same_mtime("2026-10-16T14:00:37", "2026-10-16T14:00:00"));
        assert!(same_mtime("2026-10-16T14:00:00", "2026-10-16T14:00:37"));
        assert!(!same_mtime("2026-10-16T14:00:37", "2026-10-16T14:00:42"));
        assert!(!same_mtime("2026-10-16T14:00:37", "2026-10-16T14:01:37"));
    }

    #[test]
    fn normalize_remote_path_matches_legacy_rules() {
        assert_eq!(normalize_remote_path("").expect("empty"), "");
        assert_eq!(normalize_remote_path(".").expect("dot"), "");
        assert_eq!(
            normalize_remote_path("Inbox\\Drafts/").expect("normalized"),
            "Inbox/Drafts"
        );
        assert_eq!(
            normalize_remote_path("Inbox//./Drafts").expect("normalized"),
            "Inbox/Drafts"
        );
        assert!(normalize_remote_path("/abs").is_err());
        assert!(normalize_remote_path("Inbox/../Drafts").is_err());
        assert!(normalize_remote_path("bad\u{1f}path").is_err());
    }
}
