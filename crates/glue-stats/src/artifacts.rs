//! Run artifact model, deterministic path containment and visible-artifact
//! ZIP building helpers for the Stats store (P4-16a).
//!
//! Artifact names are slash-separated relative paths inside a run's `files/`
//! directory. They are validated on the way in and every stored relative path
//! is re-validated and resolved without following symlinks on every read,
//! stream, manifest or bundle access. Rejected names include absolute paths,
//! backslashes, NULs, empty components, `.`/`..` components and symlink
//! escapes from the run directory.
//!
//! ZIP bundles contain only visible artifacts, in sorted entry-name order,
//! with fixed DOS-epoch timestamps (`1980-01-01T00:00:00`) and stored
//! (uncompressed) entries. Identical inputs therefore produce identical bytes.
//! Entry names are `<run_id>/<artifact_name>`; manifests are not included.

use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipWriter};

use crate::runs::{io_at, RunError};

/// Directory under the artifacts root holding canonical run directories.
pub const RUNS_DIRNAME: &str = "runs";
/// Staging directory under `runs/` holding in-progress run directories.
pub const STAGING_DIRNAME: &str = ".staging";
/// Directory inside a run directory holding artifact files.
pub const FILES_DIRNAME: &str = "files";
/// Manifest file name inside a run directory.
pub const MANIFEST_FILENAME: &str = "manifest.json";
/// Current manifest schema version.
pub const MANIFEST_SCHEMA_VERSION: u32 = 1;
/// Fixed timestamp used for every ZIP bundle entry.
pub const BUNDLE_ENTRY_TIMESTAMP: (u16, u8, u8, u8, u8, u8) = (1980, 1, 1, 0, 0, 0);

/// Stable artifact kind classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    /// PNG image (`image/png`).
    Png,
    /// GIF image or animation (`image/gif`).
    Gif,
    /// Same-stem text sidecar (`text/plain; charset=utf-8`).
    Sidecar,
    /// CSV table (`text/csv; charset=utf-8`).
    Csv,
    /// JSON document (`application/json`).
    Json,
    /// Markdown report (`text/markdown; charset=utf-8`).
    Markdown,
    /// Any other artifact (`application/octet-stream`).
    Other,
}

impl ArtifactKind {
    /// Stable lowercase string used in the database, manifest and API.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Gif => "gif",
            Self::Sidecar => "sidecar",
            Self::Csv => "csv",
            Self::Json => "json",
            Self::Markdown => "markdown",
            Self::Other => "other",
        }
    }

    /// True for PNG and GIF image kinds.
    pub const fn is_image(self) -> bool {
        matches!(self, Self::Png | Self::Gif)
    }

    /// Default media type for this kind.
    pub const fn media_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Gif => "image/gif",
            Self::Sidecar => "text/plain; charset=utf-8",
            Self::Csv => "text/csv; charset=utf-8",
            Self::Json => "application/json",
            Self::Markdown => "text/markdown; charset=utf-8",
            Self::Other => "application/octet-stream",
        }
    }

    /// Parses the stable lowercase spelling.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "png" => Ok(Self::Png),
            "gif" => Ok(Self::Gif),
            "sidecar" => Ok(Self::Sidecar),
            "csv" => Ok(Self::Csv),
            "json" => Ok(Self::Json),
            "markdown" => Ok(Self::Markdown),
            "other" => Ok(Self::Other),
            other => Err(format!("unknown artifact kind {other:?}")),
        }
    }
}

