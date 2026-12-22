//! Verzeichnisse loaders and NESAS baseline update report core (S3-08).
//!
//! Ports the report side of legacy `nesas_report.py`:
//!
//! - Verzeichnisse loaders for PDF (through the structured [`DocumentIr`]),
//!   CSV and insertion-ordered JSON;
//! - token-level normalization/diffing with Python `difflib.SequenceMatcher`
//!   semantics and `autojunk=False`, test pairing (`match_rank`/`pair_tests`),
//!   per-document comparison (`compare_docs`);
//! - AIS refinement loading (`load_refinements`), test resolution, span
//!   classification and refinement verdict rollup;
//! - report assembly with injectable latest-version lookup and one-shot
//!   non-SCAS diff seams, Markdown sections 1-5 and the exact JSON sidecar
//!   data shape.
//!
//! The latest-version lookup and one-shot text diff implementations live in
//! [`crate::nesas_lookup`] (S3-09); this module only defines the callback
//! types and invokes them when supplied.
//!
//! ## Verzeichnisse PDF text reconstruction
//!
//! Legacy `nesas_report.parse_verzeichnisse_pdf` read `page.get_text()` from
//! PyMuPDF, joined pages with newlines and applied the legacy chapter regex.
//! Here positioned tokens are reconstructed into reading-order lines
//! (`DocumentIr::lines()`) and joined with newlines. Because line-oriented
//! Verzeichnisse tables often have a spec/version row without a trailing URL
//! (the synthetic IR fixture is one), the legacy version regex
//! `(\d+\.\d+\.\d+)\s*(?:https?://|$)` is evaluated in multi-line mode so `$`
//! also accepts the end of a reconstructed line. URL-terminated versions keep
//! the exact legacy match. All legacy chapter-window, segment-selection,
//! rejection and first-key-wins rules are otherwise preserved.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::SystemTime;

use chrono::{DateTime, Utc};
use regex::Regex;
use rusqlite::types::ValueRef;
use rusqlite::{params_from_iter, Connection, OptionalExtension, Row};
use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;

use crate::ais_ingest::{
    db_doc_number, doc_exists, doc_id_to_version, find_test_in_doc, is_truncated_refinement,
    latest_doc_id, normalise_for_compare, tests_in_doc, version_to_doc_id, AisFieldExtraction,
    AisIngestError, AisRefinementExtraction,
};
use crate::db::table_exists;
use crate::ir::{collapse_ws, IrError};
use crate::model::ScasTest;
use crate::pdf::parse_pdf_file;

/// Test fields compared between editions, in legacy report order.
pub const TEST_FIELDS: [&str; 12] = [
    "section_nr",
    "section_title",
    "threat_refs",
    "test_name",
    "req_name",
    "req_ref",
    "req_desc",
    "purpose",
    "pre_conditions",
    "exec_steps",
    "exp_results",
    "evidence_form",
];

/// Fields considered for AIS refinement impact (`TEST_FIELDS` + preamble).
pub const AIS_FIELDS: [&str; 13] = [
    "section_nr",
    "section_title",
    "threat_refs",
    "test_name",
    "req_name",
    "req_ref",
    "req_desc",
    "purpose",
    "pre_conditions",
    "exec_steps",
    "exp_results",
    "evidence_form",
    "preamble",
];

/// Legacy `FIELD_LABELS` report labels.
pub const FIELD_LABELS: &[(&str, &str)] = &[
    ("section_nr", "Section number"),
    ("section_title", "Section title"),
    ("threat_refs", "Threat reference"),
    ("test_name", "Test name"),
    ("req_name", "Requirement name"),
    ("req_ref", "Requirement reference"),
    ("req_desc", "Requirement description"),
    ("purpose", "Test purpose"),
    ("pre_conditions", "Pre-conditions"),
    ("exec_steps", "Execution steps"),
    ("exp_results", "Expected results"),
    ("evidence_form", "Evidence format"),
    ("preamble", "Preamble note (AIS only)"),
];

/// Legacy `VERDICT_ORDER`: rollup priority from highest to lowest.
pub const VERDICT_ORDER: [&str; 5] = [
    "test_missing",
    "covered_different",
    "still_open",
    "covered_identical",
    "unaffected",
];

/// Legacy `VERDICT_LABELS`.
pub const VERDICT_LABELS: &[(&str, &str)] =
    &[("still_open", "KEEP_AS_IS"), ("keep_as_is", "KEEP_AS_IS")];

/// Legacy `VERDICT_CLASSES`.
pub const VERDICT_CLASSES: &[(&str, &str)] = &[
    ("still_open", "ok"),
    ("keep_as_is", "ok"),
    ("covered_identical", "warn"),
    ("covered_different", "warn"),
];

/// Errors from Verzeichnisse loading, AIS report analysis and report building.
#[derive(Debug, Error)]
pub enum NesasError {
    #[error("failed to read {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("{path}: {}", source)]
    Json {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },

    #[error("{0}")]
    InvalidInput(String),

    #[error("unsupported Verzeichnisse format: {path} (pdf/csv/json)")]
    UnsupportedFormat { path: PathBuf },

    #[error("chapter 3.1.2.5.5 table not found in {path}")]
    ChapterNotFound { path: PathBuf },

    #[error(transparent)]
    Pdf(#[from] IrError),

    #[error(transparent)]
    Ais(#[from] AisIngestError),

    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),

    #[error(transparent)]
    Database(#[from] glue_core::DbError),
}

/// New-version source option (`--new-source`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NewSource {
    /// Latest edition in scas.db, with archive/ETSI lookup for non-DB specs.
    #[default]
    Latest,
    /// Use the new Verzeichnisse versions.
    Verzeichnisse,
}

impl NewSource {
    /// Legacy option string.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Latest => "latest",
            Self::Verzeichnisse => "verzeichnisse",
        }
    }
}

impl fmt::Display for NewSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for NewSource {
    type Err = NesasError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "latest" => Ok(Self::Latest),
            "verzeichnisse" => Ok(Self::Verzeichnisse),
            other => Err(NesasError::InvalidInput(format!(
                "unsupported new source {other:?} (expected latest or verzeichnisse)"
            ))),
        }
    }
}

/// Latest published version lookup for a spec key/document number.
///
/// Called only for specs without DB ingestion when lookup is enabled and
/// `new_source != "verzeichnisse"`; results are cached per lookup argument.
pub type LatestVersionLookup<'a> = dyn Fn(&str) -> Result<Option<String>, String> + 'a;

/// Result of a one-shot full-text diff for non-SCAS specs (S3-09 seam).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct OneShotDiff {
    pub added_lines: usize,
    pub removed_lines: usize,
    pub identical: bool,
    pub diff_text: String,
    pub change_history: Vec<Vec<String>>,
}

/// One-shot full-text diff callback for matched local non-SCAS file pairs.
pub type OneShotDiffFn<'a> =
    dyn Fn(&Path, &Path, Option<&str>, Option<&str>) -> Result<OneShotDiff, String> + 'a;

/// Report options (legacy `build_report_full` arguments).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportOptions {
    pub verz_old_path: PathBuf,
    pub verz_new_path: Option<PathBuf>,
    pub ais_version: Option<String>,
    pub ais_pdf: Option<PathBuf>,
    pub new_source: NewSource,
    pub extra_old_dir: Option<PathBuf>,
    pub extra_new_dir: Option<PathBuf>,
    pub generated_at: Option<String>,
}

impl Default for ReportOptions {
    fn default() -> Self {
        Self {
            verz_old_path: PathBuf::new(),
            verz_new_path: None,
            ais_version: None,
            ais_pdf: None,
            new_source: NewSource::Latest,
            extra_old_dir: None,
            extra_new_dir: None,
            generated_at: None,
        }
    }
}

impl ReportOptions {
    /// Minimal options with the old Verzeichnisse path.
    pub fn new(verz_old_path: impl Into<PathBuf>) -> Self {
        Self {
            verz_old_path: verz_old_path.into(),
            ..Self::default()
        }
    }
}

/// Markdown report plus JSON sidecar data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportOutput {
    pub markdown: String,
    pub data: ReportData,
}

/// Report input metadata (`data.inputs`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportInputs {
    pub verz_old: String,
    pub verz_new: Option<String>,
    pub new_source: NewSource,
    pub ais_version: Option<String>,
}

/// Spec summary row (`data.specs[]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecReport {
    pub key: String,
    pub doc_number: Option<String>,
    pub db_doc_number: Option<String>,
    pub old_ver: String,
    pub new_ver: String,
    pub old_doc: Option<String>,
    pub new_doc: Option<String>,
    pub status: String,
    pub changed: usize,
    pub added: usize,
    pub removed: usize,
    pub unchanged: usize,
}

/// Span verdict row (`data.refinements[].spans[]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpanReport {
    pub field: String,
    pub kind: String,
    pub text: String,
    pub verdict: String,
}

/// AIS refinement impact row (`data.refinements[]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefinementReport {
    pub refinement_id: String,
    pub doc_number: String,
    pub db_doc_number: Option<String>,
    pub section_nr: String,
    pub test_name: String,
    pub valid_as_of: String,
    pub old_ver: String,
    pub new_ver: String,
    pub old_doc: Option<String>,
    pub new_doc: Option<String>,
    pub baseline_changed: bool,
    pub changed_fields: Vec<String>,
    pub verdict: String,
    pub truncated: bool,
    pub spans: Vec<SpanReport>,
}

/// One-shot diff payload embedded in `data.non_scas[].diff`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportDiff {
    pub added_lines: usize,
    pub removed_lines: usize,
    pub identical: bool,
    pub diff_text: String,
}

/// Non-SCAS version-only spec row (`data.non_scas[]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NonScasReport {
    pub key: String,
    pub old_ver: String,
    pub new_ver: String,
    pub change_history: Vec<Vec<String>>,
    pub diff: Option<ReportDiff>,
}

/// JSON sidecar data returned by [`build_report_full`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportData {
    pub generated_at: String,
    pub inputs: ReportInputs,
    pub specs: Vec<SpecReport>,
    pub refinements: Vec<RefinementReport>,
    pub non_scas: Vec<NonScasReport>,
    pub warnings: Vec<String>,
}

// --------------------------------------------------------------------------
// Markdown helpers
// --------------------------------------------------------------------------

/// Look up a reported field label, falling back to the raw field name.
pub fn field_label(field: &str) -> &str {
    FIELD_LABELS
        .iter()
        .find(|(name, _)| *name == field)
        .map(|(_, label)| *label)
        .unwrap_or(field)
}

/// Legacy `md_escape`: escape table pipes and flatten newlines.
pub fn md_escape(text: &str) -> String {
    text.replace('|', "\\|").replace('\n', " ")
}

/// Legacy `pill`: inline HTML pill with optional CSS class.
pub fn pill(text: &str, class: &str) -> String {
    let suffix = if class.is_empty() {
        String::new()
    } else {
        format!(" {class}")
    };
    format!("<span class=\"pill{suffix}\">{}</span>", md_escape(text))
}

