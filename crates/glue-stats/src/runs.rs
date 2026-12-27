//! Immutable Stats run/artifact store, deterministic manifests, visible-artifact
//! bundles, pruning and legacy-output import (P4-16a).
//!
//! # Model
//!
//! A run is keyed by `recipe` plus canonical JSON parameters. [`RunSpec`]
//! serializes parameters with recursively sorted object keys and no
//! insignificant whitespace; `run_key` is the lowercase SHA-256 hex digest of
//! the canonical `{"params": ..., "recipe": ...}` object. `run_id` is the
//! same full 64-character hex digest, which is deterministic, collision-free
//! and filesystem-safe. Creating a run whose `run_key` already exists returns
//! the existing run without rewriting its directory or artifacts.
//!
//! While a generated run is active it lives in
//! `<artifacts>/runs/.staging/<run_id>/` with `manifest.json` rewritten
//! atomically after each artifact add. Terminal transitions (`succeeded`,
//! `failed`, `interrupted`) write the final manifest atomically and publish
//! the whole directory with one rename to `<artifacts>/runs/<run_id>/`.
//! Successful publication is followed by one SQLite commit of the run row,
//! artifact rows and event; a failed operation cleans its staging directory
//! and never leaves a partial canonical run directory. [`RunStore::abort_run`]
//! discards an active run (staging + row) and emits one `stats.run.failed`
//! event so callers such as the recipe executor can fail without publishing a
//! partial run and still allow a retry. Orphan staging directories are removed
//! when the store is opened.
//!
//! Artifact bytes live under `<run-dir>/files/<artifact-name>`. The manifest
//! is canonical pretty JSON (sorted keys, two-space indent, trailing LF) with
//! schema version 1 and contains: `schema_version`, `run_id`, `run_key`,
//! `recipe`, `params`, `status`, `origin`, `source`, `created_at`,
//! `finished_at`, `error` and the sorted `artifacts` list. Artifact entries
//! contain `name`, `kind`, `relative_path`, `media_type`, `size_bytes`,
//! `sha256`, `visible` and `sidecar_for`.
//!
//! Status strings are `running`, `succeeded`, `failed`, `interrupted` and
//! `imported`. Timestamps are RFC 3339 UTC with millisecond precision supplied
//! by the caller; this module never reads the system clock. Errors are
//! truncated to 2048 characters in records and to 512 characters in event
//! payloads.
//!
//! # Events
//!
//! Run lifecycle changes append bounded payloads to the Stats control event
//! log (`STATS_SOURCE = "stats"`): `stats.run.created`, `stats.run.completed`,
//! `stats.run.failed`, `stats.run.interrupted`, `stats.run.pruned` and
//! `stats.run.imported`. Payloads carry ids, hashes, counts and bounded
//! recipe/error text, never artifact bytes or sidecar contents.
//!
//! # Legacy import
//!
//! [`RunStore::import_legacy_outputs`] walks a legacy output directory
//! without following symlinks, copies supported regular files (`png`, `gif`,
//! `txt`, `csv`, `json`, `md`, `markdown`) into a new `imported` run and
//! reports other files as skipped (`hidden`, `symlink`, `unsupported_extension`,
//! `non_utf8_path`, `invalid_path`, `not_regular_file`, `too_deep`). The
//! source directory is only read and never modified. `.txt` sidecars are
//! associated with same-stem `.png`/`.gif` images in the same directory
//! (`foo.txt` -> `foo.png`/`foo.gif`, `foo.png.txt` -> `foo.png`).
//! Provenance (`source_label`, canonicalized `source_path`) and a content
//! digest over sorted `(name, sha256)` pairs are recorded in parameters and
//! in the manifest `source` field. Re-importing identical content from the
//! same path and label yields the same `run_key` and returns the existing run
//! without copying files again; changed content or provenance yields a new
//! run.
//!
//! # Pruning
//!
//! [`RunStore::prune_runs`] retains the newest `keep_latest` runs (ordered by
//! `created_at DESC`, insertion order for ties), skips active `running` runs
//! even when older than the cutoff, deletes retained run directories and rows
//! for the rest, tolerates already-missing directories and emits one
//! `stats.run.pruned` event per removed run.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, SecondsFormat, Utc};
use glue_core::db::{self, DbError, MigrationError};
use glue_core::events::{insert_event, EventsError, NewEvent, Severity};
use glue_core::fs::{atomic_write, atomic_write_create_parents, FsError};
use glue_core::ops::OpsError;
use glue_core::sidecar::{Sidecar, SidecarError};
use rusqlite::{params, Connection, OptionalExtension, Row, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use thiserror::Error;
use zip::result::ZipError;

use crate::artifacts::{
    classify_artifact_kind, encode_bundle_zip, resolve_contained_path, sha256_hex,
    sidecar_image_candidates, validate_artifact_name, validate_relative_path, validate_run_id,
    ArtifactAddOutcome, ArtifactKind, ArtifactOptions, ArtifactRecord, BundleContent, BundleEntry,
    BundleRequest, BundleSummary, FILES_DIRNAME, MANIFEST_FILENAME, MANIFEST_SCHEMA_VERSION,
    RUNS_DIRNAME, STAGING_DIRNAME,
};
use crate::control::{ControlError, StatsControlStore, STATS_SOURCE};
use crate::settings::StatsSettings;

/// Recipe used by legacy output directory imports.
pub const LEGACY_IMPORT_RECIPE: &str = "legacy.import";

/// Maximum characters retained in a stored run error string.
pub const MAX_ERROR_CHARS: usize = 2048;

/// Maximum characters of recipe/error/source text included in event payloads.
pub const MAX_EVENT_TEXT_CHARS: usize = 512;

/// Maximum recursion depth while scanning a legacy output directory.
pub const MAX_LEGACY_DEPTH: usize = 64;

/// Lifecycle status of a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Running,
    Succeeded,
    Failed,
    Interrupted,
    Imported,
}

impl RunStatus {
    /// Stable lowercase database/API/manifest spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
            Self::Imported => "imported",
        }
    }

    /// True only while artifacts may still be added.
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Running)
    }

    /// True for published terminal statuses.
    pub const fn is_terminal(self) -> bool {
        !self.is_active()
    }

    /// Parses the stable spelling.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "running" => Ok(Self::Running),
            "succeeded" => Ok(Self::Succeeded),
            "failed" => Ok(Self::Failed),
            "interrupted" => Ok(Self::Interrupted),
            "imported" => Ok(Self::Imported),
            other => Err(format!("unknown run status {other:?}")),
        }
    }
}

impl std::fmt::Display for RunStatus {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// How a run was created.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunOrigin {
    Generated,
    Imported,
}

impl RunOrigin {
    /// Stable lowercase database/API/manifest spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Generated => "generated",
            Self::Imported => "imported",
        }
    }

    /// Parses the stable spelling.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "generated" => Ok(Self::Generated),
            "imported" => Ok(Self::Imported),
            other => Err(format!("unknown run origin {other:?}")),
        }
    }
}

/// Provenance recorded for imported runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportSource {
    /// Caller-supplied or defaulted human-readable source label.
    pub label: String,
    /// Canonicalized source directory path string at import time.
    pub path: String,
}

/// Recipe + canonical parameter model that deterministically derives
/// `run_key` and `run_id`.
#[derive(Debug, Clone, PartialEq)]
pub struct RunSpec {
    recipe: String,
    params: Value,
    params_json: String,
    run_key: String,
}

impl RunSpec {
    /// Creates a spec from a non-empty recipe and a JSON object of parameters.
    ///
    /// Parameter object keys are canonicalized recursively (sorted keys,
    /// compact JSON), independent of the input key order or whitespace.
    pub fn new(recipe: impl Into<String>, params: Value) -> Result<Self, RunError> {
        let recipe = recipe.into();
        if recipe.trim().is_empty() {
            return Err(RunError::InvalidRunSpec {
                reason: "recipe must not be empty".to_owned(),
            });
        }
        if !params.is_object() {
            return Err(RunError::InvalidRunSpec {
                reason: "params must be a JSON object".to_owned(),
            });
        }
        let params_json = canonical_json(&params);
        let payload = json!({
            "params": params.clone(),
            "recipe": recipe.clone(),
        });
        let canonical_payload = canonical_json(&payload);
        let run_key = sha256_hex(canonical_payload.as_bytes());
        Ok(Self {
            recipe,
            params,
            params_json,
            run_key,
        })
    }

    /// Parses parameters from JSON text before canonicalizing.
    pub fn from_json(recipe: impl Into<String>, params_json: &str) -> Result<Self, RunError> {
        let params: Value = serde_json::from_str(params_json)?;
        Self::new(recipe, params)
    }

    /// Recipe name.
    pub fn recipe(&self) -> &str {
        &self.recipe
    }

    /// Canonicalized parameter value.
    pub fn params(&self) -> &Value {
        &self.params
    }

    /// Canonical compact JSON string of the parameters.
    pub fn canonical_params(&self) -> &str {
        &self.params_json
    }

    /// Deterministic SHA-256 hex key over recipe + canonical parameters.
    pub fn run_key(&self) -> &str {
        &self.run_key
    }

    /// Deterministic filesystem-safe run id (the full 64-char SHA-256 hex).
    pub fn run_id(&self) -> &str {
        &self.run_key
    }

    /// Derives a fresh run spec with the same recipe/params but a different
    /// salted run key, used when an explicit forced regeneration must not
    /// reuse an earlier immutable run.
    pub(crate) fn with_salt(&self, salt: &str) -> Self {
        let payload = json!({
            "params": self.params.clone(),
            "recipe": self.recipe.clone(),
            "salt": salt,
        });
        let canonical_payload = canonical_json(&payload);
        let run_key = sha256_hex(canonical_payload.as_bytes());
        Self {
            recipe: self.recipe.clone(),
            params: self.params.clone(),
            params_json: self.params_json.clone(),
            run_key,
        }
    }
}

/// One persisted run (without artifacts).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRecord {
    /// Deterministic filesystem-safe run id (equal to `run_key`).
    pub run_id: String,
    /// SHA-256 hex digest of canonical recipe + parameters.
    pub run_key: String,
    /// Recipe name.
    pub recipe: String,
    /// Canonical parameters object.
    pub params: Value,
    /// Lifecycle status.
    pub status: RunStatus,
    /// Generated or imported.
    pub origin: RunOrigin,
    /// Import provenance for imported runs.
    pub source: Option<ImportSource>,
    /// RFC 3339 UTC creation timestamp.
    pub created_at: String,
    /// RFC 3339 UTC terminal timestamp.
    pub finished_at: Option<String>,
    /// Bounded error text for failed/interrupted runs.
    pub error: Option<String>,
}

