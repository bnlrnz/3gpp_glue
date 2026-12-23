//! SCAS typed operations, AIS report update wrapper, archive download helper
//! and role runtime assembly (S3-10).
//!
//! This module composes the lower-level SCAS pieces into typed operations
//! shared by the CLI and the role HTTP layer:
//!
//! - [`run_report`] writes the NESAS Markdown/JSON report (legacy
//!   `nesas_report.py` CLI semantics, including the trailing newline on the
//!   JSON sidecar);
//! - [`ais_report_update`] implements the legacy `ais_report_update.py`
//!   wrapper: PDF download/snapshot rules, AIS ingest and `latest.md` /
//!   `latest.json` (pretty JSON, **no** trailing newline);
//! - [`run_zip_ingest`] / [`run_zip_ingest_dir`] wrap the ZIP ingestion
//!   pipeline and collect logs/warnings;
//! - [`run_etsi_ingest`] wraps ETSI NFV-SEC ingestion with injectable fetches;
//! - [`run_scas_update`] implements the Hub/updater pipeline: optional archive
//!   download, staging DB rebuild via [`rebuild_scas_database`], ZIP ingest,
//!   optional ETSI ingest and validation/backup;
//! - [`download_scas_archives`] parses a `scas_list.txt` document list and
//!   downloads the latest archive per document through an injectable
//!   [`ScasArchiveSource`] (production: `glue_3gpp::transport::NativeTransport`
//!   against anonymous FTP `ftp.3gpp.org:21`);
//! - [`ScasRuntime`] assembles the SCAS control store and bounded
//!   [`TaskRunner`](glue_core::task::TaskRunner) with per-database resource
//!   locking, operation/event persistence and update-log appends.
//!
//! All network access in tests is injectable. Production default fetchers use
//! bounded timeouts/sizes and never log credentials. The `file://` URL scheme
//! is accepted by [`UreqPdfFetcher`] for local/operator use and tests; it is
//! restricted to absolute regular files and the same size bound as HTTP.
//!
//! ## `.doc` conversion
//!
//! [`run_zip_ingest`], [`run_zip_ingest_dir`] and [`run_scas_update`] support
//! an injected [`DocxConverter`]. When none is injected and
//! `discover_soffice` is true (the production default), `soffice` is
//! discovered lazily only when a `.doc` member actually needs conversion; no
//! converter is spawned for `.docx`-only archives.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use glue_3gpp::downloader::list::{parse_document_list, DocumentRequest};
use glue_3gpp::downloader::pdf_source::archive_document_dir;
use glue_3gpp::downloader::ZipLimits;
use glue_3gpp::{
    DownloadOptions, DownloadStatus, NativeTransport, RemoteTransport, TransportConfig,
    TransportEndpoint,
};
use glue_core::config::{Config, Role};
use glue_core::fs::atomic_write_create_parents;
use glue_core::task::{SubmitOutcome, TaskRunner};
use glue_core::{Event, NewEvent, Operation, Severity};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use url::Url;

use crate::control::{
    append_update_log, open_task_runner, LogEntry, LogLevel, ScasControlStore, SCAS_SOURCE,
};
use crate::doc_convert::{DocConvertError, DocxConverter, SofficeDocxConverter};
use crate::etsi::{self, EtsiBatchOutcome, EtsiEditionStatus, EtsiError, NFV_SEC_SPECS};
use crate::ingest::ensure_core_schema;
use crate::nesas::{
    self, LatestVersionLookup, NewSource, OneShotDiff, OneShotDiffFn, ReportOptions,
};
use crate::nesas_lookup;
use crate::rebuild::{rebuild_scas_database, DatabaseValidation, RebuildError};
use crate::status::ScasPaths;
use crate::zip_ingest::{self, ZipIngestError, ZipIngestOptions};

/// Legacy BSI AIS N2 PDF URL.
pub const AIS_URL: &str = "https://www.bsi.bund.de/SharedDocs/Downloads/DE/BSI/Zertifizierung/NESAS-CCS-GI/Anwendungshinweise_Interpretationen/2-AIS_N2.pdf?__blob=publicationFile";
/// Legacy BSI Verzeichnisse PDF URL.
pub const VERZ_URL: &str =
    "https://www.bsi.bund.de/SharedDocs/Downloads/DE/BSI/Zertifizierung/Verzeichnisse_Nachschlagewerk.pdf?__blob=publicationFile";
/// User-Agent used for AIS/Verzeichnisse downloads (legacy parity).
pub const AIS_USER_AGENT: &str = "Mozilla/5.0 (ais_report_update)";
/// Timeout for AIS/Verzeichnisse PDF downloads (legacy 120 s).
pub const PDF_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);
/// Minimum accepted PDF size in bytes (legacy sanity check).
pub const MIN_PDF_BYTES: usize = 10_000;
/// Maximum accepted PDF download size (bounded download safety).
pub const MAX_PDF_DOWNLOAD_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum bytes read from a document list file.
pub const MAX_DOCUMENT_LIST_BYTES: usize = 1024 * 1024;
/// Canonical AIS input filename under `ais_dir`.
pub const AIS_PDF_FILENAME: &str = "AIS_N2.pdf";
/// Canonical Verzeichnisse input filename under `ais_dir`.
pub const VERZEICHNISSE_FILENAME: &str = "Verzeichnisse.pdf";
/// Report Markdown filename written into `--out-dir`.
pub const LATEST_MARKDOWN_FILENAME: &str = "latest.md";
/// Report JSON filename written into `--out-dir`.
pub const LATEST_JSON_FILENAME: &str = "latest.json";
/// 3GPP archive FTP host used by SCAS updates.
pub const SCAS_ARCHIVE_HOST: &str = "ftp.3gpp.org";
/// 3GPP archive FTP port.
pub const SCAS_ARCHIVE_PORT: u16 = 21;
/// Per-operation archive transport timeout.
pub const SCAS_ARCHIVE_TIMEOUT: Duration = Duration::from_secs(30);
/// Shared resource lock for operations touching the canonical SCAS database.
pub const SCAS_DATABASE_RESOURCE: &str = "scas.database";
/// Dedicated resource name for read-only report operations.
///
/// The runtime currently serializes all database-touching operations
/// (including reports, because `--ais-pdf` may ingest and rebuilds replace the
/// canonical file) under [`SCAS_DATABASE_RESOURCE`]; this constant is exposed
/// for callers that want to distinguish report locks in future wiring.
pub const SCAS_REPORT_RESOURCE: &str = "scas.report";

/// Operation kind for ZIP ingestion.
pub const OP_INGEST: &str = "scas.ingest";
/// Operation kind for ETSI ingestion.
pub const OP_ETSI: &str = "scas.etsi";
/// Operation kind for report generation.
pub const OP_REPORT: &str = "scas.report";
/// Operation kind for the combined update pipeline.
pub const OP_UPDATE: &str = "scas.update";
/// Operation kind for the AIS report update wrapper.
pub const OP_AIS_REPORT_UPDATE: &str = "scas.ais_report_update";

/// Event kind emitted when a ZIP ingestion operation succeeds.
pub const EVENT_INGEST_SUCCEEDED: &str = "scas.ingest.succeeded";
/// Event kind emitted when a ZIP ingestion operation fails.
pub const EVENT_INGEST_FAILED: &str = "scas.ingest.failed";
/// Event kind emitted when an ETSI ingestion operation succeeds.
pub const EVENT_ETSI_SUCCEEDED: &str = "scas.etsi.succeeded";
/// Event kind emitted when an ETSI ingestion operation fails.
pub const EVENT_ETSI_FAILED: &str = "scas.etsi.failed";
/// Event kind emitted when a report operation succeeds.
pub const EVENT_REPORT_SUCCEEDED: &str = "scas.report.succeeded";
/// Event kind emitted when a report operation fails.
pub const EVENT_REPORT_FAILED: &str = "scas.report.failed";
/// Event kind emitted when an update operation succeeds.
pub const EVENT_UPDATE_SUCCEEDED: &str = "scas.update.succeeded";
/// Event kind emitted when an update operation fails.
pub const EVENT_UPDATE_FAILED: &str = "scas.update.failed";
/// Event kind emitted when an AIS report update operation succeeds.
pub const EVENT_AIS_REPORT_SUCCEEDED: &str = "scas.ais_report.succeeded";
/// Event kind emitted when an AIS report update operation fails.
pub const EVENT_AIS_REPORT_FAILED: &str = "scas.ais_report.failed";

/// Type alias for an owned, thread-safe latest-version lookup callback.
pub type LookupCallback = dyn Fn(&str) -> Result<Option<String>, String> + Send + Sync;
/// Type alias for an owned, thread-safe one-shot diff callback.
pub type OneShotCallback =
    dyn Fn(&Path, &Path, Option<&str>, Option<&str>) -> Result<OneShotDiff, String> + Send + Sync;

