//! SCAS ZIP archive selection, safe extraction and document ingestion pipeline
//! (S3-04).
//!
//! This module ports the legacy `zip2database.py` flow onto the shared safe
//! archive layer and the IR-backed parser/writer:
//!
//! 1. [`extract_spec`] validates every ZIP member (names, containment, member
//!    type, entry/size/ratio limits and CRC32) and extracts `.doc`/`.docx`
//!    documents into a private temporary directory, skipping macOS junk.
//! 2. [`select_document`] chooses the archive document with the legacy rules:
//!    case-insensitive stem match against the archive stem, then a basename
//!    matching the legacy `^\d{5}` / `^\d{2}.\d{3}` patterns (the `.` is the
//!    legacy regex wildcard), then the sole candidate. Non-chosen, non-junk
//!    members produce the legacy `Invalid file [...]` warning in the outcome.
//! 3. The chosen draft is renamed to the canonical archive stem
//!    (`<archive_stem>.docx`). Legacy `.doc` input requires an injected
//!    [`DocxConverter`]; no converter is discovered or spawned implicitly. The
//!    converter boundary validates the source/output paths and the converted
//!    file is renamed to the canonical name.
//! 4. The canonical DOCX is parsed to the structured IR and then with the SCAS
//!    field parser using the canonical `<archive_stem>.md` metadata name. Only
//!    after extraction, conversion, IR parsing and metadata derivation succeed
//!    is the database opened and written.
//!
//! Parity and reliability notes:
//!
//! - [`archive_stem`] reproduces the legacy
//!   `"".join(name.split(".")[:-1])` join (with an empty separator), so
//!   `33129-1-020.zip` becomes `33129-1-020` and `a.b.zip` becomes `ab`.
//! - Parser and writer warnings/info lines are returned in the structured
//!   outcome; this module never prints and never installs a logger.
//! - Each archive is written inside a SQLite transaction. The legacy writer
//!   committed per row and could leave a partial document on a failed row; the
//!   transaction here is strictly safer and leaves no partial per-archive
//!   write. Full-database atomic rebuilds remain S3-05.
//! - Temporary extraction/conversion files live in a `TempDir` and are removed
//!   on success and failure.

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use glue_3gpp::downloader::archive::{extract_spec, ArchiveError, ZipLimits};
use regex::Regex;
use serde::{Deserialize, Serialize};
use tempfile::tempdir;
use thiserror::Error;

use crate::doc_convert::{convert_doc_to_docx, DocConvertError, DocxConverter};
use crate::docx::parse_docx_file;
use crate::ingest::{
    derive_doc_metadata, ingest_document, DocMetadata, DocMetadataInput, IngestError, IngestOutcome,
};
use crate::ir::IrError;
use crate::parser::{parse_ir_with_doc_file, ScasDocument, ScasParseResult, ScasParseWarning};

/// Default timeout passed to a configured [`DocxConverter`] for `.doc` input.
pub const DEFAULT_CONVERSION_TIMEOUT: Duration = Duration::from_secs(120);

/// Whether `name` is a macOS resource fork / metadata member in a ZIP archive.
///
/// Matches the legacy `PurePosixPath(name).parts` rule: any POSIX path
/// component equal to `__MACOSX`, or a basename starting with `._`.
pub fn is_macos_junk(name: &str) -> bool {
    let trimmed = name.trim_end_matches('/');
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.split('/').any(|component| component == "__MACOSX") {
        return true;
    }
    let basename = trimmed.rsplit('/').next().unwrap_or(trimmed);
    basename.starts_with("._")
}

/// Derive the canonical archive stem exactly like legacy `zip2database.py`:
/// `"".join(file_name.split(".")[:-1])`.
///
/// Only the final path component is considered. For example
/// `33129-1-020.zip` -> `33129-1-020`, while `a.b.zip` -> `ab` and a filename
/// without a dot yields an empty string.
pub fn archive_stem(path: impl AsRef<Path>) -> String {
    let path = path.as_ref();
    let name = match path.file_name() {
        Some(name) => name.to_string_lossy().into_owned(),
        None => path.to_string_lossy().into_owned(),
    };
    let mut parts: Vec<&str> = name.split('.').collect();
    parts.pop();
    parts.join("")
}

