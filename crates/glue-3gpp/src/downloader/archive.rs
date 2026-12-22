//! Safe extraction of specification `.doc`/`.docx` documents from ZIP archives.
//!
//! The legacy downloader extracted documents with Python's `zipfile` module and
//! validated all members with `testzip()` first. This module keeps that
//! behavior (every member is CRC-checked, even members that are not extracted)
//! while hardening it for untrusted archives:
//!
//! - every member name is validated before any file is written: UTF-8, length
//!   limit, no NUL/backslash/colon, no absolute path or parent traversal
//!   (checked lexically with [`glue_core::paths::contained_join`]);
//! - symlinks, special files, mismatched directory modes and encrypted entries
//!   are rejected;
//! - entry count, per-member and total uncompressed size, and compression ratio
//!   are bounded before and during decompression (zip-bomb protection);
//! - every member's CRC32 is verified, including members that are skipped;
//! - only `.doc`/`.docx` members (case-insensitive suffix) are extracted, using
//!   their basename inside `out_dir`, with macOS junk (`__MACOSX/` and `._*`
//!   basenames) skipped;
//! - extracted documents are written to temporary files, synced and published
//!   by atomic rename only after the whole archive validated; temporary files
//!   and any partially published files are cleaned up on failure.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use crc32fast::Hasher;
use glue_core::paths::contained_join;
use tempfile::{Builder as TempBuilder, NamedTempFile};
use thiserror::Error;
use zip::read::ZipArchive;
use zip::result::ZipError;

/// Document suffixes extracted by the downloader (`foo.doc`, `foo.docx`).
pub const DOC_SUFFIXES: [&str; 2] = [".doc", ".docx"];

const S_IFMT: u32 = 0o170_000;
const S_IFREG: u32 = 0o100_000;
const S_IFDIR: u32 = 0o040_000;
const S_IFLNK: u32 = 0o120_000;
const READ_BUFFER_BYTES: usize = 64 * 1024;

/// Limits applied while validating and extracting a ZIP archive.
#[derive(Debug, Clone, PartialEq)]
pub struct ZipLimits {
    /// Maximum number of central-directory entries.
    pub max_entries: usize,
    /// Maximum uncompressed size of one member.
    pub max_member_bytes: u64,
    /// Maximum total uncompressed size of all members.
    pub max_total_bytes: u64,
    /// Maximum uncompressed/compressed ratio for a member (when compressed > 0).
    pub max_compression_ratio: f64,
    /// Maximum raw member-name length in bytes.
    pub max_filename_bytes: usize,
}

impl Default for ZipLimits {
    fn default() -> Self {
        Self {
            max_entries: 1_000,
            max_member_bytes: 256 * 1024 * 1024,
            max_total_bytes: 512 * 1024 * 1024,
            max_compression_ratio: 100.0,
            max_filename_bytes: 255,
        }
    }
}

/// Metadata for one validated ZIP member.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZipMemberInfo {
    /// Raw member name decoded as UTF-8 (POSIX separators).
    pub name: String,
    /// Uncompressed size in bytes.
    pub uncompressed_size: u64,
    /// Compressed size in bytes.
    pub compressed_size: u64,
    /// Whether this is a directory entry.
    pub is_dir: bool,
    /// Whether this member is a `.doc`/`.docx` document that will be extracted
    /// (excludes macOS junk).
    pub is_document: bool,
    /// Whether this member was skipped as macOS junk (`__MACOSX/`, `._*`).
    pub is_junk: bool,
}

impl ZipMemberInfo {
    /// Uncompressed size in bytes.
    pub fn size(&self) -> u64 {
        self.uncompressed_size
    }

    /// Compressed size in bytes.
    pub fn compressed(&self) -> u64 {
        self.compressed_size
    }
}

/// Result of [`extract_spec`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExtractedArchive {
    /// Original member names of extracted documents, in archive order.
    pub members: Vec<String>,
    /// Destination paths of the extracted documents, parallel to `members`.
    pub paths: Vec<PathBuf>,
    /// Validated metadata for every member in the archive.
    pub entries: Vec<ZipMemberInfo>,
}