/// Legacy `verdict_pill`.
pub fn verdict_pill(verdict: &str) -> String {
    let key = verdict.to_ascii_lowercase();
    let label = VERDICT_LABELS
        .iter()
        .find(|(name, _)| *name == key)
        .map(|(_, label)| *label)
        .unwrap_or(verdict);
    let class = VERDICT_CLASSES
        .iter()
        .find(|(name, _)| *name == key)
        .map(|(_, class)| *class)
        .unwrap_or("");
    pill(label, class)
}

/// Legacy `baseline_pill`.
pub fn baseline_pill(changed: bool) -> String {
    if changed {
        pill("yes", "warn")
    } else {
        pill("no", "ok")
    }
}

/// Legacy `status_pill`.
pub fn status_pill(status: &str) -> String {
    match status {
        "unchanged" => pill(status, "ok"),
        "changed" | "updated" => pill(status, "warn"),
        other => other.to_owned(),
    }
}

// --------------------------------------------------------------------------
// Verzeichnisse loaders
// --------------------------------------------------------------------------

fn suffix_of(path: &Path) -> String {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| format!(".{}", extension.to_ascii_lowercase()))
        .unwrap_or_default()
}

/// Load Verzeichnisse entries from a `.pdf`, `.json` or `.csv` file.
///
/// Ordered pairs preserve input first-occurrence order; duplicate keys keep
/// the first value.
pub fn load_verzeichnisse(path: impl AsRef<Path>) -> Result<Vec<(String, String)>, NesasError> {
    let path = path.as_ref();
    match suffix_of(path).as_str() {
        ".pdf" => parse_verzeichnisse_pdf(path),
        ".json" => load_verzeichnisse_json(path),
        ".csv" => load_verzeichnisse_csv(path),
        _ => Err(NesasError::UnsupportedFormat {
            path: path.to_path_buf(),
        }),
    }
}

struct OrderedJsonPairs(Vec<(String, String)>);

impl<'de> Deserialize<'de> for OrderedJsonPairs {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct OrderedVisitor;

        impl<'de> Visitor<'de> for OrderedVisitor {
            type Value = OrderedJsonPairs;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object mapping spec keys to versions")
            }

            fn visit_map<A>(self, mut access: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut pairs = Vec::new();
                while let Some((key, value)) = access.next_entry::<String, serde_json::Value>()? {
                    pairs.push((key, stringify_json_value(&value)));
                }
                Ok(OrderedJsonPairs(pairs))
            }
        }

        deserializer.deserialize_map(OrderedVisitor)
    }
}

fn stringify_json_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => "None".to_owned(),
        serde_json::Value::Bool(flag) => {
            if *flag {
                "True".to_owned()
            } else {
                "False".to_owned()
            }
        }
        serde_json::Value::Number(number) => number.to_string(),
        serde_json::Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn dedupe_ordered_pairs(pairs: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut ordered = Vec::with_capacity(pairs.len());
    for (key, value) in pairs {
        if seen.insert(key.clone()) {
            ordered.push((key, value));
        }
    }
    ordered
}

fn load_verzeichnisse_json(path: &Path) -> Result<Vec<(String, String)>, NesasError> {
    let text = fs::read_to_string(path).map_err(|source| NesasError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let parsed: OrderedJsonPairs =
        serde_json::from_str(&text).map_err(|source| NesasError::Json {
            path: path.to_path_buf(),
            source,
        })?;
    Ok(dedupe_ordered_pairs(parsed.0))
}

fn parse_csv_records(text: &str) -> Vec<Vec<String>> {
    let characters: Vec<char> = text.chars().collect();
    let mut records = Vec::new();
    let mut record: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut field_started = false;
    let mut index = 0usize;
    while index < characters.len() {
        let character = characters[index];
        if in_quotes {
            if character == '"' {
                if index + 1 < characters.len() && characters[index + 1] == '"' {
                    field.push('"');
                    index += 2;
                    continue;
                }
                in_quotes = false;
                index += 1;
                continue;
            }
            field.push(character);
            index += 1;
            continue;
        }
        match character {
            '"' if !field_started && field.is_empty() => {
                in_quotes = true;
                field_started = true;
                index += 1;
            }
            ',' => {
                record.push(std::mem::take(&mut field));
                field_started = false;
                index += 1;
            }
            '\r' => {
                if index + 1 < characters.len() && characters[index + 1] == '\n' {
                    index += 1;
                }
                record.push(std::mem::take(&mut field));
                records.push(std::mem::take(&mut record));
                field_started = false;
                index += 1;
            }
            '\n' => {
                record.push(std::mem::take(&mut field));
                records.push(std::mem::take(&mut record));
                field_started = false;
                index += 1;
            }
            _ => {
                field.push(character);
                field_started = true;
                index += 1;
            }
        }
    }
    if field_started || !field.is_empty() || !record.is_empty() {
        record.push(field);
        records.push(record);
    }
    records
}

fn load_verzeichnisse_csv(path: &Path) -> Result<Vec<(String, String)>, NesasError> {
    let text = fs::read_to_string(path).map_err(|source| NesasError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let records = parse_csv_records(&text);
    let Some(header) = records.first() else {
        return Ok(Vec::new());
    };
    let find_header = |candidates: &[&str]| -> Option<usize> {
        header
            .iter()
            .position(|cell| candidates.contains(&cell.as_str()))
    };
    let spec_lower = find_header(&["spec"]);
    let spec_upper = find_header(&["Spec"]);
    let version_lower = find_header(&["version"]);
    let version_upper = find_header(&["Version"]);
    let mut result: Vec<(String, String)> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    fn cell(row: &[String], index: Option<usize>) -> &str {
        index
            .and_then(|index| row.get(index))
            .map(String::as_str)
            .unwrap_or("")
    }
    for row in records.iter().skip(1) {
        let raw_spec = {
            let lower = cell(row, spec_lower);
            if !lower.is_empty() {
                lower
            } else {
                cell(row, spec_upper)
            }
        };
        let raw_version = {
            let lower = cell(row, version_lower);
            if !lower.is_empty() {
                lower
            } else {
                cell(row, version_upper)
            }
        };
        let spec = collapse_ws(raw_spec);
        let version = raw_version.trim();
        if spec.is_empty() || version.is_empty() {
            continue;
        }
        if seen.insert(spec.clone()) {
            result.push((spec, version.to_owned()));
        }
    }
    Ok(result)
}

fn take_chars(text: &str, limit: usize) -> &str {
    match text.char_indices().nth(limit) {
        Some((index, _)) => &text[..index],
        None => text,
    }
}

/// Parse one Verzeichnisse PDF into ordered `(spec, version)` pairs.
pub fn parse_verzeichnisse_pdf(
    path: impl AsRef<Path>,
) -> Result<Vec<(String, String)>, NesasError> {
    let path = path.as_ref();
    let ir = parse_pdf_file(path)?;
    let text = ir
        .lines()
        .into_iter()
        .map(|line| line.text)
        .collect::<Vec<_>>()
        .join("\n");
    parse_verzeichnisse_text(&text, path)
}

fn parse_verzeichnisse_text(text: &str, path: &Path) -> Result<Vec<(String, String)>, NesasError> {
    let chapter_re = Regex::new(r"3\.1\.2\.5\.5")
        .map_err(|error| NesasError::InvalidInput(format!("bad chapter regex: {error}")))?;
    let spec_re = Regex::new(r"\b(?:TS|TR)\s+\d{2}\.\d{3}\b")
        .map_err(|error| NesasError::InvalidInput(format!("bad spec regex: {error}")))?;
    let mut best: Option<&str> = None;
    let mut best_count: isize = -1;
    for found in chapter_re.find_iter(text) {
        let after = &text[found.start()..];
        if !take_chars(after, 200).contains("Technische Spezifikationen") {
            continue;
        }
        let window = take_chars(after, 40000);
        let segment = match window.find("3.1.3 Verzeichnis") {
            Some(end) if end > 0 => &window[..end],
            _ => window,
        };
        let count = spec_re.find_iter(segment).count() as isize;
        if count > best_count {
            best = Some(segment);
            best_count = count;
        }
    }
    let segment = match best {
        Some(segment) if best_count > 0 => segment,
        _ => {
            return Err(NesasError::ChapterNotFound {
                path: path.to_path_buf(),
            })
        }
    };

    let capture_re = Regex::new(r"\b(?:(TS|TR)\s+(\d{2}\.\d{3})|(NFV-SEC\s+\d{3}))\b")
        .map_err(|error| NesasError::InvalidInput(format!("bad capture regex: {error}")))?;
    let version_re = Regex::new(r"(?m)(\d+\.\d+\.\d+)\s*(?:https?://|$)")
        .map_err(|error| NesasError::InvalidInput(format!("bad version regex: {error}")))?;

    let mut result: Vec<(String, String)> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for found in capture_re.find_iter(segment) {
        let captures = capture_re
            .captures(found.as_str())
            .ok_or_else(|| NesasError::InvalidInput("regex capture mismatch".to_owned()))?;
        let key = if let (Some(prefix), Some(number)) = (captures.get(1), captures.get(2)) {
            format!("{} {}", prefix.as_str(), number.as_str())
        } else if let Some(nfv) = captures.get(3) {
            collapse_ws(nfv.as_str())
        } else {
            continue;
        };
        let window = take_chars(&segment[found.end()..], 300);
        for version_match in version_re.captures_iter(window) {
            let Some(version) = version_match.get(1) else {
                continue;
            };
            let parts: Vec<&str> = version.as_str().split('.').collect();
            if parts.len() != 3 {
                continue;
            }
            let (Ok(major), Ok(patch)) = (parts[0].parse::<u32>(), parts[2].parse::<u32>()) else {
                continue;
            };
            if patch > 31 || major > 31 {
                continue;
            }
            if seen.insert(key.clone()) {
                result.push((key.clone(), version.as_str().to_owned()));
            }
            break;
        }
    }
    Ok(result)
}

/// Extract the 3GPP document number (`"33.117"`) from a spec key.
///
/// Returns `None` for non-3GPP keys such as `NFV-SEC 028`.
pub fn spec_doc_number(spec_key: &str) -> Option<String> {
    let pattern = Regex::new(r"(\d{2}\.\d{3})").ok()?;
    pattern
        .captures(spec_key)
        .and_then(|captures| captures.get(1))
        .map(|matched| matched.as_str().to_owned())
}

/// Extract the NFV-SEC number (`"028"`) from a spec key, if present.
pub fn nfv_sec_number(spec: &str) -> Option<String> {
    let pattern = Regex::new(r"(?i)\bNFV-SEC\s+(\d{3})\b").ok()?;
    pattern
        .captures(spec)
        .and_then(|captures| captures.get(1))
        .map(|matched| matched.as_str().to_owned())
}

// --------------------------------------------------------------------------
// Normalization, token diff and test pairing
// --------------------------------------------------------------------------

/// Legacy `norm` (`ais_extractor.normalise_for_compare`).
pub fn norm(text: &str) -> String {
    normalise_for_compare(text)
}

/// Legacy `tokens`: normalized text split on whitespace.
pub fn tokens(text: &str) -> Vec<String> {
    norm(text).split_whitespace().map(str::to_owned).collect()
}

/// Index of a needle token subsequence in a haystack, or `None`.
pub fn find_subseq<T: AsRef<str>>(haystack: &[T], needle: &[T]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    let first = needle[0].as_ref();
    for index in 0..=(haystack.len() - needle.len()) {
        if haystack[index].as_ref() == first
            && haystack[index..index + needle.len()]
                .iter()
                .zip(needle.iter())
                .all(|(left, right)| left.as_ref() == right.as_ref())
        {
            return Some(index);
        }
    }
    None
}

/// Legacy `snippet`: token window `[centre-12, centre+18)` with ellipses and
/// character-width truncation.
pub fn snippet(text: &str, centre_token: usize, width_chars: usize) -> String {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    if tokens.is_empty() {
        return String::new();
    }
    let lo = centre_token.saturating_sub(12);
    let hi = (centre_token + 18).min(tokens.len());
    let mut output = tokens[lo..hi].join(" ");
    if lo > 0 {
        output = format!("… {output}");
    }
    if hi < tokens.len() {
        output.push_str(" …");
    }
    if output.chars().count() > width_chars {
        let truncated: String = output.chars().take(width_chars).collect();
        output = format!("{} …", truncated.trim_end());
    }
    output
}

/// One non-equal token diff range `(old_start, old_end, new_start, new_end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenRange {
    pub old_start: usize,
    pub old_end: usize,
    pub new_start: usize,
    pub new_end: usize,
}

struct TokenSequenceMatcher<'a, T: AsRef<str>> {
    a: &'a [T],
    b: &'a [T],
    b2j: std::collections::HashMap<&'a str, Vec<usize>>,
}

