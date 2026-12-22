//! SA3 meeting-index cache, manifest, conditional download and manual upload
//! (S5-04).
//!
//! ## Cache layout and manifest
//!
//! Cached workbooks live directly under [`Sa3Paths::workbooks_dir`] using the
//! legacy filename `meeting_index_<meeting>.xlsx`. Next to each workbook is a
//! deterministic JSON manifest named `meeting_index_<meeting>.manifest.json`
//! (never matched by the status scan's `meeting_index_*.xlsx` pattern):
//!
//! ```json
//! {
//!   "schema_version": 1,
//!   "meeting": "TSGS3_125_Dallas",
//!   "local_filename": "meeting_index_TSGS3_125_Dallas.xlsx",
//!   "remote_filename": "TDoc_List.xlsx",
//!   "remote_mtime": "2025-01-02T03:04:05Z",
//!   "size_bytes": 1234,
//!   "sha256": "64 lowercase hex characters",
//!   "updated_at": "2025-01-02T03:05:00Z",
//!   "source": "remote",
//!   "original_filename": null
//! }
//! ```
//!
//! - `schema_version` is [`MANIFEST_SCHEMA_VERSION`] (`1`). Other versions are
//!   rejected on read.
//! - All timestamps are UTC RFC 3339 strings (chrono's serde representation);
//!   `remote_mtime` is the remote file's MDTM/Last-Modified time when known.
//!   `updated_at` is the cache write timestamp injected by the caller, making
//!   writes deterministic in tests.
//! - `source` is `remote` for a downloaded workbook, `manual` for an uploaded
//!   or imported workbook and `fallback` reserved for imported legacy cache
//!   entries. The current writer emits `remote` and `manual`.
//! - `remote_filename` and `original_filename` are `null` when not
//!   applicable. `original_filename` records the sanitized upload filename;
//!   the canonical local filename is always derived from the meeting.
//! - Serialization uses fixed struct field order, pretty JSON and one trailing
//!   newline; no maps or unordered collections are involved, so identical
//!   manifests serialize to identical bytes.
//!
//! Manifest and workbook writes are atomic, contain the meeting identifier
//! and filename to safe single path segments, reject symlinked cache roots or
//! cache files, and remove temporary `.part` downloads on every outcome.
//!
//! ## Conditional load and fallback
//!
//! [`IndexCache::load_index`] lists `<base_path>/<meeting>/Docs`, selects the
//! index workbook with the legacy [`find_index_file`] heuristic, reads remote
//! metadata (matching the legacy `MDTM` mtime check), and compares the remote
//! modification time with the cached entry:
//!
//! - When a valid cache exists (manifest + size + SHA-256 + SA3 workbook
//!   validation) and the remote mtime is equal to or older than the cache's
//!   effective mtime, the workbook is reused without downloading. The
//!   effective mtime is the manifest's recorded `remote_mtime` when known,
//!   otherwise `updated_at` (manual uploads). Remote metadata with no mtime is
//!   treated like the legacy `None` MDTM result: download to be safe.
//! - Otherwise the workbook is downloaded to `<local filename>.part` with a
//!   bounded byte limit ([`DEFAULT_MAX_INDEX_DOWNLOAD_BYTES`], 64 MiB),
//!   validated with the S5-03 loader, and only then atomically moved over the
//!   canonical workbook before its manifest is atomically written.
//! - A downloaded workbook that fails validation leaves the previous canonical
//!   cache untouched and returns a typed [`IndexCacheError::Workbook`] error
//!   (it is not used as a fallback, matching the explicit corruption rule).
//! - Transport errors from listing, metadata or download fall back to a valid
//!   local cache with `cached = true`, `fallback = true`, a warning and
//!   `last_error`. With no usable cache the typed error is returned. A missing
//!   remote `.xlsx` file is a typed [`IndexCacheError::NoRemoteIndex`] error,
//!   matching legacy behavior (no cache fallback for "No Excel").
//!
//! ## Manual upload and selection
//!
//! [`IndexCache::save_manual_upload`] validates size and the S5-03 workbook
//! dialect before touching the cache, writes the canonical workbook and a
//! `source = manual` manifest atomically, and rejects unsafe original
//! filenames. [`IndexCache::save_manual_file`] imports an existing regular,
//! non-symlink file contained under a caller-supplied allowed root using the
//! same validation and atomic write path. [`IndexCache::load_cached_index`]
//! loads a valid cache without contacting the remote archive.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use glue_3gpp::transport::{
    join_remote_path, DownloadOptions, NativeTransport, RemoteEntry, RemoteMetadata,
    RemoteTransport, TransportError,
};
use glue_core::fs::{atomic_write, atomic_write_create_parents, FsError};
use glue_core::paths::{contained_join, ensure_under, PathError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::config::{
    normalize_meeting_identifier, Sa3Settings, INDEX_FILE_PREFIX, INDEX_FILE_SUFFIX,
};
use crate::index::MeetingIndex;
use crate::meetings::{transport_from_settings, MeetingsError, SelectedMeeting};
use crate::model::{Sa3Error, Sa3Meeting};
use crate::paths::Sa3Paths;
use crate::workbook::{Sa3IndexWorkbook, WorkbookIndexError};

/// Manifest schema version written and accepted by this module.
pub const MANIFEST_SCHEMA_VERSION: u32 = 1;

/// Suffix of a meeting-index manifest filename (`meeting_index_<meeting>.manifest.json`).
///
/// The manifest filename intentionally does not match `meeting_index_*.xlsx`.
pub const MANIFEST_FILE_SUFFIX: &str = ".manifest.json";

/// Default maximum accepted workbook/download/upload size (64 MiB).
pub const DEFAULT_MAX_INDEX_DOWNLOAD_BYTES: u64 = 64 * 1024 * 1024;

/// Maximum accepted manifest file size (64 KiB).
pub const MAX_MANIFEST_BYTES: usize = 64 * 1024;

/// Maximum accepted sanitized original upload filename length in bytes.
pub const MAX_ORIGINAL_FILENAME_BYTES: usize = 255;

/// Legacy substring hints used to disambiguate multiple `.xlsx` files, in
/// legacy order (`find_index_file` checks each and accepts a unique match).
pub const INDEX_FILE_HINTS: &[&str] = &["TDoc_List", "DocList", "Index", "Meeting"];

/// Errors produced by SA3 index cache operations.
#[derive(Debug, Error)]
pub enum IndexCacheError {
    /// Meeting identifier, settings or path derivation was invalid.
    #[error(transparent)]
    Sa3(#[from] Sa3Error),

    /// A constructed cache path escaped its root or contained traversal.
    #[error(transparent)]
    Path(#[from] PathError),

    /// A remote transport operation failed.
    #[error("remote meeting index {operation} failed: {source}")]
    Transport {
        operation: &'static str,
        #[source]
        source: TransportError,
    },

    /// The remote meeting `Docs` directory contained no `.xlsx` index file.
    #[error("no .xlsx meeting index file found in {remote_dir}")]
    NoRemoteIndex { remote_dir: String },

    /// Filesystem access failed while reading or writing cache state.
    #[error("SA3 cache I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    /// An atomic-write helper failed.
    #[error(transparent)]
    Fs(#[from] FsError),

    /// Manifest JSON was missing, unreadable, malformed or inconsistent.
    #[error("invalid meeting index manifest {path}: {reason}")]
    Manifest { path: PathBuf, reason: String },

    /// A cached workbook failed local validation (size, hash, safety or parse).
    #[error("invalid cached meeting index {path}: {reason}")]
    InvalidCache { path: PathBuf, reason: String },

    /// Workbook loading through the S5-03 dialect failed.
    #[error("failed to parse meeting index workbook {path}: {source}")]
    Workbook {
        path: PathBuf,
        #[source]
        source: WorkbookIndexError,
    },

    /// A download, upload or selected local file exceeded the byte limit.
    #[error("{what} exceeds the maximum of {limit} bytes")]
    TooLarge { what: String, limit: u64 },

    /// An original upload filename was not a safe single component.
    #[error("invalid original workbook filename {0:?}")]
    InvalidFilename(String),

    /// A local manual workbook selection was not allowed.
    #[error("invalid local workbook selection: {0}")]
    InvalidSelection(String),

    /// The configured maximum download size was zero.
    #[error("maximum index download size must be greater than zero")]
    InvalidLimit,

    /// The workbook cache root is a symlink or not a directory.
    #[error("meeting index cache directory {path} is unsafe: {reason}")]
    UnsafeCacheRoot { path: PathBuf, reason: String },
}

/// Where a cached meeting-index workbook came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IndexSource {
    /// Downloaded from the remote archive.
    Remote,
    /// Uploaded or imported manually.
    Manual,
    /// Fallback entry (accepted on read for compatibility/imports).
    Fallback,
}

/// Deterministic manifest describing one cached meeting-index workbook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexManifest {
    /// Manifest schema version ([`MANIFEST_SCHEMA_VERSION`]).
    pub schema_version: u32,
    /// Normalized meeting folder identifier.
    pub meeting: String,
    /// Canonical cached workbook filename (`meeting_index_<meeting>.xlsx`).
    pub local_filename: String,
    /// Remote `.xlsx` filename the workbook came from, if any.
    #[serde(default)]
    pub remote_filename: Option<String>,
    /// Remote modification time in UTC (RFC 3339), when known.
    #[serde(default)]
    pub remote_mtime: Option<DateTime<Utc>>,
    /// Cached workbook size in bytes.
    pub size_bytes: u64,
    /// Lowercase SHA-256 hex digest of the cached workbook bytes.
    pub sha256: String,
    /// Cache write timestamp in UTC (RFC 3339), injected by the caller.
    pub updated_at: DateTime<Utc>,
    /// Origin of the cached workbook.
    pub source: IndexSource,
    /// Sanitized original upload filename for manual uploads, if known.
    #[serde(default)]
    pub original_filename: Option<String>,
}

impl IndexManifest {
    /// True when the manifest describes the expected meeting/local filename
    /// and uses the supported schema version.
    pub fn validate(&self, meeting: &str, local_filename: &str) -> Result<(), String> {
        if self.schema_version != MANIFEST_SCHEMA_VERSION {
            return Err(format!(
                "unsupported manifest schema_version {} (expected {})",
                self.schema_version, MANIFEST_SCHEMA_VERSION
            ));
        }
        if self.meeting != meeting {
            return Err(format!(
                "manifest meeting {:?} does not match expected {:?}",
                self.meeting, meeting
            ));
        }
        if self.local_filename != local_filename {
            return Err(format!(
                "manifest local_filename {:?} does not match expected {:?}",
                self.local_filename, local_filename
            ));
        }
        if !is_valid_sha256_hex(&self.sha256) {
            return Err("manifest sha256 must be 64 hexadecimal characters".to_owned());
        }
        if let Some(remote_filename) = &self.remote_filename {
            if !is_safe_entry_name(remote_filename) {
                return Err(format!(
                    "manifest remote_filename {remote_filename:?} is not a safe file name"
                ));
            }
        }
        if let Some(original_filename) = &self.original_filename {
            validate_original_filename(original_filename).map_err(|error| error.to_string())?;
        }
        Ok(())
    }
}

/// Result of the legacy `.xlsx` index-file selection heuristic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexFileChoice {
    /// Selected `.xlsx` filename, or `None` when no `.xlsx` file exists.
    pub filename: Option<String>,
    /// Unique legacy hint (`TDoc_List`, `DocList`, `Index`, `Meeting`) that
    /// selected the file, when multiple `.xlsx` files existed.
    pub matched_hint: Option<&'static str>,
    /// True when multiple `.xlsx` files existed and no unique hint matched, so
    /// the first `.xlsx` file was chosen with a warning.
    pub ambiguous: bool,
}

impl IndexFileChoice {
    /// Selected remote filename, if any.
    pub fn found(&self) -> Option<&str> {
        self.filename.as_deref()
    }

    /// Consume the choice and return the selected filename.
    pub fn into_filename(self) -> Option<String> {
        self.filename
    }

    /// Warning message for the ambiguous fallback selection, if any.
    pub fn warning(&self) -> Option<String> {
        if !self.ambiguous {
            return None;
        }
        let filename = self.filename.as_deref().unwrap_or("");
        Some(format!(
            "multiple .xlsx files found in meeting Docs and no unique legacy index hint matched; using {filename:?}"
        ))
    }
}

/// Legacy `find_index_file` heuristic over a meeting `Docs` directory listing.
///
/// Only non-directory entries with a safe single-component name ending in
/// lowercase `.xlsx` are considered. One match is chosen directly. With
/// multiple matches, each hint in [`INDEX_FILE_HINTS`] is checked in order and
/// a unique substring match wins; otherwise the first `.xlsx` in listing order
/// is returned with [`IndexFileChoice::ambiguous`] set. No `.xlsx` entry yields
/// a choice whose `filename` is `None`.
pub fn find_index_file(entries: &[RemoteEntry]) -> IndexFileChoice {
    let xlsx_files: Vec<&str> = entries
        .iter()
        .filter(|entry| !entry.is_dir)
        .map(|entry| entry.name.as_str())
        .filter(|name| is_safe_entry_name(name) && name.ends_with(".xlsx"))
        .collect();

    match xlsx_files.as_slice() {
        [] => IndexFileChoice {
            filename: None,
            matched_hint: None,
            ambiguous: false,
        },
        [only] => IndexFileChoice {
            filename: Some((*only).to_owned()),
            matched_hint: None,
            ambiguous: false,
        },
        _ => {
            for hint in INDEX_FILE_HINTS {
                let matches: Vec<&str> = xlsx_files
                    .iter()
                    .copied()
                    .filter(|name| name.contains(hint))
                    .collect();
                if matches.len() == 1 {
                    return IndexFileChoice {
                        filename: Some(matches[0].to_owned()),
                        matched_hint: Some(hint),
                        ambiguous: false,
                    };
                }
            }
            IndexFileChoice {
                filename: Some(xlsx_files[0].to_owned()),
                matched_hint: None,
                ambiguous: true,
            }
        }
    }
}

/// Outcome of loading a meeting index (cache reuse, download, fallback or
/// manual upload).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexLoadOutcome {
    /// Loaded meeting index (workbook headers, rows and meeting metadata).
    pub index: MeetingIndex,
    /// Manifest describing the loaded cached workbook.
    pub manifest: IndexManifest,
    /// Canonical local workbook path.
    pub workbook_path: PathBuf,
    /// True when existing cached content was reused without downloading
    /// (including fallback loads).
    pub cached: bool,
    /// True when this call downloaded and replaced the cached workbook.
    pub downloaded: bool,
    /// True when remote access failed and the local cache was used instead.
    pub fallback: bool,
    /// True when this call saved a manual upload/import.
    pub manual_upload: bool,
    /// Remote filename observed/used for this load, when known.
    pub remote_filename: Option<String>,
    /// Remote mtime observed for this load, when known.
    pub remote_mtime: Option<DateTime<Utc>>,
    /// Non-fatal warnings (ambiguous remote selection, cache fallback, ...).
    pub warnings: Vec<String>,
    /// Remote error message that triggered a fallback, if any.
    pub last_error: Option<String>,
}