impl ExtractedArchive {
    /// Original member names of extracted documents.
    pub fn member_names(&self) -> &[String] {
        &self.members
    }

    /// Destination paths of extracted documents.
    pub fn extracted_paths(&self) -> &[PathBuf] {
        &self.paths
    }

    /// Destination paths of extracted documents.
    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    /// Number of extracted documents.
    pub fn len(&self) -> usize {
        self.members.len()
    }

    /// Whether no documents were extracted.
    pub fn is_empty(&self) -> bool {
        self.members.is_empty()
    }
}

/// Errors from ZIP validation and extraction.
#[derive(Debug, Error)]
pub enum ArchiveError {
    #[error("failed to open ZIP archive {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("invalid or corrupt ZIP archive: {0}")]
    InvalidZip(String),

    #[error("ZIP archive has {count} entries, exceeding the limit of {limit}")]
    TooManyEntries { count: usize, limit: usize },

    #[error("ZIP member name is invalid ({reason}): {name:?}")]
    InvalidMemberName { name: String, reason: String },

    #[error("ZIP member {name:?} is not supported: {reason}")]
    UnsupportedMember { name: String, reason: String },

    #[error("ZIP member {name:?} is {size} bytes, exceeding the limit of {limit} bytes")]
    MemberTooLarge { name: String, size: u64, limit: u64 },

    #[error("ZIP contents are {total} bytes, exceeding the total limit of {limit} bytes")]
    TotalTooLarge { total: u64, limit: u64 },

    #[error(
        "ZIP member {name:?} compression ratio {ratio:.1} exceeds the limit of {limit:.1} \
         ({compressed} compressed bytes, {uncompressed} uncompressed bytes)"
    )]
    CompressionRatioExceeded {
        name: String,
        compressed: u64,
        uncompressed: u64,
        ratio: f64,
        limit: f64,
    },

    #[error("ZIP member {name:?} failed CRC32 validation")]
    CrcMismatch { name: String },

    #[error("ZIP members {name:?} and {other:?} would extract to the same destination")]
    DuplicateDestination { name: String, other: String },

    #[error("extraction destination {path} is a directory")]
    DestinationIsDirectory { path: PathBuf },

    #[error("failed to write {path}: {source}")]
    Write {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("no .doc/.docx documents found in {path}")]
    NoDocuments { path: PathBuf },
}

impl ArchiveError {
    /// Whether this error indicates a corrupt/invalid archive rather than an
    /// operational I/O failure.
    pub fn is_corrupt(&self) -> bool {
        matches!(
            self,
            Self::InvalidZip(_)
                | Self::TooManyEntries { .. }
                | Self::InvalidMemberName { .. }
                | Self::UnsupportedMember { .. }
                | Self::MemberTooLarge { .. }
                | Self::TotalTooLarge { .. }
                | Self::CompressionRatioExceeded { .. }
                | Self::CrcMismatch { .. }
                | Self::DuplicateDestination { .. }
                | Self::NoDocuments { .. }
        )
    }
}

#[derive(Debug, Clone)]
struct PlannedEntry {
    index: usize,
    name: String,
    basename: String,
    uncompressed_size: u64,
    compressed_size: u64,
    crc32: u32,
    is_dir: bool,
    is_junk: bool,
    is_document: bool,
}

/// Validates every member of a ZIP archive without extracting anything.
///
/// Every member's name, type, declared size, compression ratio and CRC32 are
/// checked, including non-document members.
pub fn validate_zip(
    archive_path: impl AsRef<Path>,
    limits: &ZipLimits,
) -> Result<Vec<ZipMemberInfo>, ArchiveError> {
    let archive_path = archive_path.as_ref();
    let file = File::open(archive_path).map_err(|source| ArchiveError::Io {
        path: archive_path.to_path_buf(),
        source,
    })?;
    let mut archive = ZipArchive::new(file).map_err(map_zip_archive_error)?;
    let (planned, _) = inspect_archive(&mut archive, limits, None)?;
    Ok(planned.into_iter().map(member_info).collect())
}

