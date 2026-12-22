//! Legacy per-session Mirko mail settings migration into named central
//! sources (S7-15).
//!
//! Legacy Mirko sessions configured one optional local `mail` block in
//! `meeting.json`:
//!
//! ```json
//! { "mail": { "kind": "mbox", "path": "/host/mail/sa3.mbox" } }
//! ```
//!
//! or `{ "kind": "eml", "eml_dir": "/host/mail/eml-tree" }`. This module
//! migrates that block into a named entry in the supervisor-owned central
//! `mail_sources` table and records the source name in the session's optional
//! root `mail_sources` selection list (S6-02 additive config field).
//!
//! # Determinism, reuse and idempotence
//!
//! * Missing/null/empty legacy `mail` blocks produce no source and no error.
//! * A source whose kind and normalized path exactly match the legacy block
//!   (case-sensitive path comparison) is reused, including when it was
//!   configured manually under a different name. A disabled reused source is
//!   kept disabled and a warning is returned.
//! * Otherwise the source name is deterministic:
//!   `legacy-<sanitized-session-key>-<first-8-hex-of-sha256(kind NUL path)>`,
//!   bounded to [`crate::mail::sources::MAX_SOURCE_NAME_LEN`]. If that name is
//!   already used by an unrelated source, a `-2`, `-3`, ... suffix is appended.
//! * Repeating the migration reuses the source created previously and never
//!   duplicates rows. Store writes happen in the S7-15 source transaction; any
//!   validation/duplicate-path error leaves the store unchanged.
//! * The legacy path is validated lexically but its existence on the host is
//!   not required: a missing/unreadable path is still recorded as a source and
//!   reported as a migration warning, so the scan worker can surface the health
//!   error later. Relative legacy paths are resolved against the supplied
//!   session folder path when one is provided; without one they are skipped
//!   with a warning.
//!
//! # Session config update
//!
//! [`apply_legacy_migration_to_loaded`] returns an updated in-memory
//! [`LoadedConfig`] (merged through S6-02, preserving unknown keys and the
//! legacy `mail` block verbatim) with `mail_sources` set to the migrated source
//! name(s). [`persist_migrated_config`] writes it atomically through
//! [`MeetingFolder::update_config`] (mode 0600, validation before write).
//! [`migrate_legacy_mail_folder`] combines both; with `persist = false` it
//! still migrates the store and returns the candidate config without writing
//! `meeting.json`. On a config-update failure a source created by that call is
//! removed again (central mail is never touched), leaving the old config and
//! store configuration unchanged.
//!
//! Nothing in this module deletes central messages, tags, occurrences or
//! blobs. Removing a source config or deleting a session never prunes central
//! mail.

#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use thiserror::Error;

use crate::config::{merge_config_json, ConfigError, LoadedConfig, MeetingConfig};
use crate::folder::{MeetingFolder, MeetingFolderError};
use crate::mail::blobs::sha256_hex;
use crate::mail::sources::{
    self, add_source, list_sources, normalize_source_path, parse_source_kind, validate_timestamp,
    MailSource, MailSourceError, MailSourceInput, MailSourceKind, MAX_SOURCE_NAME_LEN,
};
use crate::mail::store::CentralMailStore;

/// Typed errors from legacy mail settings migration.
#[derive(Debug, Error)]
pub enum MigrationError {
    #[error(transparent)]
    Source(#[from] MailSourceError),

    #[error(transparent)]
    Config(#[from] ConfigError),

    #[error(transparent)]
    Folder(#[from] MeetingFolderError),
}

/// One central source entry produced/reused by legacy migration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacySourceRef {
    pub name: String,
    pub kind: MailSourceKind,
    pub path: String,
}

impl LegacySourceRef {
    fn from_source(source: &MailSource) -> Self {
        Self {
            name: source.name.clone(),
            kind: source.kind,
            path: source.path.clone(),
        }
    }
}

/// Result of migrating one session's legacy `mail` settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyMigrationOutcome {
    /// Migrated/reused central sources (empty when no legacy mail block or
    /// when the block was skipped with a warning).
    pub sources: Vec<LegacySourceRef>,
    /// True when a non-empty legacy `mail` block was present in the session
    /// config.
    pub legacy_present: bool,
    /// True when an existing same-kind/same-path source was reused.
    pub reused: bool,
    /// Non-fatal migration warnings (missing host path, ignored field,
    /// disabled reused source, relative path without folder, ...).
    pub warnings: Vec<String>,
}

impl LegacyMigrationOutcome {
    /// Names of migrated/reused sources in order.
    pub fn source_names(&self) -> Vec<String> {
        self.sources
            .iter()
            .map(|source| source.name.clone())
            .collect()
    }

