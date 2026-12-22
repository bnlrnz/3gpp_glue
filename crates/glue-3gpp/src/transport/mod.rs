//! Shared native remote archive transport for anonymous FTP/FTPS and HTTP(S).
//!
//! Provides directory listing, metadata discovery, conditional atomic
//! downloads with streaming SHA-256, exponential retry/backoff, bounded
//! sizes/timeouts/listing counts, optional metadata caching and strict remote
//! path validation. Concrete endpoints are validated and dispatched through
//! [`NativeTransport`]; callers depend on the object-safe [`RemoteTransport`]
//! trait.

mod config;
mod error;
mod ftp;
mod hash;
mod http;
mod native;
mod path;

pub use config::{
    DownloadOptions, DownloadOutcome, DownloadStatus, RemoteEntry, RemoteMetadata, RetryPolicy,
    SkipReason, TransportConfig, TransportEndpoint, DEFAULT_MAX_DOWNLOAD_BYTES,
    DEFAULT_MAX_LISTING_ENTRIES, DEFAULT_TIMEOUT,
};
pub use error::TransportError;
pub use hash::{sha256_hex_bytes, sha256_hex_file};
pub use native::{NativeTransport, RemoteTransport, MAX_CACHE_ENTRIES};
pub use path::{join_remote_path, normalize_remote_path, MAX_REMOTE_PATH_BYTES};