impl IndexLoadOutcome {
    /// Manifest source (`remote`, `manual`, `fallback`).
    pub fn source(&self) -> IndexSource {
        self.manifest.source
    }
}

/// SA3 meeting-index cache backed by an injectable [`RemoteTransport`].
///
/// Construction never contacts the network. Production code uses
/// [`IndexCache::from_settings`]; tests inject a fake transport through
/// [`IndexCache::new`].
pub struct IndexCache {
    settings: Sa3Settings,
    transport: Arc<dyn RemoteTransport>,
    max_download_bytes: u64,
}

impl IndexCache {
    /// Build a cache from resolved settings and an injected transport.
    pub fn new(settings: Sa3Settings, transport: Arc<dyn RemoteTransport>) -> Self {
        Self {
            settings,
            transport,
            max_download_bytes: DEFAULT_MAX_INDEX_DOWNLOAD_BYTES,
        }
    }

    /// Build a cache backed by the native FTP transport derived from
    /// `settings`. Construction validates configuration only and opens no
    /// connection.
    pub fn from_settings(settings: Sa3Settings) -> Result<Self, IndexCacheError> {
        let transport: NativeTransport =
            transport_from_settings(&settings).map_err(|error| match error {
                MeetingsError::Transport(source) => IndexCacheError::Transport {
                    operation: "transport construction",
                    source,
                },
                MeetingsError::Sa3(error) => IndexCacheError::Sa3(error),
                other => IndexCacheError::Sa3(Sa3Error::Config(other.to_string())),
            })?;
        Ok(Self::new(settings, Arc::new(transport)))
    }

