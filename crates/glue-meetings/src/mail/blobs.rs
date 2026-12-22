//! Content-addressed central mail blob storage (S7-14).
//!
//! Raw MIME bytes and decoded plain-text bodies are stored under
//! `<mail_store_dir>/blobs` using the shared content-addressed
//! [`crate::blobs::BlobStore`] (S6-04). Blob names are exactly the 64
//! lowercase hexadecimal SHA-256 digest of their content; writes are atomic
//! and deduplicated, and reads verify the digest before returning bytes.
//!
//! [`MailBlobStore::store_message_blobs`] is the central ingestion helper: it
//! writes raw MIME bytes and, when supplied, the body text, returning both
//! digests. Raw bytes must be non-empty. Corpus/runtime blobs are never
//! modified after publication; corruption or removal is detected by
//! [`MailBlobStore::check`], [`MailBlobStore::verify`] and the store-level
//! audit rather than silently repaired.
//!
//! Path containment is delegated entirely to [`BlobStore`]: digests are
//! validated as fixed-length lowercase hex, the blob root must be a real
//! directory (symlinks are rejected), and blob entries that are symlinks or
//! non-regular files are errors.

#![forbid(unsafe_code)]

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::blobs::{BlobError, BlobInfo, BlobStore, BLOB_CHUNK_SIZE};
use crate::mail::schema::MAIL_BLOBS_DIRNAME;

/// Result of storing the raw MIME and optional body blobs for one message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredMailBlobs {
    /// SHA-256 of the raw MIME bytes.
    pub raw_sha256: String,
    /// SHA-256 of the decoded body text bytes, when a body was supplied.
    pub body_sha256: Option<String>,
}

/// Status of one referenced blob on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlobStatus {
    /// Present as a regular file and its bytes match the digest.
    Present { size: u64 },
    /// No file exists at the digest path.
    Missing,
    /// A regular file exists but its bytes do not match the digest.
    Corrupt { size: u64 },
}

impl BlobStatus {
    /// Whether the blob is present and verified.
    pub fn is_present(self) -> bool {
        matches!(self, Self::Present { .. })
    }
}

/// Aggregate size/count of valid-named blob files under the blob root.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BlobDiskUsage {
    pub files: u64,
    pub bytes: u64,
}

/// Typed errors from central mail blob storage and verification.
#[derive(Debug, Error)]
pub enum MailBlobError {
    #[error(transparent)]
    Blob(#[from] BlobError),

    #[error("raw message bytes must not be empty")]
    EmptyRawMessage,

    #[error("expected raw SHA-256 {expected} does not match computed {actual}")]
    RawHashMismatch { expected: String, actual: String },

    #[error("expected body SHA-256 {expected} does not match computed {actual}")]
    BodyHashMismatch { expected: String, actual: String },

    #[error("failed to read blob {hash}: {source}")]
    Read {
        hash: String,
        #[source]
        source: io::Error,
    },
}

/// Computes the lowercase hexadecimal SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    finalize_hex(hasher)
}

