//! Mirko meeting source transport adapter (S6-07).
//!
//! This module is the transport seam between the Mirko sync worker (S6-08/
//! S6-09) and the shared native FTP/FTPS/HTTPS transport in `glue-3gpp`. It
//! exposes [`MeetingTransport`] (object-safe and `Send + Sync`), maps legacy
//! `meeting.json` [`SourceSettings`](crate::config::SourceSettings) to a
//! [`MeetingTransportConfig`], wraps [`glue_3gpp::transport::NativeTransport`],
//! and provides a read-only local directory backend for offline/fake
//! deployments and tests.
//!
//! # lftp fallback boundary
//!
//! The native transport is the default. No shell, subprocess or `lftp`
//! invocation is performed anywhere in this module. A fixed-argv lftp adapter
//! is intentionally deferred and only justified if the real-environment
//! connectivity gate (`M-network`) proves the native FTP implementation
//! incompatible with the deployed archive server. The [`MeetingTransport`]
//! trait is the adapter boundary where such a fallback would plug in later
//! without changing sync orchestration.
//!
//! # Source kinds and protocols
//!
//! * `local` — read-only local directory backend rooted at `source.base_path`
//!   (which must be an absolute filesystem path). Remote-style relative
//!   Mirko paths (`Inbox/Drafts`, `""` for the root) are confined under that
//!   root: traversal is rejected, symlinks escaping the root are rejected,
//!   listings/directories skip symlinks and special files, downloads only read
//!   regular files, and download/listing sizes are bounded.
//! * `remote` and `public` — native transport over the configured endpoint.
//!   Legacy Mirko never branched transport behavior on `kind` (it only used
//!   `kind` as the `sync_state` key), so `public` is deliberately handled
//!   exactly like `remote`; credentials are only sent when explicitly
//!   configured. The original `kind` is preserved in
//!   [`MeetingTransportConfig::source_kind`] and returned by
//!   [`MeetingTransport::source_kind`].
//! * `protocol = "ftp"` maps to [`TransportEndpoint::Ftp`] with `tls = false`
//!   for `source.tls = "none"` and `tls = true` for `"explicit"`.
//! * `protocol = "ftps"` maps to explicit FTPS (`tls = true`) for both
//!   `"none"` and `"explicit"`, matching legacy lftp where `ftps` always
//!   forced TLS. `"implicit"` cannot be represented by the shared native
//!   transport (which implements explicit `AUTH TLS` only), so it is rejected
//!   with a typed error instead of silently downgrading to plain FTP.
//! * `protocol = "https"` maps to [`TransportEndpoint::Http`] with
//!   `https://host[:port]{base_path}`. HTTPS is always TLS regardless of the
//!   legacy `tls` field.
//!
//! Base paths are normalized to a leading `/` with redundant `/`/`.` segments
//! and trailing slashes removed (root stays `/`). The endpoint identifier is
//! `SourceSettings::endpoint_id()` verbatim so `sync_state` keys stay
//! compatible with legacy Mirko.
//!
//! # Remote paths, listing conversion and mtimes
//!
//! Meeting operations take legacy relative Mirko paths (`""` for the root,
//! `Inbox/Drafts`, backslashes normalized to `/`, leading `/`, `..` and
//! control characters rejected). For FTP the adapter joins the normalized
//! relative path onto the normalized base path before calling the
//! absolute-path `glue-3gpp` transport; for HTTP the `base_url` already
//! carries the normalized base path (which `glue-3gpp` treats as a URL path
//! prefix), so only the relative path is passed. Entries are reported with
//! endpoint id and normalized relative directory path.
//!
//! [`MeetingListingEntry::from_remote_entry`] converts a shared
//! [`RemoteEntry`] into a [`MeetingListingEntry`] (`name`, optional `size`,
//! optional legacy mtime string, `is_dir`). Unsafe basenames (legacy
//! `is_safe_remote_name`: empty, `.`/`..`, leading `-`, separators, control
//! characters) are rejected with a typed error. The mtime string is formatted
//! in UTC as `%Y-%m-%dT%H:%M:%S` (`YYYY-MM-DDTHH:MM:SS`), matching legacy
//! `MDTM` precision. The manifest diff treats a timestamp whose seconds are
//! `00` as minute precision, so LIST/minute timestamps and second-precision
//! timestamps both round-trip through the existing precision rules in
//! [`crate::manifest`]. `None` stays `None`.
//!
//! [`MeetingTransport::list_manifest_entries`] and
//! [`remote_entry_to_manifest_listing`] apply the manifest-facing conversion:
//! directories are skipped (`Ok(None)` / omitted) and files become
//! [`crate::manifest::RemoteListingEntry`] values. (`endpoint_id` and `path`
//! are carried by [`MeetingListingEntry`]; `RemoteListingEntry` itself has no
//! such columns because the manifest store scopes by endpoint/path.)
//!
//! # Secrets
//!
//! Passwords are resolved from `source.password`, `source.password_env`, or an
//! explicitly supplied override at construction time (matching legacy
//! `LftpFtpClient`). An unresolved `password_env` is a typed configuration
//! error. [`MeetingTransportConfig`], [`NativeMeetingTransport`] and
//! [`MeetingTransportError`] never include passwords in `Debug` or error
//! messages. Construction performs no network I/O.

use std::fmt;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use thiserror::Error;

use glue_3gpp::transport::{
    NativeTransport, RemoteTransport, TransportConfig, TransportEndpoint,
    DEFAULT_MAX_DOWNLOAD_BYTES, DEFAULT_MAX_LISTING_ENTRIES, DEFAULT_TIMEOUT,
};

pub use glue_3gpp::transport::{
    DownloadOptions, DownloadOutcome, DownloadStatus, RemoteEntry, RemoteMetadata, RetryPolicy,
    SkipReason, TransportError,
};

use crate::config::{ConfigError, SourceSettings};
use crate::manifest::{is_safe_remote_name, normalize_remote_path, RemoteListingEntry};