impl<'a, T: AsRef<str>> TokenSequenceMatcher<'a, T> {
    fn new(a: &'a [T], b: &'a [T]) -> Self {
        let mut b2j: std::collections::HashMap<&'a str, Vec<usize>> =
            std::collections::HashMap::new();
        for (index, token) in b.iter().enumerate() {
            b2j.entry(token.as_ref()).or_default().push(index);
        }
        // Legacy report calls SequenceMatcher(..., autojunk=False): no
        // popular-element purging.
        Self { a, b, b2j }
    }

    fn find_longest_match(
        &self,
        alo: usize,
        ahi: usize,
        blo: usize,
        bhi: usize,
    ) -> (usize, usize, usize) {
        let mut best_i = alo;
        let mut best_j = blo;
        let mut best_size = 0usize;
        let mut j2len: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
        for i in alo..ahi {
            let mut new_j2len: std::collections::HashMap<usize, usize> =
                std::collections::HashMap::new();
            if let Some(indices) = self.b2j.get(self.a[i].as_ref()) {
                for &j in indices {
                    if j < blo {
                        continue;
                    }
                    if j >= bhi {
                        break;
                    }
                    let previous = if j == 0 {
                        0
                    } else {
                        j2len.get(&(j - 1)).copied().unwrap_or(0)
                    };
                    let size = previous + 1;
                    new_j2len.insert(j, size);
                    if size > best_size {
                        best_i = i + 1 - size;
                        best_j = j + 1 - size;
                        best_size = size;
                    }
                }
            }
            j2len = new_j2len;
        }
        while best_i > alo
            && best_j > blo
            && self.a[best_i - 1].as_ref() == self.b[best_j - 1].as_ref()
        {
            best_i -= 1;
            best_j -= 1;
            best_size += 1;
        }
        while best_i + best_size < ahi
            && best_j + best_size < bhi
            && self.a[best_i + best_size].as_ref() == self.b[best_j + best_size].as_ref()
        {
            best_size += 1;
        }
        (best_i, best_j, best_size)
    }

    fn matching_blocks(&self) -> Vec<(usize, usize, usize)> {
        let la = self.a.len();
        let lb = self.b.len();
        let mut queue = vec![(0usize, la, 0usize, lb)];
        let mut blocks = Vec::new();
        while let Some((alo, ahi, blo, bhi)) = queue.pop() {
            let (i, j, k) = self.find_longest_match(alo, ahi, blo, bhi);
            if k > 0 {
                blocks.push((i, j, k));
                if alo < i && blo < j {
                    queue.push((alo, i, blo, j));
                }
                if i + k < ahi && j + k < bhi {
                    queue.push((i + k, ahi, j + k, bhi));
                }
            }
        }
        blocks.sort();
        let mut non_adjacent = Vec::new();
        let mut i1 = 0usize;
        let mut j1 = 0usize;
        let mut k1 = 0usize;
        for (i2, j2, k2) in blocks {
            if i1 + k1 == i2 && j1 + k1 == j2 {
                k1 += k2;
            } else {
                if k1 > 0 {
                    non_adjacent.push((i1, j1, k1));
                }
                i1 = i2;
                j1 = j2;
                k1 = k2;
            }
        }
        if k1 > 0 {
            non_adjacent.push((i1, j1, k1));
        }
        non_adjacent.push((la, lb, 0));
        non_adjacent
    }

    fn opcodes(&self) -> Vec<(bool, usize, usize, usize, usize)> {
        let mut i = 0usize;
        let mut j = 0usize;
        let mut answer = Vec::new();
        for (ai, bj, size) in self.matching_blocks() {
            if i < ai || j < bj {
                answer.push((false, i, ai, j, bj));
            }
            i = ai + size;
            j = bj + size;
            if size > 0 {
                answer.push((true, ai, i, bj, j));
            }
        }
        answer
    }
}

/// Legacy `changed_token_ranges`: non-equal SequenceMatcher opcodes with
/// `autojunk=False` at token granularity.
pub fn changed_token_ranges<T: AsRef<str>>(old_tokens: &[T], new_tokens: &[T]) -> Vec<TokenRange> {
    let matcher = TokenSequenceMatcher::new(old_tokens, new_tokens);
    matcher
        .opcodes()
        .into_iter()
        .filter(|(equal, _, _, _, _)| !*equal)
        .map(|(_, old_start, old_end, new_start, new_end)| TokenRange {
            old_start,
            old_end,
            new_start,
            new_end,
        })
        .collect()
}

/// Legacy test pairing rank.
pub fn match_rank(test_a: &ScasTest, test_b: &ScasTest) -> Option<u8> {
    crate::edition::match_rank(test_a, test_b)
}

/// Legacy `pair_tests` (greedy one-to-one by rank; ties keep the first new
/// test; unmatched new tests appended in input order).
pub fn pair_tests(
    tests_old: &[ScasTest],
    tests_new: &[ScasTest],
) -> Vec<(Option<ScasTest>, Option<ScasTest>)> {
    crate::compare::pair_tests(tests_old, tests_new)
}

/// Per-field diff entry in [`compare_docs`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldDiff {
    pub field: String,
    pub old: String,
    pub new: String,
    pub ranges: Vec<TokenRange>,
    pub snippet_old: String,
    pub snippet_new: String,
}

/// One paired/added/removed test row returned by [`compare_docs`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComparedTestRow {
    pub old: Option<ScasTest>,
    pub new: Option<ScasTest>,
    pub status: String,
    pub diffs: Vec<FieldDiff>,
}

/// Counts of compared test statuses.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompareCounts {
    pub changed: usize,
    pub added: usize,
    pub removed: usize,
    pub unchanged: usize,
}

fn test_field<'a>(test: &'a ScasTest, field: &str) -> &'a str {
    match field {
        "section_nr" => test.section_nr.as_deref().unwrap_or(""),
        "section_title" => test.section_title.as_deref().unwrap_or(""),
        "threat_refs" => test.threat_refs.as_deref().unwrap_or(""),
        "test_name" => test.test_name.as_deref().unwrap_or(""),
        "req_name" => test.req_name.as_deref().unwrap_or(""),
        "req_ref" => test.req_ref.as_deref().unwrap_or(""),
        "req_desc" => test.req_desc.as_deref().unwrap_or(""),
        "purpose" => test.purpose.as_deref().unwrap_or(""),
        "pre_conditions" => test.pre_conditions.as_deref().unwrap_or(""),
        "exec_steps" => test.exec_steps.as_deref().unwrap_or(""),
        "exp_results" => test.exp_results.as_deref().unwrap_or(""),
        "evidence_form" => test.evidence_form.as_deref().unwrap_or(""),
        _ => "",
    }
}

/// Legacy `compare_docs`: pair and diff all tests of two editions.
pub fn compare_docs(
    conn: &Connection,
    doc_id_old: Option<&str>,
    doc_id_new: Option<&str>,
) -> Result<(CompareCounts, Vec<ComparedTestRow>), NesasError> {
    let old_tests = match doc_id_old.filter(|value| !value.is_empty()) {
        Some(doc_id) => tests_in_doc(conn, doc_id)?,
        None => Vec::new(),
    };
    let new_tests = match doc_id_new.filter(|value| !value.is_empty()) {
        Some(doc_id) => tests_in_doc(conn, doc_id)?,
        None => Vec::new(),
    };
    let mut summary = CompareCounts::default();
    let mut rows = Vec::new();
    for (test_old, test_new) in pair_tests(&old_tests, &new_tests) {
        match (test_old, test_new) {
            (Some(old), Some(new)) => {
                let mut diffs = Vec::new();
                for field in TEST_FIELDS {
                    let old_text = norm(test_field(&old, field));
                    let new_text = norm(test_field(&new, field));
                    if old_text != new_text {
                        let old_tokens: Vec<String> =
                            old_text.split_whitespace().map(str::to_owned).collect();
                        let new_tokens: Vec<String> =
                            new_text.split_whitespace().map(str::to_owned).collect();
                        let ranges = changed_token_ranges(&old_tokens, &new_tokens);
                        let centre_old = ranges.first().map(|range| range.old_start).unwrap_or(0);
                        let centre_new = ranges.first().map(|range| range.new_start).unwrap_or(0);
                        diffs.push(FieldDiff {
                            field: field.to_owned(),
                            old: old_text.clone(),
                            new: new_text.clone(),
                            ranges,
                            snippet_old: snippet(&old_text, centre_old, 340),
                            snippet_new: snippet(&new_text, centre_new, 340),
                        });
                    }
                }
                let status = if diffs.is_empty() {
                    summary.unchanged += 1;
                    "unchanged"
                } else {
                    summary.changed += 1;
                    "changed"
                };
                rows.push(ComparedTestRow {
                    old: Some(old),
                    new: Some(new),
                    status: status.to_owned(),
                    diffs,
                });
            }
            (Some(old), None) => {
                summary.removed += 1;
                rows.push(ComparedTestRow {
                    old: Some(old),
                    new: None,
                    status: "removed".to_owned(),
                    diffs: Vec::new(),
                });
            }
            (None, Some(new)) => {
                summary.added += 1;
                rows.push(ComparedTestRow {
                    old: None,
                    new: Some(new),
                    status: "added".to_owned(),
                    diffs: Vec::new(),
                });
            }
            (None, None) => {}
        }
    }
    Ok((summary, rows))
}

