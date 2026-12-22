//! Document-list and CLI selection parsing matching `spec_downloader.py`.
//!
//! The downloader has a tolerant `<series>.<number>` syntax (numeric series,
//! nonempty remainder after the first dot) and preserves legacy error text so
//! callers can expose identical diagnostics. List files support inline `#`
//! comments, blank lines and stable first-seen deduplication.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use thiserror::Error;

use crate::spec_ref::{parse_document, SpecRef, SpecRefError};

/// One requested document (`33.117`, `38.101-2`, ...).
///
/// The original trimmed token is retained so multipart document numbers keep
/// their exact legacy spelling.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DocumentRequest {
    spec: SpecRef,
    repr: String,
}

impl DocumentRequest {
    /// Parse one document token using the downloader's tolerant rules.
    pub fn parse(token: &str) -> Result<Self, DocumentListError> {
        parse_document_request(token).map_err(DocumentListError::Argument)
    }

    /// Build from an already parsed [`SpecRef`].
    pub fn from_spec(spec: SpecRef) -> Self {
        let repr = spec.to_string();
        Self { spec, repr }
    }

    /// Two-digit/multi-digit series before the first dot (`33`).
    pub fn series(&self) -> &str {
        self.spec.series()
    }

    /// Document part after the first dot, including multipart suffixes
    /// (`117`, `101-2`).
    pub fn document(&self) -> &str {
        self.spec.part()
    }

    /// Canonical dotted form (`33.117`, `38.101-2`).
    pub fn as_str(&self) -> &str {
        &self.repr
    }

    /// Parsed canonical spec reference.
    pub fn spec(&self) -> &SpecRef {
        &self.spec
    }
}

impl fmt::Display for DocumentRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for DocumentRequest {
    type Err = DocumentListError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl From<SpecRef> for DocumentRequest {
    fn from(spec: SpecRef) -> Self {
        Self::from_spec(spec)
    }
}

/// Errors from document-list parsing, CLI argument parsing and selection
/// construction.
///
/// Line errors render as `line N: <legacy message>`; argument errors render as
/// the legacy `argparse` message.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DocumentListError {
    /// Invalid document on a list-file line.
    #[error("line {line}: {message}")]
    Line { line: usize, message: String },

    /// Invalid command-line argument or empty final selection.
    #[error("{0}")]
    Argument(String),
}

impl DocumentListError {
    /// List-file line number for [`Self::Line`], if applicable.
    pub fn line(&self) -> Option<usize> {
        match self {
            Self::Line { line, .. } => Some(*line),
            Self::Argument(_) => None,
        }
    }

    /// Legacy error message without the list line prefix.
    pub fn message(&self) -> &str {
        match self {
            Self::Line { message, .. } | Self::Argument(message) => message,
        }
    }
}

fn invalid_document_message(token: &str) -> String {
    format!("invalid document '{token}', expected <series>.<number>, e.g. 33.117")
}

fn invalid_series_message(token: &str) -> String {
    format!("invalid series in '{token}', expected a number, e.g. 33.117")
}

/// Parse a document token while preserving the legacy `parse_document`
/// validation order and error wording.
fn parse_document_request(token: &str) -> Result<DocumentRequest, String> {
    let (series, document) = token
        .split_once('.')
        .ok_or_else(|| invalid_document_message(token))?;
    if series.is_empty() || document.is_empty() {
        return Err(invalid_document_message(token));
    }
    if !series.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(invalid_series_message(token));
    }
    let spec = parse_document(token).map_err(|error| match error {
        SpecRefError::MissingSeparator | SpecRefError::EmptySeries | SpecRefError::EmptyPart => {
            invalid_document_message(token)
        }
        SpecRefError::NonNumericSeries => invalid_series_message(token),
        SpecRefError::InvalidCanonical => invalid_document_message(token),
    })?;
    Ok(DocumentRequest::from_spec(spec))
}

/// Parse a line-based document list.
///
/// Each line is split at its first `#`, trimmed, and skipped when blank.
/// Documents are validated with the downloader's tolerant parser and duplicate
/// tokens are removed preserving first-seen order. Error line numbers are
/// 1-based.
pub fn parse_document_list(text: &str) -> Result<Vec<DocumentRequest>, DocumentListError> {
    let mut documents = Vec::new();
    for (index, raw_line) in text.lines().enumerate() {
        let line = raw_line
            .split_once('#')
            .map_or(raw_line, |(before, _)| before)
            .trim();
        if line.is_empty() {
            continue;
        }
        let document = parse_document_request(line).map_err(|message| DocumentListError::Line {
            line: index + 1,
            message,
        })?;
        if !documents.contains(&document) {
            documents.push(document);
        }
    }
    Ok(documents)
}

/// Parse the comma-separated `--document` argument.
///
/// Empty tokens are rejected, tokens are trimmed, invalid documents report
/// the legacy parser message, and duplicates are removed preserving
/// first-seen order.
pub fn parse_documents_arg(value: &str) -> Result<Vec<DocumentRequest>, DocumentListError> {
    let mut documents = Vec::new();
    for raw_token in value.split(',') {
        let token = raw_token.trim();
        if token.is_empty() {
            return Err(DocumentListError::Argument(
                "empty document in --document".to_string(),
            ));
        }
        let document = parse_document_request(token).map_err(DocumentListError::Argument)?;
        if !documents.contains(&document) {
            documents.push(document);
        }
    }
    Ok(documents)
}