impl RunRecord {
    /// Canonical compact JSON string of this run's parameters.
    pub fn params_json(&self) -> String {
        canonical_json(&self.params)
    }
}

/// Result of beginning a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunHandle {
    /// Existing or newly created run row.
    pub run: RunRecord,
    /// True when this call created the run; false when an existing key was
    /// reused without rewriting anything.
    pub created: bool,
}

/// Inspectable run manifest stored at `<run-dir>/manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunManifest {
    /// Manifest schema version (currently 1).
    pub schema_version: u32,
    /// Run identifier.
    pub run_id: String,
    /// Run key.
    pub run_key: String,
    /// Recipe name.
    pub recipe: String,
    /// Canonical parameters object.
    pub params: Value,
    /// Run status.
    pub status: RunStatus,
    /// Run origin.
    pub origin: RunOrigin,
    /// Import provenance, when imported.
    pub source: Option<ImportSource>,
    /// Creation timestamp.
    pub created_at: String,
    /// Terminal timestamp.
    pub finished_at: Option<String>,
    /// Bounded error text.
    pub error: Option<String>,
    /// Artifact entries sorted by `name`.
    pub artifacts: Vec<ArtifactRecord>,
}

impl RunManifest {
    /// Builds a manifest from a run row and its artifacts (sorted by name).
    pub fn from_run(run: &RunRecord, mut artifacts: Vec<ArtifactRecord>) -> Self {
        artifacts.sort_by(|left, right| left.name.cmp(&right.name));
        Self {
            schema_version: MANIFEST_SCHEMA_VERSION,
            run_id: run.run_id.clone(),
            run_key: run.run_key.clone(),
            recipe: run.recipe.clone(),
            params: run.params.clone(),
            status: run.status,
            origin: run.origin,
            source: run.source.clone(),
            created_at: run.created_at.clone(),
            finished_at: run.finished_at.clone(),
            error: run.error.clone(),
            artifacts,
        }
    }

    /// Canonical pretty JSON text with sorted keys and a trailing newline.
    pub fn to_canonical_json(&self) -> Result<String, RunError> {
        let value = serde_json::to_value(self)?;
        Ok(format!("{}\n", canonical_json_pretty(&value)))
    }

    /// Parses and validates manifest JSON text.
    pub fn from_json(text: &str) -> Result<Self, RunError> {
        let manifest: Self = serde_json::from_str(text)?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Validates schema version, ids and artifact paths/names.
    pub fn validate(&self) -> Result<(), RunError> {
        if self.schema_version != MANIFEST_SCHEMA_VERSION {
            return Err(RunError::InvalidManifest {
                run_id: self.run_id.clone(),
                reason: format!("unsupported schema version {}", self.schema_version),
            });
        }
        validate_run_id(&self.run_id)?;
        if self.run_key.is_empty() {
            return Err(RunError::InvalidManifest {
                run_id: self.run_id.clone(),
                reason: "run_key must not be empty".to_owned(),
            });
        }
        if self.recipe.trim().is_empty() {
            return Err(RunError::InvalidManifest {
                run_id: self.run_id.clone(),
                reason: "recipe must not be empty".to_owned(),
            });
        }
        if !self.params.is_object() {
            return Err(RunError::InvalidManifest {
                run_id: self.run_id.clone(),
                reason: "params must be a JSON object".to_owned(),
            });
        }
        let mut names = BTreeSet::new();
        for artifact in &self.artifacts {
            validate_artifact_name(&artifact.name).map_err(|error| RunError::InvalidManifest {
                run_id: self.run_id.clone(),
                reason: error.to_string(),
            })?;
            validate_relative_path(&artifact.relative_path).map_err(|error| {
                RunError::InvalidManifest {
                    run_id: self.run_id.clone(),
                    reason: error.to_string(),
                }
            })?;
            if let Some(sidecar_for) = &artifact.sidecar_for {
                validate_artifact_name(sidecar_for).map_err(|error| RunError::InvalidManifest {
                    run_id: self.run_id.clone(),
                    reason: error.to_string(),
                })?;
            }
            if !names.insert(artifact.name.as_str()) {
                return Err(RunError::InvalidManifest {
                    run_id: self.run_id.clone(),
                    reason: format!("duplicate artifact name {:?}", artifact.name),
                });
            }
        }
        Ok(())
    }
}

/// One removed/prunable run description.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrunedRun {
    pub run_id: String,
    pub run_key: String,
    pub recipe: String,
    pub status: RunStatus,
    pub artifacts_removed: usize,
    pub artifact_bytes: u64,
    pub directory_removed: bool,
}

/// Outcome of [`RunStore::prune_runs`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PruneReport {
    pub keep_latest: usize,
    /// Run ids retained because they are among the newest `keep_latest`.
    pub kept: Vec<String>,
    /// Active running run ids older than the cutoff that were deliberately
    /// left untouched.
    pub skipped_running: Vec<String>,
    /// Runs whose rows (and directories, when present) were removed.
    pub removed: Vec<PrunedRun>,
}

impl PruneReport {
    /// Number of runs removed.
    pub fn removed_count(&self) -> usize {
        self.removed.len()
    }
}

/// One skipped legacy source entry with a stable reason string.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedLegacyFile {
    pub path: String,
    pub reason: String,
}

/// Outcome of [`RunStore::import_legacy_outputs`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyImportReport {
    /// Imported or reused run row.
    pub run: RunRecord,
    /// True when files were copied into a new run; false when an identical
    /// content/provenance run already existed and was reused.
    pub created: bool,
    /// Canonicalized source directory.
    pub source_dir: PathBuf,
    /// Source label recorded in parameters/manifest.
    pub source_label: String,
    /// Digest over sorted `(name, sha256)` pairs of imported files.
    pub content_sha256: String,
    /// Artifacts in the run, sorted by name.
    pub artifacts: Vec<ArtifactRecord>,
    /// Source entries skipped predictably.
    pub skipped: Vec<SkippedLegacyFile>,
    /// Total bytes represented by `artifacts`.
    pub artifact_bytes: u64,
}

/// Summary of streaming an artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactStreamSummary {
    pub bytes_written: u64,
    pub sha256: String,
    /// True when hash/size verification was requested and passed.
    pub verified: bool,
}