impl std::fmt::Display for ArtifactKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Classifies an artifact by its file extension (case-insensitive).
///
/// `.png` is [`ArtifactKind::Png`], `.gif` is [`ArtifactKind::Gif`], `.txt`
/// is [`ArtifactKind::Sidecar`], `.csv`/`.json`/`.md`/`.markdown` map to
/// their kinds and everything else is [`ArtifactKind::Other`]. Sidecar
/// association (same-stem image next to the `.txt`) is resolved separately
/// against the run's artifacts.
pub fn classify_artifact_kind(name: &str) -> ArtifactKind {
    let extension = Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase);
    match extension.as_deref() {
        Some("png") => ArtifactKind::Png,
        Some("gif") => ArtifactKind::Gif,
        Some("txt") => ArtifactKind::Sidecar,
        Some("csv") => ArtifactKind::Csv,
        Some("json") => ArtifactKind::Json,
        Some("md" | "markdown") => ArtifactKind::Markdown,
        _ => ArtifactKind::Other,
    }
}

/// Default media type for an artifact kind.
pub fn artifact_media_type(kind: ArtifactKind) -> &'static str {
    kind.media_type()
}

/// One immutable artifact row (also serialized in the run manifest).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactRecord {
    /// Logical slash-separated artifact name inside the run (unique per run).
    pub name: String,
    /// Classified artifact kind.
    pub kind: ArtifactKind,
    /// Stored path relative to the run directory (normally `files/<name>`).
    pub relative_path: String,
    /// Media type served with the artifact.
    pub media_type: String,
    /// Exact byte length.
    pub size_bytes: u64,
    /// Lowercase SHA-256 hex digest of the bytes.
    pub sha256: String,
    /// Whether the artifact belongs in visible bundles and gallery listings.
    pub visible: bool,
    /// For sidecars, the same-stem image artifact name it describes.
    pub sidecar_for: Option<String>,
}

/// Options used when adding an artifact to a running run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactOptions {
    /// Override extension-based kind classification.
    pub kind: Option<ArtifactKind>,
    /// Override the default media type for the chosen kind.
    pub media_type: Option<String>,
    /// Whether the artifact is visible in bundles (default `true`).
    pub visible: bool,
    /// Explicit sidecar association; inferred for same-stem `.txt` next to an
    /// existing image when omitted.
    pub sidecar_for: Option<String>,
}

impl Default for ArtifactOptions {
    fn default() -> Self {
        Self {
            kind: None,
            media_type: None,
            visible: true,
            sidecar_for: None,
        }
    }
}

impl ArtifactOptions {
    /// Default options (kind inferred, visible, no explicit media type or
    /// sidecar association).
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets an explicit artifact kind.
    pub fn kind(mut self, kind: ArtifactKind) -> Self {
        self.kind = Some(kind);
        self
    }

    /// Sets an explicit media type.
    pub fn media_type(mut self, media_type: impl Into<String>) -> Self {
        self.media_type = Some(media_type.into());
        self
    }

    /// Sets the visibility flag.
    pub fn visible(mut self, visible: bool) -> Self {
        self.visible = visible;
        self
    }

    /// Sets an explicit sidecar association.
    pub fn sidecar_for(mut self, image_name: impl Into<String>) -> Self {
        self.sidecar_for = Some(image_name.into());
        self
    }
}

/// Outcome of adding one artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactAddOutcome {
    /// Persisted artifact metadata.
    pub artifact: ArtifactRecord,
    /// False when an identical artifact name/hash was already present.
    pub created: bool,
}

/// Request for one run's artifacts in a visible bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleRequest {
    /// Run to bundle.
    pub run_id: String,
    /// Explicit artifact names to include, or `None` for every visible
    /// artifact of the run.
    pub artifacts: Option<Vec<String>>,
}

impl BundleRequest {
    /// Requests every visible artifact of `run_id`.
    pub fn run(run_id: impl Into<String>) -> Self {
        Self {
            run_id: run_id.into(),
            artifacts: None,
        }
    }

    /// Requests specific artifact names from `run_id`. Every named artifact
    /// must exist and be visible.
    pub fn artifacts<I, S>(run_id: impl Into<String>, artifacts: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            run_id: run_id.into(),
            artifacts: Some(artifacts.into_iter().map(Into::into).collect()),
        }
    }
}