/// Legacy mtime format emitted for precise/precision-aware listings.
const MTIME_FORMAT: &str = "%Y-%m-%dT%H:%M:%S";
/// Tolerance for local skip-unchanged mtime comparisons (seconds).
const LOCAL_MTIME_TOLERANCE_SECONDS: i64 = 1;
const TEMP_PREFIX: &str = ".glue-meetings-local-part";

static NEXT_LOCAL_TEMP_ID: AtomicU64 = AtomicU64::new(0);

/// Typed errors from the Mirko meeting transport adapter.
///
/// Wraps shared [`TransportError`], meeting config errors and local I/O
/// failures. Messages never contain passwords or credential-bearing URLs.
#[derive(Debug, Error)]
pub enum MeetingTransportError {
    /// `meeting.json` source configuration resolution failure (for example a
    /// missing `password_env` variable).
    #[error(transparent)]
    Config(#[from] ConfigError),

    /// Error from the shared native FTP/FTPS/HTTPS transport.
    #[error(transparent)]
    Transport(#[from] TransportError),

    /// Invalid/unusable source settings or endpoint mapping.
    #[error("invalid meeting source: {0}")]
    InvalidSource(String),

    /// Source configuration cannot be represented without a security downgrade
    /// or unsupported protocol feature.
    #[error("unsupported meeting source configuration: {0}")]
    UnsupportedSource(String),

    /// Relative meeting remote path failed legacy normalization/validation.
    #[error("invalid remote path {path:?}")]
    InvalidRemotePath { path: String },

    /// Listing entry basename failed legacy safety validation.
    #[error("invalid remote entry name {name:?}")]
    InvalidRemoteName { name: String },

    /// Remote entry size did not fit in legacy `i64` sizes.
    #[error("remote entry size for {name:?} does not fit in i64")]
    EntrySizeOverflow { name: String },

    /// A local/remote path escaped the configured local source root.
    #[error("path escapes local source base directory: {path:?}")]
    PathEscape { path: String },

    /// A local source/lookup path was not found.
    #[error("local path not found: {path:?}")]
    NotFound { path: String },

    /// A local listing path was not a directory.
    #[error("local path is not a directory: {path:?}")]
    NotDirectory { path: String },

    /// Local source downloads/listings only accept regular files/directories,
    /// never symlinks or special files.
    #[error("local source path is not a regular file: {path:?}")]
    NotRegularFile { path: String },

    /// Local filesystem I/O error (excluding not-found cases above).
    #[error("local I/O error during {context}: {source}")]
    LocalIo {
        context: String,
        #[source]
        source: io::Error,
    },
}

impl MeetingTransportError {
    /// Whether retrying the operation may plausibly succeed.
    ///
    /// Only wrapped shared-transport transient errors are retryable; config,
    /// path, local safety and local I/O errors are not automatically retried by
    /// the sync worker.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Transport(error) => error.is_retryable(),
            _ => false,
        }
    }
}

/// Format a remote modification timestamp in legacy Mirko shape.
///
/// The UTC second-precision form is `YYYY-MM-DDTHH:MM:SS`. When seconds are
/// `00` the manifest precision rules treat the value as minute precision.
pub fn format_remote_mtime(timestamp: DateTime<Utc>) -> String {
    timestamp.format(MTIME_FORMAT).to_string()
}

/// One meeting source listing entry.
///
/// Unlike [`RemoteListingEntry`], this carries the endpoint identifier and the
/// normalized relative directory path so sync code and tests can observe the
/// transport's scoping. Convert to the manifest shape with
/// [`Self::into_manifest_entry`] / [`Self::to_manifest_entry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeetingListingEntry {
    /// Stable endpoint identifier (`SourceSettings::endpoint_id()`).
    pub endpoint_id: String,
    /// Normalized relative directory path (`""` for the endpoint root).
    pub path: String,
    /// Entry basename.
    pub name: String,
    /// Size in bytes when known.
    pub size: Option<i64>,
    /// Legacy `%Y-%m-%dT%H:%M:%S` UTC mtime string when known.
    pub mtime: Option<String>,
    /// Directory marker.
    pub is_dir: bool,
    /// Symlink marker (always false for the native/local adapters).
    pub is_symlink: bool,
    /// Raw listing line if a backend provided one.
    pub raw: String,
}

impl MeetingListingEntry {
    /// Convert a shared transport [`RemoteEntry`] scoped to `endpoint_id` and
    /// relative `path`.
    ///
    /// * `path` is normalized with legacy [`normalize_remote_path`] rules.
    /// * unsafe basenames are rejected with
    ///   [`MeetingTransportError::InvalidRemoteName`].
    /// * directories are preserved with `is_dir = true`; callers producing
    ///   manifest listings filter them with
    ///   [`remote_entry_to_manifest_listing`].
    pub fn from_remote_entry(
        endpoint_id: impl Into<String>,
        path: &str,
        entry: RemoteEntry,
    ) -> Result<Self, MeetingTransportError> {
        let normalized_path =
            normalize_remote_path(path).map_err(|_| MeetingTransportError::InvalidRemotePath {
                path: path.to_owned(),
            })?;
        if !is_safe_remote_name(&entry.name) {
            return Err(MeetingTransportError::InvalidRemoteName { name: entry.name });
        }
        let size = match entry.size {
            Some(value) => Some(i64::try_from(value).map_err(|_| {
                MeetingTransportError::EntrySizeOverflow {
                    name: entry.name.clone(),
                }
            })?),
            None => None,
        };
        let mtime = entry.modified.map(format_remote_mtime);
        Ok(Self {
            endpoint_id: endpoint_id.into(),
            path: normalized_path,
            name: entry.name,
            size,
            mtime,
            is_dir: entry.is_dir,
            is_symlink: false,
            raw: String::new(),
        })
    }