/// Typed errors from SCAS operations and runtime assembly.
#[derive(Debug, Error)]
pub enum ScasOpsError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("failed to create directory {path}: {source}")]
    CreateDir {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error(transparent)]
    Fs(#[from] glue_core::FsError),

    #[error("download from {url} does not look like a PDF ({len} bytes)")]
    InvalidPdf { url: String, len: usize },

    #[error("download from {url} failed: {message}")]
    PdfFetch { url: String, message: String },

    #[error("missing {path} (and --no-download given)")]
    MissingPdf { path: PathBuf },

    #[error("{label}: download failed and no existing file at {dest}: {message}")]
    EnsurePdfFailed {
        label: String,
        dest: PathBuf,
        message: String,
    },

    #[error(transparent)]
    Nesas(#[from] nesas::NesasError),

    #[error(transparent)]
    Zip(#[from] ZipIngestError),

    #[error(transparent)]
    Etsi(#[from] EtsiError),

    #[error(transparent)]
    Rebuild(#[from] RebuildError),

    #[error(transparent)]
    Control(#[from] crate::control::ControlError),

    #[error(transparent)]
    Events(#[from] glue_core::EventsError),

    #[error(transparent)]
    Json(#[from] serde_json::Error),

    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    #[error("SCAS runtime configuration error: {0}")]
    Config(String),

    #[error("SCAS archive source error: {0}")]
    ArchiveSource(String),

    #[error(transparent)]
    Task(#[from] glue_core::TaskError),
}

/// One structured update-log entry produced by an operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationLog {
    pub timestamp: DateTime<Utc>,
    pub level: LogLevel,
    pub message: String,
}

impl OperationLog {
    /// Creates an entry stamped with the current UTC time.
    pub fn new(level: LogLevel, message: impl Into<String>) -> Self {
        Self {
            timestamp: now_utc(),
            level,
            message: message.into(),
        }
    }

    /// Creates an entry with an explicit timestamp.
    pub fn at(timestamp: DateTime<Utc>, level: LogLevel, message: impl Into<String>) -> Self {
        Self {
            timestamp,
            level,
            message: message.into(),
        }
    }

    fn to_log_entry(&self) -> LogEntry {
        LogEntry::at(self.timestamp, self.level, self.message.clone())
    }
}

/// Appends operation log entries to the SCAS update log in legacy format.
pub fn append_operation_logs(
    path: &Path,
    logs: &[OperationLog],
) -> Result<(), crate::control::ControlError> {
    let entries: Vec<LogEntry> = logs.iter().map(OperationLog::to_log_entry).collect();
    append_update_log(path, &entries)
}

fn append_logs_if_configured(
    path: Option<&Path>,
    logs: &[OperationLog],
) -> Result<(), crate::control::ControlError> {
    match path {
        Some(path) => append_operation_logs(path, logs),
        None => Ok(()),
    }
}

fn io_error(path: &Path, source: io::Error) -> ScasOpsError {
    ScasOpsError::Io {
        path: path.to_path_buf(),
        source,
    }
}

fn create_dir_all(path: &Path) -> Result<(), ScasOpsError> {
    fs::create_dir_all(path).map_err(|source| ScasOpsError::CreateDir {
        path: path.to_path_buf(),
        source,
    })
}

fn sha256_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut output, "{byte:02x}");
    }
    output
}

/// Hash the contents of a regular file (streaming, bounded by the OS read).
pub fn sha256_file(path: impl AsRef<Path>) -> Result<String, ScasOpsError> {
    let path = path.as_ref();
    let mut file = File::open(path).map_err(|source| io_error(path, source))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|source| io_error(path, source))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let digest = hasher.finalize();
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut output, "{byte:02x}");
    }
    Ok(output)
}

// --------------------------------------------------------------------------
// PDF fetching / download / snapshot semantics
// --------------------------------------------------------------------------

/// Error from an injected PDF fetcher.
#[derive(Debug, Error)]
pub enum PdfFetchError {
    /// Transport, HTTP status or protocol failure.
    #[error("{0}")]
    Message(String),

    /// Local `file://` read failure.
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

impl PdfFetchError {
    /// Construct a message error.
    pub fn message(message: impl Into<String>) -> Self {
        Self::Message(message.into())
    }
}

/// Injectable PDF fetch seam used by AIS report update and download helpers.
pub trait PdfFetcher: Send + Sync {
    /// Fetch the bytes at `url`.
    fn fetch(&self, url: &str) -> Result<Vec<u8>, PdfFetchError>;
}

/// Production `ureq` PDF fetcher with the legacy User-Agent and 120 s timeout.
///
/// `file://` URLs are supported (absolute regular files only) using the same
/// size limit, facilitating local operator runs and offline tests.
#[derive(Debug, Clone)]
pub struct UreqPdfFetcher {
    timeout: Duration,
    max_bytes: u64,
}

impl Default for UreqPdfFetcher {
    fn default() -> Self {
        Self {
            timeout: PDF_DOWNLOAD_TIMEOUT,
            max_bytes: MAX_PDF_DOWNLOAD_BYTES,
        }
    }
}

impl UreqPdfFetcher {
    /// Construct a fetcher with an explicit timeout and byte limit.
    pub fn new(timeout: Duration, max_bytes: u64) -> Self {
        Self { timeout, max_bytes }
    }
}

impl PdfFetcher for UreqPdfFetcher {
    fn fetch(&self, url: &str) -> Result<Vec<u8>, PdfFetchError> {
        if url.starts_with("file:") {
            return fetch_file_url(url, self.max_bytes);
        }
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err(PdfFetchError::message(format!(
                "unsupported URL scheme for {url}"
            )));
        }
        let agent = ureq::AgentBuilder::new()
            .timeout(self.timeout)
            .timeout_connect(self.timeout)
            .timeout_read(self.timeout)
            .timeout_write(self.timeout)
            .redirects(10)
            .user_agent(AIS_USER_AGENT)
            .build();
        let response = agent
            .get(url)
            .timeout(self.timeout)
            .set("Accept-Encoding", "identity")
            .call()
            .map_err(|error| match error {
                ureq::Error::Status(code, response) => PdfFetchError::message(format!(
                    "HTTP {code} {} for {url}",
                    response.status_text()
                )),
                ureq::Error::Transport(error) => {
                    PdfFetchError::message(format!("request to {url} failed: {error}"))
                }
            })?;
        let status = response.status();
        if !(200..300).contains(&status) {
            return Err(PdfFetchError::message(format!("HTTP {status} for {url}")));
        }
        if let Some(length) = response
            .header("Content-Length")
            .and_then(|value| value.trim().parse::<u64>().ok())
        {
            if length > self.max_bytes {
                return Err(PdfFetchError::message(format!(
                    "download from {url} exceeds the limit of {} bytes",
                    self.max_bytes
                )));
            }
        }
        let mut body = Vec::new();
        response
            .into_reader()
            .take(self.max_bytes.saturating_add(1))
            .read_to_end(&mut body)
            .map_err(|error| {
                PdfFetchError::message(format!("reading download from {url}: {error}"))
            })?;
        if u64::try_from(body.len()).unwrap_or(u64::MAX) > self.max_bytes {
            return Err(PdfFetchError::message(format!(
                "download from {url} exceeds the limit of {} bytes",
                self.max_bytes
            )));
        }
        Ok(body)
    }
}

fn fetch_file_url(url: &str, max_bytes: u64) -> Result<Vec<u8>, PdfFetchError> {
    let parsed = Url::parse(url)
        .map_err(|error| PdfFetchError::message(format!("invalid file URL {url}: {error}")))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(PdfFetchError::message(format!(
            "file URL must not carry credentials: {url}"
        )));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(PdfFetchError::message(format!(
            "file URL must not carry a query or fragment: {url}"
        )));
    }
    let path = parsed.to_file_path().map_err(|_| {
        PdfFetchError::message(format!(
            "invalid file URL path (expected absolute path): {url}"
        ))
    })?;
    if !path.is_absolute() {
        return Err(PdfFetchError::message(format!(
            "file URL path must be absolute: {url}"
        )));
    }
    let metadata = fs::metadata(&path).map_err(|source| PdfFetchError::Io {
        path: path.clone(),
        source,
    })?;
    if !metadata.is_file() {
        return Err(PdfFetchError::message(format!(
            "file URL is not a regular file: {url}"
        )));
    }
    if metadata.len() > max_bytes {
        return Err(PdfFetchError::message(format!(
            "download from {url} exceeds the limit of {max_bytes} bytes"
        )));
    }
    let file = File::open(&path).map_err(|source| PdfFetchError::Io {
        path: path.clone(),
        source,
    })?;
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|source| PdfFetchError::Io {
            path: path.clone(),
            source,
        })?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > max_bytes {
        return Err(PdfFetchError::message(format!(
            "download from {url} exceeds the limit of {max_bytes} bytes"
        )));
    }
    Ok(bytes)
}

/// Legacy `_blob_variant`: append `__blob=publicationFile` with `&` or `?`.
pub fn blob_variant_url(url: &str) -> String {
    let separator = if url.contains('?') { '&' } else { '?' };
    format!("{url}{separator}__blob=publicationFile")
}

/// Outcome of [`download_pdf_with`] / [`download_pdf`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PdfDownloadOutcome {
    /// Whether the destination was created/changed.
    pub changed: bool,
    /// SHA-256 hex digest of the downloaded/destination PDF.
    pub sha256: String,
    /// Final URL fetched (differs from `url` after blob fallback).
    pub used_url: String,
    /// Info lines (for example the legacy blob-retry notice).
    pub logs: Vec<String>,
}

fn temp_download_path(dest: &Path) -> Result<PathBuf, ScasOpsError> {
    let file_name = dest.file_name().ok_or_else(|| {
        ScasOpsError::InvalidArgument(format!("destination {} has no file name", dest.display()))
    })?;
    let mut temp_name = file_name.to_os_string();
    temp_name.push(".tmp");
    Ok(dest.with_file_name(temp_name))
}

fn fetch_and_validate_pdf(
    fetcher: &dyn PdfFetcher,
    url: &str,
) -> Result<(Vec<u8>, String, Vec<String>), ScasOpsError> {
    let mut logs = Vec::new();
    let mut used_url = url.to_owned();
    let mut data = fetcher.fetch(url).map_err(|error| ScasOpsError::PdfFetch {
        url: url.to_owned(),
        message: error.to_string(),
    })?;
    if !data.starts_with(b"%PDF-") && !url.contains("__blob") {
        let retry = blob_variant_url(url);
        logs.push(format!(
            "download from {url} is not a PDF; retrying with blob URL {retry}"
        ));
        data = fetcher
            .fetch(&retry)
            .map_err(|error| ScasOpsError::PdfFetch {
                url: retry.clone(),
                message: error.to_string(),
            })?;
        used_url = retry;
    }
    if !data.starts_with(b"%PDF-") || data.len() < MIN_PDF_BYTES {
        return Err(ScasOpsError::InvalidPdf {
            url: used_url,
            len: data.len(),
        });
    }
    Ok((data, used_url, logs))
}

/// Downloads a PDF through an injected fetcher using legacy validation,
/// blob-URL fallback, atomic temp write and hash comparison.
pub fn download_pdf_with(
    fetcher: &dyn PdfFetcher,
    url: &str,
    dest: impl AsRef<Path>,
) -> Result<PdfDownloadOutcome, ScasOpsError> {
    let dest = dest.as_ref();
    let parent = dest
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    create_dir_all(parent)?;

    let (data, used_url, logs) = fetch_and_validate_pdf(fetcher, url)?;
    let sha256 = sha256_bytes(&data);
    let existing_sha = match fs::metadata(dest) {
        Ok(metadata) if metadata.is_file() => Some(sha256_file(dest)?),
        Ok(_) => {
            return Err(ScasOpsError::InvalidArgument(format!(
                "destination {} is not a regular file",
                dest.display()
            )));
        }
        Err(source) if source.kind() == io::ErrorKind::NotFound => None,
        Err(source) => return Err(io_error(dest, source)),
    };
    let changed = existing_sha.as_deref() != Some(sha256.as_str());
    if changed {
        let tmp = temp_download_path(dest)?;
        let write_result = (|| -> Result<(), ScasOpsError> {
            let mut file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&tmp)
                .map_err(|source| io_error(&tmp, source))?;
            file.write_all(&data)
                .map_err(|source| io_error(&tmp, source))?;
            file.sync_all().map_err(|source| io_error(&tmp, source))?;
            Ok(())
        })();
        if let Err(error) = write_result {
            let _ = fs::remove_file(&tmp);
            return Err(error);
        }
        if let Err(source) = fs::rename(&tmp, dest) {
            let _ = fs::remove_file(&tmp);
            return Err(io_error(dest, source));
        }
        sync_parent_dir(parent);
    } else if let Ok(tmp) = temp_download_path(dest) {
        let _ = fs::remove_file(&tmp);
    }
    Ok(PdfDownloadOutcome {
        changed,
        sha256,
        used_url,
        logs,
    })
}

/// Downloads a PDF with the production `ureq`/`file://` fetcher.
pub fn download_pdf(url: &str, dest: impl AsRef<Path>) -> Result<PdfDownloadOutcome, ScasOpsError> {
    let fetcher = UreqPdfFetcher::default();
    download_pdf_with(&fetcher, url, dest)
}

fn sync_parent_dir(parent: &Path) {
    if let Ok(directory) = File::open(parent) {
        let _ = directory.sync_all();
    }
}

/// Snapshot/download status for one PDF input (AIS N2 or Verzeichnisse).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PdfSnapshotOutcome {
    pub path: PathBuf,
    pub label: String,
    pub url: String,
    /// True when this call fetched/downloaded the file.
    pub downloaded: bool,
    /// `Some` after a successful download; `None` when an existing file was
    /// kept or the download failed and the existing file was retained.
    pub changed: Option<bool>,
    /// True when an existing file was retained without a successful refresh.
    pub kept_existing: bool,
    pub sha256: Option<String>,
    /// Warning line when a refresh download failed but an existing snapshot
    /// was kept.
    pub warning: Option<String>,
    pub logs: Vec<OperationLog>,
}

fn existing_snapshot(
    path: &Path,
    url: &str,
    label: &str,
) -> Result<PdfSnapshotOutcome, ScasOpsError> {
    let sha256 = sha256_file(path)?;
    Ok(PdfSnapshotOutcome {
        path: path.to_path_buf(),
        label: label.to_owned(),
        url: url.to_owned(),
        downloaded: false,
        changed: None,
        kept_existing: true,
        sha256: Some(sha256),
        warning: None,
        logs: Vec::new(),
    })
}

