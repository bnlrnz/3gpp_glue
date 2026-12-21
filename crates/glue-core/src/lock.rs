//! Per-resource cross-process advisory locks.
//!
//! Each resource maps to a deterministic safe file name under a lock
//! directory: an ASCII slug plus a truncated SHA-256 digest of the original
//! resource string. Resource names are arbitrary text and never contribute
//! path separators or `..` components to the lock path.
//!
//! Locks use OS advisory file locks (`flock` semantics on Unix) through
//! [`std::fs::File::try_lock`], so two independent opens of the same lock file
//! conflict even when they live in the same process. Dropping a
//! [`ResourceLock`] unlocks the file; lock files are deliberately left in place
//! because removing them while another process waits on the old inode would
//! break mutual exclusion.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use thiserror::Error;

/// Maximum length of the human-readable slug in a lock file name.
const MAX_SLUG_LEN: usize = 32;

/// Number of hex digest characters appended to the slug (128 bits).
const HASH_HEX_LEN: usize = 32;

/// Errors from acquiring a resource lock.
#[derive(Debug, Error)]
pub enum LockError {
    #[error("lock I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("resource {resource:?} is busy")]
    Busy { resource: String },

    #[error("resource name must not be empty")]
    EmptyResource,
}

/// A held exclusive lock for one resource.
///
/// The underlying file stays open for the lifetime of this guard. Dropping the
/// guard releases the OS lock.
#[derive(Debug)]
pub struct ResourceLock {
    resource: String,
    path: PathBuf,
    file: File,
}

impl ResourceLock {
    /// Attempts to acquire the exclusive lock for `resource` without blocking.
    ///
    /// Returns `Ok(None)` when another open file handle already holds the
    /// lock. Missing lock directories are created.
    pub fn try_acquire(
        lock_dir: impl AsRef<Path>,
        resource: &str,
    ) -> Result<Option<Self>, LockError> {
        if resource.trim().is_empty() {
            return Err(LockError::EmptyResource);
        }

        let lock_dir = lock_dir.as_ref();
        fs::create_dir_all(lock_dir).map_err(|source| LockError::Io {
            path: lock_dir.to_path_buf(),
            source,
        })?;

        let path = lock_path(lock_dir, resource);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|source| LockError::Io {
                path: path.clone(),
                source,
            })?;

        match file.try_lock() {
            Ok(()) => Ok(Some(Self {
                resource: resource.to_owned(),
                path,
                file,
            })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(source)) => Err(LockError::Io { path, source }),
        }
    }

    /// Acquires the exclusive lock for `resource` or returns
    /// [`LockError::Busy`].
    pub fn acquire(lock_dir: impl AsRef<Path>, resource: &str) -> Result<Self, LockError> {
        match Self::try_acquire(lock_dir, resource)? {
            Some(lock) => Ok(lock),
            None => Err(LockError::Busy {
                resource: resource.to_owned(),
            }),
        }
    }

    /// The original resource name.
    pub fn resource(&self) -> &str {
        &self.resource
    }

    /// The lock file path.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ResourceLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Returns the deterministic lock file path for `resource` under `lock_dir`.
///
/// The final component is always a single safe file name: `[a-z0-9-]` slug,
/// `-`, and 32 lowercase hex digest characters.
pub fn lock_path(lock_dir: impl AsRef<Path>, resource: &str) -> PathBuf {
    lock_dir.as_ref().join(lock_file_name(resource))
}

/// Returns the safe file name used for `resource`.
pub fn lock_file_name(resource: &str) -> String {
    format!("{}-{}.lock", slug(resource), digest_hex(resource))
}

fn slug(resource: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in resource.chars() {
        let mapped = if ch.is_ascii_alphanumeric() {
            Some(ch.to_ascii_lowercase())
        } else {
            None
        };
        match mapped {
            Some(ch) => {
                slug.push(ch);
                last_dash = false;
            }
            None if !last_dash && !slug.is_empty() => {
                slug.push('-');
                last_dash = true;
            }
            None => {}
        }
        if slug.len() >= MAX_SLUG_LEN {
            break;
        }
    }
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        "resource".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn digest_hex(resource: &str) -> String {
    let digest = Sha256::digest(resource.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest.iter().take(HASH_HEX_LEN / 2) {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}
