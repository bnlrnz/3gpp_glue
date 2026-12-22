//! Operator-managed named central mail sources (S7-15).
//!
//! This module is the configuration/CRUD layer over the `mail_sources` table
//! from [`crate::mail::schema`] (S7-14). It is an operator-only domain layer:
//! it never talks to the network, never reads mailbox contents and never
//! writes to mailbox paths. The actual read-only mailbox scanning and central
//! ingestion are owned by S7-16/S7-17; sessions only reference source names
//! (S7-21).
//!
//! # Source model
//!
//! * [`MailSourceKind`] is the shared S6-18 reader kind:
//!   [`Mbox`](MailSourceKind::Mbox) (mbox file or directory tree),
//!   [`Eml`](MailSourceKind::Eml) (single `.eml` file or recursive `.eml`
//!   directory tree) and [`Thunderbird`](MailSourceKind::Thunderbird)
//!   (Thunderbird folder file/tree including `.sbd` children). `eml_dir` /
//!   `eml-tree` spellings are accepted by [`parse_source_kind`] and stored
//!   canonically as `eml`.
//! * `name` is the stable, case-sensitive identity (`PRIMARY KEY`). Names must
//!   match `[A-Za-z0-9_.-]{1,64}` and must not be `.`, `..` or `all`
//!   (case-insensitive reserved word). Renaming is not supported: create a new
//!   source and remove the old one, because occurrences and cursor state are
//!   keyed by source name.
//! * `path` is an absolute local path, normalized lexically (repeated
//!   separators, `.` and internal `..` segments are resolved; traversal above
//!   `/` is rejected) and checked to be control-character-free and bounded in
//!   length. Paths are case-sensitive and are compared without resolving
//!   symlinks. Existence, type and readability are deliberately **not**
//!   checked here: a missing/unreadable mailbox is a scan-health error
//!   reported later by [`record_scan_result`], not a configuration error.
//! * A normalized path may belong to at most one source (regardless of kind);
//!   [`add_source`] and path edits reject duplicates. Adding the same path
//!   under a second name would duplicate ingestion and occurrences, so it is
//!   rejected rather than allowed.
//!
//! # Mutations, timestamps and revisions
//!
//! Every mutation runs in one `BEGIN IMMEDIATE` transaction over
//! [`CentralMailStore::connect_writable`]. Callers inject RFC 3339 timestamps
//! (`now`) so tests and services are deterministic; timestamps are validated.
//! `created_at`/`updated_at`/`config_revision` live on the source row:
//!
//! * `add_source` starts at `config_revision = 1`.
//! * `edit_source` / `set_enabled` bump `config_revision` and set
//!   `updated_at = now` only when the effective configuration changes; a no-op
//!   edit leaves both untouched.
//! * `record_scan_result` updates only `last_scan_at`, `last_success_at` and
//!   `last_error` (bounded, RFC 3339 scan timestamp injected by the caller);
//!   it never changes `config_revision` or `updated_at`. A successful scan
//!   clears `last_error` and sets `last_success_at`; a failed scan preserves
//!   the previous `last_success_at`.
//!
//! # Removal and cursor cleanup policy
//!
//! Removing a source deletes only its `mail_sources` configuration row.
//! Central messages, tags, occurrences and blobs are never deleted, and
//! `mail_source_files` cursor/audit rows are intentionally retained so
//! re-adding the same source name can resume/reconcile from its stored
//! per-file state (S7-16 checks file identity/prefix hashes). Changing a
//! source's `kind` or `path` clears that source's `mail_source_files` rows
//! because those cursors belong to the old mailbox location; archived central
//! mail and occurrences are still retained. Enabling/disabling keeps cursors.
//!
//! # Session selection
//!
//! Sessions reference source names through the optional root
//! `mail_sources` field in `meeting.json` (see [`crate::config`]). An empty
//! list (or no field) means all currently enabled sources, including sources
//! added later. [`resolve_session_sources`] enforces that explicit names exist
//! and are enabled; colleagues/session owners cannot mutate global sources
//! through this module. [`reload_sources`] returns the current ordered source
//! list plus a deterministic configuration fingerprint (`config_revision`)
//! that changes on add/remove/edit/enable but not on scan-result updates.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