/// Ensures a PDF snapshot exists using an injected fetcher.
///
/// If `dest` exists and `refresh` is false it is kept with the legacy log line
/// `"{label}: keeping existing snapshot {dest} (sha256={sha[:12]})"`. If a
/// refresh download fails while an existing file is present, the existing file
/// is kept with a warning; otherwise a typed error is returned.
pub fn ensure_pdf_with(
    fetcher: &dyn PdfFetcher,
    url: &str,
    dest: impl AsRef<Path>,
    refresh: bool,
    label: &str,
) -> Result<PdfSnapshotOutcome, ScasOpsError> {
    let dest = dest.as_ref();
    if dest.exists() && !refresh {
        let sha = sha256_file(dest)?;
        let line = format!(
            "{label}: keeping existing snapshot {} (sha256={})",
            dest.display(),
            short_sha(&sha)
        );
        return Ok(PdfSnapshotOutcome {
            path: dest.to_path_buf(),
            label: label.to_owned(),
            url: url.to_owned(),
            downloaded: false,
            changed: None,
            kept_existing: true,
            sha256: Some(sha),
            warning: None,
            logs: vec![OperationLog::new(LogLevel::Info, line)],
        });
    }
    match download_pdf_with(fetcher, url, dest) {
        Ok(download) => {
            let mut logs = Vec::new();
            for line in &download.logs {
                logs.push(OperationLog::new(LogLevel::Info, line.clone()));
            }
            logs.push(OperationLog::new(
                LogLevel::Info,
                format!(
                    "{label}: downloaded {url} -> {} changed={} sha256={}",
                    dest.display(),
                    download.changed,
                    short_sha(&download.sha256)
                ),
            ));
            Ok(PdfSnapshotOutcome {
                path: dest.to_path_buf(),
                label: label.to_owned(),
                url: url.to_owned(),
                downloaded: true,
                changed: Some(download.changed),
                kept_existing: false,
                sha256: Some(download.sha256),
                warning: None,
                logs,
            })
        }
        Err(error) => {
            if dest.exists() {
                let sha = sha256_file(dest).ok();
                let warning = format!(
                    "{label}: download failed ({error}); keeping existing {}",
                    dest.display()
                );
                Ok(PdfSnapshotOutcome {
                    path: dest.to_path_buf(),
                    label: label.to_owned(),
                    url: url.to_owned(),
                    downloaded: false,
                    changed: None,
                    kept_existing: true,
                    sha256: sha,
                    warning: Some(warning.clone()),
                    logs: vec![OperationLog::new(LogLevel::Warn, warning)],
                })
            } else {
                Err(ScasOpsError::EnsurePdfFailed {
                    label: label.to_owned(),
                    dest: dest.to_path_buf(),
                    message: error.to_string(),
                })
            }
        }
    }
}

/// Ensures a PDF snapshot exists with the production fetcher.
pub fn ensure_pdf(
    url: &str,
    dest: impl AsRef<Path>,
    refresh: bool,
    label: &str,
) -> Result<PdfSnapshotOutcome, ScasOpsError> {
    let fetcher = UreqPdfFetcher::default();
    ensure_pdf_with(&fetcher, url, dest, refresh, label)
}

fn short_sha(sha: &str) -> &str {
    match sha.char_indices().nth(12) {
        Some((index, _)) => &sha[..index],
        None => sha,
    }
}

// --------------------------------------------------------------------------
// Report operation
// --------------------------------------------------------------------------

/// Options for [`run_report`].
#[derive(Clone)]
pub struct ReportRunOptions {
    /// Report core options (Verzeichnisse, AIS version/PDF, extra dirs).
    pub report: ReportOptions,
    /// Markdown output path.
    pub out_path: PathBuf,
    /// Optional JSON sidecar path (pretty JSON with a trailing newline).
    pub json_path: Option<PathBuf>,
    /// Enable the latest published version lookup for non-DB specs.
    pub check_latest: bool,
    /// Optional injected lookup override (used when `check_latest` is true).
    pub latest_lookup: Option<Arc<LookupCallback>>,
    /// Optional injected one-shot diff override.
    pub oneshot: Option<Arc<OneShotCallback>>,
}

impl Default for ReportRunOptions {
    fn default() -> Self {
        Self {
            report: ReportOptions::default(),
            out_path: PathBuf::new(),
            json_path: None,
            check_latest: true,
            latest_lookup: None,
            oneshot: None,
        }
    }
}

/// Structured outcome of [`run_report`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportRunOutcome {
    pub markdown_path: PathBuf,
    pub json_path: Option<PathBuf>,
    pub generated_at: String,
    pub ais_version: Option<String>,
    pub markdown_chars: usize,
    pub spec_count: usize,
    pub refinement_count: usize,
    pub verdict_counts: BTreeMap<String, usize>,
    pub warning_count: usize,
    pub warnings: Vec<String>,
    pub logs: Vec<OperationLog>,
}

fn verdict_counts(data: &nesas::ReportData) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for refinement in &data.refinements {
        *counts.entry(refinement.verdict.clone()).or_insert(0) += 1;
    }
    counts
}

/// Generates a NESAS Markdown report and optional JSON sidecar.
///
/// Legacy `nesas_report.py --json` semantics: pretty JSON with
/// `ensure_ascii=False`-equivalent UTF-8 output and a trailing `\n`.
/// Parent directories are created and files are written atomically.
pub fn run_report(
    db_path: impl AsRef<Path>,
    options: &ReportRunOptions,
) -> Result<ReportRunOutcome, ScasOpsError> {
    let default_lookup = |spec: &str| nesas_lookup::latest_version_lookup(spec);
    let default_oneshot = |old: &Path, new: &Path, old_ver: Option<&str>, new_ver: Option<&str>| {
        nesas_lookup::oneshot_diff_files(old, new, old_ver, new_ver)
    };
    let lookup: Option<&LatestVersionLookup<'_>> = if options.check_latest {
        match &options.latest_lookup {
            Some(callback) => Some(&**callback as &LatestVersionLookup<'_>),
            None => Some(&default_lookup),
        }
    } else {
        None
    };
    let oneshot: Option<&OneShotDiffFn<'_>> = match &options.oneshot {
        Some(callback) => Some(&**callback as &OneShotDiffFn<'_>),
        None => Some(&default_oneshot),
    };
    let output = nesas::build_report_full(db_path.as_ref(), &options.report, lookup, oneshot)?;
    let markdown_chars = output.markdown.chars().count();
    let mut json_text = serde_json::to_string_pretty(&output.data)?;
    json_text.push('\n');

    let markdown_path = options.out_path.clone();
    atomic_write_create_parents(&markdown_path, output.markdown.as_bytes())?;
    if let Some(json_path) = &options.json_path {
        atomic_write_create_parents(json_path, json_text.as_bytes())?;
    }

    let warnings = output.data.warnings.clone();
    let counts = verdict_counts(&output.data);
    let mut logs = Vec::new();
    for warning in &warnings {
        logs.push(OperationLog::new(LogLevel::Warn, warning.clone()));
    }
    logs.push(OperationLog::new(
        LogLevel::Info,
        format!("wrote {} ({markdown_chars} chars)", markdown_path.display()),
    ));
    if let Some(json_path) = &options.json_path {
        logs.push(OperationLog::new(
            LogLevel::Info,
            format!(
                "wrote {} ({} refinements)",
                json_path.display(),
                output.data.refinements.len()
            ),
        ));
    }

    Ok(ReportRunOutcome {
        markdown_path,
        json_path: options.json_path.clone(),
        generated_at: output.data.generated_at.clone(),
        ais_version: output.data.inputs.ais_version.clone(),
        markdown_chars,
        spec_count: output.data.specs.len(),
        refinement_count: output.data.refinements.len(),
        verdict_counts: counts,
        warning_count: warnings.len(),
        warnings,
        logs,
    })
}

// --------------------------------------------------------------------------
// AIS report update operation
// --------------------------------------------------------------------------

/// Options for [`ais_report_update`].
#[derive(Clone)]
pub struct AisReportUpdateOptions {
    /// Directory holding `AIS_N2.pdf` and `Verzeichnisse.pdf`.
    pub ais_dir: PathBuf,
    /// Directory receiving `latest.md` and `latest.json`.
    pub out_dir: PathBuf,
    pub ais_url: String,
    pub verz_url: String,
    /// Refresh Verzeichnisse even when the snapshot exists.
    pub refresh_verzeichnisse: bool,
    /// Download PDFs first; when false use existing files only.
    pub download: bool,
    /// Check archive/ETSI latest versions for non-DB specs.
    pub check_latest: bool,
    pub extra_old_dir: Option<PathBuf>,
    pub extra_new_dir: Option<PathBuf>,
    pub generated_at: Option<String>,
    /// Injectable PDF fetcher; production default is [`UreqPdfFetcher`].
    pub fetcher: Option<Arc<dyn PdfFetcher>>,
    /// Optional injected latest-version lookup override.
    pub latest_lookup: Option<Arc<LookupCallback>>,
    /// Optional injected one-shot diff override.
    pub oneshot: Option<Arc<OneShotCallback>>,
}

impl Default for AisReportUpdateOptions {
    fn default() -> Self {
        Self {
            ais_dir: PathBuf::from("state/ais"),
            out_dir: PathBuf::from("state/reports"),
            ais_url: AIS_URL.to_owned(),
            verz_url: VERZ_URL.to_owned(),
            refresh_verzeichnisse: false,
            download: true,
            check_latest: true,
            extra_old_dir: None,
            extra_new_dir: None,
            generated_at: None,
            fetcher: None,
            latest_lookup: None,
            oneshot: None,
        }
    }
}

/// Structured outcome of [`ais_report_update`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AisReportUpdateOutcome {
    pub markdown_path: PathBuf,
    pub json_path: PathBuf,
    pub ais_version: Option<String>,
    pub refinement_count: usize,
    pub verdict_counts: BTreeMap<String, usize>,
    pub warning_count: usize,
    pub warnings: Vec<String>,
    pub ais_snapshot: PdfSnapshotOutcome,
    pub verz_snapshot: PdfSnapshotOutcome,
    pub download: bool,
    pub refresh_verzeichnisse: bool,
    pub logs: Vec<OperationLog>,
}