    /// Borrow this entry as a manifest [`RemoteListingEntry`].
    pub fn to_manifest_entry(&self) -> RemoteListingEntry {
        RemoteListingEntry {
            name: self.name.clone(),
            size: self.size,
            mtime: self.mtime.clone(),
            is_dir: self.is_dir,
            is_symlink: self.is_symlink,
            raw: self.raw.clone(),
        }
    }

    /// Consume this entry into a manifest [`RemoteListingEntry`].
    pub fn into_manifest_entry(self) -> RemoteListingEntry {
        RemoteListingEntry {
            name: self.name,
            size: self.size,
            mtime: self.mtime,
            is_dir: self.is_dir,
            is_symlink: self.is_symlink,
            raw: self.raw,
        }
    }
}

impl From<MeetingListingEntry> for RemoteListingEntry {
    fn from(entry: MeetingListingEntry) -> Self {
        entry.into_manifest_entry()
    }
}

/// Convert one shared entry into a meeting listing entry.
pub fn remote_entry_to_listing(
    endpoint_id: &str,
    path: &str,
    entry: RemoteEntry,
) -> Result<MeetingListingEntry, MeetingTransportError> {
    MeetingListingEntry::from_remote_entry(endpoint_id, path, entry)
}

/// Convert one shared entry into a manifest listing entry, skipping directories.
///
/// Unsafe basenames, invalid paths and size overflows are rejected with typed
/// errors; directories return `Ok(None)`.
pub fn remote_entry_to_manifest_listing(
    endpoint_id: &str,
    path: &str,
    entry: RemoteEntry,
) -> Result<Option<RemoteListingEntry>, MeetingTransportError> {
    let listing = MeetingListingEntry::from_remote_entry(endpoint_id, path, entry)?;
    if listing.is_dir {
        Ok(None)
    } else {
        Ok(Some(listing.into_manifest_entry()))
    }
}

/// Endpoint variant for a meeting source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MeetingEndpoint {
    /// Read-only local directory rooted at this path.
    Local { root: PathBuf },
    /// FTP or explicit FTPS endpoint.
    Ftp { host: String, port: u16, tls: bool },
    /// HTTP(S) base URL endpoint.
    Http { base_url: String },
}

impl MeetingEndpoint {
    /// Shared `glue-3gpp` endpoint for network backends (`None` for local).
    pub fn transport_endpoint(&self) -> Option<TransportEndpoint> {
        match self {
            Self::Local { .. } => None,
            Self::Ftp { host, port, tls } => Some(TransportEndpoint::Ftp {
                host: host.clone(),
                port: *port,
                tls: *tls,
            }),
            Self::Http { base_url } => Some(TransportEndpoint::Http {
                base_url: base_url.clone(),
            }),
        }
    }
}

/// Resolved meeting transport configuration mapped from [`SourceSettings`].
///
/// `Debug` redacts the resolved password. No network connection is made while
/// building this configuration.
#[derive(Clone)]
pub struct MeetingTransportConfig {
    /// Legacy source kind (`local`, `remote`, `public`).
    pub source_kind: String,
    /// Stable endpoint identifier (`SourceSettings::endpoint_id()`).
    pub endpoint_id: String,
    /// Normalized base path (`/`-rooted for remote, absolute filesystem path
    /// for local).
    pub base_path: String,
    /// Mapped endpoint.
    pub endpoint: MeetingEndpoint,
    /// FTP username, if configured.
    pub username: Option<String>,
    password: Option<String>,
    /// Connect/read/write/overall timeout (shared default 30s unless overridden).
    pub timeout: Duration,
    /// Maximum bytes accepted for one download.
    pub max_download_bytes: u64,
    /// Maximum entries accepted from one listing.
    pub max_listing_entries: usize,
    /// Retry/backoff policy for transient native transport failures.
    pub retry: RetryPolicy,
    /// Optional metadata cache TTL (disabled by default).
    pub cache_ttl: Option<Duration>,
}

impl fmt::Debug for MeetingTransportConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MeetingTransportConfig")
            .field("source_kind", &self.source_kind)
            .field("endpoint_id", &self.endpoint_id)
            .field("base_path", &self.base_path)
            .field("endpoint", &self.endpoint)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("timeout", &self.timeout)
            .field("max_download_bytes", &self.max_download_bytes)
            .field("max_listing_entries", &self.max_listing_entries)
            .field("retry", &self.retry)
            .field("cache_ttl", &self.cache_ttl)
            .finish()
    }
}

impl MeetingTransportConfig {
    /// Map a [`SourceSettings`] into a meeting transport configuration.
    ///
    /// `password` overrides password resolution when supplied; otherwise the
    /// literal `source.password` or `source.password_env` (process
    /// environment) is resolved exactly like legacy `SourceSettings`.
    pub fn from_source(
        source: &SourceSettings,
        password: Option<&str>,
    ) -> Result<Self, MeetingTransportError> {
        let resolved = match password {
            Some(value) => Some(value.to_owned()),
            None => source.resolve_password_from_env()?,
        };
        Self::from_source_parts(source, resolved)
    }

    /// Map a [`SourceSettings`] using a caller-supplied environment lookup for
    /// `source.password_env` (tests and isolated deployments).
    pub fn from_source_with_env<F>(
        source: &SourceSettings,
        env: F,
    ) -> Result<Self, MeetingTransportError>
    where
        F: FnOnce(&str) -> Option<String>,
    {
        let resolved = source.resolve_password(env)?;
        Self::from_source_parts(source, resolved)
    }