use chrono::DateTime;
use rusqlite::{params, Connection, OptionalExtension, Row, TransactionBehavior};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::mail::blobs::sha256_hex;
pub use crate::mail::source::MailSourceKind;
use crate::mail::store::{CentralMailStore, MailStoreError, SourceFileState};

/// Maximum source-name length in bytes/characters.
pub const MAX_SOURCE_NAME_LEN: usize = 64;
/// Maximum normalized source-path length in bytes.
pub const MAX_SOURCE_PATH_BYTES: usize = 4096;
/// Maximum recorded `last_error` length in bytes.
pub const MAX_SOURCE_ERROR_BYTES: usize = 4096;

const SOURCE_COLUMNS: &str = "name, kind, path, enabled, created_at, updated_at, \
    last_scan_at, last_success_at, last_error, config_revision";

/// Typed errors from central mail source configuration operations.
#[derive(Debug, Error)]
pub enum MailSourceError {
    #[error(transparent)]
    Store(#[from] MailStoreError),

    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("invalid mail source {field}: {reason}")]
    Validation {
        field: &'static str,
        reason: &'static str,
    },

    #[error("invalid mail source kind: {kind:?}")]
    InvalidKind { kind: String },

    #[error("invalid timestamp {field}: must be a non-empty RFC 3339 timestamp")]
    InvalidTimestamp { field: &'static str },

    #[error("mail source already exists: {name:?}")]
    DuplicateName { name: String },

    #[error("mail source path {path:?} is already configured on source {existing:?}")]
    DuplicatePath { existing: String, path: String },

    #[error("mail source not found: {name:?}")]
    NotFound { name: String },

    #[error("unknown mail source: {name:?}")]
    UnknownSource { name: String },

    #[error("mail source is disabled: {name:?}")]
    Disabled { name: String },

    #[error("duplicate mail source in session selection: {name:?}")]
    DuplicateSelection { name: String },
}

/// Parse a source-kind spelling into the shared S6-18 [`MailSourceKind`].
///
/// Canonical spellings are `mbox`, `eml` and `thunderbird`; `eml_dir`,
/// `eml-tree`/`eml_tree` and `thunderbird-tree`/`thunderbird_tree` are
/// accepted aliases and normalized to the canonical kind.
pub fn parse_source_kind(value: &str) -> Result<MailSourceKind, MailSourceError> {
    match value.trim().to_ascii_lowercase().as_str() {
        "mbox" => Ok(MailSourceKind::Mbox),
        "eml" | "eml_dir" | "eml-tree" | "eml_tree" => Ok(MailSourceKind::Eml),
        "thunderbird" | "thunderbird-tree" | "thunderbird_tree" => Ok(MailSourceKind::Thunderbird),
        _ => Err(MailSourceError::InvalidKind {
            kind: value.to_owned(),
        }),
    }
}

impl FromStr for MailSourceKind {
    type Err = MailSourceError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        parse_source_kind(value)
    }
}

impl fmt::Display for MailSourceKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Returns true when `name` is a valid, non-reserved mail source name.
///
/// Grammar: `[A-Za-z0-9_.-]{1,64}`. Reserved names: `.`, `..` and `all`
/// (case-insensitive).
pub fn is_valid_source_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_SOURCE_NAME_LEN
        && !name.eq_ignore_ascii_case("all")
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
}