/// Downloads/uses AIS and Verzeichnisse PDFs, ingests AIS and writes
/// `latest.md` + `latest.json` (pretty JSON with **no** trailing newline).
pub fn ais_report_update(
    db_path: impl AsRef<Path>,
    options: &AisReportUpdateOptions,
) -> Result<AisReportUpdateOutcome, ScasOpsError> {
    let db_path = db_path.as_ref();
    let default_fetcher = UreqPdfFetcher::default();
    let fetcher: &dyn PdfFetcher = match &options.fetcher {
        Some(fetcher) => fetcher.as_ref(),
        None => &default_fetcher,
    };
    let ais_pdf = options.ais_dir.join(AIS_PDF_FILENAME);
    let verz_pdf = options.ais_dir.join(VERZEICHNISSE_FILENAME);
    let mut logs = Vec::new();

    let (ais_snapshot, verz_snapshot) = if options.download {
        let ais = ensure_pdf_with(fetcher, &options.ais_url, &ais_pdf, true, "AIS N2")?;
        logs.extend(ais.logs.iter().cloned());
        let verz = ensure_pdf_with(
            fetcher,
            &options.verz_url,
            &verz_pdf,
            options.refresh_verzeichnisse,
            "Verzeichnisse",
        )?;
        logs.extend(verz.logs.iter().cloned());
        (ais, verz)
    } else {
        if !ais_pdf.exists() {
            return Err(ScasOpsError::MissingPdf { path: ais_pdf });
        }
        if !verz_pdf.exists() {
            return Err(ScasOpsError::MissingPdf { path: verz_pdf });
        }
        let ais = existing_snapshot(&ais_pdf, &options.ais_url, "AIS N2")?;
        let verz = existing_snapshot(&verz_pdf, &options.verz_url, "Verzeichnisse")?;
        (ais, verz)
    };

    let report_options = ReportOptions {
        verz_old_path: verz_pdf,
        verz_new_path: None,
        ais_version: None,
        ais_pdf: Some(ais_pdf),
        new_source: NewSource::Latest,
        extra_old_dir: options.extra_old_dir.clone(),
        extra_new_dir: options.extra_new_dir.clone(),
        generated_at: options.generated_at.clone(),
    };
    let default_lookup = |spec: &str| nesas_lookup::latest_version_lookup(spec);
    let default_oneshot = |old: &Path, new: &Path, old_ver: Option<&str>, new_ver: Option<&str>| {
        nesas_lookup::oneshot_diff_files(old, new, old_ver, new_ver)
    };
    let lookup: Option<&LatestVersionLookup<'_>> = if options.check_latest {
        match &options.latest_lookup {
            Some(callback) => Some(&**callback as &LatestVersionLookup<'_>),
            None => Some(&default_lookup),
        }
    } else {
        None
    };
    let oneshot: Option<&OneShotDiffFn<'_>> = match &options.oneshot {
        Some(callback) => Some(&**callback as &OneShotDiffFn<'_>),
        None => Some(&default_oneshot),
    };

    let output = nesas::build_report_full(db_path, &report_options, lookup, oneshot)?;
    let md_path = options.out_dir.join(LATEST_MARKDOWN_FILENAME);
    let json_path = options.out_dir.join(LATEST_JSON_FILENAME);
    let json_text = serde_json::to_string_pretty(&output.data)?;
    atomic_write_create_parents(&md_path, output.markdown.as_bytes())?;
    atomic_write_create_parents(&json_path, json_text.as_bytes())?;

    let counts = verdict_counts(&output.data);
    let warnings = output.data.warnings.clone();
    for warning in &warnings {
        logs.push(OperationLog::new(LogLevel::Warn, warning.clone()));
    }
    logs.push(OperationLog::new(
        LogLevel::Info,
        format!("report: {} + {}", md_path.display(), json_path.display()),
    ));
    let ais_version_text = output.data.inputs.ais_version.as_deref().unwrap_or("None");
    logs.push(OperationLog::new(
        LogLevel::Info,
        format!(
            "AIS {ais_version_text} refinements={} verdicts={}",
            output.data.refinements.len(),
            serde_json::to_string(&counts)?
        ),
    ));
    logs.push(OperationLog::new(
        LogLevel::Info,
        format!("warnings={}", warnings.len()),
    ));

    Ok(AisReportUpdateOutcome {
        markdown_path: md_path,
        json_path,
        ais_version: output.data.inputs.ais_version.clone(),
        refinement_count: output.data.refinements.len(),
        verdict_counts: counts,
        warning_count: warnings.len(),
        warnings,
        ais_snapshot,
        verz_snapshot,
        download: options.download,
        refresh_verzeichnisse: options.refresh_verzeichnisse,
        logs,
    })
}

// --------------------------------------------------------------------------
// ZIP ingestion wrapper
// --------------------------------------------------------------------------

/// Options for [`run_zip_ingest`] / [`run_zip_ingest_dir`].
#[derive(Clone)]
pub struct ZipRunOptions {
    /// Optional update log path; when set the wrapper appends logs there.
    pub update_log_path: Option<PathBuf>,
    /// Injected `.doc` converter. When `None` and `discover_soffice` is true,
    /// `soffice` is discovered lazily only if a `.doc` member needs conversion.
    pub converter: Option<Arc<dyn DocxConverter>>,
    /// Discover `soffice` lazily for `.doc` archives when no converter is set.
    pub discover_soffice: bool,
    pub conversion_timeout: Duration,
    pub limits: ZipLimits,
}

impl Default for ZipRunOptions {
    fn default() -> Self {
        Self {
            update_log_path: None,
            converter: None,
            discover_soffice: true,
            conversion_timeout: zip_ingest::DEFAULT_CONVERSION_TIMEOUT,
            limits: ZipLimits::default(),
        }
    }
}

impl std::fmt::Debug for ZipRunOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ZipRunOptions")
            .field("update_log_path", &self.update_log_path)
            .field(
                "converter",
                &self.converter.as_ref().map(|_| "<dyn DocxConverter>"),
            )
            .field("discover_soffice", &self.discover_soffice)
            .field("conversion_timeout", &self.conversion_timeout)
            .field("limits", &self.limits)
            .finish()
    }
}

struct LazySofficeConverter {
    discovered: OnceLock<Option<SofficeDocxConverter>>,
}

impl LazySofficeConverter {
    fn new() -> Self {
        Self {
            discovered: OnceLock::new(),
        }
    }

    fn converter(&self) -> Option<&SofficeDocxConverter> {
        self.discovered
            .get_or_init(SofficeDocxConverter::discover)
            .as_ref()
    }
}

impl DocxConverter for LazySofficeConverter {
    fn convert(&self, doc_path: &Path, timeout: Duration) -> Result<PathBuf, DocConvertError> {
        match self.converter() {
            Some(converter) => converter.convert(doc_path, timeout),
            None => Err(DocConvertError::NotFound),
        }
    }
}

fn effective_zip_ingest_options<'a>(
    options: &'a ZipRunOptions,
    lazy: &'a LazySofficeConverter,
) -> ZipIngestOptions<'a> {
    let converter: Option<&'a dyn DocxConverter> = match &options.converter {
        Some(converter) => Some(converter.as_ref()),
        None if options.discover_soffice => Some(lazy),
        None => None,
    };
    ZipIngestOptions {
        converter,
        conversion_timeout: options.conversion_timeout,
        limits: options.limits.clone(),
    }
}

/// Compact structured summary for one ingested (or failed) ZIP archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZipIngestSummary {
    pub archive: PathBuf,
    pub ok: bool,
    pub archive_stem: Option<String>,
    pub selected_member: Option<String>,
    pub doc_id: Option<String>,
    pub doc_number: Option<String>,
    pub version: Option<String>,
    pub new_tests: usize,
    pub existing_doc: bool,
    pub logs: Vec<String>,
    pub warnings: Vec<String>,
    pub error: Option<String>,
}

/// Structured outcome of ZIP ingestion wrappers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZipRunOutcome {
    pub db_path: PathBuf,
    pub processed: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub results: Vec<ZipIngestSummary>,
    pub logs: Vec<OperationLog>,
    pub errors: Vec<String>,
}

impl ZipRunOutcome {
    fn empty(db_path: &Path) -> Self {
        Self {
            db_path: db_path.to_path_buf(),
            processed: 0,
            succeeded: 0,
            failed: 0,
            results: Vec::new(),
            logs: Vec::new(),
            errors: Vec::new(),
        }
    }

    /// Whether every processed archive succeeded.
    pub fn is_success(&self) -> bool {
        self.failed == 0
    }
}

fn zip_summary_from_success(outcome: &zip_ingest::ZipIngestOutcome) -> ZipIngestSummary {
    ZipIngestSummary {
        archive: outcome.archive.clone(),
        ok: true,
        archive_stem: Some(outcome.archive_stem.clone()),
        selected_member: Some(outcome.selected_member.clone()),
        doc_id: Some(outcome.doc_id.clone()),
        doc_number: Some(outcome.metadata.doc_number.clone()),
        version: Some(outcome.metadata.version.clone()),
        new_tests: outcome.ingest_outcome.new_tests,
        existing_doc: outcome.ingest_outcome.existing_doc,
        logs: outcome.logs.clone(),
        warnings: outcome.warnings.clone(),
        error: None,
    }
}

fn zip_summary_failed(archive: &Path, error: &str) -> ZipIngestSummary {
    ZipIngestSummary {
        archive: archive.to_path_buf(),
        ok: false,
        archive_stem: None,
        selected_member: None,
        doc_id: None,
        doc_number: None,
        version: None,
        new_tests: 0,
        existing_doc: false,
        logs: Vec::new(),
        warnings: Vec::new(),
        error: Some(error.to_owned()),
    }
}

fn execute_zip_single(
    archive: &Path,
    db_path: &Path,
    options: &ZipRunOptions,
) -> Result<ZipRunOutcome, ScasOpsError> {
    let lazy = LazySofficeConverter::new();
    let ingest_options = effective_zip_ingest_options(options, &lazy);
    let outcome = zip_ingest::ingest_zip(archive, db_path, &ingest_options)?;
    let summary = zip_summary_from_success(&outcome);
    let mut logs = Vec::new();
    for line in &outcome.logs {
        logs.push(OperationLog::new(LogLevel::Info, line.clone()));
    }
    for line in &outcome.warnings {
        logs.push(OperationLog::new(LogLevel::Warn, line.clone()));
    }
    logs.push(OperationLog::new(
        LogLevel::Info,
        format!(
            "ingested {} -> {} ({} new tests)",
            archive.display(),
            outcome.doc_id,
            outcome.ingest_outcome.new_tests
        ),
    ));
    Ok(ZipRunOutcome {
        db_path: db_path.to_path_buf(),
        processed: 1,
        succeeded: 1,
        failed: 0,
        results: vec![summary],
        logs,
        errors: Vec::new(),
    })
}

fn execute_zip_dir(
    dir: &Path,
    db_path: &Path,
    options: &ZipRunOptions,
) -> Result<ZipRunOutcome, ScasOpsError> {
    let lazy = LazySofficeConverter::new();
    let ingest_options = effective_zip_ingest_options(options, &lazy);
    let outcome = zip_ingest::ingest_zip_dir(dir, db_path, &ingest_options)?;
    let mut logs = Vec::new();
    let mut results = Vec::with_capacity(outcome.results.len());
    for archive_result in outcome.results {
        match archive_result.result {
            Ok(ingested) => {
                let summary = zip_summary_from_success(&ingested);
                for line in &ingested.logs {
                    logs.push(OperationLog::new(LogLevel::Info, line.clone()));
                }
                for line in &ingested.warnings {
                    logs.push(OperationLog::new(LogLevel::Warn, line.clone()));
                }
                logs.push(OperationLog::new(
                    LogLevel::Info,
                    format!(
                        "ingested {} -> {} ({} new tests)",
                        archive_result.archive.display(),
                        ingested.doc_id,
                        ingested.ingest_outcome.new_tests
                    ),
                ));
                results.push(summary);
            }
            Err(error) => {
                let message = format!("{}: {error}", archive_result.archive.display());
                logs.push(OperationLog::new(LogLevel::Error, message.clone()));
                results.push(zip_summary_failed(&archive_result.archive, &message));
            }
        }
    }
    Ok(ZipRunOutcome {
        db_path: db_path.to_path_buf(),
        processed: outcome.processed,
        succeeded: outcome.succeeded,
        failed: outcome.failed,
        results,
        logs,
        errors: outcome.errors,
    })
}

/// Ingests one ZIP archive and returns a structured outcome.
pub fn run_zip_ingest(
    archive: impl AsRef<Path>,
    db_path: impl AsRef<Path>,
    options: &ZipRunOptions,
) -> Result<ZipRunOutcome, ScasOpsError> {
    let archive = archive.as_ref();
    let db_path = db_path.as_ref();
    match execute_zip_single(archive, db_path, options) {
        Ok(outcome) => {
            append_logs_if_configured(options.update_log_path.as_deref(), &outcome.logs)?;
            Ok(outcome)
        }
        Err(error) => {
            if let Some(log_path) = options.update_log_path.as_deref() {
                let log =
                    OperationLog::new(LogLevel::Error, format!("{}: {error}", archive.display()));
                let _ = append_operation_logs(log_path, std::slice::from_ref(&log));
            }
            Err(error)
        }
    }
}

