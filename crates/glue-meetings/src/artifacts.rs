//! Mirko artifact metadata, bounded blob streaming, safe materialization,
//! allow-listed open abstraction and upload/import handling (S6-28).
//!
//! This module is the domain-layer service behind the legacy Mirko artifact
//! surface (`GET /api/artifacts/{id}` stream, `POST /api/artifacts/{id}/open`,
//! workbook/agenda upload handling) without owning HTTP routes, SSE adapters
//! or a UI. It builds on S6-04 [`BlobStore`] and containment helpers, the
//! portable [`MeetingFolder`] layout and the existing `artifact`/`blob` tables.
//!
//! # Metadata and listing
//!
//! [`ArtifactMetadata`] exposes the complete `artifact` row plus inferred
//! `media_type`/`content_type`, best-known `size`, local `blob_size` and a
//! typed [`ArtifactAvailability`]. When a `blob_hash` is present the blob file
//! is inspected below `cache/blobs` with symlink checks and its SHA-256 digest
//! is verified by streaming the file in bounded chunks. Availability values:
//!
//! * `available` — blob exists, is a regular non-symlink file and matches its
//!   digest (`blob_verified = true`);
//! * `remote` — no blob hash, artifact status `remote`/`pending`;
//! * `failed` — no blob hash, artifact status `failed`;
//! * `missing_blob` — a blob hash is recorded but the file is absent;
//! * `corrupt_blob` — blob file exists but its digest is wrong, the hash is
//!   malformed, or the blob path is not a regular file;
//! * `unsafe` — a symlink/containment violation was found in the blob store;
//! * `unavailable` — no blob hash and another status (for example `missing`).
//!
//! [`ArtifactListQuery`] filters by TDoc, draft flag, kind, status, exact or
//! prefix logical path and ephemeral flag. Results are deterministic:
//! `ORDER BY logical_path ASC, id ASC`. [`ArtifactService::get_artifact`] uses
//! typed [`ArtifactError::NotFound`].
//!
//! # Blob streaming and reads
//!
//! [`ArtifactStream`] opens a verified blob handle with a bounded chunk size.
//! [`ArtifactStream::read_chunk`] returns at most the configured chunk size
//! (default [`DEFAULT_ARTIFACT_CHUNK_SIZE`], capped by
//! [`MAX_ARTIFACT_CHUNK_SIZE`]), and never buffers the whole file. The blob
//! digest is verified by streaming on open, so corrupt blobs are rejected
//! before any bytes are returned. [`ArtifactService::read_bytes`] performs a
//! full read bounded by [`ArtifactReadOptions::max_bytes`] (default
//! [`DEFAULT_MAX_ARTIFACT_READ_BYTES`]); [`ArtifactService::read_range`] reads
//! a bounded byte range after full digest verification. Missing blobs,
//! corrupt blobs, symlink/containment violations and oversized reads return
//! typed [`ArtifactError`] variants (`NotFound`, `MissingBlob`, `CorruptBlob`,
//! `UnsafePath`, `TooLarge`). Files are opened read-only and dropped with the
//! stream handle; no file descriptor or temporary file is left behind.
//!
//! # Safe materialization
//!
//! [`ArtifactService::materialize`] copies or links a verified blob below one
//! of the owned folder roots:
//!
//! * [`MaterializeRoot::Mirror`] → `cache/mirror` (default destination is the
//!   artifact's validated `logical_path`);
//! * [`MaterializeRoot::Imports`] → `imports` (default destination is the
//!   validated `filename`);
//! * [`MaterializeRoot::Exports`] → `exports` (default destination is the
//!   validated `filename`).
//!
//! Destination paths must pass [`crate::blobs::validate_relative_path`] and
//! every existing parent component is checked for symlinks. Relative symlink
//! mode is allowed only under `cache/mirror` and uses the S6-04
//! [`materialize_relative_symlink`] helper; existing symlinks/files are
//! replaced atomically when `replace = true` (the default) and reported as
//! [`ArtifactError::AlreadyExists`] when `replace = false`. Copy mode streams
//! the verified blob to a unique `0600` temporary file in the destination
//! directory, fsyncs it, verifies the copied digest/size and atomically
//! renames it over the target. Existing regular files or symlinks at the final
//! target are replaced atomically when `replace = true` (a symlink is replaced
//! itself, never its target); directories and other non-regular targets are
//! rejected. With `replace = true`, an existing regular file with identical
//! content is reused (`reused = true`) instead of rewritten. Missing/corrupt
//! blobs fail before
//! any destination or temporary file is created. [`ensure_cached_file`]
//! materializes a verified copy under `cache/mirror` using the logical path.
//!
//! # Allow-listed open abstraction
//!
//! [`ArtifactOpenService`] validates an [`ArtifactOpenRequest`] (artifact id
//! or a folder-relative path) and returns [`ArtifactOpenOutcome`]. It never
//! spawns a shell or OS opener. The service defaults to
//! [`ArtifactOpenMode::Headless`] for server processes: valid requests return
//! `Unavailable { reason: "headless" }`. An explicit
//! [`ArtifactOpenMode::Interactive`] service returns `Allowed` for safe,
//! existing files.
//!
//! Allowed path roots are exactly `cache/blobs/<sha256>`, `cache/mirror/...`,
//! `imports/...` and `exports/...`. Absolute paths, `..`, `.`, backslashes,
//! control characters and symlink escapes are rejected with
//! [`ArtifactError::UnsafePath`]. Intermediate components may never be
//! symlinks. A final symlink below `cache/mirror` is allowed only when its
//! canonical target is a regular file inside one of the four owned roots.
//! Openable artifact kinds are `agenda_html`, `allocation_excel`,
//! `working_draft`, `inbox_document` and `remote_file`; openable extensions
//! are [`ALLOWED_OPEN_EXTENSIONS`] (documents, spreadsheets, presentations,
//! text/markdown/HTML/JSON, PNG/GIF and ZIP). Explicit paths must have an
//! allow-listed extension; explicit blob paths inherit kind/extension from the
//! artifact referencing that blob. Other extensions/kinds are rejected with
//! [`ArtifactError::OpenDenied`]. Missing artifact ids/paths are
//! [`ArtifactError::NotFound`]; in interactive mode an artifact whose blob is
//! absent returns `Unavailable { reason: "missing_blob" }`, while corrupt or
//! unsafe blobs return typed errors.
//!
//! ## S6-29/S6-30 HTTP/session mapping
//!
//! * `GET /api/artifacts/{id}`: call [`ArtifactService::get_artifact`] for
//!   headers (`Content-Type` from `content_type`, `Content-Disposition` from
//!   `filename`) and [`ArtifactService::open_stream`] (or `read_range` for
//!   `Range` requests). Stream [`ArtifactChunk::data`] without collecting.
//!   Map `NotFound` → 404, `MissingBlob` → 404/409, `CorruptBlob` → 409/500,
//!   `UnsafePath` → 400, `TooLarge` → 413.
//! * `POST /api/artifacts/{id}/open`: construct
//!   [`ArtifactOpenService::new`] (headless in server mode) and serialize
//!   [`ArtifactOpenOutcome`]; return `Unavailable` as a typed JSON response
//!   (never launch a process server-side). A desktop/interactive layer may use
//!   `ArtifactOpenService::with_mode(..., Interactive)` to obtain the
//!   allow-listed relative path.
//! * `POST /api/import/excel` / agenda upload: call
//!   [`ArtifactService::save_upload`] or `import_uploaded_file` first (safe
//!   filename, size limit, optional extension allow-list, atomic `0600`
//!   write under `imports/`), then hand the returned bytes/path to the S6-27
//!   runtime ingest operations.
//!
//! # Upload/import handling
//!
//! [`ArtifactService::save_upload`] and `import_uploaded_file` write into
//! `imports/` (optionally a validated relative `subdir`). Filenames are
//! trimmed and must be plain names: no separators, `..`/`.` components,
//! leading dot, control/NUL characters or overlong components. Size is bounded
//! by [`UploadOptions::max_bytes`] (default [`DEFAULT_MAX_UPLOAD_BYTES`]),
//! optional extension allow-listing is case-insensitive, existing files are
//! rejected unless `overwrite = true`, and writes are atomic `0600` temporary
//! files published by rename. Existing symlinks/directories at the target are
//! rejected. `import_uploaded_file` streams the source without modifying it
//! and rejects non-regular/symlink sources.

#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{params_from_iter, types::Value as SqlValue, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::blobs::{
    is_valid_digest, materialize_relative_symlink, resolve_contained_read, validate_relative_path,
    BlobError, BlobStore, ContainmentError, BLOB_CHUNK_SIZE, MAX_COMPONENT_LEN,
};
use crate::db::MirkoDbError;
use crate::folder::{MeetingFolder, MeetingFolderError};

/// Default maximum bytes returned by a full artifact read (64 MiB).
pub const DEFAULT_MAX_ARTIFACT_READ_BYTES: u64 = 64 * 1024 * 1024;
/// Default maximum bytes accepted by an upload/import (64 MiB).
pub const DEFAULT_MAX_UPLOAD_BYTES: u64 = 64 * 1024 * 1024;
/// Default chunk size for artifact streaming (64 KiB).
pub const DEFAULT_ARTIFACT_CHUNK_SIZE: usize = 64 * 1024;
/// Largest accepted streaming chunk size (8 MiB).
pub const MAX_ARTIFACT_CHUNK_SIZE: usize = 8 * 1024 * 1024;
/// Internal copy buffer size for streaming verification/copies (1 MiB).
const COPY_BUFFER_SIZE: usize = BLOB_CHUNK_SIZE;

/// Owned folder-relative roots that may be opened through the allow-list.
pub const ALLOWED_OPEN_ROOTS: [&str; 4] = ["cache/blobs", "cache/mirror", "imports", "exports"];
/// Artifact kinds that may be opened through [`ArtifactOpenService`].
pub const ALLOWED_OPEN_KINDS: [&str; 5] = [
    "agenda_html",
    "allocation_excel",
    "working_draft",
    "inbox_document",
    "remote_file",
];
/// Document/media extensions that may be opened (lowercase, without dots).
pub const ALLOWED_OPEN_EXTENSIONS: [&str; 16] = [
    "doc", "docx", "pdf", "rtf", "xls", "xlsx", "ppt", "pptx", "txt", "md", "htm", "html", "json",
    "png", "gif", "zip",
];
/// Reason used when [`ArtifactOpenService`] runs in headless/server mode.
pub const OPEN_UNAVAILABLE_HEADLESS: &str = "headless";
/// Reason used when an interactive open targets an artifact with no blob.
pub const OPEN_UNAVAILABLE_MISSING_BLOB: &str = "missing_blob";