/// Validates a ZIP archive and extracts its `.doc`/`.docx` members into
/// `out_dir`, using each member's basename as destination file name.
///
/// The whole archive is validated (including non-document members) before
/// extracted files are atomically published. On error no temporary files or
/// newly extracted files are left behind.
pub fn extract_spec(
    archive_path: impl AsRef<Path>,
    out_dir: impl AsRef<Path>,
    limits: &ZipLimits,
) -> Result<ExtractedArchive, ArchiveError> {
    let archive_path = archive_path.as_ref();
    let out_dir = out_dir.as_ref();

    fs::create_dir_all(out_dir).map_err(|source| ArchiveError::Write {
        path: out_dir.to_path_buf(),
        source,
    })?;

    let file = File::open(archive_path).map_err(|source| ArchiveError::Io {
        path: archive_path.to_path_buf(),
        source,
    })?;
    let mut archive = ZipArchive::new(file).map_err(map_zip_archive_error)?;
    let (planned, temps) = inspect_archive(&mut archive, limits, Some(out_dir))?;

    let documents: Vec<&PlannedEntry> = planned.iter().filter(|entry| entry.is_document).collect();
    if documents.is_empty() {
        // Any document temps cannot exist in this case; dropping `temps` still
        // guarantees cleanup if that invariant ever changes.
        return Err(ArchiveError::NoDocuments {
            path: archive_path.to_path_buf(),
        });
    }

    let mut destinations = Vec::with_capacity(documents.len());
    let mut dest_set: HashMap<String, &str> = HashMap::new();
    for entry in &documents {
        let relative = Path::new(&entry.basename);
        let destination =
            contained_join(out_dir, relative).map_err(|error| ArchiveError::InvalidMemberName {
                name: entry.name.clone(),
                reason: error.to_string(),
            })?;
        let lowered = entry.basename.to_ascii_lowercase();
        if let Some(other) = dest_set.insert(lowered, entry.name.as_str()) {
            return Err(ArchiveError::DuplicateDestination {
                name: entry.name.clone(),
                other: other.to_string(),
            });
        }
        match fs::symlink_metadata(&destination) {
            Ok(metadata) if metadata.is_dir() => {
                return Err(ArchiveError::DestinationIsDirectory { path: destination });
            }
            Ok(_) => {}
            Err(source) if source.kind() == io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(ArchiveError::Write {
                    path: destination,
                    source,
                });
            }
        }
        destinations.push(destination);
    }

    // Temps were created in document order by `inspect_archive`.
    debug_assert_eq!(temps.len(), destinations.len());

    let mut temp_by_index: HashMap<usize, NamedTempFile> = temps
        .into_iter()
        .zip(documents.iter())
        .map(|(temp, entry)| (entry.index, temp))
        .collect();

    let mut published: Vec<PathBuf> = Vec::with_capacity(destinations.len());
    for (entry, destination) in documents.iter().zip(destinations.iter()) {
        let Some(temp) = temp_by_index.remove(&entry.index) else {
            cleanup_published(&published);
            return Err(ArchiveError::InvalidZip(format!(
                "internal error: missing temporary file for {}",
                entry.name
            )));
        };
        if let Err(error) = temp.as_file().sync_all() {
            cleanup_published(&published);
            return Err(ArchiveError::Write {
                path: destination.clone(),
                source: error,
            });
        }
        match temp.persist(destination) {
            Ok(_) => published.push(destination.clone()),
            Err(error) => {
                cleanup_published(&published);
                return Err(ArchiveError::Write {
                    path: destination.clone(),
                    source: error.error,
                });
            }
        }
    }

    sync_dir(out_dir);

    Ok(ExtractedArchive {
        members: documents.iter().map(|entry| entry.name.clone()).collect(),
        paths: destinations,
        entries: planned.iter().cloned().map(member_info).collect(),
    })
}