    /// The single migrated source name, if any.
    pub fn primary_source_name(&self) -> Option<&str> {
        self.sources.first().map(|source| source.name.as_str())
    }
}

/// Result of migrating a portable meeting folder and optionally persisting its
/// updated `mail_sources` selection.
#[derive(Debug, Clone, PartialEq)]
pub struct FolderLegacyMigration {
    pub migration: LegacyMigrationOutcome,
    /// Updated configuration (persisted on disk when `persisted` is true,
    /// otherwise the in-memory candidate).
    pub config: LoadedConfig,
    pub persisted: bool,
}

struct ExtractedLegacy {
    legacy_present: bool,
    block: Option<LegacyMailBlock>,
    warnings: Vec<String>,
}

impl ExtractedLegacy {
    fn absent() -> Self {
        Self {
            legacy_present: false,
            block: None,
            warnings: Vec::new(),
        }
    }

    fn skipped(legacy_present: bool, warnings: Vec<String>) -> Self {
        Self {
            legacy_present,
            block: None,
            warnings,
        }
    }
}

struct LegacyMailBlock {
    kind: MailSourceKind,
    path: String,
}

/// Migrates a loaded session configuration (no folder path for relative
/// legacy paths).
pub fn migrate_legacy_mail(
    store: &CentralMailStore,
    loaded: &LoadedConfig,
    session_key: &str,
    now: &str,
) -> Result<LegacyMigrationOutcome, MigrationError> {
    migrate_legacy_mail_loaded(store, loaded, session_key, None, now)
}

/// Migrates a loaded session configuration into the central mail store.
///
/// `session_key` is the session slug or meeting id used to derive the
/// deterministic legacy source name. `folder_path` is only used to resolve a
/// relative legacy mail path; absolute paths are unaffected.
pub fn migrate_legacy_mail_loaded(
    store: &CentralMailStore,
    loaded: &LoadedConfig,
    session_key: &str,
    folder_path: Option<&Path>,
    now: &str,
) -> Result<LegacyMigrationOutcome, MigrationError> {
    let extracted = extract_from_config(&loaded.config, folder_path)?;
    migrate_extracted(store, extracted, session_key, now)
}

/// Migrates a typed [`MeetingConfig`] into the central mail store.
pub fn migrate_legacy_mail_config(
    store: &CentralMailStore,
    config: &MeetingConfig,
    session_key: &str,
    folder_path: Option<&Path>,
    now: &str,
) -> Result<LegacyMigrationOutcome, MigrationError> {
    let extracted = extract_from_config(config, folder_path)?;
    migrate_extracted(store, extracted, session_key, now)
}

/// Migrates the legacy `mail` block from raw `meeting.json` JSON.
///
/// This entry point is lenient about other configuration fields so migration
/// can inspect partially migrated/raw session documents without requiring a
/// full S6-02 validation pass.
pub fn migrate_legacy_mail_raw_json(
    store: &CentralMailStore,
    raw: &Value,
    session_key: &str,
    folder_path: Option<&Path>,
    now: &str,
) -> Result<LegacyMigrationOutcome, MigrationError> {
    let extracted = extract_from_raw_json(raw, folder_path)?;
    migrate_extracted(store, extracted, session_key, now)
}

/// Deterministic legacy source name for a kind + normalized path.
///
/// `legacy-<sanitized-session-key>-<first 8 hex chars of sha256(kind "\0"
/// path)>`, truncated to [`MAX_SOURCE_NAME_LEN`].
pub fn derive_legacy_source_name(
    session_key: &str,
    kind: MailSourceKind,
    normalized_path: &str,
) -> String {
    let slug = sanitize_session_key(session_key);
    let hash_input = format!("{}\0{}", kind.as_str(), normalized_path);
    let digest = sha256_hex(hash_input.as_bytes());
    let short_hash = &digest[..8];
    let prefix = "legacy-";
    let suffix_len = 1 + short_hash.len();
    let max_slug = MAX_SOURCE_NAME_LEN.saturating_sub(prefix.len() + suffix_len);
    let slug = truncate_chars(&slug, max_slug);
    format!("{prefix}{slug}-{short_hash}")
}

/// Returns an in-memory copy of `loaded` with `mail_sources` set to the
/// migrated source name(s), preserving unknown keys, unrelated fields and the
/// legacy `mail` block.
///
/// When the outcome has no sources or the selection already matches, the input
/// is returned unchanged.
pub fn apply_legacy_migration_to_loaded(
    loaded: &LoadedConfig,
    outcome: &LegacyMigrationOutcome,
) -> Result<LoadedConfig, MigrationError> {
    if outcome.sources.is_empty() {
        return Ok(loaded.clone());
    }
    let names = outcome.source_names();
    if loaded.config.mail_sources == names {
        return Ok(loaded.clone());
    }
    let mut config = loaded.config.clone();
    config.mail_sources = names;
    let merged = merge_config_json(&loaded.raw_value, &config);
    let validated = MeetingConfig::from_json_value(&merged)?;
    let mut warnings = loaded.warnings.clone();
    for warning in validated.warnings {
        if !warnings.contains(&warning) {
            warnings.push(warning);
        }
    }
    Ok(LoadedConfig {
        config: validated.config,
        raw_value: merged,
        warnings,
    })
}

/// Atomically persists `updated` through [`MeetingFolder::update_config`].
///
/// On validation or write failure the previous `meeting.json` is left
/// unchanged and the error is returned.
pub fn persist_migrated_config(
    folder: &MeetingFolder,
    updated: &LoadedConfig,
) -> Result<LoadedConfig, MigrationError> {
    Ok(folder.update_config(updated)?)
}

/// Migrates a portable meeting folder's legacy `mail` settings and, when
/// `persist` is true, atomically updates `meeting.json` with the resulting
/// `mail_sources` selection.
///
/// The folder is always read from disk; its cached handle snapshot is not
/// modified (callers can [`MeetingFolder::reload`] or reopen). With
/// `persist = false` the store migration still runs and the candidate config
/// is returned in [`FolderLegacyMigration::config`] with `persisted = false`.
/// If applying/persisting the config fails, a source newly created by this
/// call is removed again and the old config remains in place.
pub fn migrate_legacy_mail_folder(
    store: &CentralMailStore,
    folder: &MeetingFolder,
    session_key: &str,
    now: &str,
    persist: bool,
) -> Result<FolderLegacyMigration, MigrationError> {
    let loaded = folder.load_config()?;
    let migration =
        migrate_legacy_mail_loaded(store, &loaded, session_key, Some(folder.root()), now)?;
    let updated = match apply_legacy_migration_to_loaded(&loaded, &migration) {
        Ok(updated) => updated,
        Err(error) => {
            rollback_created_source(store, &migration);
            return Err(error);
        }
    };
    let selection_changed = updated.config.mail_sources != loaded.config.mail_sources;
    if !persist || !selection_changed {
        return Ok(FolderLegacyMigration {
            migration,
            config: updated,
            persisted: false,
        });
    }
    match folder.update_config(&updated) {
        Ok(persisted_config) => Ok(FolderLegacyMigration {
            migration,
            config: persisted_config,
            persisted: true,
        }),
        Err(error) => {
            rollback_created_source(store, &migration);
            Err(error.into())
        }
    }
}

fn rollback_created_source(store: &CentralMailStore, outcome: &LegacyMigrationOutcome) {
    if outcome.reused {
        return;
    }
    if let Some(source) = outcome.sources.first() {
        let _ = sources::remove_source(store, &source.name);
    }
}

fn extract_from_config(
    config: &MeetingConfig,
    folder_path: Option<&Path>,
) -> Result<ExtractedLegacy, MigrationError> {
    let Some(mail) = &config.mail else {
        return Ok(ExtractedLegacy::absent());
    };
    let mut warnings = Vec::new();
    let (kind, raw_path) = match mail.kind.as_str() {
        "mbox" => {
            if mail.eml_dir.is_some() {
                warnings.push("legacy mail.eml_dir ignored for mbox source".to_owned());
            }
            let Some(path) = mail.path.as_deref().filter(|path| !path.trim().is_empty()) else {
                warnings.push("legacy mail block has no path; no source migrated".to_owned());
                return Ok(ExtractedLegacy::skipped(true, warnings));
            };
            (MailSourceKind::Mbox, path)
        }
        "eml" => {
            if mail.path.is_some() {
                warnings.push("legacy mail.path ignored for eml source".to_owned());
            }
            let Some(path) = mail
                .eml_dir
                .as_deref()
                .filter(|path| !path.trim().is_empty())
            else {
                warnings.push("legacy mail block has no eml_dir; no source migrated".to_owned());
                return Ok(ExtractedLegacy::skipped(true, warnings));
            };
            (MailSourceKind::Eml, path)
        }
        other => {
            warnings.push(format!(
                "unsupported legacy mail.kind {other:?}; no source migrated"
            ));
            return Ok(ExtractedLegacy::skipped(true, warnings));
        }
    };
    let Some(path) = resolve_legacy_path(raw_path, folder_path, &mut warnings)? else {
        return Ok(ExtractedLegacy::skipped(true, warnings));
    };
    Ok(ExtractedLegacy {
        legacy_present: true,
        block: Some(LegacyMailBlock { kind, path }),
        warnings,
    })
}

fn extract_from_raw_json(
    raw: &Value,
    folder_path: Option<&Path>,
) -> Result<ExtractedLegacy, MigrationError> {
    let Some(mail_value) = raw.get("mail") else {
        return Ok(ExtractedLegacy::absent());
    };
    if mail_value.is_null() {
        return Ok(ExtractedLegacy::absent());
    }
    let Some(mail) = mail_value.as_object() else {
        return Ok(ExtractedLegacy::skipped(
            true,
            vec!["legacy mail block is not an object; no source migrated".to_owned()],
        ));
    };
    let meaningful = ["kind", "path", "eml_dir"]
        .iter()
        .any(|key| match mail.get(*key) {
            None | Some(Value::Null) => false,
            Some(Value::String(text)) => !text.trim().is_empty(),
            Some(_) => true,
        });
    if !meaningful {
        return Ok(ExtractedLegacy::absent());
    }
    let mut warnings = Vec::new();
    let kind_text = match mail.get("kind") {
        Some(Value::String(text)) => text.trim(),
        Some(Value::Null) | None => "",
        Some(_) => {
            warnings.push("legacy mail.kind is not a string; no source migrated".to_owned());
            return Ok(ExtractedLegacy::skipped(true, warnings));
        }
    };
    if kind_text.is_empty() {
        warnings.push("legacy mail block has no kind; no source migrated".to_owned());
        return Ok(ExtractedLegacy::skipped(true, warnings));
    }
    let kind = match parse_source_kind(kind_text) {
        Ok(MailSourceKind::Mbox) => MailSourceKind::Mbox,
        Ok(MailSourceKind::Eml) => MailSourceKind::Eml,
        Ok(MailSourceKind::Thunderbird) | Err(_) => {
            warnings.push(format!(
                "unsupported legacy mail.kind {kind_text:?}; no source migrated"
            ));
            return Ok(ExtractedLegacy::skipped(true, warnings));
        }
    };
    let (raw_path, ignored_key) = match kind {
        MailSourceKind::Mbox => ("path", "eml_dir"),
        MailSourceKind::Eml => ("eml_dir", "path"),
        MailSourceKind::Thunderbird => unreachable!("filtered above"),
    };
    if has_nonempty_string(mail, ignored_key) {
        warnings.push(format!(
            "legacy mail.{ignored_key} ignored for {} source",
            kind.as_str()
        ));
    }
    let Some(raw_path) = legacy_string_field(mail, raw_path, &mut warnings) else {
        return Ok(ExtractedLegacy::skipped(true, warnings));
    };
    let Some(path) = resolve_legacy_path(&raw_path, folder_path, &mut warnings)? else {
        return Ok(ExtractedLegacy::skipped(true, warnings));
    };
    Ok(ExtractedLegacy {
        legacy_present: true,
        block: Some(LegacyMailBlock { kind, path }),
        warnings,
    })
}

fn has_nonempty_string(map: &Map<String, Value>, key: &str) -> bool {
    matches!(map.get(key), Some(Value::String(text)) if !text.trim().is_empty())
}

fn legacy_string_field(
    mail: &Map<String, Value>,
    key: &str,
    warnings: &mut Vec<String>,
) -> Option<String> {
    match mail.get(key) {
        None | Some(Value::Null) => {
            warnings.push(format!(
                "legacy mail block has no {key}; no source migrated"
            ));
            None
        }
        Some(Value::String(text)) if !text.trim().is_empty() => Some(text.clone()),
        Some(Value::String(_)) => {
            warnings.push(format!("legacy mail.{key} is empty; no source migrated"));
            None
        }
        Some(_) => {
            warnings.push(format!(
                "legacy mail.{key} is not a string; no source migrated"
            ));
            None
        }
    }
}

fn resolve_legacy_path(
    raw_path: &str,
    folder_path: Option<&Path>,
    warnings: &mut Vec<String>,
) -> Result<Option<String>, MigrationError> {
    let candidate = if Path::new(raw_path).is_absolute() {
        raw_path.to_owned()
    } else if let Some(folder) = folder_path {
        let Some(joined) = folder.join(raw_path).to_str().map(str::to_owned) else {
            warnings.push(format!(
                "legacy mail path {raw_path:?} is not valid UTF-8; no source migrated"
            ));
            return Ok(None);
        };
        joined
    } else {
        warnings.push(format!(
            "legacy mail path {raw_path:?} is relative and no session folder path was supplied; no source migrated"
        ));
        return Ok(None);
    };
    Ok(Some(normalize_source_path(&candidate)?))
}

fn migrate_extracted(
    store: &CentralMailStore,
    extracted: ExtractedLegacy,
    session_key: &str,
    now: &str,
) -> Result<LegacyMigrationOutcome, MigrationError> {
    let Some(block) = extracted.block else {
        return Ok(LegacyMigrationOutcome {
            sources: Vec::new(),
            legacy_present: extracted.legacy_present,
            reused: false,
            warnings: extracted.warnings,
        });
    };
    validate_timestamp("updated_at", now)?;
    let existing_sources = list_sources(store)?;
    let mut warnings = extracted.warnings;
    if let Some(existing) = existing_sources
        .iter()
        .find(|source| source.kind == block.kind && source.path == block.path)
    {
        if !existing.enabled {
            warnings.push(format!(
                "existing mail source {:?} is disabled; enable it before session selection",
                existing.name
            ));
        }
        add_host_warning(&block.path, &mut warnings);
        return Ok(LegacyMigrationOutcome {
            sources: vec![LegacySourceRef::from_source(existing)],
            legacy_present: true,
            reused: true,
            warnings,
        });
    }
    let name = unique_legacy_source_name(&existing_sources, session_key, block.kind, &block.path);
    let input = MailSourceInput {
        name,
        kind: block.kind,
        path: block.path.clone(),
        enabled: true,
    };
    let created = add_source(store, &input, now)?;
    add_host_warning(&block.path, &mut warnings);
    Ok(LegacyMigrationOutcome {
        sources: vec![LegacySourceRef::from_source(&created)],
        legacy_present: true,
        reused: false,
        warnings,
    })
}

fn add_host_warning(path: &str, warnings: &mut Vec<String>) {
    match fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => warnings.push(format!(
            "legacy mail source path does not exist on host (scan will report it): {path}"
        )),
        Err(error) => warnings.push(format!(
            "cannot inspect legacy mail source path {path}: {error}"
        )),
    }
}

fn unique_legacy_source_name(
    existing: &[MailSource],
    session_key: &str,
    kind: MailSourceKind,
    path: &str,
) -> String {
    let base = derive_legacy_source_name(session_key, kind, path);
    let names: HashSet<&str> = existing.iter().map(|source| source.name.as_str()).collect();
    if !names.contains(base.as_str()) {
        return base;
    }
    let mut counter = 2u32;
    loop {
        let suffix = format!("-{counter}");
        let max_base = MAX_SOURCE_NAME_LEN.saturating_sub(suffix.len());
        let truncated = truncate_chars(&base, max_base);
        let candidate = format!("{truncated}{suffix}");
        if !names.contains(candidate.as_str()) {
            return candidate;
        }
        counter = counter.saturating_add(1);
    }
}

fn sanitize_session_key(session_key: &str) -> String {
    let mut out = String::new();
    for ch in session_key.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() || matches!(lower, '_' | '-') {
            out.push(lower);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "session".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}