static NEXT_ARTIFACT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

const ARTIFACT_COLUMNS: &str = "id, kind, logical_path, filename, tdoc_number, blob_hash, \
    remote_size, remote_mtime, first_seen_at, last_seen_at, source_kind, endpoint_id, \
    is_ephemeral, status, raw_meta";

/// Typed errors from artifact metadata, streaming, materialization, open and
/// upload operations.
#[derive(Debug, Error)]
pub enum ArtifactError {
    #[error(transparent)]
    Folder(#[from] MeetingFolderError),

    #[error(transparent)]
    Db(#[from] MirkoDbError),

    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),

    #[error(transparent)]
    Blob(#[from] BlobError),

    #[error(transparent)]
    Containment(#[from] ContainmentError),

    #[error(transparent)]
    Json(#[from] serde_json::Error),

    #[error("{kind} not found: {id}")]
    NotFound { kind: &'static str, id: String },

    #[error("missing blob for artifact {artifact_id:?} ({hash:?})")]
    MissingBlob {
        artifact_id: Option<i64>,
        hash: Option<String>,
    },

    #[error("corrupt blob for artifact {artifact_id:?} ({hash:?}): {reason}")]
    CorruptBlob {
        artifact_id: Option<i64>,
        hash: Option<String>,
        reason: String,
    },

    #[error("unsafe artifact path {path:?}: {reason}")]
    UnsafePath { path: String, reason: String },

    #[error("artifact is {actual} bytes, exceeding the limit of {limit} bytes")]
    TooLarge {
        artifact_id: Option<i64>,
        hash: Option<String>,
        limit: u64,
        actual: u64,
    },

    #[error("open denied for {path:?}: {reason}")]
    OpenDenied {
        path: Option<String>,
        reason: String,
    },

    #[error("destination already exists: {path}")]
    AlreadyExists { path: String },

    #[error("invalid artifact request: {0}")]
    InvalidRequest(String),

    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

impl ArtifactError {
    fn not_found(kind: &'static str, id: impl Into<String>) -> Self {
        Self::NotFound {
            kind,
            id: id.into(),
        }
    }

    fn unsafe_path(path: impl Into<String>, reason: impl Into<String>) -> Self {
        Self::UnsafePath {
            path: path.into(),
            reason: reason.into(),
        }
    }
}

/// Availability of an artifact's cached blob.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactAvailability {
    Available,
    Remote,
    Failed,
    MissingBlob,
    CorruptBlob,
    Unsafe,
    Unavailable,
}

/// Complete artifact metadata plus inferred media type and blob availability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactMetadata {
    pub id: i64,
    pub kind: String,
    pub logical_path: String,
    pub filename: String,
    pub tdoc_number: Option<String>,
    pub blob_hash: Option<String>,
    pub remote_size: Option<i64>,
    pub remote_mtime: Option<String>,
    pub first_seen_at: String,
    pub last_seen_at: String,
    pub source_kind: String,
    pub endpoint_id: Option<String>,
    pub is_ephemeral: bool,
    pub status: String,
    /// Parsed `raw_meta` JSON; invalid JSON is preserved as a JSON string.
    pub raw_meta: Option<Value>,
    /// Best-known size: local blob file size when present, otherwise a
    /// non-negative `remote_size`.
    pub size: Option<u64>,
    /// Actual local blob file size when a regular blob file exists.
    pub blob_size: Option<u64>,
    /// `true` only when the blob digest was verified during metadata loading.
    pub blob_verified: bool,
    pub availability: ArtifactAvailability,
    /// Inferred MIME media type.
    pub media_type: String,
    /// Alias of `media_type` for HTTP `Content-Type` use.
    pub content_type: String,
}

/// Deterministic filter for artifact listing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ArtifactListQuery {
    pub tdoc_number: Option<String>,
    /// `Some(true)` selects `working_draft` artifacts; `Some(false)` excludes
    /// them.
    pub draft: Option<bool>,
    pub kind: Option<String>,
    pub status: Option<String>,
    pub logical_path: Option<String>,
    pub logical_path_prefix: Option<String>,
    pub is_ephemeral: Option<bool>,
}

/// Options for bounded artifact reads and streams.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ArtifactReadOptions {
    /// Maximum bytes accepted by full reads / stream opens.
    pub max_bytes: u64,
    /// Chunk size returned by [`ArtifactStream::read_chunk`].
    pub chunk_size: usize,
}

impl Default for ArtifactReadOptions {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_ARTIFACT_READ_BYTES,
            chunk_size: DEFAULT_ARTIFACT_CHUNK_SIZE,
        }
    }
}

impl ArtifactReadOptions {
    fn validate(&self) -> Result<(), ArtifactError> {
        if self.chunk_size == 0 {
            return Err(ArtifactError::InvalidRequest(
                "chunk_size must be greater than zero".to_owned(),
            ));
        }
        if self.chunk_size > MAX_ARTIFACT_CHUNK_SIZE {
            return Err(ArtifactError::InvalidRequest(format!(
                "chunk_size {} exceeds maximum {}",
                self.chunk_size, MAX_ARTIFACT_CHUNK_SIZE
            )));
        }
        Ok(())
    }
}

/// Metadata describing an opened artifact stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactStreamInfo {
    pub artifact_id: i64,
    pub blob_hash: String,
    pub filename: String,
    pub content_type: String,
    pub media_type: String,
    pub size: u64,
    pub verified: bool,
}

/// One bounded chunk read from an [`ArtifactStream`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactChunk {
    pub offset: u64,
    pub data: Vec<u8>,
    pub eof: bool,
}

/// Result of a full bounded artifact read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactBytes {
    pub artifact_id: i64,
    pub blob_hash: String,
    pub filename: String,
    pub content_type: String,
    pub media_type: String,
    pub size: u64,
    pub bytes: Vec<u8>,
    pub verified: bool,
}

/// Result of a bounded range read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactRange {
    pub artifact_id: i64,
    pub blob_hash: String,
    pub filename: String,
    pub content_type: String,
    pub media_type: String,
    pub offset: u64,
    pub length: u64,
    pub total_size: u64,
    pub bytes: Vec<u8>,
    pub verified: bool,
}

/// A verified, bounded chunk reader over one artifact blob.
///
/// Opening verifies the digest by streaming the blob in fixed chunks; the
/// returned handle owns its read-only file descriptor and closes it on drop.
#[derive(Debug)]
pub struct ArtifactStream {
    info: ArtifactStreamInfo,
    file: File,
    chunk_size: usize,
    offset: u64,
}

impl ArtifactStream {
    /// Stream metadata (hash, size, media type, filename).
    pub fn info(&self) -> &ArtifactStreamInfo {
        &self.info
    }

    /// Artifact id.
    pub fn artifact_id(&self) -> i64 {
        self.info.artifact_id
    }

    /// Lowercase SHA-256 blob hash.
    pub fn blob_hash(&self) -> &str {
        &self.info.blob_hash
    }

    /// Blob size in bytes.
    pub fn size(&self) -> u64 {
        self.info.size
    }

    /// Inferred MIME content type.
    pub fn content_type(&self) -> &str {
        &self.info.content_type
    }

    /// Original artifact filename.
    pub fn filename(&self) -> &str {
        &self.info.filename
    }

    /// Whether the digest was verified when the stream was opened.
    pub fn verified(&self) -> bool {
        self.info.verified
    }

    /// Read the next bounded chunk, or `Ok(None)` at end of file.
    pub fn read_chunk(&mut self) -> Result<Option<ArtifactChunk>, ArtifactError> {
        if self.offset >= self.info.size {
            return Ok(None);
        }
        let remaining = self.info.size - self.offset;
        let target = usize::try_from(remaining)
            .unwrap_or(usize::MAX)
            .min(self.chunk_size);
        let mut buffer = vec![0u8; target];
        let mut filled = 0usize;
        while filled < target {
            let read =
                self.file
                    .read(&mut buffer[filled..])
                    .map_err(|source| ArtifactError::Io {
                        path: PathBuf::from(format!("blob {}", self.info.blob_hash)),
                        source,
                    })?;
            if read == 0 {
                break;
            }
            filled += read;
        }
        if filled == 0 {
            return Err(ArtifactError::CorruptBlob {
                artifact_id: Some(self.info.artifact_id),
                hash: Some(self.info.blob_hash.clone()),
                reason: format!(
                    "blob ended early at offset {} of {} bytes",
                    self.offset, self.info.size
                ),
            });
        }
        buffer.truncate(filled);
        let start = self.offset;
        self.offset += filled as u64;
        let eof = self.offset >= self.info.size;
        Ok(Some(ArtifactChunk {
            offset: start,
            data: buffer,
            eof,
        }))
    }

    /// Collect all remaining bytes, using the configured chunk size.
    pub fn collect_bytes(&mut self) -> Result<Vec<u8>, ArtifactError> {
        let capacity = usize::try_from(self.info.size).unwrap_or(0);
        let mut output = Vec::with_capacity(capacity.min(1024 * 1024));
        while let Some(chunk) = self.read_chunk()? {
            output.extend_from_slice(&chunk.data);
        }
        Ok(output)
    }
}

/// Owned folder roots accepted for materialization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaterializeRoot {
    Mirror,
    Imports,
    Exports,
}

impl MaterializeRoot {
    /// Folder-relative root path.
    pub fn relative_root(self) -> &'static str {
        match self {
            Self::Mirror => "cache/mirror",
            Self::Imports => "imports",
            Self::Exports => "exports",
        }
    }
}

fn default_materialize_root() -> MaterializeRoot {
    MaterializeRoot::Mirror
}

fn default_true() -> bool {
    true
}

/// How [`ArtifactService::materialize`] publishes the blob.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaterializeMode {
    Copy,
    Symlink,
}