    /// Override the maximum accepted download/upload size in bytes.
    pub fn with_max_download_bytes(mut self, max_bytes: u64) -> Result<Self, IndexCacheError> {
        if max_bytes == 0 {
            return Err(IndexCacheError::InvalidLimit);
        }
        self.max_download_bytes = max_bytes;
        Ok(self)
    }

    /// Configured maximum accepted download/upload size.
    pub fn max_download_bytes(&self) -> u64 {
        self.max_download_bytes
    }

    /// Resolved SA3 settings.
    pub fn settings(&self) -> &Sa3Settings {
        &self.settings
    }

    /// Load a meeting index from cache, falling back to the remote archive
    /// only when the cache is missing/stale/unusable. `now` is recorded as
    /// `updated_at` when a workbook is downloaded.
    pub fn load_index(
        &self,
        meeting: &str,
        now: DateTime<Utc>,
    ) -> Result<IndexLoadOutcome, IndexCacheError> {
        let paths = &self.settings.paths;
        let cache_paths = resolve_cache_paths(paths, meeting)?;
        let meeting = cache_paths.meeting.clone();
        let valid_cache = self.read_valid_cache(&cache_paths).ok();

        let docs_path = self.settings.meeting_docs_path(&meeting)?;
        let entries = match self.transport.list_dir(&docs_path) {
            Ok(entries) => entries,
            Err(source) => {
                return fallback_or_error(
                    valid_cache,
                    Vec::new(),
                    IndexCacheError::Transport {
                        operation: "listing",
                        source,
                    },
                    None,
                    None,
                )
            }
        };

        let choice = find_index_file(&entries);
        let Some(remote_filename) = choice.filename.clone() else {
            return Err(IndexCacheError::NoRemoteIndex {
                remote_dir: docs_path,
            });
        };
        let mut warnings = Vec::new();
        if let Some(warning) = choice.warning() {
            warnings.push(warning);
        }

        let remote_path = match join_remote_path(&docs_path, &remote_filename) {
            Ok(path) => path,
            Err(source) => {
                return fallback_or_error(
                    valid_cache,
                    warnings,
                    IndexCacheError::Transport {
                        operation: "path resolution",
                        source,
                    },
                    Some(remote_filename),
                    None,
                )
            }
        };

        let metadata: RemoteMetadata = match self.transport.metadata(&remote_path) {
            Ok(metadata) => metadata,
            Err(source) => {
                return fallback_or_error(
                    valid_cache,
                    warnings,
                    IndexCacheError::Transport {
                        operation: "metadata",
                        source,
                    },
                    Some(remote_filename),
                    None,
                )
            }
        };
        let remote_mtime = metadata.modified;

        if let Some(cache) = valid_cache {
            if cache_is_fresh(&cache.manifest, remote_mtime) {
                return Ok(outcome_from_cache(
                    cache,
                    true,
                    false,
                    false,
                    warnings,
                    None,
                    Some(remote_filename),
                    remote_mtime,
                ));
            }
            return self.download_and_commit(
                cache_paths,
                &remote_path,
                &remote_filename,
                remote_mtime,
                now,
                Some(cache),
                warnings,
            );
        }

        self.download_and_commit(
            cache_paths,
            &remote_path,
            &remote_filename,
            remote_mtime,
            now,
            None,
            warnings,
        )
    }