    fn from_source_parts(
        source: &SourceSettings,
        resolved_password: Option<String>,
    ) -> Result<Self, MeetingTransportError> {
        let kind = source.kind.as_str();
        if !matches!(kind, "local" | "remote" | "public") {
            return Err(MeetingTransportError::InvalidSource(format!(
                "source.kind must be one of local, public, remote (got {:?})",
                source.kind
            )));
        }
        let defaults = |endpoint, base_path, username, password| MeetingTransportConfig {
            source_kind: source.kind.clone(),
            endpoint_id: source.endpoint_id(),
            base_path,
            endpoint,
            username,
            password,
            timeout: DEFAULT_TIMEOUT,
            max_download_bytes: DEFAULT_MAX_DOWNLOAD_BYTES,
            max_listing_entries: DEFAULT_MAX_LISTING_ENTRIES,
            retry: RetryPolicy::default(),
            cache_ttl: None,
        };

        if kind == "local" {
            let base_path = normalize_local_base_path(&source.base_path)?;
            let root = PathBuf::from(&base_path);
            // Credentials are irrelevant for a local read-only source; keep the
            // resolution check above for legacy parity but do not retain them.
            return Ok(defaults(
                MeetingEndpoint::Local { root },
                base_path,
                None,
                None,
            ));
        }

        if source.host.trim().is_empty() {
            return Err(MeetingTransportError::InvalidSource(
                "source.host must not be empty for remote sources".to_string(),
            ));
        }
        let base_path = normalize_remote_base_path(&source.base_path)?;
        let protocol = source.protocol.to_ascii_lowercase();
        let endpoint = match protocol.as_str() {
            "ftp" | "ftps" => {
                let host = source.host.trim().to_owned();
                let port = source.effective_port();
                let tls = match (protocol.as_str(), source.tls.as_str()) {
                    ("ftp", "none") => false,
                    ("ftp", "explicit") => true,
                    ("ftps", "none") | ("ftps", "explicit") => true,
                    (_, "implicit") => {
                        return Err(MeetingTransportError::UnsupportedSource(
                            "implicit FTPS is not supported by the native transport; \
                             use explicit FTPS (tls = \"explicit\")"
                                .to_string(),
                        ));
                    }
                    (_, other) => {
                        return Err(MeetingTransportError::InvalidSource(format!(
                            "source.tls must be one of explicit, implicit, none (got {other:?})"
                        )));
                    }
                };
                MeetingEndpoint::Ftp { host, port, tls }
            }
            "https" => {
                let host = source.host.trim();
                validate_http_host(host)?;
                let mut base_url = format!("https://{host}");
                if let Some(port) = source.port {
                    base_url.push_str(&format!(":{port}"));
                }
                base_url.push_str(&base_path);
                MeetingEndpoint::Http { base_url }
            }
            other => {
                return Err(MeetingTransportError::InvalidSource(format!(
                    "source.protocol must be one of ftp, ftps, https (got {other:?})"
                )));
            }
        };
        Ok(defaults(
            endpoint,
            base_path,
            source.username.clone(),
            resolved_password,
        ))
    }

    /// Build the shared native transport config for a network endpoint.
    fn native_transport_config(&self) -> Result<TransportConfig, MeetingTransportError> {
        let endpoint = self.endpoint.transport_endpoint().ok_or_else(|| {
            MeetingTransportError::InvalidSource(
                "local sources do not use the native network transport".to_string(),
            )
        })?;
        let mut config = TransportConfig::new(endpoint);
        config.username = self.username.clone();
        config.password = self.password.clone();
        config.timeout = self.timeout;
        config.max_download_bytes = self.max_download_bytes;
        config.max_listing_entries = self.max_listing_entries;
        config.retry = self.retry;
        config.cache_ttl = self.cache_ttl;
        Ok(config)
    }

    fn validate_common_limits(&self) -> Result<(), MeetingTransportError> {
        if self.timeout.is_zero() {
            return Err(
                TransportError::Config("timeout must be greater than zero".to_string()).into(),
            );
        }
        if self.max_download_bytes == 0 {
            return Err(TransportError::Config(
                "max_download_bytes must be greater than zero".to_string(),
            )
            .into());
        }
        if self.max_listing_entries == 0 {
            return Err(TransportError::Config(
                "max_listing_entries must be greater than zero".to_string(),
            )
            .into());
        }
        self.retry.validate()?;
        Ok(())
    }
}

fn normalize_local_base_path(base_path: &str) -> Result<String, MeetingTransportError> {
    if base_path.is_empty() {
        return Err(MeetingTransportError::InvalidSource(
            "source.base_path must not be empty for local sources".to_string(),
        ));
    }
    if base_path.chars().any(|ch| ch <= '\u{1f}' || ch == '\u{7f}') {
        return Err(MeetingTransportError::InvalidSource(
            "source.base_path must not contain control characters".to_string(),
        ));
    }
    if !base_path.starts_with('/') {
        return Err(MeetingTransportError::InvalidSource(
            "source.base_path must be an absolute path for local sources".to_string(),
        ));
    }
    if base_path.split('/').any(|part| part == "..") {
        return Err(MeetingTransportError::InvalidSource(
            "source.base_path must not contain '..'".to_string(),
        ));
    }
    Ok(base_path.to_owned())
}

fn normalize_remote_base_path(base_path: &str) -> Result<String, MeetingTransportError> {
    if base_path.is_empty() {
        return Err(MeetingTransportError::InvalidSource(
            "source.base_path must not be empty".to_string(),
        ));
    }
    if base_path.chars().any(|ch| ch <= '\u{1f}' || ch == '\u{7f}') {
        return Err(MeetingTransportError::InvalidSource(
            "source.base_path must not contain control characters".to_string(),
        ));
    }
    let text = base_path.replace('\\', "/");
    if text.contains('?') || text.contains('#') {
        return Err(MeetingTransportError::InvalidSource(
            "source.base_path must not contain '?' or '#'".to_string(),
        ));
    }
    let mut parts = Vec::new();
    for segment in text.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return Err(MeetingTransportError::InvalidSource(
                "source.base_path must not contain '..'".to_string(),
            ));
        }
        parts.push(segment);
    }
    if parts.is_empty() {
        Ok("/".to_string())
    } else {
        Ok(format!("/{}", parts.join("/")))
    }
}

