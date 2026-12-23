//! Fetch/sync configuration, document selection helpers and remote path rules.
//!
//! Defaults mirror the legacy Spec Butler fetch wrapper and the shared
//! `spec_downloader` flags: latest-only release selection, PDF conversion and
//! purge enabled, extraction disabled, no major-version filter, a 600 second
//! operation time budget and a small bounded archive worker pool.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use glue_3gpp::downloader::{DocConverter, ZipLimits, ARCHIVE_ROOT, PDF_ROOT};
use glue_3gpp::{parse_document, RemoteTransport, TitlePageSource};
use serde::{Deserialize, Serialize};

use crate::store::SpecIndex;

/// Default remote archive root (`/Specs/archive`).
pub const DEFAULT_ARCHIVE_ROOT: &str = ARCHIVE_ROOT;

/// Default remote direct-PDF root (`/Specs/PDF`).
pub const DEFAULT_PDF_ROOT: &str = PDF_ROOT;

/// Default overall fetch/sync time budget and converter timeout in seconds.
pub const DEFAULT_FETCH_TIMEOUT: Duration = Duration::from_secs(600);

/// Default number of archive preparation workers.
pub const DEFAULT_JOBS: usize = 2;

/// Maximum number of characters retained in `FetchStatus.output` and history
/// output (legacy `[-4000:]` slicing).
pub const MAX_OUTPUT_TAIL_CHARS: usize = 4000;

/// Per-operation downloader flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FetchOptions {
    /// Only select the latest version (or latest per requested major version).
    pub latest_only: bool,
    /// Extract `.doc`/`.docx` documents from ZIP archives (without converting
    /// them unless `pdf` is also set).
    pub extract: bool,
    /// Convert extracted documents to PDF and prefer direct PDF releases when
    /// selected.
    pub pdf: bool,
    /// Delete source documents after successful conversion and ZIP archives
    /// after every requested step succeeded.
    pub purge: bool,
    /// Prefer direct PDF files over newer archive versions when both match.
    pub prefer_pdf: bool,
    /// Download and process even when the requested output already exists.
    pub force: bool,
    /// Plan and log without transport calls or archive mutations.
    pub dry_run: bool,
}

impl Default for FetchOptions {
    fn default() -> Self {
        Self {
            latest_only: true,
            extract: false,
            pdf: true,
            purge: true,
            prefer_pdf: false,
            force: false,
            dry_run: false,
        }
    }
}

/// Optional per-run overrides for downloader flags.
///
/// `None` keeps the configured value from [`SpecsFetchSettings`]; `Some`
/// overrides only that flag. Used by `/api/fetch`, the Specs internal API and
/// `glue specs fetch|sync` so callers can change flags without rewriting the
/// role configuration.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FetchFlagOverrides {
    /// Purge intermediates on success (`--purge` / `--no-purge`).
    pub purge: Option<bool>,
    /// Prefer direct PDFs over newer archive versions.
    pub prefer_pdf: Option<bool>,
    /// Download/reprocess even when the output already exists.
    pub force: Option<bool>,
    /// Plan and log without transport calls or archive mutations.
    pub dry_run: Option<bool>,
}

impl FetchFlagOverrides {
    /// True when at least one flag override is set.
    pub fn has_any(&self) -> bool {
        self.purge.is_some()
            || self.prefer_pdf.is_some()
            || self.force.is_some()
            || self.dry_run.is_some()
    }

    /// Apply set overrides to `base`, leaving unset flags untouched.
    pub fn apply(&self, base: FetchOptions) -> FetchOptions {
        FetchOptions {
            purge: self.purge.unwrap_or(base.purge),
            prefer_pdf: self.prefer_pdf.unwrap_or(base.prefer_pdf),
            force: self.force.unwrap_or(base.force),
            dry_run: self.dry_run.unwrap_or(base.dry_run),
            ..base
        }
    }
}

