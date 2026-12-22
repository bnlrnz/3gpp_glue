//! Transport configuration, retry policy and result types.

use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use chrono::{DateTime, Utc};

use super::error::TransportError;

/// Default timeout for connect/read/write and overall HTTP requests.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
/// Default maximum bytes accepted for one download (256 MiB).
pub const DEFAULT_MAX_DOWNLOAD_BYTES: u64 = 256 * 1024 * 1024;
/// Default maximum entries returned by one directory listing.
pub const DEFAULT_MAX_LISTING_ENTRIES: usize = 10_000;

/// Remote archive endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportEndpoint {
    /// Anonymous or explicitly authenticated FTP (plain, or explicit FTPS with
    /// `AUTH TLS` when `tls` is true).
    Ftp { host: String, port: u16, tls: bool },
    /// HTTP or HTTPS base URL (`https://` for real archives, `http://` for
    /// loopback fake servers/tests or explicitly configured local mirrors).
    Http { base_url: String },
}

/// Exponential backoff retry policy.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RetryPolicy {
    /// Total attempts including the first one; must be at least 1.
    pub max_attempts: u32,
    /// Delay before the second attempt.
    pub initial_delay: Duration,
    /// Upper bound for any single backoff delay.
    pub max_delay: Duration,
    /// Exponential multiplier; must be finite and at least 1.0.
    pub multiplier: f64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            initial_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(5),
            multiplier: 2.0,
        }
    }
}

impl RetryPolicy {
    /// Validate policy values.
    pub fn validate(&self) -> Result<(), TransportError> {
        if self.max_attempts < 1 {
            return Err(TransportError::Config(
                "retry.max_attempts must be at least 1".to_string(),
            ));
        }
        if !self.multiplier.is_finite() || self.multiplier < 1.0 {
            return Err(TransportError::Config(
                "retry.multiplier must be finite and at least 1.0".to_string(),
            ));
        }
        Ok(())
    }

    /// Delay after the given failed attempt number (1-based).
    ///
    /// `initial_delay * multiplier^(failed_attempt - 1)`, capped at
    /// `max_delay`. Never panics on huge attempt counts or multipliers.
    pub fn delay_after_failure(&self, failed_attempt: u32) -> Duration {
        if failed_attempt == 0 || self.initial_delay.is_zero() || self.max_delay.is_zero() {
            return Duration::ZERO;
        }
        let exponent = failed_attempt.saturating_sub(1).min(1024) as i32;
        let multiplier = self.multiplier.max(1.0);
        let delay = self.initial_delay.as_secs_f64() * multiplier.powi(exponent);
        let max = self.max_delay.as_secs_f64();
        if !delay.is_finite() || delay >= max {
            self.max_delay
        } else if delay <= 0.0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(delay.min(max))
        }
    }
}

/// Configuration for [`super::NativeTransport`].
///
/// `Debug` redacts the password and never prints credentials.
#[derive(Clone)]
pub struct TransportConfig {
    /// FTP host/port/TLS flag or HTTP(S) base URL.
    pub endpoint: TransportEndpoint,
    /// FTP username; `None` uses `"anonymous"`.
    pub username: Option<String>,
    /// FTP password; `None` uses `"anonymous@"` for the anonymous user and an
    /// empty password for other users. Ignored for HTTP(S).
    pub password: Option<String>,
    /// Connect/read/write/overall timeout.
    pub timeout: Duration,
    /// Maximum bytes accepted for a single download.
    pub max_download_bytes: u64,
    /// Maximum entries accepted from a single listing.
    pub max_listing_entries: usize,
    /// Retry/backoff policy for transient failures.
    pub retry: RetryPolicy,
    /// Optional metadata cache TTL. `None` disables caching.
    pub cache_ttl: Option<Duration>,
}

impl TransportConfig {
    /// Build a config with sensible defaults for `endpoint`.
    pub fn new(endpoint: TransportEndpoint) -> Self {
        Self {
            endpoint,
            username: None,
            password: None,
            timeout: DEFAULT_TIMEOUT,
            max_download_bytes: DEFAULT_MAX_DOWNLOAD_BYTES,
            max_listing_entries: DEFAULT_MAX_LISTING_ENTRIES,
            retry: RetryPolicy::default(),
            cache_ttl: None,
        }
    }
}

impl Default for TransportConfig {
    /// Defaults to anonymous FTP against `ftp.3gpp.org:21` with standard limits
    /// and retry/backoff; callers normally use [`TransportConfig::new`] with
    /// the desired endpoint.
    fn default() -> Self {
        Self::new(TransportEndpoint::Ftp {
            host: "ftp.3gpp.org".to_string(),
            port: 21,
            tls: false,
        })
    }
}

impl fmt::Debug for TransportConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TransportConfig")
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