/// Ingests every `*.zip` archive in a directory and returns a structured
/// outcome.
pub fn run_zip_ingest_dir(
    dir: impl AsRef<Path>,
    db_path: impl AsRef<Path>,
    options: &ZipRunOptions,
) -> Result<ZipRunOutcome, ScasOpsError> {
    let dir = dir.as_ref();
    let db_path = db_path.as_ref();
    match execute_zip_dir(dir, db_path, options) {
        Ok(outcome) => {
            append_logs_if_configured(options.update_log_path.as_deref(), &outcome.logs)?;
            Ok(outcome)
        }
        Err(error) => {
            if let Some(log_path) = options.update_log_path.as_deref() {
                let log = OperationLog::new(LogLevel::Error, format!("{}: {error}", dir.display()));
                let _ = append_operation_logs(log_path, std::slice::from_ref(&log));
            }
            Err(error)
        }
    }
}

// --------------------------------------------------------------------------
// ETSI NFV-SEC ingestion wrapper
// --------------------------------------------------------------------------

/// Injectable ETSI fetch seam (text listings and PDF bytes).
pub trait EtsiFetchSource: Send + Sync {
    fn fetch_text(&self, url: &str) -> Result<String, EtsiError>;
    fn fetch_bytes(&self, url: &str) -> Result<Vec<u8>, EtsiError>;
}

/// Production ETSI fetcher using `etsi::fetch_text_default` /
/// `etsi::fetch_bytes_default`.
#[derive(Debug, Clone, Copy, Default)]
pub struct DefaultEtsiFetch;

impl EtsiFetchSource for DefaultEtsiFetch {
    fn fetch_text(&self, url: &str) -> Result<String, EtsiError> {
        etsi::fetch_text_default(url)
    }

    fn fetch_bytes(&self, url: &str) -> Result<Vec<u8>, EtsiError> {
        etsi::fetch_bytes_default(url)
    }
}

/// Options for [`run_etsi_ingest`].
#[derive(Clone, Default)]
pub struct EtsiRunOptions {
    /// NFV-SEC numbers (`"028"`, ...); empty selects all of 028-031.
    pub specs: Vec<String>,
    /// Ingest only the newest edition per spec.
    pub latest_only: bool,
    /// Optional PDF cache directory.
    pub cache_dir: Option<PathBuf>,
    /// Optional update log path; when set the wrapper appends logs there.
    pub update_log_path: Option<PathBuf>,
    /// Injectable fetch source; production default is [`DefaultEtsiFetch`].
    pub fetcher: Option<Arc<dyn EtsiFetchSource>>,
}

impl std::fmt::Debug for EtsiRunOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EtsiRunOptions")
            .field("specs", &self.specs)
            .field("latest_only", &self.latest_only)
            .field("cache_dir", &self.cache_dir)
            .field("update_log_path", &self.update_log_path)
            .field(
                "fetcher",
                &self.fetcher.as_ref().map(|_| "<dyn EtsiFetchSource>"),
            )
            .finish()
    }
}

/// Structured outcome of [`run_etsi_ingest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EtsiRunOutcome {
    pub specs: Vec<String>,
    pub new_tests: usize,
    pub editions_ingested: usize,
    pub editions_failed: usize,
    pub editions_missing_pdf: usize,
    pub warnings: Vec<String>,
    pub errors: Vec<String>,
    pub logs: Vec<OperationLog>,
    pub batch: EtsiBatchOutcome,
}

fn execute_etsi_ingest(
    db_path: &Path,
    options: &EtsiRunOptions,
) -> Result<EtsiRunOutcome, ScasOpsError> {
    let default_source = DefaultEtsiFetch;
    let source: &dyn EtsiFetchSource = match &options.fetcher {
        Some(fetcher) => fetcher.as_ref(),
        None => &default_source,
    };
    let specs_arg: Vec<&str> = options.specs.iter().map(String::as_str).collect();
    let batch = etsi::ingest_etsi(
        db_path,
        &specs_arg,
        |url| source.fetch_text(url),
        |url| source.fetch_bytes(url),
        options.cache_dir.as_deref(),
        options.latest_only,
    )?;
    let specs: Vec<String> = if options.specs.is_empty() {
        NFV_SEC_SPECS
            .iter()
            .map(|(spec, _)| (*spec).to_owned())
            .collect()
    } else {
        options.specs.clone()
    };
    let mut editions_ingested = 0usize;
    let mut editions_failed = 0usize;
    let mut editions_missing_pdf = 0usize;
    for result in &batch.results {
        for edition in &result.editions {
            match edition.status {
                EtsiEditionStatus::Ingested => editions_ingested += 1,
                EtsiEditionStatus::Failed => editions_failed += 1,
                EtsiEditionStatus::MissingPdf => editions_missing_pdf += 1,
            }
        }
    }
    let mut logs = Vec::new();
    for line in &batch.logs {
        logs.push(OperationLog::new(LogLevel::Info, line.clone()));
    }
    for line in &batch.warnings {
        logs.push(OperationLog::new(LogLevel::Warn, line.clone()));
    }
    for line in &batch.errors {
        logs.push(OperationLog::new(LogLevel::Error, line.clone()));
    }
    logs.push(OperationLog::new(
        LogLevel::Info,
        format!(
            "ETSI ingest complete: {} new tests, {} edition(s) ingested, {} failed, {} missing PDF",
            batch.new_tests, editions_ingested, editions_failed, editions_missing_pdf
        ),
    ));
    Ok(EtsiRunOutcome {
        specs,
        new_tests: batch.new_tests,
        editions_ingested,
        editions_failed,
        editions_missing_pdf,
        warnings: batch.warnings.clone(),
        errors: batch.errors.clone(),
        logs,
        batch,
    })
}

/// Ingests ETSI NFV-SEC documents into the database.
pub fn run_etsi_ingest(
    db_path: impl AsRef<Path>,
    options: &EtsiRunOptions,
) -> Result<EtsiRunOutcome, ScasOpsError> {
    let db_path = db_path.as_ref();
    match execute_etsi_ingest(db_path, options) {
        Ok(outcome) => {
            append_logs_if_configured(options.update_log_path.as_deref(), &outcome.logs)?;
            Ok(outcome)
        }
        Err(error) => {
            if let Some(log_path) = options.update_log_path.as_deref() {
                let log =
                    OperationLog::new(LogLevel::Error, format!("ETSI ingest failed: {error}"));
                let _ = append_operation_logs(log_path, std::slice::from_ref(&log));
            }
            Err(error)
        }
    }
}

// --------------------------------------------------------------------------
// SCAS archive download helper
// --------------------------------------------------------------------------

/// Status of one archive fetch through a [`ScasArchiveSource`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveFetchStatus {
    /// The archive was downloaded and atomically installed.
    Downloaded,
    /// The local archive already matched the remote archive.
    Unchanged,
}

/// Injectable archive listing/download source for SCAS updates.
pub trait ScasArchiveSource: Send + Sync {
    /// List basenames (or paths) inside the remote document directory.
    fn list_zip_names(&self, remote_dir: &str) -> Result<Vec<String>, ScasOpsError>;

    /// Download `remote_path` to `dest` atomically, or report it unchanged.
    fn fetch_archive(
        &self,
        remote_path: &str,
        dest: &Path,
    ) -> Result<ArchiveFetchStatus, ScasOpsError>;
}

/// Production archive source backed by `glue_3gpp::transport::NativeTransport`
/// (anonymous FTP `ftp.3gpp.org:21` by default).
pub struct NativeScasArchiveSource {
    transport: NativeTransport,
}

impl NativeScasArchiveSource {
    /// Build the production anonymous-FTP archive source.
    pub fn new() -> Result<Self, ScasOpsError> {
        let mut config = TransportConfig::new(TransportEndpoint::Ftp {
            host: SCAS_ARCHIVE_HOST.to_owned(),
            port: SCAS_ARCHIVE_PORT,
            tls: false,
        });
        config.timeout = SCAS_ARCHIVE_TIMEOUT;
        Self::with_config(config)
    }

    /// Build a source with an explicit transport configuration (useful for
    /// tests/fake servers and custom mirrors).
    pub fn with_config(config: TransportConfig) -> Result<Self, ScasOpsError> {
        let transport = NativeTransport::new(config)
            .map_err(|error| ScasOpsError::ArchiveSource(error.to_string()))?;
        Ok(Self { transport })
    }
}

impl ScasArchiveSource for NativeScasArchiveSource {
    fn list_zip_names(&self, remote_dir: &str) -> Result<Vec<String>, ScasOpsError> {
        let entries = self.transport.list_dir(remote_dir).map_err(|error| {
            ScasOpsError::ArchiveSource(format!("failed to list {remote_dir}: {error}"))
        })?;
        Ok(entries
            .into_iter()
            .filter(|entry| !entry.is_dir)
            .map(|entry| entry.name)
            .collect())
    }

    fn fetch_archive(
        &self,
        remote_path: &str,
        dest: &Path,
    ) -> Result<ArchiveFetchStatus, ScasOpsError> {
        let output = self
            .transport
            .download(remote_path, dest, &DownloadOptions::default())
            .map_err(|error| {
                ScasOpsError::ArchiveSource(format!("failed to download {remote_path}: {error}"))
            })?;
        match output.status {
            DownloadStatus::Downloaded => Ok(ArchiveFetchStatus::Downloaded),
            DownloadStatus::Skipped { .. } => Ok(ArchiveFetchStatus::Unchanged),
        }
    }
}

/// Options for [`download_scas_archives`].
#[derive(Clone)]
pub struct ArchiveDownloadOptions {
    pub list_path: PathBuf,
    pub archive_dir: PathBuf,
    /// Pick only the latest archive per document (`--latest`).
    pub latest_only: bool,
    /// Injectable archive source.
    pub source: Arc<dyn ScasArchiveSource>,
}

impl std::fmt::Debug for ArchiveDownloadOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ArchiveDownloadOptions")
            .field("list_path", &self.list_path)
            .field("archive_dir", &self.archive_dir)
            .field("latest_only", &self.latest_only)
            .field("source", &"<dyn ScasArchiveSource>")
            .finish()
    }
}

/// One downloaded/unchanged archive entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveDownloadEntry {
    pub doc_number: String,
    pub directory: String,
    pub remote_path: String,
    pub local_path: PathBuf,
    pub filename: String,
    pub status: ArchiveFetchStatus,
}

/// Structured outcome of [`download_scas_archives`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScasArchiveDownloadOutcome {
    pub list_path: PathBuf,
    pub documents: Vec<ArchiveDownloadEntry>,
    pub downloaded: usize,
    pub unchanged: usize,
    pub logs: Vec<OperationLog>,
}

fn validate_document_request(doc: &DocumentRequest) -> Result<(), ScasOpsError> {
    let part = doc.document();
    if part.is_empty()
        || part == "."
        || part == ".."
        || part.contains("..")
        || !part
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '-')
    {
        return Err(ScasOpsError::InvalidArgument(format!(
            "invalid document identifier `{doc}`"
        )));
    }
    if !doc.series().bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(ScasOpsError::InvalidArgument(format!(
            "invalid document series in `{doc}`"
        )));
    }
    Ok(())
}

fn valid_remote_zip_name(name: &str, doc: &DocumentRequest) -> Option<String> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return None;
    }
    let lower = name.to_ascii_lowercase();
    if !lower.ends_with(".zip") {
        return None;
    }
    let stem_prefix = format!("{}{}-", doc.series(), doc.document()).to_ascii_lowercase();
    if !lower.starts_with(&stem_prefix) {
        return None;
    }
    Some(name.to_owned())
}