    /// Load the index for a typed [`Sa3Meeting`] by its folder name.
    pub fn load_meeting_index(
        &self,
        meeting: &Sa3Meeting,
        now: DateTime<Utc>,
    ) -> Result<IndexLoadOutcome, IndexCacheError> {
        self.load_index(&meeting.name, now)
    }

    /// Load the index for an S5-02 [`SelectedMeeting`].
    ///
    /// The canonical local filename is always derived from the meeting
    /// identifier; `selected.index_filename` is not trusted as a path.
    pub fn load_selected_meeting(
        &self,
        selected: &SelectedMeeting,
        now: DateTime<Utc>,
    ) -> Result<IndexLoadOutcome, IndexCacheError> {
        self.load_index(&selected.meeting.name, now)
    }

    /// Load a valid local cache without contacting the remote archive.
    pub fn load_cached_index(&self, meeting: &str) -> Result<IndexLoadOutcome, IndexCacheError> {
        let cache_paths = resolve_cache_paths(&self.settings.paths, meeting)?;
        let cache = self.read_valid_cache(&cache_paths)?;
        let remote_filename = cache.manifest.remote_filename.clone();
        let remote_mtime = cache.manifest.remote_mtime;
        Ok(outcome_from_cache(
            cache,
            true,
            false,
            false,
            Vec::new(),
            None,
            remote_filename,
            remote_mtime,
        ))
    }

    /// Save uploaded workbook bytes as the manual cached index for `meeting`.
    ///
    /// Validation (meeting identifier, filename, size limit, S5-03 workbook
    /// dialect) happens before any cache file is touched, so rejected uploads
    /// leave an existing cache intact.
    pub fn save_manual_upload(
        &self,
        meeting: &str,
        bytes: impl AsRef<[u8]>,
        original_filename: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<IndexLoadOutcome, IndexCacheError> {
        let paths = &self.settings.paths;
        let cache_paths = resolve_cache_paths(paths, meeting)?;
        let bytes = bytes.as_ref();
        let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if size > self.max_download_bytes {
            return Err(IndexCacheError::TooLarge {
                what: format!("uploaded workbook for {}", cache_paths.meeting),
                limit: self.max_download_bytes,
            });
        }
        let original_filename = sanitize_original_filename(original_filename)?;
        let workbook = Sa3IndexWorkbook::load_bytes(bytes, cache_paths.local_filename.clone())
            .map_err(|source| IndexCacheError::Workbook {
                path: cache_paths.workbook_path.clone(),
                source,
            })?;

        let manifest = IndexManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            meeting: cache_paths.meeting.clone(),
            local_filename: cache_paths.local_filename.clone(),
            remote_filename: None,
            remote_mtime: None,
            size_bytes: size,
            sha256: sha256_hex_bytes(bytes),
            updated_at: now,
            source: IndexSource::Manual,
            original_filename,
        };
        manifest
            .validate(&cache_paths.meeting, &cache_paths.local_filename)
            .map_err(|reason| IndexCacheError::Manifest {
                path: cache_paths.manifest_path.clone(),
                reason,
            })?;
        let serialized_manifest = manifest_bytes(&manifest)?;

        ensure_safe_cache_root(&paths.workbooks_dir, true)?;
        atomic_write_create_parents(&cache_paths.workbook_path, bytes)?;
        atomic_write(&cache_paths.manifest_path, &serialized_manifest)?;

        let index = build_index(workbook, &cache_paths.meeting, &cache_paths.local_filename);
        Ok(IndexLoadOutcome {
            index,
            manifest: manifest.clone(),
            workbook_path: cache_paths.workbook_path,
            cached: false,
            downloaded: false,
            fallback: false,
            manual_upload: true,
            remote_filename: manifest.remote_filename,
            remote_mtime: manifest.remote_mtime,
            warnings: Vec::new(),
            last_error: None,
        })
    }

    /// Select an existing local workbook file under `allowed_root` and copy it
    /// atomically into the meeting cache as a manual upload.
    ///
    /// The path must be lexically free of `..`, resolve (after canonicalizing)
    /// inside the canonical `allowed_root`, and point to a regular non-symlink
    /// file within the configured size limit that parses as an SA3 index.
    pub fn save_manual_file(
        &self,
        meeting: &str,
        source_path: &Path,
        allowed_root: &Path,
        now: DateTime<Utc>,
    ) -> Result<IndexLoadOutcome, IndexCacheError> {
        let bytes = read_selected_file(source_path, allowed_root, self.max_download_bytes)?;
        let original_filename = source_path.file_name().and_then(|name| name.to_str());
        self.save_manual_upload(meeting, bytes, original_filename, now)
    }