/// Request to materialize one artifact below an owned folder root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaterializeRequest {
    pub artifact_id: i64,
    #[serde(default = "default_materialize_root")]
    pub root: MaterializeRoot,
    /// Destination path relative to the selected root. Defaults to the
    /// artifact `logical_path` for `Mirror`, or `filename` for `Imports` /
    /// `Exports`.
    pub relative_path: Option<String>,
    #[serde(default = "default_materialize_mode")]
    pub mode: MaterializeMode,
    /// Replace an existing file/symlink atomically. When `false`, an existing
    /// destination returns [`ArtifactError::AlreadyExists`].
    #[serde(default = "default_true")]
    pub replace: bool,
}

fn default_materialize_mode() -> MaterializeMode {
    MaterializeMode::Copy
}

impl MaterializeRequest {
    /// Symlink request into `cache/mirror` using the logical path.
    pub fn mirror_symlink(artifact_id: i64) -> Self {
        Self {
            artifact_id,
            root: MaterializeRoot::Mirror,
            relative_path: None,
            mode: MaterializeMode::Symlink,
            replace: true,
        }
    }

    /// Copy request into an owned root with an explicit relative path.
    pub fn copy(artifact_id: i64, root: MaterializeRoot, relative_path: &str) -> Self {
        Self {
            artifact_id,
            root,
            relative_path: Some(relative_path.to_owned()),
            mode: MaterializeMode::Copy,
            replace: true,
        }
    }
}

/// Result of materializing one artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaterializedArtifact {
    pub artifact_id: i64,
    pub root: MaterializeRoot,
    /// Folder-relative POSIX path (for example `cache/mirror/Inbox/a.docx`).
    pub relative_path: String,
    pub mode: MaterializeMode,
    pub blob_hash: String,
    pub size: u64,
    pub filename: String,
    pub content_type: String,
    pub media_type: String,
    /// `true` when an existing destination already matched the requested
    /// content/link and was not rewritten.
    pub reused: bool,
}

/// Open behavior mode for [`ArtifactOpenService`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactOpenMode {
    /// Server/headless mode: valid requests return `Unavailable`.
    #[default]
    Headless,
    /// Interactive/desktop layer mode: valid requests return `Allowed`.
    Interactive,
}

/// Request to open an artifact by id or by allow-listed relative path.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ArtifactOpenRequest {
    pub artifact_id: Option<i64>,
    pub relative_path: Option<String>,
}

impl ArtifactOpenRequest {
    pub fn by_id(artifact_id: i64) -> Self {
        Self {
            artifact_id: Some(artifact_id),
            relative_path: None,
        }
    }

    pub fn by_path(relative_path: impl Into<String>) -> Self {
        Self {
            artifact_id: None,
            relative_path: Some(relative_path.into()),
        }
    }
}

/// Typed outcome of an allow-listed open request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ArtifactOpenOutcome {
    Allowed {
        artifact_id: Option<i64>,
        relative_path: String,
        content_type: String,
        filename: Option<String>,
        size: Option<u64>,
        blob_hash: Option<String>,
    },
    Unavailable {
        artifact_id: Option<i64>,
        relative_path: Option<String>,
        reason: String,
    },
}

/// Options for safe upload/import handling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UploadOptions {
    pub max_bytes: u64,
    /// Optional lowercase extension allow-list (with or without leading dot).
    /// `None` accepts any safe filename extension.
    pub allowed_extensions: Option<Vec<String>>,
    /// Replace an existing regular file at the destination.
    pub overwrite: bool,
    /// Optional validated relative subdirectory below `imports/`.
    pub subdir: Option<String>,
}

impl Default for UploadOptions {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_UPLOAD_BYTES,
            allowed_extensions: None,
            overwrite: false,
            subdir: None,
        }
    }
}

/// Metadata returned after a safe upload/import write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadedArtifact {
    pub filename: String,
    /// Folder-relative POSIX path (`imports/...`).
    pub relative_path: String,
    pub size: u64,
    pub sha256: String,
    pub content_type: String,
    pub media_type: String,
    pub overwritten: bool,
}

/// Artifact domain service bound to one portable meeting folder.
#[derive(Debug, Clone)]
pub struct ArtifactService<'a> {
    folder: &'a MeetingFolder,
    blobs: BlobStore,
}

impl<'a> ArtifactService<'a> {
    /// Create a service for `folder` using its `cache/blobs` store.
    pub fn new(folder: &'a MeetingFolder) -> Self {
        let blobs = BlobStore::new(folder.blobs_dir());
        Self { folder, blobs }
    }

    /// Folder bound to this service.
    pub fn folder(&self) -> &'a MeetingFolder {
        self.folder
    }

    /// Blob store used by this service.
    pub fn blobs(&self) -> &BlobStore {
        &self.blobs
    }

    /// List artifacts matching `query` in deterministic `(logical_path, id)`
    /// order.
    pub fn list(&self, query: &ArtifactListQuery) -> Result<Vec<ArtifactMetadata>, ArtifactError> {
        let connection = self.folder.open_db_read_only()?;
        let rows = load_artifact_rows(&connection, query)?;
        let mut output = Vec::with_capacity(rows.len());
        for row in rows {
            output.push(metadata_from_row(row, &self.blobs));
        }
        Ok(output)
    }

    /// Fetch one artifact by id or return [`ArtifactError::NotFound`].
    pub fn get(&self, artifact_id: i64) -> Result<ArtifactMetadata, ArtifactError> {
        let connection = self.folder.open_db_read_only()?;
        let row = load_artifact_row(&connection, artifact_id)?
            .ok_or_else(|| ArtifactError::not_found("artifact", artifact_id.to_string()))?;
        Ok(metadata_from_row(row, &self.blobs))
    }

    /// Open a bounded, digest-verified chunk stream over an artifact blob.
    pub fn open_stream(
        &self,
        artifact_id: i64,
        options: &ArtifactReadOptions,
    ) -> Result<ArtifactStream, ArtifactError> {
        options.validate()?;
        let connection = self.folder.open_db_read_only()?;
        let row = load_artifact_row(&connection, artifact_id)?
            .ok_or_else(|| ArtifactError::not_found("artifact", artifact_id.to_string()))?;
        let hash = row.blob_hash.ok_or_else(|| ArtifactError::MissingBlob {
            artifact_id: Some(artifact_id),
            hash: None,
        })?;
        let verified = verified_blob_path(
            &self.blobs,
            &hash,
            Some(artifact_id),
            Some(options.max_bytes),
            true,
        )?;
        let file = File::open(&verified.path).map_err(|source| ArtifactError::Io {
            path: verified.path.clone(),
            source,
        })?;
        let media_type = infer_media_type(&row.filename, Some(&row.kind)).to_owned();
        let info = ArtifactStreamInfo {
            artifact_id,
            blob_hash: hash,
            filename: row.filename,
            content_type: media_type.clone(),
            media_type,
            size: verified.size,
            verified: verified.verified,
        };
        Ok(ArtifactStream {
            info,
            file,
            chunk_size: options.chunk_size,
            offset: 0,
        })
    }

    /// Read the full artifact blob, bounded by `options.max_bytes`.
    pub fn read_bytes(
        &self,
        artifact_id: i64,
        options: &ArtifactReadOptions,
    ) -> Result<ArtifactBytes, ArtifactError> {
        let mut stream = self.open_stream(artifact_id, options)?;
        let bytes = stream.collect_bytes()?;
        let info = stream.info().clone();
        Ok(ArtifactBytes {
            artifact_id,
            blob_hash: info.blob_hash,
            filename: info.filename,
            content_type: info.content_type,
            media_type: info.media_type,
            size: info.size,
            bytes,
            verified: info.verified,
        })
    }

    /// Read a bounded byte range from an artifact blob after full digest
    /// verification. `options.max_bytes` bounds the requested range length.
    pub fn read_range(
        &self,
        artifact_id: i64,
        offset: u64,
        length: u64,
        options: &ArtifactReadOptions,
    ) -> Result<ArtifactRange, ArtifactError> {
        options.validate()?;
        if length > options.max_bytes {
            return Err(ArtifactError::TooLarge {
                artifact_id: Some(artifact_id),
                hash: None,
                limit: options.max_bytes,
                actual: length,
            });
        }
        let connection = self.folder.open_db_read_only()?;
        let row = load_artifact_row(&connection, artifact_id)?
            .ok_or_else(|| ArtifactError::not_found("artifact", artifact_id.to_string()))?;
        let hash = row.blob_hash.ok_or_else(|| ArtifactError::MissingBlob {
            artifact_id: Some(artifact_id),
            hash: None,
        })?;
        let verified = verified_blob_path(&self.blobs, &hash, Some(artifact_id), None, true)?;
        let end = offset.checked_add(length).ok_or_else(|| {
            ArtifactError::InvalidRequest("range offset + length overflows".to_owned())
        })?;
        if end > verified.size {
            return Err(ArtifactError::InvalidRequest(format!(
                "range {offset}..{end} exceeds blob size {}",
                verified.size
            )));
        }
        let mut file = File::open(&verified.path).map_err(|source| ArtifactError::Io {
            path: verified.path.clone(),
            source,
        })?;
        file.seek(SeekFrom::Start(offset))
            .map_err(|source| ArtifactError::Io {
                path: verified.path.clone(),
                source,
            })?;
        let mut bytes = vec![
            0u8;
            usize::try_from(length).map_err(|_| {
                ArtifactError::InvalidRequest("range length exceeds addressable memory".to_owned())
            })?
        ];
        if length > 0 {
            file.read_exact(&mut bytes)
                .map_err(|source| ArtifactError::Io {
                    path: verified.path.clone(),
                    source,
                })?;
        }
        let media_type = infer_media_type(&row.filename, Some(&row.kind)).to_owned();
        Ok(ArtifactRange {
            artifact_id,
            blob_hash: hash,
            filename: row.filename,
            content_type: media_type.clone(),
            media_type,
            offset,
            length,
            total_size: verified.size,
            bytes,
            verified: verified.verified,
        })
    }

    /// Materialize one artifact into an owned folder root.
    pub fn materialize(
        &self,
        request: &MaterializeRequest,
    ) -> Result<MaterializedArtifact, ArtifactError> {
        let connection = self.folder.open_db_read_only()?;
        let row = load_artifact_row(&connection, request.artifact_id)?
            .ok_or_else(|| ArtifactError::not_found("artifact", request.artifact_id.to_string()))?;
        let hash = row
            .blob_hash
            .clone()
            .ok_or_else(|| ArtifactError::MissingBlob {
                artifact_id: Some(request.artifact_id),
                hash: None,
            })?;
        let root_relative = request.root.relative_root();
        let destination_relative = match &request.relative_path {
            Some(path) => path.clone(),
            None => default_materialize_path(&row, request.root),
        };
        validate_relative_artifact_path(&destination_relative)?;
        let folder_relative = format!("{root_relative}/{destination_relative}");

        if request.mode == MaterializeMode::Symlink && request.root != MaterializeRoot::Mirror {
            return Err(ArtifactError::InvalidRequest(
                "relative symlink materialization is only allowed under cache/mirror".to_owned(),
            ));
        }

        // Verify blob before touching the destination.
        let verified =
            verified_blob_path(&self.blobs, &hash, Some(request.artifact_id), None, true)?;
        let media_type = infer_media_type(&row.filename, Some(&row.kind)).to_owned();

        let reused = match request.mode {
            MaterializeMode::Symlink => materialize_symlink(
                self.folder,
                request,
                &destination_relative,
                &folder_relative,
                &verified.path,
            )?,
            MaterializeMode::Copy => materialize_copy(
                self.folder,
                request,
                &folder_relative,
                &verified.path,
                &hash,
                verified.size,
            )?,
        };

        Ok(MaterializedArtifact {
            artifact_id: request.artifact_id,
            root: request.root,
            relative_path: folder_relative,
            mode: request.mode,
            blob_hash: hash,
            size: verified.size,
            filename: row.filename,
            content_type: media_type.clone(),
            media_type,
            reused,
        })
    }

    /// Ensure a verified regular copy of the artifact exists under
    /// `cache/mirror/<logical_path>`.
    pub fn ensure_cached_file(
        &self,
        artifact_id: i64,
    ) -> Result<MaterializedArtifact, ArtifactError> {
        self.materialize(&MaterializeRequest {
            artifact_id,
            root: MaterializeRoot::Mirror,
            relative_path: None,
            mode: MaterializeMode::Copy,
            replace: true,
        })
    }

    /// Save uploaded bytes under `imports/` with a safe filename and atomic
    /// `0600` write.
    pub fn save_upload(
        &self,
        filename: &str,
        bytes: impl AsRef<[u8]>,
        options: &UploadOptions,
    ) -> Result<UploadedArtifact, ArtifactError> {
        let bytes = bytes.as_ref();
        let (relative_path, filename) = prepare_upload_target(filename, options)?;
        let actual = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if actual > options.max_bytes {
            return Err(ArtifactError::TooLarge {
                artifact_id: None,
                hash: None,
                limit: options.max_bytes,
                actual,
            });
        }
        let sha256 = sha256_hex(bytes);
        let mut reader = io::Cursor::new(bytes);
        let outcome = stream_write_contained(
            self.folder.root(),
            &relative_path,
            &mut reader,
            &StreamWriteOptions {
                replace: options.overwrite,
                allow_replace_symlink: false,
                max_bytes: Some(options.max_bytes),
                expected_hash: None,
                expected_size: None,
                artifact_id: None,
            },
        )?;
        if outcome.sha256 != sha256 {
            return Err(ArtifactError::CorruptBlob {
                artifact_id: None,
                hash: Some(sha256),
                reason: "upload digest changed while writing".to_owned(),
            });
        }
        Ok(uploaded_artifact(filename, relative_path, outcome))
    }

    /// Import a local file by streaming it into `imports/` without modifying
    /// the source.
    pub fn import_uploaded_file(
        &self,
        source: impl AsRef<Path>,
        filename: Option<&str>,
        options: &UploadOptions,
    ) -> Result<UploadedArtifact, ArtifactError> {
        import_uploaded_file(self.folder, source, filename, options)
    }
}