/// Parses a document list file and downloads the latest (or all) ZIP archives
/// into `archive_dir` through the injected source.
///
/// Comments (`#` to end of line), blank lines and duplicates are handled by
/// [`parse_document_list`]; multipart document numbers such as `33.129-1` are
/// preserved. Remote directories follow the legacy downloader layout
/// `<ARCHIVE_ROOT>/<series>_series/<series>.<document>` (for example
/// `/Specs/archive/33_series/33.117` or `/Specs/archive/33_series/33.129-1`).
/// Archive versions are ordered with
/// [`crate::nesas_lookup::parse_archive_version`]; unparseable names are
/// ignored.
pub fn download_scas_archives(
    options: &ArchiveDownloadOptions,
) -> Result<ScasArchiveDownloadOutcome, ScasOpsError> {
    let text = glue_core::read_to_string_limited(&options.list_path, MAX_DOCUMENT_LIST_BYTES)?;
    let documents = parse_document_list(&text).map_err(|error| {
        ScasOpsError::InvalidArgument(format!("{}: {error}", options.list_path.display()))
    })?;
    create_dir_all(&options.archive_dir)?;
    let mut entries = Vec::new();
    let mut downloaded = 0usize;
    let mut unchanged = 0usize;
    let mut logs = Vec::new();
    for doc in &documents {
        validate_document_request(doc)?;
        let directory = archive_document_dir(doc.series(), doc.series(), doc.document());
        let names = options.source.list_zip_names(&directory)?;
        let mut candidates: Vec<(String, (i64, i64, i64))> = names
            .iter()
            .filter_map(|name| {
                let name = valid_remote_zip_name(name, doc)?;
                let version = nesas_lookup::parse_archive_version(&name)?;
                Some((name, version))
            })
            .collect();
        if candidates.is_empty() {
            logs.push(OperationLog::new(
                LogLevel::Warn,
                format!("No matching versions found in {directory}"),
            ));
            continue;
        }
        candidates.sort_by(|left, right| left.1.cmp(&right.1).then_with(|| left.0.cmp(&right.0)));
        let selected: Vec<String> = if options.latest_only {
            candidates
                .last()
                .map(|(name, _)| vec![name.clone()])
                .unwrap_or_default()
        } else {
            candidates.into_iter().map(|(name, _)| name).collect()
        };
        for filename in selected {
            let remote_path = format!("{directory}/{filename}");
            let local_path = options.archive_dir.join(&filename);
            let status = options.source.fetch_archive(&remote_path, &local_path)?;
            match status {
                ArchiveFetchStatus::Downloaded => {
                    downloaded += 1;
                    logs.push(OperationLog::new(
                        LogLevel::Info,
                        format!("downloaded {remote_path} -> {}", local_path.display()),
                    ));
                }
                ArchiveFetchStatus::Unchanged => {
                    unchanged += 1;
                    logs.push(OperationLog::new(
                        LogLevel::Info,
                        format!("using existing {}", local_path.display()),
                    ));
                }
            }
            entries.push(ArchiveDownloadEntry {
                doc_number: doc.as_str().to_owned(),
                directory: directory.clone(),
                remote_path,
                local_path,
                filename,
                status,
            });
        }
    }
    Ok(ScasArchiveDownloadOutcome {
        list_path: options.list_path.clone(),
        documents: entries,
        downloaded,
        unchanged,
        logs,
    })
}

// --------------------------------------------------------------------------
// Combined SCAS update pipeline
// --------------------------------------------------------------------------

/// Options for [`run_scas_update`].
#[derive(Clone)]
pub struct ScasUpdateOptions {
    /// Directory containing downloaded `*.zip` archives.
    pub archive_dir: PathBuf,
    /// Optional update log path; when set logs (including errors) are appended.
    pub update_log_path: Option<PathBuf>,
    /// Optional `scas_list.txt` path; when set latest archives are downloaded
    /// before rebuilding.
    pub list_path: Option<PathBuf>,
    /// Injectable archive source (production default: native FTP).
    pub archive_source: Option<Arc<dyn ScasArchiveSource>>,
    /// Pick only the latest archive per document (default true).
    pub latest_only: bool,
    /// Also run ETSI NFV-SEC ingestion into the staging database.
    pub run_etsi: bool,
    /// ETSI specs; empty selects 028-031.
    pub etsi_specs: Vec<String>,
    /// ETSI latest-only selection.
    pub etsi_latest_only: bool,
    /// Optional ETSI PDF cache directory.
    pub etsi_cache_dir: Option<PathBuf>,
    /// Injectable ETSI fetcher.
    pub etsi_fetcher: Option<Arc<dyn EtsiFetchSource>>,
    /// Injected `.doc` converter.
    pub converter: Option<Arc<dyn DocxConverter>>,
    /// Lazily discover `soffice` when a `.doc` archive is encountered.
    pub discover_soffice: bool,
    pub conversion_timeout: Duration,
    pub limits: ZipLimits,
}

impl Default for ScasUpdateOptions {
    fn default() -> Self {
        Self {
            archive_dir: PathBuf::new(),
            update_log_path: None,
            list_path: None,
            archive_source: None,
            latest_only: true,
            run_etsi: false,
            etsi_specs: Vec::new(),
            etsi_latest_only: false,
            etsi_cache_dir: None,
            etsi_fetcher: None,
            converter: None,
            discover_soffice: true,
            conversion_timeout: zip_ingest::DEFAULT_CONVERSION_TIMEOUT,
            limits: ZipLimits::default(),
        }
    }
}

impl std::fmt::Debug for ScasUpdateOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ScasUpdateOptions")
            .field("archive_dir", &self.archive_dir)
            .field("update_log_path", &self.update_log_path)
            .field("list_path", &self.list_path)
            .field("latest_only", &self.latest_only)
            .field("run_etsi", &self.run_etsi)
            .field("etsi_specs", &self.etsi_specs)
            .field("etsi_latest_only", &self.etsi_latest_only)
            .field("etsi_cache_dir", &self.etsi_cache_dir)
            .field("discover_soffice", &self.discover_soffice)
            .field("conversion_timeout", &self.conversion_timeout)
            .field("limits", &self.limits)
            .field(
                "archive_source",
                &self
                    .archive_source
                    .as_ref()
                    .map(|_| "<dyn ScasArchiveSource>"),
            )
            .field(
                "etsi_fetcher",
                &self.etsi_fetcher.as_ref().map(|_| "<dyn EtsiFetchSource>"),
            )
            .field(
                "converter",
                &self.converter.as_ref().map(|_| "<dyn DocxConverter>"),
            )
            .finish()
    }
}

/// Structured outcome of [`run_scas_update`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScasUpdateOutcome {
    pub db_path: PathBuf,
    pub backup_path: Option<PathBuf>,
    pub validation: DatabaseValidation,
    pub download: Option<ScasArchiveDownloadOutcome>,
    pub zip_processed: usize,
    pub zip_succeeded: usize,
    pub zip_failed: usize,
    pub zips: Vec<ZipIngestSummary>,
    pub etsi: Option<EtsiRunOutcome>,
    pub warnings: Vec<String>,
    pub logs: Vec<OperationLog>,
}

/// Runs the combined SCAS update pipeline against a canonical database.
///
/// The database is rebuilt atomically through [`rebuild_scas_database`]: the
/// staging copy is ingested (ZIP archives, optionally ETSI) and validated
/// before the canonical path is replaced and the previous database is retained
/// as `<db>.bak`. Any download, archive, ETSI or validation failure leaves the
/// canonical database (and any existing `.bak`) untouched.
pub fn run_scas_update(
    db_path: impl AsRef<Path>,
    options: &ScasUpdateOptions,
) -> Result<ScasUpdateOutcome, ScasOpsError> {
    let db_path = db_path.as_ref();
    let mut logs: Vec<OperationLog> = Vec::new();
    let mut download_outcome: Option<ScasArchiveDownloadOutcome> = None;

    if let Some(list_path) = &options.list_path {
        let source: Arc<dyn ScasArchiveSource> = match &options.archive_source {
            Some(source) => Arc::clone(source),
            None => Arc::new(NativeScasArchiveSource::new()?),
        };
        let download_options = ArchiveDownloadOptions {
            list_path: list_path.clone(),
            archive_dir: options.archive_dir.clone(),
            latest_only: options.latest_only,
            source,
        };
        match download_scas_archives(&download_options) {
            Ok(outcome) => {
                logs.extend(outcome.logs.iter().cloned());
                download_outcome = Some(outcome);
            }
            Err(error) => {
                logs.push(OperationLog::new(
                    LogLevel::Error,
                    format!("SCAS update download failed: {error}"),
                ));
                if let Some(log_path) = options.update_log_path.as_deref() {
                    let _ = append_operation_logs(log_path, &logs);
                }
                return Err(error);
            }
        }
    }

    let zip_options = ZipRunOptions {
        update_log_path: None,
        converter: options.converter.clone(),
        discover_soffice: options.discover_soffice,
        conversion_timeout: options.conversion_timeout,
        limits: options.limits.clone(),
    };
    let etsi_options = EtsiRunOptions {
        specs: options.etsi_specs.clone(),
        latest_only: options.etsi_latest_only,
        cache_dir: options.etsi_cache_dir.clone(),
        update_log_path: None,
        fetcher: options.etsi_fetcher.clone(),
    };
    let archive_dir = options.archive_dir.clone();
    let run_etsi = options.run_etsi;
    let mut zip_outcome: Option<ZipRunOutcome> = None;
    let mut etsi_outcome: Option<EtsiRunOutcome> = None;

    let rebuild_result = rebuild_scas_database(db_path, |stage| {
        {
            let conn = glue_core::db::open(stage).map_err(|error| {
                RebuildError::Build(format!("failed to open staging SCAS database: {error}"))
            })?;
            ensure_core_schema(&conn).map_err(|error| {
                RebuildError::Build(format!(
                    "failed to initialise staging SCAS database: {error}"
                ))
            })?;
        }
        let zipped = execute_zip_dir(&archive_dir, stage, &zip_options)
            .map_err(|error| RebuildError::Build(format!("SCAS ZIP ingestion failed: {error}")))?;
        logs.extend(zipped.logs.iter().cloned());
        if zipped.failed > 0 {
            let detail = zipped.errors.join("; ");
            return Err(RebuildError::Build(format!(
                "SCAS ZIP ingestion failed for {} archive(s): {detail}",
                zipped.failed
            )));
        }
        zip_outcome = Some(zipped);
        if run_etsi {
            let etsi_done = execute_etsi_ingest(stage, &etsi_options)
                .map_err(|error| RebuildError::Build(format!("ETSI ingestion failed: {error}")))?;
            logs.extend(etsi_done.logs.iter().cloned());
            if !etsi_done.errors.is_empty() || etsi_done.editions_failed > 0 {
                let detail = if etsi_done.errors.is_empty() {
                    format!("{} edition(s) failed", etsi_done.editions_failed)
                } else {
                    etsi_done.errors.join("; ")
                };
                return Err(RebuildError::Build(format!(
                    "ETSI ingestion failed: {detail}"
                )));
            }
            etsi_outcome = Some(etsi_done);
        }
        Ok(())
    });

    match rebuild_result {
        Ok(rebuild) => {
            let zipped = zip_outcome.unwrap_or_else(|| ZipRunOutcome::empty(db_path));
            let mut warnings = Vec::new();
            for result in &zipped.results {
                warnings.extend(result.warnings.iter().cloned());
            }
            if let Some(etsi) = &etsi_outcome {
                warnings.extend(etsi.warnings.iter().cloned());
            }
            logs.push(OperationLog::new(
                LogLevel::Info,
                format!("SCAS database rebuilt at {}", db_path.display()),
            ));
            if let Some(backup) = &rebuild.backup_path {
                logs.push(OperationLog::new(
                    LogLevel::Info,
                    format!("SCAS database backup written to {}", backup.display()),
                ));
            }
            let outcome = ScasUpdateOutcome {
                db_path: db_path.to_path_buf(),
                backup_path: rebuild.backup_path,
                validation: rebuild.validation,
                download: download_outcome,
                zip_processed: zipped.processed,
                zip_succeeded: zipped.succeeded,
                zip_failed: zipped.failed,
                zips: zipped.results,
                etsi: etsi_outcome,
                warnings,
                logs,
            };
            append_logs_if_configured(options.update_log_path.as_deref(), &outcome.logs)?;
            Ok(outcome)
        }
        Err(error) => {
            logs.push(OperationLog::new(
                LogLevel::Error,
                format!("SCAS update failed: {error}"),
            ));
            if let Some(log_path) = options.update_log_path.as_deref() {
                let _ = append_operation_logs(log_path, &logs);
            }
            Err(ScasOpsError::Rebuild(error))
        }
    }
}