/// Validate a mail source name with a typed error.
pub fn validate_source_name(name: &str) -> Result<(), MailSourceError> {
    if name.is_empty() {
        return Err(MailSourceError::Validation {
            field: "name",
            reason: "must not be empty",
        });
    }
    if name.len() > MAX_SOURCE_NAME_LEN {
        return Err(MailSourceError::Validation {
            field: "name",
            reason: "exceeds maximum length",
        });
    }
    if name.eq_ignore_ascii_case("all") || name == "." || name == ".." {
        return Err(MailSourceError::Validation {
            field: "name",
            reason: "is reserved",
        });
    }
    if !name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
    {
        return Err(MailSourceError::Validation {
            field: "name",
            reason: "must match [A-Za-z0-9_.-]",
        });
    }
    Ok(())
}

/// Validate and lexically normalize an absolute local mailbox path.
///
/// Rejects empty/whitespace-only paths, control characters, non-absolute
/// paths, paths over [`MAX_SOURCE_PATH_BYTES`] and `..` traversal above the
/// filesystem root. Does not touch the filesystem: existence/readability is a
/// scan-time health concern.
pub fn normalize_source_path(path: &str) -> Result<String, MailSourceError> {
    if path.trim().is_empty() {
        return Err(MailSourceError::Validation {
            field: "path",
            reason: "must not be empty",
        });
    }
    if path.len() > MAX_SOURCE_PATH_BYTES {
        return Err(MailSourceError::Validation {
            field: "path",
            reason: "exceeds maximum length",
        });
    }
    if path.chars().any(char::is_control) {
        return Err(MailSourceError::Validation {
            field: "path",
            reason: "must not contain control characters",
        });
    }
    let raw = Path::new(path);
    if !raw.is_absolute() {
        return Err(MailSourceError::Validation {
            field: "path",
            reason: "must be an absolute path",
        });
    }
    let mut normalized = PathBuf::new();
    for component in raw.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    return Err(MailSourceError::Validation {
                        field: "path",
                        reason: "must not traverse above the filesystem root",
                    });
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    let Some(text) = normalized.to_str() else {
        return Err(MailSourceError::Validation {
            field: "path",
            reason: "must be valid UTF-8",
        });
    };
    if text.is_empty() {
        return Err(MailSourceError::Validation {
            field: "path",
            reason: "must not be empty",
        });
    }
    Ok(text.to_owned())
}

/// Validate an RFC 3339 timestamp supplied by the caller.
pub fn validate_timestamp(field: &'static str, value: &str) -> Result<(), MailSourceError> {
    if value.is_empty()
        || value.len() > 64
        || value.contains('\0')
        || DateTime::parse_from_rfc3339(value).is_err()
    {
        return Err(MailSourceError::InvalidTimestamp { field });
    }
    Ok(())
}

/// One configured named central mail source row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailSource {
    pub name: String,
    pub kind: MailSourceKind,
    /// Lexically normalized absolute path (no filesystem access implied).
    pub path: String,
    pub enabled: bool,
    pub created_at: String,
    pub updated_at: String,
    pub last_scan_at: Option<String>,
    pub last_success_at: Option<String>,
    pub last_error: Option<String>,
    pub config_revision: i64,
}

impl MailSource {
    /// Path as a [`PathBuf`].
    pub fn path_buf(&self) -> PathBuf {
        PathBuf::from(&self.path)
    }

    /// Canonical kind spelling stored in the database.
    pub fn kind_str(&self) -> &'static str {
        self.kind.as_str()
    }

    /// True when the last recorded scan did not fail.
    pub fn is_healthy(&self) -> bool {
        self.last_error.is_none()
    }
}

/// Input for adding a named source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailSourceInput {
    pub name: String,
    pub kind: MailSourceKind,
    pub path: String,
    pub enabled: bool,
}

impl MailSourceInput {
    /// Enabled source input; name/path are validated by [`add_source`].
    pub fn new(name: impl Into<String>, kind: MailSourceKind, path: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            kind,
            path: path.into(),
            enabled: true,
        }
    }

    /// Builder toggle for initial enabled state.
    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
}

/// Partial edit of a source's kind, path and/or enabled state.
///
/// The source name is immutable and is not part of this update.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MailSourceUpdate {
    pub kind: Option<MailSourceKind>,
    pub path: Option<String>,
    pub enabled: Option<bool>,
}