    fn read_valid_cache(&self, cache_paths: &CachePaths) -> Result<ValidCache, IndexCacheError> {
        ensure_safe_cache_root(&self.settings.paths.workbooks_dir, false)?;
        let manifest = read_manifest_at(
            &cache_paths.manifest_path,
            &cache_paths.meeting,
            &cache_paths.local_filename,
        )?;
        if manifest.size_bytes > self.max_download_bytes {
            return Err(IndexCacheError::InvalidCache {
                path: cache_paths.workbook_path.clone(),
                reason: format!(
                    "cached workbook size {} exceeds limit {}",
                    manifest.size_bytes, self.max_download_bytes
                ),
            });
        }
        let metadata = regular_file_metadata(&cache_paths.workbook_path).map_err(|source| {
            IndexCacheError::InvalidCache {
                path: cache_paths.workbook_path.clone(),
                reason: format!("workbook is not a readable regular file: {source}"),
            }
        })?;
        if metadata.len() != manifest.size_bytes {
            return Err(IndexCacheError::InvalidCache {
                path: cache_paths.workbook_path.clone(),
                reason: format!(
                    "workbook size {} does not match manifest size {}",
                    metadata.len(),
                    manifest.size_bytes
                ),
            });
        }
        let actual_sha256 = sha256_hex_file(&cache_paths.workbook_path).map_err(|source| {
            IndexCacheError::InvalidCache {
                path: cache_paths.workbook_path.clone(),
                reason: format!("failed to hash cached workbook: {source}"),
            }
        })?;
        if !actual_sha256.eq_ignore_ascii_case(&manifest.sha256) {
            return Err(IndexCacheError::InvalidCache {
                path: cache_paths.workbook_path.clone(),
                reason: "cached workbook SHA-256 does not match manifest".to_owned(),
            });
        }
        let workbook =
            Sa3IndexWorkbook::load_path(&cache_paths.workbook_path).map_err(|source| {
                IndexCacheError::Workbook {
                    path: cache_paths.workbook_path.clone(),
                    source,
                }
            })?;
        let index = build_index(workbook, &cache_paths.meeting, &cache_paths.local_filename);
        Ok(ValidCache {
            manifest,
            workbook_path: cache_paths.workbook_path.clone(),
            index,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn download_and_commit(
        &self,
        cache_paths: CachePaths,
        remote_path: &str,
        remote_filename: &str,
        remote_mtime: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
        valid_cache: Option<ValidCache>,
        warnings: Vec<String>,
    ) -> Result<IndexLoadOutcome, IndexCacheError> {
        let paths = &self.settings.paths;
        ensure_safe_cache_root(&paths.workbooks_dir, true)?;
        let part_path = part_path_for(&cache_paths.workbook_path);
        prepare_staging_path(&part_path)?;
        let mut guard = PartGuard::new(part_path.clone());

        let options = DownloadOptions {
            force: true,
            skip_unchanged: false,
            expected_sha256: None,
            max_bytes: Some(self.max_download_bytes),
        };
        if let Err(source) = self.transport.download(remote_path, &part_path, &options) {
            return fallback_or_error(
                valid_cache,
                warnings,
                IndexCacheError::Transport {
                    operation: "download",
                    source,
                },
                Some(remote_filename.to_owned()),
                remote_mtime,
            );
        }

        let metadata = match regular_file_metadata(&part_path) {
            Ok(metadata) => metadata,
            Err(source) => {
                return fallback_or_error(
                    valid_cache,
                    warnings,
                    IndexCacheError::Io {
                        path: part_path.clone(),
                        source,
                    },
                    Some(remote_filename.to_owned()),
                    remote_mtime,
                )
            }
        };
        if metadata.len() > self.max_download_bytes {
            return fallback_or_error(
                valid_cache,
                warnings,
                IndexCacheError::TooLarge {
                    what: format!("downloaded workbook for {}", cache_paths.meeting),
                    limit: self.max_download_bytes,
                },
                Some(remote_filename.to_owned()),
                remote_mtime,
            );
        }

        // Validate the staged workbook before replacing the canonical cache.
        let workbook = Sa3IndexWorkbook::load_path(&part_path).map_err(|source| {
            IndexCacheError::Workbook {
                path: cache_paths.workbook_path.clone(),
                source,
            }
        })?;
        let sha256 = match sha256_hex_file(&part_path) {
            Ok(digest) => digest,
            Err(source) => {
                return fallback_or_error(
                    valid_cache,
                    warnings,
                    IndexCacheError::Io {
                        path: part_path.clone(),
                        source,
                    },
                    Some(remote_filename.to_owned()),
                    remote_mtime,
                )
            }
        };

        let manifest = IndexManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            meeting: cache_paths.meeting.clone(),
            local_filename: cache_paths.local_filename.clone(),
            remote_filename: Some(remote_filename.to_owned()),
            remote_mtime,
            size_bytes: metadata.len(),
            sha256,
            updated_at: now,
            source: IndexSource::Remote,
            original_filename: None,
        };
        manifest
            .validate(&cache_paths.meeting, &cache_paths.local_filename)
            .map_err(|reason| IndexCacheError::Manifest {
                path: cache_paths.manifest_path.clone(),
                reason,
            })?;
        let serialized_manifest = manifest_bytes(&manifest)?;

        fs::rename(&part_path, &cache_paths.workbook_path).map_err(|source| {
            IndexCacheError::Io {
                path: cache_paths.workbook_path.clone(),
                source,
            }
        })?;
        guard.keep = true;
        atomic_write(&cache_paths.manifest_path, &serialized_manifest)?;

        let index = build_index(workbook, &cache_paths.meeting, &cache_paths.local_filename);
        Ok(IndexLoadOutcome {
            index,
            manifest: manifest.clone(),
            workbook_path: cache_paths.workbook_path,
            cached: false,
            downloaded: true,
            fallback: false,
            manual_upload: false,
            remote_filename: manifest.remote_filename,
            remote_mtime: manifest.remote_mtime,
            warnings,
            last_error: None,
        })
    }
}

/// Canonical cache path and filename metadata for one meeting.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CachePaths {
    meeting: String,
    local_filename: String,
    workbook_path: PathBuf,
    manifest_path: PathBuf,
}

/// Cached workbook that passed manifest, size, SHA-256, safety and S5-03 parse
/// validation.
#[derive(Debug, Clone)]
struct ValidCache {
    manifest: IndexManifest,
    workbook_path: PathBuf,
    index: MeetingIndex,
}

fn cache_paths_for_meeting(paths: &Sa3Paths, meeting: &str) -> Result<CachePaths, IndexCacheError> {
    Ok(CachePaths {
        meeting: meeting.to_owned(),
        local_filename: format!("{INDEX_FILE_PREFIX}{meeting}{INDEX_FILE_SUFFIX}"),
        workbook_path: paths
            .workbooks_dir
            .join(format!("{INDEX_FILE_PREFIX}{meeting}{INDEX_FILE_SUFFIX}")),
        manifest_path: paths.workbooks_dir.join(format!(
            "{INDEX_FILE_PREFIX}{meeting}{MANIFEST_FILE_SUFFIX}"
        )),
    })
}

fn resolve_cache_paths(paths: &Sa3Paths, meeting: &str) -> Result<CachePaths, IndexCacheError> {
    if paths.workbooks_dir.as_os_str().is_empty() {
        return Err(IndexCacheError::Sa3(Sa3Error::Config(
            "workbooks_dir must not be empty".to_owned(),
        )));
    }
    let normalized = normalize_meeting_identifier(meeting)?;
    let cache_paths = cache_paths_for_meeting(paths, &normalized)?;
    ensure_under(&paths.workbooks_dir, &cache_paths.workbook_path)?;
    ensure_under(&paths.workbooks_dir, &cache_paths.manifest_path)?;
    Ok(cache_paths)
}

/// Canonical cached workbook path for `meeting` under `paths.workbooks_dir`.
pub fn cache_workbook_path(paths: &Sa3Paths, meeting: &str) -> Result<PathBuf, IndexCacheError> {
    Ok(resolve_cache_paths(paths, meeting)?.workbook_path)
}

/// Canonical manifest path for `meeting` under `paths.workbooks_dir`.
pub fn manifest_path(paths: &Sa3Paths, meeting: &str) -> Result<PathBuf, IndexCacheError> {
    Ok(resolve_cache_paths(paths, meeting)?.manifest_path)
}

/// Deterministically serialize a manifest to pretty JSON with one trailing
/// newline.
pub fn manifest_bytes(manifest: &IndexManifest) -> Result<Vec<u8>, IndexCacheError> {
    let mut bytes =
        serde_json::to_vec_pretty(manifest).map_err(|error| IndexCacheError::Manifest {
            path: PathBuf::from("<manifest>"),
            reason: error.to_string(),
        })?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// Read and validate the manifest for `meeting`.
pub fn load_manifest(paths: &Sa3Paths, meeting: &str) -> Result<IndexManifest, IndexCacheError> {
    let cache_paths = resolve_cache_paths(paths, meeting)?;
    read_manifest_at(
        &cache_paths.manifest_path,
        &cache_paths.meeting,
        &cache_paths.local_filename,
    )
}

/// Scan `paths.workbooks_dir` for valid manifests, sorted by meeting and local
/// filename. Unreadable directories, symlinks and invalid manifests are
/// ignored without mutating state or contacting the network.
pub fn scan_manifests(paths: &Sa3Paths) -> Vec<IndexManifest> {
    let root = &paths.workbooks_dir;
    match fs::symlink_metadata(root) {
        Ok(metadata) if metadata.file_type().is_dir() && !metadata.file_type().is_symlink() => {}
        _ => return Vec::new(),
    }
    let Ok(read_dir) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut manifests = Vec::new();
    for entry in read_dir.flatten() {
        let filename = entry.file_name().to_string_lossy().into_owned();
        let Some(meeting) = meeting_from_manifest_filename(&filename) else {
            continue;
        };
        let Ok(normalized) = normalize_meeting_identifier(meeting) else {
            continue;
        };
        if normalized != meeting {
            continue;
        }
        let local_filename = format!("{INDEX_FILE_PREFIX}{meeting}{INDEX_FILE_SUFFIX}");
        if let Ok(manifest) = read_manifest_at(&entry.path(), meeting, &local_filename) {
            manifests.push(manifest);
        }
    }
    manifests.sort_by(|left, right| {
        left.meeting
            .cmp(&right.meeting)
            .then_with(|| left.local_filename.cmp(&right.local_filename))
    });
    manifests
}

/// Remove the cached workbook and manifest for `meeting`.
///
/// Returns `true` when at least one cache file was removed, `false` when
/// neither existed. Missing cache roots are treated as empty; symlinked or
/// non-regular cache files are rejected.
pub fn remove_cached_index(paths: &Sa3Paths, meeting: &str) -> Result<bool, IndexCacheError> {
    let cache_paths = resolve_cache_paths(paths, meeting)?;
    match fs::symlink_metadata(&paths.workbooks_dir) {
        Ok(metadata) if metadata.file_type().is_dir() && !metadata.file_type().is_symlink() => {}
        Ok(_) => {
            return Err(IndexCacheError::UnsafeCacheRoot {
                path: paths.workbooks_dir.clone(),
                reason: "cache root is a symlink or not a directory".to_owned(),
            })
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(source) => {
            return Err(IndexCacheError::Io {
                path: paths.workbooks_dir.clone(),
                source,
            })
        }
    }

    let mut existing = Vec::new();
    for path in [&cache_paths.manifest_path, &cache_paths.workbook_path] {
        match fs::symlink_metadata(path) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
                    return Err(IndexCacheError::InvalidCache {
                        path: path.clone(),
                        reason: "cache entry is a symlink or not a regular file".to_owned(),
                    });
                }
                existing.push(path.clone());
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(IndexCacheError::Io {
                    path: path.clone(),
                    source,
                })
            }
        }
    }