/// Free-function wrapper for [`ArtifactService::list`].
pub fn list_artifacts(
    folder: &MeetingFolder,
    query: &ArtifactListQuery,
) -> Result<Vec<ArtifactMetadata>, ArtifactError> {
    ArtifactService::new(folder).list(query)
}

/// Free-function wrapper for [`ArtifactService::get`].
pub fn get_artifact(
    folder: &MeetingFolder,
    artifact_id: i64,
) -> Result<ArtifactMetadata, ArtifactError> {
    ArtifactService::new(folder).get(artifact_id)
}

/// Free-function wrapper for [`ArtifactService::open_stream`].
pub fn open_artifact_stream(
    folder: &MeetingFolder,
    artifact_id: i64,
    options: &ArtifactReadOptions,
) -> Result<ArtifactStream, ArtifactError> {
    ArtifactService::new(folder).open_stream(artifact_id, options)
}

/// Free-function wrapper for [`ArtifactService::read_bytes`].
pub fn read_artifact_bytes(
    folder: &MeetingFolder,
    artifact_id: i64,
    options: &ArtifactReadOptions,
) -> Result<ArtifactBytes, ArtifactError> {
    ArtifactService::new(folder).read_bytes(artifact_id, options)
}

/// Free-function wrapper for [`ArtifactService::read_range`].
pub fn read_artifact_range(
    folder: &MeetingFolder,
    artifact_id: i64,
    offset: u64,
    length: u64,
    options: &ArtifactReadOptions,
) -> Result<ArtifactRange, ArtifactError> {
    ArtifactService::new(folder).read_range(artifact_id, offset, length, options)
}

/// Free-function wrapper for [`ArtifactService::materialize`].
pub fn materialize_artifact(
    folder: &MeetingFolder,
    request: &MaterializeRequest,
) -> Result<MaterializedArtifact, ArtifactError> {
    ArtifactService::new(folder).materialize(request)
}

/// Free-function wrapper for [`ArtifactService::ensure_cached_file`].
pub fn ensure_cached_file(
    folder: &MeetingFolder,
    artifact_id: i64,
) -> Result<MaterializedArtifact, ArtifactError> {
    ArtifactService::new(folder).ensure_cached_file(artifact_id)
}

/// Free-function wrapper for [`ArtifactService::save_upload`].
pub fn save_upload(
    folder: &MeetingFolder,
    filename: &str,
    bytes: impl AsRef<[u8]>,
    options: &UploadOptions,
) -> Result<UploadedArtifact, ArtifactError> {
    ArtifactService::new(folder).save_upload(filename, bytes, options)
}

/// Import a local file into `imports/` without modifying the source.
pub fn import_uploaded_file(
    folder: &MeetingFolder,
    source: impl AsRef<Path>,
    filename: Option<&str>,
    options: &UploadOptions,
) -> Result<UploadedArtifact, ArtifactError> {
    let source = source.as_ref();
    let resolved_name = match filename {
        Some(name) => name.to_owned(),
        None => source
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
            .ok_or_else(|| {
                ArtifactError::InvalidRequest("source path has no usable filename".to_owned())
            })?,
    };
    let (relative_path, filename) = prepare_upload_target(&resolved_name, options)?;
    let metadata = fs::symlink_metadata(source).map_err(|source_err| ArtifactError::Io {
        path: source.to_path_buf(),
        source: source_err,
    })?;
    if metadata.file_type().is_symlink() {
        return Err(ArtifactError::unsafe_path(
            source.to_string_lossy(),
            "upload source must not be a symlink",
        ));
    }
    if !metadata.is_file() {
        return Err(ArtifactError::InvalidRequest(
            "upload source must be a regular file".to_owned(),
        ));
    }
    if metadata.len() > options.max_bytes {
        return Err(ArtifactError::TooLarge {
            artifact_id: None,
            hash: None,
            limit: options.max_bytes,
            actual: metadata.len(),
        });
    }
    let mut input = File::open(source).map_err(|source_err| ArtifactError::Io {
        path: source.to_path_buf(),
        source: source_err,
    })?;
    let outcome = stream_write_contained(
        folder.root(),
        &relative_path,
        &mut input,
        &StreamWriteOptions {
            replace: options.overwrite,
            allow_replace_symlink: false,
            max_bytes: Some(options.max_bytes),
            expected_hash: None,
            expected_size: None,
            artifact_id: None,
        },
    )?;
    Ok(uploaded_artifact(filename, relative_path, outcome))
}

/// Allow-listed open service bound to one portable meeting folder.
///
/// Defaults to [`ArtifactOpenMode::Headless`]; it validates the request and
/// returns a typed outcome without ever spawning a shell or OS opener.
#[derive(Debug, Clone)]
pub struct ArtifactOpenService<'a> {
    folder: &'a MeetingFolder,
    mode: ArtifactOpenMode,
}

impl<'a> ArtifactOpenService<'a> {
    /// Create a headless (server-mode) open service.
    pub fn new(folder: &'a MeetingFolder) -> Self {
        Self {
            folder,
            mode: ArtifactOpenMode::Headless,
        }
    }

    /// Create an open service with an explicit mode.
    pub fn with_mode(folder: &'a MeetingFolder, mode: ArtifactOpenMode) -> Self {
        Self { folder, mode }
    }

    /// Current open mode.
    pub fn mode(&self) -> ArtifactOpenMode {
        self.mode
    }

    /// Validate and resolve an open request.
    pub fn open(
        &self,
        request: &ArtifactOpenRequest,
    ) -> Result<ArtifactOpenOutcome, ArtifactError> {
        match (&request.artifact_id, &request.relative_path) {
            (Some(artifact_id), None) => self.open_by_id(*artifact_id),
            (None, Some(relative_path)) => self.open_by_path(relative_path),
            (Some(_), Some(_)) => Err(ArtifactError::InvalidRequest(
                "open request must specify either artifact_id or relative_path, not both"
                    .to_owned(),
            )),
            (None, None) => Err(ArtifactError::InvalidRequest(
                "open request must specify artifact_id or relative_path".to_owned(),
            )),
        }
    }