// --------------------------------------------------------------------------
// Loaded AIS refinements and impact analysis
// --------------------------------------------------------------------------

/// One loaded AIS refinement span.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadedSpan {
    pub field: String,
    pub kind: String,
    pub text: String,
    pub baseline_start: i64,
    pub baseline_end: i64,
    pub token_start: i64,
    pub seq_no: usize,
}

/// Link row for one loaded refinement (or empty defaults when absent).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LoadedLink {
    pub doc_id: Option<String>,
    pub test_id: Option<String>,
    pub method: Option<String>,
    pub ratio: Option<f64>,
    pub field_ratios: BTreeMap<String, f64>,
}

/// One AIS refinement loaded from the `ais_*` tables for report analysis.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoadedRefinement {
    pub refinement_id: String,
    pub doc_number: String,
    pub section_nr: String,
    pub occurrence: Option<i64>,
    pub section_title: String,
    pub valid_as_of: String,
    pub test_name: String,
    pub fields: BTreeMap<String, AisFieldExtraction>,
    pub spans: Vec<LoadedSpan>,
    pub link: LoadedLink,
    pub field_ratios: BTreeMap<String, f64>,
    pub truncated: bool,
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn table_columns(conn: &Connection, table: &str) -> Result<Vec<String>, rusqlite::Error> {
    let sql = format!("PRAGMA table_info({})", quote_ident(table));
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map([], |row| row.get::<_, String>(1))?;
    let mut columns = Vec::new();
    for row in rows {
        columns.push(row?);
    }
    Ok(columns)
}

fn find_column<'a>(columns: &'a [String], name: &str) -> Option<&'a str> {
    columns
        .iter()
        .find(|column| column.eq_ignore_ascii_case(name))
        .map(String::as_str)
}

fn column_expr(columns: &[String], name: &str) -> String {
    find_column(columns, name)
        .map(quote_ident)
        .unwrap_or_else(|| "NULL".to_owned())
}

fn opt_text(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<String>> {
    Ok(match row.get_ref(index)? {
        ValueRef::Null => None,
        ValueRef::Integer(value) => Some(value.to_string()),
        ValueRef::Real(value) => Some(value.to_string()),
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            Some(String::from_utf8_lossy(bytes).into_owned())
        }
    })
}

fn opt_i64(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<i64>> {
    Ok(match row.get_ref(index)? {
        ValueRef::Null => None,
        ValueRef::Integer(value) => Some(value),
        ValueRef::Real(value) => Some(value as i64),
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            std::str::from_utf8(bytes).ok().and_then(|text| {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    trimmed.parse::<i64>().ok()
                }
            })
        }
    })
}

fn opt_f64(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<f64>> {
    Ok(match row.get_ref(index)? {
        ValueRef::Null => None,
        ValueRef::Integer(value) => Some(value as f64),
        ValueRef::Real(value) => Some(value),
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            std::str::from_utf8(bytes).ok().and_then(|text| {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    trimmed.parse::<f64>().ok()
                }
            })
        }
    })
}

fn push_version_filter(
    columns: &[String],
    version: &str,
    sha: Option<&str>,
    conditions: &mut Vec<String>,
    params: &mut Vec<rusqlite::types::Value>,
) {
    use rusqlite::types::Value;
    if let Some(column) = find_column(columns, "ais_version") {
        conditions.push(format!("{} = ?", quote_ident(column)));
        params.push(Value::Text(version.to_owned()));
    }
    if let Some(column) = find_column(columns, "sha256") {
        conditions.push(format!("{} = ?", quote_ident(column)));
        params.push(match sha {
            Some(value) => Value::Text(value.to_owned()),
            None => Value::Null,
        });
    }
}

fn parse_field_ratios(text: Option<&str>) -> BTreeMap<String, f64> {
    let mut ratios = BTreeMap::new();
    let Some(text) = text.filter(|value| !value.is_empty()) else {
        return ratios;
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return ratios;
    };
    let serde_json::Value::Object(map) = value else {
        return ratios;
    };
    for (field, value) in map {
        let parsed = value.as_f64().or_else(|| {
            value
                .as_str()
                .and_then(|text| text.trim().parse::<f64>().ok())
        });
        if let Some(number) = parsed {
            ratios.insert(field, number);
        }
    }
    ratios
}

/// Load AIS refinements for report analysis.
///
/// Missing `ais_refinement` returns `(None, [])`. The latest `ais_doc` row is
/// selected by `ingested_at DESC` when that column exists, otherwise by
/// `ais_version DESC` (S3-07 read compatibility). Fields and spans use
/// S3-07/AIS read compatibility for optional `token_start` and `field_ratios`
/// columns; spans are ordered by `field, seq_no` and re-enumerated 1-based.
pub fn load_refinements(
    conn: &Connection,
    ais_version: Option<&str>,
) -> Result<(Option<String>, Vec<LoadedRefinement>), NesasError> {
    if !table_exists(conn, "ais_refinement")? || !table_exists(conn, "ais_doc")? {
        return Ok((None, Vec::new()));
    }
    let doc_columns = table_columns(conn, "ais_doc")?;
    let Some(version_column) = find_column(&doc_columns, "ais_version") else {
        return Ok((None, Vec::new()));
    };
    let version_expr = quote_ident(version_column);
    let sha_expr = find_column(&doc_columns, "sha256")
        .map(quote_ident)
        .unwrap_or_else(|| "NULL".to_owned());
    let mut doc_sql = format!("SELECT {version_expr}, {sha_expr} FROM \"ais_doc\"");
    let requested = ais_version.filter(|value| !value.is_empty());
    let mut doc_params: Vec<rusqlite::types::Value> = Vec::new();
    if let Some(requested) = requested {
        doc_sql.push_str(&format!(" WHERE {version_expr} = ?"));
        doc_params.push(rusqlite::types::Value::Text(requested.to_owned()));
    }
    if let Some(ingested_column) = find_column(&doc_columns, "ingested_at") {
        doc_sql.push_str(&format!(
            " ORDER BY {} DESC, {version_expr} DESC",
            quote_ident(ingested_column)
        ));
    } else {
        doc_sql.push_str(&format!(" ORDER BY {version_expr} DESC"));
    }
    if requested.is_none() {
        doc_sql.push_str(" LIMIT 1");
    }
    let doc_row: Option<(Option<String>, Option<String>)> = conn
        .query_row(&doc_sql, params_from_iter(doc_params.iter()), |row| {
            Ok((opt_text(row, 0)?, opt_text(row, 1)?))
        })
        .optional()?;
    let Some((Some(version), sha)) = doc_row else {
        return Ok((None, Vec::new()));
    };

    let refinement_columns = table_columns(conn, "ais_refinement")?;
    let mut conditions: Vec<String> = Vec::new();
    let mut params: Vec<rusqlite::types::Value> = Vec::new();
    push_version_filter(
        &refinement_columns,
        &version,
        sha.as_deref(),
        &mut conditions,
        &mut params,
    );
    let refinement_id_expr = column_expr(&refinement_columns, "refinement_id");
    let doc_number_expr = column_expr(&refinement_columns, "doc_number");
    let section_nr_expr = column_expr(&refinement_columns, "section_nr");
    let occurrence_expr = column_expr(&refinement_columns, "occurrence");
    let section_title_expr = column_expr(&refinement_columns, "section_title");
    let valid_as_of_expr = column_expr(&refinement_columns, "valid_as_of");
    let test_name_expr = column_expr(&refinement_columns, "test_name");
    let where_clause = if conditions.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", conditions.join(" AND "))
    };
    let refinement_sql = format!(
        "SELECT {refinement_id_expr}, {doc_number_expr}, {section_nr_expr}, \
         {occurrence_expr}, {section_title_expr}, {valid_as_of_expr}, {test_name_expr} \
         FROM \"ais_refinement\"{where_clause} \
         ORDER BY {doc_number_expr}, {section_nr_expr}, {refinement_id_expr}"
    );
    let mut statement = conn.prepare(&refinement_sql)?;
    let mapped = statement.query_map(params_from_iter(params.iter()), |row| {
        Ok((
            opt_text(row, 0)?.unwrap_or_default(),
            opt_text(row, 1)?.unwrap_or_default(),
            opt_text(row, 2)?.unwrap_or_default(),
            opt_i64(row, 3)?,
            opt_text(row, 4)?.unwrap_or_default(),
            opt_text(row, 5)?.unwrap_or_default(),
            opt_text(row, 6)?.unwrap_or_default(),
        ))
    })?;
    let mut raw_refinements = Vec::new();
    for row in mapped {
        raw_refinements.push(row?);
    }
    drop(statement);

    let field_columns = if table_exists(conn, "ais_refinement_field")? {
        table_columns(conn, "ais_refinement_field")?
    } else {
        Vec::new()
    };
    let span_columns = if table_exists(conn, "ais_refinement_span")? {
        table_columns(conn, "ais_refinement_span")?
    } else {
        Vec::new()
    };
    let link_columns = if table_exists(conn, "ais_refinement_link")? {
        table_columns(conn, "ais_refinement_link")?
    } else {
        Vec::new()
    };

    let mut refinements = Vec::with_capacity(raw_refinements.len());
    for (
        refinement_id,
        doc_number,
        section_nr,
        occurrence,
        section_title,
        valid_as_of,
        test_name,
    ) in raw_refinements
    {
        let mut fields = BTreeMap::new();
        if !field_columns.is_empty() {
            let mut field_conditions = Vec::new();
            let mut field_params = Vec::new();
            push_version_filter(
                &field_columns,
                &version,
                sha.as_deref(),
                &mut field_conditions,
                &mut field_params,
            );
            if let Some(column) = find_column(&field_columns, "refinement_id") {
                field_conditions.push(format!("{} = ?", quote_ident(column)));
                field_params.push(rusqlite::types::Value::Text(refinement_id.clone()));
                let field_expr = column_expr(&field_columns, "field");
                let baseline_expr = column_expr(&field_columns, "baseline_text");
                let refined_expr = column_expr(&field_columns, "refined_text");
                let plain_expr = column_expr(&field_columns, "plain_text");
                let sql = format!(
                    "SELECT {field_expr}, {baseline_expr}, {refined_expr}, {plain_expr} \
                     FROM \"ais_refinement_field\" WHERE {}",
                    field_conditions.join(" AND ")
                );
                let mut statement = conn.prepare(&sql)?;
                let rows = statement.query_map(params_from_iter(field_params.iter()), |row| {
                    Ok((
                        opt_text(row, 0)?.unwrap_or_default(),
                        AisFieldExtraction {
                            baseline: opt_text(row, 1)?.unwrap_or_default(),
                            refined: opt_text(row, 2)?.unwrap_or_default(),
                            plain: opt_text(row, 3)?.unwrap_or_default(),
                        },
                    ))
                })?;
                for row in rows {
                    let (field_name, extracted) = row?;
                    fields.insert(field_name, extracted);
                }
            }
        }

        let mut spans = Vec::new();
        if !span_columns.is_empty() {
            let mut span_conditions = Vec::new();
            let mut span_params = Vec::new();
            push_version_filter(
                &span_columns,
                &version,
                sha.as_deref(),
                &mut span_conditions,
                &mut span_params,
            );
            if let Some(column) = find_column(&span_columns, "refinement_id") {
                span_conditions.push(format!("{} = ?", quote_ident(column)));
                span_params.push(rusqlite::types::Value::Text(refinement_id.clone()));
                let field_expr = column_expr(&span_columns, "field");
                let kind_expr = column_expr(&span_columns, "kind");
                let text_expr = column_expr(&span_columns, "text");
                let baseline_start_expr = column_expr(&span_columns, "baseline_start");
                let baseline_end_expr = column_expr(&span_columns, "baseline_end");
                let token_start_expr = find_column(&span_columns, "token_start")
                    .map(quote_ident)
                    .unwrap_or_else(|| "0".to_owned());
                let order = if find_column(&span_columns, "seq_no").is_some() {
                    format!(" ORDER BY {field_expr}, {}", quote_ident("seq_no"))
                } else {
                    format!(" ORDER BY {field_expr}")
                };
                let sql = format!(
                    "SELECT {field_expr}, {kind_expr}, {text_expr}, {baseline_start_expr}, \
                     {baseline_end_expr}, {token_start_expr} FROM \"ais_refinement_span\" \
                     WHERE {}{order}",
                    span_conditions.join(" AND ")
                );
                let mut statement = conn.prepare(&sql)?;
                let rows = statement.query_map(params_from_iter(span_params.iter()), |row| {
                    Ok((
                        opt_text(row, 0)?.unwrap_or_default(),
                        opt_text(row, 1)?.unwrap_or_default(),
                        opt_text(row, 2)?.unwrap_or_default(),
                        opt_i64(row, 3)?.unwrap_or(0),
                        opt_i64(row, 4)?.unwrap_or(0),
                        opt_i64(row, 5)?.unwrap_or(0),
                    ))
                })?;
                for (index, row) in rows.enumerate() {
                    let (field, kind, text, baseline_start, baseline_end, token_start) = row?;
                    spans.push(LoadedSpan {
                        field,
                        kind,
                        text,
                        baseline_start,
                        baseline_end,
                        token_start,
                        seq_no: index + 1,
                    });
                }
            }
        }

        let mut link = LoadedLink::default();
        if !link_columns.is_empty() {
            let mut link_conditions = Vec::new();
            let mut link_params = Vec::new();
            push_version_filter(
                &link_columns,
                &version,
                sha.as_deref(),
                &mut link_conditions,
                &mut link_params,
            );
            if let Some(column) = find_column(&link_columns, "refinement_id") {
                link_conditions.push(format!("{} = ?", quote_ident(column)));
                link_params.push(rusqlite::types::Value::Text(refinement_id.clone()));
                let doc_id_expr = column_expr(&link_columns, "doc_id");
                let test_id_expr = column_expr(&link_columns, "test_id");
                let method_expr = column_expr(&link_columns, "match_method");
                let ratio_expr = column_expr(&link_columns, "match_ratio");
                let ratios_expr = find_column(&link_columns, "field_ratios")
                    .map(quote_ident)
                    .unwrap_or_else(|| "NULL".to_owned());
                let sql = format!(
                    "SELECT {doc_id_expr}, {test_id_expr}, {method_expr}, {ratio_expr}, \
                     {ratios_expr} FROM \"ais_refinement_link\" WHERE {}",
                    link_conditions.join(" AND ")
                );
                let row = conn
                    .query_row(&sql, params_from_iter(link_params.iter()), |row| {
                        Ok((
                            opt_text(row, 0)?,
                            opt_text(row, 1)?,
                            opt_text(row, 2)?,
                            opt_f64(row, 3)?,
                            opt_text(row, 4)?,
                        ))
                    })
                    .optional()?;
                if let Some((doc_id, test_id, method, ratio, ratios_text)) = row {
                    let field_ratios = parse_field_ratios(ratios_text.as_deref());
                    link = LoadedLink {
                        doc_id,
                        test_id,
                        method,
                        ratio,
                        field_ratios,
                    };
                }
            }
        }
        let field_ratios = link.field_ratios.clone();

        let extraction = AisRefinementExtraction {
            refinement_id: refinement_id.clone(),
            doc_number: doc_number.clone(),
            section_nr: section_nr.clone(),
            occurrence,
            section_title: section_title.clone(),
            valid_as_of: valid_as_of.clone(),
            test_name: test_name.clone(),
            fields: fields.clone(),
            spans: Vec::new(),
            truncated: false,
        };
        let truncated = is_truncated_refinement(&extraction);
        refinements.push(LoadedRefinement {
            refinement_id,
            doc_number,
            section_nr,
            occurrence,
            section_title,
            valid_as_of,
            test_name,
            fields,
            spans,
            link,
            field_ratios,
            truncated,
        });
    }
    Ok((Some(version), refinements))
}