/// Parse the comma-separated `--series` argument.
///
/// Each token must be nonempty ASCII digits after trimming. Duplicates are
/// removed preserving first-seen order.
pub fn parse_series_arg(value: &str) -> Result<Vec<String>, DocumentListError> {
    let mut series_list = Vec::new();
    for raw_token in value.split(',') {
        let series = raw_token.trim();
        if series.is_empty() {
            return Err(DocumentListError::Argument(
                "empty series in --series".to_string(),
            ));
        }
        if !series.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(DocumentListError::Argument(format!(
                "invalid series '{raw_token}', expected a number, e.g. 33"
            )));
        }
        let series = series.to_string();
        if !series_list.contains(&series) {
            series_list.push(series);
        }
    }
    Ok(series_list)
}

/// Parse the comma-separated `--major-version` argument.
///
/// Values are trimmed, lowercased and deduplicated preserving first-seen
/// order. Empty input yields an empty list, matching the legacy parser.
pub fn parse_major_versions(value: &str) -> Result<Vec<String>, DocumentListError> {
    if value.is_empty() {
        return Ok(Vec::new());
    }
    let mut versions = Vec::new();
    for raw_token in value.split(',') {
        let version = raw_token.trim().to_lowercase();
        if version.is_empty() {
            return Err(DocumentListError::Argument(
                "empty major version in --major-version".to_string(),
            ));
        }
        if version.chars().count() != 1 {
            return Err(DocumentListError::Argument(format!(
                "invalid major version '{raw_token}', expected a single character, e.g. g,h"
            )));
        }
        if !versions.contains(&version) {
            versions.push(version);
        }
    }
    Ok(versions)
}

/// Series-to-document selection map.
///
/// A series mapped to an empty document list means "all documents in this
/// series"; a nonempty list restricts that series to the listed document
/// parts. This mirrors `collect_documents` plus `process_series`'s
/// `requested_documents` interpretation. Combining `--series 33` with
/// `--document 33.117` keeps the explicit document list and therefore
/// restricts series 33 to document `117`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SeriesSelection {
    series_documents: BTreeMap<String, Vec<String>>,
}

impl SeriesSelection {
    /// Empty selection.
    pub fn new() -> Self {
        Self::default()
    }

    /// Build a selection from document requests.
    pub fn from_documents(documents: impl IntoIterator<Item = DocumentRequest>) -> Self {
        let mut selection = Self::new();
        selection.add_documents(documents);
        selection
    }

    /// Build a selection where every listed series selects all its documents.
    pub fn from_series(series: impl IntoIterator<Item = String>) -> Self {
        let mut selection = Self::new();
        for series in series {
            selection.add_series(series);
        }
        selection
    }

    /// Add one document; duplicates within a series are ignored.
    pub fn add_document(&mut self, document: DocumentRequest) {
        let documents = self
            .series_documents
            .entry(document.series().to_string())
            .or_default();
        if !documents
            .iter()
            .any(|existing| existing == document.document())
        {
            documents.push(document.document().to_string());
        }
    }

    /// Add several documents in order.
    pub fn add_documents(&mut self, documents: impl IntoIterator<Item = DocumentRequest>) {
        for document in documents {
            self.add_document(document);
        }
    }

    /// Add a whole series without clearing an explicit document list already
    /// present for that series.
    pub fn add_series(&mut self, series: impl Into<String>) {
        self.series_documents.entry(series.into()).or_default();
    }

    /// Selected documents for a series, or `None` when the series is absent.
    /// An empty slice means all documents in that series.
    pub fn get(&self, series: &str) -> Option<&[String]> {
        self.series_documents.get(series).map(Vec::as_slice)
    }

    /// Whether no series is selected.
    pub fn is_empty(&self) -> bool {
        self.series_documents.is_empty()
    }

    /// Number of selected series.
    pub fn len(&self) -> usize {
        self.series_documents.len()
    }

    /// Iterate series in sorted order with their requested document parts.
    pub fn iter(&self) -> impl Iterator<Item = (&String, &Vec<String>)> {
        self.series_documents.iter()
    }

    /// Borrow the underlying map (legacy `doc_list`).
    pub fn series_documents(&self) -> &BTreeMap<String, Vec<String>> {
        &self.series_documents
    }

    /// Consume the selection into the legacy `doc_list` map.
    pub fn into_series_documents(self) -> BTreeMap<String, Vec<String>> {
        self.series_documents
    }
}

/// Combine CLI-style document, series and list inputs using legacy ordering
/// and error messages.
///
/// Inputs are processed as documents, then series, then list-file documents,
/// matching `collect_documents`. At least one selection is required; otherwise
/// the legacy `no documents selected` error is returned.
pub fn collect_selection(
    document_arg: Option<&str>,
    series_arg: Option<&str>,
    list_text: Option<&str>,
) -> Result<SeriesSelection, DocumentListError> {
    let mut selection = SeriesSelection::new();
    if let Some(value) = document_arg {
        selection.add_documents(parse_documents_arg(value)?);
    }
    if let Some(value) = series_arg {
        for series in parse_series_arg(value)? {
            selection.add_series(series);
        }
    }
    if let Some(text) = list_text {
        selection.add_documents(parse_document_list(text)?);
    }
    if selection.is_empty() {
        return Err(DocumentListError::Argument(
            "no documents selected".to_string(),
        ));
    }
    Ok(selection)
}