/// One entry in a built visible bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleEntry {
    /// Deterministic ZIP entry name: `<run_id>/<artifact_name>`.
    pub entry_name: String,
    /// Owning run id.
    pub run_id: String,
    /// Artifact name inside the run.
    pub artifact_name: String,
    /// Artifact kind.
    pub kind: ArtifactKind,
    /// Exact uncompressed byte length.
    pub size_bytes: u64,
    /// Lowercase SHA-256 hex digest.
    pub sha256: String,
}

/// Built bundle bytes plus entry metadata (sorted by entry name).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleContent {
    /// Deterministic ZIP bytes.
    pub bytes: Vec<u8>,
    /// Entries in ZIP order.
    pub entries: Vec<BundleEntry>,
}

/// Summary returned after writing a bundle to disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleSummary {
    /// Path of the written ZIP file.
    pub path: PathBuf,
    /// ZIP file size in bytes.
    pub bytes: u64,
    /// Entries in ZIP order.
    pub entries: Vec<BundleEntry>,
}

impl BundleSummary {
    /// Entry names in bundle order.
    pub fn entry_names(&self) -> Vec<&str> {
        self.entries
            .iter()
            .map(|entry| entry.entry_name.as_str())
            .collect()
    }
}

/// Returns candidate image names for a `.txt` sidecar: first the image path
/// itself for `name.png.txt`, then `name.png`/`name.gif` for `name.txt`.
pub fn sidecar_image_candidates(name: &str) -> Vec<String> {
    let bytes = name.as_bytes();
    if bytes.len() < 4 || !bytes[bytes.len() - 4..].eq_ignore_ascii_case(b".txt") {
        return Vec::new();
    }
    let prefix = &name[..name.len() - 4];
    let mut candidates = Vec::new();
    if has_image_extension(prefix) {
        candidates.push(prefix.to_owned());
    }
    if !prefix.is_empty() {
        candidates.push(format!("{prefix}.png"));
        candidates.push(format!("{prefix}.gif"));
    }
    let mut unique = Vec::new();
    for candidate in candidates {
        if !unique.contains(&candidate) {
            unique.push(candidate);
        }
    }
    unique
}

fn has_image_extension(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".png") || lower.ends_with(".gif")
}

/// Validates a slash-separated relative path: non-empty, at most 1024 bytes,
/// no leading/trailing slash, no empty/`.`/`..` components, no backslash,
/// NUL or control characters.
pub fn validate_relative_path(path: &str) -> Result<(), RunError> {
    check_relative_path(path).map_err(|reason| RunError::InvalidPath {
        path: path.to_owned(),
        reason,
    })
}

fn check_relative_path(path: &str) -> Result<(), &'static str> {
    if path.is_empty() {
        return Err("path must not be empty");
    }
    if path.len() > 1024 {
        return Err("path is longer than 1024 bytes");
    }
    if path.starts_with('/') || path.ends_with('/') {
        return Err("path must not start or end with `/`");
    }
    if path.contains('\\') {
        return Err("path must not contain backslashes");
    }
    if path.chars().any(|ch| ch == '\0' || ch.is_control()) {
        return Err("path must not contain NUL or control characters");
    }
    for component in path.split('/') {
        if component.is_empty() {
            return Err("path must not contain empty components");
        }
        if component == "." || component == ".." {
            return Err("path must not contain `.` or `..` components");
        }
    }
    Ok(())
}

/// Validates a logical artifact name (a relative path under the run's files
/// directory).
pub fn validate_artifact_name(name: &str) -> Result<(), RunError> {
    check_relative_path(name).map_err(|reason| RunError::InvalidArtifactName {
        name: name.to_owned(),
        reason,
    })
}