impl MailSourceUpdate {
    pub fn kind(mut self, kind: MailSourceKind) -> Self {
        self.kind = Some(kind);
        self
    }

    pub fn path(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }

    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = Some(enabled);
        self
    }
}

/// Result of one scan attempt to record on a source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanResultInput {
    pub success: bool,
    pub error: Option<String>,
}

impl ScanResultInput {
    /// Successful scan: clears `last_error`, sets `last_success_at`.
    pub fn success() -> Self {
        Self {
            success: true,
            error: None,
        }
    }

    /// Failed scan: records a bounded non-empty `last_error` and keeps the
    /// previous `last_success_at`.
    pub fn failure(error: impl Into<String>) -> Self {
        Self {
            success: false,
            error: Some(error.into()),
        }
    }
}

/// Current source configuration snapshot returned by [`reload_sources`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailSourceReload {
    /// Deterministic SHA-256 fingerprint of the current ordered source
    /// configuration (name/kind/path/enabled/per-row revision). Changes on
    /// add/remove/edit/enable, not on scan results.
    pub config_revision: String,
    /// Sources ordered by name ascending.
    pub sources: Vec<MailSource>,
}

struct RawSourceRow {
    name: String,
    kind: String,
    path: String,
    enabled: i64,
    created_at: String,
    updated_at: String,
    last_scan_at: Option<String>,
    last_success_at: Option<String>,
    last_error: Option<String>,
    config_revision: i64,
}

impl RawSourceRow {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            name: row.get(0)?,
            kind: row.get(1)?,
            path: row.get(2)?,
            enabled: row.get(3)?,
            created_at: row.get(4)?,
            updated_at: row.get(5)?,
            last_scan_at: row.get(6)?,
            last_success_at: row.get(7)?,
            last_error: row.get(8)?,
            config_revision: row.get(9)?,
        })
    }

    fn into_source(self) -> Result<MailSource, MailSourceError> {
        let kind = parse_source_kind(&self.kind)?;
        let enabled = match self.enabled {
            0 => false,
            1 => true,
            _ => {
                return Err(MailSourceError::Validation {
                    field: "enabled",
                    reason: "stored value is not 0 or 1",
                });
            }
        };
        Ok(MailSource {
            name: self.name,
            kind,
            path: self.path,
            enabled,
            created_at: self.created_at,
            updated_at: self.updated_at,
            last_scan_at: self.last_scan_at,
            last_success_at: self.last_success_at,
            last_error: self.last_error,
            config_revision: self.config_revision,
        })
    }
}

/// Adds a named source in one transaction.
///
/// Rejects duplicate names and duplicate normalized paths. The path is not
/// checked for existence/readability.
pub fn add_source(
    store: &CentralMailStore,
    input: &MailSourceInput,
    now: &str,
) -> Result<MailSource, MailSourceError> {
    validate_source_name(&input.name)?;
    let path = normalize_source_path(&input.path)?;
    validate_timestamp("created_at", now)?;
    let mut conn = store.connect_writable()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

    if source_exists(&tx, &input.name)? {
        return Err(MailSourceError::DuplicateName {
            name: input.name.clone(),
        });
    }
    if let Some(existing) = path_owner(&tx, &path, None)? {
        return Err(MailSourceError::DuplicatePath { existing, path });
    }

    tx.execute(
        "INSERT INTO mail_sources (
            name, kind, path, enabled, created_at, updated_at,
            last_scan_at, last_success_at, last_error, config_revision
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, NULL, NULL, 1)",
        params![
            input.name,
            input.kind.as_str(),
            path,
            if input.enabled { 1i64 } else { 0i64 },
            now,
            now,
        ],
    )?;
    tx.commit()?;
    Ok(MailSource {
        name: input.name.clone(),
        kind: input.kind,
        path,
        enabled: input.enabled,
        created_at: now.to_owned(),
        updated_at: now.to_owned(),
        last_scan_at: None,
        last_success_at: None,
        last_error: None,
        config_revision: 1,
    })
}

