//! SA3 filtered document download planning and execution (S5-08).
//!
//! The legacy SA3 Document Manager took a filtered DataFrame, required a
//! `TDoc` column, listed the meeting `Docs` directory over FTP and then tried
//! the fixed filename candidates `{TDoc}.doc`, `{TDoc}.docx`, `{TDoc}.pdf` and
//! `{TDoc}.zip` in that order. It downloaded the first candidate that both
//! existed in the listing and downloaded successfully, counted missing/failed
//! rows and raised an error when nothing at all could be downloaded.
//!
//! This module keeps that behavior in two layers:
//!
//! 1. **Pure planning** ([`plan_downloads`], [`plan_downloads_from_names`],
//!    [`DownloadPlan::from_listing`]) validates and deduplicates selected TDocs
//!    in input order, matches exact basenames from a `Docs` listing with legacy
//!    extension precedence, and records missing documents. Invalid/unsafe
//!    TDocs are rejected with [`DownloadsError::InvalidTdoc`]; no plan can
//!    contain a traversal or absolute filename.
//! 2. **Execution** ([`execute_downloads`], [`download_documents`],
//!    [`DownloadPlan::execute`]) lists `settings.meeting_docs_path(meeting)`
//!    when needed and downloads through an injected
//!    [`glue_3gpp::transport::RemoteTransport`]. Each present document tries
//!    its listed candidates in precedence order; a failed candidate falls
//!    through to the next present candidate, matching legacy sequential
//!    `RETR` behavior. Per-document transport failures are recorded and do not
//!    abort later documents. Destination paths are confined below the
//!    destination directory, symlink destinations are rejected, and downloads
//!    use the transport's bounded, atomic download implementation (conditional
//!    skip/force, byte limits, retries and timeout configuration).
//!
//! When every selected document is missing/failed, execution still returns a
//! [`DownloadSummary`] with `all_failed == true` (legacy raised
//! `"No documents could be downloaded from FTP server"`); callers that need
//! legacy exception behavior can convert `all_failed` into an error. Invalid
//! input and unsafe paths are returned as typed errors instead of a summary.