/// Typed errors from the immutable run/artifact store.
#[derive(Debug, Error)]
pub enum RunError {
    #[error(transparent)]
    Control(#[from] ControlError),

    #[error(transparent)]
    Db(#[from] DbError),

    #[error(transparent)]
    Migration(#[from] MigrationError),

    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("I/O error: {0}")]
    Io(#[from] io::Error),

    #[error("I/O error at {path}: {source}")]
    IoAt {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error(transparent)]
    Fs(#[from] FsError),

    #[error(transparent)]
    Events(#[from] EventsError),

    #[error(transparent)]
    Ops(#[from] OpsError),

    #[error("ZIP error: {0}")]
    Zip(#[from] ZipError),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error(transparent)]
    Sidecar(#[from] SidecarError),

    #[error("invalid UTF-8 in {path}: {source}")]
    InvalidUtf8 {
        path: PathBuf,
        #[source]
        source: std::str::Utf8Error,
    },

    #[error("invalid artifacts root: {path}")]
    InvalidArtifactsRoot { path: PathBuf },

    #[error("invalid run id: {run_id:?}")]
    InvalidRunId { run_id: String },

    #[error("invalid path {path:?}: {reason}")]
    InvalidPath { path: String, reason: &'static str },

    #[error("invalid artifact name {name:?}: {reason}")]
    InvalidArtifactName { name: String, reason: &'static str },

    #[error("invalid sidecar association {sidecar_for:?} for artifact {name:?}")]
    InvalidSidecarFor { name: String, sidecar_for: String },

    #[error("path {path} escapes {root} or traverses a symlink")]
    PathEscape { path: PathBuf, root: PathBuf },

    #[error("path does not exist: {path}")]
    PathMissing { path: PathBuf },

    #[error("path is not a directory: {path}")]
    NotDirectory { path: PathBuf },

    #[error("path is not a regular file: {path}")]
    NotRegularFile { path: PathBuf },

    #[error("run {run_id} not found")]
    RunNotFound { run_id: String },

    #[error("run {run_id} is not active (status {status})")]
    RunNotActive { run_id: String, status: RunStatus },

    #[error("run staging directory missing for {run_id}: {path}")]
    StagingMissing { run_id: String, path: PathBuf },

    #[error("artifact {name:?} not found in run {run_id}")]
    ArtifactNotFound { run_id: String, name: String },

    #[error("artifact {name:?} in run {run_id} is not visible")]
    ArtifactNotVisible { run_id: String, name: String },

    #[error("artifact file missing for {run_id}/{name}: {path}")]
    ArtifactFileMissing {
        run_id: String,
        name: String,
        path: PathBuf,
    },

    #[error("artifact {name:?} already exists in run {run_id} with different content")]
    DuplicateArtifact { run_id: String, name: String },

    #[error("artifact {name:?} hash mismatch in run {run_id}: expected {expected}, got {actual}")]
    HashMismatch {
        run_id: String,
        name: String,
        expected: String,
        actual: String,
    },

    #[error("artifact {name:?} size mismatch in run {run_id}: expected {expected}, got {actual}")]
    SizeMismatch {
        run_id: String,
        name: String,
        expected: u64,
        actual: u64,
    },

    #[error("manifest missing for run: {path}")]
    ManifestMissing { path: PathBuf },

    #[error("manifest at {path} is invalid: {source}")]
    ManifestInvalid {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },

    #[error("manifest for run {run_id} is invalid: {reason}")]
    InvalidManifest { run_id: String, reason: String },

    #[error("invalid RunSpec: {reason}")]
    InvalidRunSpec { reason: String },

    #[error("invalid bundle request: {reason}")]
    InvalidBundleRequest { reason: String },

    #[error("legacy import source not found: {path}")]
    SourceNotFound { path: PathBuf },

    #[error("legacy import source is not a directory: {path}")]
    SourceNotDirectory { path: PathBuf },

    #[error("legacy import source contains no supported artifacts: {path}")]
    NoImportableFiles { path: PathBuf },
}

/// Maps an I/O error to [`RunError::IoAt`] with its path.
pub(crate) fn io_at(path: impl Into<PathBuf>, source: io::Error) -> RunError {
    RunError::IoAt {
        path: path.into(),
        source,
    }
}

/// Canonical compact JSON with recursively sorted object keys.
pub fn canonical_json(value: &Value) -> String {
    let mut output = String::new();
    write_canonical(value, &mut output);
    output
}

/// Canonical pretty JSON (sorted keys, two-space indentation, no trailing LF).
pub fn canonical_json_pretty(value: &Value) -> String {
    let mut output = String::new();
    write_canonical_pretty(value, &mut output, 0);
    output
}

fn write_canonical(value: &Value, output: &mut String) {
    match value {
        Value::Null => output.push_str("null"),
        Value::Bool(flag) => output.push_str(if *flag { "true" } else { "false" }),
        Value::Number(number) => output.push_str(&number.to_string()),
        Value::String(text) => push_json_string(text, output),
        Value::Array(items) => {
            output.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    output.push(',');
                }
                write_canonical(item, output);
            }
            output.push(']');
        }
        Value::Object(map) => {
            output.push('{');
            for (index, (key, item)) in sorted_entries(map).into_iter().enumerate() {
                if index > 0 {
                    output.push(',');
                }
                push_json_string(key, output);
                output.push(':');
                write_canonical(item, output);
            }
            output.push('}');
        }
    }
}

fn write_canonical_pretty(value: &Value, output: &mut String, indent: usize) {
    match value {
        Value::Array(items) if !items.is_empty() => {
            output.push_str("[\n");
            for (index, item) in items.iter().enumerate() {
                push_indent(output, indent + 2);
                write_canonical_pretty(item, output, indent + 2);
                if index + 1 < items.len() {
                    output.push(',');
                }
                output.push('\n');
            }
            push_indent(output, indent);
            output.push(']');
        }
        Value::Object(map) if !map.is_empty() => {
            output.push_str("{\n");
            let entries = sorted_entries(map);
            let len = entries.len();
            for (index, (key, item)) in entries.into_iter().enumerate() {
                push_indent(output, indent + 2);
                push_json_string(key, output);
                output.push_str(": ");
                write_canonical_pretty(item, output, indent + 2);
                if index + 1 < len {
                    output.push(',');
                }
                output.push('\n');
            }
            push_indent(output, indent);
            output.push('}');
        }
        other => write_canonical(other, output),
    }
}

fn sorted_entries(map: &Map<String, Value>) -> Vec<(&String, &Value)> {
    let mut entries: Vec<(&String, &Value)> = map.iter().collect();
    entries.sort_by(|left, right| left.0.cmp(right.0));
    entries
}

fn push_indent(output: &mut String, indent: usize) {
    for _ in 0..indent {
        output.push(' ');
    }
}

fn push_json_string(text: &str, output: &mut String) {
    match serde_json::to_string(text) {
        Ok(encoded) => output.push_str(&encoded),
        Err(_) => output.push_str("\"\""),
    }
}

fn format_utc(timestamp: DateTime<Utc>) -> String {
    timestamp.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_owned();
    }
    let keep = max_chars.saturating_sub(3);
    let mut output: String = value.chars().take(keep).collect();
    output.push_str("...");
    output
}

fn bound_error(value: &str) -> String {
    truncate_chars(value, MAX_ERROR_CHARS)
}

fn event_text(value: &str) -> String {
    truncate_chars(value, MAX_EVENT_TEXT_CHARS)
}

/// Handle over an artifacts root and its Stats control database.
#[derive(Debug, Clone)]
pub struct RunStore {
    artifacts_root: PathBuf,
    control: StatsControlStore,
}

impl RunStore {
    /// Opens a store over `artifacts_dir` and `control_db_path`.
    ///
    /// Creates the artifacts/runs/staging directories, applies core + Stats
    /// control migrations, and removes orphan staging directories that do not
    /// belong to a currently running run row.
    pub fn open(
        artifacts_dir: impl AsRef<Path>,
        control_db_path: impl AsRef<Path>,
    ) -> Result<Self, RunError> {
        let root = artifacts_dir.as_ref().to_path_buf();
        if root.as_os_str().is_empty() {
            return Err(RunError::InvalidArtifactsRoot { path: root });
        }
        let staging_root = root.join(RUNS_DIRNAME).join(STAGING_DIRNAME);
        fs::create_dir_all(&staging_root).map_err(|source| io_at(&staging_root, source))?;
        let control = StatsControlStore::open(control_db_path)?;
        let store = Self {
            artifacts_root: root,
            control,
        };
        store.cleanup_orphan_staging()?;
        Ok(store)
    }

    /// Opens a store using canonical role paths under `state_dir`
    /// (`<state_dir>/artifacts` and `<state_dir>/operations.db`).
    pub fn open_for_state_dir(state_dir: impl AsRef<Path>) -> Result<Self, RunError> {
        let state_dir = state_dir.as_ref();
        Self::open(
            state_dir.join("artifacts"),
            StatsControlStore::path_for_state_dir(state_dir),
        )
    }

    /// Opens a store from resolved [`StatsSettings`].
    pub fn open_with_settings(settings: &StatsSettings) -> Result<Self, RunError> {
        Self::open(settings.artifacts_dir(), &settings.paths.control_db_path)
    }

    /// Artifacts root directory (parent of `runs/`).
    pub fn artifacts_root(&self) -> &Path {
        &self.artifacts_root
    }

    /// Stats control store backing run/artifact metadata and events.
    pub fn control_store(&self) -> &StatsControlStore {
        &self.control
    }

    /// Control database path.
    pub fn control_db_path(&self) -> &Path {
        self.control.path()
    }

    /// Canonical run directory `<artifacts>/runs/<run_id>`.
    pub fn run_dir(&self, run_id: &str) -> Result<PathBuf, RunError> {
        validate_run_id(run_id)?;
        Ok(self.runs_root().join(run_id))
    }

    /// Staging run directory `<artifacts>/runs/.staging/<run_id>`.
    pub fn staging_dir(&self, run_id: &str) -> Result<PathBuf, RunError> {
        validate_run_id(run_id)?;
        Ok(self.staging_root().join(run_id))
    }

    /// Canonical manifest path `<artifacts>/runs/<run_id>/manifest.json`.
    pub fn manifest_path(&self, run_id: &str) -> Result<PathBuf, RunError> {
        Ok(self.run_dir(run_id)?.join(MANIFEST_FILENAME))
    }

    fn runs_root(&self) -> PathBuf {
        self.artifacts_root.join(RUNS_DIRNAME)
    }

    fn staging_root(&self) -> PathBuf {
        self.artifacts_root.join(RUNS_DIRNAME).join(STAGING_DIRNAME)
    }

    /// Begins a generated run, or returns the existing run for the same key.
    ///
    /// Serialized through an immediate SQLite transaction: concurrent callers
    /// for the same `run_key` observe exactly one creator. A newly created run
    /// gets a fresh staging directory and initial `running` manifest; an
    /// existing run is returned unchanged (`created = false`).
    pub fn begin_run(
        &self,
        spec: &RunSpec,
        created_at: DateTime<Utc>,
    ) -> Result<RunHandle, RunError> {
        let mut conn = db::open(self.control.path())?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(existing) = load_run_by_key(&tx, spec.run_key())? {
            tx.commit()?;
            return Ok(RunHandle {
                run: existing,
                created: false,
            });
        }
        let run = self.create_run_in_tx(&tx, spec, created_at)?;
        if let Err(error) = tx.commit() {
            let _ = fs::remove_dir_all(self.staging_dir(&run.run_id)?);
            return Err(RunError::Sqlite(error));
        }
        Ok(RunHandle { run, created: true })
    }

    /// Begins a fresh generated run for the same recipe/params, bypassing
    /// run-key reuse. A salted key keeps earlier immutable runs intact while
    /// ensuring the new run has its own id, manifest and artifact copies.
    pub fn begin_fresh_run(
        &self,
        spec: &RunSpec,
        created_at: DateTime<Utc>,
    ) -> Result<RunHandle, RunError> {
        let mut conn = db::open(self.control.path())?;
        let created_text = format_utc(created_at);
        for attempt in 0u32..10_000 {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let salt = if attempt == 0 {
                format!("force:{created_text}")
            } else {
                format!("force:{created_text}:{attempt}")
            };
            let candidate = spec.with_salt(&salt);
            if load_run_by_key(&tx, candidate.run_key())?.is_some() {
                drop(tx);
                continue;
            }
            let run = self.create_run_in_tx(&tx, &candidate, created_at)?;
            if let Err(error) = tx.commit() {
                let _ = fs::remove_dir_all(self.staging_dir(&run.run_id)?);
                return Err(RunError::Sqlite(error));
            }
            return Ok(RunHandle { run, created: true });
        }
        Err(RunError::InvalidRunSpec {
            reason: "could not allocate a fresh run key".to_owned(),
        })
    }

    fn create_run_in_tx(
        &self,
        tx: &rusqlite::Transaction<'_>,

        spec: &RunSpec,
        created_at: DateTime<Utc>,
    ) -> Result<RunRecord, RunError> {
        let run_id = spec.run_id().to_owned();
        let canonical = self.run_dir(&run_id)?;
        let staging = self.staging_dir(&run_id)?;
        remove_dir_if_exists_contained(&staging, &self.staging_root())?;
        remove_dir_if_exists_contained(&canonical, &self.runs_root())?;
        fs::create_dir_all(&staging).map_err(|source| io_at(&staging, source))?;

        let run = RunRecord {
            run_id,
            run_key: spec.run_key().to_owned(),
            recipe: spec.recipe().to_owned(),
            params: spec.params().clone(),
            status: RunStatus::Running,
            origin: RunOrigin::Generated,
            source: None,
            created_at: format_utc(created_at),
            finished_at: None,
            error: None,
        };
        let manifest = RunManifest::from_run(&run, Vec::new());
        if let Err(error) = self.write_manifest_in(&staging, &manifest) {
            let _ = fs::remove_dir_all(&staging);
            return Err(error);
        }

        let write_result = (|| -> Result<(), RunError> {
            insert_run(tx, &run, spec.canonical_params())?;
            append_run_event(
                tx,
                "stats.run.created",
                Severity::Info,
                &run.run_id,
                json!({
                    "run_id": run.run_id.as_str(),
                    "run_key": run.run_key.as_str(),
                    "recipe": event_text(&run.recipe),
                    "origin": run.origin.as_str(),
                    "status": run.status.as_str(),
                }),
            )?;
            Ok(())
        })();
        if let Err(error) = write_result {
            let _ = fs::remove_dir_all(&staging);
            return Err(error);
        }
        Ok(run)
    }

    /// Adds an artifact from bytes to a running run.
    ///
    /// Identical re-adds (same name, SHA-256 and size) return the existing
    /// artifact with `created = false`; a different payload for an existing
    /// name fails with [`RunError::DuplicateArtifact`]. Writes the artifact
    /// file atomically into staging and rewrites the staged manifest
    /// atomically. Sidecar `.txt` names infer `sidecar_for` from an existing
    /// same-stem image artifact unless explicitly provided.
    pub fn add_artifact_bytes(
        &self,
        run_id: &str,
        name: &str,
        bytes: &[u8],
        options: ArtifactOptions,
        created_at: DateTime<Utc>,
    ) -> Result<ArtifactAddOutcome, RunError> {
        validate_run_id(run_id)?;
        validate_artifact_name(name)?;
        if let Some(sidecar_for) = &options.sidecar_for {
            validate_artifact_name(sidecar_for)?;
            if sidecar_for == name {
                return Err(RunError::InvalidSidecarFor {
                    name: name.to_owned(),
                    sidecar_for: sidecar_for.clone(),
                });
            }
        }

        let digest = sha256_hex(bytes);
        let size_bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        let stored_at = format_utc(created_at);
        let mut conn = db::open(self.control.path())?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let run = require_run(&tx, run_id)?;
        if run.status != RunStatus::Running {
            return Err(RunError::RunNotActive {
                run_id: run_id.to_owned(),
                status: run.status,
            });
        }
        if let Some(existing) = load_artifact(&tx, run_id, name)? {
            if existing.sha256 == digest && existing.size_bytes == size_bytes {
                tx.commit()?;
                return Ok(ArtifactAddOutcome {
                    artifact: existing,
                    created: false,
                });
            }
            return Err(RunError::DuplicateArtifact {
                run_id: run_id.to_owned(),
                name: name.to_owned(),
            });
        }

        let sidecar_for = match &options.sidecar_for {
            Some(explicit) => Some(explicit.clone()),
            None => infer_sidecar_target(&tx, run_id, name)?,
        };
        let kind = options.kind.unwrap_or_else(|| classify_artifact_kind(name));
        let media_type = options
            .media_type
            .clone()
            .unwrap_or_else(|| kind.media_type().to_owned());
        let relative_path = format!("{FILES_DIRNAME}/{name}");
        let staging = self.staging_dir(run_id)?;
        if !staging.is_dir() {
            return Err(RunError::StagingMissing {
                run_id: run_id.to_owned(),
                path: staging,
            });
        }
        let target = resolve_contained_path(&staging, &relative_path, true)?;
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|source| io_at(parent, source))?;
        }
        let target = resolve_contained_path(&staging, &relative_path, true)?;
        if let Err(error) = atomic_write(&target, bytes) {
            let _ = fs::remove_file(&target);
            return Err(RunError::Fs(error));
        }

        let artifact = ArtifactRecord {
            name: name.to_owned(),
            kind,
            relative_path,
            media_type,
            size_bytes,
            sha256: digest,
            visible: options.visible,
            sidecar_for,
        };
        let record_result = (|| -> Result<(), RunError> {
            insert_artifact(&tx, run_id, &artifact, &stored_at)?;
            let artifacts = load_artifacts(&tx, run_id)?;
            let updated_run = require_run(&tx, run_id)?;
            let manifest = RunManifest::from_run(&updated_run, artifacts);
            self.write_manifest_in(&staging, &manifest)?;
            Ok(())
        })();
        if let Err(error) = record_result {
            drop(tx);
            let _ = fs::remove_file(&target);
            return Err(error);
        }
        if let Err(error) = tx.commit() {
            let _ = fs::remove_file(&target);
            return Err(RunError::Sqlite(error));
        }
        Ok(ArtifactAddOutcome {
            artifact,
            created: true,
        })
    }

    /// Reads `source` and adds it as an artifact of a running run.
    pub fn add_artifact_file(
        &self,
        run_id: &str,
        name: &str,
        source: impl AsRef<Path>,
        options: ArtifactOptions,
        created_at: DateTime<Utc>,
    ) -> Result<ArtifactAddOutcome, RunError> {
        let source = source.as_ref();
        let metadata = fs::metadata(source).map_err(|error| io_at(source, error))?;
        if !metadata.is_file() {
            return Err(RunError::NotRegularFile {
                path: source.to_path_buf(),
            });
        }
        let bytes = fs::read(source).map_err(|error| io_at(source, error))?;
        self.add_artifact_bytes(run_id, name, &bytes, options, created_at)
    }

    /// Marks a running run `succeeded` and atomically publishes its run
    /// directory.
    pub fn finish_run(
        &self,
        run_id: &str,
        finished_at: DateTime<Utc>,
    ) -> Result<RunRecord, RunError> {
        self.finalize_run(
            run_id,
            RunStatus::Succeeded,
            None,
            finished_at,
            "stats.run.completed",
            Severity::Info,
        )
    }

    /// Marks a running run `failed`, stores a bounded error, and atomically
    /// publishes the run directory (including any staged artifacts) with a
    /// failed manifest.
    pub fn fail_run(
        &self,
        run_id: &str,
        error: &str,
        finished_at: DateTime<Utc>,
    ) -> Result<RunRecord, RunError> {
        self.finalize_run(
            run_id,
            RunStatus::Failed,
            Some(error),
            finished_at,
            "stats.run.failed",
            Severity::Error,
        )
    }

    /// Marks a running run `interrupted`, stores a bounded reason, and
    /// atomically publishes the run directory.
    pub fn interrupt_run(
        &self,
        run_id: &str,
        reason: &str,
        finished_at: DateTime<Utc>,
    ) -> Result<RunRecord, RunError> {
        self.finalize_run(
            run_id,
            RunStatus::Interrupted,
            Some(reason),
            finished_at,
            "stats.run.interrupted",
            Severity::Warning,
        )
    }

    /// Aborts a running run without publishing a partial run directory.
    ///
    /// Removes the staging directory (and any stray canonical directory),
    /// deletes the run/artifact rows and appends one bounded
    /// `stats.run.failed` event with `cleaned: true`. The recipe executor uses
    /// this on render/IO failures so an immutable keyed run is never cached in
    /// a failed or partially written state and a later retry can create it.
    pub fn abort_run(
        &self,
        run_id: &str,
        error: &str,
        finished_at: DateTime<Utc>,
    ) -> Result<(), RunError> {
        validate_run_id(run_id)?;
        let finished_text = format_utc(finished_at);
        let bounded = bound_error(error);
        let mut conn = db::open(self.control.path())?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let run = require_run(&tx, run_id)?;
        if run.status != RunStatus::Running {
            return Err(RunError::RunNotActive {
                run_id: run_id.to_owned(),
                status: run.status,
            });
        }
        let artifacts = load_artifacts(&tx, run_id)?;
        let artifact_count = artifacts.len();
        let visible_count = artifacts.iter().filter(|artifact| artifact.visible).count();
        let staging = self.staging_dir(run_id)?;
        remove_dir_if_exists_contained(&staging, &self.staging_root())?;
        let canonical = self.run_dir(run_id)?;
        remove_dir_if_exists_contained(&canonical, &self.runs_root())?;
        tx.execute(
            "DELETE FROM run_artifacts WHERE run_id = ?1",
            params![run_id],
        )?;
        tx.execute("DELETE FROM runs WHERE run_id = ?1", params![run_id])?;
        append_run_event(
            &tx,
            "stats.run.failed",
            Severity::Error,
            &run.run_id,
            json!({
                "run_id": run.run_id.as_str(),
                "run_key": run.run_key.as_str(),
                "recipe": event_text(&run.recipe),
                "status": RunStatus::Failed.as_str(),
                "artifact_count": 0,
                "visible_artifact_count": 0,
                "staged_artifact_count": artifact_count,
                "staged_visible_artifact_count": visible_count,
                "cleaned": true,
                "finished_at": finished_text.as_str(),
                "error": event_text(&bounded),
            }),
        )?;
        tx.commit()?;
        Ok(())
    }

    fn finalize_run(
        &self,
        run_id: &str,
        status: RunStatus,
        error: Option<&str>,
        finished_at: DateTime<Utc>,
        event_kind: &'static str,
        severity: Severity,
    ) -> Result<RunRecord, RunError> {
        validate_run_id(run_id)?;
        let finished_text = format_utc(finished_at);
        let bounded = error.map(bound_error);
        let mut conn = db::open(self.control.path())?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let run = require_run(&tx, run_id)?;
        if run.status != RunStatus::Running {
            return Err(RunError::RunNotActive {
                run_id: run_id.to_owned(),
                status: run.status,
            });
        }
        let updated = RunRecord {
            status,
            finished_at: Some(finished_text.clone()),
            error: bounded.clone(),
            ..run
        };
        tx.execute(
            "UPDATE runs
             SET status = ?1, finished_at = ?2, error = ?3
             WHERE run_id = ?4 AND status = 'running'",
            params![status.as_str(), finished_text, bounded, run_id],
        )?;
        let artifacts = load_artifacts(&tx, run_id)?;
        let manifest = RunManifest::from_run(&updated, artifacts.clone());
        let staging = self.staging_dir(run_id)?;
        if !staging.is_dir() {
            return Err(RunError::StagingMissing {
                run_id: run_id.to_owned(),
                path: staging,
            });
        }
        self.write_manifest_in(&staging, &manifest)?;

        let visible_count = artifacts.iter().filter(|artifact| artifact.visible).count();
        let mut payload = json!({
            "run_id": updated.run_id.as_str(),
            "run_key": updated.run_key.as_str(),
            "recipe": event_text(&updated.recipe),
            "status": updated.status.as_str(),
            "artifact_count": artifacts.len(),
            "visible_artifact_count": visible_count,
        });
        if let (Some(error_text), Some(object)) = (bounded.as_ref(), payload.as_object_mut()) {
            object.insert("error".to_owned(), Value::String(event_text(error_text)));
        }
        append_run_event(&tx, event_kind, severity, &updated.run_id, payload)?;

        let canonical = self.run_dir(run_id)?;
        remove_dir_if_exists_contained(&canonical, &self.runs_root())?;
        fs::rename(&staging, &canonical).map_err(|source| io_at(&canonical, source))?;
        if let Err(error) = tx.commit() {
            let _ = fs::rename(&canonical, &staging);
            return Err(RunError::Sqlite(error));
        }
        Ok(updated)
    }

    /// Updates an artifact's visibility flag and rewrites the manifest
    /// atomically (staged manifest for active runs, canonical manifest for
    /// published runs). Bytes and hashes are never modified.
    pub fn set_artifact_visibility(
        &self,
        run_id: &str,
        name: &str,
        visible: bool,
    ) -> Result<ArtifactRecord, RunError> {
        validate_run_id(run_id)?;
        validate_artifact_name(name)?;
        let mut conn = db::open(self.control.path())?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let run = require_run(&tx, run_id)?;
        if load_artifact(&tx, run_id, name)?.is_none() {
            return Err(RunError::ArtifactNotFound {
                run_id: run_id.to_owned(),
                name: name.to_owned(),
            });
        }
        tx.execute(
            "UPDATE run_artifacts SET visible = ?1 WHERE run_id = ?2 AND name = ?3",
            params![i64::from(visible), run_id, name],
        )?;
        let updated = require_artifact(&tx, run_id, name)?;
        let artifacts = load_artifacts(&tx, run_id)?;
        let manifest = RunManifest::from_run(&run, artifacts);
        let directory = self.current_run_dir(&run)?;
        self.write_manifest_in(&directory, &manifest)?;
        tx.commit()?;
        Ok(updated)
    }

    /// Fetches one run row by id, or `None` when absent.
    pub fn get_run(&self, run_id: &str) -> Result<Option<RunRecord>, RunError> {
        validate_run_id(run_id)?;
        let conn = db::open_read_only(self.control.path())?;
        load_run(&conn, run_id)
    }

    /// Fetches one run row or returns [`RunError::RunNotFound`].
    pub fn require_run(&self, run_id: &str) -> Result<RunRecord, RunError> {
        validate_run_id(run_id)?;
        let conn = db::open_read_only(self.control.path())?;
        require_run(&conn, run_id)
    }

    /// Lists runs newest first (`created_at DESC`, insertion order for ties).
    pub fn list_runs(&self, limit: usize) -> Result<Vec<RunRecord>, RunError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let conn = db::open_read_only(self.control.path())?;
        let mut statement = conn.prepare(&format!(
            "SELECT {RUN_COLUMNS} FROM runs ORDER BY created_at DESC, rowid DESC LIMIT ?1"
        ))?;
        let rows = statement.query_map(params![limit], row_to_run)?;
        let mut runs = Vec::new();
        for row in rows {
            runs.push(row?);
        }
        Ok(runs)
    }

    /// Page through runs newest first using `LIMIT`/`OFFSET`.
    pub fn list_runs_page(&self, limit: usize, offset: usize) -> Result<Vec<RunRecord>, RunError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let offset = i64::try_from(offset).unwrap_or(i64::MAX);
        let conn = db::open_read_only(self.control.path())?;
        let mut statement = conn.prepare(&format!(
            "SELECT {RUN_COLUMNS} FROM runs
             ORDER BY created_at DESC, rowid DESC
             LIMIT ?1 OFFSET ?2"
        ))?;
        let rows = statement.query_map(params![limit, offset], row_to_run)?;
        let mut runs = Vec::new();
        for row in rows {
            runs.push(row?);
        }
        Ok(runs)
    }

    /// Total persisted run count.
    pub fn count_runs(&self) -> Result<u64, RunError> {
        let conn = db::open_read_only(self.control.path())?;
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM runs", [], |row| row.get(0))?;
        Ok(u64::try_from(count).unwrap_or(0))
    }

    /// Lists artifacts of a run sorted by name.
    pub fn list_artifacts(&self, run_id: &str) -> Result<Vec<ArtifactRecord>, RunError> {
        validate_run_id(run_id)?;
        let conn = db::open_read_only(self.control.path())?;
        require_run(&conn, run_id)?;
        load_artifacts(&conn, run_id)
    }

    /// Fetches one artifact row, or `None` when the name is not present.
    pub fn get_artifact(
        &self,
        run_id: &str,
        name: &str,
    ) -> Result<Option<ArtifactRecord>, RunError> {
        validate_run_id(run_id)?;
        validate_artifact_name(name)?;
        let conn = db::open_read_only(self.control.path())?;
        require_run(&conn, run_id)?;
        load_artifact(&conn, run_id, name)
    }

    /// Reads and validates the manifest from the run directory (staging for
    /// active runs, canonical for terminal runs).
    pub fn get_manifest(&self, run_id: &str) -> Result<RunManifest, RunError> {
        validate_run_id(run_id)?;
        let conn = db::open_read_only(self.control.path())?;
        let run = require_run(&conn, run_id)?;
        let directory = self.current_run_dir(&run)?;
        let manifest = self.read_manifest_in(&directory)?;
        if manifest.run_id != run.run_id {
            return Err(RunError::InvalidManifest {
                run_id: run.run_id.clone(),
                reason: format!("manifest run_id mismatch: {}", manifest.run_id),
            });
        }
        Ok(manifest)
    }

    /// Reads artifact bytes, optionally verifying stored size and SHA-256.
    pub fn read_artifact_bytes(
        &self,
        run_id: &str,
        name: &str,
        verify_sha256: bool,
    ) -> Result<Vec<u8>, RunError> {
        let mut bytes = Vec::new();
        self.stream_artifact(run_id, name, &mut bytes, verify_sha256)?;
        Ok(bytes)
    }

    /// Streams artifact bytes to `writer`, hashing while reading.
    ///
    /// With `verify_sha256` the stored byte length and digest are checked
    /// after the stream completes; a mismatch returns
    /// [`RunError::SizeMismatch`] or [`RunError::HashMismatch`].
    pub fn stream_artifact<W: Write>(
        &self,
        run_id: &str,
        name: &str,
        writer: &mut W,
        verify_sha256: bool,
    ) -> Result<ArtifactStreamSummary, RunError> {
        validate_run_id(run_id)?;
        validate_artifact_name(name)?;
        let conn = db::open_read_only(self.control.path())?;
        let run = require_run(&conn, run_id)?;
        let artifact = require_artifact(&conn, run_id, name)?;
        let directory = self.current_run_dir(&run)?;
        let path = resolve_contained_path(&directory, &artifact.relative_path, false).map_err(
            |error| match error {
                RunError::PathMissing { path } => RunError::ArtifactFileMissing {
                    run_id: run_id.to_owned(),
                    name: name.to_owned(),
                    path,
                },
                other => other,
            },
        )?;
        let mut file = File::open(&path).map_err(|source| io_at(&path, source))?;
        let mut hasher = Sha256::new();
        let mut total = 0u64;
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let count = file
                .read(&mut buffer)
                .map_err(|source| io_at(&path, source))?;
            if count == 0 {
                break;
            }
            hasher.update(&buffer[..count]);
            writer.write_all(&buffer[..count])?;
            total = total.saturating_add(u64::try_from(count).unwrap_or(0));
        }
        let digest = digest_hex(&hasher.finalize());
        if verify_sha256 {
            if total != artifact.size_bytes {
                return Err(RunError::SizeMismatch {
                    run_id: run_id.to_owned(),
                    name: name.to_owned(),
                    expected: artifact.size_bytes,
                    actual: total,
                });
            }
            if digest != artifact.sha256 {
                return Err(RunError::HashMismatch {
                    run_id: run_id.to_owned(),
                    name: name.to_owned(),
                    expected: artifact.sha256,
                    actual: digest,
                });
            }
        }
        Ok(ArtifactStreamSummary {
            bytes_written: total,
            sha256: digest,
            verified: verify_sha256,
        })
    }

    /// Reads a sidecar artifact, verifies its SHA-256 and parses it with the
    /// shared deterministic sidecar parser.
    pub fn verify_sidecar(&self, run_id: &str, name: &str) -> Result<Sidecar, RunError> {
        let bytes = self.read_artifact_bytes(run_id, name, true)?;
        let path = PathBuf::from(format!("{run_id}/{name}"));
        let text = std::str::from_utf8(&bytes).map_err(|source| RunError::InvalidUtf8 {
            path: path.clone(),
            source,
        })?;
        Ok(Sidecar::parse(text)?)
    }

    /// Builds deterministic visible-artifact ZIP bytes and entry metadata.
    ///
    /// Non-visible artifacts are excluded when a whole run is requested; an
    /// explicitly requested non-visible or unknown artifact returns a typed
    /// error. Manifests are not included.
    pub fn build_visible_bundle_content(
        &self,
        requests: &[BundleRequest],
    ) -> Result<BundleContent, RunError> {
        if requests.is_empty() {
            return Err(RunError::InvalidBundleRequest {
                reason: "at least one run is required".to_owned(),
            });
        }
        let conn = db::open_read_only(self.control.path())?;
        let mut seen_runs = BTreeSet::new();
        let mut selected: BTreeMap<String, (BundleEntry, Vec<u8>)> = BTreeMap::new();
        for request in requests {
            validate_run_id(&request.run_id)?;
            if !seen_runs.insert(request.run_id.as_str()) {
                return Err(RunError::InvalidBundleRequest {
                    reason: format!("duplicate run id {} in bundle request", request.run_id),
                });
            }
            let run = require_run(&conn, &request.run_id)?;
            let artifacts = load_artifacts(&conn, &request.run_id)?;
            let by_name: BTreeMap<&str, &ArtifactRecord> = artifacts
                .iter()
                .map(|artifact| (artifact.name.as_str(), artifact))
                .collect();
            let chosen: Vec<ArtifactRecord> = match &request.artifacts {
                Some(names) => {
                    if names.is_empty() {
                        return Err(RunError::InvalidBundleRequest {
                            reason: "artifact selection must not be empty".to_owned(),
                        });
                    }
                    let mut seen_names = BTreeSet::new();
                    let mut chosen = Vec::with_capacity(names.len());
                    for name in names {
                        validate_artifact_name(name)?;
                        if !seen_names.insert(name.as_str()) {
                            return Err(RunError::InvalidBundleRequest {
                                reason: format!("duplicate artifact {name:?} in bundle request"),
                            });
                        }
                        let artifact = by_name.get(name.as_str()).ok_or_else(|| {
                            RunError::ArtifactNotFound {
                                run_id: request.run_id.clone(),
                                name: name.clone(),
                            }
                        })?;
                        if !artifact.visible {
                            return Err(RunError::ArtifactNotVisible {
                                run_id: request.run_id.clone(),
                                name: name.clone(),
                            });
                        }
                        chosen.push((*artifact).clone());
                    }
                    chosen
                }
                None => artifacts
                    .into_iter()
                    .filter(|artifact| artifact.visible)
                    .collect(),
            };
            let directory = self.current_run_dir(&run)?;
            for artifact in chosen {
                let path = resolve_contained_path(&directory, &artifact.relative_path, false)
                    .map_err(|error| match error {
                        RunError::PathMissing { path } => RunError::ArtifactFileMissing {
                            run_id: run.run_id.clone(),
                            name: artifact.name.clone(),
                            path,
                        },
                        other => other,
                    })?;
                let bytes = fs::read(&path).map_err(|source| io_at(&path, source))?;
                let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
                if size != artifact.size_bytes {
                    return Err(RunError::SizeMismatch {
                        run_id: run.run_id.clone(),
                        name: artifact.name.clone(),
                        expected: artifact.size_bytes,
                        actual: size,
                    });
                }
                let digest = sha256_hex(&bytes);
                if digest != artifact.sha256 {
                    return Err(RunError::HashMismatch {
                        run_id: run.run_id.clone(),
                        name: artifact.name.clone(),
                        expected: artifact.sha256.clone(),
                        actual: digest,
                    });
                }
                let entry_name = format!("{}/{}", run.run_id, artifact.name);
                let entry = BundleEntry {
                    entry_name: entry_name.clone(),
                    run_id: run.run_id.clone(),
                    artifact_name: artifact.name.clone(),
                    kind: artifact.kind,
                    size_bytes: artifact.size_bytes,
                    sha256: artifact.sha256.clone(),
                };
                if selected.insert(entry_name, (entry, bytes)).is_some() {
                    return Err(RunError::InvalidBundleRequest {
                        reason: "bundle request produced a duplicate entry name".to_owned(),
                    });
                }
            }
        }
        let ordered: Vec<(BundleEntry, Vec<u8>)> = selected.into_values().collect();
        let refs: Vec<(&str, &[u8])> = ordered
            .iter()
            .map(|(entry, bytes)| (entry.entry_name.as_str(), bytes.as_slice()))
            .collect();
        let bytes = encode_bundle_zip(&refs)?;
        let entries = ordered.into_iter().map(|(entry, _)| entry).collect();
        Ok(BundleContent { bytes, entries })
    }

    /// Builds a visible-artifact bundle and writes it atomically to
    /// `destination` (creating missing parent directories).
    pub fn build_visible_bundle(
        &self,
        requests: &[BundleRequest],
        destination: impl AsRef<Path>,
    ) -> Result<BundleSummary, RunError> {
        let destination = destination.as_ref().to_path_buf();
        let content = self.build_visible_bundle_content(requests)?;
        atomic_write_create_parents(&destination, &content.bytes)?;
        Ok(BundleSummary {
            path: destination,
            bytes: u64::try_from(content.bytes.len()).unwrap_or(u64::MAX),
            entries: content.entries,
        })
    }

    /// Builds a visible-artifact bundle into a uniquely named temporary ZIP
    /// file inside `directory` (created if missing) and returns its path and
    /// summary. The caller owns the returned file.
    pub fn build_visible_bundle_temp(
        &self,
        requests: &[BundleRequest],
        directory: impl AsRef<Path>,
    ) -> Result<BundleSummary, RunError> {
        let directory = directory.as_ref();
        fs::create_dir_all(directory).map_err(|source| io_at(directory, source))?;
        let content = self.build_visible_bundle_content(requests)?;
        let mut temp = tempfile::Builder::new()
            .prefix("stats-bundle-")
            .suffix(".zip")
            .tempfile_in(directory)
            .map_err(|source| io_at(directory, source))?;
        let temp_path = temp.path().to_path_buf();
        temp.write_all(&content.bytes)
            .map_err(|source| io_at(&temp_path, source))?;
        temp.as_file()
            .sync_all()
            .map_err(|source| io_at(&temp_path, source))?;
        let (file, path) = temp
            .keep()
            .map_err(|error| io_at(&temp_path, error.error))?;
        drop(file);
        Ok(BundleSummary {
            path,
            bytes: u64::try_from(content.bytes.len()).unwrap_or(u64::MAX),
            entries: content.entries,
        })
    }

    /// Convenience wrapper for bundling every visible artifact of one run.
    pub fn build_run_bundle(
        &self,
        run_id: &str,
        destination: impl AsRef<Path>,
    ) -> Result<BundleSummary, RunError> {
        self.build_visible_bundle(&[BundleRequest::run(run_id)], destination)
    }

    /// Convenience wrapper for bundling every visible artifact of several
    /// runs into one deterministic ZIP.
    pub fn build_visible_bundle_for_runs<S: AsRef<str>>(
        &self,
        run_ids: &[S],
        destination: impl AsRef<Path>,
    ) -> Result<BundleSummary, RunError> {
        let requests: Vec<BundleRequest> = run_ids
            .iter()
            .map(|run_id| BundleRequest::run(run_id.as_ref()))
            .collect();
        self.build_visible_bundle(&requests, destination)
    }

    /// Keeps the newest `keep_latest` runs, never removes active (`running`)
    /// runs, removes older run directories safely under the artifacts root
    /// and deletes their rows/artifacts, emitting one `stats.run.pruned` event
    /// per removed run.
    pub fn prune_runs(&self, keep_latest: usize) -> Result<PruneReport, RunError> {
        let mut conn = db::open(self.control.path())?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let runs = load_all_runs(&tx)?;
        let mut kept = Vec::new();
        let mut skipped_running = Vec::new();
        let mut to_prune = Vec::new();
        for (index, run) in runs.into_iter().enumerate() {
            if index < keep_latest {
                kept.push(run.run_id.clone());
            } else if run.status == RunStatus::Running {
                skipped_running.push(run.run_id.clone());
            } else {
                to_prune.push(run);
            }
        }

        let mut removed = Vec::new();
        for run in to_prune {
            let artifacts = load_artifacts(&tx, &run.run_id)?;
            let artifact_bytes = artifacts.iter().fold(0u64, |total, artifact| {
                total.saturating_add(artifact.size_bytes)
            });
            let canonical = self.run_dir(&run.run_id)?;
            let staging = self.staging_dir(&run.run_id)?;
            let directory_removed = remove_dir_if_exists_contained(&canonical, &self.runs_root())?;
            remove_dir_if_exists_contained(&staging, &self.staging_root())?;
            tx.execute(
                "DELETE FROM run_artifacts WHERE run_id = ?1",
                params![run.run_id],
            )?;
            tx.execute("DELETE FROM runs WHERE run_id = ?1", params![run.run_id])?;
            append_run_event(
                &tx,
                "stats.run.pruned",
                Severity::Info,
                &run.run_id,
                json!({
                    "run_id": run.run_id.as_str(),
                    "run_key": run.run_key.as_str(),
                    "recipe": event_text(&run.recipe),
                    "status": run.status.as_str(),
                    "artifacts_removed": artifacts.len(),
                    "artifact_bytes": artifact_bytes,
                    "directory_removed": directory_removed,
                }),
            )?;
            removed.push(PrunedRun {
                run_id: run.run_id,
                run_key: run.run_key,
                recipe: run.recipe,
                status: run.status,
                artifacts_removed: artifacts.len(),
                artifact_bytes,
                directory_removed,
            });
        }
        tx.commit()?;
        Ok(PruneReport {
            keep_latest,
            kept,
            skipped_running,
            removed,
        })
    }

    /// Imports a legacy output directory as an immutable `imported` run.
    ///
    /// Recursively copies supported regular files without following symlinks
    /// or modifying the source, records provenance and a content digest in
    /// parameters and manifest, associates same-stem `.txt` sidecars with
    /// images, and skips unsupported entries predictably. Identical content
    /// from the same canonical source path and label reuses the existing run
    /// (`created = false`) without rewriting artifacts.
    pub fn import_legacy_outputs(
        &self,
        source_dir: impl AsRef<Path>,
        source_label: Option<&str>,
        created_at: DateTime<Utc>,
    ) -> Result<LegacyImportReport, RunError> {
        let supplied = source_dir.as_ref().to_path_buf();
        let metadata = match fs::metadata(&supplied) {
            Ok(metadata) => metadata,
            Err(source) if source.kind() == io::ErrorKind::NotFound => {
                return Err(RunError::SourceNotFound { path: supplied });
            }
            Err(source) => return Err(io_at(&supplied, source)),
        };
        if !metadata.is_dir() {
            return Err(RunError::SourceNotDirectory { path: supplied });
        }
        let root = match fs::canonicalize(&supplied) {
            Ok(path) => path,
            Err(source) if source.kind() == io::ErrorKind::NotFound => {
                return Err(RunError::SourceNotFound { path: supplied });
            }
            Err(source) => return Err(io_at(&supplied, source)),
        };
        let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        let mut skipped = Vec::new();
        scan_legacy_dir(&root, &root, "", 0, &mut files, &mut skipped)?;
        skipped.sort_by(|left, right| {
            left.path
                .cmp(&right.path)
                .then_with(|| left.reason.cmp(&right.reason))
        });
        if files.is_empty() {
            return Err(RunError::NoImportableFiles { path: root });
        }
        self.import_legacy_files_inner(&root, files, skipped, source_label, created_at)
    }

    /// Imports a caller-selected legacy output file map as an immutable
    /// `imported` run.
    ///
    /// `source_dir` is the canonical legacy output directory used for
    /// provenance; it must exist and be a directory. Relative names in `files`
    /// are validated with the same rules as directory scans, and unsupported
    /// names are reported in `skipped`. This is the building block used by
    /// role migrations that curate legacy output files from a mixed data
    /// directory.
    pub fn import_legacy_file_map(
        &self,
        source_dir: impl AsRef<Path>,
        files: BTreeMap<String, Vec<u8>>,
        mut skipped: Vec<SkippedLegacyFile>,
        source_label: Option<&str>,
        created_at: DateTime<Utc>,
    ) -> Result<LegacyImportReport, RunError> {
        let supplied = source_dir.as_ref().to_path_buf();
        let metadata = match fs::metadata(&supplied) {
            Ok(metadata) => metadata,
            Err(source) if source.kind() == io::ErrorKind::NotFound => {
                return Err(RunError::SourceNotFound { path: supplied });
            }
            Err(source) => return Err(io_at(&supplied, source)),
        };
        if !metadata.is_dir() {
            return Err(RunError::SourceNotDirectory { path: supplied });
        }
        let root = match fs::canonicalize(&supplied) {
            Ok(path) => path,
            Err(source) if source.kind() == io::ErrorKind::NotFound => {
                return Err(RunError::SourceNotFound { path: supplied });
            }
            Err(source) => return Err(io_at(&supplied, source)),
        };
        let mut filtered = BTreeMap::new();
        for (name, bytes) in files {
            if validate_relative_path(&name).is_err() || name.starts_with('.') {
                skipped.push(SkippedLegacyFile {
                    path: name,
                    reason: "invalid_path".to_owned(),
                });
                continue;
            }
            filtered.insert(name, bytes);
        }
        skipped.sort_by(|left, right| {
            left.path
                .cmp(&right.path)
                .then_with(|| left.reason.cmp(&right.reason))
        });
        if filtered.is_empty() {
            return Err(RunError::NoImportableFiles { path: root });
        }
        self.import_legacy_files_inner(&root, filtered, skipped, source_label, created_at)
    }

    #[allow(clippy::too_many_arguments)]
    fn import_legacy_files_inner(
        &self,
        root: &Path,
        files: BTreeMap<String, Vec<u8>>,
        skipped: Vec<SkippedLegacyFile>,
        source_label: Option<&str>,
        created_at: DateTime<Utc>,
    ) -> Result<LegacyImportReport, RunError> {
        let label = source_label
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                root.file_name()
                    .and_then(|name| name.to_str())
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "legacy-output".to_owned());
        let source_path = root.to_string_lossy().into_owned();
        let content_sha256 = legacy_content_digest(&files);
        let params = json!({
            "import": {
                "content_sha256": content_sha256.as_str(),
                "file_count": files.len(),
                "source_label": label.as_str(),
                "source_path": source_path.as_str(),
            }
        });
        let spec = RunSpec::new(LEGACY_IMPORT_RECIPE, params)?;
        let created_text = format_utc(created_at);
        let artifacts = legacy_artifacts(&files);
        let artifact_bytes = artifacts.iter().fold(0u64, |total, artifact| {
            total.saturating_add(artifact.size_bytes)
        });

        let mut conn = db::open(self.control.path())?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(existing) = load_run_by_key(&tx, spec.run_key())? {
            let existing_artifacts = load_artifacts(&tx, &existing.run_id)?;
            tx.commit()?;
            return Ok(LegacyImportReport {
                run: existing,
                created: false,
                source_dir: root.to_path_buf(),
                source_label: label,
                content_sha256,
                artifacts: existing_artifacts,
                skipped,
                artifact_bytes,
            });
        }

        let run_id = spec.run_id().to_owned();
        let canonical = self.run_dir(&run_id)?;
        let staging = self.staging_dir(&run_id)?;
        remove_dir_if_exists_contained(&staging, &self.staging_root())?;
        remove_dir_if_exists_contained(&canonical, &self.runs_root())?;
        fs::create_dir_all(&staging).map_err(|source| io_at(&staging, source))?;

        let run = RunRecord {
            run_id,
            run_key: spec.run_key().to_owned(),
            recipe: spec.recipe().to_owned(),
            params: spec.params().clone(),
            status: RunStatus::Imported,
            origin: RunOrigin::Imported,
            source: Some(ImportSource {
                label: label.clone(),
                path: source_path.clone(),
            }),
            created_at: created_text.clone(),
            finished_at: Some(created_text.clone()),
            error: None,
        };

        let stage_result = (|| -> Result<(), RunError> {
            for (name, bytes) in &files {
                let relative_path = format!("{FILES_DIRNAME}/{name}");
                let target = resolve_contained_path(&staging, &relative_path, true)?;
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent).map_err(|source| io_at(parent, source))?;
                }
                let target = resolve_contained_path(&staging, &relative_path, true)?;
                atomic_write(&target, bytes)?;
            }
            let manifest = RunManifest::from_run(&run, artifacts.clone());
            self.write_manifest_in(&staging, &manifest)?;
            Ok(())
        })();
        if let Err(error) = stage_result {
            let _ = fs::remove_dir_all(&staging);
            return Err(error);
        }