    let removed = !existing.is_empty();
    for path in existing {
        fs::remove_file(&path).map_err(|source| IndexCacheError::Io { path, source })?;
    }
    Ok(removed)
}

fn cache_is_fresh(manifest: &IndexManifest, remote_mtime: Option<DateTime<Utc>>) -> bool {
    let Some(remote_mtime) = remote_mtime else {
        // Legacy `_use_cached_index` downloads to be safe when MDTM fails.
        return false;
    };
    let reference = manifest.remote_mtime.unwrap_or(manifest.updated_at);
    remote_mtime <= reference
}

#[allow(clippy::too_many_arguments)]
fn outcome_from_cache(
    cache: ValidCache,
    cached: bool,
    downloaded: bool,
    fallback: bool,
    warnings: Vec<String>,
    last_error: Option<String>,
    remote_filename: Option<String>,
    remote_mtime: Option<DateTime<Utc>>,
) -> IndexLoadOutcome {
    IndexLoadOutcome {
        index: cache.index,
        manifest: cache.manifest,
        workbook_path: cache.workbook_path,
        cached,
        downloaded,
        fallback,
        manual_upload: false,
        remote_filename,
        remote_mtime,
        warnings,
        last_error,
    }
}

fn fallback_or_error(
    valid_cache: Option<ValidCache>,
    mut warnings: Vec<String>,
    error: IndexCacheError,
    remote_filename: Option<String>,
    remote_mtime: Option<DateTime<Utc>>,
) -> Result<IndexLoadOutcome, IndexCacheError> {
    match valid_cache {
        Some(cache) => {
            let message = format!("remote meeting index unavailable; using cached index: {error}");
            warnings.push(message);
            let remote_filename =
                remote_filename.or_else(|| cache.manifest.remote_filename.clone());
            let remote_mtime = remote_mtime.or(cache.manifest.remote_mtime);
            let last_error = Some(error.to_string());
            Ok(outcome_from_cache(
                cache,
                true,
                false,
                true,
                warnings,
                last_error,
                remote_filename,
                remote_mtime,
            ))
        }
        None => Err(error),
    }
}