    fn open_by_id(&self, artifact_id: i64) -> Result<ArtifactOpenOutcome, ArtifactError> {
        let service = ArtifactService::new(self.folder);
        let connection = self.folder.open_db_read_only()?;
        let row = load_artifact_row(&connection, artifact_id)?
            .ok_or_else(|| ArtifactError::not_found("artifact", artifact_id.to_string()))?;
        if !ALLOWED_OPEN_KINDS.contains(&row.kind.as_str()) {
            return Err(ArtifactError::OpenDenied {
                path: Some(row.logical_path),
                reason: format!("artifact kind {:?} is not openable", row.kind),
            });
        }
        let name = if row.filename.is_empty() {
            row.logical_path.as_str()
        } else {
            row.filename.as_str()
        };
        if !filename_extension_allowed(name) {
            return Err(ArtifactError::OpenDenied {
                path: Some(name.to_owned()),
                reason: "file extension is not in the open allow-list".to_owned(),
            });
        }
        if self.mode == ArtifactOpenMode::Headless {
            return Ok(ArtifactOpenOutcome::Unavailable {
                artifact_id: Some(artifact_id),
                relative_path: None,
                reason: OPEN_UNAVAILABLE_HEADLESS.to_owned(),
            });
        }
        let Some(hash) = row.blob_hash.clone() else {
            return Ok(ArtifactOpenOutcome::Unavailable {
                artifact_id: Some(artifact_id),
                relative_path: None,
                reason: OPEN_UNAVAILABLE_MISSING_BLOB.to_owned(),
            });
        };
        match inspect_blob(service.blobs(), &hash) {
            BlobInspection::Available { size, .. } => {
                let media_type = infer_media_type(name, Some(&row.kind)).to_owned();
                Ok(ArtifactOpenOutcome::Allowed {
                    artifact_id: Some(artifact_id),
                    relative_path: format!("cache/blobs/{hash}"),
                    content_type: media_type,
                    filename: Some(name.to_owned()),
                    size: Some(size),
                    blob_hash: Some(hash),
                })
            }
            BlobInspection::Missing => Ok(ArtifactOpenOutcome::Unavailable {
                artifact_id: Some(artifact_id),
                relative_path: None,
                reason: OPEN_UNAVAILABLE_MISSING_BLOB.to_owned(),
            }),
            BlobInspection::Corrupt { reason, .. } => Err(ArtifactError::CorruptBlob {
                artifact_id: Some(artifact_id),
                hash: Some(hash),
                reason,
            }),
            BlobInspection::Unsafe { reason } => Err(ArtifactError::unsafe_path(
                format!("cache/blobs/{hash}"),
                reason,
            )),
            BlobInspection::Absent => Ok(ArtifactOpenOutcome::Unavailable {
                artifact_id: Some(artifact_id),
                relative_path: None,
                reason: OPEN_UNAVAILABLE_MISSING_BLOB.to_owned(),
            }),
        }
    }

    fn open_by_path(&self, relative_path: &str) -> Result<ArtifactOpenOutcome, ArtifactError> {
        validate_relative_artifact_path(relative_path)?;
        let root = classify_allowed_root(relative_path)?;
        let resolved = resolve_open_path(self.folder.root(), relative_path, root)?;
        let metadata = fs::metadata(&resolved).map_err(|source| ArtifactError::Io {
            path: resolved.clone(),
            source,
        })?;
        if !metadata.is_file() {
            return Err(ArtifactError::unsafe_path(
                relative_path,
                "open target is not a regular file",
            ));
        }
        let filename = relative_path
            .rsplit('/')
            .next()
            .unwrap_or(relative_path)
            .to_owned();
        let (content_type, filename_out, size, blob_hash, artifact_id) = match root {
            AllowedRoot::Blobs => {
                let hash = relative_path
                    .strip_prefix("cache/blobs/")
                    .unwrap_or_default()
                    .to_owned();
                let connection = self.folder.open_db_read_only()?;
                let candidates = load_artifact_rows_by_hash(&connection, &hash)?;
                let found = candidates.into_iter().find(|artifact| {
                    ALLOWED_OPEN_KINDS.contains(&artifact.kind.as_str())
                        && filename_extension_allowed(if artifact.filename.is_empty() {
                            &artifact.logical_path
                        } else {
                            &artifact.filename
                        })
                });
                let Some(artifact) = found else {
                    return Err(ArtifactError::OpenDenied {
                        path: Some(relative_path.to_owned()),
                        reason: "blob is not referenced by an openable artifact".to_owned(),
                    });
                };
                let name = if artifact.filename.is_empty() {
                    artifact.logical_path.as_str()
                } else {
                    artifact.filename.as_str()
                };
                let content_type = infer_media_type(name, Some(&artifact.kind)).to_owned();
                let filename_out = if artifact.filename.is_empty() {
                    filename.clone()
                } else {
                    artifact.filename.clone()
                };
                (
                    content_type,
                    filename_out,
                    Some(metadata.len()),
                    Some(hash),
                    Some(artifact.id),
                )
            }
            _ => {
                if !filename_extension_allowed(&filename) {
                    return Err(ArtifactError::OpenDenied {
                        path: Some(relative_path.to_owned()),
                        reason: "file extension is not in the open allow-list".to_owned(),
                    });
                }
                (
                    infer_media_type(&filename, None).to_owned(),
                    filename.clone(),
                    Some(metadata.len()),
                    None,
                    None,
                )
            }
        };
        if self.mode == ArtifactOpenMode::Headless {
            return Ok(ArtifactOpenOutcome::Unavailable {
                artifact_id,
                relative_path: Some(relative_path.to_owned()),
                reason: OPEN_UNAVAILABLE_HEADLESS.to_owned(),
            });
        }
        Ok(ArtifactOpenOutcome::Allowed {
            artifact_id,
            relative_path: relative_path.to_owned(),
            content_type,
            filename: Some(filename_out),
            size,
            blob_hash,
        })
    }
}

/// Free-function wrapper for [`ArtifactOpenService::open`].
pub fn open_artifact(
    folder: &MeetingFolder,
    request: &ArtifactOpenRequest,
    mode: ArtifactOpenMode,
) -> Result<ArtifactOpenOutcome, ArtifactError> {
    ArtifactOpenService::with_mode(folder, mode).open(request)
}

/// Infer a MIME media type from the filename extension, falling back to
/// artifact kind when the extension is unknown/missing.
pub fn infer_media_type(filename: &str, kind: Option<&str>) -> &'static str {
    match extension_lower(filename).as_deref() {
        Some("pdf") => "application/pdf",
        Some("doc") => "application/msword",
        Some("docx") => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        Some("xls") => "application/vnd.ms-excel",
        Some("xlsx") => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        Some("ppt") => "application/vnd.ms-powerpoint",
        Some("pptx") => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        Some("htm" | "html") => "text/html",
        Some("png") => "image/png",
        Some("gif") => "image/gif",
        Some("txt") => "text/plain",
        Some("md" | "markdown") => "text/markdown",
        Some("json") => "application/json",
        Some("zip") => "application/zip",
        Some("rtf") => "application/rtf",
        Some("csv") => "text/csv",
        Some("xml") => "application/xml",
        Some("eml") => "message/rfc822",
        _ => match kind {
            Some("agenda_html") => "text/html",
            Some("allocation_excel") => {
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
            }
            _ => "application/octet-stream",
        },
    }
}

/// Alias for [`infer_media_type`].
pub fn media_type_for(filename: &str, kind: Option<&str>) -> &'static str {
    infer_media_type(filename, kind)
}

/// Lowercase SHA-256 hex digest helper.
pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    finalize_hex(hasher)
}

/// Sanitize an upload filename into a safe plain filename or reject it.
///
/// Surrounding whitespace is trimmed. Rejected forms include empty names,
/// `.`/`..`, leading dots, path separators, backslashes, control/NUL
/// characters and names longer than 255 bytes.
pub fn sanitize_upload_filename(filename: &str) -> Result<String, ArtifactError> {
    let trimmed = filename.trim();
    if trimmed.is_empty() {
        return Err(ArtifactError::unsafe_path(
            filename,
            "upload filename must not be empty",
        ));
    }
    if trimmed.len() > MAX_COMPONENT_LEN {
        return Err(ArtifactError::unsafe_path(
            filename,
            format!("upload filename exceeds {MAX_COMPONENT_LEN} bytes"),
        ));
    }
    if trimmed == "." || trimmed == ".." {
        return Err(ArtifactError::unsafe_path(
            filename,
            "upload filename must not be . or ..",
        ));
    }
    if trimmed.starts_with('.') {
        return Err(ArtifactError::unsafe_path(
            filename,
            "upload filename must not start with a dot",
        ));
    }
    if trimmed.ends_with('.') {
        return Err(ArtifactError::unsafe_path(
            filename,
            "upload filename must not end with a dot",
        ));
    }
    for character in trimmed.chars() {
        if character.is_control() || character == '\0' {
            return Err(ArtifactError::unsafe_path(
                filename,
                "upload filename must not contain control characters",
            ));
        }
        if matches!(character, '/' | '\\') {
            return Err(ArtifactError::unsafe_path(
                filename,
                "upload filename must not contain path separators",
            ));
        }
    }
    Ok(trimmed.to_owned())
}

// ---------------------------------------------------------------------------
// Internal metadata helpers
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct ArtifactRow {
    id: i64,
    kind: String,
    logical_path: String,
    filename: String,
    tdoc_number: Option<String>,
    blob_hash: Option<String>,
    remote_size: Option<i64>,
    remote_mtime: Option<String>,
    first_seen_at: String,
    last_seen_at: String,
    source_kind: String,
    endpoint_id: Option<String>,
    is_ephemeral: bool,
    status: String,
    raw_meta: Option<String>,
}

fn map_artifact_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ArtifactRow> {
    Ok(ArtifactRow {
        id: row.get("id")?,
        kind: row.get("kind")?,
        logical_path: row.get("logical_path")?,
        filename: row.get("filename")?,
        tdoc_number: row.get("tdoc_number")?,
        blob_hash: row.get("blob_hash")?,
        remote_size: row.get("remote_size")?,
        remote_mtime: row.get("remote_mtime")?,
        first_seen_at: row.get("first_seen_at")?,
        last_seen_at: row.get("last_seen_at")?,
        source_kind: row.get("source_kind")?,
        endpoint_id: row.get("endpoint_id")?,
        is_ephemeral: row.get::<_, i64>("is_ephemeral")? != 0,
        status: row.get("status")?,
        raw_meta: row.get("raw_meta")?,
    })
}

