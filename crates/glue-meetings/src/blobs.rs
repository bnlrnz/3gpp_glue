//! Content-addressed blob store and safe path helpers (S6-04).
//!
//! This module provides the Mirko portable-folder primitives shared by the
//! folder/config, sync, export and artifact layers:
//!
//! - [`BlobStore`]: SHA-256 content-addressed files under a root directory
//!   (normally `meeting_folder/cache/blobs`). Blob names are exactly 64
//!   lowercase hexadecimal characters. Writes stream through a unique
//!   `.blob.*.tmp` file in the root, are forced to mode `0600` on Unix,
//!   flushed and fsynced, then atomically published with a rename. Identical
//!   content is stored once; an existing blob is verified against its
//!   expected digest before being reported as `created = false`.
//! - Strict POSIX relative-path validation ([`validate_relative_path`] and
//!   [`SafeRelativePath`]) rejecting absolute paths, `~`, `.`/`..`
//!   components, backslashes, control/NUL bytes, empty components, trailing
//!   slashes and overlong paths.
//! - Symlink-aware containment resolution ([`resolve_contained`]) for read
//!   and write targets below a root, atomic contained writes
//!   ([`write_contained_file`]), and relative-symlink mirror materialization
//!   ([`materialize_relative_symlink`]).
//!
//! # Containment semantics
//!
//! The containment helpers require the root itself to exist (except
//! [`write_contained_file`] and [`materialize_relative_symlink`], which create
//! a missing root and missing parent directories component by component).
//! The root must be a real directory, not a symlink. Every existing path
//! component below the root is inspected with `symlink_metadata`; symlink
//! components and existing symlink targets are rejected for read and write
//! targets. Missing trailing components are allowed for write resolution.
//!
//! Checks are lexical plus component-by-component metadata checks. They are
//! suitable for the single-process session owner, but like any path-based
//! check without `openat`/`O_NOFOLLOW` they are not a defense against a
//! concurrent attacker mutating directory entries.

#![forbid(unsafe_code)]

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use glue_core::fs as core_fs;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// Length in bytes of a lowercase hexadecimal SHA-256 digest.
pub const BLOB_HASH_HEX_LEN: usize = 64;

/// Streaming chunk size used by [`BlobStore::add_file`] and verification.
pub const BLOB_CHUNK_SIZE: usize = 1024 * 1024;

/// Maximum length in bytes of a validated relative POSIX path.
pub const MAX_RELATIVE_PATH_LEN: usize = 4096;

/// Maximum length in bytes of one path component.
pub const MAX_COMPONENT_LEN: usize = 255;

/// Unix mode used for blob files and private contained writes.
pub const PRIVATE_FILE_MODE: u32 = 0o600;

/// Prefix of temporary blob files created in the blob root.
pub const BLOB_TEMP_PREFIX: &str = ".blob.";

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

/// Serializes the final existence check + rename publication of blobs within
/// this process so concurrent writers of identical content agree on which one
/// reports `created = true`. Cross-process publication remains atomic; two
/// processes racing on the same new content can both observe `created = true`,
/// matching the legacy store's rename semantics.
static PUBLISH_LOCK: Mutex<()> = Mutex::new(());

fn publish_guard() -> MutexGuard<'static, ()> {
    PUBLISH_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A stored blob's hash, byte length and whether this call created it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobInfo {
    /// Lowercase 64-character SHA-256 digest.
    pub hash: String,
    /// Blob length in bytes.
    pub size: u64,
    /// `true` when this call published a new blob, `false` for a deduplicated
    /// existing blob.
    pub created: bool,
}

/// Errors from blob validation, storage and reading.
#[derive(Debug, Error)]
pub enum BlobError {
    #[error("invalid blob hash: {hash:?}")]
    InvalidHash { hash: String },

    #[error("blob store root must not be empty")]
    EmptyRoot,

    #[error("blob store root is a symlink: {path}")]
    SymlinkRoot { path: PathBuf },

    #[error("blob store root is not a directory: {path}")]
    RootNotDirectory { path: PathBuf },

    #[error("failed to create blob store root {path}: {source}")]
    CreateRoot {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("blob path is a symlink: {path}")]
    SymlinkBlob { path: PathBuf },

    #[error("blob path is not a regular file: {path}")]
    NotRegularFile { path: PathBuf },

    #[error("blob {hash} is missing")]
    MissingBlob { hash: String },

    #[error("blob at {path} is corrupt: content does not match SHA-256 {hash}")]
    CorruptBlob { hash: String, path: PathBuf },

    #[error("blob {hash} is {actual} bytes, exceeding the limit of {limit} bytes")]
    TooLarge {
        hash: String,
        limit: u64,
        actual: u64,
    },

