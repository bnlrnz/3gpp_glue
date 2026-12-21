//! Specs archive discovery and entry building.
//!
//! The archive is a flat directory of `.pdf`, `.doc` and `.docx` files.
//! Discovery and entry construction mirror the legacy Spec Butler:
//! hidden names and unsupported suffixes are ignored, a `.doc`/`.docx` file
//! is a fallback only when no PDF with the same case-sensitive stem exists,
//! catalog metadata is joined by parsed document key, duplicate and latest
//! flags are marked per document group, and entries use the legacy sort key.

use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use glue_3gpp::{
    archive_format, duplicate_rank, entry_sort_key, parse_spec_filename, parse_version,
    ArchiveFormat, Catalog, EntrySortKey, Release, VersionTuple,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// One archive file discovered before catalog joining and marking.
#[derive(Debug, Clone, PartialEq)]
pub struct ArchiveFile {
    pub filename: String,
    pub size: u64,
    pub mtime: f64,
}

impl ArchiveFile {
    /// Construct pure archive-file metadata for [`build_entries`].
    pub fn new(filename: impl Into<String>, size: u64, mtime: f64) -> Self {
        Self {
            filename: filename.into(),
            size,
            mtime,
        }
    }
}

/// Errors from scanning an archive directory or reading file metadata.
#[derive(Debug, Error)]
pub enum ArchiveError {
    #[error("cannot read archive directory {path}: {source}")]
    ReadDir {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("cannot read metadata for {path}: {source}")]
    Metadata {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// One index entry. Serialized field names, order and values match the
/// legacy Spec Butler `SpecEntry.to_dict()` JSON shape.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpecEntry {
    pub filename: String,
    pub format: String,
    pub fallback: bool,
    pub doc_key: String,
    pub doc_number: String,
    pub doc_type: String,
    pub title: String,
    pub display_title: String,
    pub release: Option<u32>,
    pub release_label: String,
    pub version: Option<String>,
    pub version_label: String,
    pub version_code: String,
    pub series: String,
    pub latest: bool,
    pub duplicate: bool,
    pub size: u64,
    pub mtime: f64,
    pub url: String,
}

impl SpecEntry {
    /// Version sort tuple reconstructed from the entry's version code.
    pub fn version_tuple(&self) -> Option<VersionTuple> {
        if self.version_code.is_empty() {
            None
        } else {
            parse_version(&self.version_code).tuple
        }
    }

    /// Legacy `(doc_key or "~", -release, -major, -patch, duplicate_rank,
    /// filename)` sort key.
    pub fn sort_key(&self) -> EntrySortKey {
        entry_sort_key(&self.doc_key, self.version_tuple(), &self.filename)
    }
}

/// Static-file URL for an archive filename, matching Python
/// `f"/static/{urllib.parse.quote(filename)}"` with its default `safe="/"`.
pub fn static_url(filename: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";

    let mut output = String::with_capacity("/static/".len() + filename.len());
    output.push_str("/static/");
    for &byte in filename.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/') {
            output.push(char::from(byte));
        } else {
            output.push('%');
            output.push(char::from(HEX[usize::from(byte >> 4)]));
            output.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    output
}

fn entry_format(filename: &str) -> String {
    match archive_format(filename) {
        Some(ArchiveFormat::Pdf) => "pdf".to_owned(),
        // Legacy `_format_of` collapses both `.doc` and `.docx` to "docx"
        // in the public JSON shape; preserve that compatibility.
        Some(ArchiveFormat::Doc | ArchiveFormat::Docx) => "docx".to_owned(),
        None => {
            // Pure callers may pass a non-archive filename; mirror the legacy
            // suffix fallback (`suffix or "pdf"`).
            let extension = Path::new(filename)
                .extension()
                .and_then(|value| value.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if extension.is_empty() {
                "pdf".to_owned()
            } else {
                extension
            }
        }
    }
}

fn release_label(release: Option<u32>) -> String {
    release
        .and_then(|value| u8::try_from(value).ok())
        .and_then(Release::from_number)
        .map(Release::label)
        .unwrap_or_default()
}

/// Build marked, sorted entries from archive files and a title catalog.
///
/// Input order does not affect the result: grouping and marking are
/// order-independent and the final entries are sorted by the legacy key.
pub fn build_entries<I, F, C>(files: I, catalog: C) -> Vec<SpecEntry>
where
    I: IntoIterator<Item = F>,
    F: Borrow<ArchiveFile>,
    C: Borrow<Catalog>,
{
    let catalog = catalog.borrow();
    let mut entries = Vec::new();
    for file in files {
        let file = file.borrow();
        let filename = &file.filename;
        let parsed = parse_spec_filename(filename);

        let (doc_key, series, version_code, release, version) = match &parsed {
            Some(parsed) => (
                parsed.doc_key().to_owned(),
                parsed.series().to_owned(),
                parsed.version_code().to_owned(),
                parsed.release().map(u32::from),
                parsed.version().map(str::to_owned),
            ),
            None => (String::new(), String::new(), String::new(), None, None),
        };

        let catalog_entry = catalog.specs.get(&doc_key);
        let title = catalog_entry
            .map(|entry| entry.title.trim().to_owned())
            .unwrap_or_default();
        let doc_type = catalog_entry
            .map(|entry| entry.doc_type.trim().to_owned())
            .unwrap_or_default();
        let doc_number = if doc_key.is_empty() {
            filename.clone()
        } else {
            format!("{doc_type} {doc_key}").trim().to_owned()
        };

        let format = entry_format(filename);
        let fallback = format != "pdf";
        let display_title = if title.is_empty() {
            filename.clone()
        } else {
            title.clone()
        };
        let release_label = release_label(release);
        let version_label = version
            .clone()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| version_code.clone());

        entries.push(SpecEntry {
            filename: filename.clone(),
            format,
            fallback,
            doc_key,
            doc_number,
            doc_type,
            title,
            display_title,
            release,
            release_label,
            version,
            version_label,
            version_code,
            series,
            latest: false,
            duplicate: false,
            size: file.size,
            mtime: file.mtime,
            url: static_url(filename),
        });
    }

    mark_versions(entries)
}

fn compare_duplicate_preference(
    entries: &[SpecEntry],
    left: usize,
    right: usize,
) -> std::cmp::Ordering {
    let left_entry = &entries[left];
    let right_entry = &entries[right];
    (
        duplicate_rank(&left_entry.filename),
        left_entry.filename.as_str(),
    )
        .cmp(&(
            duplicate_rank(&right_entry.filename),
            right_entry.filename.as_str(),
        ))
}

/// Mark duplicate and latest flags per document group, then sort with the
/// legacy entry sort key.
pub fn mark_versions(mut entries: Vec<SpecEntry>) -> Vec<SpecEntry> {
    let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, entry) in entries.iter().enumerate() {
        let key = if entry.doc_key.is_empty() {
            entry.filename.clone()
        } else {
            entry.doc_key.clone()
        };
        groups.entry(key).or_default().push(index);
    }

    let version_tuples: Vec<Option<VersionTuple>> =
        entries.iter().map(SpecEntry::version_tuple).collect();

    for indices in groups.values() {
        let mut by_version: HashMap<String, Vec<usize>> = HashMap::new();
        for &index in indices {
            let code = entries[index].version_code.clone();
            if !code.is_empty() {
                by_version.entry(code).or_default().push(index);
            }
        }

        let mut duplicate_names: HashSet<String> = HashSet::new();
        for same_version in by_version.values() {
            if same_version.len() < 2 {
                continue;
            }
            let canonical = *same_version
                .iter()
                .min_by(|left, right| compare_duplicate_preference(&entries, **left, **right))
                .expect("same-version group is non-empty");
            let canonical_name = entries[canonical].filename.clone();
            for &index in same_version {
                if entries[index].filename != canonical_name {
                    duplicate_names.insert(entries[index].filename.clone());
                }
            }
        }

        let versioned: Vec<usize> = indices
            .iter()
            .copied()
            .filter(|&index| version_tuples[index].is_some())
            .collect();
        let mut latest_names: HashSet<String> = HashSet::new();
        if !versioned.is_empty() {
            let newest = versioned
                .iter()
                .filter_map(|&index| version_tuples[index])
                .max()
                .expect("versioned group has a tuple");
            let candidates: Vec<usize> = indices
                .iter()
                .copied()
                .filter(|&index| version_tuples[index] == Some(newest))
                .collect();
            let canonical_candidates: Vec<usize> = candidates
                .iter()
                .copied()
                .filter(|&index| !duplicate_names.contains(&entries[index].filename))
                .collect();
            let pool = if canonical_candidates.is_empty() {
                &candidates
            } else {
                &canonical_candidates
            };
            let winner = *pool
                .iter()
                .min_by(|left, right| compare_duplicate_preference(&entries, **left, **right))
                .expect("latest candidate pool is non-empty");
            latest_names.insert(entries[winner].filename.clone());
        } else if entries[indices[0]].doc_key.is_empty() {
            // Unparsed entries never receive a latest badge.
        } else {
            let winner = *indices
                .iter()
                .min_by(|left, right| compare_duplicate_preference(&entries, **left, **right))
                .expect("document group is non-empty");
            latest_names.insert(entries[winner].filename.clone());
        }

        for &index in indices {
            let filename = entries[index].filename.clone();
            entries[index].duplicate = duplicate_names.contains(&filename);
            entries[index].latest = latest_names.contains(&filename);
        }
    }

    entries.sort_by(|left, right| {
        left.sort_key()
            .cmp(&right.sort_key())
            .then_with(|| left.size.cmp(&right.size))
            .then_with(|| left.mtime.total_cmp(&right.mtime))
    });
    entries
}

fn mtime_seconds(metadata: &fs::Metadata) -> io::Result<f64> {
    let modified = metadata.modified()?;
    Ok(match modified.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_secs_f64(),
        Err(error) => -error.duration().as_secs_f64(),
    })
}