fn load_artifact_row(
    connection: &Connection,
    artifact_id: i64,
) -> Result<Option<ArtifactRow>, ArtifactError> {
    let sql = format!("SELECT {ARTIFACT_COLUMNS} FROM artifact WHERE id = ?1");
    Ok(connection
        .query_row(&sql, [artifact_id], map_artifact_row)
        .optional()?)
}

fn load_artifact_rows(
    connection: &Connection,
    query: &ArtifactListQuery,
) -> Result<Vec<ArtifactRow>, ArtifactError> {
    let mut clauses: Vec<String> = Vec::new();
    let mut values: Vec<SqlValue> = Vec::new();
    if let Some(tdoc_number) = &query.tdoc_number {
        clauses.push(format!("tdoc_number = ?{}", values.len() + 1));
        values.push(SqlValue::Text(tdoc_number.clone()));
    }
    if let Some(draft) = query.draft {
        if draft {
            clauses.push("kind = 'working_draft'".to_owned());
        } else {
            clauses.push("kind != 'working_draft'".to_owned());
        }
    }
    if let Some(kind) = &query.kind {
        clauses.push(format!("kind = ?{}", values.len() + 1));
        values.push(SqlValue::Text(kind.clone()));
    }
    if let Some(status) = &query.status {
        clauses.push(format!("status = ?{}", values.len() + 1));
        values.push(SqlValue::Text(status.clone()));
    }
    if let Some(logical_path) = &query.logical_path {
        clauses.push(format!("logical_path = ?{}", values.len() + 1));
        values.push(SqlValue::Text(logical_path.clone()));
    }
    if let Some(prefix) = &query.logical_path_prefix {
        let placeholder = values.len() + 1;
        clauses.push(format!(
            "substr(logical_path, 1, length(?{placeholder})) = ?{placeholder}"
        ));
        values.push(SqlValue::Text(prefix.clone()));
    }
    if let Some(is_ephemeral) = query.is_ephemeral {
        clauses.push(format!("is_ephemeral = ?{}", values.len() + 1));
        values.push(SqlValue::Integer(if is_ephemeral { 1 } else { 0 }));
    }
    let where_clause = if clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", clauses.join(" AND "))
    };
    let sql = format!(
        "SELECT {ARTIFACT_COLUMNS} FROM artifact{where_clause} ORDER BY logical_path ASC, id ASC"
    );
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map(params_from_iter(values.iter()), map_artifact_row)?;
    let mut output = Vec::new();
    for row in rows {
        output.push(row?);
    }
    Ok(output)
}

fn load_artifact_rows_by_hash(
    connection: &Connection,
    hash: &str,
) -> Result<Vec<ArtifactRow>, ArtifactError> {
    let sql =
        format!("SELECT {ARTIFACT_COLUMNS} FROM artifact WHERE blob_hash = ?1 ORDER BY id ASC");
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map([hash], map_artifact_row)?;
    let mut output = Vec::new();
    for row in rows {
        output.push(row?);
    }
    Ok(output)
}

fn metadata_from_row(row: ArtifactRow, blobs: &BlobStore) -> ArtifactMetadata {
    let inspection = match row.blob_hash.as_deref() {
        Some(hash) => inspect_blob(blobs, hash),
        None => BlobInspection::Absent,
    };
    let (blob_size, blob_verified, availability) = match &inspection {
        BlobInspection::Available { size, verified } => {
            (Some(*size), *verified, ArtifactAvailability::Available)
        }
        BlobInspection::Corrupt { size, .. } => (*size, false, ArtifactAvailability::CorruptBlob),
        BlobInspection::Unsafe { .. } => (None, false, ArtifactAvailability::Unsafe),
        BlobInspection::Missing => (None, false, ArtifactAvailability::MissingBlob),
        BlobInspection::Absent => {
            let availability = match row.status.as_str() {
                "remote" | "pending" => ArtifactAvailability::Remote,
                "failed" => ArtifactAvailability::Failed,
                _ => ArtifactAvailability::Unavailable,
            };
            (None, false, availability)
        }
    };
    let size = blob_size.or_else(|| row.remote_size.and_then(|value| u64::try_from(value).ok()));
    let media_type = infer_media_type(&row.filename, Some(&row.kind)).to_owned();
    ArtifactMetadata {
        id: row.id,
        kind: row.kind,
        logical_path: row.logical_path,
        filename: row.filename,
        tdoc_number: row.tdoc_number,
        blob_hash: row.blob_hash,
        remote_size: row.remote_size,
        remote_mtime: row.remote_mtime,
        first_seen_at: row.first_seen_at,
        last_seen_at: row.last_seen_at,
        source_kind: row.source_kind,
        endpoint_id: row.endpoint_id,
        is_ephemeral: row.is_ephemeral,
        status: row.status,
        raw_meta: parse_raw_meta(row.raw_meta),
        size,
        blob_size,
        blob_verified,
        availability,
        content_type: media_type.clone(),
        media_type,
    }
}

fn parse_raw_meta(raw: Option<String>) -> Option<Value> {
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

// ---------------------------------------------------------------------------
// Internal blob helpers
// ---------------------------------------------------------------------------

enum BlobInspection {
    Available { size: u64, verified: bool },
    Missing,
    Corrupt { size: Option<u64>, reason: String },
    Unsafe { reason: String },
    Absent,
}

struct VerifiedBlob {
    path: PathBuf,
    size: u64,
    verified: bool,
}

fn inspect_blob(blobs: &BlobStore, hash: &str) -> BlobInspection {
    if !is_valid_digest(hash) {
        return BlobInspection::Corrupt {
            size: None,
            reason: "blob hash is not 64 lowercase hexadecimal characters".to_owned(),
        };
    }
    match blobs.has(hash) {
        Ok(true) => {}
        Ok(false) => return BlobInspection::Missing,
        Err(BlobError::SymlinkRoot { .. } | BlobError::SymlinkBlob { .. }) => {
            return BlobInspection::Unsafe {
                reason: "symlink in blob store".to_owned(),
            };
        }
        Err(BlobError::RootNotDirectory { .. } | BlobError::NotRegularFile { .. }) => {
            return BlobInspection::Unsafe {
                reason: "blob path is not a regular file".to_owned(),
            };
        }
        Err(error) => {
            return BlobInspection::Corrupt {
                size: None,
                reason: error.to_string(),
            };
        }
    }
    let path = match blobs.path_for(hash) {
        Ok(path) => path,
        Err(error) => {
            return BlobInspection::Corrupt {
                size: None,
                reason: error.to_string(),
            };
        }
    };
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) => {
            return BlobInspection::Corrupt {
                size: None,
                reason: error.to_string(),
            };
        }
    };
    let size = metadata.len();
    match verify_file_digest(&path, hash) {
        Ok(()) => BlobInspection::Available {
            size,
            verified: true,
        },
        Err(reason) => BlobInspection::Corrupt {
            size: Some(size),
            reason,
        },
    }
}

fn verify_file_digest(path: &Path, expected_hash: &str) -> Result<(), String> {
    let mut file = File::open(path).map_err(|error| format!("open failed: {error}"))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; COPY_BUFFER_SIZE];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| format!("read failed: {error}"))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let actual = finalize_hex(hasher);
    if actual == expected_hash {
        Ok(())
    } else {
        Err(format!(
            "content does not match SHA-256 {expected_hash} (actual {actual})"
        ))
    }
}