    #[error("failed to read blob {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("failed to write blob store path {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("failed to read source file {path}: {source}")]
    Source {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("blob source is not a regular file: {path}")]
    SourceNotRegularFile { path: PathBuf },

    #[error("failed to publish temporary blob at {path}: {source}")]
    Publish {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("failed to allocate a temporary blob file in {path}")]
    TempAllocation { path: PathBuf },
}

/// Alias for callers using the `BlobStoreError` name.
pub type BlobStoreError = BlobError;

/// Validates a blob digest: exactly 64 lowercase hexadecimal characters.
pub fn validate_digest(digest: &str) -> Result<(), BlobError> {
    if is_valid_digest(digest) {
        Ok(())
    } else {
        Err(BlobError::InvalidHash {
            hash: digest.to_owned(),
        })
    }
}

/// Returns `true` when `digest` is exactly 64 lowercase hexadecimal chars.
pub fn is_valid_digest(digest: &str) -> bool {
    digest.len() == BLOB_HASH_HEX_LEN
        && digest
            .as_bytes()
            .iter()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Content-addressed blob storage rooted at an arbitrary directory.
///
/// The root is created lazily on the first write. Read operations treat a
/// missing root as an empty store; a root that exists as a symlink or
/// non-directory is always rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobStore {
    root: PathBuf,
}

impl BlobStore {
    /// Creates a store handle without touching the filesystem.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Returns the store's configured root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Validates `digest` and returns `root/<digest>`.
    ///
    /// This is purely lexical: it does not check whether the root or blob
    /// exists. Invalid hashes, including uppercase or traversal forms, fail
    /// with [`BlobError::InvalidHash`].
    pub fn path_for(&self, digest: &str) -> Result<PathBuf, BlobError> {
        validate_digest(digest)?;
        if self.root.as_os_str().is_empty() {
            return Err(BlobError::EmptyRoot);
        }
        Ok(self.root.join(digest))
    }

    /// Returns whether a regular blob file exists for `digest`.
    ///
    /// Symlink or non-file entries at the blob path are errors rather than
    /// being treated as absent.
    pub fn has(&self, digest: &str) -> Result<bool, BlobError> {
        let path = self.path_for(digest)?;
        if !self.check_root(false)? {
            return Ok(false);
        }
        Ok(blob_state(&path)?.is_some())
    }

    /// Returns the blob size in bytes, or `None` when the blob does not exist.
    pub fn size(&self, digest: &str) -> Result<Option<u64>, BlobError> {
        let path = self.path_for(digest)?;
        if !self.check_root(false)? {
            return Ok(None);
        }
        blob_state(&path)
    }

    /// Reads a blob and verifies that its bytes hash to `digest`.
    ///
    /// Missing blobs return [`BlobError::MissingBlob`]; corrupt blobs return
    /// [`BlobError::CorruptBlob`]. The whole blob is loaded into memory; use
    /// [`BlobStore::read_bytes_limited`] when a size bound is required.
    pub fn read_bytes(&self, digest: &str) -> Result<Vec<u8>, BlobError> {
        self.read_blob(digest, None)
    }

    /// Reads a blob of at most `max_bytes` bytes, verifying its digest.
    ///
    /// Returns [`BlobError::TooLarge`] without reading past the bound when the
    /// blob (or the file at read time) exceeds `max_bytes`.
    pub fn read_bytes_limited(&self, digest: &str, max_bytes: u64) -> Result<Vec<u8>, BlobError> {
        self.read_blob(digest, Some(max_bytes))
    }

    fn read_blob(&self, digest: &str, max_bytes: Option<u64>) -> Result<Vec<u8>, BlobError> {
        let path = self.path_for(digest)?;
        if !self.check_root(false)? {
            return Err(BlobError::MissingBlob {
                hash: digest.to_owned(),
            });
        }
        let Some(size) = blob_state(&path)? else {
            return Err(BlobError::MissingBlob {
                hash: digest.to_owned(),
            });
        };
        if let Some(limit) = max_bytes {
            if size > limit {
                return Err(BlobError::TooLarge {
                    hash: digest.to_owned(),
                    limit,
                    actual: size,
                });
            }
        }
        let file = File::open(&path).map_err(|source| BlobError::Read {
            path: path.clone(),
            source,
        })?;
        let mut bytes = Vec::new();
        match max_bytes {
            Some(limit) => {
                let mut reader = file.take(limit.saturating_add(1));
                reader
                    .read_to_end(&mut bytes)
                    .map_err(|source| BlobError::Read {
                        path: path.clone(),
                        source,
                    })?;
                if bytes.len() as u64 > limit {
                    return Err(BlobError::TooLarge {
                        hash: digest.to_owned(),
                        limit,
                        actual: bytes.len() as u64,
                    });
                }
            }
            None => {
                let mut reader = file;
                reader
                    .read_to_end(&mut bytes)
                    .map_err(|source| BlobError::Read {
                        path: path.clone(),
                        source,
                    })?;
            }
        }
        let actual = sha256_hex(&bytes);
        if actual != digest {
            return Err(BlobError::CorruptBlob {
                hash: digest.to_owned(),
                path,
            });
        }
        Ok(bytes)
    }