/// Resolve the refinement's test in one edition (`resolve_test`).
pub fn resolve_test(
    conn: &Connection,
    doc_id: Option<&str>,
    refinement: &LoadedRefinement,
) -> Result<Option<ScasTest>, NesasError> {
    let Some(doc_id) = doc_id.filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let found = find_test_in_doc(
        conn,
        doc_id,
        &refinement.section_nr,
        refinement.occurrence,
        &refinement.test_name,
    )?;
    Ok(found.map(|matched| matched.test))
}

fn nearest_underline<'a>(
    spans: &'a [LoadedSpan],
    field: &str,
    span_seq: usize,
) -> Option<&'a LoadedSpan> {
    let mut best: Option<(usize, &LoadedSpan)> = None;
    for (index, candidate) in spans.iter().enumerate() {
        if candidate.field == field
            && candidate.kind == "underline"
            && index > span_seq
            && best.is_none_or(|(best_index, _)| index < best_index)
        {
            best = Some((index, candidate));
        }
    }
    best.map(|(_, span)| span)
}

/// Verdict for one refinement span against the old -> new field change.
///
/// `spans` must be sorted by `seq_no` and `span_index` is the 0-based position
/// of the span in that slice (legacy `_seq`), used to find the nearest later
/// underline partner.
pub fn classify_span(
    spans: &[LoadedSpan],
    span_index: usize,
    field_old_tokens: Option<&[String]>,
    field_new_tokens: &[String],
    ranges: &[TokenRange],
) -> &'static str {
    let Some(span) = spans.get(span_index) else {
        return "test_missing";
    };
    let span_tokens = tokens(&span.text);
    let Some(field_old_tokens) = field_old_tokens else {
        return "test_missing";
    };
    let partner = if span.kind == "strike" {
        nearest_underline(spans, &span.field, span_index)
    } else {
        None
    };
    let field_changed = !ranges.is_empty();
    if span.kind == "strike" {
        let in_new = find_subseq(field_new_tokens, &span_tokens).is_some();
        if !field_changed {
            return "still_open";
        }
        if in_new {
            return "still_open";
        }
        if let Some(partner) = partner {
            if find_subseq(field_new_tokens, &tokens(&partner.text)).is_some() {
                return "covered_identical";
            }
        }
        return "covered_different";
    }
    let pos = find_subseq(field_old_tokens, &span_tokens);
    let in_old = pos.is_some();
    let in_new = find_subseq(field_new_tokens, &span_tokens).is_some();
    if in_new && !in_old {
        return "covered_identical";
    }
    if in_new && in_old {
        return "unaffected";
    }
    if !field_changed {
        return "still_open";
    }
    let insertion = usize::try_from(span.token_start).unwrap_or(0);
    let end = insertion.saturating_add(span_tokens.len());
    let touched = ranges.iter().any(|range| {
        (range.old_start <= insertion && insertion <= range.old_end)
            || (range.old_start <= end && end <= range.old_end)
    });
    if touched {
        "covered_different"
    } else {
        "still_open"
    }
}

/// Verdict result for one refinement span.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpanResult {
    pub span: LoadedSpan,
    pub verdict: String,
    pub field_changed: bool,
}

/// Complete refinement impact analysis returned by [`analyse_refinement`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefinementAnalysis {
    pub old_test: Option<ScasTest>,
    pub new_test: Option<ScasTest>,
    pub baseline_changed: bool,
    pub changed_fields: Vec<String>,
    pub span_results: Vec<SpanResult>,
    pub verdict: String,
}

