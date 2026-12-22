//! Native synchronous archive transport implementing listing, metadata,
//! conditional atomic download, retries, bounds, caching and SHA-256.
//!
//! Downloads stream into a uniquely named `.glue-part-*` file in the
//! destination directory, enforce byte limits while writing, fsync, verify an
//! optional SHA-256 and only then atomically rename over the destination. A
//! failed attempt always removes its temporary file and leaves any existing
//! destination untouched. Missing destination parent directories are created.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};

use super::config::{
    DownloadOptions, DownloadOutcome, DownloadStatus, RemoteEntry, RemoteMetadata, RetryPolicy,
    SkipReason, TransportConfig, TransportEndpoint,
};
use super::error::TransportError;
use super::ftp::FtpBackend;
use super::hash::{is_valid_sha256_hex, sha256_hex_file, DataSink, LimitedHashWriter};
use super::http::HttpBackend;
use super::path::normalize_remote_path;

/// Maximum number of entries kept in the in-memory metadata cache.
pub const MAX_CACHE_ENTRIES: usize = 1024;
/// Allowed difference between local file mtime and remote mtime for the
/// unchanged skip check (FTP MDTM and HTTP Last-Modified have second
/// precision while local filesystem timestamps carry subsecond precision).
const MTIME_TOLERANCE_SECONDS: i64 = 1;

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

/// Object-safe remote archive transport.
pub trait RemoteTransport: Send + Sync {
    /// List entries directly inside `remote_dir` (absolute Unix-style path).
    fn list_dir(&self, remote_dir: &str) -> Result<Vec<RemoteEntry>, TransportError>;

    /// Read remote metadata. Unsupported metadata commands/headers yield
    /// `None` fields rather than an error; FTP reports a permanent 550 only
    /// when both SIZE and MDTM report the path missing.
    fn metadata(&self, remote_path: &str) -> Result<RemoteMetadata, TransportError>;

    /// Download `remote_path` to `dest`, skipping when unchanged or when the
    /// existing file matches `expected_sha256` (unless `force`), otherwise
    /// streaming to a temporary file, verifying and atomically replacing
    /// `dest`.
    fn download(
        &self,
        remote_path: &str,
        dest: &Path,
        options: &DownloadOptions,
    ) -> Result<DownloadOutcome, TransportError>;
}

enum Backend {
    Ftp(FtpBackend),
    Http(HttpBackend),
}

impl Backend {
    fn list_dir(
        &self,
        remote_dir: &str,
        max_entries: usize,
    ) -> Result<Vec<RemoteEntry>, TransportError> {
        match self {
            Self::Ftp(backend) => backend.list_dir(remote_dir, max_entries),
            Self::Http(backend) => backend.list_dir(remote_dir, max_entries),
        }
    }

    fn metadata(&self, remote_path: &str) -> Result<RemoteMetadata, TransportError> {
        match self {
            Self::Ftp(backend) => backend.metadata(remote_path),
            Self::Http(backend) => backend.metadata(remote_path),
        }
    }

    fn download_to(
        &self,
        remote_path: &str,
        sink: &mut dyn DataSink,
        limit: u64,
    ) -> Result<(), TransportError> {
        match self {
            Self::Ftp(backend) => backend.download_to(remote_path, sink, limit),
            Self::Http(backend) => backend.download_to(remote_path, sink, limit),
        }
    }
}

struct CachedMetadata {
    metadata: RemoteMetadata,
    expires_at: Instant,
    inserted_at: Instant,
}

/// Native FTP/FTPS or HTTP/HTTPS transport with retry, bounds and optional
/// metadata caching. Safe to share across threads.
pub struct NativeTransport {
    config: TransportConfig,
    backend: Backend,
    cache: Mutex<HashMap<String, CachedMetadata>>,
}

impl NativeTransport {
    /// Construct a native transport, validating configuration and endpoint.
    pub fn new(config: TransportConfig) -> Result<Self, TransportError> {
        if config.timeout.is_zero() {
            return Err(TransportError::Config(
                "timeout must be greater than zero".to_string(),
            ));
        }
        if config.max_download_bytes == 0 {
            return Err(TransportError::Config(
                "max_download_bytes must be greater than zero".to_string(),
            ));
        }
        if config.max_listing_entries == 0 {
            return Err(TransportError::Config(
                "max_listing_entries must be greater than zero".to_string(),
            ));
        }
        config.retry.validate()?;
        let backend = match &config.endpoint {
            TransportEndpoint::Ftp { host, port, tls } => Backend::Ftp(FtpBackend::new(
                host,
                *port,
                *tls,
                config.username.clone(),
                config.password.clone(),
                config.timeout,
            )?),
            TransportEndpoint::Http { base_url } => {
                Backend::Http(HttpBackend::new(base_url, config.timeout)?)
            }
        };
        Ok(Self {
            config,
            backend,
            cache: Mutex::new(HashMap::new()),
        })
    }