        let db_result = (|| -> Result<(), RunError> {
            insert_run(&tx, &run, spec.canonical_params())?;
            for artifact in &artifacts {
                insert_artifact(&tx, &run.run_id, artifact, &created_text)?;
            }
            append_run_event(
                &tx,
                "stats.run.imported",
                Severity::Info,
                &run.run_id,
                json!({
                    "run_id": run.run_id.as_str(),
                    "run_key": run.run_key.as_str(),
                    "recipe": event_text(&run.recipe),
                    "source_label": event_text(&label),
                    "artifact_count": artifacts.len(),
                    "artifact_bytes": artifact_bytes,
                    "content_sha256": content_sha256.as_str(),
                }),
            )?;
            Ok(())
        })();
        if let Err(error) = db_result {
            drop(tx);
            let _ = fs::remove_dir_all(&staging);
            return Err(error);
        }
        if let Err(error) = fs::rename(&staging, &canonical) {
            drop(tx);
            let _ = fs::remove_dir_all(&staging);
            return Err(io_at(&canonical, error));
        }
        if let Err(error) = tx.commit() {
            let _ = fs::remove_dir_all(&canonical);
            return Err(RunError::Sqlite(error));
        }
        Ok(LegacyImportReport {
            run,
            created: true,
            source_dir: root.to_path_buf(),
            source_label: label,
            content_sha256,
            artifacts,
            skipped,
            artifact_bytes,
        })
    }

    fn current_run_dir(&self, run: &RunRecord) -> Result<PathBuf, RunError> {
        if run.status.is_active() {
            self.staging_dir(&run.run_id)
        } else {
            self.run_dir(&run.run_id)
        }
    }

    fn write_manifest_in(&self, run_dir: &Path, manifest: &RunManifest) -> Result<(), RunError> {
        let text = manifest.to_canonical_json()?;
        let relative = MANIFEST_FILENAME;
        let path = resolve_contained_path(run_dir, relative, true)?;
        atomic_write_create_parents(&path, text.as_bytes())?;
        Ok(())
    }

    fn read_manifest_in(&self, run_dir: &Path) -> Result<RunManifest, RunError> {
        let relative = MANIFEST_FILENAME;
        let manifest_path = run_dir.join(relative);
        let path =
            resolve_contained_path(run_dir, relative, false).map_err(|error| match error {
                RunError::PathMissing { .. } => RunError::ManifestMissing {
                    path: manifest_path.clone(),
                },
                other => other,
            })?;
        let text = fs::read_to_string(&path).map_err(|source| io_at(&path, source))?;
        let manifest: RunManifest =
            serde_json::from_str(&text).map_err(|source| RunError::ManifestInvalid {
                path: path.clone(),
                source,
            })?;
        manifest.validate()?;
        Ok(manifest)
    }

    fn cleanup_orphan_staging(&self) -> Result<(), RunError> {
        let conn = db::open_read_only(self.control.path())?;
        let running: BTreeSet<String> = {
            let mut statement = conn.prepare("SELECT run_id FROM runs WHERE status = 'running'")?;
            let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
            let mut running = BTreeSet::new();
            for row in rows {
                running.insert(row?);
            }
            running
        };
        let staging_root = self.staging_root();
        let entries = match fs::read_dir(&staging_root) {
            Ok(entries) => entries,
            Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(source) => return Err(io_at(&staging_root, source)),
        };
        for entry in entries {
            let entry = entry.map_err(|source| io_at(&staging_root, source))?;
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            if running.contains(name) || validate_run_id(name).is_err() {
                continue;
            }
            let path = entry.path();
            match fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
                    fs::remove_dir_all(&path).map_err(|source| io_at(&path, source))?;
                }
                Ok(_) => {}
                Err(source) if source.kind() == io::ErrorKind::NotFound => {}
                Err(source) => return Err(io_at(&path, source)),
            }
        }
        Ok(())
    }
}