fn verified_blob_path(
    blobs: &BlobStore,
    hash: &str,
    artifact_id: Option<i64>,
    max_bytes: Option<u64>,
    verify: bool,
) -> Result<VerifiedBlob, ArtifactError> {
    if !is_valid_digest(hash) {
        return Err(ArtifactError::CorruptBlob {
            artifact_id,
            hash: Some(hash.to_owned()),
            reason: "blob hash is not 64 lowercase hexadecimal characters".to_owned(),
        });
    }
    match blobs.has(hash) {
        Ok(true) => {}
        Ok(false) => {
            return Err(ArtifactError::MissingBlob {
                artifact_id,
                hash: Some(hash.to_owned()),
            });
        }
        Err(error) => return Err(map_blob_error(error, artifact_id)),
    }
    let path = match resolve_contained_read(blobs.root(), hash) {
        Ok(path) => path,
        Err(ContainmentError::MissingRoot(path) | ContainmentError::NotFound(path)) => {
            let _ = path;
            return Err(ArtifactError::MissingBlob {
                artifact_id,
                hash: Some(hash.to_owned()),
            });
        }
        Err(ContainmentError::SymlinkRoot(path) | ContainmentError::SymlinkComponent(path)) => {
            return Err(ArtifactError::unsafe_path(
                path.to_string_lossy(),
                "symlink in blob store",
            ));
        }
        Err(ContainmentError::InvalidPath(error)) => {
            return Err(ArtifactError::unsafe_path(hash, error.to_string()));
        }
        Err(error) => return Err(ArtifactError::Containment(error)),
    };
    let metadata = fs::symlink_metadata(&path).map_err(|source| ArtifactError::Io {
        path: path.clone(),
        source,
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(ArtifactError::unsafe_path(
            path.to_string_lossy(),
            "blob path is not a regular file",
        ));
    }
    let size = metadata.len();
    if let Some(limit) = max_bytes {
        if size > limit {
            return Err(ArtifactError::TooLarge {
                artifact_id,
                hash: Some(hash.to_owned()),
                limit,
                actual: size,
            });
        }
    }
    let mut verified = false;
    if verify {
        verify_file_digest(&path, hash).map_err(|reason| ArtifactError::CorruptBlob {
            artifact_id,
            hash: Some(hash.to_owned()),
            reason,
        })?;
        verified = true;
    }
    Ok(VerifiedBlob {
        path,
        size,
        verified,
    })
}

fn map_blob_error(error: BlobError, artifact_id: Option<i64>) -> ArtifactError {
    match error {
        BlobError::MissingBlob { hash } => ArtifactError::MissingBlob {
            artifact_id,
            hash: Some(hash),
        },
        BlobError::CorruptBlob { hash, .. } => ArtifactError::CorruptBlob {
            artifact_id,
            hash: Some(hash),
            reason: "blob content does not match its SHA-256 digest".to_owned(),
        },
        BlobError::InvalidHash { hash } => ArtifactError::CorruptBlob {
            artifact_id,
            hash: Some(hash),
            reason: "invalid blob hash".to_owned(),
        },
        BlobError::TooLarge {
            hash,
            limit,
            actual,
        } => ArtifactError::TooLarge {
            artifact_id,
            hash: Some(hash),
            limit,
            actual,
        },
        BlobError::SymlinkRoot { path } | BlobError::SymlinkBlob { path } => {
            ArtifactError::unsafe_path(path.to_string_lossy(), "symlink in blob store")
        }
        BlobError::RootNotDirectory { path } | BlobError::NotRegularFile { path } => {
            ArtifactError::unsafe_path(path.to_string_lossy(), "blob path is not a regular file")
        }
        other => ArtifactError::Blob(other),
    }
}

// ---------------------------------------------------------------------------
// Internal materialization helpers
// ---------------------------------------------------------------------------

fn default_materialize_path(row: &ArtifactRow, root: MaterializeRoot) -> String {
    match root {
        MaterializeRoot::Mirror => row.logical_path.clone(),
        MaterializeRoot::Imports | MaterializeRoot::Exports => {
            if !row.filename.is_empty() {
                row.filename.clone()
            } else {
                row.logical_path
                    .rsplit('/')
                    .next()
                    .unwrap_or(&row.logical_path)
                    .to_owned()
            }
        }
    }
}

fn validate_relative_artifact_path(path: &str) -> Result<(), ArtifactError> {
    validate_relative_path(path)
        .map(|_| ())
        .map_err(|error| ArtifactError::unsafe_path(path, error.to_string()))
}

fn materialize_symlink(
    folder: &MeetingFolder,
    request: &MaterializeRequest,
    destination_relative: &str,
    folder_relative: &str,
    blob_path: &Path,
) -> Result<bool, ArtifactError> {
    let mirror_root = folder.mirror_dir();
    let target_path = prepare_contained_destination(folder.root(), folder_relative)?;
    let parent = target_path.parent().unwrap_or(&mirror_root);
    let link_target = relative_link_target(parent, blob_path).ok_or_else(|| {
        ArtifactError::InvalidRequest("could not compute a safe relative symlink target".to_owned())
    })?;
    let existing = match fs::symlink_metadata(&target_path) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(source) => {
            return Err(ArtifactError::Io {
                path: target_path,
                source,
            });
        }
    };
    if let Some(metadata) = &existing {
        if metadata.file_type().is_dir() {
            return Err(ArtifactError::unsafe_path(
                folder_relative,
                "destination is a directory",
            ));
        }
        if !request.replace {
            return Err(ArtifactError::AlreadyExists {
                path: folder_relative.to_owned(),
            });
        }
        if metadata.file_type().is_symlink() {
            if let Ok(current) = fs::read_link(&target_path) {
                if current == Path::new(&link_target) {
                    return Ok(true);
                }
            }
        }
    }
    materialize_relative_symlink(&mirror_root, destination_relative, &link_target)?;
    Ok(false)
}

fn materialize_copy(
    folder: &MeetingFolder,
    request: &MaterializeRequest,
    folder_relative: &str,
    blob_path: &Path,
    blob_hash: &str,
    blob_size: u64,
) -> Result<bool, ArtifactError> {
    let target = prepare_contained_destination(folder.root(), folder_relative)?;
    if let Ok(metadata) = fs::symlink_metadata(&target) {
        if !request.replace {
            return Err(ArtifactError::AlreadyExists {
                path: folder_relative.to_owned(),
            });
        }
        if metadata.is_file() && !metadata.file_type().is_symlink() {
            if metadata.len() == blob_size && verify_file_digest(&target, blob_hash).is_ok() {
                return Ok(true);
            }
        } else if !metadata.file_type().is_symlink() {
            return Err(ArtifactError::unsafe_path(
                folder_relative,
                "destination is not a regular file",
            ));
        }
    } else if let Err(error) = fs::symlink_metadata(&target) {
        if error.kind() != io::ErrorKind::NotFound {
            return Err(ArtifactError::Io {
                path: target,
                source: error,
            });
        }
    }
    let mut input = File::open(blob_path).map_err(|source| ArtifactError::Io {
        path: blob_path.to_path_buf(),
        source,
    })?;
    let outcome = stream_write_contained(
        folder.root(),
        folder_relative,
        &mut input,
        &StreamWriteOptions {
            replace: request.replace,
            allow_replace_symlink: true,
            max_bytes: None,
            expected_hash: Some(blob_hash),
            expected_size: Some(blob_size),
            artifact_id: Some(request.artifact_id),
        },
    )?;
    if outcome.sha256 != blob_hash || outcome.size != blob_size {
        return Err(ArtifactError::CorruptBlob {
            artifact_id: Some(request.artifact_id),
            hash: Some(blob_hash.to_owned()),
            reason: "blob content changed during materialization".to_owned(),
        });
    }
    Ok(false)
}

fn relative_link_target(link_parent: &Path, blob_path: &Path) -> Option<String> {
    use std::path::Component;

    if link_parent.is_absolute() != blob_path.is_absolute() {
        return None;
    }
    const ROOT_SENTINEL: &str = "\u{0}root";
    fn components(path: &Path) -> Option<Vec<String>> {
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

// ---------------------------------------------------------------------------
// Internal open helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AllowedRoot {
    Blobs,
    Mirror,
    Imports,
    Exports,
}

fn classify_allowed_root(relative_path: &str) -> Result<AllowedRoot, ArtifactError> {
    let components: Vec<&str> = relative_path.split('/').collect();
    match components.as_slice() {
        ["cache", "blobs", hash] if is_valid_digest(hash) => Ok(AllowedRoot::Blobs),
        ["cache", "blobs", ..] => Err(ArtifactError::unsafe_path(
            relative_path,
            "blob path must be cache/blobs/<sha256>",
        )),
        ["cache", "mirror", _, ..] => Ok(AllowedRoot::Mirror),
        ["imports", _, ..] => Ok(AllowedRoot::Imports),
        ["exports", _, ..] => Ok(AllowedRoot::Exports),
        _ => Err(ArtifactError::unsafe_path(
            relative_path,
            "path is not under an allow-listed artifact root",
        )),
    }
}

fn resolve_open_path(
    folder_root: &Path,
    relative_path: &str,
    root: AllowedRoot,
) -> Result<PathBuf, ArtifactError> {
    let root_meta = fs::symlink_metadata(folder_root).map_err(|source| ArtifactError::Io {
        path: folder_root.to_path_buf(),
        source,
    })?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err(ArtifactError::unsafe_path(
            folder_root.to_string_lossy(),
            "meeting folder root is not a real directory",
        ));
    }
    match root {
        AllowedRoot::Blobs | AllowedRoot::Imports | AllowedRoot::Exports => {
            match resolve_contained_read(folder_root, relative_path) {
                Ok(path) => Ok(path),
                Err(ContainmentError::MissingRoot(path) | ContainmentError::NotFound(path)) => Err(
                    ArtifactError::not_found("artifact file", path.to_string_lossy()),
                ),
                Err(
                    ContainmentError::SymlinkRoot(path) | ContainmentError::SymlinkComponent(path),
                ) => Err(ArtifactError::unsafe_path(
                    path.to_string_lossy(),
                    "symlink component in artifact path",
                )),
                Err(ContainmentError::InvalidPath(error)) => {
                    Err(ArtifactError::unsafe_path(relative_path, error.to_string()))
                }
                Err(error) => Err(ArtifactError::Containment(error)),
            }
        }
        AllowedRoot::Mirror => resolve_mirror_path(folder_root, relative_path),
    }
}

fn resolve_mirror_path(folder_root: &Path, relative_path: &str) -> Result<PathBuf, ArtifactError> {
    let components: Vec<&str> = relative_path.split('/').collect();
    let last_index = components.len() - 1;
    let mut current = folder_root.to_path_buf();
    for (index, component) in components.iter().enumerate() {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    if index < last_index {
                        return Err(ArtifactError::unsafe_path(
                            current.to_string_lossy(),
                            "symlink component in mirror path",
                        ));
                    }
                    let canonical_root =
                        fs::canonicalize(folder_root).map_err(|source| ArtifactError::Io {
                            path: folder_root.to_path_buf(),
                            source,
                        })?;
                    let canonical_target = fs::canonicalize(&current).map_err(|source| {
                        if source.kind() == io::ErrorKind::NotFound {
                            ArtifactError::not_found("artifact file", current.to_string_lossy())
                        } else {
                            ArtifactError::Io {
                                path: current.clone(),
                                source,
                            }
                        }
                    })?;
                    let relative_target =
                        canonical_target
                            .strip_prefix(&canonical_root)
                            .map_err(|_| {
                                ArtifactError::unsafe_path(
                                    relative_path,
                                    "mirror symlink escapes the meeting folder",
                                )
                            })?;
                    let target_text = relative_target.to_string_lossy().replace('\\', "/");
                    if !ALLOWED_OPEN_ROOTS.iter().any(|allowed| {
                        target_text == *allowed || target_text.starts_with(&format!("{allowed}/"))
                    }) {
                        return Err(ArtifactError::unsafe_path(
                            relative_path,
                            "mirror symlink target is outside owned artifact roots",
                        ));
                    }
                    let target_meta =
                        fs::metadata(&canonical_target).map_err(|source| ArtifactError::Io {
                            path: canonical_target.clone(),
                            source,
                        })?;
                    if !target_meta.is_file() {
                        return Err(ArtifactError::unsafe_path(
                            relative_path,
                            "mirror symlink target is not a regular file",
                        ));
                    }
                    return Ok(current);
                }
                if index < last_index {
                    if !metadata.is_dir() {
                        return Err(ArtifactError::unsafe_path(
                            current.to_string_lossy(),
                            "path component is not a directory",
                        ));
                    }
                } else if !metadata.is_file() {
                    return Err(ArtifactError::unsafe_path(
                        current.to_string_lossy(),
                        "open target is not a regular file",
                    ));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(ArtifactError::not_found(
                    "artifact file",
                    current.to_string_lossy(),
                ));
            }
            Err(source) => {
                return Err(ArtifactError::Io {
                    path: current,
                    source,
                });
            }
        }
    }
    Ok(current)
}