use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use glue_3gpp::transport::{
    join_remote_path, DownloadOptions, DownloadStatus, RemoteEntry, RemoteTransport, TransportError,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::config::{normalize_meeting_identifier, Sa3Settings};
use crate::index::MeetingIndex;
use crate::model::{Sa3Error, Sa3Tdoc};

/// Legacy filename extension precedence.
pub const DOCUMENT_EXTENSIONS: [&str; 4] = [".doc", ".docx", ".pdf", ".zip"];
/// Alternate name for the legacy extension precedence table.
pub const LEGACY_EXTENSIONS: [&str; 4] = DOCUMENT_EXTENSIONS;

/// Errors produced by download planning, validation or destination setup.
#[derive(Debug, Error)]
pub enum DownloadsError {
    /// The filtered selection contained no rows (legacy
    /// `"No documents to download - filtered result is empty"`).
    #[error("No documents to download - filtered result is empty")]
    NoDocuments,

    /// A selected TDoc is empty or not a safe filename stem.
    #[error("invalid TDoc {tdoc:?}: {reason}")]
    InvalidTdoc { tdoc: String, reason: String },

    /// A target filename or destination path is unsafe or escapes the
    /// destination directory (including symlink destinations).
    #[error("unsafe download path {path:?}: {reason}")]
    UnsafePath { path: String, reason: String },

    /// Remote listing or path validation failed.
    #[error("document download transport error: {0}")]
    Transport(#[from] TransportError),

    /// Meeting identifier/path derivation failed.
    #[error(transparent)]
    Sa3(#[from] Sa3Error),

    /// Creating or inspecting the local destination directory failed.
    #[error("download destination I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

impl DownloadsError {
    fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}

/// A listing entry that can supply a remote file basename.
///
/// Implemented for [`RemoteEntry`] (directory entries and directory names are
/// ignored) and for string/name entries. Names may be bare basenames or paths
/// containing directories; only the final component is matched.
pub trait DownloadListingEntry {
    /// Return the file basename, or `None` for directory entries.
    fn download_basename(&self) -> Option<&str>;
}

impl DownloadListingEntry for RemoteEntry {
    fn download_basename(&self) -> Option<&str> {
        if self.is_dir {
            None
        } else {
            basename_from_listing_name(&self.name)
        }
    }
}

impl DownloadListingEntry for str {
    fn download_basename(&self) -> Option<&str> {
        basename_from_listing_name(self)
    }
}

impl DownloadListingEntry for String {
    fn download_basename(&self) -> Option<&str> {
        basename_from_listing_name(self)
    }
}

impl<T: DownloadListingEntry + ?Sized> DownloadListingEntry for &T {
    fn download_basename(&self) -> Option<&str> {
        (**self).download_basename()
    }
}

fn basename_from_listing_name(name: &str) -> Option<&str> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.ends_with('/') || trimmed.ends_with('\\') {
        return None;
    }
    let basename = trimmed.rsplit(['/', '\\']).next()?;
    if basename.is_empty() || basename == "." || basename == ".." {
        None
    } else {
        Some(basename)
    }
}

/// One planned document download.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadItem {
    /// Canonical TDoc stem after trimming/validation and deduplication.
    pub tdoc: String,
    /// First present extension in legacy precedence order (`".pdf"`, ...).
    pub selected_extension: Option<String>,
    /// First present remote filename (`"{tdoc}{extension}"`).
    pub remote_filename: Option<String>,
    /// Planned local filename (same as `remote_filename` when present).
    pub destination_filename: Option<String>,
    /// True when at least one candidate exists in the remote listing.
    pub present: bool,
    /// All four legacy candidate filenames in precedence order.
    pub candidates: Vec<String>,
    /// Present candidate filenames in precedence order (fallback order).
    #[serde(default)]
    pub available_candidates: Vec<String>,
}

impl DownloadItem {
    /// True when no candidate exists in the listing.
    pub fn is_missing(&self) -> bool {
        !self.present
    }
}

/// Aggregate counts in a [`DownloadPlan`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadPlanCounts {
    /// Number of unique planned TDocs.
    pub total: usize,
    /// Number of TDocs with at least one remote candidate.
    pub present: usize,
    /// Number of TDocs missing all candidates.
    pub missing: usize,
    /// Number of duplicate TDoc rows collapsed out of the input.
    pub duplicates: usize,
}

/// Pure download plan in input order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadPlan {
    /// Unique planned items in first-seen input order.
    pub items: Vec<DownloadItem>,
    /// Duplicate TDoc values encountered after their first occurrence.
    #[serde(default)]
    pub duplicates: Vec<String>,
    /// Aggregate counts.
    pub counts: DownloadPlanCounts,
}

impl DownloadPlan {
    /// Plan downloads by listing the meeting `Docs` directory through an
    /// injected transport using `settings.meeting_docs_path(meeting)`.
    ///
    /// Selection validation happens before any network listing, so empty or
    /// invalid input never contacts the transport.
    pub fn from_listing<T: RemoteTransport + ?Sized>(
        transport: &T,
        settings: &Sa3Settings,
        meeting: &str,
        docs: &[Sa3Tdoc],
    ) -> Result<Self, DownloadsError> {
        let selection = extract_tdoc_selection(docs)?;
        let meeting = normalize_meeting_identifier(meeting)?;
        let docs_path = settings.meeting_docs_path(&meeting)?;
        let entries = transport.list_dir(&docs_path)?;
        Ok(build_plan(selection, &entries))
    }

    /// Plan downloads from a [`MeetingIndex`] by listing the meeting `Docs`
    /// directory through an injected transport.
    pub fn from_index_listing<T: RemoteTransport + ?Sized>(
        transport: &T,
        settings: &Sa3Settings,
        meeting: &str,
        index: &MeetingIndex,
    ) -> Result<Self, DownloadsError> {
        Self::from_listing(transport, settings, meeting, &index.rows)
    }

    /// Number of planned documents with at least one remote candidate.
    pub fn present_count(&self) -> usize {
        self.items.iter().filter(|item| item.present).count()
    }

    /// Number of planned documents missing from the remote listing.
    pub fn missing_count(&self) -> usize {
        self.items.iter().filter(|item| !item.present).count()
    }

    /// True when every planned document is missing from the listing.
    pub fn all_missing(&self) -> bool {
        !self.items.is_empty() && self.items.iter().all(|item| !item.present)
    }