fn build_index(workbook: Sa3IndexWorkbook, meeting: &str, local_filename: &str) -> MeetingIndex {
    MeetingIndex::from_workbook(workbook)
        .with_meeting(meeting)
        .with_filename(local_filename)
}

fn read_manifest_at(
    path: &Path,
    expected_meeting: &str,
    expected_local_filename: &str,
) -> Result<IndexManifest, IndexCacheError> {
    let metadata = fs::symlink_metadata(path).map_err(|source| IndexCacheError::Manifest {
        path: path.to_path_buf(),
        reason: format!("cannot read manifest metadata: {source}"),
    })?;
    if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
        return Err(IndexCacheError::Manifest {
            path: path.to_path_buf(),
            reason: "manifest is a symlink or not a regular file".to_owned(),
        });
    }
    let size = usize::try_from(metadata.len()).unwrap_or(usize::MAX);
    if size > MAX_MANIFEST_BYTES {
        return Err(IndexCacheError::Manifest {
            path: path.to_path_buf(),
            reason: format!("manifest exceeds {MAX_MANIFEST_BYTES} bytes"),
        });
    }
    let text =
        glue_core::fs::read_to_string_limited(path, MAX_MANIFEST_BYTES).map_err(|error| {
            IndexCacheError::Manifest {
                path: path.to_path_buf(),
                reason: error.to_string(),
            }
        })?;
    let manifest: IndexManifest =
        serde_json::from_str(&text).map_err(|error| IndexCacheError::Manifest {
            path: path.to_path_buf(),
            reason: error.to_string(),
        })?;
    manifest
        .validate(expected_meeting, expected_local_filename)
        .map_err(|reason| IndexCacheError::Manifest {
            path: path.to_path_buf(),
            reason,
        })?;
    Ok(manifest)
}

fn meeting_from_manifest_filename(filename: &str) -> Option<&str> {
    let remainder = filename.strip_prefix(INDEX_FILE_PREFIX)?;
    let meeting = remainder.strip_suffix(MANIFEST_FILE_SUFFIX)?;
    if meeting.is_empty() {
        None
    } else {
        Some(meeting)
    }
}

fn ensure_safe_cache_root(root: &Path, create: bool) -> Result<(), IndexCacheError> {
    if root.as_os_str().is_empty() {
        return Err(IndexCacheError::Sa3(Sa3Error::Config(
            "workbooks_dir must not be empty".to_owned(),
        )));
    }
    match fs::symlink_metadata(root) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(IndexCacheError::UnsafeCacheRoot {
                    path: root.to_path_buf(),
                    reason: "cache root is a symlink".to_owned(),
                });
            }
            if !metadata.file_type().is_dir() {
                return Err(IndexCacheError::UnsafeCacheRoot {
                    path: root.to_path_buf(),
                    reason: "cache root is not a directory".to_owned(),
                });
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if !create {
                return Err(IndexCacheError::InvalidCache {
                    path: root.to_path_buf(),
                    reason: "cache directory does not exist".to_owned(),
                });
            }
            fs::create_dir_all(root).map_err(|source| IndexCacheError::Io {
                path: root.to_path_buf(),
                source,
            })?;
            let metadata = fs::symlink_metadata(root).map_err(|source| IndexCacheError::Io {
                path: root.to_path_buf(),
                source,
            })?;
            if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
                return Err(IndexCacheError::UnsafeCacheRoot {
                    path: root.to_path_buf(),
                    reason: "cache root is a symlink or not a directory".to_owned(),
                });
            }
            Ok(())
        }
        Err(source) => Err(IndexCacheError::Io {
            path: root.to_path_buf(),
            source,
        }),
    }
}

fn regular_file_metadata(path: &Path) -> Result<fs::Metadata, io::Error> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file (symlinks and special files are rejected)",
        ));
    }
    Ok(metadata)
}