fn validate_http_host(host: &str) -> Result<(), MeetingTransportError> {
    if host.is_empty()
        || host.chars().any(char::is_whitespace)
        || host.contains(['/', '\\', '@', '?', '#'])
    {
        return Err(MeetingTransportError::InvalidSource(format!(
            "invalid source.host {host:?} for HTTPS source"
        )));
    }
    Ok(())
}

fn normalize_meeting_path(remote_path: &str) -> Result<String, MeetingTransportError> {
    normalize_remote_path(remote_path).map_err(|_| MeetingTransportError::InvalidRemotePath {
        path: remote_path.to_owned(),
    })
}

fn join_remote_base_path(
    base_path: &str,
    relative_path: &str,
) -> Result<String, MeetingTransportError> {
    if relative_path.is_empty() {
        return Ok(base_path.to_owned());
    }
    let joined = if base_path == "/" {
        format!("/{relative_path}")
    } else {
        format!("{base_path}/{relative_path}")
    };
    glue_3gpp::transport::normalize_remote_path(&joined).map_err(|_| {
        MeetingTransportError::InvalidRemotePath {
            path: relative_path.to_owned(),
        }
    })
}

// ---------------------------------------------------------------------------
// Trait
// ---------------------------------------------------------------------------

/// Meeting source transport operations needed by the sync worker.
///
/// Paths are legacy Mirko relative paths (`""` for root). Listing entries
/// carry endpoint id/path and legacy mtime strings; downloads accept the shared
/// [`DownloadOptions`] and return the shared [`DownloadOutcome`].
pub trait MeetingTransport: Send + Sync {
    /// Stable endpoint identifier.
    fn endpoint_id(&self) -> &str;

    /// Legacy source kind (`local`, `remote`, `public`).
    fn source_kind(&self) -> &str;

    /// List entries in `remote_path` (directories included with `is_dir`).
    fn list_dir(
        &self,
        remote_path: &str,
    ) -> Result<Vec<MeetingListingEntry>, MeetingTransportError>;

    /// Read file (or directory) metadata without downloading content.
    fn metadata(&self, remote_path: &str) -> Result<RemoteMetadata, MeetingTransportError>;

    /// Download `remote_path` to `destination` honouring `options`.
    fn download(
        &self,
        remote_path: &str,
        destination: &Path,
        options: &DownloadOptions,
    ) -> Result<DownloadOutcome, MeetingTransportError>;

    /// List files for manifest diffing: directories are filtered out and each
    /// remaining entry is converted to [`RemoteListingEntry`].
    fn list_manifest_entries(
        &self,
        remote_path: &str,
    ) -> Result<Vec<RemoteListingEntry>, MeetingTransportError> {
        let mut entries = Vec::new();
        for entry in self.list_dir(remote_path)? {
            if !entry.is_dir {
                entries.push(entry.into_manifest_entry());
            }
        }
        Ok(entries)
    }
}

// ---------------------------------------------------------------------------
// Local backend
// ---------------------------------------------------------------------------

/// Read-only local directory transport rooted at a configured base path.
///
/// Used for `source.kind == "local"` (offline mirrors, fixtures and tests).
/// All paths are confined under the canonicalized root; symlink escapes and
/// traversal are rejected, listings skip symlinks/special files, and downloads
/// only read regular files with bounded size.
#[derive(Debug, Clone)]
pub struct LocalMeetingTransport {
    root: PathBuf,
    endpoint_id: String,
    max_download_bytes: u64,
    max_listing_entries: usize,
}

impl LocalMeetingTransport {
    /// Build a local transport with default limits.
    pub fn new(
        root: impl AsRef<Path>,
        endpoint_id: impl Into<String>,
    ) -> Result<Self, MeetingTransportError> {
        Self::with_limits(
            root,
            endpoint_id,
            DEFAULT_MAX_DOWNLOAD_BYTES,
            DEFAULT_MAX_LISTING_ENTRIES,
        )
    }

    /// Build a local transport with explicit download/listing bounds.
    pub fn with_limits(
        root: impl AsRef<Path>,
        endpoint_id: impl Into<String>,
        max_download_bytes: u64,
        max_listing_entries: usize,
    ) -> Result<Self, MeetingTransportError> {
        if max_download_bytes == 0 {
            return Err(TransportError::Config(
                "max_download_bytes must be greater than zero".to_string(),
            )
            .into());
        }
        if max_listing_entries == 0 {
            return Err(TransportError::Config(
                "max_listing_entries must be greater than zero".to_string(),
            )
            .into());
        }
        let root = root.as_ref();
        let canonical = fs::canonicalize(root).map_err(|source| {
            local_io(
                format!("resolving local source root {}", root.display()),
                root,
                source,
            )
        })?;
        let metadata = fs::metadata(&canonical).map_err(|source| {
            local_io(
                format!("reading local source root {}", canonical.display()),
                &canonical,
                source,
            )
        })?;
        if !metadata.is_dir() {
            return Err(MeetingTransportError::InvalidSource(format!(
                "local source base path {} is not a directory",
                root.display()
            )));
        }
        Ok(Self {
            root: canonical,
            endpoint_id: endpoint_id.into(),
            max_download_bytes,
            max_listing_entries,
        })
    }

    fn from_config(config: &MeetingTransportConfig) -> Result<Self, MeetingTransportError> {
        let MeetingEndpoint::Local { root } = &config.endpoint else {
            return Err(MeetingTransportError::InvalidSource(
                "meeting transport config is not local".to_string(),
            ));
        };
        Self::with_limits(
            root,
            &config.endpoint_id,
            config.max_download_bytes,
            config.max_listing_entries,
        )
    }