    /// Execute this plan (see [`execute_downloads`]).
    pub fn execute<T: RemoteTransport + ?Sized>(
        &self,
        transport: &T,
        settings: &Sa3Settings,
        meeting: &str,
        request: &DownloadRequest,
    ) -> Result<DownloadSummary, DownloadsError> {
        execute_downloads(transport, settings, meeting, self, request)
    }
}

/// Validate one TDoc value as a safe filename stem and return its canonical
/// trimmed form.
///
/// Rejects empty values, control/NUL bytes, path separators (`/` or `\`),
/// absolute paths, `.`/`..` (including embedded `..`), and remote-path
/// delimiters `?`/`#`.
pub fn validate_tdoc_stem(tdoc: &str) -> Result<String, DownloadsError> {
    let trimmed = tdoc.trim();
    let invalid = |reason: &str| DownloadsError::InvalidTdoc {
        tdoc: tdoc.to_owned(),
        reason: reason.to_owned(),
    };
    if tdoc.chars().any(|ch| ch == '\0' || ch.is_control()) {
        return Err(invalid("contains control or NUL characters"));
    }
    if trimmed.is_empty() {
        return Err(invalid("TDoc is empty"));
    }
    if trimmed.contains('/') || trimmed.contains('\\') {
        return Err(invalid("contains a path separator"));
    }
    if Path::new(trimmed).is_absolute() {
        return Err(invalid("must be a relative filename stem"));
    }
    if trimmed == "." || trimmed == ".." || trimmed.contains("..") {
        return Err(invalid("contains a traversal segment"));
    }
    if trimmed.contains('?') || trimmed.contains('#') {
        return Err(invalid("contains remote path delimiters"));
    }
    Ok(trimmed.to_owned())
}

/// Candidate filenames for one validated TDoc in legacy precedence order.
pub fn candidate_filenames(tdoc: &str) -> Vec<String> {
    let tdoc = tdoc.trim();
    DOCUMENT_EXTENSIONS
        .iter()
        .map(|extension| format!("{tdoc}{extension}"))
        .collect()
}

/// Validate and deduplicate selected rows, preserving first-seen order.
///
/// Returns `(unique_tdocs, duplicate_tdocs)`. An empty row slice returns
/// [`DownloadsError::NoDocuments`]; any invalid TDoc returns
/// [`DownloadsError::InvalidTdoc`].
pub fn extract_tdoc_selection(
    docs: &[Sa3Tdoc],
) -> Result<(Vec<String>, Vec<String>), DownloadsError> {
    if docs.is_empty() {
        return Err(DownloadsError::NoDocuments);
    }
    let mut seen = HashSet::new();
    let mut unique = Vec::with_capacity(docs.len());
    let mut duplicates = Vec::new();
    for row in docs {
        let tdoc = validate_tdoc_stem(&row.tdoc)?;
        if seen.insert(tdoc.clone()) {
            unique.push(tdoc);
        } else {
            duplicates.push(tdoc);
        }
    }
    Ok((unique, duplicates))
}

/// Pure plan from selected rows and a remote `Docs` listing.
///
/// `entries` may be [`RemoteEntry`] values or string/name values (bare
/// basenames or paths). Directory entries are ignored and candidate matching
/// is exact and case-sensitive, matching legacy membership checks against
/// `ftp.nlst()`.
pub fn plan_downloads<E: DownloadListingEntry>(
    docs: &[Sa3Tdoc],
    entries: &[E],
) -> Result<DownloadPlan, DownloadsError> {
    let selection = extract_tdoc_selection(docs)?;
    Ok(build_plan(selection, entries))
}

/// Pure plan from selected rows and string listing names.
pub fn plan_downloads_from_names<S: AsRef<str>>(
    docs: &[Sa3Tdoc],
    names: &[S],
) -> Result<DownloadPlan, DownloadsError> {
    let selection = extract_tdoc_selection(docs)?;
    let available = collect_basenames(names.iter().map(AsRef::as_ref));
    Ok(build_plan_with_basenames(selection, &available))
}

