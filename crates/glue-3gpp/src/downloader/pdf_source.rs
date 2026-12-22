//! Direct PDF release discovery under `/Specs/PDF/<snapshot>/Rel-NN/<series>_series`.
//!
//! `PdfSource` models the legacy FTP object without holding a connection: a
//! caller supplies a listing closure (or a [`RemoteTransport`]) for each
//! operation. Series listings are cached per series after a successful scan,
//! matching the legacy `_series` cache. Missing/permission-denied release
//! directories (permanent transport errors) are treated as empty; transient
//! errors propagate to the caller for archive fallback.

use std::collections::BTreeMap;
use std::sync::{LazyLock, Mutex};

use regex::Regex;

use crate::release::parse_release_dir_letter;
use crate::transport::{RemoteTransport, TransportError};

/// Root directory containing dated PDF snapshots.
pub const PDF_ROOT: &str = "/Specs/PDF";

/// Root directory containing 3GPP spec archives.
pub const ARCHIVE_ROOT: &str = "/Specs/archive";

static PDF_SNAPSHOT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d{4}-\d{2}$").expect("PDF snapshot regex is valid"));

/// True when a directory entry name matches the legacy snapshot pattern
/// `^\d{4}-\d{2}$` (for example `2026-09`).
pub fn is_pdf_snapshot_dir(entry: &str) -> bool {
    PDF_SNAPSHOT_RE.is_match(entry)
}

/// Archive series directory under [`ARCHIVE_ROOT`], e.g. `/Specs/archive/33_series`.
pub fn archive_series_dir(series: &str) -> String {
    format!("{ARCHIVE_ROOT}/{series}_series")
}

/// Archive document directory, e.g. `/Specs/archive/33_series/33.129-1`.
pub fn archive_document_dir(series: &str, series_number: &str, document_number: &str) -> String {
    format!(
        "{}/{}.{}",
        archive_series_dir(series),
        series_number,
        document_number
    )
}

/// Map a PDF listing entry to its basename, matching legacy
/// `list_directory` which strips any directory prefix.
pub fn list_names(
    transport: &dyn RemoteTransport,
    directory: &str,
) -> Result<Vec<String>, TransportError> {
    transport
        .list_dir(directory)
        .map(|entries| entries.into_iter().map(|entry| entry.name).collect())
}

/// A discovered PDF snapshot and its sorted, filtered release directories.
#[derive(Debug)]
pub struct PdfSource {
    snapshot_path: String,
    release_dirs: Vec<String>,
    series_cache: Mutex<BTreeMap<String, BTreeMap<String, String>>>,
}

impl Clone for PdfSource {
    fn clone(&self) -> Self {
        Self::new(self.snapshot_path.clone(), self.release_dirs.clone())
    }
}

impl PartialEq for PdfSource {
    fn eq(&self, other: &Self) -> bool {
        self.snapshot_path == other.snapshot_path && self.release_dirs == other.release_dirs
    }
}

impl Eq for PdfSource {}

impl PdfSource {
    /// Build a source from a snapshot path (for example `/Specs/PDF/2026-09`)
    /// and release directory names (for example `Rel-19`, `Rel-20`).
    pub fn new(snapshot_path: impl Into<String>, release_dirs: Vec<String>) -> Self {
        Self {
            snapshot_path: snapshot_path.into(),
            release_dirs,
            series_cache: Mutex::new(BTreeMap::new()),
        }
    }

    /// Absolute snapshot path (`/Specs/PDF/2026-09`).
    pub fn snapshot_path(&self) -> &str {
        &self.snapshot_path
    }

    /// Snapshot directory name (`2026-09`).
    pub fn snapshot_name(&self) -> &str {
        self.snapshot_path
            .rsplit('/')
            .next()
            .unwrap_or(&self.snapshot_path)
    }

    /// Release directories in selection/scan order (`Rel-19`, `Rel-20`, ...).
    pub fn release_dirs(&self) -> &[String] {
        &self.release_dirs
    }

    /// One series directory for a release dir:
    /// `<snapshot_path>/<release_dir>/<series>_series`.
    pub fn series_dir(&self, release_dir: &str, series: &str) -> String {
        format!("{}/{}/{}_series", self.snapshot_path, release_dir, series)
    }

    /// All series directories in release-dir order.
    pub fn series_dirs(&self, series: &str) -> Vec<String> {
        self.release_dirs
            .iter()
            .map(|release_dir| self.series_dir(release_dir, series))
            .collect()
    }

    /// Document filename prefix (`33129-1-` for series `33`, part `129-1`).
    pub fn document_prefix(series_number: &str, document_number: &str) -> String {
        format!("{series_number}{document_number}-")
    }