/// Options controlling conditional and bounded downloads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadOptions {
    /// Always download and replace the destination, ignoring unchanged/hash
    /// skip checks. An expected hash is still verified after downloading.
    pub force: bool,
    /// When no expected hash is supplied, compare existing destination size and
    /// mtime against remote metadata and skip when unchanged. Defaults to true.
    pub skip_unchanged: bool,
    /// Expected SHA-256 hex digest. If the existing destination already hashes
    /// to this value, skip without any network request (unless `force`).
    pub expected_sha256: Option<String>,
    /// Optional per-call byte limit; the effective limit is the smaller of this
    /// and the transport config's `max_download_bytes`.
    pub max_bytes: Option<u64>,
}

impl Default for DownloadOptions {
    fn default() -> Self {
        Self {
            force: false,
            skip_unchanged: true,
            expected_sha256: None,
            max_bytes: None,
        }
    }
}

/// One directory entry from an FTP or HTTP listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEntry {
    /// Entry basename (no directory prefix).
    pub name: String,
    /// Size in bytes when the listing protocol provides it.
    pub size: Option<u64>,
    /// Modification time when the listing protocol provides it.
    pub modified: Option<DateTime<Utc>>,
    /// Directory marker (HTTP listing trailing slash; FTP listings are flat).
    pub is_dir: bool,
}

/// Remote file metadata discovered without downloading content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteMetadata {
    /// Remote size in bytes when supported by the server.
    pub size: Option<u64>,
    /// Remote modification time when supported by the server.
    pub modified: Option<DateTime<Utc>>,
}

/// Why a download was skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// Existing destination matched remote size (and mtime when known).
    Unchanged,
    /// Existing destination already matched the expected SHA-256 digest.
    HashMatch,
}

/// Result status of a download request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadStatus {
    /// Content was streamed to a temporary file, verified and atomically moved.
    Downloaded,
    /// Existing destination was already current; no remote content was fetched.
    Skipped { reason: SkipReason },
}

/// Outcome of a successful download request (including skipped downloads).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadOutcome {
    /// Final destination path.
    pub path: PathBuf,
    /// Whether content was downloaded or skipped.
    pub status: DownloadStatus,
    /// Final file size in bytes.
    pub size: u64,
    /// Lowercase SHA-256 hex digest of the final file content.
    pub sha256: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_backoff_multiplies_and_caps() {
        let policy = RetryPolicy {
            max_attempts: 5,
            initial_delay: Duration::from_millis(100),
            max_delay: Duration::from_millis(350),
            multiplier: 2.0,
        };
        assert_eq!(policy.delay_after_failure(0), Duration::ZERO);
        assert_eq!(policy.delay_after_failure(1), Duration::from_millis(100));
        assert_eq!(policy.delay_after_failure(2), Duration::from_millis(200));
        assert_eq!(policy.delay_after_failure(3), Duration::from_millis(350));
        assert_eq!(policy.delay_after_failure(100), Duration::from_millis(350));
    }

    #[test]
    fn retry_policy_validation_rejects_bad_values() {
        assert!(RetryPolicy {
            max_attempts: 0,
            ..RetryPolicy::default()
        }
        .validate()
        .is_err());
        assert!(RetryPolicy {
            multiplier: 0.5,
            ..RetryPolicy::default()
        }
        .validate()
        .is_err());
        assert!(RetryPolicy {
            multiplier: f64::NAN,
            ..RetryPolicy::default()
        }
        .validate()
        .is_err());
        assert!(RetryPolicy::default().validate().is_ok());
    }

    #[test]
    fn debug_redacts_password() {
        let mut config = TransportConfig::new(TransportEndpoint::Ftp {
            host: "ftp.example.test".to_string(),
            port: 21,
            tls: false,
        });
        config.username = Some("anon-user".to_string());
        config.password = Some("super-secret-password".to_string());
        let rendered = format!("{config:?}");
        assert!(!rendered.contains("super-secret-password"));
        assert!(rendered.contains("<redacted>"));
    }

    #[test]
    fn download_options_default_is_conditional() {
        let options = DownloadOptions::default();
        assert!(!options.force);
        assert!(options.skip_unchanged);
        assert!(options.expected_sha256.is_none());
        assert!(options.max_bytes.is_none());
    }

    #[test]
    fn transport_config_default_uses_sensible_limits() {
        let config = TransportConfig::default();
        assert_eq!(config.timeout, DEFAULT_TIMEOUT);
        assert_eq!(config.max_download_bytes, DEFAULT_MAX_DOWNLOAD_BYTES);
        assert_eq!(config.max_listing_entries, DEFAULT_MAX_LISTING_ENTRIES);
        assert_eq!(config.retry, RetryPolicy::default());
        assert!(config.cache_ttl.is_none());
        assert_eq!(config.username, None);
        assert_eq!(config.password, None);
    }
}