// --------------------------------------------------------------------------
// Runtime assembly and bounded operation submission
// --------------------------------------------------------------------------

/// Target for [`ScasRuntime::submit_zip_ingest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ZipIngestTarget {
    /// One ZIP archive (`-d`).
    Archive(PathBuf),
    /// Every `*.zip` archive in a directory (`-f`).
    Directory(PathBuf),
}

/// Structured SCAS role runtime: resolved paths, control store and bounded
/// task runner.
///
/// Operations submitted through the runtime serialize on the resource lock
/// [`SCAS_DATABASE_RESOURCE`], persist operation rows/events in the SCAS
/// control database and append update-log entries in the legacy line format.
/// The runtime is `Send + Sync` and owns its [`TaskRunner`]; dropping it shuts
/// the runner down and joins its worker threads.
pub struct ScasRuntime {
    paths: ScasPaths,
    ais_dir: PathBuf,
    control: ScasControlStore,
    runner: TaskRunner,
    max_concurrency: usize,
}

impl std::fmt::Debug for ScasRuntime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ScasRuntime")
            .field("paths", &self.paths)
            .field("ais_dir", &self.ais_dir)
            .field("control", &self.control)
            .field("max_concurrency", &self.max_concurrency)
            .finish()
    }
}

impl ScasRuntime {
    /// Assembles the runtime from the `scas` role configuration and process
    /// environment (`SCAS_DB`, `SCAS_UPDATE_LOG`).
    ///
    /// AIS inputs default to `<state_dir>/ais`; the task runner uses two
    /// bounded workers and reconciles orphaned operations during startup.
    pub fn from_config(config: &Config) -> Result<Self, ScasOpsError> {
        if config.role != Role::Scas {
            return Err(ScasOpsError::Config(format!(
                "SCAS runtime requires role `scas`, got `{}`",
                config.role
            )));
        }
        let env = process_env_map();
        let paths = ScasPaths::from_config_and_env(config, &env);
        let ais_dir = paths.state_dir.join("ais");
        Self::new(paths, ais_dir, 2)
    }

    /// Assembles the runtime from explicit paths with the default AIS directory
    /// (`<state_dir>/ais`) and two workers.
    pub fn from_paths(paths: ScasPaths) -> Result<Self, ScasOpsError> {
        let ais_dir = paths.state_dir.join("ais");
        Self::new(paths, ais_dir, 2)
    }

    /// Test/embedding constructor with explicit paths, AIS directory and
    /// worker concurrency.
    pub fn new(
        paths: ScasPaths,
        ais_dir: impl Into<PathBuf>,
        max_concurrency: usize,
    ) -> Result<Self, ScasOpsError> {
        let runner = open_task_runner(&paths.state_dir, max_concurrency)?;
        let control =
            ScasControlStore::open(ScasControlStore::path_for_state_dir(&paths.state_dir))?;
        Ok(Self {
            paths,
            ais_dir: ais_dir.into(),
            control,
            runner,
            max_concurrency,
        })
    }

    /// Resolved SCAS role paths.
    pub fn paths(&self) -> &ScasPaths {
        &self.paths
    }

    /// AIS input directory (`<state_dir>/ais` by default).
    pub fn ais_dir(&self) -> &Path {
        &self.ais_dir
    }

    /// SCAS reports output directory.
    pub fn reports_dir(&self) -> &Path {
        &self.paths.reports_dir
    }

    /// Role state directory (control DB and locks live here).
    pub fn state_dir(&self) -> &Path {
        &self.paths.state_dir
    }

    /// Control store (`operations.db`).
    pub fn control_store(&self) -> &ScasControlStore {
        &self.control
    }

    /// Underlying task runner.
    pub fn runner(&self) -> &TaskRunner {
        &self.runner
    }

    /// Configured worker concurrency.
    pub fn max_concurrency(&self) -> usize {
        self.max_concurrency
    }

    /// Fetches the latest persisted operation row.
    pub fn operation(&self, id: i64) -> Result<Option<Operation>, ScasOpsError> {
        Ok(self.runner.operation(id)?)
    }

    /// Lists operations newest first, up to `limit`.
    pub fn list_operations(&self, limit: usize) -> Result<Vec<Operation>, ScasOpsError> {
        Ok(self.control.list_operations(limit)?)
    }

    /// Lists events linked to an operation, oldest first.
    pub fn events_for_operation(
        &self,
        operation_id: i64,
        limit: usize,
    ) -> Result<Vec<Event>, ScasOpsError> {
        Ok(self.runner.events().for_operation(operation_id, limit)?)
    }

    /// Lists events after `after_id`, oldest first.
    pub fn list_events_after(
        &self,
        after_id: i64,
        limit: usize,
    ) -> Result<Vec<Event>, ScasOpsError> {
        Ok(self.control.list_events_after(after_id, limit)?)
    }

    /// Waits up to `timeout` for an operation to reach a terminal status.
    pub fn wait(
        &self,
        operation_id: i64,
        timeout: Duration,
    ) -> Result<Option<Operation>, ScasOpsError> {
        Ok(self.runner.wait(operation_id, timeout)?)
    }

    /// Reconciles orphaned active operations (startup does this
    /// automatically; exposed for explicit re-runs/tests).
    pub fn reconcile_startup(&self) -> Result<Vec<Operation>, ScasOpsError> {
        Ok(self.runner.reconcile_startup()?)
    }

    /// Stops accepting submissions, drains queued jobs and joins workers.
    pub fn shutdown(&self) {
        self.runner.shutdown();
    }

    fn submit_scas_operation<F>(
        &self,
        kind: &'static str,
        resource: &'static str,
        event_prefix: &'static str,
        params: &serde_json::Value,
        requested_by: Option<&str>,
        work: F,
    ) -> Result<SubmitOutcome, ScasOpsError>
    where
        F: FnOnce() -> Result<CompletedOperation, ScasOpsError> + Send + 'static,
    {
        let params_json = serde_json::to_string(params)?;
        let control = self.control.clone();
        let update_log_path = self.paths.update_log_path.clone();
        let slot = Arc::new((Mutex::new(None::<i64>), Condvar::new()));
        let slot_task = Arc::clone(&slot);
        let submitted = self.runner.submit(
            kind,
            Some(resource),
            Some(&params_json),
            requested_by,
            move || {
                let operation_id = wait_for_operation_id(&slot_task);
                let completed = match work() {
                    Ok(completed) => completed,
                    Err(error) => {
                        let message = error.to_string();
                        let log =
                            OperationLog::new(LogLevel::Error, format!("{kind} failed: {message}"));
                        let _ = append_operation_logs(&update_log_path, std::slice::from_ref(&log));
                        let event = NewEvent::new(
                            format!("{event_prefix}.failed"),
                            SCAS_SOURCE,
                            Severity::Error,
                            serde_json::json!({
                                "operation_id": operation_id,
                                "kind": kind,
                                "status": "failed",
                                "error": message,
                            }),
                        )
                        .with_key(resource)
                        .with_operation_id(operation_id);
                        let _ = control.append_event(&event);
                        return Err(message);
                    }
                };
                if let Err(error) = append_operation_logs(&update_log_path, &completed.logs) {
                    let message = format!("failed to append SCAS update log: {error}");
                    let event = NewEvent::new(
                        format!("{event_prefix}.failed"),
                        SCAS_SOURCE,
                        Severity::Error,
                        serde_json::json!({
                            "operation_id": operation_id,
                            "kind": kind,
                            "status": "failed",
                            "error": message,
                        }),
                    )
                    .with_key(resource)
                    .with_operation_id(operation_id);
                    let _ = control.append_event(&event);
                    return Err(message);
                }
                let mut payload = completed.event_payload;
                match payload.as_object_mut() {
                    Some(object) => {
                        object.insert(
                            "operation_id".to_owned(),
                            serde_json::Value::from(operation_id),
                        );
                    }
                    None => {
                        payload = serde_json::json!({
                            "operation_id": operation_id,
                            "summary": payload,
                        });
                    }
                }
                for record in &completed.new_documents {
                    let document_event = new_document_event(record, operation_id);
                    if let Err(error) = control.append_event(&document_event) {
                        let message = format!("failed to record SCAS new document event: {error}");
                        let failed = NewEvent::new(
                            format!("{event_prefix}.failed"),
                            SCAS_SOURCE,
                            Severity::Error,
                            serde_json::json!({
                                "operation_id": operation_id,
                                "kind": kind,
                                "status": "failed",
                                "error": message,
                            }),
                        )
                        .with_key(resource)
                        .with_operation_id(operation_id);
                        let _ = control.append_event(&failed);
                        return Err(message);
                    }
                }
                let event = NewEvent::new(
                    format!("{event_prefix}.succeeded"),
                    SCAS_SOURCE,
                    completed.severity,
                    payload,
                )
                .with_key(resource)
                .with_operation_id(operation_id);
                if let Err(error) = control.append_event(&event) {
                    return Err(format!("failed to record SCAS operation event: {error}"));
                }
                Ok(Some(completed.result_json))
            },
        );
        match submitted {
            Ok(SubmitOutcome::Accepted(operation)) => {
                let (lock, cv) = &*slot;
                let mut guard = lock.lock().unwrap_or_else(|poison| poison.into_inner());
                *guard = Some(operation.id);
                cv.notify_all();
                drop(guard);
                Ok(SubmitOutcome::Accepted(operation))
            }
            Ok(SubmitOutcome::Busy { resource, existing }) => {
                Ok(SubmitOutcome::Busy { resource, existing })
            }
            Err(error) => Err(ScasOpsError::Task(error)),
        }
    }

    /// Submits a NESAS report operation against this runtime's database.
    pub fn submit_report(
        &self,
        options: ReportRunOptions,
        requested_by: Option<&str>,
    ) -> Result<SubmitOutcome, ScasOpsError> {
        let db_path = self.paths.database_path.clone();
        let params = serde_json::json!({
            "db_path": db_path,
            "out": options.out_path,
            "json": options.json_path,
            "check_latest": options.check_latest,
        });
        let db_for_work = db_path;
        self.submit_scas_operation(
            OP_REPORT,
            SCAS_DATABASE_RESOURCE,
            "scas.report",
            &params,
            requested_by,
            move || {
                let outcome = run_report(&db_for_work, &options)?;
                let result_json = serde_json::to_string(&outcome)?;
                let event_payload = serde_json::json!({
                    "markdown_path": outcome.markdown_path,
                    "json_path": outcome.json_path,
                    "ais_version": outcome.ais_version,
                    "spec_count": outcome.spec_count,
                    "refinement_count": outcome.refinement_count,
                    "verdict_counts": outcome.verdict_counts,
                    "warning_count": outcome.warning_count,
                });
                let severity = severity_for_logs(&outcome.logs);
                Ok(CompletedOperation {
                    result_json,
                    event_payload,
                    severity,
                    logs: outcome.logs,
                    new_documents: Vec::new(),
                })
            },
        )
    }