const RUN_COLUMNS: &str = "\
    run_id, run_key, recipe, params_json, status, origin, source_label, source_path, \
    created_at, finished_at, error";

const ARTIFACT_COLUMNS: &str =
    "name, kind, relative_path, media_type, size_bytes, sha256, visible, sidecar_for";

fn insert_run(conn: &Connection, run: &RunRecord, params_json: &str) -> Result<(), RunError> {
    let (source_label, source_path) = match &run.source {
        Some(source) => (Some(source.label.as_str()), Some(source.path.as_str())),
        None => (None, None),
    };
    conn.execute(
        "INSERT INTO runs
            (run_id, run_key, recipe, params_json, status, origin, source_label, source_path,
             created_at, finished_at, error)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            run.run_id,
            run.run_key,
            run.recipe,
            params_json,
            run.status.as_str(),
            run.origin.as_str(),
            source_label,
            source_path,
            run.created_at,
            run.finished_at,
            run.error,
        ],
    )?;
    Ok(())
}

fn insert_artifact(
    conn: &Connection,
    run_id: &str,
    artifact: &ArtifactRecord,
    created_at: &str,
) -> Result<(), RunError> {
    conn.execute(
        "INSERT INTO run_artifacts
            (run_id, name, kind, relative_path, media_type, size_bytes, sha256, visible,
             sidecar_for, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            run_id,
            artifact.name,
            artifact.kind.as_str(),
            artifact.relative_path,
            artifact.media_type,
            i64::try_from(artifact.size_bytes).unwrap_or(i64::MAX),
            artifact.sha256,
            i64::from(artifact.visible),
            artifact.sidecar_for,
            created_at,
        ],
    )?;
    Ok(())
}