/// Select the `.doc`/`.docx` document member from archive member names.
///
/// Directory entries, macOS junk and non-document files are ignored. Among the
/// remaining candidates:
///
/// 1. a member whose file stem equals `output_stem` case-insensitively wins;
/// 2. otherwise the first candidate whose basename starts with the legacy
///    `^\d{5}` or `^\d{2}.\d{3}` pattern wins (the `.` is a regex wildcard, as
///    in the legacy implementation);
/// 3. otherwise a sole candidate is chosen;
/// 4. otherwise `None` is returned.
pub fn select_document(names: &[String], output_stem: &str) -> Option<String> {
    let docs: Vec<&String> = names
        .iter()
        .filter(|name| is_document_candidate(name))
        .collect();
    for name in &docs {
        if let Some(stem) = posix_file_stem(name) {
            if stem.eq_ignore_ascii_case(output_stem) {
                return Some((*name).clone());
            }
        }
    }
    for name in &docs {
        let basename = posix_basename(name);
        if numbered_document_re().is_match(basename) || dotted_document_re().is_match(basename) {
            return Some((*name).clone());
        }
    }
    if docs.len() == 1 {
        return Some(docs[0].clone());
    }
    None
}

fn posix_basename(name: &str) -> &str {
    let trimmed = name.trim_end_matches('/');
    trimmed.rsplit('/').next().unwrap_or(trimmed)
}

fn is_document_name(name: &str) -> bool {
    let basename = posix_basename(name);
    let extension = Path::new(basename).extension().and_then(|ext| ext.to_str());
    extension.is_some_and(|ext| ext.eq_ignore_ascii_case("doc") || ext.eq_ignore_ascii_case("docx"))
}

fn is_document_candidate(name: &str) -> bool {
    !name.ends_with('/') && !is_macos_junk(name) && is_document_name(name)
}

fn posix_file_stem(name: &str) -> Option<&str> {
    let basename = posix_basename(name);
    Path::new(basename)
        .file_stem()
        .and_then(|stem| stem.to_str())
}

fn document_suffix(name: &str) -> Option<String> {
    let basename = posix_basename(name);
    Path::new(basename)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| format!(".{}", ext.to_ascii_lowercase()))
}

fn numbered_document_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\d{5}").expect("static numbered document regex must compile"))
}

fn dotted_document_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\d{2}.\d{3}").expect("static dotted document regex must compile")
    })
}

/// Options controlling ZIP extraction, `.doc` conversion and DB ingestion.
pub struct ZipIngestOptions<'a> {
    /// Converter used only for legacy `.doc` members. When `None`, an archive
    /// containing a `.doc` document fails with
    /// [`ZipIngestError::MissingConverter`]; nothing is spawned implicitly.
    pub converter: Option<&'a dyn DocxConverter>,
    /// Timeout passed to the converter for each `.doc` conversion.
    pub conversion_timeout: Duration,
    /// Limits applied while validating and extracting the ZIP archive.
    pub limits: ZipLimits,
}

impl Default for ZipIngestOptions<'_> {
    fn default() -> Self {
        Self {
            converter: None,
            conversion_timeout: DEFAULT_CONVERSION_TIMEOUT,
            limits: ZipLimits::default(),
        }
    }
}

impl<'a> ZipIngestOptions<'a> {
    /// Creates options with an injected `.doc` converter.
    pub fn with_converter(converter: &'a dyn DocxConverter) -> Self {
        Self {
            converter: Some(converter),
            ..Self::default()
        }
    }

    /// Sets the `.doc` converter.
    pub fn converter(mut self, converter: &'a dyn DocxConverter) -> Self {
        self.converter = Some(converter);
        self
    }

    /// Sets the conversion timeout.
    pub fn conversion_timeout(mut self, timeout: Duration) -> Self {
        self.conversion_timeout = timeout;
        self
    }

    /// Sets the ZIP validation/extraction limits.
    pub fn limits(mut self, limits: ZipLimits) -> Self {
        self.limits = limits;
        self
    }
}

impl fmt::Debug for ZipIngestOptions<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ZipIngestOptions")
            .field("converter", &self.converter.map(|_| "<dyn DocxConverter>"))
            .field("conversion_timeout", &self.conversion_timeout)
            .field("limits", &self.limits)
            .finish()
    }
}