    /// Map lowercase-insensitive `.pdf` filenames to full remote paths across
    /// all release dirs for one series.
    ///
    /// Names retain their original case. A missing/permission-denied release
    /// directory (a permanent transport error) is skipped as in legacy
    /// `list_directory_optional`; other errors propagate. Successful results
    /// (including empty maps) are cached per series.
    pub fn for_series_with<F>(
        &self,
        mut list_dir: F,
        series: &str,
    ) -> Result<BTreeMap<String, String>, TransportError>
    where
        F: FnMut(&str) -> Result<Vec<String>, TransportError>,
    {
        if let Some(cached) = self
            .series_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(series)
            .cloned()
        {
            return Ok(cached);
        }

        let mut files = BTreeMap::new();
        for release_dir in &self.release_dirs {
            let directory = self.series_dir(release_dir, series);
            match list_dir(&directory) {
                Ok(entries) => {
                    for name in entries {
                        if name.to_lowercase().ends_with(".pdf") {
                            let remote_path = format!("{directory}/{name}");
                            files.insert(name, remote_path);
                        }
                    }
                }
                Err(TransportError::PermanentStatus { .. }) => continue,
                Err(error) => return Err(error),
            }
        }
        self.series_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(series.to_string(), files.clone());
        Ok(files)
    }

    /// Filter [`Self::for_series_with`] to filenames starting with the
    /// document prefix `<series_number><document_number>-`.
    pub fn for_document_with<F>(
        &self,
        list_dir: F,
        series: &str,
        series_number: &str,
        document_number: &str,
    ) -> Result<BTreeMap<String, String>, TransportError>
    where
        F: FnMut(&str) -> Result<Vec<String>, TransportError>,
    {
        let prefix = Self::document_prefix(series_number, document_number);
        let files = self.for_series_with(list_dir, series)?;
        Ok(files
            .into_iter()
            .filter(|(name, _)| name.starts_with(&prefix))
            .collect())
    }

    /// [`Self::for_series_with`] backed by a [`RemoteTransport`].
    pub fn for_series(
        &self,
        transport: &dyn RemoteTransport,
        series: &str,
    ) -> Result<BTreeMap<String, String>, TransportError> {
        self.for_series_with(|directory| list_names(transport, directory), series)
    }

    /// [`Self::for_document_with`] backed by a [`RemoteTransport`].
    pub fn for_document(
        &self,
        transport: &dyn RemoteTransport,
        series: &str,
        series_number: &str,
        document_number: &str,
    ) -> Result<BTreeMap<String, String>, TransportError> {
        self.for_document_with(
            |directory| list_names(transport, directory),
            series,
            series_number,
            document_number,
        )
    }
}

/// Discover the newest PDF snapshot and matching release directories using a
/// caller-supplied directory lister.
///
/// Any error listing [`PDF_ROOT`] or the selected snapshot returns `None`
/// (archive-conversion fallback). Invalid/non-snapshot entries and invalid
/// release dirs (below `Rel-10`, above `Rel-35`, nonmatching) are skipped.
/// Release dirs are sorted lexicographically. `major_versions` are matched
/// literally against the release letter (use [`crate::downloader::parse_major_versions`]
/// to normalize CLI input to lowercase).
pub fn discover_pdf_source_with<F, E>(
    mut list_dir: F,
    major_versions: &[String],
) -> Option<PdfSource>
where
    F: FnMut(&str) -> Result<Vec<String>, E>,
{
    let entries = list_dir(PDF_ROOT).ok()?;
    let mut snapshots: Vec<String> = entries
        .into_iter()
        .filter(|entry| is_pdf_snapshot_dir(entry))
        .collect();
    snapshots.sort();
    let snapshot = snapshots.pop()?;

    let snapshot_path = format!("{PDF_ROOT}/{snapshot}");
    let entries = list_dir(&snapshot_path).ok()?;
    let mut releases: Vec<String> = entries
        .into_iter()
        .filter(|entry| {
            let Some(letter) = parse_release_dir_letter(entry) else {
                return false;
            };
            if major_versions.is_empty() {
                return true;
            }
            let letter = letter.to_string();
            major_versions.iter().any(|major| major == &letter)
        })
        .collect();
    releases.sort();
    if releases.is_empty() {
        return None;
    }
    Some(PdfSource::new(snapshot_path, releases))
}

/// Discover the newest PDF snapshot and matching release directories through a
/// [`RemoteTransport`]. Any listing error returns `None`.
pub fn discover_pdf_source(
    transport: &dyn RemoteTransport,
    major_versions: &[String],
) -> Option<PdfSource> {
    discover_pdf_source_with(|directory| list_names(transport, directory), major_versions)
}
