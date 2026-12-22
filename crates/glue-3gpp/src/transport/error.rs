//! Typed errors for remote archive transports.
//!
//! Error messages never include credentials or URL userinfo. Retryability is a
//! property of the error kind: configuration, path, permanent protocol status,
//! limit and hash errors are never retried; network I/O, timeouts, transient
//! statuses and protocol hiccups are retried by the configured policy.

use std::io;

use thiserror::Error;

/// Error returned by transport operations.
#[derive(Debug, Error)]
pub enum TransportError {
    /// Invalid endpoint, credentials, limits, retry policy or TLS setup.
    #[error("transport configuration error: {0}")]
    Config(String),

    /// Remote path failed validation or normalization.
    #[error("invalid remote path: {0}")]
    InvalidPath(String),

    /// Download options are invalid (for example a malformed expected hash).
    #[error("invalid download options: {0}")]
    InvalidOptions(String),

    /// Local destination path is unusable (for example a directory or no name).
    #[error("invalid destination: {0}")]
    InvalidDestination(String),

    /// Local or network I/O failure.
    #[error("I/O error during {context}: {source}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },

    /// Connect, read or write exceeded the configured timeout.
    #[error("timeout during {context}")]
    Timeout { context: String },

    /// FTP/HTTP reply indicating a failure that will not improve by retrying.
    #[error("{protocol} permanent error (status {status:?}): {message}")]
    PermanentStatus {
        protocol: &'static str,
        status: Option<u16>,
        message: String,
    },

    /// FTP/HTTP reply indicating a temporary failure worth retrying.
    #[error("{protocol} transient error (status {status:?}): {message}")]
    TransientStatus {
        protocol: &'static str,
        status: Option<u16>,
        message: String,
    },

    /// A download or listing body exceeded a configured byte limit.
    #[error("{context} exceeds the limit of {limit} bytes")]
    TooLarge { limit: u64, context: String },

    /// A directory listing exceeded the configured entry limit.
    #[error("directory listing exceeds the limit of {limit} entries")]
    ListingTooLarge { limit: usize },

    /// Downloaded content did not match the expected SHA-256 digest.
    #[error("SHA-256 mismatch for {path}: expected {expected}, got {actual}")]
    HashMismatch {
        path: String,
        expected: String,
        actual: String,
    },

    /// Peer violated the FTP/HTTP protocol or sent malformed data.
    #[error("protocol error: {0}")]
    Protocol(String),
}

impl TransportError {
    /// True when repeating the operation with a fresh connection/request can
    /// plausibly succeed. Permanent statuses, limit errors, hash mismatches and
    /// configuration/path errors are never retried.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::Io { .. }
                | Self::Timeout { .. }
                | Self::TransientStatus { .. }
                | Self::Protocol(_)
        )
    }

    /// Build an I/O or timeout error from a `std::io::Error`, normalizing
    /// timeout kinds so tests and callers can distinguish them.
    pub(crate) fn from_io(context: impl Into<String>, source: io::Error) -> Self {
        if matches!(
            source.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        ) {
            Self::Timeout {
                context: context.into(),
            }
        } else {
            Self::Io {
                context: context.into(),
                source,
            }
        }
    }
}