/// Pure plan from a [`MeetingIndex`] and a remote `Docs` listing.
pub fn plan_downloads_from_index<E: DownloadListingEntry>(
    index: &MeetingIndex,
    entries: &[E],
) -> Result<DownloadPlan, DownloadsError> {
    plan_downloads(&index.rows, entries)
}

fn build_plan<E: DownloadListingEntry>(
    selection: (Vec<String>, Vec<String>),
    entries: &[E],
) -> DownloadPlan {
    let available = collect_basenames(entries.iter().filter_map(|entry| entry.download_basename()));
    build_plan_with_basenames(selection, &available)
}

fn collect_basenames<'a>(names: impl Iterator<Item = &'a str>) -> HashSet<String> {
    names
        .filter_map(basename_from_listing_name)
        .map(str::to_owned)
        .collect()
}

fn build_plan_with_basenames(
    (unique, duplicates): (Vec<String>, Vec<String>),
    available: &HashSet<String>,
) -> DownloadPlan {
    let mut items = Vec::with_capacity(unique.len());
    let mut present_count = 0usize;
    for tdoc in unique {
        let candidates = candidate_filenames(&tdoc);
        let available_candidates: Vec<String> = candidates
            .iter()
            .filter(|candidate| available.contains(candidate.as_str()))
            .cloned()
            .collect();
        let selected = available_candidates.first().cloned();
        let selected_extension = selected.as_ref().and_then(|filename| {
            DOCUMENT_EXTENSIONS
                .iter()
                .find(|extension| filename.ends_with(**extension))
                .map(|extension| (*extension).to_owned())
        });
        let present = selected.is_some();
        if present {
            present_count += 1;
        }
        items.push(DownloadItem {
            tdoc,
            selected_extension,
            remote_filename: selected.clone(),
            destination_filename: selected,
            present,
            candidates,
            available_candidates,
        });
    }
    let total = items.len();
    let missing = total.saturating_sub(present_count);
    let counts = DownloadPlanCounts {
        total,
        present: present_count,
        missing,
        duplicates: duplicates.len(),
    };
    DownloadPlan {
        items,
        duplicates,
        counts,
    }
}

/// Request options for download execution.
///
/// Defaults mirror the transport's conditional behavior: `force == false`,
/// `skip_unchanged == true`, no extra byte limit (the transport config limit
/// applies) and no inter-document delay. Use
/// [`DownloadRequest::from_settings`] to default the destination directory to
/// `settings.paths.downloads_dir`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadRequest {
    /// Local directory receiving downloaded files.
    pub destination_dir: PathBuf,
    /// Always download and replace existing files (still verifies hashes).
    pub force: bool,
    /// Compare existing destination size/mtime against remote metadata when
    /// the transport supports it.
    pub skip_unchanged: bool,
    /// Optional per-download byte limit forwarded to the transport (the
    /// effective limit is the smaller of this and the transport config limit).
    pub max_bytes: Option<u64>,
    /// Optional legacy-style delay between processed documents. `None` does
    /// not sleep; tests leave this unset.
    pub delay: Option<Duration>,
}

impl Default for DownloadRequest {
    fn default() -> Self {
        Self {
            destination_dir: PathBuf::from("downloads"),
            force: false,
            skip_unchanged: true,
            max_bytes: None,
            delay: None,
        }
    }
}

impl DownloadRequest {
    /// Build a request targeting `destination_dir` with conditional defaults.
    pub fn new(destination_dir: impl Into<PathBuf>) -> Self {
        Self {
            destination_dir: destination_dir.into(),
            ..Self::default()
        }
    }

    /// Build a request using the resolved SA3 downloads directory.
    pub fn from_settings(settings: &Sa3Settings) -> Self {
        Self::new(settings.paths.downloads_dir.clone())
    }

    /// Set the destination directory.
    pub fn with_destination_dir(mut self, destination_dir: impl Into<PathBuf>) -> Self {
        self.destination_dir = destination_dir.into();
        self
    }

    /// Set force re-download behavior.
    pub fn with_force(mut self, force: bool) -> Self {
        self.force = force;
        self
    }

    /// Set conditional unchanged-skip behavior.
    pub fn with_skip_unchanged(mut self, skip_unchanged: bool) -> Self {
        self.skip_unchanged = skip_unchanged;
        self
    }