    /// Canonicalized root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn resolve_existing(
        &self,
        remote_path: &str,
    ) -> Result<(String, PathBuf), MeetingTransportError> {
        let normalized = normalize_meeting_path(remote_path)?;
        let candidate = if normalized.is_empty() {
            self.root.clone()
        } else {
            self.root.join(&normalized)
        };
        let symlink_metadata = fs::symlink_metadata(&candidate).map_err(|source| {
            local_io(
                format!("reading local path {normalized:?}"),
                &candidate,
                source,
            )
        })?;
        let canonical = fs::canonicalize(&candidate).map_err(|source| {
            local_io(
                format!("resolving local path {normalized:?}"),
                &candidate,
                source,
            )
        })?;
        if !canonical.starts_with(&self.root) {
            return Err(MeetingTransportError::PathEscape { path: normalized });
        }
        if symlink_metadata.file_type().is_symlink() {
            return Err(MeetingTransportError::NotRegularFile { path: normalized });
        }
        Ok((normalized, canonical))
    }

    fn list_local(
        &self,
        remote_path: &str,
    ) -> Result<Vec<MeetingListingEntry>, MeetingTransportError> {
        let (normalized, directory) = self.resolve_existing(remote_path)?;
        let metadata = fs::metadata(&directory).map_err(|source| {
            local_io(
                format!("reading local directory metadata {}", directory.display()),
                &directory,
                source,
            )
        })?;
        if !metadata.is_dir() {
            return Err(MeetingTransportError::NotDirectory { path: normalized });
        }
        let read_dir = fs::read_dir(&directory).map_err(|source| {
            local_io(
                format!("listing local directory {}", directory.display()),
                &directory,
                source,
            )
        })?;
        let mut entries = Vec::new();
        for item in read_dir {
            let item = item.map_err(|source| {
                local_io(
                    format!("reading entry in local directory {}", directory.display()),
                    &directory,
                    source,
                )
            })?;
            let file_name = item.file_name();
            let Some(name) = file_name.to_str() else {
                return Err(MeetingTransportError::InvalidRemoteName {
                    name: file_name.to_string_lossy().into_owned(),
                });
            };
            let path = item.path();
            let entry_meta = fs::symlink_metadata(&path).map_err(|source| {
                local_io(
                    format!("reading local entry metadata {}", path.display()),
                    &path,
                    source,
                )
            })?;
            let file_type = entry_meta.file_type();
            if file_type.is_symlink() || (!file_type.is_file() && !file_type.is_dir()) {
                continue;
            }
            if entries.len() >= self.max_listing_entries {
                return Err(TransportError::ListingTooLarge {
                    limit: self.max_listing_entries,
                }
                .into());
            }
            let is_dir = file_type.is_dir();
            let size = if is_dir { None } else { Some(entry_meta.len()) };
            let modified = entry_meta.modified().ok().map(DateTime::<Utc>::from);
            let remote_entry = RemoteEntry {
                name: name.to_owned(),
                size,
                modified,
                is_dir,
            };
            entries.push(MeetingListingEntry::from_remote_entry(
                &self.endpoint_id,
                &normalized,
                remote_entry,
            )?);
        }
        entries.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(entries)
    }

    fn metadata_local(&self, remote_path: &str) -> Result<RemoteMetadata, MeetingTransportError> {
        let (normalized, path) = self.resolve_existing(remote_path)?;
        let metadata = fs::metadata(&path).map_err(|source| {
            local_io(
                format!("reading local metadata for {normalized:?}"),
                &path,
                source,
            )
        })?;
        let modified = metadata.modified().ok().map(DateTime::<Utc>::from);
        Ok(RemoteMetadata {
            size: Some(metadata.len()),
            modified,
        })
    }

    fn download_local(
        &self,
        remote_path: &str,
        destination: &Path,
        options: &DownloadOptions,
    ) -> Result<DownloadOutcome, MeetingTransportError> {
        let expected = normalize_expected_sha256(options)?;
        let normalized = normalize_meeting_path(remote_path)?;
        if normalized.is_empty() {
            return Err(MeetingTransportError::InvalidRemotePath {
                path: remote_path.to_owned(),
            });
        }
        let (_, source_path) = self.resolve_existing(&normalized)?;
        let source_metadata = fs::metadata(&source_path).map_err(|source| {
            local_io(
                format!("reading local source metadata for {normalized:?}"),
                &source_path,
                source,
            )
        })?;
        if !source_metadata.is_file() {
            return Err(MeetingTransportError::NotRegularFile { path: normalized });
        }

        validate_destination(destination)?;
        let existing = match fs::metadata(destination) {
            Ok(metadata) => {
                if metadata.is_dir() {
                    return Err(TransportError::InvalidDestination(format!(
                        "destination {} is a directory",
                        destination.display()
                    ))
                    .into());
                }
                Some(metadata)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(source) => {
                return Err(local_io(
                    format!("reading destination metadata for {}", destination.display()),
                    destination,
                    source,
                ));
            }
        };

        if !options.force {
            if let Some(expected_hash) = &expected {
                if let Some(metadata) = &existing {
                    let actual = glue_3gpp::sha256_hex_file(destination)?;
                    if &actual == expected_hash {
                        return Ok(DownloadOutcome {
                            path: destination.to_path_buf(),
                            status: DownloadStatus::Skipped {
                                reason: SkipReason::HashMatch,
                            },
                            size: metadata.len(),
                            sha256: actual,
                        });
                    }
                }
            } else if options.skip_unchanged {
                if let Some(metadata) = &existing {
                    if metadata.len() == source_metadata.len()
                        && local_mtime_matches(&source_metadata, metadata)
                    {
                        let actual = glue_3gpp::sha256_hex_file(destination)?;
                        return Ok(DownloadOutcome {
                            path: destination.to_path_buf(),
                            status: DownloadStatus::Skipped {
                                reason: SkipReason::Unchanged,
                            },
                            size: metadata.len(),
                            sha256: actual,
                        });
                    }
                }
            }
        }

        let limit = match options.max_bytes {
            Some(max_bytes) => self.max_download_bytes.min(max_bytes),
            None => self.max_download_bytes,
        };
        if source_metadata.len() > limit {
            return Err(TransportError::TooLarge {
                limit,
                context: format!("local download of {normalized}"),
            }
            .into());
        }

        let parent = destination
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|source| {
            local_io(
                format!("creating destination directory {}", parent.display()),
                parent,
                source,
            )
        })?;

        let (temp_path, mut temp_file) = create_local_temp_file(parent)?;
        let mut guard = LocalTempGuard {
            path: temp_path.clone(),
            keep: false,
        };
        let result = (|| -> Result<(u64, String), MeetingTransportError> {
            let mut source_file = File::open(&source_path).map_err(|source| {
                local_io(
                    format!("opening local source file {normalized:?}"),
                    &source_path,
                    source,
                )
            })?;
            let mut hasher = Sha256::new();
            let mut total = 0u64;
            let mut buffer = [0u8; 64 * 1024];
            loop {
                let read = match source_file.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => read,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(source) => {
                        return Err(local_io(
                            format!("reading local source file {normalized:?}"),
                            &source_path,
                            source,
                        ));
                    }
                };
                total = total.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
                if total > limit {
                    return Err(TransportError::TooLarge {
                        limit,
                        context: format!("local download of {normalized}"),
                    }
                    .into());
                }
                temp_file.write_all(&buffer[..read]).map_err(|source| {
                    local_io(
                        format!("writing destination {}", destination.display()),
                        destination,
                        source,
                    )
                })?;
                hasher.update(&buffer[..read]);
            }
            temp_file.sync_all().map_err(|source| {
                local_io(
                    format!("syncing destination {}", destination.display()),
                    destination,
                    source,
                )
            })?;
            let sha256 = to_hex(&hasher.finalize());
            if let Some(expected_hash) = &expected {
                if &sha256 != expected_hash {
                    return Err(TransportError::HashMismatch {
                        path: normalized.clone(),
                        expected: expected_hash.clone(),
                        actual: sha256,
                    }
                    .into());
                }
            }
            Ok((total, sha256))
        })();
        drop(temp_file);
        let (size, sha256) = result?;
        fs::rename(&temp_path, destination).map_err(|source| {
            local_io(
                format!("replacing destination {}", destination.display()),
                destination,
                source,
            )
        })?;
        guard.keep = true;
        Ok(DownloadOutcome {
            path: destination.to_path_buf(),
            status: DownloadStatus::Downloaded,
            size,
            sha256,
        })
    }
}