fn append_run_event(
    conn: &Connection,
    kind: &str,
    severity: Severity,
    run_id: &str,
    payload: Value,
) -> Result<(), RunError> {
    let event = NewEvent::new(kind, STATS_SOURCE, severity, payload).with_key(run_id);
    insert_event(conn, &event)?;
    Ok(())
}

fn load_run(conn: &Connection, run_id: &str) -> Result<Option<RunRecord>, RunError> {
    Ok(conn
        .query_row(
            &format!("SELECT {RUN_COLUMNS} FROM runs WHERE run_id = ?1"),
            params![run_id],
            row_to_run,
        )
        .optional()?)
}

fn load_run_by_key(conn: &Connection, run_key: &str) -> Result<Option<RunRecord>, RunError> {
    Ok(conn
        .query_row(
            &format!("SELECT {RUN_COLUMNS} FROM runs WHERE run_key = ?1"),
            params![run_key],
            row_to_run,
        )
        .optional()?)
}

fn require_run(conn: &Connection, run_id: &str) -> Result<RunRecord, RunError> {
    load_run(conn, run_id)?.ok_or_else(|| RunError::RunNotFound {
        run_id: run_id.to_owned(),
    })
}

fn load_all_runs(conn: &Connection) -> Result<Vec<RunRecord>, RunError> {
    let mut statement = conn.prepare(&format!(
        "SELECT {RUN_COLUMNS} FROM runs ORDER BY created_at DESC, rowid DESC"
    ))?;
    let rows = statement.query_map([], row_to_run)?;
    let mut runs = Vec::new();
    for row in rows {
        runs.push(row?);
    }
    Ok(runs)
}