/// Legacy `analyse_refinement`: baseline field changes, span verdicts and
/// refinement verdict rollup.
pub fn analyse_refinement(
    conn: &Connection,
    refinement: &LoadedRefinement,
    doc_old: Option<&str>,
    doc_new: Option<&str>,
    whole_old_text: &str,
    whole_new_text: &str,
) -> Result<RefinementAnalysis, NesasError> {
    let test_old = resolve_test(conn, doc_old, refinement)?;
    let test_new = resolve_test(conn, doc_new, refinement)?;
    let mut out = RefinementAnalysis {
        old_test: test_old.clone(),
        new_test: test_new.clone(),
        baseline_changed: false,
        changed_fields: Vec::new(),
        span_results: Vec::new(),
        verdict: "test_missing".to_owned(),
    };
    let (Some(test_old), Some(test_new)) = (test_old, test_new) else {
        return Ok(out);
    };
    for field in TEST_FIELDS {
        if norm(test_field(&test_old, field)) != norm(test_field(&test_new, field)) {
            out.changed_fields.push(field.to_owned());
        }
    }
    out.baseline_changed = !out.changed_fields.is_empty();

    let mut sorted_spans = refinement.spans.clone();
    sorted_spans.sort_by_key(|span| span.seq_no);

    struct FieldRangeData {
        old_tokens: Vec<String>,
        new_tokens: Vec<String>,
        ranges: Vec<TokenRange>,
    }
    let mut field_ranges: BTreeMap<String, FieldRangeData> = BTreeMap::new();
    for field in AIS_FIELDS {
        if field == "preamble" {
            continue;
        }
        let old_tokens: Vec<String> = norm(test_field(&test_old, field))
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        let new_tokens: Vec<String> = norm(test_field(&test_new, field))
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        let ranges = if old_tokens != new_tokens {
            changed_token_ranges(&old_tokens, &new_tokens)
        } else {
            Vec::new()
        };
        field_ranges.insert(
            field.to_owned(),
            FieldRangeData {
                old_tokens,
                new_tokens,
                ranges,
            },
        );
    }

    for (index, span) in sorted_spans.iter().enumerate() {
        let field = span.field.as_str();
        let verdict: &str;
        if field == "preamble" {
            let old_tokens: Vec<&str> = whole_old_text.split_whitespace().collect();
            let new_tokens: Vec<&str> = whole_new_text.split_whitespace().collect();
            let span_tokens = tokens(&span.text);
            if span.kind == "strike" {
                let in_new = find_subseq(
                    &new_tokens,
                    &span_tokens.iter().map(String::as_str).collect::<Vec<_>>(),
                )
                .is_some();
                let partner = nearest_underline(&sorted_spans, field, index);
                if in_new {
                    verdict = "still_open";
                } else if partner.is_some_and(|partner| {
                    let partner_tokens = tokens(&partner.text);
                    find_subseq(
                        &new_tokens,
                        &partner_tokens
                            .iter()
                            .map(String::as_str)
                            .collect::<Vec<_>>(),
                    )
                    .is_some()
                }) {
                    verdict = "covered_identical";
                } else if whole_old_text != whole_new_text {
                    verdict = "covered_different";
                } else {
                    verdict = "still_open";
                }
            } else {
                let needle: Vec<&str> = span_tokens.iter().map(String::as_str).collect();
                let in_old = find_subseq(&old_tokens, &needle).is_some();
                let in_new = find_subseq(&new_tokens, &needle).is_some();
                if in_new && !in_old {
                    verdict = "covered_identical";
                } else if in_new {
                    verdict = "unaffected";
                } else {
                    verdict = "still_open";
                }
            }
        } else {
            let (old_tokens, new_tokens, ranges) = field_ranges
                .get(field)
                .map(|data| {
                    (
                        data.old_tokens.as_slice(),
                        data.new_tokens.as_slice(),
                        data.ranges.as_slice(),
                    )
                })
                .unwrap_or((&[], &[], &[]));
            verdict = classify_span(&sorted_spans, index, Some(old_tokens), new_tokens, ranges);
        }
        let field_changed = field_ranges
            .get(field)
            .is_some_and(|data| !data.ranges.is_empty());
        out.span_results.push(SpanResult {
            span: span.clone(),
            verdict: verdict.to_owned(),
            field_changed,
        });
    }

    let verdicts: BTreeSet<&str> = out
        .span_results
        .iter()
        .map(|result| result.verdict.as_str())
        .collect();
    let mut rolled = None;
    for candidate in VERDICT_ORDER {
        if verdicts.contains(candidate) {
            rolled = Some(candidate);
            break;
        }
    }
    out.verdict = match rolled {
        Some(verdict) => verdict.to_owned(),
        None => {
            if sorted_spans.is_empty() {
                "unaffected".to_owned()
            } else {
                "still_open".to_owned()
            }
        }
    };
    Ok(out)
}

// --------------------------------------------------------------------------
// Local non-SCAS file lookup
// --------------------------------------------------------------------------

/// Find a local spec file by number substring in the filename.
///
/// Mirrors legacy `find_spec_file`: last whitespace token of the spec key with
/// dots removed must be contained in the uppercased filename with `.`, `-`,
/// `_` removed; directory entries are scanned in sorted order and only
/// `.pdf/.docx/.zip/.md/.txt` files are considered.
pub fn find_spec_file(directory: impl AsRef<Path>, spec_key: &str) -> Option<PathBuf> {
    let directory = directory.as_ref();
    let token = spec_key.split_whitespace().last()?;
    let compact = token.replace('.', "");
    let readable = fs::read_dir(directory).ok()?;
    let mut paths: Vec<PathBuf> = readable
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect();
    paths.sort();
    for path in paths {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let suffix = suffix_of(&path);
        if !matches!(suffix.as_str(), ".pdf" | ".docx" | ".zip" | ".md" | ".txt") {
            continue;
        }
        let normalized = name.to_uppercase().replace(['.', '-', '_'], "");
        if normalized.contains(&compact) {
            return Some(path);
        }
    }
    None
}

// --------------------------------------------------------------------------
// Report builder
// --------------------------------------------------------------------------

struct SpecEntry {
    key: String,
    doc_number: Option<String>,
    old_ver: String,
    new_ver: String,
    old_doc: Option<String>,
    new_doc: Option<String>,
    in_db: bool,
    summary: Option<CompareCounts>,
    rows: Vec<ComparedTestRow>,
    status: String,
}

fn default_generated_at() -> String {
    let now: DateTime<Utc> = SystemTime::now().into();
    now.format("%Y-%m-%d %H:%M UTC").to_string()
}

fn path_display(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn document_display(doc: Option<&str>) -> &str {
    doc.unwrap_or("None")
}

fn version_from_doc_id(doc_id: &str) -> String {
    doc_id_to_version(doc_id)
        .map(|(release, mid, mini)| format!("{release}.{mid}.{mini}"))
        .unwrap_or_default()
}

fn maybe_doc_id(doc_number: Option<&str>, version: &str) -> Option<String> {
    let doc_number = doc_number.filter(|value| !value.is_empty())?;
    if version.is_empty() {
        return None;
    }
    version_to_doc_id(doc_number, version).ok()
}

fn published_version(
    spec: &str,
    new_source: NewSource,
    lookup: Option<&LatestVersionLookup<'_>>,
    cache: &mut BTreeMap<String, Option<String>>,
    warnings: &mut Vec<String>,
) -> Option<String> {
    if let Some(cached) = cache.get(spec) {
        return cached.clone();
    }
    let mut version: Option<String> = None;
    if let Some(lookup) = lookup {
        if new_source != NewSource::Verzeichnisse {
            match lookup(spec) {
                Ok(value) => version = value,
                Err(error) => warnings.push(format!(
                    "{spec}: latest published version lookup failed: {error}"
                )),
            }
            if version.is_none() {
                warnings.push(format!(
                    "{spec}: latest published version not found in archive."
                ));
            }
        }
    }
    cache.insert(spec.to_owned(), version.clone());
    version
}

fn find_spec_entry_index(specs: &[SpecEntry], key: &str) -> Option<usize> {
    specs.iter().position(|entry| entry.key == key)
}

fn lookup_pair<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    pairs
        .iter()
        .find(|(candidate, _)| candidate == key)
        .map(|(_, value)| value.as_str())
}

/// Build the full report (Markdown + JSON data) for `db_path` and `options`.
///
/// If `options.ais_pdf` is set, the PDF is ingested first through the writable
/// AIS ingestion path (using the ingested version as the AIS version) and the
/// reporting queries then run on a read-only connection.
pub fn build_report_full(
    db_path: impl AsRef<Path>,
    options: &ReportOptions,
    lookup: Option<&LatestVersionLookup<'_>>,
    oneshot: Option<&OneShotDiffFn<'_>>,
) -> Result<ReportOutput, NesasError> {
    let db_path = db_path.as_ref();
    let mut ais_version = options.ais_version.clone();
    if let Some(ais_pdf) = &options.ais_pdf {
        let mut writable = glue_core::open(db_path)?;
        let transaction = writable.transaction()?;
        let ingested = crate::ais_ingest::ingest_ais_pdf(&transaction, ais_pdf, None, None)?;
        transaction.commit()?;
        ais_version = Some(ingested.ais_version);
    }
    let conn = glue_core::open_read_only(db_path)?;
    build_report_with_connection(&conn, options, ais_version, lookup, oneshot)
}

/// Convenience wrapper returning only the Markdown report.
pub fn build_report(
    db_path: impl AsRef<Path>,
    options: &ReportOptions,
    lookup: Option<&LatestVersionLookup<'_>>,
    oneshot: Option<&OneShotDiffFn<'_>>,
) -> Result<String, NesasError> {
    build_report_full(db_path, options, lookup, oneshot).map(|output| output.markdown)
}