    /// Set a per-download byte limit.
    pub fn with_max_bytes(mut self, max_bytes: Option<u64>) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    /// Set an optional delay between processed documents.
    pub fn with_delay(mut self, delay: Option<Duration>) -> Self {
        self.delay = delay;
        self
    }

    fn transport_options(&self) -> DownloadOptions {
        DownloadOptions {
            force: self.force,
            skip_unchanged: self.skip_unchanged,
            expected_sha256: None,
            max_bytes: self.max_bytes,
        }
    }
}

/// Outcome status of one planned document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DownloadItemStatus {
    /// Content was downloaded and atomically placed at the destination.
    Downloaded,
    /// An existing destination was considered current and skipped by the
    /// transport.
    Skipped,
    /// No legacy candidate filename existed in the remote listing.
    Missing,
    /// At least one candidate existed, but every download attempt failed.
    Failed,
}

/// Per-document execution result in plan/input order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadItemResult {
    /// Canonical TDoc stem.
    pub tdoc: String,
    /// Extension of the successful (or last attempted) candidate.
    pub extension: Option<String>,
    /// Remote filename of the successful (or last attempted) candidate.
    pub remote_filename: Option<String>,
    /// Local destination path when downloaded/skipped; `None` for missing or
    /// failed items.
    pub local_path: Option<PathBuf>,
    /// Final/known content size in bytes (`None` when missing/failed).
    pub bytes: Option<u64>,
    /// Lowercase SHA-256 digest of the local file (`None` when missing/failed).
    pub sha256: Option<String>,
    /// Outcome status.
    pub status: DownloadItemStatus,
    /// Error detail for failed items (concatenated attempt errors).
    pub error: Option<String>,
}

/// Deterministic execution summary serializable to JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadSummary {
    /// Directory that received the files.
    pub destination_dir: PathBuf,
    /// Number of planned unique documents.
    pub total: usize,
    /// Number of newly downloaded files.
    pub downloaded: usize,
    /// Number of existing files skipped by the transport.
    pub skipped: usize,
    /// Number of missing remote documents.
    pub missing: usize,
    /// Number of documents whose present candidates all failed.
    pub failed: usize,
    /// True when documents were planned but none were downloaded or skipped
    /// (legacy raised `"No documents could be downloaded from FTP server"`).
    pub all_failed: bool,
    /// Per-document outcomes in plan/input order.
    pub items: Vec<DownloadItemResult>,
}

impl DownloadSummary {
    /// Number of documents that are locally available after execution
    /// (downloaded plus skipped).
    pub fn available(&self) -> usize {
        self.downloaded + self.skipped
    }
}

/// Execute a download plan through an injected transport.
///
/// Requirements:
/// - `meeting` is normalized and the remote directory is
///   `settings.meeting_docs_path(meeting)`; each remote file is joined as a
///   single safe path component.
/// - The destination directory is created when missing and canonicalized for
///   containment checks. Existing destination symlinks and any escaping path
///   are rejected with [`DownloadsError::UnsafePath`] before the transport is
///   called.
/// - Present items try their `available_candidates` in legacy precedence
///   order, falling through to the next present candidate if a download
///   fails. Transport errors are recorded per document and later documents
///   continue.
/// - Files are stored as `destination_dir/{filename}` using the transport's
///   atomic download path; no temporary files are created by this module.
pub fn execute_downloads<T: RemoteTransport + ?Sized>(
    transport: &T,
    settings: &Sa3Settings,
    meeting: &str,
    plan: &DownloadPlan,
    request: &DownloadRequest,
) -> Result<DownloadSummary, DownloadsError> {
    let meeting = normalize_meeting_identifier(meeting)?;
    let docs_dir = settings.meeting_docs_path(&meeting)?;
    if request.destination_dir.as_os_str().is_empty() {
        return Err(DownloadsError::UnsafePath {
            path: String::new(),
            reason: "destination directory must not be empty".to_owned(),
        });
    }
    fs::create_dir_all(&request.destination_dir)
        .map_err(|source| DownloadsError::io(&request.destination_dir, source))?;
    let canonical_root = fs::canonicalize(&request.destination_dir)
        .map_err(|source| DownloadsError::io(&request.destination_dir, source))?;
    if !canonical_root.is_dir() {
        return Err(DownloadsError::io(
            &request.destination_dir,
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "destination path is not a directory",
            ),
        ));
    }

    let transport_options = request.transport_options();
    let mut results = Vec::with_capacity(plan.items.len());
    let item_count = plan.items.len();
    for (index, item) in plan.items.iter().enumerate() {
        let result = if item.available_candidates.is_empty() {
            missing_result(item)
        } else {
            execute_item(
                transport,
                &docs_dir,
                &request.destination_dir,
                &canonical_root,
                item,
                &transport_options,
            )?
        };
        results.push(result);
        if let Some(delay) = request.delay {
            if !delay.is_zero() && index + 1 < item_count {
                std::thread::sleep(delay);
            }
        }
    }

    let downloaded = results
        .iter()
        .filter(|item| item.status == DownloadItemStatus::Downloaded)
        .count();
    let skipped = results
        .iter()
        .filter(|item| item.status == DownloadItemStatus::Skipped)
        .count();
    let missing = results
        .iter()
        .filter(|item| item.status == DownloadItemStatus::Missing)
        .count();
    let failed = results
        .iter()
        .filter(|item| item.status == DownloadItemStatus::Failed)
        .count();
    let total = results.len();
    let all_failed = total > 0 && downloaded == 0 && skipped == 0;
    Ok(DownloadSummary {
        destination_dir: request.destination_dir.clone(),
        total,
        downloaded,
        skipped,
        missing,
        failed,
        all_failed,
        items: results,
    })
}