    /// Convenience constructor using default settings for `endpoint`.
    pub fn for_endpoint(endpoint: TransportEndpoint) -> Result<Self, TransportError> {
        Self::new(TransportConfig::new(endpoint))
    }

    fn cache_lock(&self) -> MutexGuard<'_, HashMap<String, CachedMetadata>> {
        self.cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn metadata_cached(&self, normalized_path: &str) -> Result<RemoteMetadata, TransportError> {
        if let Some(ttl) = self.config.cache_ttl {
            if !ttl.is_zero() {
                let now = Instant::now();
                let mut cache = self.cache_lock();
                if let Some(entry) = cache.get(normalized_path) {
                    if now < entry.expires_at {
                        return Ok(entry.metadata.clone());
                    }
                }
                cache.remove(normalized_path);
            }
        }

        let metadata = with_retry(&self.config.retry, || {
            self.backend.metadata(normalized_path)
        })?;

        if let Some(ttl) = self.config.cache_ttl {
            if !ttl.is_zero() {
                let now = Instant::now();
                if let Some(expires_at) = now.checked_add(ttl) {
                    let mut cache = self.cache_lock();
                    cache.retain(|_, entry| now < entry.expires_at);
                    if cache.len() >= MAX_CACHE_ENTRIES {
                        if let Some(oldest_key) = cache
                            .iter()
                            .min_by_key(|(_, entry)| entry.inserted_at)
                            .map(|(key, _)| key.clone())
                        {
                            cache.remove(&oldest_key);
                        }
                    }
                    cache.insert(
                        normalized_path.to_string(),
                        CachedMetadata {
                            metadata: metadata.clone(),
                            expires_at,
                            inserted_at: now,
                        },
                    );
                }
            }
        }
        Ok(metadata)
    }

    fn invalidate_metadata(&self, normalized_path: &str) {
        self.cache_lock().remove(normalized_path);
    }