fn build_report_with_connection(
    conn: &Connection,
    options: &ReportOptions,
    ais_version: Option<String>,
    lookup: Option<&LatestVersionLookup<'_>>,
    oneshot: Option<&OneShotDiffFn<'_>>,
) -> Result<ReportOutput, NesasError> {
    let mut warnings: Vec<String> = Vec::new();
    let verz_old = if options.verz_old_path.as_os_str().is_empty() {
        Vec::new()
    } else {
        load_verzeichnisse(&options.verz_old_path)?
    };
    let verz_new = match &options.verz_new_path {
        Some(path) if !path.as_os_str().is_empty() => load_verzeichnisse(path)?,
        _ => Vec::new(),
    };
    let (ais_ver, refinements) = load_refinements(conn, ais_version.as_deref())?;
    if ais_ver.is_none() {
        warnings.push(
            "No AIS N2 refinements ingested (run ais_extractor.py with --ais-pdf).".to_owned(),
        );
    }
    let generated_at = options
        .generated_at
        .clone()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(default_generated_at);

    let mut specs: Vec<SpecEntry> = Vec::new();
    let mut all_keys: Vec<String> = Vec::new();
    for (key, _) in &verz_old {
        if !all_keys.contains(key) {
            all_keys.push(key.clone());
        }
    }
    for (key, _) in &verz_new {
        if !all_keys.contains(key) {
            all_keys.push(key.clone());
        }
    }
    let mut ref_doc_numbers: BTreeSet<String> = BTreeSet::new();
    for refinement in &refinements {
        if !refinement.doc_number.is_empty() {
            ref_doc_numbers.insert(refinement.doc_number.clone());
        }
    }
    let mut version_cache: BTreeMap<String, Option<String>> = BTreeMap::new();

    for key in &all_keys {
        let doc_number = spec_doc_number(key);
        let old_ver = lookup_pair(&verz_old, key).unwrap_or("").to_owned();
        let new_ver_input = lookup_pair(&verz_new, key).unwrap_or("").to_owned();
        let latest = match &doc_number {
            Some(number) => latest_doc_id(conn, number)?,
            None => None,
        };
        let in_db = latest.is_some();
        let is_nfv_sec = nfv_sec_number(key).is_some();
        let chosen_new_ver =
            if options.new_source == NewSource::Verzeichnisse && !new_ver_input.is_empty() {
                new_ver_input.clone()
            } else if let Some(latest) = &latest {
                version_from_doc_id(latest)
            } else if let Some(number) = &doc_number {
                published_version(
                    number,
                    options.new_source,
                    lookup,
                    &mut version_cache,
                    &mut warnings,
                )
                .unwrap_or(new_ver_input.clone())
            } else if is_nfv_sec {
                published_version(
                    key,
                    options.new_source,
                    lookup,
                    &mut version_cache,
                    &mut warnings,
                )
                .unwrap_or(new_ver_input.clone())
            } else {
                new_ver_input.clone()
            };
        let mut old_doc = if in_db {
            maybe_doc_id(doc_number.as_deref(), &old_ver)
        } else {
            None
        };
        let mut new_doc = if in_db {
            maybe_doc_id(doc_number.as_deref(), &chosen_new_ver)
        } else {
            None
        };
        if let Some(doc) = old_doc.as_deref() {
            if in_db && !doc_exists(conn, doc)? {
                warnings.push(format!(
                    "{key}: approved old edition {doc} not in DB (old={old_ver}); treating as no baseline."
                ));
                old_doc = None;
            }
        }
        if let Some(doc) = new_doc.as_deref() {
            if !doc_exists(conn, doc)? {
                warnings.push(format!("{key}: new edition {doc} not in DB."));
                new_doc = None;
            }
        }
        let (summary, rows) = if in_db && old_doc != new_doc {
            let (summary, rows) = compare_docs(conn, old_doc.as_deref(), new_doc.as_deref())?;
            (Some(summary), rows)
        } else if in_db {
            let (summary, rows) = compare_docs(conn, old_doc.as_deref(), old_doc.as_deref())?;
            (Some(summary), rows)
        } else {
            (None, Vec::new())
        };
        specs.push(SpecEntry {
            key: key.clone(),
            doc_number,
            old_ver,
            new_ver: chosen_new_ver,
            old_doc,
            new_doc,
            in_db,
            summary,
            rows,
            status: String::new(),
        });
    }

    for doc_number in &ref_doc_numbers {
        let key = format!("TS {doc_number}");
        if find_spec_entry_index(&specs, &key).is_some() {
            continue;
        }
        let latest = latest_doc_id(conn, doc_number)?;
        let new_ver = match &latest {
            Some(latest) => version_from_doc_id(latest),
            None => published_version(
                doc_number,
                options.new_source,
                lookup,
                &mut version_cache,
                &mut warnings,
            )
            .unwrap_or_default(),
        };
        let in_db = latest.is_some();
        specs.push(SpecEntry {
            key: key.clone(),
            doc_number: Some(doc_number.clone()),
            old_ver: "(not in Verzeichnisse-old)".to_owned(),
            new_ver,
            old_doc: None,
            new_doc: latest,
            in_db,
            summary: None,
            rows: Vec::new(),
            status: String::new(),
        });
        warnings.push(format!(
            "{key}: referenced by AIS refinements but missing from Verzeichnisse-old."
        ));
    }

    let mut analyses: Vec<(usize, usize, RefinementAnalysis)> = Vec::new();
    for (ref_index, refinement) in refinements.iter().enumerate() {
        let key = format!("TS {}", refinement.doc_number);
        let Some(spec_index) = find_spec_entry_index(&specs, &key) else {
            warnings.push(format!(
                "{}: spec not in Verzeichnisse-old, skipped.",
                refinement.refinement_id
            ));
            continue;
        };
        let entry = &specs[spec_index];
        let test_old = if entry.old_doc.is_some() {
            resolve_test(conn, entry.old_doc.as_deref(), refinement)?
        } else {
            None
        };
        let test_new = if entry.new_doc.is_some() {
            resolve_test(conn, entry.new_doc.as_deref(), refinement)?
        } else {
            None
        };
        let whole_old = norm(
            &TEST_FIELDS
                .iter()
                .map(|field| {
                    test_old
                        .as_ref()
                        .map(|test| test_field(test, field))
                        .unwrap_or("")
                })
                .collect::<Vec<_>>()
                .join(" "),
        );
        let whole_new = norm(
            &TEST_FIELDS
                .iter()
                .map(|field| {
                    test_new
                        .as_ref()
                        .map(|test| test_field(test, field))
                        .unwrap_or("")
                })
                .collect::<Vec<_>>()
                .join(" "),
        );
        let result = analyse_refinement(
            conn,
            refinement,
            entry.old_doc.as_deref(),
            entry.new_doc.as_deref(),
            &whole_old,
            &whole_new,
        )?;
        analyses.push((ref_index, spec_index, result));
        let result = &analyses[analyses.len() - 1].2;
        if result.old_test.is_none() {
            warnings.push(format!(
                "{}: test not found in old approved edition {} (section {}, test_name '{}').",
                refinement.refinement_id,
                document_display(entry.old_doc.as_deref()),
                refinement.section_nr,
                refinement.test_name
            ));
        }
        if refinement.spans.is_empty() {
            warnings.push(format!(
                "{}: no strike/underline spans detected.",
                refinement.refinement_id
            ));
        }
        if refinement.truncated {
            warnings.push(format!(
                "{}: refinement appears truncated in AIS N2 (missing Expected Results/Evidence); missing fields assumed to match the AIS baseline.",
                refinement.refinement_id
            ));
        }
        let link_ratio = refinement.link.ratio.unwrap_or(0.0);
        if refinement
            .link
            .test_id
            .as_deref()
            .is_some_and(|test_id| !test_id.is_empty())
            && link_ratio < 0.8
        {
            let field_ratios = if refinement.link.field_ratios.is_empty() {
                &refinement.field_ratios
            } else {
                &refinement.link.field_ratios
            };
            let worst = if let Some((field, value)) = field_ratios
                .iter()
                .min_by(|left, right| left.1.total_cmp(right.1))
            {
                format!("; worst field: {field}={value:.2}")
            } else {
                String::new()
            };
            warnings.push(format!(
                "{}: low baseline reconstruction ratio {link_ratio:.2} ({}){worst} -- check extraction/matching manually.",
                refinement.refinement_id,
                refinement.link.method.as_deref().unwrap_or("None")
            ));
        }
    }

    let mut lines: Vec<String> = Vec::new();
    lines.push("# BSI NESAS SCAS baseline update report".to_owned());
    lines.push(String::new());
    lines.push(format!("- Generated: {generated_at}"));
    lines.push(format!(
        "- Verzeichnisse (old): `{}`",
        path_display(&options.verz_old_path)
    ));
    match &options.verz_new_path {
        Some(path) => lines.push(format!(
            "- Verzeichnisse (new): `{}`",
            path_display(path)
        )),
        None => lines.push(
            "- Verzeichnisse (new): not yet released — new versions taken from latest editions in scas.db / 3GPP archive".to_owned(),
        ),
    }
    let new_version_source = match options.new_source {
        NewSource::Latest => {
            if lookup.is_some() {
                "latest 3GPP edition in DB (SCAS); latest published 3GPP archive/ETSI deliver edition (no DB ingestion)"
            } else {
                "latest 3GPP edition in DB"
            }
        }
        NewSource::Verzeichnisse => "new Verzeichnisse",
    };
    lines.push(format!("- New-version source: {new_version_source}"));
    if ais_ver.as_deref().is_some_and(|value| !value.is_empty()) {
        lines.push(format!(
            "- AIS N2: version {}",
            ais_ver.as_deref().unwrap_or("")
        ));
    } else {
        lines.push("- AIS N2: not ingested".to_owned());
    }
    lines.push(String::new());

    // 1 summary
    lines.push("## 1. Summary: approved version changes".to_owned());
    lines.push(String::new());
    lines.push(
        "| Spec | Old approved | New | Status | Changed | Added | Removed | Unchanged |".to_owned(),
    );
    lines.push("|---|---|---|---|---|---|---|---|".to_owned());
    for entry in &mut specs {
        let status = if !entry.in_db {
            "no DB ingestion (version only)"
        } else if entry.old_ver == entry.new_ver {
            "unchanged"
        } else if entry.old_doc.is_none() {
            "no old baseline in DB"
        } else {
            "updated"
        };
        entry.status = status.to_owned();
        let summary = entry.summary.unwrap_or_default();
        lines.push(format!(
            "| {} | {} | {} | {} | {} | {} | {} | {} |",
            md_escape(&entry.key),
            if entry.old_ver.is_empty() {
                "-"
            } else {
                &entry.old_ver
            },
            if entry.new_ver.is_empty() {
                "-"
            } else {
                &entry.new_ver
            },
            status_pill(status),
            summary.changed,
            summary.added,
            summary.removed,
            summary.unchanged
        ));
    }
    lines.push(String::new());

    // 2 SCAS diffs
    lines.push("## 2. SCAS test-case changes per document".to_owned());
    lines.push(String::new());
    let mut any_detail = false;
    for entry in &specs {
        if !entry.in_db || entry.summary.is_none() {
            continue;
        }
        let changed_rows: Vec<&ComparedTestRow> = entry
            .rows
            .iter()
            .filter(|row| row.status != "unchanged")
            .collect();
        if changed_rows.is_empty() {
            continue;
        }
        any_detail = true;
        let summary = entry.summary.unwrap_or_default();
        lines.push(format!(
            "### {}: {} → {}",
            entry.key,
            if entry.old_ver.is_empty() {
                "-"
            } else {
                &entry.old_ver
            },
            if entry.new_ver.is_empty() {
                "-"
            } else {
                &entry.new_ver
            }
        ));
        lines.push(String::new());
        lines.push(format!(
            "{} changed, {} added, {} removed, {} unchanged.",
            summary.changed, summary.added, summary.removed, summary.unchanged
        ));
        lines.push(String::new());
        lines.push("| Status | Section | Test | Changed fields |".to_owned());
        lines.push("|---|---|---|---|".to_owned());
        for row in &changed_rows {
            let test = row
                .new
                .as_ref()
                .or(row.old.as_ref())
                .cloned()
                .unwrap_or_default();
            let fields = if row.diffs.is_empty() {
                "-".to_owned()
            } else {
                row.diffs
                    .iter()
                    .map(|diff| field_label(&diff.field))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let test_name = test.test_name.as_deref().unwrap_or("");
            let test_title = if test_name.is_empty() {
                test.section_title.as_deref().unwrap_or("")
            } else {
                test_name
            };
            lines.push(format!(
                "| {} | {} | {} | {} |",
                row.status,
                md_escape(test.section_nr.as_deref().unwrap_or("")),
                md_escape(test_title),
                fields
            ));
        }
        for row in &changed_rows {
            if row.status != "changed" {
                continue;
            }
            let test = row.new.as_ref().cloned().unwrap_or_default();
            lines.push(String::new());
            lines.push(format!(
                "#### {} {} ({})",
                md_escape(test.section_nr.as_deref().unwrap_or("")),
                md_escape(test.section_title.as_deref().unwrap_or("")),
                md_escape(test.test_name.as_deref().unwrap_or(""))
            ));
            for diff in &row.diffs {
                lines.push(format!("- **{}**", field_label(&diff.field)));
                lines.push(format!("  - old: {}", md_escape(&diff.snippet_old)));
                lines.push(format!("  - new: {}", md_escape(&diff.snippet_new)));
            }
        }
        lines.push(String::new());
    }
    if !any_detail {
        lines.push("No SCAS test-case changes between the compared editions.".to_owned());
        lines.push(String::new());
    }

    // 3 AIS impact
    lines.push("## 3. AIS N2 refinement impact".to_owned());
    lines.push(String::new());
    if analyses.is_empty() {
        lines.push("No AIS refinements available for analysis.".to_owned());
        lines.push(String::new());
    } else {
        lines.push(
            "| Refinement | Test | Valid as of | Baseline | Baseline changed? | Verdict | Spans not unaffected |"
                .to_owned(),
        );
        lines.push("|---|---|---|---|---|---|---|".to_owned());
        for (ref_index, spec_index, result) in &analyses {
            let refinement = &refinements[*ref_index];
            let entry = &specs[*spec_index];
            let affected = result
                .span_results
                .iter()
                .filter(|item| item.verdict != "unaffected")
                .count();
            let changed = baseline_pill(result.baseline_changed);
            let verdict = if result.old_test.is_none() || result.new_test.is_none() {
                verdict_pill("test_missing")
            } else {
                verdict_pill(&result.verdict)
            };
            lines.push(format!(
                "| {} | {} | {} | {} → {} | {} | {} | {}/{} |",
                md_escape(&refinement.refinement_id),
                md_escape(&refinement.test_name),
                if refinement.valid_as_of.is_empty() {
                    "-"
                } else {
                    &refinement.valid_as_of
                },
                entry.old_ver,
                entry.new_ver,
                changed,
                verdict,
                affected,
                refinement.spans.len()
            ));
        }
        lines.push(String::new());
        lines.push(
            "Verdicts: `covered_identical` = new baseline adopted the underlined replacement (refinement can be dropped); `covered_different` = new baseline changed the refined region but differently (refinement needs rework); `KEEP_AS_IS` = refinement still needed (keep it as is); `unaffected` = no-op clarification.".to_owned(),
        );
        lines.push(String::new());
        for (ref_index, spec_index, result) in &analyses {
            let refinement = &refinements[*ref_index];
            let entry = &specs[*spec_index];
            let interesting = result
                .span_results
                .iter()
                .any(|item| item.verdict != "unaffected");
            if !result.baseline_changed && !interesting {
                continue;
            }
            let detail_test_name = if !refinement.test_name.is_empty() {
                refinement.test_name.clone()
            } else {
                result
                    .new_test
                    .as_ref()
                    .or(result.old_test.as_ref())
                    .map(|test| test.test_name.as_deref().unwrap_or("").to_owned())
                    .unwrap_or_default()
            };
            lines.push(format!(
                "### {} — {}",
                refinement.refinement_id,
                md_escape(&detail_test_name)
            ));
            lines.push(String::new());
            lines.push(format!(
                "- Baseline: {} → {}; changed fields: {}",
                document_display(entry.old_doc.as_deref()),
                document_display(entry.new_doc.as_deref()),
                if result.changed_fields.is_empty() {
                    "none".to_owned()
                } else {
                    result
                        .changed_fields
                        .iter()
                        .map(|field| field_label(field))
                        .collect::<Vec<_>>()
                        .join(", ")
                }
            ));
            lines.push(format!("- Verdict: {}", verdict_pill(&result.verdict)));
            for item in &result.span_results {
                let text = take_chars(&item.span.text, 160);
                lines.push(format!(
                    "- [{}] ({}) “{}” → {}",
                    item.span.kind,
                    field_label(&item.span.field),
                    md_escape(text),
                    verdict_pill(&item.verdict)
                ));
            }
            lines.push(String::new());
        }
    }

    // 4 non-SCAS
    lines.push("## 4. Non-SCAS specifications (one-shot full-text diff)".to_owned());
    lines.push(String::new());
    let non_scas_indices: Vec<usize> = specs
        .iter()
        .enumerate()
        .filter(|(_, entry)| !entry.in_db)
        .map(|(index, _)| index)
        .collect();
    if non_scas_indices.is_empty() {
        lines.push("None.".to_owned());
        lines.push(String::new());
    }
    let mut non_scas_data: Vec<NonScasReport> = Vec::new();
    for spec_index in non_scas_indices {
        let entry = &specs[spec_index];
        let mut non_scas_entry = NonScasReport {
            key: entry.key.clone(),
            old_ver: entry.old_ver.clone(),
            new_ver: entry.new_ver.clone(),
            change_history: Vec::new(),
            diff: None,
        };
        lines.push(format!(
            "### {}: {} → {}",
            entry.key,
            if entry.old_ver.is_empty() {
                "-"
            } else {
                &entry.old_ver
            },
            if entry.new_ver.is_empty() {
                "-"
            } else {
                &entry.new_ver
            }
        ));
        lines.push(String::new());
        let old_file = options
            .extra_old_dir
            .as_ref()
            .and_then(|directory| find_spec_file(directory, &entry.key));
        let new_file = options
            .extra_new_dir
            .as_ref()
            .and_then(|directory| find_spec_file(directory, &entry.key));
        if let (Some(old_file), Some(new_file)) = (old_file, new_file) {
            let old_ver = if entry.old_ver.is_empty() {
                None
            } else {
                Some(entry.old_ver.as_str())
            };
            let new_ver = if entry.new_ver.is_empty() {
                None
            } else {
                Some(entry.new_ver.as_str())
            };
            let diff_result = match oneshot {
                Some(oneshot) => oneshot(&old_file, &new_file, old_ver, new_ver),
                None => Err("one-shot diff callback not configured".to_owned()),
            };
            match diff_result {
                Ok(diff) => {
                    non_scas_entry.change_history = diff.change_history.clone();
                    non_scas_entry.diff = Some(ReportDiff {
                        added_lines: diff.added_lines,
                        removed_lines: diff.removed_lines,
                        identical: diff.identical,
                        diff_text: diff.diff_text.clone(),
                    });
                    let old_name = old_file
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path_display(&old_file));
                    let new_name = new_file
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path_display(&new_file));
                    lines.push(format!("- Files: `{old_name}` vs `{new_name}`"));
                    lines.push(format!(
                        "- Text diff: {} lines removed, {} added{}",
                        diff.removed_lines,
                        diff.added_lines,
                        if diff.identical {
                            " — **identical text**"
                        } else {
                            ""
                        }
                    ));
                    if !diff.change_history.is_empty() {
                        let header = &diff.change_history[0];
                        let width = header.len().max(1);
                        let header_cells: Vec<String> = (0..width)
                            .map(|index| {
                                md_escape(header.get(index).map(String::as_str).unwrap_or(""))
                            })
                            .collect();
                        lines.push(String::new());
                        lines.push("**Change history (new file)**".to_owned());
                        lines.push(String::new());
                        lines.push(format!("| {} |", header_cells.join(" | ")));
                        lines.push(format!("|{}", "---|".repeat(width)));
                        for row in diff.change_history.iter().skip(1).take(80) {
                            let cells: Vec<String> = (0..width)
                                .map(|index| {
                                    md_escape(row.get(index).map(String::as_str).unwrap_or(""))
                                })
                                .collect();
                            lines.push(format!("| {} |", cells.join(" | ")));
                        }
                        let data_rows = diff.change_history.len().saturating_sub(1);
                        if data_rows > 80 {
                            lines.push(String::new());
                            lines.push(format!(
                                "… (truncated, showing first 80 of {data_rows} change-history rows)"
                            ));
                        }
                    }
                    if !diff.diff_text.is_empty() {
                        lines.push(String::new());
                        lines.push("```diff".to_owned());
                        lines.push(diff.diff_text);
                        lines.push("```".to_owned());
                    }
                }
                Err(error) => {
                    warnings.push(format!("{}: one-shot text diff failed: {error}", entry.key));
                    lines.push(format!("- Text diff failed: {error}"));
                }
            }
        } else if options.extra_old_dir.is_some() || options.extra_new_dir.is_some() {
            lines.push(
                "- No matching local file pair found (filenames must contain the spec number). Version change only."
                    .to_owned(),
            );
        } else {
            lines.push(
                "- Version change only (no local files supplied via --extra-old-dir/--extra-new-dir)."
                    .to_owned(),
            );
        }
        lines.push(String::new());
        non_scas_data.push(non_scas_entry);
    }

    // 5 warnings
    lines.push("## 5. Warnings".to_owned());
    lines.push(String::new());
    if warnings.is_empty() {
        lines.push("- None.".to_owned());
    } else {
        for warning in &warnings {
            lines.push(format!("- {warning}"));
        }
    }
    lines.push(String::new());

    let specs_data: Vec<SpecReport> = specs
        .iter()
        .map(|entry| {
            let summary = entry.summary.unwrap_or_default();
            let db_number = entry
                .doc_number
                .as_deref()
                .filter(|value| !value.is_empty())
                .map(db_doc_number);
            SpecReport {
                key: entry.key.clone(),
                doc_number: entry.doc_number.clone(),
                db_doc_number: db_number,
                old_ver: entry.old_ver.clone(),
                new_ver: entry.new_ver.clone(),
                old_doc: entry.old_doc.clone(),
                new_doc: entry.new_doc.clone(),
                status: entry.status.clone(),
                changed: summary.changed,
                added: summary.added,
                removed: summary.removed,
                unchanged: summary.unchanged,
            }
        })
        .collect();
    let refinements_data: Vec<RefinementReport> = analyses
        .iter()
        .map(|(ref_index, spec_index, result)| {
            let refinement = &refinements[*ref_index];
            let entry = &specs[*spec_index];
            let verdict = if result.old_test.is_none() || result.new_test.is_none() {
                "test_missing".to_owned()
            } else {
                result.verdict.clone()
            };
            RefinementReport {
                refinement_id: refinement.refinement_id.clone(),
                doc_number: refinement.doc_number.clone(),
                db_doc_number: if refinement.doc_number.is_empty() {
                    None
                } else {
                    Some(db_doc_number(&refinement.doc_number))
                },
                section_nr: refinement.section_nr.clone(),
                test_name: refinement.test_name.clone(),
                valid_as_of: refinement.valid_as_of.clone(),
                old_ver: entry.old_ver.clone(),
                new_ver: entry.new_ver.clone(),
                old_doc: entry.old_doc.clone(),
                new_doc: entry.new_doc.clone(),
                baseline_changed: result.baseline_changed,
                changed_fields: result.changed_fields.clone(),
                verdict,
                truncated: refinement.truncated,
                spans: result
                    .span_results
                    .iter()
                    .map(|item| SpanReport {
                        field: item.span.field.clone(),
                        kind: item.span.kind.clone(),
                        text: item.span.text.clone(),
                        verdict: item.verdict.clone(),
                    })
                    .collect(),
            }
        })
        .collect();

    let inputs = ReportInputs {
        verz_old: if options.verz_old_path.as_os_str().is_empty() {
            String::new()
        } else {
            path_display(&options.verz_old_path)
        },
        verz_new: options
            .verz_new_path
            .as_ref()
            .map(|path| path_display(path)),
        new_source: options.new_source,
        ais_version: ais_ver,
    };
    let data = ReportData {
        generated_at,
        inputs,
        specs: specs_data,
        refinements: refinements_data,
        non_scas: non_scas_data,
        warnings,
    };
    let markdown = lines.join("\n");
    Ok(ReportOutput { markdown, data })
}
