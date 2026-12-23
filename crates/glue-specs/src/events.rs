//! Specs archive/catalog change detection and legacy-compatible event
//! emission (`spec.new_pdf`, `spec.removed_pdf`, `spec.docx_fallback`,
//! `spec.docx_fallback_cleared`, `spec.catalog_updated`).
//!
//! The persisted [`ScanBaseline`] records the last observed PDF filenames,
//! DOC/DOCX fallback filenames and catalog `generated_at` value. Successful
//! scans diff the new snapshot against that baseline, emit sorted events and
//! update the baseline in one control-database transaction.

use std::collections::BTreeSet;

use glue_3gpp::parse_spec_filename;
use glue_core::events::{NewEvent, Severity};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::store::IndexSnapshot;

/// Event source label used by Specs scan-change events.
pub const SPECS_EVENT_SOURCE: &str = "specs";

/// Last observed archive/catalog state for diffing subsequent scans.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanBaseline {
    /// Sorted PDF filenames currently present in the archive.
    #[serde(default)]
    pub pdf_filenames: Vec<String>,
    /// Sorted `.doc`/`.docx` filenames currently acting as fallbacks.
    #[serde(default)]
    pub docx_fallbacks: Vec<String>,
    /// Last observed non-empty catalog `generated_at`, if any.
    #[serde(default)]
    pub catalog_generated_at: Option<String>,
}

impl ScanBaseline {
    /// Build a deterministic baseline from a published index snapshot.
    pub fn from_snapshot(snapshot: &IndexSnapshot) -> Self {
        let mut pdf_filenames = BTreeSet::new();
        let mut docx_fallbacks = BTreeSet::new();
        for entry in snapshot.entries() {
            if entry.fallback {
                docx_fallbacks.insert(entry.filename.clone());
            } else {
                pdf_filenames.insert(entry.filename.clone());
            }
        }
        let catalog_generated_at = snapshot
            .catalog
            .generated_at
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned);
        Self {
            pdf_filenames: pdf_filenames.into_iter().collect(),
            docx_fallbacks: docx_fallbacks.into_iter().collect(),
            catalog_generated_at,
        }
    }
}

/// Normalize a filename or doc id to the legacy `33.511` subject shape.
///
/// Parsed archive filenames use the canonical `ArchiveFilename::doc_key`.
/// Non-conforming names fall back to the legacy `normalize_spec` behavior
/// (strip a known archive suffix, take the first two digit runs when the name
/// contains a dot, map a leading five-digit document id to `SS.DDD`, else keep
/// the stem).
pub fn normalize_spec_subject(value: &str) -> String {
    let text = value.trim();
    if text.is_empty() {
        return String::new();
    }
    if let Some(parsed) = parse_spec_filename(text) {
        return parsed.doc_key().to_owned();
    }
    let leaf = text.rsplit(['/', '\\']).next().unwrap_or(text);
    let name = strip_known_suffix(leaf);
    if name.contains('.') {
        let parts = digit_runs(name);
        if parts.len() >= 2 {
            return format!("{}.{}", parts[0], parts[1]);
        }
        return name.to_owned();
    }
    if let Some((series, number)) = parse_doc_id(name) {
        return format!("{series}.{number}");
    }
    name.to_owned()
}

fn strip_known_suffix(mut name: &str) -> &str {
    for suffix in [".pdf", ".docx", ".doc"] {
        if name.len() < suffix.len() {
            continue;
        }
        let start = name.len() - suffix.len();
        let Some(tail) = name.as_bytes().get(start..) else {
            continue;
        };
        if !tail.eq_ignore_ascii_case(suffix.as_bytes()) {
            continue;
        }
        if let Some(stem) = name.get(..start) {
            name = stem;
            break;
        }
    }
    name
}

fn parse_doc_id(name: &str) -> Option<(&str, &str)> {
    let bytes = name.as_bytes();
    if bytes.len() < 5 || !bytes[..5].iter().all(u8::is_ascii_digit) {
        return None;
    }
    if bytes.len() == 5 || matches!(bytes[5], b'-' | b'_') {
        Some((&name[..2], &name[2..5]))
    } else {
        None
    }
}