    /// Lists stored blob hashes in ascending order.
    ///
    /// A missing root yields an empty list. Temporary files and unrelated names
    /// are ignored; a symlink or non-regular entry named like a digest is an
    /// error.
    pub fn list_hashes(&self) -> Result<Vec<String>, BlobError> {
        if !self.check_root(false)? {
            return Ok(Vec::new());
        }
        let entries = fs::read_dir(&self.root).map_err(|source| BlobError::Io {
            path: self.root.clone(),
            source,
        })?;
        let mut hashes = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|source| BlobError::Io {
                path: self.root.clone(),
                source,
            })?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if !is_valid_digest(name) {
                continue;
            }
            let path = self.root.join(name);
            if blob_state(&path)?.is_some() {
                hashes.push(name.to_owned());
            }
        }
        hashes.sort();
        Ok(hashes)
    }

    /// Adds in-memory bytes, deduplicating identical content.
    ///
    /// The blob file is written to a unique `.blob.*.tmp` file in the root,
    /// forced to mode `0600` on Unix, flushed and fsynced, then atomically
    /// renamed into place. If a blob already exists its content is verified
    /// against the digest before returning `created = false`; a corrupt
    /// existing blob returns [`BlobError::CorruptBlob`].
    pub fn add_bytes(&self, data: &[u8]) -> Result<BlobInfo, BlobError> {
        self.check_root(true)?;
        let digest = sha256_hex(data);
        let size = u64::try_from(data.len()).unwrap_or(u64::MAX);
        let target = self.path_for(&digest)?;

        if blob_state(&target)?.is_some() {
            verify_blob_file(&target, &digest, Some(size))?;
            return Ok(BlobInfo {
                hash: digest,
                size,
                created: false,
            });
        }

        let (temp_path, mut file) = self.create_temp_file()?;
        let _guard = TempGuard::new(temp_path.clone());
        file.write_all(data).map_err(|source| BlobError::Io {
            path: temp_path.clone(),
            source,
        })?;
        file.flush().map_err(|source| BlobError::Io {
            path: temp_path.clone(),
            source,
        })?;
        file.sync_all().map_err(|source| BlobError::Io {
            path: temp_path.clone(),
            source,
        })?;
        drop(file);

        let created = self.publish_temp(&temp_path, &target, &digest, size)?;
        Ok(BlobInfo {
            hash: digest,
            size,
            created,
        })
    }

    /// Adds the contents of a file by streaming it in chunks, deduplicating
    /// identical content.
    ///
    /// The source file is opened read-only and never modified. The destination
    /// is written to a unique `.blob.*.tmp` file in the root with mode `0600`
    /// on Unix, fsynced, and atomically renamed. Missing or unreadable sources
    /// return typed [`BlobError`] variants and leave no target or temporary
    /// files behind.
    pub fn add_file(&self, source: impl AsRef<Path>) -> Result<BlobInfo, BlobError> {
        let source = source.as_ref();
        let metadata = fs::metadata(source).map_err(|error| BlobError::Source {
            path: source.to_path_buf(),
            source: error,
        })?;
        if !metadata.is_file() {
            return Err(BlobError::SourceNotRegularFile {
                path: source.to_path_buf(),
            });
        }
        let mut input = File::open(source).map_err(|error| BlobError::Source {
            path: source.to_path_buf(),
            source: error,
        })?;
        self.check_root(true)?;

        let (temp_path, mut output) = self.create_temp_file()?;
        let _guard = TempGuard::new(temp_path.clone());
        let mut hasher = Sha256::new();
        let mut size = 0u64;
        let mut buffer = vec![0u8; BLOB_CHUNK_SIZE];
        loop {
            let read = input.read(&mut buffer).map_err(|error| BlobError::Source {
                path: source.to_path_buf(),
                source: error,
            })?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
            size += read as u64;
            output
                .write_all(&buffer[..read])
                .map_err(|source_err| BlobError::Io {
                    path: temp_path.clone(),
                    source: source_err,
                })?;
        }
        output.flush().map_err(|error| BlobError::Io {
            path: temp_path.clone(),
            source: error,
        })?;
        output.sync_all().map_err(|error| BlobError::Io {
            path: temp_path.clone(),
            source: error,
        })?;
        drop(output);

        let digest = finalize_hex(hasher);
        let target = self.path_for(&digest)?;
        let created = self.publish_temp(&temp_path, &target, &digest, size)?;
        Ok(BlobInfo {
            hash: digest,
            size,
            created,
        })
    }

    /// Checks the blob root, optionally creating it when missing.
    ///
    /// Returns `Ok(true)` when the root exists, `Ok(false)` when it is missing
    /// and `create` is false.
    fn check_root(&self, create: bool) -> Result<bool, BlobError> {
        if self.root.as_os_str().is_empty() {
            return Err(BlobError::EmptyRoot);
        }
        match fs::symlink_metadata(&self.root) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(BlobError::SymlinkRoot {
                        path: self.root.clone(),
                    });
                }
                if !metadata.is_dir() {
                    return Err(BlobError::RootNotDirectory {
                        path: self.root.clone(),
                    });
                }
                Ok(true)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if !create {
                    return Ok(false);
                }
                fs::create_dir_all(&self.root).map_err(|source| BlobError::CreateRoot {
                    path: self.root.clone(),
                    source,
                })?;
                let metadata =
                    fs::symlink_metadata(&self.root).map_err(|source| BlobError::Io {
                        path: self.root.clone(),
                        source,
                    })?;
                if metadata.file_type().is_symlink() {
                    return Err(BlobError::SymlinkRoot {
                        path: self.root.clone(),
                    });
                }
                if !metadata.is_dir() {
                    return Err(BlobError::RootNotDirectory {
                        path: self.root.clone(),
                    });
                }
                Ok(true)
            }
            Err(source) => Err(BlobError::Io {
                path: self.root.clone(),
                source,
            }),
        }
    }

    fn create_temp_file(&self) -> Result<(PathBuf, File), BlobError> {
        const MAX_ATTEMPTS: usize = 64;
        for _ in 0..MAX_ATTEMPTS {
            let sequence = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0);
            let name = format!(
                "{}{}.{sequence}.{nanos}.tmp",
                BLOB_TEMP_PREFIX,
                std::process::id()
            );
            let path = self.root.join(name);
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(PRIVATE_FILE_MODE);
            }
            match options.open(&path) {
                Ok(file) => {
                    if let Err(source) = apply_private_permissions(&path) {
                        let _ = fs::remove_file(&path);
                        return Err(BlobError::Io { path, source });
                    }
                    return Ok((path, file));
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(source) => return Err(BlobError::Io { path, source }),
            }
        }
        Err(BlobError::TempAllocation {
            path: self.root.clone(),
        })
    }

    fn publish_temp(
        &self,
        temp: &Path,
        target: &Path,
        digest: &str,
        size: u64,
    ) -> Result<bool, BlobError> {
        let _guard = publish_guard();
        if blob_state(target)?.is_some() {
            verify_blob_file(target, digest, Some(size))?;
            return Ok(false);
        }
        fs::rename(temp, target).map_err(|source| BlobError::Publish {
            path: target.to_path_buf(),
            source,
        })?;
        sync_parent_dir(&self.root);
        Ok(true)
    }
}