/// Discover top-level archive files in `dir` with the legacy rules:
///
/// - regular files only (directories are ignored; symlinks follow the target
///   like the legacy `Path.is_file()`);
/// - names starting with `.` are hidden and ignored;
/// - only case-insensitive `.pdf`, `.doc` and `.docx` suffixes are considered;
/// - a `.doc`/`.docx` file is kept only when no `.pdf` has the exact same
///   case-sensitive stem.
///
/// Returned files are sorted by filename.
pub fn discover_archive_files(dir: impl AsRef<Path>) -> Result<Vec<ArchiveFile>, ArchiveError> {
    let dir = dir.as_ref();
    let entries = fs::read_dir(dir).map_err(|source| ArchiveError::ReadDir {
        path: dir.to_path_buf(),
        source,
    })?;

    let mut candidates: Vec<(String, String, ArchiveFormat, ArchiveFile)> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| ArchiveError::ReadDir {
            path: dir.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        let file_name = entry.file_name();
        let Some(filename) = file_name.to_str() else {
            continue;
        };
        if filename.starts_with('.') {
            continue;
        }
        let Some(format) = archive_format(filename) else {
            continue;
        };
        let metadata = fs::metadata(&path).map_err(|source| ArchiveError::Metadata {
            path: path.clone(),
            source,
        })?;
        if !metadata.is_file() {
            continue;
        }
        let mtime = mtime_seconds(&metadata).map_err(|source| ArchiveError::Metadata {
            path: path.clone(),
            source,
        })?;
        let stem = Path::new(filename)
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or(filename)
            .to_owned();
        candidates.push((
            filename.to_owned(),
            stem,
            format,
            ArchiveFile {
                filename: filename.to_owned(),
                size: metadata.len(),
                mtime,
            },
        ));
    }

    let pdf_stems: HashSet<String> = candidates
        .iter()
        .filter(|(_, _, format, _)| *format == ArchiveFormat::Pdf)
        .map(|(_, stem, _, _)| stem.clone())
        .collect();

    let mut files: Vec<ArchiveFile> = candidates
        .into_iter()
        .filter(|(_, stem, format, _)| *format == ArchiveFormat::Pdf || !pdf_stems.contains(stem))
        .map(|(_, _, _, file)| file)
        .collect();
    files.sort_by(|left, right| left.filename.cmp(&right.filename));
    Ok(files)
}

/// Scan an archive directory and build marked, sorted entries.
pub fn scan_archive_dir(
    dir: impl AsRef<Path>,
    catalog: impl Borrow<Catalog>,
) -> Result<Vec<SpecEntry>, ArchiveError> {
    let files = discover_archive_files(dir)?;
    Ok(build_entries(files, catalog.borrow()))
}