fn filename_extension_allowed(filename: &str) -> bool {
    match extension_lower(filename) {
        Some(extension) => ALLOWED_OPEN_EXTENSIONS.contains(&extension.as_str()),
        None => false,
    }
}

fn extension_lower(filename: &str) -> Option<String> {
    let base = filename.rsplit('/').next().unwrap_or(filename);
    let (_, extension) = base.rsplit_once('.')?;
    if extension.is_empty() {
        return None;
    }
    Some(extension.to_ascii_lowercase())
}

// ---------------------------------------------------------------------------
// Internal upload/stream-write helpers
// ---------------------------------------------------------------------------

fn prepare_upload_target(
    filename: &str,
    options: &UploadOptions,
) -> Result<(String, String), ArtifactError> {
    let filename = sanitize_upload_filename(filename)?;
    validate_upload_extension(&filename, &options.allowed_extensions)?;
    if let Some(subdir) = &options.subdir {
        validate_relative_artifact_path(subdir)?;
        Ok((format!("imports/{subdir}/{filename}"), filename))
    } else {
        Ok((format!("imports/{filename}"), filename))
    }
}

fn validate_upload_extension(
    filename: &str,
    allowed: &Option<Vec<String>>,
) -> Result<(), ArtifactError> {
    let Some(allowed) = allowed else {
        return Ok(());
    };
    let extension = extension_lower(filename).ok_or_else(|| {
        ArtifactError::InvalidRequest("uploaded file has no extension".to_owned())
    })?;
    for candidate in allowed {
        let normalized = candidate
            .trim()
            .trim_start_matches('.')
            .to_ascii_lowercase();
        if normalized.is_empty() {
            return Err(ArtifactError::InvalidRequest(
                "allowed_extensions contains an empty extension".to_owned(),
            ));
        }
        if normalized == extension {
            return Ok(());
        }
    }
    Err(ArtifactError::InvalidRequest(format!(
        "extension .{extension} is not allowed for upload"
    )))
}

fn uploaded_artifact(
    filename: String,
    relative_path: String,
    outcome: StreamWriteOutcome,
) -> UploadedArtifact {
    let media_type = infer_media_type(&filename, None).to_owned();
    UploadedArtifact {
        filename,
        relative_path,
        size: outcome.size,
        sha256: outcome.sha256,
        content_type: media_type.clone(),
        media_type,
        overwritten: outcome.overwritten,
    }
}

struct StreamWriteOptions<'a> {
    replace: bool,
    allow_replace_symlink: bool,
    max_bytes: Option<u64>,
    expected_hash: Option<&'a str>,
    expected_size: Option<u64>,
    artifact_id: Option<i64>,
}

struct StreamWriteOutcome {
    size: u64,
    sha256: String,
    overwritten: bool,
}

struct TempGuard {
    path: PathBuf,
}

impl TempGuard {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn prepare_contained_destination(
    folder_root: &Path,
    folder_relative: &str,
) -> Result<PathBuf, ArtifactError> {
    validate_relative_artifact_path(folder_relative)?;
    match fs::symlink_metadata(folder_root) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(ArtifactError::unsafe_path(
                    folder_root.to_string_lossy(),
                    "meeting folder root is a symlink",
                ));
            }
            if !metadata.is_dir() {
                return Err(ArtifactError::unsafe_path(
                    folder_root.to_string_lossy(),
                    "meeting folder root is not a directory",
                ));
            }
        }
        Err(source) => {
            return Err(ArtifactError::Io {
                path: folder_root.to_path_buf(),
                source,
            });
        }
    }
    let components: Vec<&str> = folder_relative.split('/').collect();
    let last_index = components.len() - 1;
    let mut current = folder_root.to_path_buf();
    for component in &components[..last_index] {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(ArtifactError::unsafe_path(
                        current.to_string_lossy(),
                        "symlink component in destination path",
                    ));
                }
                if !metadata.is_dir() {
                    return Err(ArtifactError::unsafe_path(
                        current.to_string_lossy(),
                        "destination parent is not a directory",
                    ));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match fs::create_dir(&current) {
                    Ok(()) => {}
                    Err(create_error) if create_error.kind() == io::ErrorKind::AlreadyExists => {
                        let metadata =
                            fs::symlink_metadata(&current).map_err(|source| ArtifactError::Io {
                                path: current.clone(),
                                source,
                            })?;
                        if metadata.file_type().is_symlink() || !metadata.is_dir() {
                            return Err(ArtifactError::unsafe_path(
                                current.to_string_lossy(),
                                "destination parent is not a real directory",
                            ));
                        }
                    }
                    Err(source) => {
                        return Err(ArtifactError::Io {
                            path: current,
                            source,
                        });
                    }
                }
            }
            Err(source) => {
                return Err(ArtifactError::Io {
                    path: current,
                    source,
                });
            }
        }
    }
    current.push(components[last_index]);
    Ok(current)
}

fn stream_write_contained(
    folder_root: &Path,
    folder_relative: &str,
    reader: &mut dyn Read,
    options: &StreamWriteOptions<'_>,
) -> Result<StreamWriteOutcome, ArtifactError> {
    let target = prepare_contained_destination(folder_root, folder_relative)?;
    let mut overwritten = false;
    match fs::symlink_metadata(&target) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                if !options.allow_replace_symlink {
                    return Err(ArtifactError::unsafe_path(
                        folder_relative,
                        "destination is a symlink",
                    ));
                }
                if !options.replace {
                    return Err(ArtifactError::AlreadyExists {
                        path: folder_relative.to_owned(),
                    });
                }
                overwritten = true;
            } else if metadata.is_dir() || !metadata.is_file() {
                return Err(ArtifactError::unsafe_path(
                    folder_relative,
                    "destination is not a regular file",
                ));
            } else if !options.replace {
                return Err(ArtifactError::AlreadyExists {
                    path: folder_relative.to_owned(),
                });
            } else {
                overwritten = true;
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(ArtifactError::Io {
                path: target,
                source,
            });
        }
    }

    let parent = target.parent().unwrap_or(folder_root);
    let file_name = target
        .file_name()
        .map(|name| name.to_os_string())
        .ok_or_else(|| ArtifactError::InvalidRequest("destination has no file name".to_owned()))?;
    let (temp_path, mut temp_file) = create_temp_file(parent, &file_name)?;
    let guard = TempGuard::new(temp_path.clone());
    let mut hasher = Sha256::new();
    let mut size = 0u64;
    let mut buffer = vec![0u8; COPY_BUFFER_SIZE];
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|source| ArtifactError::Io {
                path: PathBuf::from("upload source"),
                source,
            })?;
        if read == 0 {
            break;
        }
        size = size.saturating_add(read as u64);
        if let Some(limit) = options.max_bytes {
            if size > limit {
                return Err(ArtifactError::TooLarge {
                    artifact_id: options.artifact_id,
                    hash: None,
                    limit,
                    actual: size,
                });
            }
        }
        hasher.update(&buffer[..read]);
        temp_file
            .write_all(&buffer[..read])
            .map_err(|source| ArtifactError::Io {
                path: temp_path.clone(),
                source,
            })?;
    }
    temp_file.flush().map_err(|source| ArtifactError::Io {
        path: temp_path.clone(),
        source,
    })?;
    temp_file.sync_all().map_err(|source| ArtifactError::Io {
        path: temp_path.clone(),
        source,
    })?;
    drop(temp_file);
    let sha256 = finalize_hex(hasher);
    if let Some(expected_size) = options.expected_size {
        if size != expected_size {
            return Err(ArtifactError::CorruptBlob {
                artifact_id: options.artifact_id,
                hash: options.expected_hash.map(str::to_owned),
                reason: format!("expected {expected_size} bytes, copied {size}"),
            });
        }
    }
    if let Some(expected_hash) = options.expected_hash {
        if sha256 != expected_hash {
            return Err(ArtifactError::CorruptBlob {
                artifact_id: options.artifact_id,
                hash: Some(expected_hash.to_owned()),
                reason: format!("expected SHA-256 {expected_hash}, copied {sha256}"),
            });
        }
    }
    fs::rename(&temp_path, &target).map_err(|source| ArtifactError::Io {
        path: target.clone(),
        source,
    })?;
    drop(guard);
    sync_parent_dir(parent);
    Ok(StreamWriteOutcome {
        size,
        sha256,
        overwritten,
    })
}

fn create_temp_file(
    parent: &Path,
    file_name: &std::ffi::OsStr,
) -> Result<(PathBuf, File), ArtifactError> {
    const MAX_ATTEMPTS: usize = 64;
    for _ in 0..MAX_ATTEMPTS {
        let sequence = NEXT_ARTIFACT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let mut name = OsString::from(".artifact.");
        name.push(file_name);
        name.push(format!(".{}.{sequence}.{nanos}.tmp", std::process::id()));
        let path = parent.join(name);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&path) {
            Ok(file) => {
                if let Err(source) = apply_private_permissions(&path) {
                    let _ = fs::remove_file(&path);
                    return Err(ArtifactError::Io { path, source });
                }
                return Ok((path, file));
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(source) => {
                return Err(ArtifactError::Io { path, source });
            }
        }
    }
    Err(ArtifactError::Io {
        path: parent.to_path_buf(),
        source: io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate a unique temporary file name",
        ),
    })
}

#[cfg(unix)]
fn apply_private_permissions(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn apply_private_permissions(_path: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn sync_parent_dir(parent: &Path) {
    if let Ok(directory) = File::open(parent) {
        let _ = directory.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_parent_dir(_parent: &Path) {}

fn finalize_hex(hasher: Sha256) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = hasher.finalize();
    let mut output = String::with_capacity(64);
    for byte in digest {
        output.push(HEX[usize::from(byte >> 4)] as char);
        output.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    output
}