    /// Submits an AIS report update operation against this runtime's database.
    pub fn submit_ais_report_update(
        &self,
        options: AisReportUpdateOptions,
        requested_by: Option<&str>,
    ) -> Result<SubmitOutcome, ScasOpsError> {
        let db_path = self.paths.database_path.clone();
        let params = serde_json::json!({
            "db_path": db_path,
            "ais_dir": options.ais_dir,
            "out_dir": options.out_dir,
            "download": options.download,
            "refresh_verzeichnisse": options.refresh_verzeichnisse,
            "check_latest": options.check_latest,
        });
        let db_for_work = db_path;
        self.submit_scas_operation(
            OP_AIS_REPORT_UPDATE,
            SCAS_DATABASE_RESOURCE,
            "scas.ais_report",
            &params,
            requested_by,
            move || {
                let outcome = ais_report_update(&db_for_work, &options)?;
                let result_json = serde_json::to_string(&outcome)?;
                let event_payload = serde_json::json!({
                    "markdown_path": outcome.markdown_path,
                    "json_path": outcome.json_path,
                    "ais_version": outcome.ais_version,
                    "refinement_count": outcome.refinement_count,
                    "verdict_counts": outcome.verdict_counts,
                    "warning_count": outcome.warning_count,
                    "download": outcome.download,
                });
                let severity = severity_for_logs(&outcome.logs);
                Ok(CompletedOperation {
                    result_json,
                    event_payload,
                    severity,
                    logs: outcome.logs,
                    new_documents: Vec::new(),
                })
            },
        )
    }

    /// Submits a ZIP ingestion operation (single archive or directory).
    pub fn submit_zip_ingest(
        &self,
        target: ZipIngestTarget,
        mut options: ZipRunOptions,
        requested_by: Option<&str>,
    ) -> Result<SubmitOutcome, ScasOpsError> {
        // The runtime owns update-log persistence; avoid double appends.
        options.update_log_path = None;
        let db_path = self.paths.database_path.clone();
        let target_params = match &target {
            ZipIngestTarget::Archive(path) => serde_json::json!({"archive": path}),
            ZipIngestTarget::Directory(path) => serde_json::json!({"directory": path}),
        };
        let params = serde_json::json!({
            "db_path": db_path,
            "target": target_params,
            "discover_soffice": options.discover_soffice,
        });
        let db_for_work = db_path;
        self.submit_scas_operation(
            OP_INGEST,
            SCAS_DATABASE_RESOURCE,
            "scas.ingest",
            &params,
            requested_by,
            move || {
                let outcome = match &target {
                    ZipIngestTarget::Archive(path) => run_zip_ingest(path, &db_for_work, &options)?,
                    ZipIngestTarget::Directory(path) => {
                        run_zip_ingest_dir(path, &db_for_work, &options)?
                    }
                };
                let result_json = serde_json::to_string(&outcome)?;
                let event_payload = serde_json::json!({
                    "db_path": outcome.db_path,
                    "processed": outcome.processed,
                    "succeeded": outcome.succeeded,
                    "failed": outcome.failed,
                });
                let new_documents = collect_new_documents(&outcome.results);
                let severity = severity_for_logs(&outcome.logs);
                Ok(CompletedOperation {
                    result_json,
                    event_payload,
                    severity,
                    logs: outcome.logs,
                    new_documents,
                })
            },
        )
    }

    /// Submits an ETSI NFV-SEC ingestion operation.
    pub fn submit_etsi_ingest(
        &self,
        mut options: EtsiRunOptions,
        requested_by: Option<&str>,
    ) -> Result<SubmitOutcome, ScasOpsError> {
        options.update_log_path = None;
        let db_path = self.paths.database_path.clone();
        let params = serde_json::json!({
            "db_path": db_path,
            "specs": options.specs,
            "latest_only": options.latest_only,
            "cache_dir": options.cache_dir,
        });
        let db_for_work = db_path;
        self.submit_scas_operation(
            OP_ETSI,
            SCAS_DATABASE_RESOURCE,
            "scas.etsi",
            &params,
            requested_by,
            move || {
                let outcome = run_etsi_ingest(&db_for_work, &options)?;
                let result_json = serde_json::to_string(&outcome)?;
                let event_payload = serde_json::json!({
                    "specs": outcome.specs,
                    "new_tests": outcome.new_tests,
                    "editions_ingested": outcome.editions_ingested,
                    "editions_failed": outcome.editions_failed,
                    "editions_missing_pdf": outcome.editions_missing_pdf,
                    "warning_count": outcome.warnings.len(),
                    "error_count": outcome.errors.len(),
                });
                let severity = severity_for_logs(&outcome.logs);
                Ok(CompletedOperation {
                    result_json,
                    event_payload,
                    severity,
                    logs: outcome.logs,
                    new_documents: Vec::new(),
                })
            },
        )
    }

    /// Submits the combined SCAS update pipeline.
    pub fn submit_update(
        &self,
        mut options: ScasUpdateOptions,
        requested_by: Option<&str>,
    ) -> Result<SubmitOutcome, ScasOpsError> {
        options.update_log_path = None;
        let db_path = self.paths.database_path.clone();
        let params = serde_json::json!({
            "db_path": db_path,
            "archive_dir": options.archive_dir,
            "list_path": options.list_path,
            "run_etsi": options.run_etsi,
            "etsi_specs": options.etsi_specs,
        });
        let db_for_work = db_path;
        self.submit_scas_operation(
            OP_UPDATE,
            SCAS_DATABASE_RESOURCE,
            "scas.update",
            &params,
            requested_by,
            move || {
                let outcome = run_scas_update(&db_for_work, &options)?;
                let result_json = serde_json::to_string(&outcome)?;
                let download_downloaded = outcome
                    .download
                    .as_ref()
                    .map(|download| download.downloaded)
                    .unwrap_or(0);
                let download_unchanged = outcome
                    .download
                    .as_ref()
                    .map(|download| download.unchanged)
                    .unwrap_or(0);
                let etsi_new_tests = outcome
                    .etsi
                    .as_ref()
                    .map(|etsi| etsi.new_tests)
                    .unwrap_or(0);
                let event_payload = serde_json::json!({
                    "db_path": outcome.db_path,
                    "backup_path": outcome.backup_path,
                    "doc_count": outcome.validation.doc_count,
                    "test_count": outcome.validation.test_count,
                    "test_to_doc_count": outcome.validation.test_to_doc_count,
                    "zip_processed": outcome.zip_processed,
                    "zip_succeeded": outcome.zip_succeeded,
                    "zip_failed": outcome.zip_failed,
                    "download_downloaded": download_downloaded,
                    "download_unchanged": download_unchanged,
                    "etsi_new_tests": etsi_new_tests,
                    "warning_count": outcome.warnings.len(),
                });
                let new_documents = collect_new_documents(&outcome.zips);
                let severity = severity_for_logs(&outcome.logs);
                Ok(CompletedOperation {
                    result_json,
                    event_payload,
                    severity,
                    logs: outcome.logs,
                    new_documents,
                })
            },
        )
    }
}

struct CompletedOperation {
    result_json: String,
    event_payload: serde_json::Value,
    severity: Severity,
    logs: Vec<OperationLog>,
    new_documents: Vec<NewDocumentRecord>,
}

/// Newly ingested SCAS document summary used to emit `scas.new_document`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct NewDocumentRecord {
    doc_id: String,
    doc_number: Option<String>,
    version: Option<String>,
    archive: Option<String>,
    archive_stem: Option<String>,
}

impl NewDocumentRecord {
    fn subject(&self) -> String {
        self.doc_number
            .clone()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| self.doc_id.clone())
    }

    fn detail(&self) -> String {
        let mut parts = Vec::new();
        if let Some(stem) = self
            .archive_stem
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            parts.push(format!("archive {stem}"));
        } else if let Some(archive) = self.archive.as_deref() {
            if let Some(name) = Path::new(archive)
                .file_name()
                .and_then(|name| name.to_str())
            {
                if !name.is_empty() {
                    parts.push(format!("archive {name}"));
                }
            }
        }
        if let Some(version) = self.version.as_deref().filter(|value| !value.is_empty()) {
            parts.push(format!("version {version}"));
        }
        if parts.is_empty() {
            format!("Ingested SCAS document {}", self.doc_id)
        } else {
            format!(
                "Ingested SCAS document {} ({})",
                self.doc_id,
                parts.join(", ")
            )
        }
    }
}

fn non_empty_trimmed(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn collect_new_documents(zips: &[ZipIngestSummary]) -> Vec<NewDocumentRecord> {
    let mut records: BTreeMap<String, NewDocumentRecord> = BTreeMap::new();
    for zip in zips {
        if !zip.ok || zip.existing_doc {
            continue;
        }
        let Some(doc_id) = non_empty_trimmed(zip.doc_id.as_deref()) else {
            continue;
        };
        let archive = zip.archive.to_string_lossy().into_owned();
        let archive = (!archive.is_empty()).then_some(archive);
        records
            .entry(doc_id.clone())
            .or_insert_with(|| NewDocumentRecord {
                doc_id,
                doc_number: non_empty_trimmed(zip.doc_number.as_deref()),
                version: non_empty_trimmed(zip.version.as_deref()),
                archive,
                archive_stem: non_empty_trimmed(zip.archive_stem.as_deref()),
            });
    }
    records.into_values().collect()
}

fn new_document_event(record: &NewDocumentRecord, operation_id: i64) -> NewEvent {
    let subject = record.subject();
    let mut payload = serde_json::Map::new();
    payload.insert(
        "document".to_owned(),
        serde_json::Value::String(record.doc_id.clone()),
    );
    payload.insert("subject".to_owned(), serde_json::Value::String(subject));
    payload.insert(
        "title".to_owned(),
        serde_json::Value::String(format!("New SCAS document {}", record.doc_id)),
    );
    payload.insert(
        "detail".to_owned(),
        serde_json::Value::String(record.detail()),
    );
    if let Some(doc_number) = &record.doc_number {
        payload.insert(
            "doc_number".to_owned(),
            serde_json::Value::String(doc_number.clone()),
        );
    }
    if let Some(version) = &record.version {
        payload.insert(
            "version".to_owned(),
            serde_json::Value::String(version.clone()),
        );
    }
    if let Some(archive) = &record.archive {
        payload.insert(
            "archive".to_owned(),
            serde_json::Value::String(archive.clone()),
        );
    }
    payload.insert(
        "operation_id".to_owned(),
        serde_json::Value::from(operation_id),
    );
    NewEvent::new(
        "scas.new_document",
        SCAS_SOURCE,
        Severity::Info,
        serde_json::Value::Object(payload),
    )
    .with_key(format!("scas.new_document:{}", record.doc_id))
    .with_operation_id(operation_id)
}

fn severity_for_logs(logs: &[OperationLog]) -> Severity {
    if logs.iter().any(|log| log.level == LogLevel::Warn) {
        Severity::Warning
    } else {
        Severity::Info
    }
}

fn wait_for_operation_id(slot: &Arc<(Mutex<Option<i64>>, Condvar)>) -> i64 {
    let (lock, cv) = &**slot;
    let mut guard = lock.lock().unwrap_or_else(|poison| poison.into_inner());
    loop {
        if let Some(id) = *guard {
            return id;
        }
        guard = cv.wait(guard).unwrap_or_else(|poison| poison.into_inner());
    }
}

fn process_env_map() -> BTreeMap<String, String> {
    std::env::vars_os()
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .collect()
}

fn now_utc() -> DateTime<Utc> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = i64::try_from(duration.as_secs()).unwrap_or(i64::MAX);
    DateTime::<Utc>::from_timestamp(seconds, duration.subsec_nanos())
        .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).unwrap_or_default())
}