    fn download_impl(
        &self,
        remote_path: &str,
        dest: &Path,
        options: &DownloadOptions,
    ) -> Result<DownloadOutcome, TransportError> {
        let path = normalize_remote_path(remote_path)?;
        let expected = match &options.expected_sha256 {
            Some(value) => {
                let trimmed = value.trim();
                if !is_valid_sha256_hex(trimmed) {
                    return Err(TransportError::InvalidOptions(
                        "expected_sha256 must be 64 hexadecimal characters".to_string(),
                    ));
                }
                Some(trimmed.to_ascii_lowercase())
            }
            None => None,
        };
        if dest.as_os_str().is_empty() || dest.file_name().is_none() {
            return Err(TransportError::InvalidDestination(format!(
                "destination {} has no file name",
                dest.display()
            )));
        }
        let existing = match fs::metadata(dest) {
            Ok(metadata) => {
                if metadata.is_dir() {
                    return Err(TransportError::InvalidDestination(format!(
                        "destination {} is a directory",
                        dest.display()
                    )));
                }
                Some(metadata)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(source) => {
                return Err(TransportError::from_io(
                    format!("reading destination metadata for {}", dest.display()),
                    source,
                ));
            }
        };

        if !options.force {
            if let Some(expected_hash) = &expected {
                if let Some(metadata) = &existing {
                    let actual = sha256_hex_file(dest)?;
                    if &actual == expected_hash {
                        return Ok(DownloadOutcome {
                            path: dest.to_path_buf(),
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
                    let remote = self.metadata_cached(&path)?;
                    if let Some(remote_size) = remote.size {
                        if remote_size == metadata.len() {
                            let mtime_matches = match remote.modified {
                                None => true,
                                Some(remote_modified) => match metadata.modified() {
                                    Ok(local_time) => {
                                        let local_modified: DateTime<Utc> = local_time.into();
                                        (local_modified - remote_modified).num_seconds().abs()
                                            <= MTIME_TOLERANCE_SECONDS
                                    }
                                    Err(_) => false,
                                },
                            };
                            if mtime_matches {
                                let actual = sha256_hex_file(dest)?;
                                return Ok(DownloadOutcome {
                                    path: dest.to_path_buf(),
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
            }
        }

        let limit = match options.max_bytes {
            Some(max_bytes) => self.config.max_download_bytes.min(max_bytes),
            None => self.config.max_download_bytes,
        };
        let parent = dest
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|source| {
            TransportError::from_io(format!("creating directory {}", parent.display()), source)
        })?;

        let outcome = with_retry(&self.config.retry, || {
            self.attempt_download(&path, dest, parent, expected.as_deref(), limit)
        })?;
        self.invalidate_metadata(&path);
        Ok(outcome)
    }

    fn attempt_download(
        &self,
        remote_path: &str,
        dest: &Path,
        parent: &Path,
        expected: Option<&str>,
        limit: u64,
    ) -> Result<DownloadOutcome, TransportError> {
        let (temp_path, mut file) = create_temp_file(parent)?;
        let mut guard = TempGuard {
            path: temp_path.clone(),
            keep: false,
        };

        let result = (|| -> Result<(u64, String), TransportError> {
            let (size, sha256) = {
                let mut writer =
                    LimitedHashWriter::new(&mut file, limit, format!("download of {remote_path}"));
                self.backend.download_to(remote_path, &mut writer, limit)?;
                writer.finish()
            };
            file.sync_all().map_err(|source| {
                TransportError::from_io(
                    format!("syncing download temp file for {}", dest.display()),
                    source,
                )
            })?;
            if let Some(expected_hash) = expected {
                if sha256 != expected_hash {
                    return Err(TransportError::HashMismatch {
                        path: remote_path.to_string(),
                        expected: expected_hash.to_string(),
                        actual: sha256.clone(),
                    });
                }
            }
            Ok((size, sha256))
        })();
        drop(file);
        let (size, sha256) = result?;

        fs::rename(&temp_path, dest).map_err(|source| {
            TransportError::from_io(format!("replacing destination {}", dest.display()), source)
        })?;
        guard.keep = true;
        Ok(DownloadOutcome {
            path: dest.to_path_buf(),
            status: DownloadStatus::Downloaded,
            size,
            sha256,
        })
    }
}

impl RemoteTransport for NativeTransport {
    fn list_dir(&self, remote_dir: &str) -> Result<Vec<RemoteEntry>, TransportError> {
        let path = normalize_remote_path(remote_dir)?;
        with_retry(&self.config.retry, || {
            self.backend
                .list_dir(&path, self.config.max_listing_entries)
        })
    }

    fn metadata(&self, remote_path: &str) -> Result<RemoteMetadata, TransportError> {
        let path = normalize_remote_path(remote_path)?;
        self.metadata_cached(&path)
    }

    fn download(
        &self,
        remote_path: &str,
        dest: &Path,
        options: &DownloadOptions,
    ) -> Result<DownloadOutcome, TransportError> {
        self.download_impl(remote_path, dest, options)
    }
}

fn with_retry<T>(
    policy: &RetryPolicy,
    mut operation: impl FnMut() -> Result<T, TransportError>,
) -> Result<T, TransportError> {
    let max_attempts = policy.max_attempts.max(1);
    let mut attempt: u32 = 1;
    loop {
        match operation() {
            Ok(value) => return Ok(value),
            Err(error) => {
                if attempt >= max_attempts || !error.is_retryable() {
                    return Err(error);
                }
                let delay = policy.delay_after_failure(attempt);
                if !delay.is_zero() {
                    std::thread::sleep(delay);
                }
                attempt += 1;
            }
        }
    }
}

fn create_temp_file(parent: &Path) -> Result<(PathBuf, File), TransportError> {
    for _ in 0..32 {
        let sequence = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let name = format!(".glue-part-{}-{sequence}-{nanos}", std::process::id());
        let path = parent.join(name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(source) if source.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(source) => {
                return Err(TransportError::from_io(
                    format!("creating temporary file in {}", parent.display()),
                    source,
                ));
            }
        }
    }
    Err(TransportError::Io {
        context: format!("creating temporary file in {}", parent.display()),
        source: io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate a unique temporary file name",
        ),
    })
}

struct TempGuard {
    path: PathBuf,
    keep: bool,
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_file(&self.path);
        }
    }
}