fn load_artifacts(conn: &Connection, run_id: &str) -> Result<Vec<ArtifactRecord>, RunError> {
    let mut statement = conn.prepare(&format!(
        "SELECT {ARTIFACT_COLUMNS} FROM run_artifacts WHERE run_id = ?1 ORDER BY name ASC"
    ))?;
    let rows = statement.query_map(params![run_id], row_to_artifact)?;
    let mut artifacts = Vec::new();
    for row in rows {
        artifacts.push(row?);
    }
    Ok(artifacts)
}

fn load_artifact(
    conn: &Connection,
    run_id: &str,
    name: &str,
) -> Result<Option<ArtifactRecord>, RunError> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {ARTIFACT_COLUMNS} FROM run_artifacts WHERE run_id = ?1 AND name = ?2"
            ),
            params![run_id, name],
            row_to_artifact,
        )
        .optional()?)
}

fn require_artifact(
    conn: &Connection,
    run_id: &str,
    name: &str,
) -> Result<ArtifactRecord, RunError> {
    load_artifact(conn, run_id, name)?.ok_or_else(|| RunError::ArtifactNotFound {
        run_id: run_id.to_owned(),
        name: name.to_owned(),
    })
}

fn infer_sidecar_target(
    conn: &Connection,
    run_id: &str,
    name: &str,
) -> Result<Option<String>, RunError> {
    for candidate in sidecar_image_candidates(name) {
        if load_artifact(conn, run_id, &candidate)?.is_some() {
            return Ok(Some(candidate));
        }
    }
    Ok(None)
}