/// Gets one source by name, or `None` if absent.
pub fn get_source(
    store: &CentralMailStore,
    name: &str,
) -> Result<Option<MailSource>, MailSourceError> {
    let conn = store.connect_read_only()?;
    let raw = conn
        .query_row(
            &format!("SELECT {SOURCE_COLUMNS} FROM mail_sources WHERE name = ?1"),
            params![name],
            RawSourceRow::from_row,
        )
        .optional()?;
    raw.map(RawSourceRow::into_source).transpose()
}

/// Lists all sources ordered by name ascending.
pub fn list_sources(store: &CentralMailStore) -> Result<Vec<MailSource>, MailSourceError> {
    let conn = store.connect_read_only()?;
    let mut statement = conn.prepare(&format!(
        "SELECT {SOURCE_COLUMNS} FROM mail_sources ORDER BY name ASC"
    ))?;
    let rows = statement.query_map([], RawSourceRow::from_row)?;
    let mut sources = Vec::new();
    for row in rows {
        sources.push(row?.into_source()?);
    }
    Ok(sources)
}

/// Lists only enabled sources ordered by name ascending.
pub fn list_enabled_sources(store: &CentralMailStore) -> Result<Vec<MailSource>, MailSourceError> {
    Ok(list_sources(store)?
        .into_iter()
        .filter(|source| source.enabled)
        .collect())
}

/// Lists source names ordered by name ascending.
pub fn list_source_names(store: &CentralMailStore) -> Result<Vec<String>, MailSourceError> {
    Ok(list_sources(store)?
        .into_iter()
        .map(|source| source.name)
        .collect())
}

/// Lists `(name, path)` pairs ordered by name ascending.
pub fn list_source_paths(
    store: &CentralMailStore,
) -> Result<Vec<(String, PathBuf)>, MailSourceError> {
    Ok(list_sources(store)?
        .into_iter()
        .map(|source| {
            let path = source.path_buf();
            (source.name, path)
        })
        .collect())
}

/// Edits kind/path/enabled of an existing source.
///
/// Name is immutable. A no-op update returns the existing row without
/// changing `updated_at` or `config_revision`. A real change bumps
/// `config_revision`, sets `updated_at = now`, and (when kind or path changes)
/// clears the source's `mail_source_files` cursor rows without touching
/// central messages/occurrences/blobs.
pub fn edit_source(
    store: &CentralMailStore,
    name: &str,
    update: &MailSourceUpdate,
    now: &str,
) -> Result<MailSource, MailSourceError> {
    validate_source_name(name)?;
    validate_timestamp("updated_at", now)?;
    let requested_path = match &update.path {
        Some(path) => Some(normalize_source_path(path)?),
        None => None,
    };
    let mut conn = store.connect_writable()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let existing = fetch_source_in_tx(&tx, name)?.ok_or_else(|| MailSourceError::NotFound {
        name: name.to_owned(),
    })?;

    let new_kind = update.kind.unwrap_or(existing.kind);
    let new_path = requested_path.unwrap_or_else(|| existing.path.clone());
    let new_enabled = update.enabled.unwrap_or(existing.enabled);
    let kind_changed = new_kind != existing.kind;
    let path_changed = new_path != existing.path;
    let enabled_changed = new_enabled != existing.enabled;

    if !kind_changed && !path_changed && !enabled_changed {
        tx.commit()?;
        return Ok(existing);
    }
    if path_changed {
        if let Some(owner) = path_owner(&tx, &new_path, Some(name))? {
            return Err(MailSourceError::DuplicatePath {
                existing: owner,
                path: new_path,
            });
        }
    }
    let config_revision =
        existing
            .config_revision
            .checked_add(1)
            .ok_or(MailSourceError::Validation {
                field: "config_revision",
                reason: "overflow",
            })?;
    tx.execute(
        "UPDATE mail_sources
         SET kind = ?1, path = ?2, enabled = ?3, updated_at = ?4, config_revision = ?5
         WHERE name = ?6",
        params![
            new_kind.as_str(),
            new_path,
            if new_enabled { 1i64 } else { 0i64 },
            now,
            config_revision,
            name,
        ],
    )?;
    if kind_changed || path_changed {
        tx.execute(
            "DELETE FROM mail_source_files WHERE source_name = ?1",
            params![name],
        )?;
    }
    tx.commit()?;
    Ok(MailSource {
        name: existing.name,
        kind: new_kind,
        path: new_path,
        enabled: new_enabled,
        created_at: existing.created_at,
        updated_at: now.to_owned(),
        last_scan_at: existing.last_scan_at,
        last_success_at: existing.last_success_at,
        last_error: existing.last_error,
        config_revision,
    })
}