fn cleanup_published(paths: &[PathBuf]) {
    for path in paths {
        let _ = fs::remove_file(path);
    }
}

fn sync_dir(path: &Path) {
    if let Ok(directory) = File::open(path) {
        let _ = directory.sync_all();
    }
}

fn member_info(entry: PlannedEntry) -> ZipMemberInfo {
    ZipMemberInfo {
        name: entry.name,
        uncompressed_size: entry.uncompressed_size,
        compressed_size: entry.compressed_size,
        is_dir: entry.is_dir,
        is_document: entry.is_document,
        is_junk: entry.is_junk,
    }
}

fn map_zip_archive_error(error: ZipError) -> ArchiveError {
    ArchiveError::InvalidZip(error.to_string())
}

fn map_member_zip_error(name: &str, error: ZipError) -> ArchiveError {
    match error {
        ZipError::CompressionMethodNotSupported(_) | ZipError::UnsupportedArchive(_) => {
            ArchiveError::UnsupportedMember {
                name: name.to_string(),
                reason: error.to_string(),
            }
        }
        other => ArchiveError::InvalidZip(format!("member {name:?}: {other}")),
    }
}

fn inspect_archive<R: Read + io::Seek>(
    archive: &mut ZipArchive<R>,
    limits: &ZipLimits,
    out_dir: Option<&Path>,
) -> Result<(Vec<PlannedEntry>, Vec<NamedTempFile>), ArchiveError> {
    let count = archive.len();
    if count > limits.max_entries {
        return Err(ArchiveError::TooManyEntries {
            count,
            limit: limits.max_entries,
        });
    }
    if archive.has_duplicate_names() {
        return Err(ArchiveError::InvalidZip(
            "duplicate member names in central directory".to_string(),
        ));
    }

    let mut planned = Vec::with_capacity(count);
    let mut total_declared: u64 = 0;
    let mut basenames: HashMap<String, String> = HashMap::new();

    for index in 0..count {
        let entry = archive
            .by_index_data(index)
            .map_err(|error| ArchiveError::InvalidZip(error.to_string()))?;
        let name_bytes = entry.name_raw().to_vec();
        let name = validate_member_name(&name_bytes, limits)?;
        if entry.encrypted() {
            return Err(ArchiveError::UnsupportedMember {
                name,
                reason: "encrypted entries are not supported".to_string(),
            });
        }

        let mode = entry.unix_mode();
        let file_type = mode.map(|value| value & S_IFMT).unwrap_or(0);
        if entry.is_symlink() || file_type == S_IFLNK {
            return Err(ArchiveError::UnsupportedMember {
                name,
                reason: "symbolic links are not supported".to_string(),
            });
        }
        if file_type != 0 && file_type != S_IFREG && file_type != S_IFDIR {
            return Err(ArchiveError::UnsupportedMember {
                name,
                reason: format!("special file type {:o} is not supported", file_type),
            });
        }

        let name_is_dir = name.ends_with('/');
        if name_is_dir && file_type == S_IFREG {
            return Err(ArchiveError::UnsupportedMember {
                name,
                reason: "directory entry has regular-file mode".to_string(),
            });
        }
        if !name_is_dir && file_type == S_IFDIR {
            return Err(ArchiveError::UnsupportedMember {
                name,
                reason: "regular-file entry has directory mode".to_string(),
            });
        }

        let uncompressed_size = entry.size();
        let compressed_size = entry.compressed_size();
        let crc32 = entry.crc32();

        if entry.is_dir() && uncompressed_size != 0 {
            return Err(ArchiveError::UnsupportedMember {
                name,
                reason: "directory entry has non-zero size".to_string(),
            });
        }

        if uncompressed_size > limits.max_member_bytes {
            return Err(ArchiveError::MemberTooLarge {
                name,
                size: uncompressed_size,
                limit: limits.max_member_bytes,
            });
        }
        total_declared =
            total_declared
                .checked_add(uncompressed_size)
                .ok_or(ArchiveError::TotalTooLarge {
                    total: u64::MAX,
                    limit: limits.max_total_bytes,
                })?;
        if total_declared > limits.max_total_bytes {
            return Err(ArchiveError::TotalTooLarge {
                total: total_declared,
                limit: limits.max_total_bytes,
            });
        }
        check_compression_ratio(
            &name,
            compressed_size,
            uncompressed_size,
            limits.max_compression_ratio,
        )?;

        let basename = member_basename(&name, name_is_dir);
        if !name_is_dir && basename.is_empty() {
            return Err(ArchiveError::InvalidMemberName {
                name,
                reason: "member has no file name".to_string(),
            });
        }

        let is_junk = is_macos_junk(&name);
        let is_document = !name_is_dir && !is_junk && is_document_name(&name);

        if is_document {
            let lowered = basename.to_ascii_lowercase();
            if let Some(other) = basenames.insert(lowered, name.clone()) {
                return Err(ArchiveError::DuplicateDestination { name, other });
            }
        }

        planned.push(PlannedEntry {
            index,
            name,
            basename,
            uncompressed_size,
            compressed_size,
            crc32,
            is_dir: name_is_dir,
            is_junk,
            is_document,
        });
    }

    // Validate every member's content and CRC before publishing anything. For
    // extraction runs, document members are streamed into temporary files in
    // `out_dir` while non-document members are streamed to a sink.
    let mut temps = Vec::new();
    let mut total_actual: u64 = 0;
    for entry in &planned {
        let mut temp = if entry.is_document {
            match out_dir {
                Some(dir) => Some(
                    TempBuilder::new()
                        .prefix(".glue-extract-")
                        .suffix(".tmp")
                        .tempfile_in(dir)
                        .map_err(|source| ArchiveError::Write {
                            path: dir.to_path_buf(),
                            source,
                        })?,
                ),
                None => None,
            }
        } else {
            None
        };

        let reader = archive
            .by_index_with_options(entry.index, zip::ZipReadOptions::new().ignore_crc32(true))
            .map_err(|error| map_member_zip_error(&entry.name, error))?;
        let mut reader = reader;
        let mut hasher = Hasher::new();
        let mut buffer = [0u8; READ_BUFFER_BYTES];
        let mut member_bytes: u64 = 0;

        loop {
            let read = match reader.read(&mut buffer) {
                Ok(read) => read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    return Err(ArchiveError::InvalidZip(format!(
                        "failed to decompress member {:?}: {error}",
                        entry.name
                    )));
                }
            };
            if read == 0 {
                break;
            }
            member_bytes = member_bytes.checked_add(read as u64).ok_or_else(|| {
                ArchiveError::MemberTooLarge {
                    name: entry.name.clone(),
                    size: u64::MAX,
                    limit: limits.max_member_bytes,
                }
            })?;
            if member_bytes > limits.max_member_bytes {
                return Err(ArchiveError::MemberTooLarge {
                    name: entry.name.clone(),
                    size: member_bytes,
                    limit: limits.max_member_bytes,
                });
            }
            total_actual =
                total_actual
                    .checked_add(read as u64)
                    .ok_or(ArchiveError::TotalTooLarge {
                        total: u64::MAX,
                        limit: limits.max_total_bytes,
                    })?;
            if total_actual > limits.max_total_bytes {
                return Err(ArchiveError::TotalTooLarge {
                    total: total_actual,
                    limit: limits.max_total_bytes,
                });
            }
            hasher.update(&buffer[..read]);
            if let Some(temp) = temp.as_mut() {
                temp.write_all(&buffer[..read])
                    .map_err(|source| ArchiveError::Write {
                        path: out_dir.unwrap_or_else(|| Path::new(".")).to_path_buf(),
                        source,
                    })?;
            }
        }

        if member_bytes != entry.uncompressed_size {
            return Err(ArchiveError::InvalidZip(format!(
                "member {:?} size mismatch: declared {} bytes, read {} bytes",
                entry.name, entry.uncompressed_size, member_bytes
            )));
        }
        let computed = hasher.finalize();
        if computed != entry.crc32 {
            return Err(ArchiveError::CrcMismatch {
                name: entry.name.clone(),
            });
        }
        check_compression_ratio(
            &entry.name,
            entry.compressed_size,
            member_bytes,
            limits.max_compression_ratio,
        )?;
        if let Some(temp) = temp {
            temps.push(temp);
        }
    }

    Ok((planned, temps))
}