impl MeetingTransport for LocalMeetingTransport {
    fn endpoint_id(&self) -> &str {
        &self.endpoint_id
    }

    fn source_kind(&self) -> &str {
        "local"
    }

    fn list_dir(
        &self,
        remote_path: &str,
    ) -> Result<Vec<MeetingListingEntry>, MeetingTransportError> {
        self.list_local(remote_path)
    }

    fn metadata(&self, remote_path: &str) -> Result<RemoteMetadata, MeetingTransportError> {
        self.metadata_local(remote_path)
    }

    fn download(
        &self,
        remote_path: &str,
        destination: &Path,
        options: &DownloadOptions,
    ) -> Result<DownloadOutcome, MeetingTransportError> {
        self.download_local(remote_path, destination, options)
    }
}

fn normalize_expected_sha256(
    options: &DownloadOptions,
) -> Result<Option<String>, MeetingTransportError> {
    match &options.expected_sha256 {
        Some(value) => {
            let trimmed = value.trim();
            if trimmed.len() == 64 && trimmed.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                Ok(Some(trimmed.to_ascii_lowercase()))
            } else {
                Err(TransportError::InvalidOptions(
                    "expected_sha256 must be 64 hexadecimal characters".to_string(),
                )
                .into())
            }
        }
        None => Ok(None),
    }
}

fn validate_destination(destination: &Path) -> Result<(), MeetingTransportError> {
    if destination.as_os_str().is_empty() || destination.file_name().is_none() {
        return Err(TransportError::InvalidDestination(format!(
            "destination {} has no file name",
            destination.display()
        ))
        .into());
    }
    Ok(())
}

fn local_mtime_matches(source: &Metadata, destination: &Metadata) -> bool {
    match (source.modified(), destination.modified()) {
        (Ok(source_time), Ok(destination_time)) => {
            let source_time: DateTime<Utc> = source_time.into();
            let destination_time: DateTime<Utc> = destination_time.into();
            (source_time - destination_time).num_seconds().abs() <= LOCAL_MTIME_TOLERANCE_SECONDS
        }
        _ => false,
    }
}

fn create_local_temp_file(parent: &Path) -> Result<(PathBuf, File), MeetingTransportError> {
    for _ in 0..32 {
        let sequence = NEXT_LOCAL_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let name = format!("{TEMP_PREFIX}-{}-{sequence}-{nanos}", std::process::id());
        let path = parent.join(name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(source) if source.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(source) => {
                return Err(local_io(
                    format!("creating temporary file in {}", parent.display()),
                    parent,
                    source,
                ));
            }
        }
    }
    Err(local_io(
        format!("creating temporary file in {}", parent.display()),
        parent,
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate a unique temporary file name",
        ),
    ))
}

struct LocalTempGuard {
    path: PathBuf,
    keep: bool,
}

impl Drop for LocalTempGuard {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(char::from(HEX[usize::from(byte >> 4)]));
        output.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    output
}

fn local_io(context: String, path: &Path, source: io::Error) -> MeetingTransportError {
    if source.kind() == io::ErrorKind::NotFound {
        MeetingTransportError::NotFound {
            path: path.display().to_string(),
        }
    } else {
        MeetingTransportError::LocalIo { context, source }
    }
}

// ---------------------------------------------------------------------------
// Native adapter
// ---------------------------------------------------------------------------

enum MeetingBackend {
    Remote(Box<NativeTransport>),
    Local(LocalMeetingTransport),
}

/// Native meeting transport wrapping `glue-3gpp` FTP/FTPS/HTTPS or the local
/// directory backend.
///
/// Construction validates configuration and endpoint syntax without opening
/// any socket; connections are made lazily per operation.
pub struct NativeMeetingTransport {
    config: MeetingTransportConfig,
    backend: MeetingBackend,
}