fn finalize_hex(hasher: Sha256) -> String {
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Central mail blob store rooted at `<mail_store_dir>/blobs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailBlobStore {
    inner: BlobStore,
}

impl MailBlobStore {
    /// Creates a handle rooted at `blobs_root` without touching the filesystem.
    pub fn new(blobs_root: impl Into<PathBuf>) -> Self {
        Self {
            inner: BlobStore::new(blobs_root),
        }
    }

    /// Creates a handle for `<store_dir>/blobs`.
    pub fn for_store_dir(store_dir: impl AsRef<Path>) -> Self {
        Self::new(store_dir.as_ref().join(MAIL_BLOBS_DIRNAME))
    }

    /// Blob root directory.
    pub fn root(&self) -> &Path {
        self.inner.root()
    }

    /// Underlying [`BlobStore`] handle.
    pub fn inner(&self) -> &BlobStore {
        &self.inner
    }

    /// Validates `digest` and returns its contained path under the blob root.
    pub fn path_for(&self, digest: &str) -> Result<PathBuf, MailBlobError> {
        Ok(self.inner.path_for(digest)?)
    }

    /// Stores raw MIME bytes, deduplicating identical content.
    ///
    /// Empty raw bytes are rejected because an empty byte string cannot be a
    /// parsable MIME message.
    pub fn store_raw_bytes(&self, raw_bytes: &[u8]) -> Result<BlobInfo, MailBlobError> {
        if raw_bytes.is_empty() {
            return Err(MailBlobError::EmptyRawMessage);
        }
        Ok(self.inner.add_bytes(raw_bytes)?)
    }

    /// Stores decoded plain-text body bytes, deduplicating identical content.
    pub fn store_body_text(&self, body_text: &str) -> Result<BlobInfo, MailBlobError> {
        Ok(self.inner.add_bytes(body_text.as_bytes())?)
    }

    /// Stores raw MIME bytes and optional decoded body text content-addressed.
    ///
    /// The raw blob is published first, then the body blob (if supplied). Both
    /// are atomically published before any database transaction references
    /// them; a failure leaves at most an unreferenced, valid content blob.
    pub fn store_message_blobs(
        &self,
        raw_bytes: &[u8],
        body_text: Option<&str>,
    ) -> Result<StoredMailBlobs, MailBlobError> {
        let raw = self.store_raw_bytes(raw_bytes)?;
        let body_sha256 = match body_text {
            Some(text) => Some(self.store_body_text(text)?.hash),
            None => None,
        };
        Ok(StoredMailBlobs {
            raw_sha256: raw.hash,
            body_sha256,
        })
    }

    /// Returns whether a regular blob exists for `digest`.
    pub fn has(&self, digest: &str) -> Result<bool, MailBlobError> {
        Ok(self.inner.has(digest)?)
    }

    /// Returns the blob size in bytes, or `None` when missing.
    ///
    /// Does not verify the digest; use [`Self::check`] or [`Self::verify`] for
    /// integrity verification.
    pub fn size(&self, digest: &str) -> Result<Option<u64>, MailBlobError> {
        Ok(self.inner.size(digest)?)
    }

    /// Reads a blob and verifies that its bytes hash to `digest`.
    ///
    /// Missing blobs return [`BlobError::MissingBlob`]; corrupt blobs return
    /// [`BlobError::CorruptBlob`].
    pub fn read(&self, digest: &str) -> Result<Vec<u8>, MailBlobError> {
        Ok(self.inner.read_bytes(digest)?)
    }

    /// Reads a blob of at most `max_bytes`, verifying its digest.
    pub fn read_limited(&self, digest: &str, max_bytes: u64) -> Result<Vec<u8>, MailBlobError> {
        Ok(self.inner.read_bytes_limited(digest, max_bytes)?)
    }

    /// Lists valid-named blob digests in ascending order.
    pub fn list_hashes(&self) -> Result<Vec<String>, MailBlobError> {
        Ok(self.inner.list_hashes()?)
    }

    /// Streams a blob and reports whether it is present, missing or corrupt.
    ///
    /// Streams in [`BLOB_CHUNK_SIZE`] chunks so large blobs are not loaded into
    /// memory during health checks.
    pub fn check(&self, digest: &str) -> Result<BlobStatus, MailBlobError> {
        let path = self.inner.path_for(digest)?;
        let Some(size) = self.inner.size(digest)? else {
            return Ok(BlobStatus::Missing);
        };
        let mut file = File::open(&path).map_err(|source| MailBlobError::Read {
            hash: digest.to_owned(),
            source,
        })?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; BLOB_CHUNK_SIZE];
        loop {
            let read = file
                .read(&mut buffer)
                .map_err(|source| MailBlobError::Read {
                    hash: digest.to_owned(),
                    source,
                })?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        let actual = finalize_hex(hasher);
        if actual == digest {
            Ok(BlobStatus::Present { size })
        } else {
            Ok(BlobStatus::Corrupt { size })
        }
    }

    /// Verifies a blob, returning its size or a typed missing/corrupt error.
    pub fn verify(&self, digest: &str) -> Result<u64, MailBlobError> {
        match self.check(digest)? {
            BlobStatus::Present { size } => Ok(size),
            BlobStatus::Missing => Err(BlobError::MissingBlob {
                hash: digest.to_owned(),
            }
            .into()),
            BlobStatus::Corrupt { .. } => Err(BlobError::CorruptBlob {
                hash: digest.to_owned(),
                path: self.inner.path_for(digest)?,
            }
            .into()),
        }
    }

    /// Sums size/count of all regular valid-named blob files on disk.
    ///
    /// Uses file metadata only (no digest verification). Unrelated files and
    /// temporary publish files are ignored by [`BlobStore::list_hashes`].
    pub fn disk_usage(&self) -> Result<BlobDiskUsage, MailBlobError> {
        let mut usage = BlobDiskUsage::default();
        for hash in self.inner.list_hashes()? {
            if let Some(size) = self.inner.size(&hash)? {
                usage.files += 1;
                usage.bytes += size;
            }
        }
        Ok(usage)
    }
}