/// Validates a canonical run id: non-empty, at most 128 ASCII alphanumeric,
/// `-` or `_` characters. Generated ids are 64 lowercase hex characters.
pub fn validate_run_id(run_id: &str) -> Result<(), RunError> {
    if run_id.is_empty()
        || run_id.len() > 128
        || !run_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err(RunError::InvalidRunId {
            run_id: run_id.to_owned(),
        });
    }
    Ok(())
}

/// Resolves `relative` under `root` while rejecting invalid paths, symlinks
/// in any existing component and any canonical escape from `root`.
///
/// For reads (`for_write == false`) every component must already exist and
/// the final component must not be a symlink. For writes missing trailing
/// components are allowed; the existing ancestor must canonicalize inside
/// `root`. The returned path is `root.join(relative)` after validation; the
/// caller creates missing directories as needed.
pub fn resolve_contained_path(
    root: &Path,
    relative: &str,
    for_write: bool,
) -> Result<PathBuf, RunError> {
    validate_relative_path(relative)?;
    let root_meta = fs::metadata(root).map_err(|source| io_at(root, source))?;
    if !root_meta.is_dir() {
        return Err(RunError::NotDirectory {
            path: root.to_path_buf(),
        });
    }
    let root_canonical = fs::canonicalize(root).map_err(|source| io_at(root, source))?;
    let components: Vec<&str> = relative.split('/').collect();
    let mut current = root.to_path_buf();
    for (index, component) in components.iter().enumerate() {
        current.push(component);
        let is_last = index + 1 == components.len();
        match fs::symlink_metadata(&current) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(RunError::PathEscape {
                        path: current,
                        root: root.to_path_buf(),
                    });
                }
                if !is_last && !meta.is_dir() {
                    return Err(RunError::NotDirectory { path: current });
                }
                if is_last && meta.is_dir() {
                    return Err(RunError::NotDirectory { path: current });
                }
            }
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                if !for_write {
                    return Err(RunError::PathMissing { path: current });
                }
                break;
            }
            Err(source) => return Err(io_at(&current, source)),
        }
    }

    // Re-walk the existing prefix to canonicalize it and confirm containment.
    let mut existing = root.to_path_buf();
    for component in &components {
        let candidate = existing.join(component);
        match fs::symlink_metadata(&candidate) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(RunError::PathEscape {
                    path: candidate,
                    root: root.to_path_buf(),
                });
            }
            Ok(_) => existing = candidate,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => break,
            Err(source) => return Err(io_at(candidate, source)),
        }
    }
    let canonical_existing =
        fs::canonicalize(&existing).map_err(|source| io_at(&existing, source))?;
    if !canonical_existing.starts_with(&root_canonical) {
        return Err(RunError::PathEscape {
            path: existing,
            root: root.to_path_buf(),
        });
    }
    Ok(root.join(relative))
}

/// Encodes sorted bundle entries into deterministic ZIP bytes.
///
/// Entries are written in sorted `entry_name` order with fixed
/// `1980-01-01 00:00:00` timestamps, stored compression and `0644` Unix
/// permissions. Duplicate entry names are rejected before this helper is
/// called.
pub fn encode_bundle_zip(entries: &[(&str, &[u8])]) -> Result<Vec<u8>, RunError> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let timestamp = DateTime::from_date_and_time(
        BUNDLE_ENTRY_TIMESTAMP.0,
        BUNDLE_ENTRY_TIMESTAMP.1,
        BUNDLE_ENTRY_TIMESTAMP.2,
        BUNDLE_ENTRY_TIMESTAMP.3,
        BUNDLE_ENTRY_TIMESTAMP.4,
        BUNDLE_ENTRY_TIMESTAMP.5,
    )
    .unwrap_or_default();
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .last_modified_time(timestamp)
        .unix_permissions(0o644);
    for (name, bytes) in entries {
        writer.start_file(*name, options)?;
        writer.write_all(bytes)?;
    }
    Ok(writer.finish()?.into_inner())
}

/// Lowercase SHA-256 hex digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut output, "{byte:02x}");
    }
    output
}
