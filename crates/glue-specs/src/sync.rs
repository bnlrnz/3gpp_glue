//! Specs sync operation entry points.
//!
//! Sync uses the same background engine, cross-process `specs.download` lock,
//! history and event log as fetch. Without explicit documents it discovers
//! document keys from the local archive directory, matching the legacy
//! `sync_specs.py` behavior. Defaults are latest-only with PDF conversion and
//! purge; callers can override dry-run/force per run or pass full
//! [`FetchOptions`].

use std::collections::BTreeSet;
use std::path::Path;

use glue_3gpp::parse_spec_filename;
use glue_core::ops::Operation;
use serde_json::json;

use crate::fetch::{RunKind, SpecsOperations};
use crate::index::{discover_archive_files, ArchiveError};
use crate::operations::SpecsOpsError;
use crate::settings::{normalize_document_numbers, FetchFlagOverrides, FetchOptions};

/// Normalize explicit sync document numbers with the strict legacy validator
/// (`NN.NNN` / `NN.NNN-N`), sorted and deduplicated.
pub fn normalize_sync_documents<I, S>(documents: I) -> Result<Vec<String>, String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    normalize_document_numbers(documents.into_iter().map(Into::into))
}

/// Discover document keys present in the top-level archive directory.
///
/// Uses the shared archive discovery rules (supported `.pdf`/`.doc`/`.docx`
/// suffixes, non-hidden regular files) and collects sorted unique parsed
/// `doc_key` values (`33.117`, `33.129-1`, ...).
pub fn discover_sync_documents(archive_dir: impl AsRef<Path>) -> Result<Vec<String>, ArchiveError> {
    let files = discover_archive_files(archive_dir)?;
    let mut documents: BTreeSet<String> = BTreeSet::new();
    for file in files {
        if let Some(parsed) = parse_spec_filename(&file.filename) {
            if !parsed.doc_key().is_empty() {
                documents.insert(parsed.doc_key().to_owned());
            }
        }
    }
    Ok(documents.into_iter().collect())
}

impl SpecsOperations {
    /// Starts a background sync operation.
    ///
    /// `documents: None` auto-discovers document numbers from `archive_dir`.
    /// `dry_run` and `force` override the configured defaults for this run.
    /// An empty auto-discovered archive is accepted as a successful no-op
    /// operation that logs the legacy "No PDF document numbers found" line.
    pub fn start_sync(
        &self,
        documents: Option<Vec<String>>,
        dry_run: bool,
        force: bool,
    ) -> Result<Operation, SpecsOpsError> {
        let mut options = self.settings.fetch_options();
        options.dry_run = dry_run;
        options.force = force;
        self.start_sync_with(documents, options)
    }

    /// Starts a background sync operation applying per-run downloader flag
    /// overrides on top of the configured defaults.
    pub fn start_sync_with_flags(
        &self,
        documents: Option<Vec<String>>,
        overrides: FetchFlagOverrides,
    ) -> Result<Operation, SpecsOpsError> {
        let options = overrides.apply(self.settings.fetch_options());
        self.start_sync_with(documents, options)
    }

    /// Starts a background sync operation with explicit downloader flags.
    pub fn start_sync_with(
        &self,
        documents: Option<Vec<String>>,
        options: FetchOptions,
    ) -> Result<Operation, SpecsOpsError> {
        if self.settings.transport.is_none() {
            return Err(SpecsOpsError::NoDownloaderConfigured);
        }
        let resolved = match documents {
            Some(documents) => {
                normalize_document_numbers(documents).map_err(SpecsOpsError::InvalidInput)?
            }
            None => {
                if !self.settings.archive_dir.is_dir() {
                    return Err(SpecsOpsError::InvalidInput(format!(
                        "archive directory not found: {}",
                        self.settings.archive_dir.display()
                    )));
                }
                discover_sync_documents(&self.settings.archive_dir).map_err(|error| {
                    SpecsOpsError::InvalidInput(format!(
                        "failed to scan archive directory {}: {error}",
                        self.settings.archive_dir.display()
                    ))
                })?
            }
        };
        let params = json!({
            "documents": resolved,
            "latest_only": options.latest_only,
            "extract": options.extract,
            "pdf": options.pdf,
            "purge": options.purge,
            "prefer_pdf": options.prefer_pdf,
            "force": options.force,
            "dry_run": options.dry_run,
        });
        self.submit_background(RunKind::Sync, resolved, options, None, false, params)
    }
}