fn part_path_for(workbook_path: &Path) -> PathBuf {
    let filename = workbook_path
        .file_name()
        .map(|name| {
            let mut value = name.to_os_string();
            value.push(".part");
            value
        })
        .unwrap_or_else(|| ".part".into());
    workbook_path.with_file_name(filename)
}

fn prepare_staging_path(part_path: &Path) -> Result<(), IndexCacheError> {
    match fs::symlink_metadata(part_path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
                return Err(IndexCacheError::UnsafeCacheRoot {
                    path: part_path.to_path_buf(),
                    reason: "staging path is a symlink or not a regular file".to_owned(),
                });
            }
            fs::remove_file(part_path).map_err(|source| IndexCacheError::Io {
                path: part_path.to_path_buf(),
                source,
            })
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(IndexCacheError::Io {
            path: part_path.to_path_buf(),
            source,
        }),
    }
}

struct PartGuard {
    path: PathBuf,
    keep: bool,
}

impl PartGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, keep: false }
    }
}

impl Drop for PartGuard {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn is_safe_entry_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.chars().any(char::is_control)
}

fn sanitize_original_filename(filename: Option<&str>) -> Result<Option<String>, IndexCacheError> {
    let Some(raw) = filename else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed == "."
        || trimmed == ".."
        || trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed
            .chars()
            .any(|character| character == '\0' || character.is_control())
    {
        return Err(IndexCacheError::InvalidFilename(raw.to_owned()));
    }
    let mut end = trimmed.len().min(MAX_ORIGINAL_FILENAME_BYTES);
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    let sanitized = trimmed[..end].trim_end().to_owned();
    if sanitized.is_empty() {
        Ok(None)
    } else {
        Ok(Some(sanitized))
    }
}

fn validate_original_filename(filename: &str) -> Result<(), IndexCacheError> {
    let invalid = filename.is_empty()
        || filename.len() > MAX_ORIGINAL_FILENAME_BYTES
        || filename == "."
        || filename == ".."
        || filename.contains("..")
        || filename.contains('/')
        || filename.contains('\\')
        || filename
            .chars()
            .any(|character| character == '\0' || character.is_control());
    if invalid {
        return Err(IndexCacheError::InvalidFilename(filename.to_owned()));
    }
    Ok(())
}

fn read_selected_file(
    source_path: &Path,
    allowed_root: &Path,
    max_bytes: u64,
) -> Result<Vec<u8>, IndexCacheError> {
    if source_path.as_os_str().is_empty() {
        return Err(IndexCacheError::InvalidSelection(
            "source path must not be empty".to_owned(),
        ));
    }
    if allowed_root.as_os_str().is_empty() {
        return Err(IndexCacheError::InvalidSelection(
            "allowed root must not be empty".to_owned(),
        ));
    }
    if source_path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(IndexCacheError::InvalidSelection(
            "source path contains a parent-directory component".to_owned(),
        ));
    }
    if allowed_root
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(IndexCacheError::InvalidSelection(
            "allowed root contains a parent-directory component".to_owned(),
        ));
    }

    let canonical_root = fs::canonicalize(allowed_root).map_err(|source| {
        IndexCacheError::InvalidSelection(format!(
            "allowed root {} is not accessible: {source}",
            allowed_root.display()
        ))
    })?;
    let root_metadata = fs::metadata(&canonical_root).map_err(|source| {
        IndexCacheError::InvalidSelection(format!(
            "allowed root {} is not accessible: {source}",
            canonical_root.display()
        ))
    })?;
    if !root_metadata.is_dir() {
        return Err(IndexCacheError::InvalidSelection(format!(
            "allowed root {} is not a directory",
            canonical_root.display()
        )));
    }

    let candidate = if source_path.is_absolute() {
        source_path.to_path_buf()
    } else {
        contained_join(&canonical_root, source_path)?
    };

    let metadata = fs::symlink_metadata(&candidate).map_err(|source| {
        IndexCacheError::InvalidSelection(format!(
            "selected file {} is not accessible: {source}",
            candidate.display()
        ))
    })?;
    if metadata.file_type().is_symlink() {
        return Err(IndexCacheError::InvalidSelection(format!(
            "selected file {} must not be a symlink",
            candidate.display()
        )));
    }
    if !metadata.file_type().is_file() {
        return Err(IndexCacheError::InvalidSelection(format!(
            "selected file {} is not a regular file",
            candidate.display()
        )));
    }

    let canonical_source = fs::canonicalize(&candidate).map_err(|source| {
        IndexCacheError::InvalidSelection(format!(
            "selected file {} is not accessible: {source}",
            candidate.display()
        ))
    })?;
    ensure_under(&canonical_root, &canonical_source).map_err(|error| {
        IndexCacheError::InvalidSelection(format!(
            "selected file {} is outside allowed root: {error}",
            canonical_source.display()
        ))
    })?;

    let mut file = File::open(&canonical_source).map_err(|source| IndexCacheError::Io {
        path: canonical_source.clone(),
        source,
    })?;
    let metadata = file.metadata().map_err(|source| IndexCacheError::Io {
        path: canonical_source.clone(),
        source,
    })?;
    if !metadata.file_type().is_file() {
        return Err(IndexCacheError::InvalidSelection(format!(
            "selected file {} is not a regular file",
            canonical_source.display()
        )));
    }
    let size = metadata.len();
    if size > max_bytes {
        return Err(IndexCacheError::TooLarge {
            what: format!("selected workbook {}", canonical_source.display()),
            limit: max_bytes,
        });
    }
    let read_limit = max_bytes.saturating_add(1);
    let mut bytes = Vec::new();
    file.by_ref()
        .take(read_limit)
        .read_to_end(&mut bytes)
        .map_err(|source| IndexCacheError::Io {
            path: canonical_source.clone(),
            source,
        })?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > max_bytes {
        return Err(IndexCacheError::TooLarge {
            what: format!("selected workbook {}", canonical_source.display()),
            limit: max_bytes,
        });
    }
    Ok(bytes)
}

fn is_valid_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn sha256_hex_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    to_hex(&hasher.finalize())
}

fn sha256_hex_file(path: &Path) -> Result<String, io::Error> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(to_hex(&hasher.finalize()))
}

fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(output, "{byte:02x}");
    }
    output
}