fn validate_member_name(bytes: &[u8], limits: &ZipLimits) -> Result<String, ArchiveError> {
    let lossy = String::from_utf8_lossy(bytes).into_owned();
    if bytes.is_empty() {
        return Err(ArchiveError::InvalidMemberName {
            name: lossy,
            reason: "empty member name".to_string(),
        });
    }
    if bytes.len() > limits.max_filename_bytes {
        return Err(ArchiveError::InvalidMemberName {
            name: lossy,
            reason: format!(
                "name is {} bytes, exceeding the limit of {} bytes",
                bytes.len(),
                limits.max_filename_bytes
            ),
        });
    }
    let Ok(name) = std::str::from_utf8(bytes) else {
        return Err(ArchiveError::InvalidMemberName {
            name: lossy,
            reason: "member name is not valid UTF-8".to_string(),
        });
    };
    if name.contains('\0') {
        return Err(ArchiveError::InvalidMemberName {
            name: lossy,
            reason: "member name contains a NUL byte".to_string(),
        });
    }
    if name.contains('\\') {
        return Err(ArchiveError::InvalidMemberName {
            name: lossy,
            reason: "member name contains a backslash".to_string(),
        });
    }
    if name.contains(':') {
        return Err(ArchiveError::InvalidMemberName {
            name: lossy,
            reason: "member name contains a colon or drive prefix".to_string(),
        });
    }
    if name.starts_with('/') {
        return Err(ArchiveError::InvalidMemberName {
            name: lossy,
            reason: "member name is absolute".to_string(),
        });
    }

    // Lexical containment check for parent traversal and platform prefixes.
    contained_join(Path::new("root"), Path::new(name)).map_err(|error| {
        ArchiveError::InvalidMemberName {
            name: lossy.clone(),
            reason: error.to_string(),
        }
    })?;

    Ok(name.to_string())
}