/// Enables or disables a source, bumping the revision only when it changes.
pub fn set_enabled(
    store: &CentralMailStore,
    name: &str,
    enabled: bool,
    now: &str,
) -> Result<MailSource, MailSourceError> {
    edit_source(
        store,
        name,
        &MailSourceUpdate {
            enabled: Some(enabled),
            ..MailSourceUpdate::default()
        },
        now,
    )
}

/// Removes a source configuration row.
///
/// Central messages, tags, occurrences, blobs and `mail_source_files` cursor
/// audit rows are retained (see module docs). Returns the removed row.
pub fn remove_source(store: &CentralMailStore, name: &str) -> Result<MailSource, MailSourceError> {
    validate_source_name(name)?;
    let mut conn = store.connect_writable()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let existing = fetch_source_in_tx(&tx, name)?.ok_or_else(|| MailSourceError::NotFound {
        name: name.to_owned(),
    })?;
    tx.execute("DELETE FROM mail_sources WHERE name = ?1", params![name])?;
    tx.commit()?;
    Ok(existing)
}

/// Records the outcome of one scan attempt.
///
/// `now` is the RFC 3339 scan timestamp. Success sets `last_scan_at` and
/// `last_success_at` to `now` and clears `last_error`. Failure sets
/// `last_scan_at` to `now`, requires a bounded non-empty error message and
/// preserves any previous `last_success_at`. Config revision and `updated_at`
/// are unchanged.
pub fn record_scan_result(
    store: &CentralMailStore,
    name: &str,
    result: &ScanResultInput,
    now: &str,
) -> Result<MailSource, MailSourceError> {
    validate_source_name(name)?;
    validate_timestamp("last_scan_at", now)?;
    let mut conn = store.connect_writable()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let existing = fetch_source_in_tx(&tx, name)?.ok_or_else(|| MailSourceError::NotFound {
        name: name.to_owned(),
    })?;

    let (last_success_at, last_error) = if result.success {
        (Some(now.to_owned()), None)
    } else {
        let error = result.error.as_deref().map(str::trim).unwrap_or("");
        if error.is_empty() {
            return Err(MailSourceError::Validation {
                field: "last_error",
                reason: "must not be empty for a failed scan",
            });
        }
        if error.len() > MAX_SOURCE_ERROR_BYTES {
            return Err(MailSourceError::Validation {
                field: "last_error",
                reason: "exceeds maximum length",
            });
        }
        if error.contains('\0') {
            return Err(MailSourceError::Validation {
                field: "last_error",
                reason: "must not contain NUL",
            });
        }
        (existing.last_success_at.clone(), Some(error.to_owned()))
    };

    tx.execute(
        "UPDATE mail_sources
         SET last_scan_at = ?1, last_success_at = ?2, last_error = ?3
         WHERE name = ?4",
        params![now, last_success_at, last_error, name],
    )?;
    tx.commit()?;
    Ok(MailSource {
        last_scan_at: Some(now.to_owned()),
        last_success_at,
        last_error,
        ..existing
    })
}