/// Typed errors from the SCAS ZIP ingestion pipeline.
#[derive(Debug, Error)]
pub enum ZipIngestError {
    /// ZIP validation or safe extraction failed.
    #[error("SCAS ZIP archive error: {0}")]
    Archive(#[from] ArchiveError),

    /// DOCX IR parsing failed.
    #[error("SCAS document IR error: {0}")]
    Ir(#[from] IrError),

    /// Legacy `.doc` conversion failed.
    #[error("SCAS document conversion error: {0}")]
    Convert(#[from] DocConvertError),

    /// SCAS metadata derivation or database ingestion failed.
    #[error("SCAS ingest error: {0}")]
    Ingest(#[from] IngestError),

    /// A SQLite transaction or statement failed.
    #[error("SCAS SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    /// A filesystem operation failed.
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    /// No `.doc`/`.docx` member could be selected from the archive.
    #[error("no .doc/.docx document selected in {archive}")]
    NoDocumentSelected { archive: PathBuf },

    /// The archive stem is empty, so no canonical document name can be made.
    #[error("archive path has no usable archive stem: {path}")]
    InvalidArchiveName { path: PathBuf },

    /// The selected document had a suffix other than `.doc`/`.docx`.
    #[error("unsupported document suffix {suffix:?} in {archive}")]
    UnsupportedSuffix { archive: PathBuf, suffix: String },

    /// A `.doc` archive was given without a configured converter.
    #[error("legacy .doc conversion requires a configured DocxConverter: {member} in {archive}")]
    MissingConverter { archive: PathBuf, member: String },

    /// The prepared canonical document is not a regular `.docx` file.
    #[error("prepared document output is not a regular .docx file: {path}")]
    InvalidDocumentOutput { path: PathBuf },
}

/// Result of ingesting one SCAS ZIP archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZipIngestOutcome {
    /// Input archive path.
    pub archive: PathBuf,
    /// Canonical archive stem derived from the input filename.
    pub archive_stem: String,
    /// Original ZIP member name chosen as the document.
    pub selected_member: String,
    /// Derived document id (also present in `metadata` and `ingest_outcome`).
    pub doc_id: String,
    /// Metadata derived from `<archive_stem>.md`.
    pub metadata: DocMetadata,
    /// Parsed SCAS document.
    pub document: ScasDocument,
    /// Structured parser warnings.
    pub parse_warnings: Vec<ScasParseWarning>,
    /// Append-only writer outcome.
    pub ingest_outcome: IngestOutcome,
    /// Human-readable info log lines (rename info plus writer info logs).
    pub logs: Vec<String>,
    /// Human-readable warnings (legacy invalid-file lines, parser and writer
    /// warnings).
    pub warnings: Vec<String>,
}

/// One archive result inside a directory run.
#[derive(Debug)]
pub struct ZipArchiveResult {
    /// Archive path that was processed.
    pub archive: PathBuf,
    /// Ingestion outcome or typed error.
    pub result: Result<ZipIngestOutcome, ZipIngestError>,
}

impl ZipArchiveResult {
    /// Whether this archive was ingested successfully.
    pub fn is_success(&self) -> bool {
        self.result.is_ok()
    }

    /// Legacy-style error line for a failed archive, if any.
    pub fn error_line(&self) -> Option<String> {
        self.result
            .as_ref()
            .err()
            .map(|error| format!("{}: {error}", self.archive.display()))
    }
}

/// Aggregate result of [`ingest_zip_dir`].
#[derive(Debug)]
pub struct ZipDirOutcome {
    /// Per-archive results in sorted archive-name order.
    pub results: Vec<ZipArchiveResult>,
    /// Number of `*.zip` archives processed.
    pub processed: usize,
    /// Number of archives ingested successfully.
    pub succeeded: usize,
    /// Number of archives that failed (a failed archive does not stop the run).
    pub failed: usize,
    /// One error line per failed archive, in sorted order.
    pub errors: Vec<String>,
}

impl ZipDirOutcome {
    /// Whether every processed archive succeeded.
    pub fn is_success(&self) -> bool {
        self.failed == 0
    }
}

struct PreparedDocument {
    parsed: ScasParseResult,
    selected_member: String,
    warnings: Vec<String>,
    logs: Vec<String>,
}

/// Ingest one SCAS ZIP archive into the database at `db_path`.
///
/// Extraction, format conversion, IR parsing and metadata derivation all occur
/// in a temporary directory before the database is opened. The canonical DOCX
/// is named `<archive_stem>.docx` and parser metadata comes from
/// `<archive_stem>.md`, so draft members such as `s3i260772.docx` in
/// `33129-1-020.zip` are ingested as `33129-1-020`.
pub fn ingest_zip(
    archive_path: impl AsRef<Path>,
    db_path: impl AsRef<Path>,
    options: &ZipIngestOptions<'_>,
) -> Result<ZipIngestOutcome, ZipIngestError> {
    let archive_path = archive_path.as_ref();
    let db_path = db_path.as_ref();
    let stem = archive_stem(archive_path);
    if stem.is_empty() {
        return Err(ZipIngestError::InvalidArchiveName {
            path: archive_path.to_path_buf(),
        });
    }

    let prepared = prepare_document(archive_path, &stem, options)?;
    let doc_file = format!("{stem}.md");
    let metadata = derive_doc_metadata(&doc_file, &DocMetadataInput::default())?;

    let PreparedDocument {
        parsed,
        selected_member,
        warnings: selection_warnings,
        mut logs,
    } = prepared;
    let ScasParseResult {
        document,
        warnings: parse_warnings,
    } = parsed;

    let mut conn = glue_core::db::open(db_path).map_err(IngestError::Database)?;
    let tx = conn.transaction()?;
    let ingest_outcome = ingest_document(&tx, &document, &DocMetadataInput::default())?;
    tx.commit()?;

    logs.extend(ingest_outcome.info_logs.iter().cloned());
    let mut warnings = selection_warnings;
    warnings.extend(parse_warnings.iter().map(ToString::to_string));
    warnings.extend(ingest_outcome.warnings.iter().map(ToString::to_string));

    let doc_id = metadata.doc_id.clone();
    Ok(ZipIngestOutcome {
        archive: archive_path.to_path_buf(),
        archive_stem: stem,
        selected_member,
        doc_id,
        metadata,
        document,
        parse_warnings,
        ingest_outcome,
        logs,
        warnings,
    })
}

/// Process every `*.zip` entry in `dir`, sorted lexicographically by entry
/// name, continuing after per-archive failures.
///
/// Non-`.zip` entries and directories are ignored. Each archive is ingested
/// with [`ingest_zip`]; failures are recorded in [`ZipArchiveResult`] and
/// [`ZipDirOutcome::errors`] while subsequent archives are still processed.
pub fn ingest_zip_dir(
    dir: impl AsRef<Path>,
    db_path: impl AsRef<Path>,
    options: &ZipIngestOptions<'_>,
) -> Result<ZipDirOutcome, ZipIngestError> {
    let dir = dir.as_ref();
    let db_path = db_path.as_ref();
    let read_dir = fs::read_dir(dir).map_err(|source| ZipIngestError::Io {
        path: dir.to_path_buf(),
        source,
    })?;

    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    for entry in read_dir {
        let entry = entry.map_err(|source| ZipIngestError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if !name.ends_with(".zip") {
            continue;
        }
        let file_type = entry.file_type().map_err(|source| ZipIngestError::Io {
            path: entry.path(),
            source,
        })?;
        if file_type.is_dir() {
            continue;
        }
        entries.push((name.to_string(), entry.path()));
    }
    entries.sort_by(|left, right| left.0.cmp(&right.0));

    let mut results = Vec::with_capacity(entries.len());
    let mut succeeded = 0usize;
    let mut failed = 0usize;
    let mut errors = Vec::new();
    for (_, path) in entries {
        let result = ingest_zip(&path, db_path, options);
        match &result {
            Ok(_) => succeeded += 1,
            Err(error) => {
                failed += 1;
                errors.push(format!("{}: {error}", path.display()));
            }
        }
        results.push(ZipArchiveResult {
            archive: path,
            result,
        });
    }

    let processed = results.len();
    Ok(ZipDirOutcome {
        results,
        processed,
        succeeded,
        failed,
        errors,
    })
}

fn prepare_document(
    archive_path: &Path,
    stem: &str,
    options: &ZipIngestOptions<'_>,
) -> Result<PreparedDocument, ZipIngestError> {
    let work_dir = tempdir().map_err(|source| ZipIngestError::Io {
        path: std::env::temp_dir(),
        source,
    })?;
    let extracted = extract_spec(archive_path, work_dir.path(), &options.limits)?;

    let names: Vec<String> = extracted
        .entries
        .iter()
        .filter(|entry| !entry.is_dir && !entry.is_junk)
        .map(|entry| entry.name.clone())
        .collect();
    let chosen =
        select_document(&names, stem).ok_or_else(|| ZipIngestError::NoDocumentSelected {
            archive: archive_path.to_path_buf(),
        })?;

    let chosen_index = extracted
        .members
        .iter()
        .position(|member| member == &chosen)
        .ok_or_else(|| ZipIngestError::NoDocumentSelected {
            archive: archive_path.to_path_buf(),
        })?;
    let chosen_path = extracted.paths[chosen_index].clone();

    let mut warnings = Vec::new();
    for fname in &names {
        if fname != &chosen {
            warnings.push(format!(
                "Invalid file [{fname}] found unzipping {}.",
                archive_path.display()
            ));
        }
    }

    // Ignore/remove the other extracted documents; the whole work dir is a
    // TempDir, but dropping unused files early keeps the work directory small
    // and avoids canonical-name collisions.
    for (member, path) in extracted.members.iter().zip(extracted.paths.iter()) {
        if member != &chosen {
            let _ = fs::remove_file(path);
        }
    }

    let suffix = document_suffix(&chosen).ok_or_else(|| ZipIngestError::UnsupportedSuffix {
        archive: archive_path.to_path_buf(),
        suffix: String::new(),
    })?;
    let mut logs = Vec::new();
    let canonical_leaf = format!("{stem}{suffix}");
    if chosen != canonical_leaf {
        logs.push(format!("Renaming document {chosen} -> {canonical_leaf}"));
    }

    let canonical_path = work_dir.path().join(format!("{stem}.docx"));
    match suffix.as_str() {
        ".docx" => {
            replace_with_source(&chosen_path, &canonical_path)?;
        }
        ".doc" => {
            let converter = options
                .converter
                .ok_or_else(|| ZipIngestError::MissingConverter {
                    archive: archive_path.to_path_buf(),
                    member: chosen.clone(),
                })?;
            let produced =
                convert_doc_to_docx(converter, &chosen_path, options.conversion_timeout)?;
            replace_with_source(&produced, &canonical_path)?;
            let _ = fs::remove_file(&chosen_path);
        }
        other => {
            return Err(ZipIngestError::UnsupportedSuffix {
                archive: archive_path.to_path_buf(),
                suffix: other.to_string(),
            });
        }
    }

    let output_metadata =
        fs::symlink_metadata(&canonical_path).map_err(|source| ZipIngestError::Io {
            path: canonical_path.clone(),
            source,
        })?;
    if !output_metadata.file_type().is_file() {
        return Err(ZipIngestError::InvalidDocumentOutput {
            path: canonical_path,
        });
    }

    let ir = parse_docx_file(&canonical_path)?;
    let parsed = parse_ir_with_doc_file(&ir, format!("{stem}.md"));

    Ok(PreparedDocument {
        parsed,
        selected_member: chosen,
        warnings,
        logs,
    })
}

fn replace_with_source(source: &Path, destination: &Path) -> Result<(), ZipIngestError> {
    if source == destination {
        return Ok(());
    }
    match fs::symlink_metadata(destination) {
        Ok(metadata) if metadata.file_type().is_file() || metadata.file_type().is_symlink() => {
            fs::remove_file(destination).map_err(|error| ZipIngestError::Io {
                path: destination.to_path_buf(),
                source: error,
            })?;
        }
        Ok(_) => {
            return Err(ZipIngestError::InvalidDocumentOutput {
                path: destination.to_path_buf(),
            });
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(ZipIngestError::Io {
                path: destination.to_path_buf(),
                source: error,
            });
        }
    }
    fs::rename(source, destination).map_err(|error| ZipIngestError::Io {
        path: destination.to_path_buf(),
        source: error,
    })
}