impl fmt::Debug for NativeMeetingTransport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NativeMeetingTransport")
            .field("config", &self.config)
            .finish()
    }
}

impl NativeMeetingTransport {
    /// Construct a native meeting transport from a mapped config.
    ///
    /// Performs no network I/O.
    pub fn new(config: MeetingTransportConfig) -> Result<Self, MeetingTransportError> {
        config.validate_common_limits()?;
        let backend = match &config.endpoint {
            MeetingEndpoint::Local { .. } => {
                MeetingBackend::Local(LocalMeetingTransport::from_config(&config)?)
            }
            MeetingEndpoint::Ftp { .. } | MeetingEndpoint::Http { .. } => {
                let native_config = config.native_transport_config()?;
                MeetingBackend::Remote(Box::new(NativeTransport::new(native_config)?))
            }
        };
        Ok(Self { config, backend })
    }

    /// Construct from legacy [`SourceSettings`], resolving literal or
    /// `password_env` credentials from the process environment.
    ///
    /// Performs no network I/O.
    pub fn from_source(source: &SourceSettings) -> Result<Self, MeetingTransportError> {
        let config = MeetingTransportConfig::from_source(source, None)?;
        Self::new(config)
    }

    /// Construct from legacy [`SourceSettings`] using a caller-provided
    /// environment lookup for `password_env` (tests/isolated callers).
    pub fn from_source_with_env<F>(
        source: &SourceSettings,
        env: F,
    ) -> Result<Self, MeetingTransportError>
    where
        F: FnOnce(&str) -> Option<String>,
    {
        let config = MeetingTransportConfig::from_source_with_env(source, env)?;
        Self::new(config)
    }

    /// Underlying resolved configuration (password redacted in `Debug`).
    pub fn config(&self) -> &MeetingTransportConfig {
        &self.config
    }

    /// Absolute/remote path passed to the shared transport.
    ///
    /// The FTP backend is rooted at the server root, so the normalized meeting
    /// base path is joined onto the relative path. The HTTP backend's
    /// `base_url` already contains the normalized base path (for example
    /// `https://host/Meetings_3GPP_SYNC/SA3`), and `glue-3gpp` treats the base
    /// URL path as a prefix, so only the relative path is passed.
    fn shared_transport_path(
        &self,
        normalized_relative: &str,
    ) -> Result<String, MeetingTransportError> {
        if matches!(self.config.endpoint, MeetingEndpoint::Http { .. }) {
            let absolute = if normalized_relative.is_empty() {
                "/".to_string()
            } else {
                format!("/{normalized_relative}")
            };
            glue_3gpp::transport::normalize_remote_path(&absolute).map_err(|_| {
                MeetingTransportError::InvalidRemotePath {
                    path: normalized_relative.to_owned(),
                }
            })
        } else {
            join_remote_base_path(&self.config.base_path, normalized_relative)
        }
    }

    /// List entries in `remote_path`.
    pub fn list_dir(
        &self,
        remote_path: &str,
    ) -> Result<Vec<MeetingListingEntry>, MeetingTransportError> {
        match &self.backend {
            MeetingBackend::Remote(transport) => {
                let normalized = normalize_meeting_path(remote_path)?;
                let shared_path = self.shared_transport_path(&normalized)?;
                let entries = transport.list_dir(&shared_path)?;
                let mut listings = Vec::with_capacity(entries.len());
                for entry in entries {
                    listings.push(MeetingListingEntry::from_remote_entry(
                        &self.config.endpoint_id,
                        &normalized,
                        entry,
                    )?);
                }
                Ok(listings)
            }
            MeetingBackend::Local(local) => local.list_local(remote_path),
        }
    }

    /// Read metadata for `remote_path`.
    pub fn metadata(&self, remote_path: &str) -> Result<RemoteMetadata, MeetingTransportError> {
        match &self.backend {
            MeetingBackend::Remote(transport) => {
                let normalized = normalize_meeting_path(remote_path)?;
                let shared_path = self.shared_transport_path(&normalized)?;
                Ok(transport.metadata(&shared_path)?)
            }
            MeetingBackend::Local(local) => local.metadata_local(remote_path),
        }
    }

    /// Download `remote_path` to `destination` honouring `options`.
    pub fn download(
        &self,
        remote_path: &str,
        destination: &Path,
        options: &DownloadOptions,
    ) -> Result<DownloadOutcome, MeetingTransportError> {
        match &self.backend {
            MeetingBackend::Remote(transport) => {
                let normalized = normalize_meeting_path(remote_path)?;
                if normalized.is_empty() {
                    return Err(MeetingTransportError::InvalidRemotePath {
                        path: remote_path.to_owned(),
                    });
                }
                let shared_path = self.shared_transport_path(&normalized)?;
                Ok(transport.download(&shared_path, destination, options)?)
            }
            MeetingBackend::Local(local) => local.download_local(remote_path, destination, options),
        }
    }
}

impl MeetingTransport for NativeMeetingTransport {
    fn endpoint_id(&self) -> &str {
        &self.config.endpoint_id
    }

    fn source_kind(&self) -> &str {
        &self.config.source_kind
    }

    fn list_dir(
        &self,
        remote_path: &str,
    ) -> Result<Vec<MeetingListingEntry>, MeetingTransportError> {
        NativeMeetingTransport::list_dir(self, remote_path)
    }

    fn metadata(&self, remote_path: &str) -> Result<RemoteMetadata, MeetingTransportError> {
        NativeMeetingTransport::metadata(self, remote_path)
    }

    fn download(
        &self,
        remote_path: &str,
        destination: &Path,
        options: &DownloadOptions,
    ) -> Result<DownloadOutcome, MeetingTransportError> {
        NativeMeetingTransport::download(self, remote_path, destination, options)
    }
}