/// Settings for the Specs fetch/sync operations.
///
/// `transport: None` is treated as "no downloader configured" by the service.
/// `converter: None` keeps direct-PDF downloads working and records a
/// `soffice not found` failure for ZIP archives that need conversion.
pub struct SpecsFetchSettings {
    /// Local archive/output directory (legacy `--static`).
    pub archive_dir: PathBuf,
    /// Role state directory used to place the `specs.catalog` lock under
    /// `<state_dir>/locks`. The [`crate::fetch::SpecsOperations`] constructors
    /// populate this from the state directory the service is opened on.
    pub state_dir: PathBuf,
    /// Local title catalog path.
    pub catalog_path: PathBuf,
    /// Remote archive transport; `None` means no downloader is configured.
    pub transport: Option<Arc<dyn RemoteTransport>>,
    /// Document-to-PDF converter; `None` reports `soffice not found` for
    /// archives that require PDF conversion.
    pub converter: Option<Arc<dyn DocConverter>>,
    /// Remote archive root (defaults to `/Specs/archive`).
    pub archive_root: String,
    /// Remote direct-PDF root (defaults to `/Specs/PDF`).
    pub pdf_root: String,
    /// Requested release/major-version filter (`g`, `h`, ...). Empty selects
    /// all releases.
    pub major_versions: Vec<String>,
    /// Only select the latest version (legacy `--latest`).
    pub latest_only: bool,
    /// Extract documents from ZIPs (legacy `--extract`).
    pub extract: bool,
    /// Convert to PDF / use direct PDFs (legacy `--pdf`).
    pub pdf: bool,
    /// Purge intermediates on success (legacy `--purge`).
    pub purge: bool,
    /// Prefer direct PDFs even when an archive has a newer version.
    pub prefer_pdf: bool,
    /// Redownload/reprocess even when outputs exist (legacy `--force`).
    pub force: bool,
    /// Overall operation deadline and per-document conversion timeout.
    pub timeout: Duration,
    /// Number of archive preparation workers.
    pub jobs: usize,
    /// ZIP validation/extraction limits.
    pub zip_limits: ZipLimits,
    /// Plan-and-log dry-run mode (legacy `--dry-run`).
    pub dry_run: bool,
    /// Optional archive index to rescan after a successful non-dry-run
    /// operation.
    pub index: Option<Arc<SpecIndex>>,
    /// Optional series-page source for the post-fetch title catalog refresh.
    /// Defaults to `None` (no title refresh) so direct/test constructors stay
    /// offline; production wiring injects `NativeTitleSource`.
    pub title_source: Option<Arc<dyn TitlePageSource>>,
}

impl Default for SpecsFetchSettings {
    fn default() -> Self {
        Self {
            archive_dir: PathBuf::from("static"),
            state_dir: PathBuf::from("state"),
            catalog_path: PathBuf::from("spec_titles.json"),
            transport: None,
            converter: None,
            archive_root: DEFAULT_ARCHIVE_ROOT.to_owned(),
            pdf_root: DEFAULT_PDF_ROOT.to_owned(),
            major_versions: Vec::new(),
            latest_only: true,
            extract: false,
            pdf: true,
            purge: true,
            prefer_pdf: false,
            force: false,
            timeout: DEFAULT_FETCH_TIMEOUT,
            jobs: DEFAULT_JOBS,
            zip_limits: ZipLimits::default(),
            dry_run: false,
            index: None,
            title_source: None,
        }
    }
}

impl fmt::Debug for SpecsFetchSettings {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SpecsFetchSettings")
            .field("archive_dir", &self.archive_dir)
            .field("state_dir", &self.state_dir)
            .field("catalog_path", &self.catalog_path)
            .field("transport_configured", &self.transport.is_some())
            .field("converter_configured", &self.converter.is_some())
            .field("archive_root", &self.archive_root)
            .field("pdf_root", &self.pdf_root)
            .field("major_versions", &self.major_versions)
            .field("latest_only", &self.latest_only)
            .field("extract", &self.extract)
            .field("pdf", &self.pdf)
            .field("purge", &self.purge)
            .field("prefer_pdf", &self.prefer_pdf)
            .field("force", &self.force)
            .field("timeout", &self.timeout)
            .field("jobs", &self.jobs)
            .field("zip_limits", &self.zip_limits)
            .field("dry_run", &self.dry_run)
            .field("index_configured", &self.index.is_some())
            .field("title_source_configured", &self.title_source.is_some())
            .finish()
    }
}

impl SpecsFetchSettings {
    /// Snapshot the configured downloader flags as [`FetchOptions`].
    pub fn fetch_options(&self) -> FetchOptions {
        FetchOptions {
            latest_only: self.latest_only,
            extract: self.extract,
            pdf: self.pdf,
            purge: self.purge,
            prefer_pdf: self.prefer_pdf,
            force: self.force,
            dry_run: self.dry_run,
        }
    }

    /// Remote archive series directory under the configured archive root.
    pub fn archive_series_dir(&self, series: &str) -> String {
        remote_archive_series_dir(&self.archive_root, series)
    }