fn digit_runs(value: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = None;
    for (index, character) in value.char_indices() {
        if character.is_ascii_digit() {
            if start.is_none() {
                start = Some(index);
            }
        } else if let Some(begin) = start.take() {
            parts.push(&value[begin..index]);
        }
    }
    if let Some(begin) = start {
        parts.push(&value[begin..]);
    }
    parts
}

/// Diff a new scan baseline against the persisted one.
///
/// A missing previous baseline stores the first observation silently (legacy
/// first-scan behavior). Output order is deterministic: new PDFs, removed
/// PDFs, new DOCX fallbacks, cleared fallbacks, catalog update, each sorted
/// by filename.
pub fn diff_events(previous: Option<&ScanBaseline>, current: &ScanBaseline) -> Vec<NewEvent> {
    let Some(previous) = previous else {
        return Vec::new();
    };
    let previous_pdfs: BTreeSet<&str> = previous.pdf_filenames.iter().map(String::as_str).collect();
    let current_pdfs: BTreeSet<&str> = current.pdf_filenames.iter().map(String::as_str).collect();
    let previous_fallbacks: BTreeSet<&str> =
        previous.docx_fallbacks.iter().map(String::as_str).collect();
    let current_fallbacks: BTreeSet<&str> =
        current.docx_fallbacks.iter().map(String::as_str).collect();

    let mut events = Vec::new();
    for filename in current_pdfs.difference(&previous_pdfs) {
        let subject = normalize_spec_subject(filename);
        events.push(
            NewEvent::new(
                "spec.new_pdf",
                SPECS_EVENT_SOURCE,
                Severity::Info,
                json!({
                    "filename": filename,
                    "subject": subject,
                    "title": format!("New spec PDF {filename}"),
                }),
            )
            .with_key(format!("spec.new_pdf:{filename}")),
        );
    }
    for filename in previous_pdfs.difference(&current_pdfs) {
        let subject = normalize_spec_subject(filename);
        events.push(
            NewEvent::new(
                "spec.removed_pdf",
                SPECS_EVENT_SOURCE,
                Severity::Warning,
                json!({
                    "filename": filename,
                    "subject": subject,
                    "title": format!("Spec PDF removed {filename}"),
                }),
            )
            .with_key(format!("spec.removed_pdf:{filename}")),
        );
    }
    for filename in current_fallbacks.difference(&previous_fallbacks) {
        let subject = normalize_spec_subject(filename);
        events.push(
            NewEvent::new(
                "spec.docx_fallback",
                SPECS_EVENT_SOURCE,
                Severity::Warning,
                json!({
                    "filename": filename,
                    "subject": subject,
                    "title": format!("Spec PDF conversion failed: DOCX fallback {filename}"),
                    "detail": "A newer document version is available as DOC/DOCX only; the PDF is missing.",
                }),
            )
            .with_key(format!("spec.docx_fallback:{filename}")),
        );
    }
    for filename in previous_fallbacks.difference(&current_fallbacks) {
        let subject = normalize_spec_subject(filename);
        events.push(
            NewEvent::new(
                "spec.docx_fallback_cleared",
                SPECS_EVENT_SOURCE,
                Severity::Info,
                json!({
                    "filename": filename,
                    "subject": subject,
                    "title": format!("Spec DOCX fallback cleared {filename}"),
                    "detail": "A PDF is now available or the DOC/DOCX file was removed.",
                }),
            )
            .with_key(format!("spec.docx_fallback_cleared:{filename}")),
        );
    }
    let current_generated = current
        .catalog_generated_at
        .as_deref()
        .filter(|value| !value.trim().is_empty());
    if let Some(generated_at) = current_generated {
        if previous.catalog_generated_at.as_deref() != Some(generated_at) {
            events.push(
                NewEvent::new(
                    "spec.catalog_updated",
                    SPECS_EVENT_SOURCE,
                    Severity::Info,
                    json!({
                        "generated_at": generated_at,
                        "subject": "",
                        "title": "Spec catalog updated",
                        "detail": format!("Catalog generated at {generated_at}"),
                    }),
                )
                .with_key(format!("spec.catalog_updated:{generated_at}")),
            );
        }
    }
    events
}