/// Plan by listing and immediately execute against an injected transport.
pub fn download_documents<T: RemoteTransport + ?Sized>(
    transport: &T,
    settings: &Sa3Settings,
    meeting: &str,
    docs: &[Sa3Tdoc],
    request: &DownloadRequest,
) -> Result<DownloadSummary, DownloadsError> {
    let plan = DownloadPlan::from_listing(transport, settings, meeting, docs)?;
    execute_downloads(transport, settings, meeting, &plan, request)
}

fn missing_result(item: &DownloadItem) -> DownloadItemResult {
    DownloadItemResult {
        tdoc: item.tdoc.clone(),
        extension: None,
        remote_filename: None,
        local_path: None,
        bytes: None,
        sha256: None,
        status: DownloadItemStatus::Missing,
        error: None,
    }
}

fn execute_item<T: RemoteTransport + ?Sized>(
    transport: &T,
    docs_dir: &str,
    destination_dir: &Path,
    canonical_root: &Path,
    item: &DownloadItem,
    options: &DownloadOptions,
) -> Result<DownloadItemResult, DownloadsError> {
    let mut errors = Vec::new();
    let mut last_extension = None;
    let mut last_filename = None;
    for filename in &item.available_candidates {
        validate_download_filename(filename)?;
        let destination = safe_destination(destination_dir, canonical_root, filename)?;
        let remote_path = join_remote_path(docs_dir, filename)?;
        let extension = extension_for_filename(filename);
        last_extension = extension.clone();
        last_filename = Some(filename.clone());

        match transport.download(&remote_path, &destination, options) {
            Ok(outcome) => {
                verify_destination(&destination, canonical_root, filename)?;
                let status = match outcome.status {
                    DownloadStatus::Downloaded => DownloadItemStatus::Downloaded,
                    DownloadStatus::Skipped { .. } => DownloadItemStatus::Skipped,
                };
                return Ok(DownloadItemResult {
                    tdoc: item.tdoc.clone(),
                    extension,
                    remote_filename: Some(filename.clone()),
                    local_path: Some(destination),
                    bytes: Some(outcome.size),
                    sha256: Some(outcome.sha256),
                    status,
                    error: None,
                });
            }
            Err(error) => {
                errors.push(format!("{filename}: {error}"));
            }
        }
    }

    Ok(DownloadItemResult {
        tdoc: item.tdoc.clone(),
        extension: last_extension,
        remote_filename: last_filename,
        local_path: None,
        bytes: None,
        sha256: None,
        status: DownloadItemStatus::Failed,
        error: Some(errors.join("; ")),
    })
}

fn extension_for_filename(filename: &str) -> Option<String> {
    DOCUMENT_EXTENSIONS
        .iter()
        .find(|extension| filename.ends_with(**extension))
        .map(|extension| (*extension).to_owned())
}