    /// Remote archive document directory under the configured archive root.
    pub fn archive_document_dir(
        &self,
        series: &str,
        series_number: &str,
        document_number: &str,
    ) -> String {
        remote_archive_document_dir(&self.archive_root, series, series_number, document_number)
    }
}

/// Remote archive series directory for a configurable archive root:
/// `<archive_root>/<series>_series`.
pub fn remote_archive_series_dir(archive_root: &str, series: &str) -> String {
    format!("{}/{}_series", archive_root.trim_end_matches('/'), series)
}

/// Remote archive document directory:
/// `<archive_root>/<series>_series/<series_number>.<document_number>`.
pub fn remote_archive_document_dir(
    archive_root: &str,
    series: &str,
    series_number: &str,
    document_number: &str,
) -> String {
    format!(
        "{}/{}.{}",
        remote_archive_series_dir(archive_root, series),
        series_number,
        document_number
    )
}

/// Parse a comma-separated release/major-version filter (`h,k`) with the same
/// rules as `SPEC_BUTLER_RELEASES`: tokens are trimmed, lowercased,
/// deduplicated in order, and each non-empty token must be a single ASCII
/// letter or digit. Empty tokens are skipped; empty raw input returns an empty
/// filter (latest overall).
pub fn parse_release_filter(raw: &str) -> Result<Vec<String>, String> {
    let mut versions = Vec::new();
    for token in raw.split(',') {
        let token = token.trim().to_ascii_lowercase();
        if token.is_empty() {
            continue;
        }
        if token.len() != 1 || !token.as_bytes()[0].is_ascii_alphanumeric() {
            return Err(format!(
                "token {token:?} must be a single ASCII letter or digit"
            ));
        }
        if !versions.iter().any(|existing| existing == &token) {
            versions.push(token);
        }
    }
    Ok(versions)
}

/// Split document tokens (`33.117`, `33.129-1`) into a sorted map of series to
/// requested document parts.
///
/// Inputs are usually already validated; the tolerant downloader parser is
/// used here so auto-discovered archive document keys (including forms such
/// as `33.12`) can still be fetched the way the legacy downloader accepted
/// them.
pub fn group_documents_by_series(
    documents: &[String],
) -> Result<BTreeMap<String, Vec<String>>, String> {
    let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for token in documents {
        let spec = parse_document(token)
            .map_err(|error| format!("invalid document '{token}': {error}"))?;
        let parts = grouped.entry(spec.series().to_owned()).or_default();
        if !parts.iter().any(|part| part == spec.part()) {
            parts.push(spec.part().to_owned());
        }
    }
    Ok(grouped)
}

/// Filter archive series listing entries to the requested documents.
///
/// Matches the legacy loop: entries starting with `.` or without a `.` are
/// ignored, the first `.` splits `(series_number, document_number)`, an empty
/// requested list means all documents in the series, and the result is sorted
/// by `(series_number, document_number)`.
pub fn filter_series_documents(
    entries: &[String],
    requested_documents: &[String],
) -> Vec<(String, String)> {
    let all = requested_documents.is_empty();
    let mut documents = Vec::new();
    for entry in entries {
        if entry.starts_with('.') {
            continue;
        }
        let Some((series_number, document_number)) = entry.split_once('.') else {
            continue;
        };
        if all
            || requested_documents
                .iter()
                .any(|requested| requested == document_number)
        {
            documents.push((series_number.to_owned(), document_number.to_owned()));
        }
    }
    documents.sort();
    documents
}

/// Normalize a list of document numbers strictly, sorting and deduplicating
/// the way the legacy fetch/sync callers do.
///
/// Empty input returns the legacy `no document numbers given` error; invalid
/// entries are reported with `invalid document number(s): ...`.
pub fn normalize_document_numbers(
    tokens: impl IntoIterator<Item = String>,
) -> Result<Vec<String>, String> {
    let numbers: BTreeSet<String> = tokens
        .into_iter()
        .map(|token| token.trim().to_owned())
        .filter(|token| !token.is_empty())
        .collect();
    if numbers.is_empty() {
        return Err("no document numbers given".to_owned());
    }
    let invalid: Vec<&str> = numbers
        .iter()
        .filter(|number| glue_3gpp::validate_document_number(number).is_err())
        .map(String::as_str)
        .collect();
    if !invalid.is_empty() {
        return Err(format!(
            "invalid document number(s): {}",
            invalid.join(", ")
        ));
    }
    Ok(numbers.into_iter().collect())
}