fn member_basename(name: &str, is_dir: bool) -> String {
    let trimmed = if is_dir {
        name.strip_suffix('/').unwrap_or(name)
    } else {
        name
    };
    trimmed.rsplit('/').next().unwrap_or(trimmed).to_string()
}

fn is_document_name(name: &str) -> bool {
    let basename = name.rsplit('/').next().unwrap_or(name);
    let extension = Path::new(basename).extension().and_then(|ext| ext.to_str());
    extension.is_some_and(|ext| ext.eq_ignore_ascii_case("doc") || ext.eq_ignore_ascii_case("docx"))
}

fn is_macos_junk(name: &str) -> bool {
    let stripped = name.strip_prefix("./").unwrap_or(name);
    if stripped == "__MACOSX" || stripped.starts_with("__MACOSX/") {
        return true;
    }
    let basename = stripped.rsplit('/').next().unwrap_or(stripped);
    basename.starts_with("._")
}

fn check_compression_ratio(
    name: &str,
    compressed: u64,
    uncompressed: u64,
    limit: f64,
) -> Result<(), ArchiveError> {
    if uncompressed == 0 || limit.is_infinite() {
        return Ok(());
    }
    let ratio = if compressed == 0 {
        f64::INFINITY
    } else {
        uncompressed as f64 / compressed as f64
    };
    if limit.is_nan() || ratio > limit {
        return Err(ArchiveError::CompressionRatioExceeded {
            name: name.to_string(),
            compressed,
            uncompressed,
            ratio,
            limit,
        });
    }
    Ok(())
}