fn row_to_run(row: &Row<'_>) -> rusqlite::Result<RunRecord> {
    let run_id: String = row.get(0)?;
    let run_key: String = row.get(1)?;
    let recipe: String = row.get(2)?;
    let params_json: String = row.get(3)?;
    let params: Value = serde_json::from_str(&params_json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(error))
    })?;
    let status_raw: String = row.get(4)?;
    let status = RunStatus::parse(&status_raw).map_err(|message| {
        rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, message.into())
    })?;
    let origin_raw: String = row.get(5)?;
    let origin = RunOrigin::parse(&origin_raw).map_err(|message| {
        rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Text, message.into())
    })?;
    let source_label: Option<String> = row.get(6)?;
    let source_path: Option<String> = row.get(7)?;
    let source = match (source_label, source_path) {
        (Some(label), Some(path)) => Some(ImportSource { label, path }),
        (None, None) => None,
        _ => {
            return Err(rusqlite::Error::FromSqlConversionFailure(
                6,
                rusqlite::types::Type::Text,
                "run source_label/source_path must both be set or both NULL".into(),
            ));
        }
    };
    Ok(RunRecord {
        run_id,
        run_key,
        recipe,
        params,
        status,
        origin,
        source,
        created_at: row.get(8)?,
        finished_at: row.get(9)?,
        error: row.get(10)?,
    })
}

fn row_to_artifact(row: &Row<'_>) -> rusqlite::Result<ArtifactRecord> {
    let name: String = row.get(0)?;
    let kind_raw: String = row.get(1)?;
    let kind = ArtifactKind::parse(&kind_raw).map_err(|message| {
        rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, message.into())
    })?;
    let relative_path: String = row.get(2)?;
    let media_type: String = row.get(3)?;
    let size_raw: i64 = row.get(4)?;
    let size_bytes = u64::try_from(size_raw).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            4,
            rusqlite::types::Type::Integer,
            Box::new(error),
        )
    })?;
    let sha256: String = row.get(5)?;
    let visible_raw: i64 = row.get(6)?;
    let sidecar_for: Option<String> = row.get(7)?;
    Ok(ArtifactRecord {
        name,
        kind,
        relative_path,
        media_type,
        size_bytes,
        sha256,
        visible: visible_raw != 0,
        sidecar_for,
    })
}

fn remove_dir_if_exists_contained(path: &Path, root: &Path) -> Result<bool, RunError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(source) => return Err(io_at(path, source)),
    };
    if metadata.file_type().is_symlink() {
        return Err(RunError::PathEscape {
            path: path.to_path_buf(),
            root: root.to_path_buf(),
        });
    }
    if !metadata.is_dir() {
        return Err(RunError::NotDirectory {
            path: path.to_path_buf(),
        });
    }
    let canonical_root = fs::canonicalize(root).map_err(|source| io_at(root, source))?;
    let canonical_path = fs::canonicalize(path).map_err(|source| io_at(path, source))?;
    if !canonical_path.starts_with(&canonical_root)
        || canonical_path.parent() != Some(canonical_root.as_path())
    {
        return Err(RunError::PathEscape {
            path: path.to_path_buf(),
            root: root.to_path_buf(),
        });
    }
    fs::remove_dir_all(path).map_err(|source| io_at(path, source))?;
    Ok(true)
}

fn is_supported_legacy_extension(name: &str) -> bool {
    let extension = Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase);
    matches!(
        extension.as_deref(),
        Some("png" | "gif" | "txt" | "csv" | "json" | "md" | "markdown")
    )
}

fn scan_legacy_dir(
    root: &Path,
    directory: &Path,
    relative_prefix: &str,
    depth: usize,
    files: &mut BTreeMap<String, Vec<u8>>,
    skipped: &mut Vec<SkippedLegacyFile>,
) -> Result<(), RunError> {
    if depth > MAX_LEGACY_DEPTH {
        skipped.push(SkippedLegacyFile {
            path: relative_prefix.to_owned(),
            reason: "too_deep".to_owned(),
        });
        return Ok(());
    }
    let mut entries: Vec<fs::DirEntry> = Vec::new();
    for entry in fs::read_dir(directory).map_err(|source| io_at(directory, source))? {
        entries.push(entry.map_err(|source| io_at(directory, source))?);
    }
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let os_name = entry.file_name();
        let Some(name) = os_name.to_str() else {
            let relative = if relative_prefix.is_empty() {
                os_name.to_string_lossy().into_owned()
            } else {
                format!("{relative_prefix}/{}", os_name.to_string_lossy())
            };
            skipped.push(SkippedLegacyFile {
                path: relative,
                reason: "non_utf8_path".to_owned(),
            });
            continue;
        };
        let relative = if relative_prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{relative_prefix}/{name}")
        };
        if name.starts_with('.') {
            skipped.push(SkippedLegacyFile {
                path: relative,
                reason: "hidden".to_owned(),
            });
            continue;
        }
        if validate_relative_path(&relative).is_err() {
            skipped.push(SkippedLegacyFile {
                path: relative,
                reason: "invalid_path".to_owned(),
            });
            continue;
        }
        let path = entry.path();
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(source) if source.kind() == io::ErrorKind::NotFound => continue,
            Err(source) => return Err(io_at(&path, source)),
        };
        let file_type = metadata.file_type();
        if file_type.is_symlink() {
            skipped.push(SkippedLegacyFile {
                path: relative,
                reason: "symlink".to_owned(),
            });
            continue;
        }
        if file_type.is_dir() {
            scan_legacy_dir(root, &path, &relative, depth + 1, files, skipped)?;
            continue;
        }
        if !file_type.is_file() {
            skipped.push(SkippedLegacyFile {
                path: relative,
                reason: "not_regular_file".to_owned(),
            });
            continue;
        }
        if !is_supported_legacy_extension(&relative) {
            skipped.push(SkippedLegacyFile {
                path: relative,
                reason: "unsupported_extension".to_owned(),
            });
            continue;
        }
        let canonical = fs::canonicalize(&path).map_err(|source| io_at(&path, source))?;
        if !canonical.starts_with(root) {
            skipped.push(SkippedLegacyFile {
                path: relative,
                reason: "outside_source".to_owned(),
            });
            continue;
        }
        let bytes = fs::read(&path).map_err(|source| io_at(&path, source))?;
        files.insert(relative, bytes);
    }
    Ok(())
}

fn legacy_content_digest(files: &BTreeMap<String, Vec<u8>>) -> String {
    let mut hasher = Sha256::new();
    for (name, bytes) in files {
        hasher.update(name.as_bytes());
        hasher.update([0]);
        hasher.update(sha256_hex(bytes).as_bytes());
        hasher.update(b"\n");
    }
    digest_hex(&hasher.finalize())
}

fn legacy_artifacts(files: &BTreeMap<String, Vec<u8>>) -> Vec<ArtifactRecord> {
    files
        .iter()
        .map(|(name, bytes)| {
            let kind = classify_artifact_kind(name);
            let sidecar_for = if kind == ArtifactKind::Sidecar {
                sidecar_image_candidates(name)
                    .into_iter()
                    .find(|candidate| files.contains_key(candidate))
            } else {
                None
            };
            ArtifactRecord {
                name: name.clone(),
                kind,
                relative_path: format!("{FILES_DIRNAME}/{name}"),
                media_type: kind.media_type().to_owned(),
                size_bytes: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
                sha256: sha256_hex(bytes),
                visible: true,
                sidecar_for,
            }
        })
        .collect()
}

fn digest_hex(digest: &[u8]) -> String {
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut output, "{byte:02x}");
    }
    output
}