fn blob_state(path: &Path) -> Result<Option<u64>, BlobError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(BlobError::SymlinkBlob {
            path: path.to_path_buf(),
        }),
        Ok(metadata) if metadata.is_file() => Ok(Some(metadata.len())),
        Ok(_) => Err(BlobError::NotRegularFile {
            path: path.to_path_buf(),
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(BlobError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn verify_blob_file(
    path: &Path,
    expected_hash: &str,
    expected_size: Option<u64>,
) -> Result<(), BlobError> {
    let mut file = File::open(path).map_err(|source| BlobError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    let mut hasher = Sha256::new();
    let mut size = 0u64;
    let mut buffer = vec![0u8; BLOB_CHUNK_SIZE];
    loop {
        let read = file.read(&mut buffer).map_err(|source| BlobError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        size += read as u64;
    }
    let actual = finalize_hex(hasher);
    if actual != expected_hash || expected_size.is_some_and(|expected| expected != size) {
        return Err(BlobError::CorruptBlob {
            hash: expected_hash.to_owned(),
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    finalize_hex(hasher)
}

fn finalize_hex(hasher: Sha256) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = hasher.finalize();
    let mut output = String::with_capacity(BLOB_HASH_HEX_LEN);
    for byte in digest {
        output.push(HEX[usize::from(byte >> 4)] as char);
        output.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    output
}

#[cfg(unix)]
fn apply_private_permissions(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(PRIVATE_FILE_MODE))
}

#[cfg(not(unix))]
fn apply_private_permissions(_path: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn sync_parent_dir(parent: &Path) {
    if let Ok(directory) = File::open(parent) {
        let _ = directory.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_parent_dir(_parent: &Path) {}

struct TempGuard {
    path: PathBuf,
}

impl TempGuard {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Errors from strict POSIX relative-path validation.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PathValidationError {
    #[error("relative path must not be empty")]
    Empty,

    #[error("relative path is {length} bytes, exceeding the limit of {limit} bytes")]
    TooLong { length: usize, limit: usize },

    #[error("relative path must not be absolute: {path:?}")]
    Absolute { path: String },

    #[error("relative path must not end with a slash: {path:?}")]
    TrailingSlash { path: String },

    #[error("relative path contains an empty component: {path:?}")]
    EmptyComponent { path: String },

    #[error("relative path must not contain `.` components: {path:?}")]
    CurrentDirectory { path: String },

    #[error("relative path must not contain `..` components: {path:?}")]
    ParentTraversal { path: String },

    #[error(
        "relative path component is {length} bytes, exceeding the limit of {limit} bytes: {component:?}"
    )]
    ComponentTooLong {
        component: String,
        length: usize,
        limit: usize,
    },

    #[error("relative path must not contain backslashes: {path:?}")]
    Backslash { path: String },

    #[error("relative path must not contain NUL bytes")]
    Nul,

    #[error("relative path must not contain control characters: {path:?}")]
    ControlCharacter { path: String },

    #[error("relative path must not contain `~` components: {path:?}")]
    Tilde { path: String },
}

/// Validates a strict POSIX relative file path.
///
/// Accepted paths are non-empty, slash-separated, at most
/// [`MAX_RELATIVE_PATH_LEN`] bytes overall and [`MAX_COMPONENT_LEN`] bytes per
/// component. Rejected forms include leading `/`, trailing `/`, empty
/// components (`a//b`), `.` and `..` components, components beginning with
/// `~`, backslashes, NUL bytes and ASCII control characters. The validated
/// string is returned unchanged.
pub fn validate_relative_path(path: &str) -> Result<&str, PathValidationError> {
    if path.is_empty() {
        return Err(PathValidationError::Empty);
    }
    if path.len() > MAX_RELATIVE_PATH_LEN {
        return Err(PathValidationError::TooLong {
            length: path.len(),
            limit: MAX_RELATIVE_PATH_LEN,
        });
    }
    if path.starts_with('/') {
        return Err(PathValidationError::Absolute {
            path: path.to_owned(),
        });
    }
    if path.ends_with('/') {
        return Err(PathValidationError::TrailingSlash {
            path: path.to_owned(),
        });
    }
    for component in path.split('/') {
        if component.is_empty() {
            return Err(PathValidationError::EmptyComponent {
                path: path.to_owned(),
            });
        }
        if component == "." {
            return Err(PathValidationError::CurrentDirectory {
                path: path.to_owned(),
            });
        }
        if component == ".." {
            return Err(PathValidationError::ParentTraversal {
                path: path.to_owned(),
            });
        }
        if component.len() > MAX_COMPONENT_LEN {
            return Err(PathValidationError::ComponentTooLong {
                component: component.to_owned(),
                length: component.len(),
                limit: MAX_COMPONENT_LEN,
            });
        }
        for byte in component.bytes() {
            if byte == 0 {
                return Err(PathValidationError::Nul);
            }
            if byte == b'\\' {
                return Err(PathValidationError::Backslash {
                    path: path.to_owned(),
                });
            }
            if byte < 0x20 || byte == 0x7f {
                return Err(PathValidationError::ControlCharacter {
                    path: path.to_owned(),
                });
            }
        }
        if component.starts_with('~') {
            return Err(PathValidationError::Tilde {
                path: path.to_owned(),
            });
        }
    }
    Ok(path)
}

/// A validated POSIX relative path.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SafeRelativePath(String);

impl SafeRelativePath {
    /// Validates and wraps `path`.
    pub fn new(path: impl Into<String>) -> Result<Self, PathValidationError> {
        let path = path.into();
        validate_relative_path(&path)?;
        Ok(Self(path))
    }

    /// Returns the validated path as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns the validated path as a `Path`.
    pub fn as_path(&self) -> &Path {
        Path::new(&self.0)
    }

    /// Consumes the wrapper and returns the underlying string.
    pub fn into_string(self) -> String {
        self.0
    }
}

impl AsRef<str> for SafeRelativePath {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl AsRef<Path> for SafeRelativePath {
    fn as_ref(&self) -> &Path {
        self.as_path()
    }
}

impl fmt::Display for SafeRelativePath {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl FromStr for SafeRelativePath {
    type Err = PathValidationError;

    fn from_str(path: &str) -> Result<Self, Self::Err> {
        Self::new(path)
    }
}

impl TryFrom<String> for SafeRelativePath {
    type Error = PathValidationError;

    fn try_from(path: String) -> Result<Self, Self::Error> {
        Self::new(path)
    }
}

impl TryFrom<&str> for SafeRelativePath {
    type Error = PathValidationError;

    fn try_from(path: &str) -> Result<Self, Self::Error> {
        Self::new(path)
    }
}

/// Errors from contained path resolution, writes and mirror symlinks.
#[derive(Debug, Error)]
pub enum ContainmentError {
    #[error(transparent)]
    InvalidPath(#[from] PathValidationError),

    #[error("containment root must not be empty")]
    EmptyRoot,

    #[error("containment root does not exist: {0}")]
    MissingRoot(PathBuf),

    #[error("containment root is a symlink: {0}")]
    SymlinkRoot(PathBuf),

    #[error("containment root is not a directory: {0}")]
    RootNotDirectory(PathBuf),

    #[error("path component is a symlink: {0}")]
    SymlinkComponent(PathBuf),

    #[error("path component is not a directory: {0}")]
    NotDirectory(PathBuf),

    #[error("path target is a directory: {0}")]
    TargetIsDirectory(PathBuf),

    #[error("path target is not a regular file: {0}")]
    NotRegularFile(PathBuf),

    #[error("path does not exist: {0}")]
    NotFound(PathBuf),

    #[error("failed to inspect {path}: {source}")]
    Inspect {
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

    #[error("atomic write failed: {0}")]
    Write(#[from] core_fs::FsError),

    #[error("invalid relative symlink target {target:?}: {reason}")]
    InvalidLinkTarget {
        target: String,
        reason: &'static str,
    },

    #[error("failed to create symlink {path}: {source}")]
    CreateSymlink {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("symlinks are not supported on this platform")]
    UnsupportedPlatform,
}

/// Mode used when resolving a contained path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveMode {
    /// The target must exist as a regular file; every component is checked.
    Read,
    /// Existing components and the final target must not be symlinks; missing
    /// trailing components are allowed.
    Write,
}

/// Permission mode for [`write_contained_file`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileMode {
    /// Preserve an existing file's permissions, or use the process default
    /// (umask) for a new file.
    Default,
    /// Force mode `0600` on Unix.
    Private,
}

/// Resolves `relative` below `root`, rejecting traversal and symlink escapes.
///
/// The root must already exist as a real directory (not a symlink). In
/// [`ResolveMode::Read`] every component must exist, no component or final
/// target may be a symlink, and the target must be a regular file. In
/// [`ResolveMode::Write`] existing components must be real directories and the
/// final target, if present, must be a non-symlink regular file; missing
/// trailing components are allowed.
pub fn resolve_contained(
    root: &Path,
    relative: &str,
    mode: ResolveMode,
) -> Result<PathBuf, ContainmentError> {
    validate_relative_path(relative)?;
    inspect_root(root, false)?;
    let components: Vec<&str> = relative.split('/').collect();
    let last_index = components.len() - 1;
    let mut current = root.to_path_buf();

    for (index, component) in components.iter().enumerate() {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(ContainmentError::SymlinkComponent(current));
                }
                if index < last_index {
                    if !metadata.is_dir() {
                        return Err(ContainmentError::NotDirectory(current));
                    }
                } else if metadata.is_dir() {
                    return Err(ContainmentError::TargetIsDirectory(current));
                } else if !metadata.is_file() {
                    return Err(ContainmentError::NotRegularFile(current));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if mode == ResolveMode::Read {
                    return Err(ContainmentError::NotFound(current));
                }
                if index < last_index {
                    let mut missing = root.to_path_buf();
                    for part in &components {
                        missing.push(part);
                    }
                    return Ok(missing);
                }
            }
            Err(source) => {
                return Err(ContainmentError::Inspect {
                    path: current,
                    source,
                });
            }
        }
    }
    Ok(current)
}

/// Convenience wrapper for [`resolve_contained`] in [`ResolveMode::Read`].
pub fn resolve_contained_read(root: &Path, relative: &str) -> Result<PathBuf, ContainmentError> {
    resolve_contained(root, relative, ResolveMode::Read)
}

/// Convenience wrapper for [`resolve_contained`] in [`ResolveMode::Write`].
pub fn resolve_contained_write(root: &Path, relative: &str) -> Result<PathBuf, ContainmentError> {
    resolve_contained(root, relative, ResolveMode::Write)
}

/// Alias for [`resolve_contained`].
pub fn contained_path(
    root: &Path,
    relative: &str,
    mode: ResolveMode,
) -> Result<PathBuf, ContainmentError> {
    resolve_contained(root, relative, mode)
}

/// Atomically writes `bytes` to `root/relative`, creating parents safely.
///
/// `relative` must pass [`validate_relative_path`]. The root (if missing) and
/// missing parent directories are created; existing intermediate components
/// and an existing final target are checked for symlinks before writing. The
/// write itself uses `glue-core`'s temporary-file + fsync + rename helper, so
/// failed writes leave no partial target or temporary file. [`FileMode`]
/// selects default permissions or forced `0600` (`Private`). Returns the
/// final path.
pub fn write_contained_file(
    root: &Path,
    relative: &str,
    bytes: impl AsRef<[u8]>,
    mode: FileMode,
) -> Result<PathBuf, ContainmentError> {
    let target = prepare_contained_target(root, relative, true)?;
    match fs::symlink_metadata(&target) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(ContainmentError::SymlinkComponent(target));
            }
            if metadata.is_dir() {
                return Err(ContainmentError::TargetIsDirectory(target));
            }
            if !metadata.is_file() {
                return Err(ContainmentError::NotRegularFile(target));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(ContainmentError::Inspect {
                path: target,
                source,
            });
        }
    }
    match mode {
        FileMode::Default => core_fs::atomic_write(&target, bytes.as_ref())?,
        FileMode::Private => core_fs::atomic_write_private(&target, bytes.as_ref())?,
    }
    Ok(target)
}

/// Like [`write_contained_file`] with [`FileMode::Private`] (`0600`).
pub fn write_contained_file_private(
    root: &Path,
    relative: &str,
    bytes: impl AsRef<[u8]>,
) -> Result<PathBuf, ContainmentError> {
    write_contained_file(root, relative, bytes, FileMode::Private)
}

/// Materializes a relative symlink under a mirror root.
///
/// `logical_relative` is validated as a strict POSIX path and resolved under
/// `mirror_root`; missing mirror root and parent directories are created
/// safely and symlink components are rejected. `target_relative` is the
/// relative link target stored verbatim by the symlink, interpreted relative
/// to the link's parent directory (for example `../../blobs/<hash>`). It must
/// be relative, non-empty, slash-separated, contain no `.` components,
/// backslashes, NUL/control characters, overlong components or trailing `..`,
/// and may use leading `..` components to reach sibling stores such as
/// `cache/blobs`. An existing symlink or regular file at the logical path is
/// atomically replaced; an existing directory is rejected.
///
/// Returns the link path.
#[cfg(unix)]
pub fn materialize_relative_symlink(
    mirror_root: &Path,
    logical_relative: &str,
    target_relative: &str,
) -> Result<PathBuf, ContainmentError> {
    validate_link_target(target_relative)?;
    let link_path = prepare_contained_target(mirror_root, logical_relative, true)?;
    match fs::symlink_metadata(&link_path) {
        Ok(metadata) => {
            if metadata.file_type().is_dir() {
                return Err(ContainmentError::TargetIsDirectory(link_path));
            }
            if !metadata.file_type().is_symlink() && !metadata.is_file() {
                return Err(ContainmentError::NotRegularFile(link_path));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(ContainmentError::Inspect {
                path: link_path,
                source,
            });
        }
    }

    let parent = link_path
        .parent()
        .ok_or_else(|| ContainmentError::InvalidLinkTarget {
            target: target_relative.to_owned(),
            reason: "logical path has no parent directory",
        })?;
    let file_name = link_path
        .file_name()
        .ok_or_else(|| ContainmentError::InvalidLinkTarget {
            target: target_relative.to_owned(),
            reason: "logical path has no file name",
        })?;

    use std::ffi::OsString;

    const MAX_ATTEMPTS: usize = 32;
    let mut temp_path = None;
    for _ in 0..MAX_ATTEMPTS {
        let sequence = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let mut name = OsString::from(".link.");
        name.push(file_name);
        name.push(format!(".{}.{sequence}.{nanos}.tmp", std::process::id()));
        let candidate = parent.join(name);
        match std::os::unix::fs::symlink(Path::new(target_relative), &candidate) {
            Ok(()) => {
                temp_path = Some(candidate);
                break;
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(source) => {
                return Err(ContainmentError::CreateSymlink {
                    path: candidate,
                    source,
                });
            }
        }
    }
    let Some(temp_path) = temp_path else {
        return Err(ContainmentError::CreateSymlink {
            path: parent.join(file_name),
            source: io::Error::new(
                io::ErrorKind::AlreadyExists,
                "could not allocate a unique temporary symlink name",
            ),
        });
    };
    let _guard = TempGuard::new(temp_path.clone());
    fs::rename(&temp_path, &link_path).map_err(|source| ContainmentError::CreateSymlink {
        path: link_path.clone(),
        source,
    })?;
    sync_parent_dir(parent);
    Ok(link_path)
}

/// Fallback for platforms without Unix symlink support.
#[cfg(not(unix))]
pub fn materialize_relative_symlink(
    _mirror_root: &Path,
    _logical_relative: &str,
    _target_relative: &str,
) -> Result<PathBuf, ContainmentError> {
    Err(ContainmentError::UnsupportedPlatform)
}

fn validate_link_target(target: &str) -> Result<(), ContainmentError> {
    let fail = |reason: &'static str| {
        Err(ContainmentError::InvalidLinkTarget {
            target: target.to_owned(),
            reason,
        })
    };
    if target.is_empty() {
        return fail("target must not be empty");
    }
    if target.len() > MAX_RELATIVE_PATH_LEN {
        return fail("target is too long");
    }
    if target.starts_with('/') {
        return fail("target must be relative");
    }
    if target.ends_with('/') {
        return fail("target must not end with a slash");
    }
    let components: Vec<&str> = target.split('/').collect();
    for component in &components {
        if component.is_empty() {
            return fail("target contains an empty component");
        }
        if *component == "." {
            return fail("target must not contain `.` components");
        }
        if component.len() > MAX_COMPONENT_LEN {
            return fail("target component is too long");
        }
        for byte in component.bytes() {
            if byte == 0 {
                return fail("target must not contain NUL bytes");
            }
            if byte == b'\\' {
                return fail("target must not contain backslashes");
            }
            if byte < 0x20 || byte == 0x7f {
                return fail("target must not contain control characters");
            }
        }
        if component.starts_with('~') {
            return fail("target must not contain `~` components");
        }
    }
    if components
        .last()
        .is_some_and(|component| *component == "..")
    {
        return fail("target must name a file, not a directory");
    }
    Ok(())
}

fn inspect_root(root: &Path, create: bool) -> Result<(), ContainmentError> {
    if root.as_os_str().is_empty() {
        return Err(ContainmentError::EmptyRoot);
    }
    match fs::symlink_metadata(root) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(ContainmentError::SymlinkRoot(root.to_path_buf()));
            }
            if !metadata.is_dir() {
                return Err(ContainmentError::RootNotDirectory(root.to_path_buf()));
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if !create {
                return Err(ContainmentError::MissingRoot(root.to_path_buf()));
            }
            fs::create_dir_all(root).map_err(|source| ContainmentError::CreateDir {
                path: root.to_path_buf(),
                source,
            })?;
            let metadata =
                fs::symlink_metadata(root).map_err(|source| ContainmentError::Inspect {
                    path: root.to_path_buf(),
                    source,
                })?;
            if metadata.file_type().is_symlink() {
                return Err(ContainmentError::SymlinkRoot(root.to_path_buf()));
            }
            if !metadata.is_dir() {
                return Err(ContainmentError::RootNotDirectory(root.to_path_buf()));
            }
            Ok(())
        }
        Err(source) => Err(ContainmentError::Inspect {
            path: root.to_path_buf(),
            source,
        }),
    }
}

/// Validates `relative`, ensures `root` and existing parent components are
/// safe directories (creating missing ones when `create_root` is true), and
/// returns the lexical target path under `root`.
fn prepare_contained_target(
    root: &Path,
    relative: &str,
    create_root: bool,
) -> Result<PathBuf, ContainmentError> {
    validate_relative_path(relative)?;
    inspect_root(root, create_root)?;
    let components: Vec<&str> = relative.split('/').collect();
    let last_index = components.len() - 1;
    let mut current = root.to_path_buf();

    for component in &components[..last_index] {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(ContainmentError::SymlinkComponent(current));
                }
                if !metadata.is_dir() {
                    return Err(ContainmentError::NotDirectory(current));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match fs::create_dir(&current) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                        let metadata = fs::symlink_metadata(&current).map_err(|source| {
                            ContainmentError::Inspect {
                                path: current.clone(),
                                source,
                            }
                        })?;
                        if metadata.file_type().is_symlink() {
                            return Err(ContainmentError::SymlinkComponent(current));
                        }
                        if !metadata.is_dir() {
                            return Err(ContainmentError::NotDirectory(current));
                        }
                    }
                    Err(source) => {
                        return Err(ContainmentError::CreateDir {
                            path: current,
                            source,
                        });
                    }
                }
            }
            Err(source) => {
                return Err(ContainmentError::Inspect {
                    path: current,
                    source,
                });
            }
        }
    }
    current.push(components[last_index]);
    Ok(current)
}