fn validate_download_filename(filename: &str) -> Result<(), DownloadsError> {
    let unsafe_path = |reason: &str| DownloadsError::UnsafePath {
        path: filename.to_owned(),
        reason: reason.to_owned(),
    };
    if filename.is_empty() {
        return Err(unsafe_path("filename is empty"));
    }
    if filename.chars().any(|ch| ch == '\0' || ch.is_control()) {
        return Err(unsafe_path("filename contains control or NUL characters"));
    }
    if filename.contains('/') || filename.contains('\\') {
        return Err(unsafe_path("filename contains a path separator"));
    }
    if filename == "." || filename == ".." || filename.contains("..") {
        return Err(unsafe_path("filename contains a traversal segment"));
    }
    if Path::new(filename).is_absolute() {
        return Err(unsafe_path("filename must be relative"));
    }
    let mut components = Path::new(filename).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(unsafe_path("filename must be a single path component")),
    }
}

fn safe_destination(
    destination_dir: &Path,
    canonical_root: &Path,
    filename: &str,
) -> Result<PathBuf, DownloadsError> {
    let destination = glue_core::paths::contained_join(destination_dir, Path::new(filename))
        .map_err(|error| DownloadsError::UnsafePath {
            path: filename.to_owned(),
            reason: error.to_string(),
        })?;
    let candidate =
        glue_core::paths::contained_join(canonical_root, Path::new(filename)).map_err(|error| {
            DownloadsError::UnsafePath {
                path: filename.to_owned(),
                reason: error.to_string(),
            }
        })?;
    if candidate.strip_prefix(canonical_root).is_err() {
        return Err(DownloadsError::UnsafePath {
            path: filename.to_owned(),
            reason: "destination escapes the download directory".to_owned(),
        });
    }
    match fs::symlink_metadata(&destination) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(DownloadsError::UnsafePath {
            path: destination.display().to_string(),
            reason: "destination is a symbolic link".to_owned(),
        }),
        Ok(_) => Ok(destination),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(destination),
        Err(source) => Err(DownloadsError::io(&destination, source)),
    }
}

fn verify_destination(
    destination: &Path,
    canonical_root: &Path,
    filename: &str,
) -> Result<(), DownloadsError> {
    let metadata =
        fs::symlink_metadata(destination).map_err(|source| DownloadsError::UnsafePath {
            path: destination.display().to_string(),
            reason: format!("downloaded destination is missing or unreadable: {source}"),
        })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(DownloadsError::UnsafePath {
            path: destination.display().to_string(),
            reason: "downloaded destination is not a regular file".to_owned(),
        });
    }
    let canonical_destination =
        fs::canonicalize(destination).map_err(|source| DownloadsError::io(destination, source))?;
    glue_core::paths::ensure_under(canonical_root, &canonical_destination).map_err(|_| {
        DownloadsError::UnsafePath {
            path: filename.to_owned(),
            reason: "downloaded destination escapes the download directory".to_owned(),
        }
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tdoc_validation_rejects_unsafe_values() {
        assert_eq!(validate_tdoc_stem(" S3-250001 ").unwrap(), "S3-250001");
        for bad in [
            "",
            "   ",
            ".",
            "..",
            "../escape",
            "a/b",
            "a\\b",
            "/absolute",
            "S3\0bad",
            "S3\nbad",
            "S3-1..2",
            "S3-1?x",
            "S3-1#x",
        ] {
            assert!(
                matches!(
                    validate_tdoc_stem(bad),
                    Err(DownloadsError::InvalidTdoc { .. })
                ),
                "expected {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn basenames_handle_paths_and_directories() {
        assert_eq!(basename_from_listing_name("a/b/S3-1.pdf"), Some("S3-1.pdf"));
        assert_eq!(
            basename_from_listing_name("/tsg_sa/WG3_Security/TSGS3_1/Docs/S3-1.pdf"),
            Some("S3-1.pdf")
        );
        assert_eq!(basename_from_listing_name("S3-1.pdf"), Some("S3-1.pdf"));
        assert_eq!(basename_from_listing_name("Docs/"), None);
        assert_eq!(basename_from_listing_name(""), None);
        assert_eq!(basename_from_listing_name("."), None);
    }
}