/// Reloads the current source configuration and its deterministic revision
/// fingerprint. Ordered by name ascending.
pub fn reload_sources(store: &CentralMailStore) -> Result<MailSourceReload, MailSourceError> {
    let sources = list_sources(store)?;
    let mut canonical = String::new();
    for source in &sources {
        canonical.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\n",
            source.name,
            source.kind.as_str(),
            source.path,
            if source.enabled { '1' } else { '0' },
            source.config_revision,
        ));
    }
    let config_revision = sha256_hex(canonical.as_bytes());
    Ok(MailSourceReload {
        config_revision,
        sources,
    })
}

/// Resolves a session's source selection against the current configuration.
///
/// * An empty `selection` means all enabled sources ordered by name
///   (including sources added after the session was configured).
/// * A non-empty selection is returned in the given order; every name must be
///   valid, exist, be enabled and appear only once.
pub fn resolve_session_sources(
    store: &CentralMailStore,
    selection: &[String],
) -> Result<Vec<MailSource>, MailSourceError> {
    if selection.is_empty() {
        return list_enabled_sources(store);
    }
    let all = list_sources(store)?;
    let by_name: BTreeMap<&str, &MailSource> = all
        .iter()
        .map(|source| (source.name.as_str(), source))
        .collect();
    let mut seen = BTreeSet::new();
    let mut resolved = Vec::with_capacity(selection.len());
    for name in selection {
        validate_source_name(name)?;
        if !seen.insert(name.as_str()) {
            return Err(MailSourceError::DuplicateSelection { name: name.clone() });
        }
        let Some(source) = by_name.get(name.as_str()) else {
            return Err(MailSourceError::UnknownSource { name: name.clone() });
        };
        if !source.enabled {
            return Err(MailSourceError::Disabled { name: name.clone() });
        }
        resolved.push((*source).clone());
    }
    Ok(resolved)
}

/// Like [`resolve_session_sources`], with `None` treated as an empty
/// selection ("all enabled sources").
pub fn resolve_session_sources_opt(
    store: &CentralMailStore,
    selection: Option<&[String]>,
) -> Result<Vec<MailSource>, MailSourceError> {
    match selection {
        Some(selection) => resolve_session_sources(store, selection),
        None => resolve_session_sources(store, &[]),
    }
}

/// Looks up one durable per-file cursor/status row via the S7-14 store helper.
pub fn get_source_file_state(
    store: &CentralMailStore,
    source_name: &str,
    file_key: &str,
) -> Result<Option<SourceFileState>, MailSourceError> {
    Ok(store.get_source_file(source_name, file_key)?)
}

/// Lists durable per-file cursor/status rows for a source via the S7-14 store
/// helper.
pub fn list_source_file_states(
    store: &CentralMailStore,
    source_name: &str,
) -> Result<Vec<SourceFileState>, MailSourceError> {
    Ok(store.list_source_files(source_name)?)
}

fn source_exists(conn: &Connection, name: &str) -> Result<bool, MailSourceError> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM mail_sources WHERE name = ?1",
            params![name],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

fn fetch_source_in_tx(
    conn: &Connection,
    name: &str,
) -> Result<Option<MailSource>, MailSourceError> {
    let raw = conn
        .query_row(
            &format!("SELECT {SOURCE_COLUMNS} FROM mail_sources WHERE name = ?1"),
            params![name],
            RawSourceRow::from_row,
        )
        .optional()?;
    raw.map(RawSourceRow::into_source).transpose()
}

fn path_owner(
    conn: &Connection,
    normalized_path: &str,
    except_name: Option<&str>,
) -> Result<Option<String>, MailSourceError> {
    let mut statement = conn.prepare("SELECT name, path FROM mail_sources ORDER BY name ASC")?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (name, stored_path) = row?;
        if except_name == Some(name.as_str()) {
            continue;
        }
        let candidate = normalize_source_path(&stored_path).unwrap_or(stored_path);
        if candidate == normalized_path {
            return Ok(Some(name));
        }
    }
    Ok(None)
}
